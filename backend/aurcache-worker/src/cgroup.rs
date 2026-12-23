//! A cgroup per build: its peak memory, its limits, and how it is killed.
//!
//! cgroup v2 records `memory.peak` for a cgroup and everything in it, so giving
//! each build its own answers "how much did this build need" exactly, with no
//! sampling and nothing to poll. The build is a tree -- `makechrootpkg` runs
//! `systemd-nspawn` runs `makepkg` runs one compiler per core -- and every
//! descendant inherits the cgroup its parent was placed in, so one number
//! covers all of them. The same property makes it the place for the build's
//! `memory.max`/`cpu.max` ([`BuildLimits`]) and for `cgroup.kill`.
//!
//! ## Layout
//!
//! ```text
//! <the worker's cgroup>/        e.g. system.slice/aurcache-worker.service
//! ├── worker/                   the worker process itself
//! └── builds/                   every build together: the total limits
//!     ├── build-1010/           one build: its own limits
//!     └── build-1011/
//! ```
//!
//! cgroup limits nest: `builds/`'s `memory.max` caps the sum of the builds
//! under it, and each build's own `memory.max` still applies to that build.
//! Putting the total on `builds/` rather than on the worker's cgroup keeps the
//! worker process out of it, so reaching the total can only ever kill a build,
//! and it tells the two limits apart afterwards (see [`OomCause`]).
//!
//! ## Why the worker has to prepare its own hierarchy
//!
//! cgroup v2 refuses to enable a controller in `cgroup.subtree_control` while
//! processes sit directly in that cgroup (`EBUSY`), and both deployments hand
//! the worker a cgroup it is already running in. So at startup the worker moves
//! itself into a leaf and enables `memory` for its siblings -- the standard
//! delegation dance, and what systemd's own documentation tells a delegated
//! service to do.
//!
//! Both supported deployments can do this:
//!
//!  * **The container images** run privileged, which `mkarchroot` and
//!    `arch-nspawn` already require, and that makes `/sys/fs/cgroup` writable.
//!  * **A native install** runs under `aurcache-worker.service`, which sets
//!    `Delegate=yes` so systemd hands the subtree over rather than managing it.
//!
//! Where the hierarchy cannot be prepared, builds report no figure, and the
//! network policy, which matches builds on their cgroups, cannot be applied:
//! builds run without it, unless `WORKER_BUILD_FIREWALL=required` has the
//! worker take none. Limits are best effort: where they cannot be applied,
//! builds run without them, and their logs say so.

use anyhow::{Context, Result, bail};
use std::fs;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// Where cgroup v2 is mounted. Fixed by convention and by systemd.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The leaf the worker moves itself into so its own cgroup can host children.
const SELF_LEAF: &str = "worker";

/// What gives a worker a cgroup subtree of its own, which the builds' limits
/// and the build network policy need.
pub const CGROUP_FIX: &str = "Run the worker's container with `privileged: true`, or set \
     `Delegate=yes` on a native worker's unit. The host must use cgroup v2.";

/// The documentation of the build limits.
pub const LIMITS_LINK: &str =
    "https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/split-chroot#resource-limits";

/// The line that the log of a build gets when it runs without `what`, such as
/// [`describe_missing`] names it, with the fix and the link.
#[must_use]
pub fn build_log_line(what: &str) -> String {
    format!("[worker] limits: this build runs without {what}. {CGROUP_FIX} See {LIMITS_LINK}\n")
}

/// One limit, which one file of a cgroup holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    /// `memory.max`.
    Memory,
    /// `memory.swap.max`.
    Swap,
    /// `cpu.max`.
    Cpu,
}

impl Limit {
    const ALL: [Self; 3] = [Self::Memory, Self::Swap, Self::Cpu];

    /// Whether `limits` sets it.
    #[must_use]
    pub const fn is_set(self, limits: &BuildLimits) -> bool {
        match self {
            Self::Memory => limits.memory_max.is_some(),
            Self::Swap => limits.swap_max.is_some(),
            Self::Cpu => limits.cpus.is_some(),
        }
    }

    /// Whether `after` gives it another value than `before`.
    #[must_use]
    pub fn is_changed(self, before: &BuildLimits, after: &BuildLimits) -> bool {
        match self {
            Self::Memory => before.memory_max != after.memory_max,
            Self::Swap => before.swap_max != after.swap_max,
            Self::Cpu => before.cpus != after.cpus,
        }
    }
}

impl std::fmt::Display for Limit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Memory => "memory",
            Self::Swap => "swap",
            Self::Cpu => "CPU",
        })
    }
}

/// A limit that a cgroup could not take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dropped {
    pub limit: Limit,
    /// Why, as the kernel or the filesystem said it.
    pub error: String,
}

/// Whose limits: one build's, or all builds' together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Build,
    Total,
}

/// The `dropped` limits of `scope`, as a build runs without them: `its CPU
/// limit (why)`, `the total swap limit (why)`.
#[must_use]
pub fn describe_missing(scope: Scope, dropped: &[Dropped]) -> String {
    let owner = match scope {
        Scope::Build => "its",
        Scope::Total => "the total",
    };
    dropped
        .iter()
        .map(|d| format!("{owner} {} limit ({})", d.limit, d.error))
        .collect::<Vec<_>>()
        .join(" and ")
}

