use serde::{Deserialize, Serialize};

/// Where a setting's resolved value came from in the lookup hierarchy.
///
/// Resolution order (highest precedence first): `Package` → `Env` → `Global` → `Default`.
#[derive(Deserialize, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SettingSource {
    /// Forced by an environment variable.
    Env,
    /// Stored on the per-package settings row.
    Package,
    /// Stored on the global settings row.
    Global,
    /// No row stored — using the static built-in default.
    Default,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SettingsEntry<T> {
    pub value: T,
    pub source: SettingSource,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ApplicationSettings {
    pub version_check_interval: SettingsEntry<u32>,
    /// A crontab schedule; empty when off.
    pub auto_update_schedule: SettingsEntry<Option<String>>,
    pub job_timeout: SettingsEntry<u32>,
    /// Largest package file a worker may upload, in bytes. Written as a size
    /// (`20G`); see [`Setting::MaxArtifactSize`].
    pub max_artifact_size: SettingsEntry<u64>,
    /// Default date format for the web UI. A browser may override it
    /// locally; nothing writes a per-client choice back here.
    pub date_format: SettingsEntry<String>,
    pub build_on_new_version: SettingsEntry<bool>,
    /// Keep this package's build tree between builds instead of starting from
    /// an empty one. See `design/implemented/persistent-build-directory.md`.
    pub persistent_builddir: SettingsEntry<bool>,
    /// Let a PKGBUILD reach the network while the server parses it.
    /// See [`Setting::ParseNetwork`].
    pub parse_network: SettingsEntry<bool>,
    /// The name of the worker-held SSH key this package's builds may use.
    /// See [`Setting::BuildSshKey`]. Read as the built-in default from a
    /// server that does not send it, which is what such a server's builds get.
    #[serde(default = "default_build_ssh_key")]
    pub build_ssh_key: SettingsEntry<String>,
    /// Whether this package's builds may reach the local network. See
    /// [`Setting::BuildLocalNetwork`]. Read as the built-in default from a
    /// server that does not send it.
    #[serde(default = "default_build_local_network")]
    pub build_local_network: SettingsEntry<LocalNetworkMode>,
}

/// [`Setting::BuildLocalNetwork`]'s built-in default, as a resolved entry.
fn default_build_local_network() -> SettingsEntry<LocalNetworkMode> {
    SettingsEntry {
        value: LocalNetworkMode::Auto,
        source: SettingSource::Default,
    }
}

/// Whether a package's builds may reach the local network: the values of
/// [`Setting::BuildLocalNetwork`].
#[derive(Deserialize, Serialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum LocalNetworkMode {
    On,
    Off,
    /// When the package comes from a git repository on the local network.
    /// Also how a client reads a value that it does not know, from a newer
    /// server: the server, not the client, applies the setting. Last, as
    /// serde wants it.
    #[default]
    #[serde(other)]
    Auto,
}

impl LocalNetworkMode {
    /// Every value, in the order that a choice lists them.
    pub const ALL: [Self; 3] = [Self::Auto, Self::On, Self::Off];

    /// The value as the setting stores it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

impl std::str::FromStr for LocalNetworkMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            other => Err(format!("expected auto, on or off, got {other:?}")),
        }
    }
}

/// [`Setting::BuildSshKey`]'s built-in default, as a resolved entry.
fn default_build_ssh_key() -> SettingsEntry<String> {
    SettingsEntry {
        value: crate::ssh_key::DEFAULT.to_string(),
        source: SettingSource::Default,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettingsMeta {
    pub key: &'static str,
    pub env_name: Option<&'static str>,
    pub default: &'static str,
    pub scope: Scope,
}

/// Where a setting can be set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// One value for the whole server.
    Global,
    /// A server-wide value that a package may override.
    Package,
}

/// A page of the web UI that changes and resets a setting's server-wide value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// A row on the Settings page.
    Settings,
    /// The Config files page, for the files that every build uses.
    ConfigFiles,
}

impl Page {
    /// The page's title.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::ConfigFiles => "Config files",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    VersionCheckInterval,
    AutoUpdateSchedule,
    BuildOnNewVersion,
    PersistentBuilddir,
    DateFormat,
    JobTimeout,
    MaxArtifactSize,
    MakepkgConf,
    PacmanConf,
    ParseNetwork,
    BuildSshKey,
    BuildLocalNetwork,
}

