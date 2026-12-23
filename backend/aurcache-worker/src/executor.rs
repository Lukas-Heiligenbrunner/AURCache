//! The `devtools` chroot executor.
//!
//! Owns the state that spans concurrent builds on this worker ([`Shared`]):
//! among it the pkgbases with a live `SRCDEST`, which the cache
//! garbage-collector must not evict out from under a sibling build and which
//! no two builds may fetch into at once.

use anyhow::Result;
use aurcache_common::worker::CompleteReport;
use aurcache_common::worker_config::EffectiveSource;
use aurcache_worker_core::client::WorkerClient;
use aurcache_worker_core::executor::{ClaimedJob, Executor};
use aurcache_worker_core::live::Live;
use aurcache_worker_core::settings::WorkerSettings;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::agent::NamedKeysGate;
use crate::build_firewall::{BuildNetwork, Mode, RETRY_EVERY, ServerHosts, Table};
use crate::cache::{Cache, CacheLimits};
use crate::cgroup::{self, BuildLimits, CGROUP_FIX, Dropped, Hierarchy, LIMITS_LINK, Limit, Scope};
use crate::chroots::Chroots;
use crate::config::{Config, Tunables};
use crate::job;
use crate::repo_db::RepoDbs;
use crate::settings::keys;
use crate::srcdest_lock::SrcdestLocks;

/// Every limit key, per build and in total.
const LIMIT_KEYS: [&str; 6] = [
    keys::BUILD_MEMORY_MAX,
    keys::BUILD_SWAP_MAX,
    keys::BUILD_CPUS,
    keys::TOTAL_BUILD_MEMORY_MAX,
    keys::TOTAL_BUILD_SWAP_MAX,
    keys::TOTAL_BUILD_CPUS,
];
const CPU_KEYS: [&str; 2] = [keys::BUILD_CPUS, keys::TOTAL_BUILD_CPUS];

/// State that spans the concurrent builds on this worker.
///
/// Shared with every job rather than rebuilt per job, because each part has
/// to see all of them: the cache garbage-collector must know which `SRCDEST`
/// directories are live, the chroots must know which copies are, and what
/// was learnt of the package cache and the repository is worth keeping
/// from one build to the next.
pub struct Shared {
    /// Who holds which pkgbase's `SRCDEST`. Both the right to fetch into one
    /// and the record that stops the garbage-collector evicting it; see
    /// [`crate::srcdest_lock`].
    pub srcdest: Arc<SrcdestLocks>,
    /// Where a build gets its chroot, and gives it back.
    pub chroots: Chroots,
    /// The caches, with what has been verified of the package cache.
    cache: Cache,
    /// The repository databases fetched so far, for conditional fetches.
    pub repo_dbs: RepoDbs,
    /// The SSH keys this worker holds for builds, by name: the socket of the
    /// agent it started, as the default key, or none.
    pub ssh_keys: BTreeMap<String, PathBuf>,
    /// Asked before each build when some of those are named keys, which a
    /// build is offered only while it holds.
    pub named_keys_gate: Option<NamedKeysGate>,
}

impl Shared {
    /// Set up, with nothing open yet (see [`Chroots::open`]), holding
    /// `ssh_keys` for builds, the named ones behind `named_keys_gate`.
    #[must_use]
    pub fn new(
        cfg: &Config,
        ssh_keys: BTreeMap<String, PathBuf>,
        named_keys_gate: Option<NamedKeysGate>,
    ) -> Self {
        let tunables = &cfg.tunables;
        Self {
            srcdest: SrcdestLocks::new(),
            chroots: Chroots::new(
                cfg.pool_config(),
                tunables.chroot_refresh_interval,
                tunables.keep_failed,
                cfg.cache_owner(),
            ),
            cache: Cache::new(&cfg.cache_dir, tunables.cache),
            repo_dbs: RepoDbs::default(),
            ssh_keys,
            named_keys_gate,
        }
    }

    /// Whether a build may be offered a named key now: always, unless the
    /// gate has closed, the sandbox, asked again, no longer keeping builds
    /// from the agents or not answering.
    pub async fn named_keys_held(&self) -> bool {
        match &self.named_keys_gate {
            None => true,
            Some(gate) => gate.holds().await,
        }
    }

    /// The caches with `limits` in force, made in the pool once it is open.
    pub async fn cache(&self, limits: CacheLimits) -> Cache {
        self.cache
            .clone()
            .with_limits(limits)
            .with_volumes(self.chroots.cache_volumes().await)
    }
}