/// A new build's cgroup, and the limits that it could not take.
pub struct Created {
    pub cgroup: BuildCgroup,
    /// Left out: the build runs without them.
    pub dropped: Vec<Dropped>,
}

/// Why a build's cgroup did not come out of one attempt.
enum Attempt {
    /// One limit could not be applied.
    Limit(Dropped),
    /// The cgroup itself could not be made.
    Cgroup(anyhow::Error),
}

/// The cgroup holding every build, where the total limits go.
const BUILDS_DIR: &str = "builds";

/// The prepared cgroup the worker creates each build's cgroup under.
#[derive(Clone)]
pub struct Hierarchy {
    /// The worker's own cgroup, holding [`SELF_LEAF`] and [`BUILDS_DIR`].
    base: PathBuf,
    /// `base/builds`, the parent of every build's cgroup.
    builds: PathBuf,
    /// The totals that the last [`Self::apply_total`] set but could not
    /// apply.
    missing_totals: Arc<Mutex<Vec<Dropped>>>,
}

impl Hierarchy {
    /// Move this process into a leaf and enable the memory controller for its
    /// siblings, so a per-build cgroup can be created and measured.
    ///
    /// Idempotent: a worker that restarts into an already-prepared hierarchy
    /// finds the controller enabled and only re-parents itself.
    pub fn prepare() -> Result<Self> {
        let base = own_cgroup_dir()?;

        // Nothing can be enabled while this cgroup holds processes, so the move
        // has to come first -- including this process, which is why the leaf
        // exists at all.
        let leaf = base.join(SELF_LEAF);
        fs::create_dir_all(&leaf).with_context(|| format!("creating {}", leaf.display()))?;
        for pid in read_procs(&base.join("cgroup.procs"))? {
            // Best-effort per pid: a process that exits between the read and
            // the write is gone, which is the outcome the move wanted anyway.
            let _ = fs::write(leaf.join("cgroup.procs"), pid.to_string());
        }

        let builds = base.join(BUILDS_DIR);
        let hierarchy = Self::at(base, builds);
        enable_controller(&hierarchy.base, "memory")?;
        // In this order: a controller can only be enabled for `builds/`'s
        // children once `builds/` itself has it from the level above.
        fs::create_dir_all(&hierarchy.builds)
            .with_context(|| format!("creating {}", hierarchy.builds.display()))?;
        enable_controller(&hierarchy.builds, "memory")?;
        Ok(hierarchy)
    }

    /// The hierarchy of the worker's cgroup `base`, its builds under `builds`.
    pub(crate) fn at(base: PathBuf, builds: PathBuf) -> Self {
        Self {
            base,
            builds,
            missing_totals: Arc::default(),
        }
    }

    /// Enable the `cpu` controller for the builds, which `cpu.max` needs.
    ///
    /// Only when a CPU limit is configured, and not as part of [`Self::prepare`]:
    /// with the controller on, builds compete by cgroup rather than by process,
    /// so a `-j24` build and a single-threaded one get equal time under
    /// contention. That is right when builds are capped anyway and a change
    /// nobody asked for when they are not.
    pub fn enable_cpu(&self) -> Result<()> {
        // Both levels: `builds/` needs it for a total `cpu.max`, and each build
        // needs `builds/` to pass it down for its own.
        enable_controller(&self.base, "cpu")?;
        enable_controller(&self.builds, "cpu")
    }

    /// Apply the limits for all builds together, on `builds/`, each apart
    /// from the others.
    ///
    /// At startup, and again whenever the server delivers different totals:
    /// they bound what the builds already running use between them, so a
    /// change takes effect at once. Unset limits are written as `max`, so
    /// removing one really removes it rather than leaving the previous value
    /// in place.
    ///
    /// Returns what could not be written, unset limits included. The set
    /// ones are [`Self::missing_totals`] until the next call.
    pub fn apply_total(&self, limits: &BuildLimits) -> Vec<Dropped> {
        let dropped: Vec<Dropped> = Limit::ALL
            .into_iter()
            .filter_map(|limit| {
                let applied = if limit == Limit::Cpu && limits.cpus.is_some() {
                    self.enable_cpu()
                } else {
                    Ok(())
                };
                let applied = applied
                    .and_then(|()| write_limit(&self.builds, limits, limit, UnsetLimit::Reset));
                let error = format!("{:#}", applied.err()?);
                Some(Dropped { limit, error })
            })
            .collect();
        *self
            .missing_totals
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = dropped
            .iter()
            .filter(|d| d.limit.is_set(limits))
            .cloned()
            .collect();
        dropped
    }