/// Keys of settings that no longer exist, which may still be stored or dumped.
///
/// All four are server settings from when the server ran builds itself, and
/// nothing has read any of them since builds moved to workers:
///
/// - `cpu_limit` and `memory_limit` apply where the build runs, so a worker
///   sets its own (`WORKER_BUILD_MEMORY_MAX`, `WORKER_BUILD_CPUS`);
/// - `max_concurrent_builds` is the worker's `WORKER_CONCURRENCY`, and the
///   scheduler counts leases rather than consulting a server setting;
/// - `builder_image` named the container the server built in, which no longer
///   exists. The image a *worker* runs is that machine's own business, and the
///   one the Workers page suggests for enrolling a new worker comes from
///   `AURCACHE_WORKER_IMAGE`.
///
/// A migration deletes their rows -- all but the server-wide values of
/// [`EMBEDDED_WORKER_LIMITS`].
pub const RETIRED_SETTING_KEYS: &[&str] = &[
    "cpu_limit",
    "memory_limit",
    "max_concurrent_builds",
    "builder_image",
];

/// The 0.5.0 build limits the hybrid image's embedded worker takes over, as
/// (0.5.0 setting key, the worker setting it becomes), in the same units.
///
/// Upgrading to that image keeps 0.5.0's builder: the embedded worker runs
/// what the server used to, so it is what the limits were set for. Their
/// server-wide values are kept through the upgrade, and the embedded worker's
/// registration moves them onto it. A limit set for one package has nowhere
/// to go -- a worker's limits are its own -- and the migration drops it.
pub const EMBEDDED_WORKER_LIMITS: [(&str, &str); 3] = [
    ("cpu_limit", "cpu_limit"),
    ("memory_limit", "memory_limit"),
    ("max_concurrent_builds", "concurrency"),
];

impl Setting {
    /// Every setting there is.
    ///
    /// [`Self::from_key`] is derived from this rather than written out
    /// separately: two lists drift, and a setting served by `GET /settings`
    /// but unknown to `PATCH /settings/<key>` cannot be changed through the
    /// API at all.
    pub const ALL: [Self; 12] = [
        Self::VersionCheckInterval,
        Self::AutoUpdateSchedule,
        Self::BuildOnNewVersion,
        Self::PersistentBuilddir,
        Self::DateFormat,
        Self::JobTimeout,
        Self::MaxArtifactSize,
        Self::MakepkgConf,
        Self::PacmanConf,
        Self::ParseNetwork,
        Self::BuildSshKey,
        Self::BuildLocalNetwork,
    ];