/// Builds each package in its own `devtools` chroot copy.
pub struct ChrootExecutor {
    /// The configuration in force. Each job takes the one current when it
    /// starts and keeps it: a build keeps the limits it started with, because
    /// a build sized for one limit and killed by another is worse than
    /// waiting for the next build.
    cfg: Live<Config>,
    shared: Arc<Shared>,
    /// The prepared cgroup subtree each build's cgroup is created under, so
    /// `memory.peak` reports one build rather than the worker and its siblings.
    ///
    /// `None` where the subtree could not be prepared. Then the network policy
    /// cannot be applied, and builds report no memory figure, which the page
    /// shows as unknown.
    cgroups: Option<Hierarchy>,
    /// What builds may connect to, matched on their cgroups under
    /// [`Self::cgroups`].
    network: BuildNetwork,
    /// When to say again why this worker takes no builds, when it declines
    /// them for the network policy.
    declining: Reminder,
    /// When to try again to put the network policy in place, after a cause
    /// that can go away by itself.
    retrying: Reminder,
}

/// How often a worker that takes no builds says why, beyond its startup
/// log: it stays online, and only its log tells why builds go elsewhere.
const DECLINING_EVERY: Duration = Duration::from_secs(600);

/// Something said once, to say again at most once per `every`.
struct Reminder {
    every: Duration,
    last: Mutex<Instant>,
}

impl Reminder {
    /// One last said at `said`.
    const fn new(every: Duration, said: Instant) -> Self {
        Self {
            every,
            last: Mutex::new(said),
        }
    }

    /// Whether it is time to say it again, as of `now`. When it is, the next
    /// time counts from `now`.
    fn due(&self, now: Instant) -> bool {
        let mut last = self
            .last
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if now.saturating_duration_since(*last) < self.every {
            return false;
        }
        *last = now;
        true
    }
}

impl ChrootExecutor {
    /// Async because it settles how chroots are made before any job arrives:
    /// the answer needs a real mount to be sure of, and finding out per build
    /// would mean a warning per build on a filesystem that cannot do it.
    ///
    /// `worker_id`, the identity's fingerprint, names its nftables table;
    /// `server` names the hosts that builds are refused, except for the
    /// repository.
    ///
    /// Builds are offered only `ssh_keys`, never an agent this process's
    /// environment names, and the named ones only while `named_keys_gate`
    /// holds.
    pub async fn new(
        cfg: Config,
        worker_id: &str,
        server: ServerHosts,
        ssh_keys: BTreeMap<String, PathBuf>,
        named_keys_gate: Option<NamedKeysGate>,
    ) -> Self {
        let cgroups = prepare_cgroups(&cfg.tunables);
        if cgroups.is_none() {
            log_no_limits(&cfg.tunables);
        }
        // After the hierarchy, whose `builds/` the rules match, and before any
        // job can be claimed.
        let network = BuildNetwork::install(
            Mode::from_env(),
            Table::for_worker(worker_id),
            cgroups.as_ref(),
            server,
        );
        let shared = Arc::new(Shared::new(&cfg, ssh_keys, named_keys_gate));
        // Before anything can claim work: no build of ours is running yet, so
        // whatever a build left in the pool belongs to a run that is over.
        if shared.chroots.open().await.is_ok() {
            let cleared = shared
                .chroots
                .sweep(&std::collections::HashSet::new())
                .await;
            if cleared > 0 {
                tracing::info!("removed {cleared} build(s) a previous run left in the pool");
            }
        }
        Self {
            cfg: Live::new(cfg),
            shared,
            cgroups,
            network,
            // The policy's startup log says it first.
            declining: Reminder::new(DECLINING_EVERY, Instant::now()),
            retrying: Reminder::new(RETRY_EVERY, Instant::now()),
        }
    }

    /// The limits in `settings` this machine cannot enforce, with why.
    ///
    /// Only the server's values are refused, and the previous value stands,
    /// so that the server shows that they do not hold. A limit pinned in the
    /// machine's own environment that cannot be enforced is left out of each
    /// build, whose log says so.
    fn unenforceable(
        &self,
        settings: &WorkerSettings,
        next: &Tunables,
    ) -> BTreeMap<String, String> {
        let Some(hierarchy) = &self.cgroups else {
            return refusals(
                settings,
                &LIMIT_KEYS,
                "this worker has no cgroup to enforce build limits in (see its startup log)",
            );
        };
        if (next.build_limits.cpus.is_some() || next.total_build_limits.cpus.is_some())
            && let Err(e) = hierarchy.enable_cpu()
        {
            return refusals(
                settings,
                &CPU_KEYS,
                &format!("the cpu controller cannot be enabled on this worker: {e:#}"),
            );
        }
        BTreeMap::new()
    }
}