    /// The totals that are set but not applied, which builds run without.
    #[must_use]
    pub fn missing_totals(&self) -> Vec<Dropped> {
        self.missing_totals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// How many times the total memory limit has been reached, from
    /// `builds/memory.events.local`: the local file, because the hierarchical
    /// one also counts every build reaching its own limit.
    ///
    /// Cumulative for as long as `builds/` exists, so a build compares the value
    /// from its start with the one from its end.
    #[must_use]
    pub fn total_ooms(&self) -> Option<u64> {
        let raw = fs::read_to_string(self.builds.join("memory.events.local")).ok()?;
        parse_event(&raw, "oom")
    }

    /// Where `builds/` is, as the network policy names it; see [`CgroupName`].
    #[must_use]
    pub fn builds_name(&self) -> Option<CgroupName> {
        CgroupName::of(&self.builds)
    }

    /// `builds/` itself.
    #[must_use]
    pub fn builds_dir(&self) -> &Path {
        &self.builds
    }

    /// An empty cgroup under `builds/` that is no build's, for the worker to
    /// check what a build's processes get there. Removed when dropped.
    pub fn scratch(&self, name: &str) -> Result<BuildCgroup> {
        let dir = self.builds.join(name);
        let _ = remove_cgroup_tree(&dir);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(BuildCgroup { dir })
    }

    /// Create the cgroup for one build, with each of `limits` that can be
    /// applied. A limit that it cannot take is left out, and the others kept.
    ///
    /// # Errors
    /// When the cgroup itself cannot be made.
    pub fn for_build(&self, build_id: i32, limits: &BuildLimits) -> Result<Created> {
        let mut applied = *limits;
        let mut dropped = Vec::new();
        // Each failure takes a limit out, so this ends.
        loop {
            match self.try_for_build(build_id, &applied) {
                Ok(cgroup) => return Ok(Created { cgroup, dropped }),
                Err(Attempt::Limit(d)) => {
                    applied = applied.without(d.limit);
                    dropped.push(d);
                }
                Err(Attempt::Cgroup(e)) => return Err(e),
            }
        }
    }

    /// Create the cgroup for one build, with all of `limits`. A cgroup that
    /// cannot take one is removed again.
    fn try_for_build(&self, build_id: i32, limits: &BuildLimits) -> Result<BuildCgroup, Attempt> {
        let dir = self.builds.join(format!("build-{build_id}"));
        // A cgroup left by a previous attempt at the same build is empty by
        // now; removing it is what keeps `memory.peak` about this attempt.
        let _ = remove_cgroup_tree(&dir);
        fs::create_dir_all(&dir)
            .with_context(|| format!("creating {}", dir.display()))
            .map_err(Attempt::Cgroup)?;
        let cgroup = BuildCgroup { dir };
        for limit in Limit::ALL {
            if !limit.is_set(limits) {
                continue;
            }
            // On demand rather than only at startup: a CPU limit can arrive
            // from the server long after the worker started without one, and
            // `cpu.max` cannot be written until the controller is on. A no-op
            // once it is.
            let enabled = match limit {
                Limit::Cpu => self.enable_cpu(),
                Limit::Memory | Limit::Swap => Ok(()),
            };
            enabled
                .and_then(|()| write_limit(&cgroup.dir, limits, limit, UnsetLimit::Preserve))
                .map_err(|e| {
                    Attempt::Limit(Dropped {
                        limit,
                        error: format!("{e:#}"),
                    })
                })?;
        }
        Ok(cgroup)
    }
}

fn enable_controller(cgroup: &Path, controller: &str) -> Result<()> {
    let control = cgroup.join("cgroup.subtree_control");
    if fs::read_to_string(&control)
        .unwrap_or_default()
        .split_whitespace()
        .any(|c| c == controller)
    {
        return Ok(());
    }
    fs::write(&control, format!("+{controller}")).with_context(|| {
        format!(
            "enabling the {controller} controller in {} -- the worker needs a \
             writable cgroup subtree (privileged container, or a systemd \
             unit with Delegate=yes)",
            control.display()
        )
    })
}

/// Resource limits for a cgroup, from the worker's configuration: each build's
/// (`WORKER_BUILD_*`), or all builds' together (`WORKER_TOTAL_BUILD_*`).
///
/// Per build, `WORKER_CONCURRENCY` builds can each use this much; the total
/// bounds what they use between them. Neither includes the worker process, so
/// a cap on literally everything still belongs on what runs the worker --
/// `MemoryMax=` on the systemd unit, `--memory` on the container.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BuildLimits {
    /// `memory.max`, in bytes: the RAM the build may use.
    pub memory_max: Option<u64>,
    /// `memory.swap.max`, in bytes: the swap it may use besides.
    ///
    /// `memory.max` alone does not bound a build on a machine with swap: the
    /// kernel pushes what is over the limit out to swap instead of killing
    /// anything. Measured on a worker with zram, a 900 MiB allocation under a
    /// 300 MiB `memory.max` simply succeeded. So a memory limit brings a swap
    /// limit of `0` with it unless one is configured, and reaching the limit
    /// then ends in the OOM kill it is expected to.
    pub swap_max: Option<u64>,
    /// `cpu.max`, in CPUs: `2.5` is two and a half cores' worth of time per
    /// period, spread over as many cores as the build uses.
    pub cpus: Option<f64>,
}

impl BuildLimits {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.memory_max.is_none() && self.swap_max.is_none() && self.cpus.is_none()
    }

    /// These limits, less `limit`.
    #[must_use]
    pub const fn without(mut self, limit: Limit) -> Self {
        match limit {
            Limit::Memory => self.memory_max = None,
            Limit::Swap => self.swap_max = None,
            Limit::Cpu => self.cpus = None,
        }
        self
    }
}

