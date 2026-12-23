//! What the worker does where the policy cannot be applied: the operator's
//! choice (`WORKER_BUILD_FIREWALL`), why the policy cannot be applied, and
//! what each warning tells the operator to do about it.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::Duration;

/// The variable that chooses the [`Mode`].
pub const MODE_ENV: &str = "WORKER_BUILD_FIREWALL";

/// The documentation of each [`Cause`] and its fix.
pub const FIX_LINK: &str = "https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/split-chroot#when-the-policy-cannot-be-applied";

/// The documentation of each [`Mode`].
const MODE_LINK: &str = "https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/split-chroot#what-builds-can-reach-on-the-network";

/// How often a worker without the policy for a [transient](Cause::is_transient)
/// cause tries again to put it in place, while no build runs.
pub const RETRY_EVERY: Duration = Duration::from_secs(600);

/// What a worker with the policy off by choice says at startup.
pub const OFF_WARNING: &str = "WORKER_BUILD_FIREWALL is off: builds can reach the server's API \
     and worker protocol, and the worker's local network. To apply the build network policy, \
     unset WORKER_BUILD_FIREWALL or set it to auto. See \
     https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/split-chroot#what-builds-can-reach-on-the-network";

/// What every warning about an unprotected worker starts with.
const UNPROTECTED: &str = "Builds on this worker run without the build network policy. They can \
     reach the server's API and worker protocol, and your local network.";

/// How the operator wants the policy applied (`WORKER_BUILD_FIREWALL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `0`, `false`, `no` or `off`: no policy, by choice.
    Off,
    /// Unset, `1`, `true`, `yes`, `on`, `auto`, or a value that names no
    /// mode: the policy where it can be applied. Elsewhere builds run without
    /// it, and the worker warns.
    Auto,
    /// `required`: no build runs without the policy.
    Required,
}

/// What [`Mode::parse`] takes, for the warning about any other value.
const ACCEPTED: &str = "0, false, no, off, 1, true, yes, on, auto or required";

/// A `WORKER_BUILD_FIREWALL` value that names no [`Mode`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownMode(pub String);

impl Mode {
    /// The mode that `raw` names, case and surrounding blanks ignored. An
    /// empty value is the default.
    ///
    /// # Errors
    /// When `raw` names no mode.
    pub fn parse(raw: &str) -> Result<Self, UnknownMode> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => Ok(Self::Off),
            "" | "1" | "true" | "yes" | "on" | "auto" => Ok(Self::Auto),
            "required" => Ok(Self::Required),
            _ => Err(UnknownMode(raw.to_string())),
        }
    }

    /// The mode the environment sets.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_value(std::env::var_os(MODE_ENV).as_deref())
    }

    /// The mode that `raw`, the variable's value, sets. A value that names
    /// no mode, or that is not UTF-8, is reported, and reads as
    /// [`Mode::Auto`]: it does not turn the policy off, and a typo must not
    /// stop a worker from building.
    fn from_value(raw: Option<&OsStr>) -> Self {
        let Some(raw) = raw else {
            return Self::Auto;
        };
        let parsed = raw
            .to_str()
            .ok_or_else(|| UnknownMode(raw.to_string_lossy().into_owned()))
            .and_then(Self::parse);
        parsed.unwrap_or_else(|unknown| {
            tracing::warn!("{}", unknown.warning());
            Self::Auto
        })
    }
}

impl UnknownMode {
    /// What the worker says about it: the values it takes, and the link.
    #[must_use]
    pub fn warning(&self) -> String {
        format!(
            "{MODE_ENV} is {:?}: expected one of {ACCEPTED}. The worker uses auto, so builds \
             run without the build network policy where the worker cannot apply it. Set \
             {MODE_ENV} to one of those, or unset it. See {MODE_LINK}",
            self.0
        )
    }
}