/// The server's values among `keys`, refused for `why`.
///
/// Only a value that sets a limit: one that removes a limit asks nothing of
/// the machine, so there is nothing about it to refuse.
fn refusals(settings: &WorkerSettings, keys: &[&str], why: &str) -> BTreeMap<String, String> {
    keys.iter()
        .filter(|key| {
            settings.source(key) == Some(EffectiveSource::Server) && settings.raw(key).is_some()
        })
        .map(|key| ((*key).to_string(), why.to_string()))
        .collect()
}

/// The server's totals to refuse, with why, when the `dropped` ones could not
/// be applied: those whose value changed from `running` to `delivered`. A
/// total pinned in the environment, or one that the server did not change,
/// is not refused, and builds run without it.
fn refused_totals(
    settings: &WorkerSettings,
    dropped: &[Dropped],
    running: &BuildLimits,
    delivered: &BuildLimits,
) -> BTreeMap<String, String> {
    dropped
        .iter()
        .filter(|d| d.limit.is_changed(running, delivered))
        .flat_map(|d| {
            let why = format!(
                "the total could not be applied on this worker: {}",
                cgroup::describe_missing(Scope::Total, std::slice::from_ref(d))
            );
            refusals(settings, &[total_key(d.limit)], &why)
        })
        .collect()
}

/// The setting of the total `limit`.
const fn total_key(limit: Limit) -> &'static str {
    match limit {
        Limit::Memory => keys::TOTAL_BUILD_MEMORY_MAX,
        Limit::Swap => keys::TOTAL_BUILD_SWAP_MAX,
        Limit::Cpu => keys::TOTAL_BUILD_CPUS,
    }
}

/// The cgroup subtree builds run under, prepared once, at startup: the
/// hierarchy has to be rearranged before any build runs, and rearranging it
/// per build would move the worker repeatedly.
///
/// `None` where it cannot be prepared. Limits that it cannot take are left
/// out, with a warning.
fn prepare_cgroups(tunables: &Tunables) -> Option<Hierarchy> {
    let (limits, total) = (&tunables.build_limits, &tunables.total_build_limits);
    let hierarchy = match Hierarchy::prepare() {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(
                "No per-build cgroup ({e:#}): builds report no peak memory, and the build \
                 network policy cannot be applied. {CGROUP_FIX} See {LIMITS_LINK}"
            );
            return None;
        }
    };
    let applied = apply_limits(&hierarchy, limits, total);
    if !(limits.is_empty() && total.is_empty()) {
        log_limits(&applied);
    }
    Some(hierarchy)
}

/// The limits that builds run under.
#[derive(Debug, PartialEq)]
struct Applied {
    /// Each build's.
    build: BuildLimits,
    /// All builds' together.
    total: BuildLimits,
}

/// Enable what each build's `limits` need on `hierarchy`, and put the `total`
/// on it. Limits that it cannot take are left out, with a warning.
fn apply_limits(hierarchy: &Hierarchy, limits: &BuildLimits, total: &BuildLimits) -> Applied {
    let mut build = *limits;
    // Each build enables it again, but this says so once, up front.
    if limits.cpus.is_some()
        && let Err(e) = hierarchy.enable_cpu()
    {
        let dropped = Dropped {
            limit: Limit::Cpu,
            error: format!("{e:#}"),
        };
        tracing::warn!(
            "Each build runs without {}. {CGROUP_FIX} See {LIMITS_LINK}",
            cgroup::describe_missing(Scope::Build, &[dropped])
        );
        build = build.without(Limit::Cpu);
    }
    // Always applied, set or not: `builds/` outlives the worker, and a
    // total removed from the configuration has to be taken off it
    // rather than left from the previous run.
    let dropped = hierarchy.apply_total(total);
    if dropped.is_empty() {
        return Applied {
            build,
            total: *total,
        };
    }
    let missing = cgroup::describe_missing(Scope::Total, &dropped);
    if total.is_empty() {
        tracing::warn!(
            "could not clear the total build limits that an earlier run set: {missing}. \
             {CGROUP_FIX} See {LIMITS_LINK}"
        );
    } else {
        tracing::warn!(
            "WORKER_TOTAL_BUILD_* limits are set, but builds run without {missing}. \
             {CGROUP_FIX} See {LIMITS_LINK}"
        );
    }
    Applied {
        build,
        total: dropped
            .iter()
            .fold(*total, |total, d| total.without(d.limit)),
    }
}