/// The scheduler period `cpu.max` is expressed against, in microseconds. The
/// kernel's own default.
const CPU_PERIOD_US: u64 = 100_000;

/// `cpu.max` for a number of CPUs: quota and period, in microseconds.
///
/// The kernel refuses a quota under a millisecond, so a very small fraction is
/// raised to that rather than turned into a failed build.
fn cpu_max(cpus: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let quota = ((cpus * CPU_PERIOD_US as f64).round() as u64).max(1_000);
    format!("{quota} {CPU_PERIOD_US}")
}

/// One build's cgroup. Removed when dropped.
pub struct BuildCgroup {
    dir: PathBuf,
}

/// Write `limit` of `limits` into a cgroup. Everything placed in it
/// afterwards -- a build and the container nspawn keeps in it, or every build
/// under `builds/` -- is bound by it.
///
/// `UnsetLimit::Reset` writes `max` for a limit that is not configured. A build's
/// cgroup is new, where every file already says `max`, so it has nothing to
/// reset; `builds/` outlives the worker process and would otherwise keep a
/// limit from a previous run's configuration.
fn write_limit(dir: &Path, limits: &BuildLimits, limit: Limit, unset: UnsetLimit) -> Result<()> {
    match limit {
        Limit::Memory => write_memory(dir, limits, unset),
        Limit::Swap => write_swap(dir, limits, unset),
        Limit::Cpu => write_cpu(dir, limits, unset),
    }
}

/// `memory.max`; see [`write_limit`].
fn write_memory(dir: &Path, limits: &BuildLimits, unset: UnsetLimit) -> Result<()> {
    let Some(value) = unset.bytes(limits.memory_max) else {
        return Ok(());
    };
    fs::write(dir.join("memory.max"), value)
        .with_context(|| format!("setting memory.max in {}", dir.display()))
}

/// `memory.swap.max`; see [`write_limit`].
fn write_swap(dir: &Path, limits: &BuildLimits, unset: UnsetLimit) -> Result<()> {
    let Some(value) = unset.bytes(limits.swap_max) else {
        return Ok(());
    };
    match fs::write(dir.join("memory.swap.max"), value) {
        // No swap accounting in this kernel: nothing to limit it with, and
        // refusing every build over it would help no one.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                "no memory.swap.max in {}; swap is not limited",
                dir.display()
            );
            Ok(())
        }
        written => written.with_context(|| format!("setting memory.swap.max in {}", dir.display())),
    }
}

/// `cpu.max`; see [`write_limit`].
fn write_cpu(dir: &Path, limits: &BuildLimits, unset: UnsetLimit) -> Result<()> {
    match limits.cpus {
        Some(cpus) => fs::write(dir.join("cpu.max"), cpu_max(cpus)).with_context(|| {
            format!(
                "setting cpu.max in {} -- is the cpu controller delegated to the worker?",
                dir.display()
            )
        })?,
        // Only where the file exists: without a CPU limit anywhere the
        // controller is not enabled, and there is no `cpu.max` to reset.
        None if unset == UnsetLimit::Reset && dir.join("cpu.max").exists() => {
            fs::write(dir.join("cpu.max"), format!("max {CPU_PERIOD_US}"))
                .with_context(|| format!("resetting cpu.max in {}", dir.display()))?;
        }
        None => {}
    }
    Ok(())
}

/// What to do with a limit omitted from the new configuration.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UnsetLimit {
    Preserve,
    Reset,
}

impl UnsetLimit {
    /// What to write for a limit of `bytes`, if anything.
    fn bytes(self, bytes: Option<u64>) -> Option<String> {
        match (bytes, self) {
            (Some(bytes), _) => Some(bytes.to_string()),
            (None, Self::Reset) => Some("max".to_string()),
            (None, Self::Preserve) => None,
        }
    }
}

/// Which limit an OOM kill in a build came from.
///
/// Told apart by where the kernel counts the event: `oom` in a cgroup's
/// `memory.events` is the number of times *its own* limit (or one below it)
/// was reached, while `oom_kill` counts its processes killed whatever limit
/// was reached. So a build killed at the total has kills but no `oom` of its
/// own, and `builds/` records the `oom` instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OomCause {
    /// The build reached its own `memory.max`.
    BuildLimit,
    /// The builds together reached the total on `builds/`.
    TotalLimit,
    /// Neither: a limit above the worker (the systemd unit, the container) or
    /// the machine itself ran out.
    Elsewhere,
}

impl OomCause {
    /// Classify from the build's own `oom` count and how much the total's
    /// count grew while the build ran.
    #[must_use]
    pub const fn classify(build_ooms: u64, total_ooms_during: u64) -> Self {
        if build_ooms > 0 {
            Self::BuildLimit
        } else if total_ooms_during > 0 {
            Self::TotalLimit
        } else {
            Self::Elsewhere
        }
    }
}

/// A cgroup as nftables' `socket cgroupv2` names it: its path below the
/// cgroup root this process sees, and how deep that is.
///
/// Older kernels count the level from the host's root instead; see
/// design/implemented/build-network.md#where-builds-cannot-be-matched-by-cgroup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgroupName {
    /// No leading slash: `system.slice/aurcache-worker.service/builds`.
    pub path: String,
    /// The number of components in `path`.
    pub level: usize,
}

