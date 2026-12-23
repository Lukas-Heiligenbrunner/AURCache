//! End-to-end execution of a single claimed job: download the (server-patched)
//! source, prepare a per-package chroot copy, import trusted keys, build in a
//! cgroup of its own while streaming logs and honoring cancellation, then
//! upload artifacts. Returns a terminal [`CompleteReport`]; never panics past
//! the caller's wrapper.

use anyhow::{Context, Result};
use aurcache_common::api::activity::Severity;
use aurcache_common::worker::{BuildOutcome, CompleteReport, JobDescriptor, LocalNetwork};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use aurcache_worker_core::build_log::BuildLog;
use aurcache_worker_core::client::WorkerClient;
use aurcache_worker_core::executor::ClaimedJob;
use aurcache_worker_core::protocol::{Stop, StopWatch, log, report_warning, upload_artifacts};
use aurcache_worker_core::ssh_key;
use aurcache_worker_core::{artifacts, report};

use crate::build::{self, Access, BindMount};
use crate::build_deps;
use crate::build_firewall::{self, BuildNetwork, Claim, Opened, Refusal};
use crate::cache::Cache;
use crate::cgroup::{self, BuildCgroup, BuildLimits, Dropped, Hierarchy, Scope};
use crate::chroots::Lease;
use crate::config::Config;
use crate::credentials::{self, StagedCredential};
use crate::devtools;
use crate::executor::Shared;

/// Await a blocking cache task, logging the panic instead of swallowing it.
///
/// Every cache task below is best-effort, so a dead one must not fail the
/// job — but `unwrap_or`/`let _` on the join also buried *which* task died,
/// leaving a panic with no trace. `Err` here is a panic (or a runtime
/// shutdown), never a cache miss: the cache fns report those themselves.
async fn join_cache_task<T>(handle: tokio::task::JoinHandle<T>, task: &'static str) -> Option<T> {
    match handle.await {
        Ok(value) => Some(value),
        Err(e) => {
            tracing::warn!("background cache task '{task}' died: {e}");
            None
        }
    }
}

/// Run one job to completion and return its terminal report.
///
/// The per-job workspace is removed here rather than at the end of the happy
/// path, so every early exit — source download, chroot prep, build failure,
/// artifact upload — drops its extracted sources and partial artifacts too.
/// Build ids are per-attempt, so a leaked workdir would never be reclaimed by a
/// later retry and `WORKER_DATA_DIR/work/` would grow without bound.
pub async fn run_job(
    cfg: &Config,
    machine: Machine<'_>,
    client: &Arc<WorkerClient>,
    claimed: &ClaimedJob,
    shared: &Shared,
) -> Result<CompleteReport> {
    let workdir = workdir(cfg, claimed.job.build_id);
    let report = run_job_inner(cfg, machine, client, claimed, shared).await;

    // Keep the shared caches and base chroot; only this job's tree goes.
    if let Err(e) = tokio::fs::remove_dir_all(&workdir).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("failed to clean workdir {}: {e}", workdir.display());
    }
    report
}

/// The per-job workspace of build `build_id`.
fn workdir(cfg: &Config, build_id: i32) -> PathBuf {
    cfg.data_dir.join("work").join(build_id.to_string())
}

/// The name a job's private cache replicas go by.
fn job_label(build_id: i32) -> String {
    format!("job-{build_id}")
}

async fn run_job_inner(
    cfg: &Config,
    machine: Machine<'_>,
    client: &Arc<WorkerClient>,
    claimed: &ClaimedJob,
    shared: &Shared,
) -> Result<CompleteReport> {
    let job = &claimed.job;
    // Decided before anything is prepared and said first in the build log, so
    // a fetch that fails for want of a key has the reason above it.
    // Asked as every build starts, so the named keys' agents are stopped at
    // the first build start after builds stop being kept from them.
    let ssh = ssh_key::offer(job, &shared.ssh_keys, shared.named_keys_held().await);
    tracing::debug!("build {} of {}: {ssh:?}", job.build_id, job.pkgbase);
    if let Some(notice) = ssh.notice(&job.pkgbase) {
        log(client, job.build_id, &format!("[worker] {notice}\n")).await;
    }
    let ssh_agent = ssh.key().map(PathBuf::as_path);
    let prepared = prepare_job(
        cfg,
        client,
        job,
        claimed.mirrorlist.as_deref(),
        shared,
        ssh_agent,
    )
    .await?;
    if claimed.cancel.is_cancelled() {
        return Ok(report::canceled());
    }
    let lease = shared
        .chroots
        .acquire(job.build_id, Some(cfg.tunables.build_disk_max))
        .await?;
    log(client, job.build_id, "[worker] starting build\n").await;
    let context = WorkerContext {
        cfg,
        cgroups: machine.cgroups,
        network: machine.network,
        dropin: &prepared.dropin,
        pacman: &prepared.pacman,
        ssh_agent,
        lease: &lease,
        chroots: &shared.chroots,
    };
    let outcome = execute_prepared_job(&context, client, claimed, &prepared).await;
    let caches = &prepared.caches;
    let outcome = settle_build_lease(cfg, client, job, shared, &caches.cache, lease, outcome).await;
    let succeeded = outcome
        .as_ref()
        .is_ok_and(|report| report.outcome == BuildOutcome::Succeeded);
    discard_failed_tree(client, job, &caches.cache, succeeded).await;
    finish_package_cache(client, job, shared, caches).await;
    outcome
}

/// Resources prepared for one job, held until reporting and cache cleanup end.
struct PreparedJob {
    caches: JobCaches,
    dropin: PathBuf,
    pacman: devtools::PacmanConfs,
    binds: Vec<BindMount>,
}

/// One job's view of the caches, whose private replicas are wiped when it is
/// dropped -- however the job ended, preparation and upload failures
/// included. The wipe is idempotent, so a job that already folded them into
/// the shared cache loses nothing to it.
struct JobCaches {
    cache: Cache,
    label: String,
}

impl Drop for JobCaches {
    fn drop(&mut self) {
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let cache = self.cache.clone();
            let label = std::mem::take(&mut self.label);
            runtime.spawn_blocking(move || {
                cache.wipe_pacman_pkg_job(&label);
                cache.wipe_gnupg_job(&label);
            });
        }
    }
}

/// How a build that ran ended: the report, and the stop that ended it, if
/// the worker stopped it.
struct Ended {
    report: CompleteReport,
    stop: Option<Stop>,
}