/// Say, once at startup, what limits builds run under.
fn log_limits(applied: &Applied) {
    let describe = |l: &BuildLimits| {
        let gib =
            |bytes: Option<u64>| bytes.map_or_else(|| "unlimited".to_string(), crate::chroots::gib);
        format!(
            "memory {}, swap {}, CPUs {}",
            gib(l.memory_max),
            gib(l.swap_max),
            l.cpus
                .map_or_else(|| "unlimited".to_string(), |c| c.to_string()),
        )
    };
    tracing::info!(
        "Build limits: each build {}; all builds together {}",
        describe(&applied.build),
        describe(&applied.total),
    );
}

/// Say, once at startup, that builds run without the limits that `tunables`
/// set, on a worker without a cgroup per build.
fn log_no_limits(tunables: &Tunables) {
    if tunables.build_limits.is_empty() && tunables.total_build_limits.is_empty() {
        return;
    }
    tracing::warn!(
        "build resource limits (WORKER_BUILD_* or WORKER_TOTAL_BUILD_*) are set, but there \
         is no cgroup per build to enforce them in: builds run without them. {CGROUP_FIX} \
         See {LIMITS_LINK}"
    );
}

impl Executor for ChrootExecutor {
    const KIND: &'static str = "chroot";

    async fn run_job(
        &self,
        client: Arc<WorkerClient>,
        claimed: ClaimedJob,
    ) -> Result<CompleteReport> {
        // Taken before building, and held until the report is on its way: it
        // is what protects this job's own SRCDEST (and every sibling's) from
        // the cache GC that runs at each job's start, and what keeps a second
        // build of the same pkgbase -- another platform of it -- from fetching
        // into the same directory meanwhile. Anything that reads what this
        // build used belongs inside this scope, while the sources still say
        // what they said.
        let _srcdest = self.shared.srcdest.acquire(&claimed.job.pkgbase).await;

        // Once, here: everything this build does reads this copy.
        let cfg = self.cfg.current();
        let machine = job::Machine {
            cgroups: self.cgroups.as_ref(),
            network: &self.network,
        };
        job::run_job(&cfg, machine, &client, &claimed, &self.shared).await
    }

    async fn ready_for_work(&self, claimed: usize) -> bool {
        if claimed == 0 && self.retrying.due(Instant::now()) {
            self.network.retry().await;
        }
        // Every build would be refused: claiming one only fails it, and keeps
        // it from a worker that could build it.
        if let Some(reason) = self.network.declining_reason().await {
            if self.declining.due(Instant::now()) {
                tracing::error!("not taking builds: {reason}");
            }
            return false;
        }
        let build_limit = self.cfg.current().tunables.build_disk_max;
        self.shared
            .chroots
            .ready_for_work(build_limit, claimed)
            .await
    }

    fn describe_self(&self) -> String {
        format!(
            "devtools chroot ({})",
            self.cfg.current().chroot_dir.display()
        )
    }