impl CgroupName {
    /// The name of the cgroup at `dir`, under [`CGROUP_ROOT`].
    ///
    /// `None` for a path that nftables cannot take. Its quoted strings take
    /// every character as it is, a backslash included -- systemd escapes a `-`
    /// in a unit's name as `\x2d`, so a templated worker's cgroup is under
    /// `system-aurcache\x2dworker.slice` -- but have no escape for `"`, and
    /// end at a line break. No cgroup made by systemd or the worker has either.
    #[must_use]
    pub fn of(dir: &Path) -> Option<Self> {
        let rel = dir.strip_prefix(CGROUP_ROOT).ok()?.to_str()?;
        Self::from_relative(rel)
    }

    fn from_relative(rel: &str) -> Option<Self> {
        let path = rel.trim_matches('/').to_string();
        if path.is_empty() || path.contains(['"', '\n']) {
            return None;
        }
        let level = path.split('/').count();
        Some(Self { path, level })
    }
}

impl BuildCgroup {
    /// Where this cgroup is, as the network policy names it.
    #[must_use]
    pub fn name(&self) -> Option<CgroupName> {
        CgroupName::of(&self.dir)
    }

    /// How many processes in this build the kernel's OOM killer ended.
    ///
    /// `memory.events` counts the whole subtree, so a compiler killed inside the
    /// container counts here. `None` when it cannot be read.
    #[must_use]
    pub fn oom_kills(&self) -> Option<u64> {
        let raw = fs::read_to_string(self.dir.join("memory.events")).ok()?;
        parse_event(&raw, "oom_kill")
    }

    /// How many times this build reached its own memory limit. See [`OomCause`].
    #[must_use]
    pub fn limit_ooms(&self) -> Option<u64> {
        let raw = fs::read_to_string(self.dir.join("memory.events")).ok()?;
        parse_event(&raw, "oom")
    }

    /// An open handle to `cgroup.procs`, for the child to place itself into.
    ///
    /// Opened here rather than in the child because opening a file after
    /// `fork` in a threaded process is not async-signal-safe. The child writes
    /// a single byte to this descriptor; see [`Self::join_current_process`].
    pub fn procs_handle(&self) -> Result<OwnedFd> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(self.dir.join("cgroup.procs"))
            .with_context(|| format!("opening cgroup.procs in {}", self.dir.display()))?;
        Ok(file.into())
    }

    /// Move the calling process into the cgroup behind `handle`.
    ///
    /// Called between `fork` and `exec`, where almost nothing is legal: this is
    /// one `write` of one byte to a descriptor that was already open. Writing
    /// `0` rather than a pid is what keeps it that way -- the kernel reads it
    /// as "whoever is writing" -- so there is no formatting and no allocation.
    ///
    /// # Safety
    /// Must only be called in a child just forked -- from a `pre_exec` hook,
    /// or in one that makes only async-signal-safe calls before it exits --
    /// with `handle` opened before the fork.
    pub unsafe fn join_current_process(handle: &OwnedFd) -> std::io::Result<()> {
        // SAFETY: a single write to an open descriptor is async-signal-safe.
        let written = unsafe { libc::write(handle.as_raw_fd(), c"0".as_ptr().cast(), 1) };
        if written == 1 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// The high-water mark of this cgroup's memory, in bytes.
    ///
    /// `None` when the kernel does not report one: `memory.peak` needs Linux
    /// 5.19 or newer. Distinct from a build that used nothing, which cannot
    /// happen, so the page can show the two differently.
    #[must_use]
    pub fn peak_bytes(&self) -> Option<i64> {
        let raw = fs::read_to_string(self.dir.join("memory.peak")).ok()?;
        parse_peak(&raw)
    }

    /// Kill every process in this cgroup, including descendants.
    ///
    /// `cgroup.kill` is v2's recursive kill: it signals the whole tree — the
    /// nspawn child, `makechrootpkg`, each compiler — in one write, which is
    /// exactly the tree a build is. Only the leaf's processes are listed by
    /// `cgroup.procs`; `cgroup.kill` walks the descendants for us.
    ///
    /// This is the primary kill path for an aborted (cancelled) or timed-out
    /// build: `child.start_kill()` would only take `makechrootpkg`, and the
    /// processes it spawned (possibly in a systemd-managed scope that escapes
    /// the process group) would linger. Falls back to the outside caller.
    pub fn kill(&self) -> Result<()> {
        fs::write(self.dir.join("cgroup.kill"), "1")
            .with_context(|| format!("writing cgroup.kill in {}", self.dir.display()))
    }
}

impl Drop for BuildCgroup {
    fn drop(&mut self) {
        // Only ever empty by now -- the build's processes have been waited on.
        // A cgroup that somehow still holds one cannot be removed, and leaving
        // it is better than blocking the worker: `for_build` clears it next
        // time the same build number comes round.
        if let Err(e) = remove_cgroup_tree(&self.dir) {
            tracing::debug!("could not remove {}: {e}", self.dir.display());
        }
    }
}