/// Stage the job's configs and caches and prepare its bind mounts, with the
/// build ssh-agent at `ssh_agent` when the build is offered it.
async fn prepare_job(
    cfg: &Config,
    client: &Arc<WorkerClient>,
    job: &JobDescriptor,
    mirrorlist: Option<&str>,
    shared: &Shared,
    ssh_agent: Option<&Path>,
) -> Result<PreparedJob> {
    let build_id = job.build_id;
    let workdir = &workdir(cfg, build_id);
    let caches = JobCaches {
        cache: shared.cache(cfg.tunables.cache).await,
        label: job_label(build_id),
    };
    let cache = &caches.cache;

    // Opportunistic cache GC (never blocks the build). Pin every pkgbase that is
    // currently building — not just this job's — so a concurrent sibling's
    // in-progress SRCDEST is never wiped out from under it.
    //
    // The scan recurses the whole srcdest tree (up to its size budget) with
    // blocking `read_dir`/`metadata`, so it runs on the blocking pool: with
    // `concurrency` jobs starting at once it would otherwise tie up that many
    // runtime worker threads and stall heartbeats, claims, and log streaming.
    let in_use = shared.srcdest.in_use();
    {
        let cache = cache.clone();
        // Detached, never awaited: awaiting it would make every job start
        // wait for the full tree scan the comment above promises never blocks
        // the build. Best-effort either way — the next job's scan retries
        // whatever this one misses. The watcher only logs a panic; it holds
        // no build resource and unblocks nothing.
        let evict = tokio::task::spawn_blocking(move || {
            cache.evict(&in_use);
        });
        tokio::spawn(async move {
            let _ = join_cache_task(evict, "srcdest eviction").await;
        });
    }

    // Defensive: a crash mid-job could have left a tree behind under this id.
    // Only this job's configs live here now; its source and packages are in
    // its own subvolume in the pool, under its disk quota (step 4).
    let _ = std::fs::remove_dir_all(workdir);

    // 1.5. Reconcile the shared package cache against what the served
    // repository publishes *now* (see design/implemented/stale-shared-pacman-cache.md).
    // The stale bytes live in the shared cache, the second, read-only
    // `CacheDir`: pacman finds them there, fails the integrity check at
    // install, and — being on a read-only mount — cannot delete them, so the
    // dependency install aborts. Removed here, before the chroot is even
    // prepared. The only writes that cache ever sees are this worker's, so
    // nothing else can race the reconcile.
    //
    // A fetch/parse failure is a warning, not an error: the build proceeds
    // without a reconcile, and the promote step's own re-fetch stands in for it
    // when it can. The one thing the code must never do is reconcile against a
    // previous fetch's stale copy.
    match shared.repo_dbs.fetch(client, &job.arch).await {
        Ok(db) => {
            let cache = cache.clone();
            let removed = join_cache_task(
                tokio::task::spawn_blocking(move || cache.reconcile_pkgs(&db)),
                "shared-cache reconcile",
            )
            .await
            .unwrap_or(0);
            if removed > 0 {
                tracing::info!("reconciled shared package cache: removed {removed} stale file(s)");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "skipping shared-cache reconcile");
        }
    }

    // 2. Stage build credentials, then write per-package configs + ensure base
    //    chroot. The credential is the agent's, which loaded the key at
    //    worker start; only `known_hosts` is read per job. None at all for a
    //    build that is not offered the key.
    let credential = credentials::stage_for_job(
        cfg.ssh_known_hosts.as_deref(),
        &credentials::known_hosts_dir(&cfg.data_dir),
        ssh_agent,
    )
    .context("staging build credentials")?;
    if let Some(warning) = credential
        .as_ref()
        .and_then(|credential| credential.host_keys.warning())
    {
        log(client, build_id, &format!("[worker] {warning}\n")).await;
    }

    let cfg_dir = workdir.join("config");
    // The server sends no `[repo]` section; the worker appends one rendered for
    // the host it reaches the server on (see aurcache_worker_core::repo) to
    // the build's configuration, and keeps it out of the upgrade's.
    let devtools::StagedConfigs {
        makepkg_overrides,
        pacman,
    } = devtools::write_configs(
        &cfg_dir,
        &build::with_parallelism(
            &credentials::augment_makepkg_conf(&job.makepkg_conf, credential.as_ref()),
            parallelism_cpus(&cfg.tunables.build_limits, &cfg.tunables.total_build_limits),
        ),
        &job.pacman_conf,
        client.repo(),
        mirrorlist,
        cache.pacman_pkg().as_deref(),
    )
    .context("writing job configs")?;

    log(client, build_id, "[worker] preparing chroot\n").await;
    shared
        .chroots
        .refresh(&pacman.upgrade, client.repo(), Some((client, build_id)))
        .await
        .context("preparing base chroot")?;

    // Staged for this build alone; `makechrootpkg` installs it into the chroot
    // copy it makes, which is what keeps a per-package `makepkg_conf` from
    // reaching another build. Writing it into the shared base chroot -- which
    // is where it went until concurrent builds started overwriting each
    // other's -- is what that replaced.
    let dropin =
        devtools::stage_makepkg_dropin(&makepkg_overrides).context("staging makepkg overrides")?;

    // 3. Stage this job's trusted PGP keys into a keyring of its own, copied
    //    from the shared one so a key is fetched from the keyserver once and
    //    then reused, without the build reading a keybox that a sibling job's
    //    import may rewrite underneath it.
    //    A failure is not the build's: makepkg names the key it could not
    //    verify, which this warning then explains.
    if let (Some(shared), Some(replica)) = (cache.gnupg_home(), cache.gnupg_job(&caches.label))
        && let Err(e) =
            devtools::prepare_job_keyring(&shared, &replica, &cfg.tunables.keyserver, &job.pgp_keys)
                .await
    {
        let msg = format!("preparing the build's keyring failed: {e:#}");
        tracing::warn!("build {build_id}: {msg}");
        log(client, build_id, &format!("[worker] {msg}\n")).await;
    }

    let binds = prepare_bind_mounts(
        cfg,
        client,
        job,
        shared,
        &caches,
        credential.as_ref(),
        ssh_agent,
    )
    .await;
    Ok(PreparedJob {
        caches,
        dropin,
        pacman,
        binds,
    })
}

/// Plan operator and per-job mounts, with the build tree
/// [`prepare_build_tree`] gives the job, if any, and the build ssh-agent's
/// directory when the build is offered it. `credential` is what
/// [`credentials::stage_for_job`] staged for this job.
async fn prepare_bind_mounts(
    cfg: &Config,
    client: &Arc<WorkerClient>,
    job: &JobDescriptor,
    shared: &Shared,
    caches: &JobCaches,
    credential: Option<&StagedCredential>,
    ssh_agent: Option<&Path>,
) -> Vec<BindMount> {
    let cache = &caches.cache;
    // Private writable pacman cache for this job. Concurrent builds otherwise
    // share one writable cache directory and race on the same partial
    // download; the shared cache remains available read-only for hits.
    let build_id = job.build_id;
    let pkg_cache_bind = cache.pacman_pkg_job(&caches.label).map(|dir| BindMount {
        host: dir,
        chroot: PathBuf::from(devtools::PER_JOB_CACHE_MOUNT),
        access: Access::ReadWrite,
    });

    // Operator-configured mounts, then this job's private pacman cache. Ours
    // land last on the systemd-nspawn command line, which is what lets the
    // per-job cache override arch-nspawn's own bind of the shared one.
    //
    // The build credential is deliberately *not* here. `makepkg` fetches
    // sources on the worker before the chroot is entered, so the key is never
    // needed inside it — and binding it in would hand it to whatever the
    // PKGBUILD chooses to run there.
    let mut binds = cfg.bind_mounts.clone();
    binds.extend(pkg_cache_bind);
    let srcdest = Arc::clone(&shared.srcdest);
    match prepare_build_tree(cfg, job, cache, move || srcdest.in_use()).await {
        Some(bind) => binds.push(bind),
        None if job.persistent_builddir => {
            let msg = format!(
                "{} asked for a persistent build directory but one could not be \
                 prepared; building in the chroot's own /build instead",
                job.pkgbase
            );
            tracing::warn!("{msg}");
            report_warning(client, Some(build_id), &msg).await;
        }
        None => {}
    }
    // The ssh-agent socket, so a PKGBUILD that fetches from a private
    // repository can authenticate *inside* the chroot.
    //
    // Not a hole in the credential design but the point of it: this used to be
    // withheld because the alternative was mounting the key itself, which a
    // build could then read and keep. The agent removed that -- it hands out
    // signatures, never key material -- so the build gets the use of the
    // credential and none of the possession. Agent hijacking for the duration
    // of a build remains possible and accepted, as it already was for source
    // fetching on the worker.
    //
    // Bound at the same path inside, because the one `SSH_AUTH_SOCK` has to
    // name something that exists in both.
    //
    // Read-only: connecting to a socket needs no write access to the mount it
    // is on, and the directory is shared by every build offered that key. The
    // build user owns the socket and can write the directory, so bound
    // read-write a build could remove or replace the socket the next build
    // offered the key connects to. Root in
    // the build's container cannot either (see `known_hosts_bind`).
    //
    // The clone `unreal-engine` needs is in `prepare()`, not `source=`: makepkg
    // has no shallow-clone support and the engine's history is enormous, so
    // packages of that shape do their own clone inside the chroot. Assuming
    // authenticated fetches only ever happen through `source=` was what left
    // that unbuildable.
    //
    // Only for a build offered the key: one that is not never sees the
    // agent's directory inside the chroot.
    binds.extend(agent_bind(ssh_agent));
    binds.extend(credential.and_then(known_hosts_bind));

    binds
}

/// Reclaim kept trees, then give a package that keeps its tree that tree:
/// the bind for it, or `None` when the package keeps none or one could not
/// be prepared.
///
/// Reclaim runs for every build, whatever its package's setting: every build
/// needs disk, and the trees of packages no build here keeps any more --
/// deleted, routed to another worker, turned the setting off, an
/// architecture no longer built -- would otherwise wait for a build that
/// keeps one. Before the build, so the reserve is what bounds usage going in
/// rather than a post-hoc tidy; a build that finds a pass running waits for
/// it and then runs its own. It never drops a tree a build is using: `in_use`
/// answers, whenever reclaim asks, this build's pkgbase -- held since before
/// this is called -- and every running sibling's, and the tree is bound only
/// once this build's pass is over: the order that keeps any pass from
/// removing a tree once bound (see [`Cache::reclaim_builddirs`]).
async fn prepare_build_tree(
    cfg: &Config,
    job: &JobDescriptor,
    cache: &Cache,
    in_use: impl Fn() -> Vec<String> + Send + 'static,
) -> Option<BindMount> {
    // On the blocking pool: deleting a tree of millions of files takes
    // minutes, and waiting for a pass already running blocks too; this build
    // waits for both anyway. The pass takes no SRCDEST guard, so holding this
    // job's while it waits cannot deadlock.
    let reclaim_cache = cache.clone();
    let (max_bytes, min_free) = (
        cfg.tunables.builddir_max_bytes,
        cfg.tunables.builddir_min_free,
    );
    let _ = join_cache_task(
        tokio::task::spawn_blocking(move || {
            reclaim_cache.reclaim_builddirs(in_use, max_bytes, min_free);
        }),
        "builddir reclaim",
    )
    .await;

    // Only when the package opted in: reuse trades away the clean tree a
    // chroot build otherwise guarantees. See
    // `design/implemented/persistent-build-directory.md`.
    if !job.persistent_builddir {
        return None;
    }
    // A build tree that outlives the chroot. Bound over `/build/<pkgbase>`:
    // `makechrootpkg` points `BUILDDIR` at `/build`, so makepkg lays out
    // `$BUILDDIR/$pkgbase/src` inside it exactly as it would otherwise -- the
    // tree simply survives the copy being deleted. makepkg only clears
    // `$srcdir` under `--cleanbuild`, which nothing here passes, so an
    // existing tree is kept and sources are re-extracted over it.
    //
    // Only this package's tree, rather than the whole per-arch directory,
    // which would hand every build every other package's tree to read and
    // rewrite.
    let tree = cache.builddir_tree(&job.arch, &job.pkgbase)?;
    Some(BindMount {
        host: tree,
        chroot: Path::new(devtools::BUILDDIR_MOUNT).join(&job.pkgbase),
        access: Access::ReadWrite,
    })
}