    /// This setting's stable key, environment variable, built-in default and
    /// scope.
    #[must_use]
    pub const fn meta(&self) -> SettingsMeta {
        match self {
            Self::VersionCheckInterval => SettingsMeta {
                key: "version_check_interval",
                env_name: Some("VERSION_CHECK_INTERVAL"),
                default: "1h",
                scope: Scope::Global,
            },
            // Once a day, at a time of this server's own: a cache exists to
            // keep its packages current. Empty turns it off.
            Self::AutoUpdateSchedule => SettingsMeta {
                key: "auto_update_schedule",
                env_name: Some("AUTO_UPDATE_SCHEDULE"),
                default: "@daily",
                scope: Scope::Global,
            },
            // How the web UI writes absolute dates: field order, zero
            // padding, and a 12- or 24-hour clock, e.g. `dmy-nopad-12`. A
            // browser can override it for itself, which is not stored here —
            // this is the shared starting point, not a per-user preference.
            Self::DateFormat => SettingsMeta {
                key: "date_format",
                env_name: Some("DATE_FORMAT"),
                default: "ymd-pad-24",
                scope: Scope::Global,
            },
            // Queue the rebuild the moment a new version is detected, rather
            // than waiting for the `auto_update_schedule` window. The version
            // check is the only thing that knows a package is out of date —
            // including VCS packages whose upstream moved without a pkgver
            // bump — so that is where the build belongs.
            //
            // On by default, for the same reason the auto-update schedule is:
            // what is out of date is rebuilt without anyone asking. Only
            // packages whose last build succeeded are, so one that keeps
            // failing waits for a person rather than retrying every check.
            Self::BuildOnNewVersion => SettingsMeta {
                key: "build_on_new_version",
                env_name: Some("BUILD_ON_NEW_VERSION"),
                default: "true",
                scope: Scope::Global,
            },
            // Off by default; turn it on for a package whose own build tree
            // holds expensive state: a `prepare()` that clones or downloads
            // into `$srcdir`, or a compile long enough to be worth keeping
            // incremental. The chroot is still a fresh snapshot every time;
            // only the tree survives.
            //
            // Opt-in because the tree is reused as is between successful
            // builds: archives are extracted over it, which overwrites but
            // never deletes, and untracked files survive a VCS update, so an
            // older archive's files and earlier build output are still there
            // for the build to find.
            //
            // A package keeps one tree on each worker for each architecture
            // it builds there. Turning the setting off leaves those trees
            // unused: no build binds them, and each stays until its worker's
            // reclaim takes it, oldest first.
            Self::PersistentBuilddir => SettingsMeta {
                key: "persistent_builddir",
                env_name: Some("PERSISTENT_BUILDDIR"),
                default: "false",
                scope: Scope::Package,
            },
            // Per package, as 0.5.0 had it: one package's build can be
            // allowed hours without letting every hung build sit that long.
            Self::JobTimeout => SettingsMeta {
                key: "job_timeout",
                env_name: Some("JOB_TIMEOUT"),
                default: "1h",
                scope: Scope::Package,
            },
            // Largest package file a worker may upload, checked per package so
            // one outsized package (an engine, a game) can be allowed more
            // without raising the ceiling for everything. A cap exists at all
            // because the upload lands on the server's disk before anything
            // looks at it. Written as a size, `20G`, the way the worker's own
            // limits are; see `units::parse_size`.
            Self::MaxArtifactSize => SettingsMeta {
                key: "max_artifact_size",
                env_name: Some("MAX_ARTIFACT_SIZE"),
                default: "20G",
                scope: Scope::Package,
            },
            Self::MakepkgConf => SettingsMeta {
                key: "makepkg_conf",
                env_name: None,
                default: "",
                scope: Scope::Package,
            },
            Self::PacmanConf => SettingsMeta {
                key: "pacman_conf",
                env_name: None,
                default: "",
                scope: Scope::Package,
            },
            // Parsing a PKGBUILD runs it, so the parse is confined and denied
            // TCP. A small minority of packages compute `pkgver` from the
            // network while being sourced -- `pkgver=$(curl -s
            // https://api.github.com/...)` and `git ls-remote` are the usual
            // shapes -- and parse to nothing without it. Off by default
            // because it is the rare case, and because the answer a PKGBUILD
            // fetches is under the same control as the PKGBUILD itself.
            Self::ParseNetwork => SettingsMeta {
                key: "parse_network",
                env_name: Some("PARSE_NETWORK"),
                default: "false",
                scope: Scope::Global,
            },
            // The name of a key the worker holds, never the key: the job
            // carries the name and the worker maps it to a key of its own.
            // Every build gets the worker's own key unless its package names
            // another.
            Self::BuildSshKey => SettingsMeta {
                key: "build_ssh_key",
                env_name: Some("BUILD_SSH_KEY"),
                default: crate::ssh_key::DEFAULT,
                scope: Scope::Package,
            },
            // Whether a build may reach the local network past the worker's
            // build network policy. `auto` lets the builds of a package from a
            // git repository on the local network through: those are the
            // operator's own, while an AUR package is the one that might
            // probe the network. See design/implemented/build-local-network.md.
            Self::BuildLocalNetwork => SettingsMeta {
                key: "build_local_network",
                env_name: Some("BUILD_LOCAL_NETWORK"),
                default: "auto",
                scope: Scope::Package,
            },
        }
    }

    /// Whether an empty value says nothing: written for a package or for the
    /// server, it removes the value stored, and in the environment it is
    /// passed over as if unset, so the value comes from the next place down
    /// (`Package -> Env -> Global -> Default`). For a setting with no "none"
    /// of its own, where an empty field in a form can only mean "use what
    /// applies anyway".
    #[must_use]
    pub const fn empty_inherits(self) -> bool {
        matches!(self, Self::BuildSshKey)
    }