/// Remove a cgroup and every cgroup beneath it, deepest first.
///
/// cgroupfs refuses `rmdir` on a cgroup that still has child cgroups, and a
/// build's has two: systemd-nspawn, kept in the build's cgroup with
/// `--keep-unit`, creates `payload` and `supervisor` inside it. Removing only
/// the top left every build's cgroup behind for good. The files in a cgroup
/// are the kernel's and go with its directory, so only directories are
/// removed -- which is also all `rmdir` can do, so nothing outside cgroupfs is
/// at risk.
fn remove_cgroup_tree(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)?.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_cgroup_tree(&entry.path())?;
        }
    }
    fs::remove_dir(dir)
}

/// This process's own cgroup directory.
fn own_cgroup_dir() -> Result<PathBuf> {
    let raw = fs::read_to_string("/proc/self/cgroup").context("reading /proc/self/cgroup")?;
    let Some(rel) = parse_own_cgroup(&raw) else {
        bail!("no cgroup v2 entry in /proc/self/cgroup; this needs a unified hierarchy");
    };
    Ok(Path::new(CGROUP_ROOT).join(rel.trim_start_matches('/')))
}

/// The path from the cgroup v2 line of a `/proc/<pid>/cgroup`.
///
/// The unified hierarchy is the entry with an empty controller list, written
/// `0::<path>`. Any other line is a v1 controller and says nothing about where
/// `memory.peak` would be.
fn parse_own_cgroup(raw: &str) -> Option<&str> {
    raw.lines().find_map(|l| l.strip_prefix("0::"))
}

fn read_procs(path: &Path) -> Result<Vec<u32>> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(raw.lines().filter_map(|l| l.trim().parse().ok()).collect())
}

/// `memory.peak` is a single decimal number of bytes.
fn parse_peak(raw: &str) -> Option<i64> {
    raw.trim().parse().ok()
}