/// The directory of the `known_hosts` staged for this job, read-only at the
/// same path inside the chroot, which is the path the build's
/// `GIT_SSH_COMMAND` names; none when none was staged.
///
/// Read-only, on top of the worker's modes (`0755`, `0644`) that already keep
/// the build user from changing it: root in the build's container cannot write
/// there either, and runs without `CAP_SYS_ADMIN`, so it cannot remount the
/// bind read-write. Staging still never writes through what it finds at the
/// path, but renames a fresh copy over it (see `credentials::stage_known_hosts`).
fn known_hosts_bind(credential: &StagedCredential) -> Option<BindMount> {
    let dir = credential.host_keys.pinned()?.parent()?;
    Some(BindMount {
        host: dir.to_path_buf(),
        chroot: dir.to_path_buf(),
        access: Access::ReadOnly,
    })
}

/// The bind mount of the ssh-agent's directory, read-only at the same path
/// inside, for a build offered the agent at `ssh_agent`; none for one that is
/// not.
fn agent_bind(ssh_agent: Option<&Path>) -> Option<BindMount> {
    let dir = ssh_agent?.parent()?;
    Some(BindMount {
        host: dir.to_path_buf(),
        chroot: dir.to_path_buf(),
        access: Access::ReadOnly,
    })
}

/// Download sources, run the build and upload its successful artifacts.
async fn execute_prepared_job(
    ctx: &WorkerContext<'_>,
    client: &Arc<WorkerClient>,
    claimed: &ClaimedJob,
    prepared: &PreparedJob,
) -> Result<Ended> {
    let job = &claimed.job;
    let build_id = job.build_id;

    log(client, build_id, "[worker] downloading source\n").await;
    let source = client
        .source(build_id)
        .await
        .context("downloading source")?;
    let pkgdir =
        artifacts::extract_source(&source, &ctx.lease.srcdir()).context("extracting source")?;

    // The archive unpacks owned by this worker's user, with the modes
    // baked into it (0644/0755); the build then runs as a *different*
    // user (`build_user`). makepkg rewrites the PKGBUILD in place for
    // VCS packages (`pkgver()` at build time), and its `update_pkgver`
    // prints a warning and proceeds with the stale version whenever the
    // file is not writable — the `ttf-google-fonts-git` symptom of a
    // pkgver that never advances. The docker builder needs the same and
    // solves it with `chmod -R a+w .`.
    make_source_writable(&pkgdir)
        .await
        .context("making source writable")?;

    let execution = execute_build_process(
        ctx,
        client,
        claimed,
        &pkgdir,
        &prepared.caches,
        &prepared.binds,
    )
    .await?;
    let stop = execution.stopped;
    let report = finish_build_execution(ctx, client, job, &prepared.caches.cache, execution).await;
    // Before the lease goes, and the packages with it.
    if report.outcome == BuildOutcome::Succeeded {
        upload_artifacts(client, build_id, &pkgdir).await?;
    }
    Ok(Ended { report, stop })
}

/// Keep a failed build for inspection or release its lease on every other outcome.
async fn settle_build_lease(
    cfg: &Config,
    client: &Arc<WorkerClient>,
    job: &JobDescriptor,
    shared: &Shared,
    cache: &Cache,
    lease: Lease,
    outcome: Result<Ended>,
) -> Result<CompleteReport> {
    let build_id = job.build_id;
    let Ended { mut report, stop } = match outcome {
        Ok(ended) => ended,
        Err(e) => {
            shared.chroots.release(lease).await;
            return Err(e);
        }
    };
    // A failed build's chroot is kept for inspection when keeping is on and
    // the failure is keepable. The keep consumes the lease; anything else
    // releases it.
    let keep_for = match cfg.tunables.keep_failed {
        Some(keep_for) if should_keep(build_id, &report, stop) => shared
            .chroots
            .disk_reason(&lease)
            .await
            .is_none()
            .then_some(keep_for),
        _ => None,
    };
    if let Some(keep_for) = keep_for {
        // The persistent tree goes with the keep: the pool moves it beside the
        // kept chroot, after the chroot itself, so the operator gets the state
        // the build failed in and the package's next build finds no tree.
        let tree = job
            .persistent_builddir
            .then(|| cache.builddir_tree_path(&job.arch, &job.pkgbase));
        match shared.chroots.keep(lease, keep_for, tree.as_deref()).await {
            Ok(kept) => {
                let tree = kept.tree.as_ref().map(|t| t.display().to_string());
                report.kept = Some(aurcache_common::api::builds::KeptBuild {
                    path: kept.path.display().to_string(),
                    until: kept
                        .until
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
                        .unwrap_or(0),
                    tree: tree.clone(),
                });
                let mut msg = format!("[worker] failed chroot kept at {}", kept.path.display());
                if let Some(tree) = tree {
                    msg.push_str(&format!(" with its build tree at {tree}"));
                }
                msg.push('\n');
                log(client, build_id, &msg).await;
            }
            Err(e) => {
                log(
                    client,
                    build_id,
                    &format!("[worker] could not keep the failed chroot ({e:#}); deleted it\n"),
                )
                .await;
            }
        }
    } else {
        shared.chroots.release(lease).await;
    }
    Ok(report)
}

/// Discard an unsuccessful persistent tree so a retry starts cold.
async fn discard_failed_tree(
    client: &Arc<WorkerClient>,
    job: &JobDescriptor,
    cache: &Cache,
    succeeded: bool,
) {
    let build_id = job.build_id;
    // An unsuccessful build never leaves its tree for the next one: whatever
    // the keep did not take -- no keep, a keep that failed, a tree that could
    // not move -- goes here. See `Cache::discard_builddir` for why.
    if discards_tree(job, succeeded) {
        let (cache, arch, pkgbase) = (cache.clone(), job.arch.clone(), job.pkgbase.clone());
        let discarded = join_cache_task(
            tokio::task::spawn_blocking(move || cache.discard_builddir(&arch, &pkgbase)),
            "builddir discard",
        )
        .await
        .unwrap_or_default();
        if discarded == crate::cache::Discard::Removed {
            log(
                client,
                build_id,
                "[worker] discarded the build tree; the next retry starts cold\n",
            )
            .await;
        }
    }
}

/// Whether a build's end discards its package's kept tree: only when the
/// build was unsuccessful and its package keeps a tree. With the setting off
/// the build never bound the tree, so whatever is there was kept while the
/// setting was on, and a failure leaves it alone as a success does.
fn discards_tree(job: &JobDescriptor, succeeded: bool) -> bool {
    !succeeded && job.persistent_builddir
}

/// Promote completed downloads and remove this job's private cache replicas.
async fn finish_package_cache(
    client: &Arc<WorkerClient>,
    job: &JobDescriptor,
    shared: &Shared,
    caches: &JobCaches,
) {
    let build_id = job.build_id;
    // 5. Fold this job's downloads into the shared cache, then bound it. Only
    //    after `makechrootpkg` has exited: promoting mid-build would move
    //    packages out from under the running pacman.
    //
    //    Re-fetched fresh, not the reconcile's copy: the build may have taken
    //    minutes, and a dependency rebuilt mid-build is exactly the case the
    //    promote-time check exists for. The fetch is conditional, so an
    //    unchanged DB costs one cheap round-trip.
    let repo_db = match shared.repo_dbs.fetch(client, &job.arch).await {
        Ok(db) => Some(db),
        Err(e) => {
            // No DB to validate against: promote anyway (never silently drop
            // artifacts), but record the promotions as unverified so the next
            // reconcile re-hashes them instead of trusting them.
            tracing::warn!(error = %e, "promoting without a repository DB to validate against");
            report_warning(
                client,
                Some(build_id),
                &format!("promoting without a repository DB to validate against: {e}"),
            )
            .await;
            None
        }
    };
    {
        let cache = caches.cache.clone();
        let label = caches.label.clone();
        let _ = join_cache_task(
            tokio::task::spawn_blocking(move || {
                let promoted = cache.promote_job_pkgs(&label, repo_db.as_deref());
                cache.wipe_pacman_pkg_job(&label);
                cache.wipe_gnupg_job(&label);
                let evicted = cache.evict_pkgs();
                if promoted > 0 || !evicted.is_empty() {
                    tracing::info!(
                        "package cache: promoted {promoted}, evicted {}",
                        evicted.len()
                    );
                }
            }),
            "package-cache promote",
        )
        .await;
    }
}

/// What came of staging a build's dependencies.
enum Staged {
    /// The list, for the build script.
    Dependencies(PathBuf),
    /// The build had to stop while its PKGBUILD was read; the reading is
    /// over, and ended this way.
    Stopped {
        stop: Stop,
        status: std::process::ExitStatus,
    },
}