    /// The page of the web UI that changes and resets the server-wide value,
    /// or `None` when only the API can (`DELETE /settings/<key>`). A package's
    /// value is always on the package's Build config card or on a page that
    /// it links to.
    #[must_use]
    pub const fn page(self) -> Option<Page> {
        match self {
            Self::VersionCheckInterval
            | Self::AutoUpdateSchedule
            | Self::BuildOnNewVersion
            | Self::DateFormat
            | Self::JobTimeout
            | Self::MaxArtifactSize
            | Self::ParseNetwork
            | Self::BuildSshKey
            | Self::BuildLocalNetwork => Some(Page::Settings),
            Self::MakepkgConf | Self::PacmanConf => Some(Page::ConfigFiles),
            // A package opts in on its own Build config card.
            Self::PersistentBuilddir => None,
        }
    }

    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.meta().key == key)
    }

    /// Whether `value` is one this setting can use, checked before it is stored.
    ///
    /// Reading falls back to the default when a stored value does not parse,
    /// which is right for a value that is already there and wrong for one being
    /// saved: `max_artifact_size = 40GiB` misspelled as `40 gigs` would quietly
    /// mean 20G. Only the settings that are not plain numbers or free text are
    /// checked here; the rest parse as they always did.
    ///
    /// # Errors
    /// A message saying what was expected.
    pub fn validate(&self, value: &str) -> Result<(), String> {
        match self {
            Self::BuildOnNewVersion | Self::PersistentBuilddir | Self::ParseNetwork => {
                parse_boolean(value).map(|_| ())
            }
            Self::MaxArtifactSize => parse_positive_size(value).map(|_| ()).ok_or_else(|| {
                format!("{value:?} is not a size (expected e.g. 20G, 512M or a byte count)")
            }),
            Self::VersionCheckInterval | Self::JobTimeout => {
                parse_positive_duration(value).map(|_| ()).ok_or_else(|| {
                    format!(
                        "{value:?} is not a duration (expected e.g. 1h, 90m or a number of seconds)"
                    )
                })
            }
            // Empty or `@never` is "off". The seed only moves `H` around,
            // never makes a schedule valid or not, so any will do here.
            Self::AutoUpdateSchedule if crate::schedule::is_off(value) => Ok(()),
            Self::AutoUpdateSchedule => crate::schedule::Schedule::parse(value, 0)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            // Empty inherits; see `empty_inherits`.
            Self::BuildSshKey if value.is_empty() => Ok(()),
            Self::BuildSshKey => crate::ssh_key::validate_name(value),
            Self::BuildLocalNetwork => value.parse::<LocalNetworkMode>().map(|_| ()),
            Self::DateFormat | Self::MakepkgConf | Self::PacmanConf => Ok(()),
        }
    }
}

/// A duration setting's value, in seconds. Zero is refused: the worker reads a
/// zero timeout as none, but the lease reaper takes the build back once its
/// grace runs out, and a zero interval spins.
#[must_use]
pub fn parse_positive_duration(value: &str) -> Option<u64> {
    crate::units::parse_duration(value).filter(|&seconds| seconds > 0)
}

/// A size setting's value, in bytes. Zero is refused: it would refuse every
/// upload.
#[must_use]
pub fn parse_positive_size(value: &str) -> Option<u64> {
    crate::units::parse_size(value).filter(|&bytes| bytes > 0)
}