/// One counter from `memory.events`, which is `key value` per line.
fn parse_event(raw: &str, wanted: &str) -> Option<u64> {
    raw.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == wanted).then(|| value.trim().parse().ok())?
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn cpu_max_is_quota_over_the_default_period() {
        assert_eq!(cpu_max(8.0), "800000 100000");
        assert_eq!(cpu_max(2.5), "250000 100000");
        assert_eq!(cpu_max(0.25), "25000 100000");
        // Below the kernel's minimum quota, raised rather than refused.
        assert_eq!(cpu_max(0.001), "1000 100000");
    }

    #[test]
    fn oom_counters_come_from_memory_events() {
        let events = "low 0\nhigh 0\nmax 12\noom 3\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(parse_event(events, "oom_kill"), Some(2));
        // `oom` is its own key, not a prefix match on `oom_kill`.
        assert_eq!(parse_event(events, "oom"), Some(3));
        assert_eq!(parse_event("low 0\nhigh 0\n", "oom_kill"), None);
    }

    /// The counts as measured on Linux 7.2 with a 400M parent and two children:
    /// a child killed at the parent's limit had `oom_kill 1` and `oom 0`, the
    /// parent's `memory.events.local` `oom 1`; a child killed at its own had
    /// `oom 1`, and the parent's local count did not move.
    #[test]
    fn an_oom_is_attributed_to_the_limit_whose_count_moved() {
        assert_eq!(OomCause::classify(0, 1), OomCause::TotalLimit);
        assert_eq!(OomCause::classify(1, 0), OomCause::BuildLimit);
        // Both at once: the build's own limit was reached, which is what its
        // operator has to change for it.
        assert_eq!(OomCause::classify(1, 1), OomCause::BuildLimit);
        assert_eq!(OomCause::classify(0, 0), OomCause::Elsewhere);
    }

    /// Write every limit into `dir`.
    fn write_all(dir: &Path, limits: &BuildLimits, unset: UnsetLimit) {
        for limit in Limit::ALL {
            write_limit(dir, limits, limit, unset).unwrap();
        }
    }

    /// Make `file` in `dir` a directory that holds a file, which nothing can
    /// write to, and which clearing a build's cgroup leaves in place.
    fn unwritable(dir: &Path, file: &str) {
        fs::create_dir_all(dir.join(file)).unwrap();
        fs::write(dir.join(file).join("kept"), "").unwrap();
    }

    fn limits_of(dropped: &[Dropped]) -> Vec<Limit> {
        dropped.iter().map(|d| d.limit).collect()
    }

    /// A hierarchy in a plain directory, which stands in for cgroupfs, whose
    /// cpu controller cannot be enabled: its `cgroup.subtree_control` is a
    /// directory, which nothing can write.
    pub(crate) fn without_cpu(root: &Path) -> Hierarchy {
        let hierarchy = Hierarchy::at(root.to_path_buf(), root.join(BUILDS_DIR));
        fs::create_dir_all(root.join("cgroup.subtree_control")).unwrap();
        fs::create_dir_all(hierarchy.builds_dir()).unwrap();
        hierarchy
    }

    fn memory_and_cpus() -> BuildLimits {
        BuildLimits {
            memory_max: Some(1024 * 1024 * 1024),
            swap_max: Some(0),
            cpus: Some(2.0),
        }
    }

    /// A build whose CPU limit cannot be applied keeps its memory limit, and
    /// says which it runs without.
    #[test]
    fn a_build_runs_without_only_the_limits_it_cannot_take() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = without_cpu(tmp.path());
        let created = hierarchy.for_build(7, &memory_and_cpus()).unwrap();
        let [dropped] = created.dropped.as_slice() else {
            panic!("{:?}", created.dropped);
        };
        assert_eq!(dropped.limit, Limit::Cpu);
        assert!(dropped.error.contains("cpu controller"), "{dropped:?}");
        let dir = hierarchy.builds_dir().join("build-7");
        assert_eq!(
            fs::read_to_string(dir.join("memory.max")).unwrap(),
            "1073741824"
        );
        assert!(!dir.join("cpu.max").exists());
        assert!(
            describe_missing(Scope::Build, &created.dropped)
                .starts_with("its CPU limit (enabling the cpu controller in "),
            "{}",
            describe_missing(Scope::Build, &created.dropped)
        );
    }

    /// A build whose memory limit cannot be applied keeps its CPU limit.
    #[test]
    fn a_build_keeps_its_cpu_limit_without_its_memory_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = Hierarchy::at(tmp.path().to_path_buf(), tmp.path().join(BUILDS_DIR));
        let dir = hierarchy.builds_dir().join("build-7");
        unwritable(&dir, "memory.max");
        let created = hierarchy.for_build(7, &memory_and_cpus()).unwrap();
        assert_eq!(limits_of(&created.dropped), [Limit::Memory]);
        assert!(
            created.dropped[0].error.contains("setting memory.max"),
            "{:?}",
            created.dropped
        );
        assert_eq!(
            fs::read_to_string(dir.join("cpu.max")).unwrap(),
            "200000 100000"
        );
        assert_eq!(
            fs::read_to_string(dir.join("memory.swap.max")).unwrap(),
            "0"
        );
    }

    /// The line for a build's log names each limit that the build runs
    /// without, and why, with the fix and the link.
    #[test]
    fn a_build_log_line_says_which_limits_are_missing() {
        let dropped = |limit| Dropped {
            limit,
            error: "Permission denied".to_string(),
        };
        let both = [dropped(Limit::Memory), dropped(Limit::Cpu)];
        assert_eq!(
            build_log_line(&describe_missing(Scope::Build, &both)),
            format!(
                "[worker] limits: this build runs without its memory limit (Permission \
                 denied) and its CPU limit (Permission denied). {CGROUP_FIX} See \
                 {LIMITS_LINK}\n"
            )
        );
        assert_eq!(
            build_log_line(&describe_missing(Scope::Total, &[dropped(Limit::Swap)])),
            format!(
                "[worker] limits: this build runs without the total swap limit \
                 (Permission denied). {CGROUP_FIX} See {LIMITS_LINK}\n"
            )
        );
    }

    /// A cgroup that cannot be made fails the build, whatever its limits.
    #[test]
    fn a_cgroup_that_cannot_be_made_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = Hierarchy::at(tmp.path().to_path_buf(), tmp.path().join(BUILDS_DIR));
        // `builds/` is a file, where no cgroup can be made.
        fs::write(hierarchy.builds_dir(), "").unwrap();
        for limits in [BuildLimits::default(), memory_and_cpus()] {
            assert!(hierarchy.for_build(7, &limits).is_err(), "{limits:?}");
        }
    }

    /// A total that cannot be applied is left out alone, and builds learn
    /// that they run without it until the next totals apply.
    #[test]
    fn a_total_runs_without_only_the_limits_it_cannot_take() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = without_cpu(tmp.path());
        let dropped = hierarchy.apply_total(&memory_and_cpus());
        assert_eq!(limits_of(&dropped), [Limit::Cpu]);
        assert_eq!(hierarchy.missing_totals(), dropped);
        assert_eq!(
            fs::read_to_string(hierarchy.builds_dir().join("memory.max")).unwrap(),
            "1073741824"
        );
        assert!(hierarchy.apply_total(&BuildLimits::default()).is_empty());
        assert!(hierarchy.missing_totals().is_empty());
    }

    /// A total memory limit whose swap limit cannot be applied keeps its RAM
    /// cap, and builds learn that only the swap limit is missing.
    #[test]
    fn a_total_keeps_its_ram_cap_without_its_swap_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let hierarchy = Hierarchy::at(tmp.path().to_path_buf(), tmp.path().join(BUILDS_DIR));
        unwritable(hierarchy.builds_dir(), "memory.swap.max");
        let total = memory_and_cpus().without(Limit::Cpu);
        let dropped = hierarchy.apply_total(&total);
        assert_eq!(limits_of(&dropped), [Limit::Swap]);
        assert_eq!(hierarchy.missing_totals(), dropped);
        assert_eq!(
            fs::read_to_string(hierarchy.builds_dir().join("memory.max")).unwrap(),
            "1073741824"
        );
        assert!(
            describe_missing(Scope::Total, &dropped).starts_with("the total swap limit ("),
            "{dropped:?}"
        );
        // Reset, an unset swap limit fails as well, but no build misses it.
        let dropped = hierarchy.apply_total(&BuildLimits::default());
        assert_eq!(limits_of(&dropped), [Limit::Swap]);
        assert!(hierarchy.missing_totals().is_empty());
    }

    /// Limits land in the files the kernel reads them from. A plain directory
    /// stands in for cgroupfs.
    #[test]
    fn limits_are_written_where_the_kernel_reads_them() {
        let tmp = tempfile::tempdir().unwrap();
        write_all(
            tmp.path(),
            &BuildLimits {
                memory_max: Some(32 * 1024 * 1024 * 1024),
                swap_max: Some(0),
                cpus: Some(6.0),
            },
            UnsetLimit::Preserve,
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("memory.max")).unwrap(),
            "34359738368"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("memory.swap.max")).unwrap(),
            "0"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("cpu.max")).unwrap(),
            "600000 100000"
        );
        // No limit, no file: the kernel's `max` stays in place.
        let unlimited = tempfile::tempdir().unwrap();
        write_all(
            unlimited.path(),
            &BuildLimits::default(),
            UnsetLimit::Preserve,
        );
        assert!(!unlimited.path().join("memory.max").exists());
    }

    /// `builds/` outlives the worker process, so a total removed from the
    /// configuration has to be written back to `max`, not left as it was.
    #[test]
    fn an_unset_total_resets_what_a_previous_run_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("memory.max"), "1073741824").unwrap();
        fs::write(tmp.path().join("memory.swap.max"), "0").unwrap();
        fs::write(tmp.path().join("cpu.max"), "200000 100000").unwrap();

        write_all(tmp.path(), &BuildLimits::default(), UnsetLimit::Reset);

        assert_eq!(
            fs::read_to_string(tmp.path().join("memory.max")).unwrap(),
            "max"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("memory.swap.max")).unwrap(),
            "max"
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("cpu.max")).unwrap(),
            "max 100000"
        );
        // No cpu controller, no file: nothing is created where there was none.
        let bare = tempfile::tempdir().unwrap();
        write_all(bare.path(), &BuildLimits::default(), UnsetLimit::Reset);
        assert!(!bare.path().join("cpu.max").exists());
    }

    /// The shape nspawn leaves under a build's cgroup. A plain directory tree
    /// stands in for cgroupfs, where the kernel's files go with each directory.
    #[test]
    fn a_build_cgroup_is_removed_with_the_cgroups_nspawn_made_in_it() {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("build-997");
        fs::create_dir_all(build.join("payload/nested")).unwrap();
        fs::create_dir_all(build.join("supervisor")).unwrap();

        remove_cgroup_tree(&build).unwrap();

        assert!(!build.exists());
        assert!(tmp.path().exists());
    }

    /// The unified hierarchy is the `0::` line; v1 controller lines sit
    /// alongside it on a hybrid host and mean something else entirely.
    #[test]
    fn the_unified_hierarchy_is_the_zero_line() {
        let hybrid = "12:pids:/system.slice/x.service\n1:name=systemd:/user.slice\n0::/system.slice/aurcache-worker.service\n";
        assert_eq!(
            parse_own_cgroup(hybrid).unwrap(),
            "/system.slice/aurcache-worker.service"
        );
    }

    /// A container with a private cgroup namespace sees itself at the root.
    #[test]
    fn a_container_sees_itself_at_the_root() {
        assert_eq!(parse_own_cgroup("0::/\n").unwrap(), "/");
    }

    /// A v1-only host has no `0::` line, and there is no `memory.peak` to find.
    #[test]
    fn a_v1_only_hierarchy_has_no_unified_entry() {
        assert!(parse_own_cgroup("12:pids:/x\n1:name=systemd:/y\n").is_none());
    }

    #[test]
    fn a_cgroup_is_named_from_the_root_with_its_depth() {
        assert_eq!(
            CgroupName::of(Path::new(
                "/sys/fs/cgroup/system.slice/aurcache-worker.service/builds"
            )),
            Some(CgroupName {
                path: "system.slice/aurcache-worker.service/builds".to_string(),
                level: 3,
            })
        );
        // A container with a private cgroup namespace is at the root.
        assert_eq!(
            CgroupName::of(Path::new("/sys/fs/cgroup/builds/build-7")),
            Some(CgroupName {
                path: "builds/build-7".to_string(),
                level: 2,
            })
        );
        // The root itself is no build's, and nothing outside cgroupfs is one.
        assert_eq!(CgroupName::of(Path::new("/sys/fs/cgroup")), None);
        assert_eq!(CgroupName::of(Path::new("/tmp/builds")), None);
        assert_eq!(CgroupName::from_relative("a\"b"), None);
        assert_eq!(CgroupName::from_relative("a\nb"), None);
    }

    /// systemd's escapes stay as they are: nftables takes a backslash in a
    /// quoted string literally, and so finds the cgroup by that path.
    #[test]
    fn a_templated_units_cgroup_is_named_with_its_escapes() {
        assert_eq!(
            CgroupName::of(Path::new(
                "/sys/fs/cgroup/system.slice/system-aurcache\\x2dworker.slice/\
                 aurcache-worker@2.service/builds"
            )),
            Some(CgroupName {
                path:
                    "system.slice/system-aurcache\\x2dworker.slice/aurcache-worker@2.service/builds"
                        .to_string(),
                level: 4,
            })
        );
    }

    #[test]
    fn peak_is_a_plain_byte_count() {
        assert_eq!(parse_peak("1552384\n").unwrap(), 1_552_384);
        assert!(parse_peak("").is_none());
    }
}