/// Work out what the build installs before it starts and stage the list
/// for the build script; see [`build_deps`].
///
/// Reading the list runs the PKGBUILD, so it runs as the build does: in the
/// build's cgroup, under its limits, until the build has to stop. A
/// PKGBUILD that cannot be read fails the build here, with makepkg's words
/// in its log, as it would have a few steps later.
async fn stage_build_deps(
    ctx: &WorkerContext<'_>,
    client: &WorkerClient,
    job: &JobDescriptor,
    pkgdir: &Path,
    cgroup: Option<&crate::cgroup::BuildCgroup>,
    watch: &StopWatch,
) -> Result<Staged> {
    let staging = workdir(ctx.cfg, job.build_id).join("config");
    let checks = match build_deps::Install::of(&job.build_flags) {
        build_deps::Install::Nothing => {
            return Ok(Staged::Dependencies(build_deps::stage(&staging, &[])?));
        }
        build_deps::Install::Dependencies(checks) => checks,
    };
    let mut cmd = build_deps::srcinfo_command(pkgdir, &ctx.cfg.build_user);
    if let Some(cg) = cgroup {
        let handle = cg.procs_handle()?;
        // SAFETY: as for the build's own spawn: one write to a descriptor
        // opened before the fork.
        unsafe {
            cmd.pre_exec(move || crate::cgroup::BuildCgroup::join_current_process(&handle));
        }
    }
    let mut child = cmd.spawn().context("running makepkg --printsrcinfo")?;
    let srcinfo = match build_deps::read_or_stop(&mut child, watch.stopped()).await {
        Ok(build_deps::Printed::Srcinfo(srcinfo)) => srcinfo,
        Ok(build_deps::Printed::Stopped(stop)) => {
            kill_build(&mut child, cgroup, client, job.build_id).await;
            let status = child.wait().await.context("awaiting killed makepkg")?;
            return Ok(Staged::Stopped { stop, status });
        }
        Err(e) => {
            kill_build(&mut child, cgroup, client, job.build_id).await;
            let _ = child.wait().await;
            let msg = format!("reading the build's dependencies failed: {e:#}");
            log(client, job.build_id, &format!("[worker] {msg}\n")).await;
            anyhow::bail!(msg);
        }
    };
    let deps = build_deps::from_srcinfo(&srcinfo, &job.arch, checks);
    Ok(Staged::Dependencies(build_deps::stage(&staging, &deps)?))
}

/// Recursively open up the extracted source tree so the build user can write
/// to it. `makechrootpkg` bind-mounts the package directory into the chroot
/// and runs `makepkg` as `build_user`, which is not the user that unpacked
/// the archive: makepkg rewrites the PKGBUILD in place when a `pkgver()`
/// function is present, and it only does so where the file is writable (see
/// `update_pkgver` in `makepkg.sh.in`) — otherwise it warns and builds with
/// the stale version. The directory lives in the per-job `workdir`, which
/// `run_job` removes on every exit path, so the loosened permissions do not
/// outlive the build.
async fn make_source_writable(pkgdir: &Path) -> Result<()> {
    let status = tokio::process::Command::new("chmod")
        .arg("-R")
        .arg("a+w")
        .arg(pkgdir)
        .status()
        .await
        .context("running chmod -R a+w")?;
    if !status.success() {
        anyhow::bail!("chmod -R a+w {} failed: {status}", pkgdir.display());
    }
    Ok(())
}

/// What the executor set up on this machine for every build: the cgroup
/// hierarchy that builds run under, and what they may connect to.
#[derive(Clone, Copy)]
pub struct Machine<'a> {
    pub cgroups: Option<&'a Hierarchy>,
    pub network: &'a BuildNetwork,
}

/// What this worker brings to a build, as against what the job describes.
///
/// Grouped because they travel together and are both "how this machine builds"
/// rather than "what is being built".
struct WorkerContext<'a> {
    cfg: &'a Config,
    cgroups: Option<&'a Hierarchy>,
    network: &'a BuildNetwork,
    /// This build's chroot, which names itself to `makechrootpkg`.
    lease: &'a Lease,
    /// Where the lease came from, to tell whether a failed build ran out of
    /// its disk quota.
    chroots: &'a crate::chroots::Chroots,
    /// This build's makepkg overrides, which `makechrootpkg` installs into the
    /// chroot copy it makes for it.
    dropin: &'a Path,
    /// The configurations the build script syncs, upgrades and builds with.
    pacman: &'a devtools::PacmanConfs,
    /// The build ssh-agent's socket, when this build is offered the key.
    ssh_agent: Option<&'a Path>,
}

/// The completed process and its resource report, ready for artifact handling.
struct BuildExecution {
    status: std::process::ExitStatus,
    stopped: Option<Stop>,
    elapsed: Duration,
    cgroup: Option<crate::cgroup::BuildCgroup>,
    total_ooms_before: Option<u64>,
}

/// The cgroup for one build, with those of `limits` that can be applied. The
/// build runs without the others, and without the totals that `hierarchy`
/// could not apply; its log says so, and the worker's log names its own
/// limits that it runs without.
///
/// # Errors
/// When the cgroup itself cannot be made.
async fn create_cgroup(
    hierarchy: &Hierarchy,
    client: &WorkerClient,
    build_id: i32,
    limits: &BuildLimits,
) -> Result<BuildCgroup> {
    let created = hierarchy
        .for_build(build_id, limits)
        .context("creating the build's cgroup")?;
    if !created.dropped.is_empty() {
        tracing::warn!(
            "build {build_id} runs without {}. {} See {}",
            cgroup::describe_missing(Scope::Build, &created.dropped),
            cgroup::CGROUP_FIX,
            cgroup::LIMITS_LINK
        );
    }
    // The worker's log said so when the totals did not apply.
    for line in missing_limit_lines(&created.dropped, &hierarchy.missing_totals()) {
        log(client, build_id, &line).await;
    }
    Ok(created.cgroup)
}

/// The lines that a build's log gets about the limits that it runs without:
/// its own that were `dropped`, then the totals that are missing.
fn missing_limit_lines<'a>(
    dropped: &'a [Dropped],
    missing_totals: &'a [Dropped],
) -> impl Iterator<Item = String> + 'a {
    [(Scope::Build, dropped), (Scope::Total, missing_totals)]
        .into_iter()
        .filter(|(_, missing)| !missing.is_empty())
        .map(|(scope, missing)| cgroup::build_log_line(&cgroup::describe_missing(scope, missing)))
}

/// Give the build its cgroup and network rules, run its processes there
/// ([`run_in_cgroup`]), and say in its log what the rules refused it, however
/// the run ended.
async fn execute_build_process(
    ctx: &WorkerContext<'_>,
    client: &Arc<WorkerClient>,
    claimed: &ClaimedJob,
    pkgdir: &Path,
    caches: &JobCaches,
    binds: &[BindMount],
) -> Result<BuildExecution> {
    let build_id = claimed.job.build_id;
    // One cgroup for this build. The child places itself into it between fork
    // and exec, so every descendant -- nspawn, makepkg, each compiler -- is
    // accounted to it, and `memory.peak` is the whole tree's high-water mark.
    //
    // A hierarchy the worker could not prepare means no figure, never a failed
    // build: this measures the work, it does not do it. Limits are best
    // effort too: a build runs without those that cannot be applied.
    let limits = &ctx.cfg.tunables.build_limits;
    let build_cgroup = match ctx.cgroups {
        Some(hierarchy) => Some(create_cgroup(hierarchy, client, build_id, limits).await?),
        None => {
            if !(limits.is_empty() && ctx.cfg.tunables.total_build_limits.is_empty()) {
                let what = "its resource limits: there is no cgroup per build to enforce them in";
                log(client, build_id, &cgroup::build_log_line(what)).await;
            }
            None
        }
    };
    // The total's OOM count is cumulative over every build; what this build
    // needs is whether it moved while it ran.
    let total_ooms_before = ctx.cgroups.and_then(Hierarchy::total_ooms);
    // Once the cgroup that the rules match exists, and before anything runs
    // in it: the PKGBUILD's first code runs in it below, reading its
    // dependencies.
    let opened = ctx
        .network
        .open(
            build_id,
            build_cgroup.as_ref(),
            build_firewall::Inputs {
                allow: ctx.cfg.build_allow.clone(),
                pacman_conf: ctx.pacman.build.clone(),
                mirrorlist: claimed.mirrorlist.clone(),
                local_network: local_network(&claimed.job),
            },
        )
        .await
        .context("putting the build's network rules in place")?;
    let network = match opened {
        Opened::Off => None,
        Opened::Enforced(rules) => {
            match claimed.job.local_network {
                Some(LocalNetwork::Reachable) => {
                    let line = "[worker] network: this build may reach the local network \
                                (the build_local_network setting)\n";
                    log(client, build_id, line).await;
                }
                None => {
                    if let Some(warning) = ctx.network.old_server_warning() {
                        tracing::warn!("{warning}");
                    }
                    let line = "[worker] network: this build may reach the local network, as \
                                its server is older than 0.7.0. Upgrade the server to keep \
                                builds off it\n";
                    log(client, build_id, line).await;
                }
                Some(LocalNetwork::Refused) => {}
            }
            for skipped in rules.skipped() {
                log(
                    client,
                    build_id,
                    &format!("[worker] network: not allowing {skipped}\n"),
                )
                .await;
            }
            Some(rules)
        }
        Opened::Unprotected(cause) => {
            log(client, build_id, &cause.build_log_line()).await;
            // Not about this build: the worker's page shows it.
            if ctx.network.claim_report(&cause).await == Claim::Claimed
                && let Err(e) = client
                    .report_problem(Severity::Warning, None, &cause.warning())
                    .await
            {
                tracing::debug!("worker warning report failed: {e}");
                ctx.network.release_report(&cause).await;
            }
            None
        }
    };
    // From the first PKGBUILD code the build runs, so its timeout covers
    // the read of its dependencies as well.
    let watch = claimed.watch();
    let run = CgroupRun {
        claimed,
        pkgdir,
        caches,
        binds,
        cgroup: build_cgroup.as_ref(),
        watch: &watch,
    };
    let ran = run_in_cgroup(ctx, client, run).await;
    // Whatever came of it: a build that failed to start was refused
    // connections all the same, and they are often why.
    if let Some(rules) = network {
        log_refusals(client, &claimed.job, &rules.close().await).await;
    }
    let ran = ran?;

    Ok(BuildExecution {
        status: ran.status,
        stopped: ran.stopped,
        elapsed: watch.elapsed(),
        cgroup: build_cgroup,
        total_ooms_before,
    })
}