/// Parse a boolean setting, including the spellings used in environment variables.
pub fn parse_boolean(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" | "" => Ok(false),
        other => Err(format!("expected a boolean, got {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_settings_reject_values_the_runtime_cannot_read() {
        for setting in [
            Setting::BuildOnNewVersion,
            Setting::PersistentBuilddir,
            Setting::ParseNetwork,
        ] {
            for valid in [
                "true", "false", " TRUE ", "1", "0", "yes", "no", "on", "off", "",
            ] {
                assert_eq!(setting.validate(valid), Ok(()));
            }
            for invalid in ["ture", "enabled", "2"] {
                assert!(setting.validate(invalid).is_err());
            }
        }
    }

    /// A key name is checked before it is stored, so the setting can only ever
    /// name a key, never a path; empty inherits.
    #[test]
    fn the_ssh_key_setting_takes_a_name_or_nothing() {
        let setting = Setting::BuildSshKey;
        assert_eq!(setting.validate(""), Ok(()));
        assert_eq!(setting.validate("default"), Ok(()));
        assert_eq!(setting.validate("gitlab-ci"), Ok(()));
        assert!(setting.validate("/run/secrets/key").is_err());
        assert!(setting.validate("Default").is_err());
        assert!(setting.validate(" default").is_err());
    }

    /// Settings from a server that does not send `build_ssh_key` or
    /// `build_local_network` still read, as the built-in defaults.
    #[test]
    fn settings_without_an_ssh_key_read_as_the_default() {
        let entry = |value: &str| format!(r#"{{"value":{value},"source":"default"}}"#);
        let json = format!(
            r#"{{"version_check_interval":{n},"auto_update_schedule":{none},"job_timeout":{n},
                "max_artifact_size":{n},"date_format":{s},"build_on_new_version":{b},
                "persistent_builddir":{b},"parse_network":{b}}}"#,
            n = entry("1"),
            none = entry("null"),
            s = entry(r#""%Y""#),
            b = entry("false"),
        );
        let settings: ApplicationSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(settings.build_ssh_key, default_build_ssh_key());
        assert_eq!(settings.build_ssh_key.value, "default");
        assert_eq!(settings.build_local_network, default_build_local_network());
    }

    /// Only the three values are stored; any other spelling is refused, and
    /// settings from a server that does not send the field read as `auto`.
    /// A client reads a value that it does not know as `auto` too.
    #[test]
    fn the_local_network_setting_takes_three_values() {
        let setting = Setting::BuildLocalNetwork;
        for mode in LocalNetworkMode::ALL {
            let valid = mode.as_str();
            assert_eq!(setting.validate(valid), Ok(()));
            assert_eq!(valid.parse::<LocalNetworkMode>(), Ok(mode));
            assert_eq!(serde_json::to_string(&mode).unwrap(), format!("{valid:?}"));
        }
        assert_eq!(
            serde_json::from_str::<LocalNetworkMode>(r#""lan_only""#).unwrap(),
            LocalNetworkMode::Auto
        );
        for invalid in ["", "true", "On", " on", "yes"] {
            assert!(setting.validate(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(
            default_build_local_network().value.as_str(),
            setting.meta().default
        );
    }

    /// A duration is checked before it is stored, and zero is refused: it
    /// would spin the version check, or have the lease reaper take back every
    /// build once its grace runs out.
    #[test]
    fn duration_settings_are_validated() {
        for setting in [Setting::VersionCheckInterval, Setting::JobTimeout] {
            assert_eq!(setting.validate("1h"), Ok(()));
            assert_eq!(setting.validate("3600"), Ok(()));
            assert!(setting.validate("0").is_err());
            assert!(setting.validate("an hour").is_err());
        }
    }

    #[test]
    fn the_schedule_setting_is_validated() {
        let setting = Setting::AutoUpdateSchedule;
        assert_eq!(setting.validate(""), Ok(()));
        assert_eq!(setting.validate("@never"), Ok(()));
        assert_eq!(setting.validate("H 3 * * *"), Ok(()));
        assert!(setting.validate("0 0 3 * * *").is_err());
        assert!(setting.validate("daily").is_err());
    }

    /// The guard on the drift described on [`Setting::ALL`]: a variant left out
    /// of that list is unreachable by key, which is exactly how two settings
    /// became unwritable without anything failing to compile.
    ///
    /// Iterating `ALL` cannot see a variant that is missing *from* `ALL`, so
    /// the position comes from an exhaustive match instead. A new variant does
    /// not compile until it is given a position here, and it then fails this
    /// test until it is added to `ALL` too.
    #[test]
    fn every_setting_is_reachable_by_its_key() {
        fn position(setting: Setting) -> usize {
            match setting {
                Setting::VersionCheckInterval => 0,
                Setting::AutoUpdateSchedule => 1,
                Setting::BuildOnNewVersion => 2,
                Setting::PersistentBuilddir => 3,
                Setting::DateFormat => 4,
                Setting::JobTimeout => 5,
                Setting::MaxArtifactSize => 6,
                Setting::MakepkgConf => 7,
                Setting::PacmanConf => 8,
                Setting::ParseNetwork => 9,
                Setting::BuildSshKey => 10,
                Setting::BuildLocalNetwork => 11,
            }
        }

        let mut listed = [false; Setting::ALL.len()];
        for setting in Setting::ALL {
            let key = setting.meta().key;
            let found = Setting::from_key(key).unwrap_or_else(|| panic!("{key} is not in ALL"));
            assert_eq!(found.meta().key, key);
            listed[position(setting)] = true;
        }
        assert!(
            listed.iter().all(|&seen| seen),
            "a setting is missing from Setting::ALL"
        );
    }

    #[test]
    fn keys_and_env_names_are_unique() {
        let mut keys: Vec<_> = Setting::ALL.iter().map(|s| s.meta().key).collect();
        let count = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), count, "two settings share a key");

        let mut envs: Vec<_> = Setting::ALL
            .iter()
            .filter_map(|s| s.meta().env_name)
            .collect();
        let count = envs.len();
        envs.sort_unstable();
        envs.dedup();
        assert_eq!(
            envs.len(),
            count,
            "two settings share an environment variable"
        );
    }
}