/// Why the policy cannot be applied on this worker. A text is what a tool or
/// the kernel said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// No cgroup per build to match builds by.
    NoCgroup,
    /// The builds' cgroup has a path that nftables cannot quote.
    UnquotableCgroup(PathBuf),
    /// There is no `sudo` to run `nft` with.
    SudoMissing(String),
    /// `sudo` cannot find `nft`.
    NftMissing(String),
    /// The kernel does not give `nft` nftables, as under qemu user-mode
    /// emulation.
    NftUnsupported(String),
    /// `nft` is not allowed to change the ruleset.
    NftDenied(String),
    /// `sudo` cannot become root: the kernel ignores its setuid bit, under
    /// no-new-privileges or on a filesystem mounted `nosuid`.
    SetuidIgnored(String),
    /// nftables refused the rule on the builds' cgroup (`socket cgroupv2`).
    CgroupMatchRefused(String),
    /// A process in the builds' cgroup reached what the rules refuse: the
    /// kernel does not match `socket cgroupv2` from this cgroup namespace.
    ProbeConnected,
    /// The check that the rules hold a build's processes could not be made.
    ProbeFailed(String),
    /// A host of the server's does not resolve.
    ServerUnresolved(String),
    /// The addresses of the worker's interfaces cannot be read.
    LinksUnreadable(String),
    /// The worker's table, named here, is gone: something else removed it,
    /// as `flush ruleset` does.
    TableRemoved(String),
    /// The worker could not remove its table, whose baseline would still
    /// hold builds without their own rules.
    TableNotRemoved { table: String, error: String },
}