    /// Take delivered values: refuse the limits this machine cannot enforce,
    /// put new totals on the builds' cgroup at once, and keep the rest for the
    /// next build.
    async fn reconfigure(
        &self,
        settings: WorkerSettings,
        previous: &WorkerSettings,
    ) -> WorkerSettings {
        let current = self.cfg.current();
        let mut settings = settings;
        let mut next = current.with_settings(&settings);

        let refused = self.unenforceable(&settings, &next.tunables);
        if !refused.is_empty() {
            tracing::warn!("refusing build limits from the server: {refused:?}");
            settings = settings.refused(&refused, previous);
            next = current.with_settings(&settings);
        }

        // Totals bound what the builds already running use between them, so
        // they go on now rather than with the next build -- including a lower
        // one, which is what an operator asked for even when the running
        // builds are over it.
        let total = &next.tunables.total_build_limits;
        if *total != current.tunables.total_build_limits
            && let Some(hierarchy) = &self.cgroups
        {
            let dropped = hierarchy.apply_total(total);
            if !dropped.is_empty() {
                tracing::warn!(
                    "could not apply the delivered total build limits: {}. {CGROUP_FIX} See \
                     {LIMITS_LINK}",
                    cgroup::describe_missing(Scope::Total, &dropped)
                );
                let running = &current.tunables.total_build_limits;
                let refused = refused_totals(&settings, &dropped, running, total);
                if !refused.is_empty() {
                    settings = settings.refused(&refused, previous);
                    next = current.with_settings(&settings);
                    // Puts the refused totals back as they were. Builds learn
                    // from the hierarchy what this misses.
                    hierarchy.apply_total(&next.tunables.total_build_limits);
                }
            }
        }

        let tunables = &next.tunables;
        // Like the memory totals, the disk total bounds the builds already
        // running, so it goes on now.
        if tunables.disk_max != current.tunables.disk_max
            && let Err(e) = self.shared.chroots.set_total(tunables.disk_max).await
        {
            tracing::warn!("could not apply the delivered WORKER_DISK_MAX ({e:#})");
        }
        self.shared
            .chroots
            .set_interval(tunables.chroot_refresh_interval);
        self.shared.chroots.set_keep_failed(tunables.keep_failed);
        self.cfg.replace(next);
        settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker whose cpu controller cannot be enabled keeps its cgroups and
    /// the memory limits, and its startup log says what applies.
    #[test]
    fn limits_that_cannot_be_applied_leave_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = crate::cgroup::tests::without_cpu(tmp.path());
        let limits = BuildLimits {
            memory_max: Some(1 << 30),
            swap_max: Some(0),
            cpus: Some(2.0),
        };
        let applied = apply_limits(&hierarchy, &limits, &limits);
        let memory = limits.without(Limit::Cpu);
        assert_eq!(
            applied,
            Applied {
                build: memory,
                total: memory,
            }
        );
        assert_eq!(
            hierarchy
                .missing_totals()
                .iter()
                .map(|d| d.limit)
                .collect::<Vec<_>>(),
            [Limit::Cpu]
        );
        let created = hierarchy.for_build(1, &limits).unwrap();
        assert_eq!(
            created.dropped.iter().map(|d| d.limit).collect::<Vec<_>>(),
            [Limit::Cpu]
        );
    }

    /// Settings with the `server`'s values, over a clean environment.
    fn from_server(server: &[(&str, &str)]) -> WorkerSettings {
        let snapshot = aurcache_common::worker_config::ConfigSnapshot {
            revision: "r1".to_string(),
            settings: server
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect(),
        };
        WorkerSettings::from_env(crate::settings::chroot_settings()).with_snapshot(&snapshot)
    }

    fn dropped(limit: Limit) -> Dropped {
        Dropped {
            limit,
            error: "Permission denied".to_string(),
        }
    }

    /// Of the delivered totals, only the server's that failed and that it
    /// changed are refused; the others stay.
    #[test]
    fn only_the_totals_that_failed_are_refused() {
        let settings = from_server(&[
            (keys::TOTAL_BUILD_MEMORY_MAX, "1G"),
            (keys::TOTAL_BUILD_CPUS, "2"),
        ]);
        let running = BuildLimits::default();
        let delivered = BuildLimits {
            memory_max: Some(1 << 30),
            swap_max: Some(0),
            cpus: Some(2.0),
        };
        let refused = refused_totals(&settings, &[dropped(Limit::Cpu)], &running, &delivered);
        assert_eq!(
            refused.keys().collect::<Vec<_>>(),
            [keys::TOTAL_BUILD_CPUS],
            "{refused:?}"
        );
        assert!(
            refused[keys::TOTAL_BUILD_CPUS].ends_with("the total CPU limit (Permission denied)"),
            "{refused:?}"
        );
        // The swap limit that comes with the memory limit is not the
        // server's: the memory limit holds without it.
        let refused = refused_totals(&settings, &[dropped(Limit::Swap)], &running, &delivered);
        assert!(refused.is_empty(), "{refused:?}");
        // A CPU limit that the server did not change is not refused.
        let running = BuildLimits {
            cpus: Some(2.0),
            ..BuildLimits::default()
        };
        let both = [dropped(Limit::Memory), dropped(Limit::Cpu)];
        let refused = refused_totals(&settings, &both, &running, &delivered);
        assert_eq!(
            refused.keys().collect::<Vec<_>>(),
            [keys::TOTAL_BUILD_MEMORY_MAX],
            "{refused:?}"
        );
        // Nor is a limit that the server does not set.
        let refused = refused_totals(&from_server(&[]), &both, &running, &delivered);
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[test]
    fn a_reminder_is_due_once_per_interval_after_it_was_said() {
        let start = Instant::now();
        let reminder = Reminder::new(Duration::from_secs(600), start);
        assert!(!reminder.due(start));
        assert!(!reminder.due(start + Duration::from_secs(599)));
        assert!(reminder.due(start + Duration::from_secs(600)));
        assert!(!reminder.due(start + Duration::from_secs(601)));
        assert!(reminder.due(start + Duration::from_secs(1200)));
    }
}