/// How the build's processes ended.
struct Ran {
    status: std::process::ExitStatus,
    stopped: Option<Stop>,
}

/// What one build runs with in its cgroup.
struct CgroupRun<'a> {
    claimed: &'a ClaimedJob,
    pkgdir: &'a Path,
    caches: &'a JobCaches,
    binds: &'a [BindMount],
    cgroup: Option<&'a crate::cgroup::BuildCgroup>,
    /// Since the build's first PKGBUILD code: its timeout and its stop.
    watch: &'a StopWatch,
}

/// Run the build's processes in its cgroup, under its network rules -- the
/// `.SRCINFO` read for its dependencies, then `makechrootpkg`, whose output is
/// streamed as logs -- and kill them if the build has to stop: the worker
/// cancelled it, or it reached its timeout.
///
/// The output really is streamed: stdout and stderr are piped and forwarded in
/// batches. Letting the child inherit the worker's stdio instead sends the
/// build's output to the worker's own container logs, where the user reading
/// the build page cannot see it.
async fn run_in_cgroup(
    ctx: &WorkerContext<'_>,
    client: &Arc<WorkerClient>,
    run: CgroupRun<'_>,
) -> Result<Ran> {
    let CgroupRun {
        claimed,
        pkgdir,
        caches,
        binds,
        cgroup: build_cgroup,
        watch,
    } = run;
    let job = &claimed.job;
    let build_id = job.build_id;
    let cache = &caches.cache;
    let srcdest = cache.srcdest(&job.pkgbase);
    let gnupg = cache.gnupg_job(&caches.label);
    let argv = build::build_command(
        ctx.lease.chroot_dir(),
        ctx.lease.label(),
        binds,
        &job.build_flags,
        &ctx.cfg.build_user,
    );
    tracing::debug!("$ sudo {}", argv.join(" "));
    let deps = match stage_build_deps(ctx, client, job, pkgdir, build_cgroup, watch).await? {
        Staged::Dependencies(deps) => deps,
        Staged::Stopped { stop, status } => {
            return Ok(Ran {
                status,
                stopped: Some(stop),
            });
        }
    };
    let spawn = |argv: &[String]| {
        let mut cmd = devtools::command_in(&argv[0], &ctx.lease.tmpdir());
        cmd.args(&argv[1..]).current_dir(pkgdir).kill_on_drop(true);
        // The build's own process group: alone it enables the process-group
        // SIGKILL fallback below, which takes makechrootpkg's whole tree even
        // where no cgroup was prepared.
        cmd.process_group(0);
        if let Some(cg) = build_cgroup {
            // Opened per spawn: the retry below runs this closure again, and a
            // descriptor consumed by the first attempt is gone by then.
            let handle = cg.procs_handle().map_err(std::io::Error::other)?;
            // SAFETY: `join_current_process` is one write to a descriptor
            // opened before the fork, which is async-signal-safe. Nothing else
            // runs in this hook.
            unsafe {
                cmd.pre_exec(move || crate::cgroup::BuildCgroup::join_current_process(&handle));
            }
            // Keep the container in that cgroup too. Left to itself,
            // systemd-nspawn moves it into a scope of its own under
            // devtools.slice, where neither `cgroup.kill` nor `memory.peak`
            // reaches -- a stopped build kept compiling, and the figure was
            // only the host-side download. `aurcache-build` turns this
            // into `--keep-unit`; see `packaging/patch-makechrootpkg.py`.
            // Only with a cgroup: without one, the unit nspawn would keep is
            // the worker's own service.
            cmd.env("AURCACHE_NSPAWN_KEEP_UNIT", "1");
        }
        // Capture the build's output instead of letting it inherit the
        // worker's stdio. Without this the log a user sees ends at
        // "[worker] starting build" and everything makepkg prints — including
        // the error that explains a failure — only reaches the worker's
        // container logs.
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        // devtools binds `$SRCDEST` into the chroot itself; without it set, it
        // falls back to the PKGBUILD directory and nothing is cached.
        if let Some(dir) = srcdest.as_deref() {
            cmd.env("SRCDEST", dir);
        }
        // `makechrootpkg` verifies source signatures on the worker, before the
        // chroot is entered, and reaches that step through
        // `sudo --preserve-env=GNUPGHOME` -- which forwards nothing unless the
        // variable is in this command's environment. Unset, gpg falls back to
        // `~builder/.gnupg`, a directory the build user cannot create, and dies
        // before it reports anything; makepkg turns that silence into
        // "SIGNATURE NOT FOUND", which names neither gpg nor the real cause.
        if let Some(dir) = gnupg.as_deref() {
            cmd.env("GNUPGHOME", dir);
        }
        // This build's makepkg overrides. `makechrootpkg` installs the file
        // named here into the chroot copy it makes for this build, so no two
        // builds share one -- and the host-side source download reads the same
        // copy, which a bind mount inside the container would not reach.
        cmd.env("AURCACHE_DROPIN", ctx.dropin);
        // The copy is synced with AURCache's repository and upgraded without
        // it; see `devtools::PacmanConfs`.
        ctx.pacman.pass_to(&mut cmd);
        // What the script installs before the build, which then cannot
        // become root to install anything itself; see `build_deps`.
        cmd.env("AURCACHE_BUILD_DEPS", &deps);
        // The agent, for a build offered it: `makechrootpkg` carries it to the
        // source download, whose sandbox grants that one socket. Every other
        // build has it removed, so none inherits one from the worker.
        match ctx.ssh_agent {
            Some(socket) => cmd.env("SSH_AUTH_SOCK", socket),
            None => cmd.env_remove("SSH_AUTH_SOCK"),
        };
        cmd.spawn()
    };

    let mut child = match spawn(&argv) {
        Ok(c) => c,
        Err(e) => {
            // Self-heal: a corrupt cache dir can break the first spawn; wipe and
            // retry once cold.
            cache.wipe_srcdest(&job.pkgbase);
            tracing::warn!("build spawn failed ({e}); retrying cold");
            report_warning(
                client,
                Some(build_id),
                &format!("build spawn failed ({e}); retrying cold"),
            )
            .await;
            spawn(&argv).context("spawning build")?
        }
    };

    // Forward both streams to the build log. Held so they can be awaited after
    // the child exits, which is what guarantees the final lines are sent.
    let build_log = BuildLog::open(Arc::clone(client), build_id);
    let pumps: Vec<_> = [
        child.stdout.take().map(|out| build_log.pump(out)),
        child.stderr.take().map(|err| build_log.pump(err)),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut stopped = None;
    let status = tokio::select! {
        status = child.wait() => status.context("awaiting build")?,
        stop = watch.stopped() => {
            stopped = Some(stop);
            kill_build(&mut child, build_cgroup, client, build_id).await;
            child.wait().await.context("awaiting killed build")?
        }
    };
    build_log.close(pumps, stopped).await;
    Ok(Ran { status, stopped })
}

/// Say in the build's log what the network policy refused it, which is
/// otherwise only an error somewhere above.
async fn log_refusals(client: &WorkerClient, job: &JobDescriptor, refused: &[Refusal]) {
    let Some(msg) = refusals_message(job, refused) else {
        return;
    };
    tracing::info!(
        "build {}: {} destination(s) refused",
        job.build_id,
        refused.len()
    );
    log(client, job.build_id, &msg).await;
}

/// What `job`'s build may reach of the local network. A job without the
/// field comes from a server older than 0.7.0, whose builds reached the
/// local network: they still do.
fn local_network(job: &JobDescriptor) -> LocalNetwork {
    job.local_network.unwrap_or(LocalNetwork::Reachable)
}

/// What the build's log says about the destinations that the policy refused
/// `job`'s build, if any.
///
/// A build that its server held to the policy also gets how to let the
/// package's builds reach the local network, when anything else than
/// loopback and the worker protocol was refused: the setting opens neither.
/// A server that sends no answer has no such setting.
fn refusals_message(job: &JobDescriptor, refused: &[Refusal]) -> Option<String> {
    /// Enough to see the pattern; a build retrying one host does not need
    /// every attempt listed.
    const SHOWN: usize = 20;
    if refused.is_empty() {
        return None;
    }
    let mut msg = String::from("\n[worker] the build network policy refused connections to:\n");
    for refusal in refused.iter().take(SHOWN) {
        msg.push_str(&format!(
            "[worker]   {}\n",
            build_firewall::explain(refusal)
        ));
    }
    if refused.len() > SHOWN {
        msg.push_str(&format!("[worker]   and {} more\n", refused.len() - SHOWN));
    }
    if job.local_network == Some(LocalNetwork::Refused)
        && refused
            .iter()
            .any(|r| !r.is_loopback() && !r.is_worker_protocol)
    {
        msg.push_str(&format!(
            "[worker] this package's builds may not reach the local network. A package \
             that tries to may be probing your network. Only for a package that you trust, \
             such as one from your own repository, set its build_local_network setting to \
             on: on the package's page in AURCache, under Build config, or with `aurcli raw \
             PATCH /package/{}/settings/build_local_network --body '{{\"value\": \"on\"}}'`\n",
            job.pkgbase
        ));
    }
    Some(msg)
}

/// Classify the process outcome and collect its final resource measurements.
async fn finish_build_execution(
    ctx: &WorkerContext<'_>,
    client: &WorkerClient,
    job: &JobDescriptor,
    cache: &Cache,
    execution: BuildExecution,
) -> CompleteReport {
    let mut report = report::ended(
        execution.stopped,
        execution.elapsed,
        execution.status.into(),
    );
    // Measure the tree now rather than during the next reclaim: the cost rides
    // on a build that already took minutes, instead of walking every candidate
    // on every future build. Only for a success: a failure's tree is moved
    // beside the keep or discarded by the caller, after the keep decision, and
    // measuring it first would walk a tree about to go.
    if job.persistent_builddir && report.outcome == BuildOutcome::Succeeded {
        let (cache, arch, pkgbase) = (cache.clone(), job.arch.clone(), job.pkgbase.clone());
        let _ = join_cache_task(
            tokio::task::spawn_blocking(move || cache.record_builddir_size(&arch, &pkgbase)),
            "builddir size record",
        )
        .await;
    }

    report_build_resources(ctx, client, job, cache, &execution, &mut report).await;
    report
}

/// Attach measured resources and explain quota failures in the completed report.
async fn report_build_resources(
    ctx: &WorkerContext<'_>,
    client: &WorkerClient,
    job: &JobDescriptor,
    cache: &Cache,
    execution: &BuildExecution,
    report: &mut CompleteReport,
) {
    let build_cgroup = execution.cgroup.as_ref();
    let stopped = execution.stopped;
    let total_ooms_before = execution.total_ooms_before;
    let build_id = job.build_id;
    let srcdest = cache.srcdest(&job.pkgbase);
    let canceled = stopped == Some(Stop::Canceled);
    let timed_out = matches!(stopped, Some(Stop::TimedOut(_)));
    // Attached after the fact rather than threaded through every constructor:
    // how much a build used is orthogonal to why it ended, and a timeout or a
    // cancellation is exactly when the number is most worth having.
    report.peak_memory_bytes = build_cgroup.and_then(crate::cgroup::BuildCgroup::peak_bytes);
    report.disk_usage = disk_usage(ctx, cache, job).await;
    // What the build was actually made from, while the job still holds its
    // SRCDEST guard and no sibling can have fetched into the mirror. Only for a
    // success: nothing else is ever consulted as a baseline, and a failure has
    // no business moving one.
    if report.outcome == BuildOutcome::Succeeded {
        report.vcs_commits =
            crate::built_sources::resolve(&job.vcs_sources, srcdest.as_deref()).await;
    }
    let mut out_of_memory = false;
    // A process the kernel killed for memory looks, from makepkg's exit code,
    // like any other failure -- a compiler "terminated by signal", an error
    // several screens up the log. Say what happened where it is looked for.
    if report.outcome != BuildOutcome::Succeeded
        && !canceled
        && !timed_out
        && let Some(kills) = build_cgroup
            .and_then(crate::cgroup::BuildCgroup::oom_kills)
            .filter(|&n| n > 0)
    {
        let build_ooms = build_cgroup
            .and_then(crate::cgroup::BuildCgroup::limit_ooms)
            .unwrap_or(0);
        let total_ooms_during = ctx
            .cgroups
            .and_then(Hierarchy::total_ooms)
            .zip(total_ooms_before)
            .map_or(0, |(after, before)| after.saturating_sub(before));
        let reason = oom_reason(
            kills,
            crate::cgroup::OomCause::classify(build_ooms, total_ooms_during),
            ctx.cfg,
        );
        log(client, build_id, &format!("\n[worker] {reason}\n")).await;
        report.reason = Some(reason);
        out_of_memory = true;
    }
    // Running out of disk looks like any other failure too: whichever write
    // hit the quota fails with "Disk quota exceeded", somewhere in the log.
    // The quota group's own figures say whether that is what happened.
    if report.outcome != BuildOutcome::Succeeded
        && !canceled
        && !timed_out
        && !out_of_memory
        && let Some(reason) = ctx.chroots.disk_reason(ctx.lease).await
    {
        log(client, build_id, &format!("\n[worker] {reason}\n")).await;
        report.reason = Some(reason);
    }
}

/// What the build used on disk, part by part, as it ended; `None` when nothing
/// could be measured. After the build tree's size is recorded, so a kept tree
/// that is a plain directory reports its fresh figure.
async fn disk_usage(
    ctx: &WorkerContext<'_>,
    cache: &Cache,
    job: &JobDescriptor,
) -> Option<aurcache_common::api::builds::DiskUsage> {
    /// The package's caches, measured off the async runtime.
    #[derive(Default)]
    struct CacheSizes {
        sources: Option<u64>,
        build_tree: Option<u64>,
    }

    let build = ctx.chroots.build_usage(ctx.lease).await;
    let (cache, arch, pkgbase) = (cache.clone(), job.arch.clone(), job.pkgbase.clone());
    let keeps_tree = job.persistent_builddir;
    let cached = join_cache_task(
        tokio::task::spawn_blocking(move || CacheSizes {
            sources: cache.source_size(&pkgbase),
            build_tree: keeps_tree
                .then(|| cache.build_tree_size(&arch, &pkgbase))
                .flatten(),
        }),
        "disk usage",
    )
    .await
    .unwrap_or_default();
    let bytes = |b: Option<u64>| b.and_then(|b| i64::try_from(b).ok());
    let usage = aurcache_common::api::builds::DiskUsage {
        chroot: bytes(build.chroot),
        workdir: bytes(build.data),
        sources: bytes(cached.sources),
        build_tree: bytes(cached.build_tree),
    };
    (!usage.is_empty()).then_some(usage)
}

/// Whether a finished build's chroot is worth keeping for inspection: a real
/// failure, not a success, nor one the worker stopped (a cancel, a timeout),
/// nor the fixed one-shot id (whose next run would collide with the kept
/// name).
///
/// Out-of-disk builds are excluded by the caller, which still holds the lease
/// to ask: their chroot is the largest and says the least, since the cause is
/// already known. Out-of-memory failures are kept: small on disk, and the
/// state they died in is the interesting part.
fn should_keep(build_id: i32, report: &CompleteReport, stop: Option<Stop>) -> bool {
    report.outcome == BuildOutcome::Failed
        && stop.is_none()
        && build_id != crate::chroots::ONE_SHOT_BUILD_ID
}

/// The CPUs one build's parallelism is sized to: the smaller of its own limit
/// and the total, since a single build can use no more than either.
fn parallelism_cpus(
    build: &crate::cgroup::BuildLimits,
    total: &crate::cgroup::BuildLimits,
) -> Option<f64> {
    match (build.cpus, total.cpus) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Why a build the OOM killer reached failed, naming the limit that was reached
/// when it was one of the worker's.
fn oom_reason(kills: u64, cause: crate::cgroup::OomCause, cfg: &Config) -> String {
    use crate::cgroup::OomCause;
    let processes = if kills == 1 {
        "a process".to_string()
    } else {
        format!("{kills} processes")
    };
    use crate::chroots::gib;
    match (
        cause,
        cfg.tunables.build_limits.memory_max,
        cfg.tunables.total_build_limits.memory_max,
    ) {
        (OomCause::BuildLimit, Some(bytes), _) => format!(
            "out of memory: the kernel killed {processes} at the build's memory limit of \
             {} (WORKER_BUILD_MEMORY_MAX)",
            gib(bytes)
        ),
        (OomCause::TotalLimit, _, Some(bytes)) => format!(
            "out of memory: the kernel killed {processes} when the builds on this worker \
             together reached {} (WORKER_TOTAL_BUILD_MEMORY_MAX); this build may \
             have been under its own limit",
            gib(bytes)
        ),
        (OomCause::Elsewhere, _, _) => format!(
            "out of memory: the kernel killed {processes} in the build, at a limit outside \
             the worker's own (the machine, or what runs the worker)"
        ),
        // A cause without the limit it names: configuration read at startup
        // cannot disagree with the cgroups it set up, but say something true.
        _ => format!("out of memory: the kernel killed {processes} in the build"),
    }
}

/// Kill the whole build tree, not just makechrootpkg: `cgroup.kill`
/// (recursive over descendants) when the build has a cgroup, else the
/// process-group SIGKILL the `process_group(0)` spawn made possible, and
/// `start_kill` as the last resort. `start_kill` alone would orphan the
/// compilers and whatever the chroot spawned into a systemd-managed scope.
///
/// Each fallback is reported: a kill that only reached part of the tree is
/// what leaves a build's output open past its end.
async fn kill_build(
    child: &mut tokio::process::Child,
    cgroup: Option<&crate::cgroup::BuildCgroup>,
    client: &WorkerClient,
    build_id: i32,
) {
    if let Some(cg) = cgroup {
        match cg.kill() {
            Ok(()) => return,
            Err(e) => {
                let msg = format!(
                    "cgroup.kill failed for build {build_id}: {e:#}; \
                     falling back to the process group"
                );
                tracing::warn!("{msg}");
                report_warning(client, Some(build_id), &msg).await;
            }
        }
    }
    if let Err(e) = kill_process_group(child).await {
        let msg = format!(
            "process-group kill failed for build {build_id}: {e}; \
             falling back to start_kill"
        );
        tracing::warn!("{msg}");
        report_warning(client, Some(build_id), &msg).await;
        let _ = child.start_kill();
    }
}

/// SIGKILL the child's whole process group.
///
/// The build is spawned with `process_group(0)`, so the child is the leader of
/// a fresh group (pgid = pid) and killing the negative pid reaches every
/// descendant that inherited the group — sudo, makechrootpkg, nspawn, the
/// compilers. This is the fallback when no per-build cgroup was prepared; on a
/// systemd host the container may have been handed to a managed scope, which
/// escapes the group, and that is a documented boundary of the kill.
async fn kill_process_group(child: &mut tokio::process::Child) -> std::io::Result<()> {
    let Some(pid) = child.id() else {
        return Ok(()); // Already reaped.
    };
    // SAFETY: a plain kill(2); every argument is a value, nothing borrowed.
    let rc = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::held;
    use std::collections::BTreeMap;

    /// A job of `hello` asking for `ssh_key`.
    fn job_asking_for(ssh_key: Option<&str>) -> JobDescriptor {
        JobDescriptor {
            ssh_key: ssh_key.map(str::to_string),
            ..job("hello", false)
        }
    }

    fn refusal(addr: &str) -> Refusal {
        Refusal {
            addr: addr.parse().unwrap(),
            protocol: "tcp".to_string(),
            port: 3000,
            is_worker_protocol: false,
        }
    }

    /// The setting is named to a build that its server held to the policy
    /// and that was refused more than loopback and the worker protocol,
    /// which the setting does not open; never to one from a server without
    /// the setting.
    #[test]
    fn a_refused_local_address_names_the_setting_when_the_server_has_it() {
        let names_setting = |local_network, refused: &[Refusal]| {
            let job = JobDescriptor {
                local_network,
                ..job("hello", false)
            };
            refusals_message(&job, refused)
                .map(|msg| msg.contains("/package/hello/settings/build_local_network"))
        };
        let lan = [refusal("192.168.1.5")];
        assert_eq!(names_setting(Some(LocalNetwork::Refused), &lan), Some(true));
        assert_eq!(names_setting(None, &lan), Some(false));
        assert_eq!(
            names_setting(Some(LocalNetwork::Refused), &[refusal("127.0.0.1")]),
            Some(false)
        );
        assert_eq!(names_setting(Some(LocalNetwork::Refused), &[]), None);
        let protocol = Refusal {
            is_worker_protocol: true,
            ..refusal("192.168.1.2")
        };
        assert_eq!(
            names_setting(Some(LocalNetwork::Refused), &[protocol]),
            Some(false)
        );
    }

    /// A job from a server older than 0.7.0 reaches the local network, as
    /// builds did with 0.6.0. A newer server's answer holds.
    #[test]
    fn a_job_without_an_answer_reaches_the_local_network() {
        let with = |answer| {
            local_network(&JobDescriptor {
                local_network: answer,
                ..job("hello", false)
            })
        };
        assert_eq!(with(None), LocalNetwork::Reachable);
        assert_eq!(with(Some(LocalNetwork::Reachable)), LocalNetwork::Reachable);
        assert_eq!(with(Some(LocalNetwork::Refused)), LocalNetwork::Refused);
    }

    /// Whether a build from a job of `ssh_key`, on a worker whose default
    /// agent is at `socket`, reaches the agent: through its `makepkg.conf` and
    /// through a mount into its chroot. Both or neither; asserted here.
    fn reaches_agent(socket: &Path, ssh_key: Option<&str>) -> bool {
        let job = job_asking_for(ssh_key);
        let keys = BTreeMap::from([(
            aurcache_common::ssh_key::DEFAULT.to_string(),
            socket.to_path_buf(),
        )]);
        let ssh = ssh_key::offer(&job, &keys, true);
        let agent = ssh.key().map(PathBuf::as_path);
        let staged =
            credentials::stage_for_job(None, &socket.with_extension("secrets"), agent).unwrap();
        let conf = credentials::augment_makepkg_conf("PKGDEST=/output", staged.as_ref());
        let exported = conf.contains("SSH_AUTH_SOCK");
        let mounted = agent_bind(agent).is_some();
        assert_eq!(exported, mounted, "{conf}");
        exported
    }

    /// A build's log gets a line for its own limits that it runs without,
    /// then one for the totals that are missing, and none when nothing is.
    #[test]
    fn a_builds_log_names_the_limits_that_it_runs_without() {
        let dropped = |limit| Dropped {
            limit,
            error: "Permission denied".to_string(),
        };
        let own = [dropped(cgroup::Limit::Cpu)];
        let totals = [dropped(cgroup::Limit::Swap)];
        let lines: Vec<String> = missing_limit_lines(&own, &totals).collect();
        assert_eq!(
            lines,
            [
                cgroup::build_log_line("its CPU limit (Permission denied)"),
                cgroup::build_log_line("the total swap limit (Permission denied)"),
            ]
        );
        assert_eq!(
            missing_limit_lines(&[], &totals).collect::<Vec<_>>(),
            lines[1..]
        );
        assert_eq!(missing_limit_lines(&[], &[]).count(), 0);
    }

    /// A build gets the default agent unless its job names another key, and
    /// one naming a key this worker does not hold gets nothing of it.
    #[test]
    fn a_build_reaches_the_agent_of_the_key_it_is_offered() {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("agent").join("agent.sock");

        assert!(reaches_agent(&socket, None));
        assert!(reaches_agent(&socket, Some("default")));
        assert!(!reaches_agent(&socket, Some("gitlab")));
    }

    /// A build offered a named key has that key's agent bound into its chroot,
    /// and not the default's beside it; one naming nothing has the default's.
    #[test]
    fn a_named_key_binds_its_own_agent_only() {
        let data = Path::new("/var/lib/aurcache-worker");
        let mut keys = BTreeMap::new();
        for name in ["default", "gitlab"] {
            keys.insert(
                name.to_string(),
                crate::agent::key_dir(data, name).join("agent.sock"),
            );
        }
        let bound = |ssh_key| {
            let job = job_asking_for(ssh_key);
            let ssh = ssh_key::offer(&job, &keys, true);
            agent_bind(ssh.key().map(PathBuf::as_path)).map(|bind| bind.host)
        };
        let gitlab = bound(Some("gitlab"));
        assert_eq!(gitlab, Some(crate::agent::key_dir(data, "gitlab")));
        assert_eq!(bound(None), Some(crate::agent::key_dir(data, "default")));
    }

    /// The mount is the agent's directory, read-only at the same path, and only
    /// that.
    #[test]
    fn the_agent_is_mounted_where_it_is() {
        let socket = Path::new("/var/lib/aurcache-worker/agent/default/agent.sock");
        assert_eq!(
            agent_bind(Some(socket)),
            Some(BindMount {
                host: PathBuf::from("/var/lib/aurcache-worker/agent/default"),
                chroot: PathBuf::from("/var/lib/aurcache-worker/agent/default"),
                access: Access::ReadOnly,
            })
        );
        assert_eq!(agent_bind(None), None);
    }

    #[tokio::test]
    async fn an_aborted_job_wipes_its_private_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::new(tmp.path(), crate::cache::CacheLimits::default());
        let packages = cache.pacman_pkg_job("job-1").unwrap();
        let keyring = cache.gnupg_job("job-1").unwrap();
        std::fs::write(packages.join("unfinished.part"), "partial download").unwrap();
        std::fs::write(keyring.join("private"), "private material").unwrap();
        let (started, holding) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _caches = JobCaches {
                cache,
                label: job_label(1),
            };
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        holding.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(5), async {
            while packages.exists() || keyring.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    /// A staged `known_hosts` is bound read-only into the chroot where it was
    /// staged, the path the build's `GIT_SSH_COMMAND` names; nothing is bound
    /// when nothing was staged, whatever the configuration says.
    #[test]
    fn the_staged_known_hosts_is_bound_read_only_where_it_was_staged() {
        let dir = credentials::known_hosts_dir(Path::new("/var/lib/aurcache-worker"));
        let mut credential = StagedCredential {
            git_ssh_command: credentials::git_ssh_command(None),
            agent_socket: PathBuf::from("/var/lib/aurcache-worker/agent/default/agent.sock"),
            host_keys: credentials::HostKeys::FirstUse,
        };
        assert_eq!(known_hosts_bind(&credential), None);

        credential.host_keys =
            credentials::HostKeys::Pinned(dir.join(credentials::KNOWN_HOSTS_FILE));
        assert_eq!(
            known_hosts_bind(&credential),
            Some(BindMount {
                host: dir.clone(),
                chroot: dir,
                access: Access::ReadOnly,
            })
        );
    }

    fn job(pkgbase: &str, persistent_builddir: bool) -> JobDescriptor {
        JobDescriptor {
            build_id: 1,
            pkgbase: pkgbase.to_string(),
            arch: "x86_64".to_string(),
            build_flags: Vec::new(),
            persistent_builddir,
            makepkg_conf: String::new(),
            pacman_conf: String::new(),
            mirrorlist: aurcache_common::worker::MirrorlistOffer::Nothing,
            pgp_keys: Vec::new(),
            vcs_sources: Vec::new(),
            expected_packages: vec![pkgbase.to_string()],
            timeout_secs: None,
            expected_version: "1-1".to_string(),
            ssh_key: None,
            local_network: None,
        }
    }

    /// The cache, and a configuration whose tree budget is `max_bytes`, with
    /// no free-space floor.
    fn tree_budget(tmp: &Path, max_bytes: u64) -> (Cache, Config) {
        let cache = Cache::new(tmp, crate::cache::CacheLimits::default());
        let mut cfg = Config::from_process_env();
        cfg.tunables.builddir_max_bytes = max_bytes;
        cfg.tunables.builddir_min_free = 0;
        (cache, cfg)
    }

    /// A build of a package that keeps no tree still reclaims the trees
    /// others left: here, over a one-byte budget, an idle tree on another
    /// platform goes while a running sibling's stays. The tree the package
    /// kept while it had the setting on is not bound, and stays for reclaim
    /// to weigh like any other.
    #[tokio::test]
    async fn a_build_that_keeps_no_tree_still_reclaims() {
        let tmp = tempfile::tempdir().unwrap();
        let (cache, cfg) = tree_budget(tmp.path(), 1);
        let kept = cache.builddir_tree("x86_64", "off").unwrap();
        let idle = cache.builddir_tree("aarch64", "idle").unwrap();
        let sibling = cache.builddir_tree("aarch64", "sibling").unwrap();
        for tree in [&kept, &idle, &sibling] {
            std::fs::write(tree.join("object.o"), b"compiled").unwrap();
        }

        let in_use = held(&["off", "sibling"]);
        let tree = prepare_build_tree(&cfg, &job("off", false), &cache, in_use).await;
        assert_eq!(tree, None);
        assert!(!idle.exists(), "reclaim ran, on every platform");
        assert!(sibling.exists(), "a running build's tree stays");
        assert!(kept.exists(), "the tree it kept went with the setting");
    }

    /// A package that keeps its tree is given it at `/build/<pkgbase>`, with
    /// what its last build left there, even over budget: its own build has it
    /// in use.
    #[tokio::test]
    async fn a_kept_tree_survives_preparation() {
        let tmp = tempfile::tempdir().unwrap();
        let (cache, cfg) = tree_budget(tmp.path(), 1);
        let marker = cache
            .builddir_tree("x86_64", "kept")
            .unwrap()
            .join("src/object.o");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, b"compiled").unwrap();
        cache.record_builddir_size("x86_64", "kept");

        let tree = prepare_build_tree(&cfg, &job("kept", true), &cache, held(&["kept"])).await;
        assert_eq!(
            tree,
            Some(BindMount {
                host: cache.builddir_tree_path("x86_64", "kept"),
                chroot: Path::new(devtools::BUILDDIR_MOUNT).join("kept"),
                access: Access::ReadWrite,
            })
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"compiled");
    }

    /// Only a failed build that kept its tree discards it. A package with the
    /// setting off keeps the tree it kept while it was on through a failure
    /// too, for reclaim to weigh like any other unused tree.
    #[test]
    fn only_a_failed_build_that_keeps_its_tree_discards_it() {
        assert!(discards_tree(&job("kept", true), false));
        assert!(!discards_tree(&job("kept", true), true));
        assert!(
            !discards_tree(&job("off", false), false),
            "a failure discarded the tree of a package that keeps none"
        );
        assert!(!discards_tree(&job("off", false), true));
    }

    fn with_limits(build: Option<u64>, total: Option<u64>) -> Config {
        let mut cfg = Config::from_process_env();
        cfg.tunables.build_limits.memory_max = build;
        cfg.tunables.total_build_limits.memory_max = total;
        cfg
    }

    /// Each cause names the variable an operator would change, and a kill at the
    /// total says the build itself may not have been over anything.
    #[test]
    fn an_oom_reason_names_the_limit_that_was_reached() {
        use crate::cgroup::OomCause;
        let cfg = with_limits(Some(8 << 30), Some(48 << 30));

        let own = oom_reason(1, OomCause::BuildLimit, &cfg);
        assert!(own.contains("a process"), "{own}");
        assert!(own.contains("8.0 GiB (WORKER_BUILD_MEMORY_MAX)"), "{own}");

        let total = oom_reason(3, OomCause::TotalLimit, &cfg);
        assert!(total.contains("3 processes"), "{total}");
        assert!(
            total.contains("48.0 GiB (WORKER_TOTAL_BUILD_MEMORY_MAX)"),
            "{total}"
        );
        assert!(total.contains("under its own limit"), "{total}");

        let elsewhere = oom_reason(1, OomCause::Elsewhere, &cfg);
        assert!(!elsewhere.contains("WORKER_"), "{elsewhere}");
    }

    /// Kept: a real failure, including an OOM kill. Not kept: a success, a
    /// cancel, a timeout, or the one-shot id. (Out-of-disk is excluded by the
    /// caller, which still holds the lease to ask.)
    #[test]
    fn only_real_failures_are_keepable() {
        use aurcache_worker_core::protocol::{Timeout, TimeoutSource};
        use aurcache_worker_core::report::Exit;

        let secs = Duration::from_secs(60);
        let exited = |code| report::ended(None, secs, Exit::Code(code));
        assert!(should_keep(7, &exited(1), None));
        assert!(should_keep(7, &exited(137), None));
        // The package's own 124 is a failure like any other.
        assert!(should_keep(7, &exited(124), None));
        assert!(!should_keep(7, &exited(0), None));

        let canceled = Some(Stop::Canceled);
        assert!(!should_keep(
            7,
            &report::ended(canceled, secs, Exit::Code(1)),
            canceled
        ));
        let timed_out = Some(Stop::TimedOut(Timeout {
            limit: secs,
            set_by: TimeoutSource::Server,
        }));
        assert!(!should_keep(
            7,
            &report::ended(timed_out, secs, Exit::Signal),
            timed_out
        ));
        assert!(!should_keep(
            crate::chroots::ONE_SHOT_BUILD_ID,
            &exited(1),
            None
        ));
    }

    /// A finished blocking task hands its value through; a panicking one
    /// comes back as `None` (and logs) rather than failing the job — the
    /// whole point of routing the joins through one helper.
    #[tokio::test]
    async fn join_cache_task_passes_values_and_absorbs_panics() {
        let ok = join_cache_task(tokio::task::spawn_blocking(|| 40 + 2), "test").await;
        assert_eq!(ok, Some(42));
        let dead: Option<i32> = join_cache_task(
            tokio::task::spawn_blocking(|| panic!("deliberate test panic")),
            "test",
        )
        .await;
        assert_eq!(dead, None);
    }

    #[test]
    fn parallelism_follows_the_tighter_cpu_limit() {
        use crate::cgroup::BuildLimits;
        let cpus = |c: Option<f64>| BuildLimits {
            cpus: c,
            ..BuildLimits::default()
        };
        assert_eq!(
            parallelism_cpus(&cpus(Some(8.0)), &cpus(Some(6.0))),
            Some(6.0)
        );
        assert_eq!(
            parallelism_cpus(&cpus(Some(4.0)), &cpus(Some(6.0))),
            Some(4.0)
        );
        assert_eq!(parallelism_cpus(&cpus(None), &cpus(Some(6.0))), Some(6.0));
        assert_eq!(parallelism_cpus(&cpus(None), &cpus(None)), None);
    }

    /// The build user is not the worker's user; makepkg can only rewrite the
    /// PKGBUILD for a `pkgver()` check where the extracted tree is writable.
    #[tokio::test]
    async fn make_source_writable_opens_the_tree() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let pkgdir = tmp.path().join("pkg");
        std::fs::create_dir_all(pkgdir.join("sub")).unwrap();
        std::fs::write(pkgdir.join("PKGBUILD"), b"pkgname=x").unwrap();
        std::fs::write(pkgdir.join("sub/data"), b"x").unwrap();
        // As tar::unpack leaves them: 0755 dirs, 0644 files.
        std::fs::set_permissions(&pkgdir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(
            pkgdir.join("PKGBUILD"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();

        make_source_writable(&pkgdir).await.unwrap();

        for path in [&pkgdir, &pkgdir.join("sub"), &pkgdir.join("PKGBUILD")] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o222,
                0o222,
                "{} must be writable by all",
                path.display()
            );
        }
    }
}