impl Cause {
    /// Whether it can go away by itself, so the worker tries again while no
    /// build runs, every [`RETRY_EVERY`].
    #[must_use]
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::ServerUnresolved(_) | Self::LinksUnreadable(_))
    }

    /// Whether `other` is a cause of the same kind, whatever its text.
    #[must_use]
    pub fn is_like(&self, other: &Self) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }

    /// What the operator can do about it.
    #[must_use]
    pub const fn fix(&self) -> &'static str {
        match self {
            Self::NoCgroup => crate::cgroup::CGROUP_FIX,
            Self::UnquotableCgroup(_) => {
                "Run the worker in a cgroup whose path has no `\"` and no line break, such as \
                 the unit that the package installs."
            }
            Self::SudoMissing(_) => {
                "Install sudo (the `sudo` package) on the worker. A native worker also needs the \
                 package's sudoers rule."
            }
            Self::NftMissing(_) => "Install nftables (the `nftables` package) on the worker.",
            Self::NftUnsupported(_) => {
                "Run a worker of the build's own architecture instead of a worker under qemu \
                 emulation, on a kernel with nftables."
            }
            Self::NftDenied(_) => {
                "Run the worker's container with `privileged: true`. A native worker needs the \
                 package's sudoers rule."
            }
            Self::SetuidIgnored(_) => {
                "Remove `NoNewPrivileges=` from the worker's unit, and the directives that imply \
                 it for a service that is not root, such as `SystemCallFilter=`. Remove \
                 `no-new-privileges` from the `security_opt` of the worker's container. Mount \
                 the filesystem that holds `sudo` without `nosuid`."
            }
            Self::CgroupMatchRefused(_) => {
                "Run Linux 5.13 or later and nftables 1.0.0 or later, with the kernel modules \
                 `nft_socket`, `nft_fib_inet` and `nft_reject_inet` available."
            }
            Self::ProbeConnected => {
                "Add `cgroup: host` to the worker's compose service (`--cgroupns=host` with \
                 `docker run`), or run Linux 6.11 or later, or a stable kernel with the fix \
                 (6.6.53 or later on 6.6)."
            }
            Self::ProbeFailed(_) => {
                "Run the worker's container with `privileged: true` and `cgroup: host` \
                 (`--cgroupns=host` with `docker run`). Run a native worker as the unit that \
                 the package installs, which sets `Delegate=yes`."
            }
            Self::ServerUnresolved(_) => {
                "Make sure that the worker can resolve the hosts in `AURCACHE_URL` and in the \
                 repository's address. The worker tries again by itself while no build runs."
            }
            Self::LinksUnreadable(_) => {
                "The worker tries again by itself while no build runs. If this stays, restart \
                 the worker."
            }
            Self::TableRemoved(_) => {
                "Keep other firewalls from removing the worker's table (a `flush ruleset` in \
                 their configuration does), then restart the worker."
            }
            Self::TableNotRemoved { .. } => {
                "Remove the table as root (`nft delete table inet` and its name), then restart \
                 the worker."
            }
        }
    }

    /// The cause, its fix and the link.
    #[must_use]
    pub fn explained(&self) -> String {
        format!("{self} {} See {FIX_LINK}", self.fix())
    }

    /// The warning that builds run without the policy, with the cause, its
    /// fix and the link.
    #[must_use]
    pub fn warning(&self) -> String {
        format!("{UNPROTECTED} {}", self.explained())
    }

    /// Why a worker declining builds for this cause takes none: it requires
    /// the policy, or it could not remove its table.
    #[must_use]
    pub fn refusal(&self) -> String {
        match self {
            Self::TableNotRemoved { .. } => self.explained(),
            _ => format!(
                "{MODE_ENV}=required, and the build network policy cannot be applied. {}",
                self.explained()
            ),
        }
    }

    /// The line that an unprotected build's log gets.
    #[must_use]
    pub fn build_log_line(&self) -> String {
        format!(
            "[worker] network: this build runs without the build network policy. {}\n",
            self.explained()
        )
    }
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoCgroup => f.write_str("There is no cgroup per build to match builds by."),
            Self::UnquotableCgroup(path) => write!(
                f,
                "nftables cannot name the builds' cgroup {}: its path has a `\"` or a line \
                 break.",
                path.display()
            ),
            Self::SudoMissing(e) => write!(f, "`sudo` cannot run ({e})."),
            Self::NftMissing(e) => write!(f, "`sudo nft` cannot run ({e})."),
            Self::NftUnsupported(e) => write!(f, "The kernel gives `nft` no nftables ({e})."),
            Self::NftDenied(e) => write!(f, "`nft` may not change the ruleset ({e})."),
            Self::SetuidIgnored(e) => write!(
                f,
                "`sudo` cannot become root: the kernel ignores its setuid bit ({e})."
            ),
            Self::CgroupMatchRefused(e) => write!(
                f,
                "nftables refused a rule on the builds' cgroup (`socket cgroupv2`): {e}."
            ),
            Self::ProbeConnected => f.write_str(
                "A process in the builds' cgroup reached an address that the policy refuses: \
                 this kernel does not match `socket cgroupv2` from the worker's cgroup \
                 namespace.",
            ),
            Self::ProbeFailed(e) => write!(
                f,
                "The worker could not check that the policy holds a build's processes ({e})."
            ),
            Self::ServerUnresolved(e) => write!(f, "A host of the server does not resolve ({e})."),
            Self::LinksUnreadable(e) => write!(
                f,
                "The worker cannot read the addresses of its interfaces ({e})."
            ),
            Self::TableRemoved(table) => write!(
                f,
                "The worker's table inet {table} is gone: something else removed it, as \
                 `flush ruleset` does."
            ),
            Self::TableNotRemoved { table, error } => write!(
                f,
                "The worker could not remove its table inet {table} ({error}), which would \
                 refuse builds their repository."
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mode_is_off_auto_or_required() {
        for off in ["0", "false", "no", "off", " OFF "] {
            assert_eq!(Mode::parse(off), Ok(Mode::Off), "{off:?}");
        }
        for auto in ["", "1", "true", "yes", "on", "auto", "Auto"] {
            assert_eq!(Mode::parse(auto), Ok(Mode::Auto), "{auto:?}");
        }
        assert_eq!(Mode::parse("required"), Ok(Mode::Required));
        assert_eq!(Mode::parse(" Required"), Ok(Mode::Required));
        assert_eq!(
            Mode::parse("strict"),
            Err(UnknownMode("strict".to_string()))
        );
    }

    /// An unknown value turns the policy on where it can be applied, and the
    /// worker says so.
    #[test]
    fn an_unknown_mode_reads_as_auto() {
        assert_eq!(Mode::from_value(None), Mode::Auto);
        assert_eq!(Mode::from_value(Some(OsStr::new("strict"))), Mode::Auto);
        assert_eq!(Mode::from_value(Some(OsStr::new("off"))), Mode::Off);
        assert_eq!(
            UnknownMode("strict".to_string()).warning(),
            format!(
                "WORKER_BUILD_FIREWALL is \"strict\": expected one of 0, false, no, off, 1, \
                 true, yes, on, auto or required. The worker uses auto, so builds run without \
                 the build network policy where the worker cannot apply it. Set \
                 WORKER_BUILD_FIREWALL to one of those, or unset it. See {MODE_LINK}"
            )
        );
    }

    #[test]
    fn a_mode_that_is_not_utf8_reads_as_auto() {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"requir\xffed");
        assert_eq!(Mode::from_value(Some(raw)), Mode::Auto);
        let off = OsStr::from_bytes(b"\xff0");
        assert_eq!(Mode::from_value(Some(off)), Mode::Auto);
    }

    fn every_cause() -> Vec<Cause> {
        let e = "an error".to_string();
        vec![
            Cause::NoCgroup,
            Cause::UnquotableCgroup(PathBuf::from("/sys/fs/cgroup/a\"b")),
            Cause::SudoMissing(e.clone()),
            Cause::NftMissing(e.clone()),
            Cause::NftUnsupported(e.clone()),
            Cause::NftDenied(e.clone()),
            Cause::SetuidIgnored(e.clone()),
            Cause::CgroupMatchRefused(e.clone()),
            Cause::ProbeConnected,
            Cause::ProbeFailed(e.clone()),
            Cause::ServerUnresolved(e.clone()),
            Cause::LinksUnreadable(e.clone()),
            Cause::TableRemoved("aurcache_worker_0123".to_string()),
            Cause::TableNotRemoved {
                table: "aurcache_worker_0123".to_string(),
                error: e,
            },
        ]
    }

    /// Each warning says what builds can reach, why, how to fix it, and
    /// where that is documented.
    #[test]
    fn every_warning_has_its_fix_and_the_link() {
        for cause in every_cause() {
            let warning = cause.warning();
            assert!(warning.starts_with(UNPROTECTED), "{warning}");
            assert!(warning.contains(&cause.to_string()), "{warning}");
            assert!(warning.contains(cause.fix()), "{warning}");
            assert!(warning.ends_with(FIX_LINK), "{warning}");
            assert!(cause.refusal().contains(cause.fix()), "{cause:?}");
            assert!(cause.refusal().ends_with(FIX_LINK), "{cause:?}");
            let line = cause.build_log_line();
            assert!(line.contains(&cause.to_string()) && line.contains(FIX_LINK));
            assert!(line.contains(cause.fix()), "{line:?}");
            assert_eq!(line.matches('\n').count(), 1, "{line:?}");
        }
    }

    /// The policy off by choice says how to turn it on, and where that is
    /// documented.
    #[test]
    fn the_off_warning_says_how_to_turn_the_policy_on() {
        assert!(OFF_WARNING.starts_with(&format!("{MODE_ENV} is off")));
        assert!(OFF_WARNING.contains(&format!("unset {MODE_ENV}")));
        assert!(OFF_WARNING.ends_with(MODE_LINK), "{OFF_WARNING}");
    }

    /// A missing `sudo` is fixed by `sudo`, not by nftables.
    #[test]
    fn a_missing_sudo_is_fixed_by_sudo() {
        let fix = Cause::SudoMissing(String::new()).fix();
        assert!(
            fix.contains("`sudo` package") && !fix.contains("nftables"),
            "{fix}"
        );
    }

    /// A `sudo` whose setuid bit is ignored is fixed where that comes from,
    /// not by a sudoers rule or a privileged container.
    #[test]
    fn an_ignored_setuid_bit_is_fixed_where_it_is_ignored() {
        let fix = Cause::SetuidIgnored(String::new()).fix();
        for needed in [
            "NoNewPrivileges=",
            "SystemCallFilter=",
            "no-new-privileges",
            "nosuid",
        ] {
            assert!(fix.contains(needed), "{needed}: {fix}");
        }
        assert!(
            !fix.contains("sudoers") && !fix.contains("privileged: true"),
            "{fix}"
        );
    }

    #[test]
    fn an_old_kernel_is_fixed_by_the_hosts_cgroup_namespace_or_a_newer_kernel() {
        let fix = Cause::ProbeConnected.fix();
        assert!(fix.contains("`cgroup: host`") && fix.contains("--cgroupns=host"));
        assert!(fix.contains("6.11") && fix.contains("6.6.53"));
    }

    /// Only a worker that requires the policy names the mode it is in.
    #[test]
    fn a_table_left_in_place_is_its_own_refusal() {
        let stuck = Cause::TableNotRemoved {
            table: "aurcache_worker_0123".to_string(),
            error: "nft: Error: Could not process rule".to_string(),
        };
        assert!(!stuck.refusal().contains(MODE_ENV), "{}", stuck.refusal());
        assert!(stuck.refusal().starts_with(&stuck.to_string()));
        let required = Cause::NoCgroup.refusal();
        assert!(required.starts_with(&format!("{MODE_ENV}=required")));
    }

    #[test]
    fn the_cgroup_match_names_the_versions_and_modules_it_needs() {
        let fix = Cause::CgroupMatchRefused(String::new()).fix();
        for needed in [
            "5.13",
            "nftables 1.0.0",
            "nft_socket",
            "nft_fib_inet",
            "nft_reject_inet",
        ] {
            assert!(fix.contains(needed), "{needed}: {fix}");
        }
    }

    #[test]
    fn only_lookups_and_links_are_tried_again() {
        let transient: Vec<_> = every_cause()
            .into_iter()
            .filter(Cause::is_transient)
            .collect();
        assert_eq!(
            transient,
            [
                Cause::ServerUnresolved("an error".to_string()),
                Cause::LinksUnreadable("an error".to_string())
            ]
        );
    }
}
