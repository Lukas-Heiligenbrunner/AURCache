//! Configuration for the Docker worker.
//!
//! The environment variables keep the names and meanings deployments already
//! set: `BUILDER_IMAGE`, `BUILD_ARTIFACT_DIR`, `BUILD_ARTIFACT_DIR_LOCAL`. The
//! two limits are declared settings as well (see [`crate::settings`]), so they
//! can also be set from the server; set in the environment, they pin.

use crate::settings::keys;
use aurcache_common::shell::quote_argument;
use aurcache_common::version::{Component, full_version};
use aurcache_worker_container::arch::ARCHES;
use aurcache_worker_container::ssh::agent::StartError;
use aurcache_worker_container::ssh::{
    CredentialFiles, HOSTS_VARIABLE, KEY_VARIABLE, LoadError, Unpaired,
};
use aurcache_worker_core::config::{CoreConfig, env_opt};
use aurcache_worker_core::settings::WorkerSettings;
use std::fmt;
use std::path::{Path, PathBuf};

/// Where a build directory lives, from two points of view.
///
/// In the single-container topology the worker writes into a path inside its
/// own filesystem, but the Docker daemon binds the *host* path — they are the
/// same directory reached by different routes, and confusing them yields a
/// container with an empty bind mount and no explanation.
#[derive(Clone, Debug)]
pub struct BuildDirs {
    /// Path as the Docker daemon sees it (`BUILD_ARTIFACT_DIR`).
    pub host: PathBuf,
    /// Path as this process sees it.
    pub local: PathBuf,
}

/// Fully-resolved configuration for the Docker worker.
#[derive(Clone, Debug)]
pub struct Config {
    /// Image each build container is created from (`BUILDER_IMAGE`).
    pub builder_image: String,
    /// Where build directories go, host and local views.
    pub dirs: BuildDirs,
    /// The declared settings, as read from the worker's resolution of them.
    pub tunables: Tunables,
    /// The SSH key builds fetch their sources with, which stays with the
    /// worker, in an ssh-agent (`WORKER_GIT_SSH_KEY`,
    /// `WORKER_SSH_KNOWN_HOSTS`). [`usable`] says whether the worker can
    /// load it.
    pub credential: Option<CredentialFiles>,
}

/// Why the worker builds without the SSH key that its environment names.
/// Shown, it says what to do about it.
///
/// An environment can name a key that nobody meant for this worker, so a key
/// that it cannot use is a warning, and not a reason to stop.
#[derive(Debug)]
pub enum UnusedKey {
    /// Only one of the two variables is set.
    Unpaired(Unpaired),
    /// The worker cannot load the key from `files`.
    Unloadable {
        files: CredentialFiles,
        error: LoadError,
    },
}

impl fmt::Display for UnusedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (files, error) = match self {
            Self::Unpaired(Unpaired::KeyAlone) => {
                return write!(
                    f,
                    "{KEY_VARIABLE} is set and {HOSTS_VARIABLE} is not, so the worker builds \
                     without the SSH key. To use the key, set {HOSTS_VARIABLE} to a file with \
                     the host keys of its servers, for example the output of `ssh-keyscan \
                     github.com`. If not, unset {KEY_VARIABLE}."
                );
            }
            Self::Unpaired(Unpaired::HostsAlone) => {
                return write!(
                    f,
                    "{HOSTS_VARIABLE} is set and {KEY_VARIABLE} is not, so the worker ignores \
                     {HOSTS_VARIABLE}. To give builds an SSH key, set {KEY_VARIABLE} to the \
                     file of the key. If not, unset {HOSTS_VARIABLE}."
                );
            }
            Self::Unloadable { files, error } => (files, error),
        };
        f.write_str("The worker builds without the SSH key, because ")?;
        match error {
            LoadError::HostKeys { path, error } => unreadable(f, HOSTS_VARIABLE, path, error),
            LoadError::Agent(StartError::KeyUnreadable { key, error }) => {
                unreadable(f, KEY_VARIABLE, key, error)
            }
            LoadError::Agent(StartError::NoOpenSsh { program }) => write!(
                f,
                "{program} is not installed where the worker runs. To use the key, install \
                 OpenSSH there"
            ),
            LoadError::Agent(StartError::Passphrase { key }) => write!(
                f,
                "ssh-add refused the key {} and gave no reason. ssh-add does this with a key \
                 that has a passphrase, which the worker cannot enter. To use the key, remove \
                 its passphrase with `ssh-keygen -p -N '' -f {}`",
                key.display(),
                quote_argument(&key.to_string_lossy())
            ),
            LoadError::Agent(StartError::Refused { key, said }) => write!(
                f,
                "ssh-add refused the key {}: {said}. To use the key, set {KEY_VARIABLE} to a \
                 private key that ssh-add takes",
                key.display()
            ),
            LoadError::Agent(StartError::Failed(error)) => write!(
                f,
                "it cannot start an ssh-agent with the key {}: {error:#}. The debug log of the \
                 worker shows what ssh-agent said. To use the key, check that the worker can \
                 make a socket in its temporary directory {}, or set TMPDIR to a short path \
                 that the worker can write to",
                files.key.display(),
                std::env::temp_dir().display()
            ),
        }?;
        write!(
            f,
            ", then restart the worker. If not, unset {KEY_VARIABLE} and {HOSTS_VARIABLE}."
        )
    }
}

/// Write why the worker cannot read the file at `path`, which `variable`
/// names, and how to fix it.
fn unreadable(
    f: &mut fmt::Formatter<'_>,
    variable: &str,
    path: &Path,
    error: &std::io::Error,
) -> fmt::Result {
    let path = path.display();
    if error.kind() == std::io::ErrorKind::NotFound {
        return write!(
            f,
            "{variable} names {path}, which does not exist. To use the key, put the file there, \
             or set {variable} to the right path"
        );
    }
    write!(
        f,
        "it cannot read {variable} {path}: {error}. To use the key, make that file readable to \
         the worker"
    )
}

/// `files`, when the worker can load the key from them. This starts an
/// ssh-agent with the key, and stops it.
///
/// # Errors
///
/// When the worker cannot load the key: then builds go without it.
pub async fn usable(files: CredentialFiles) -> Result<CredentialFiles, UnusedKey> {
    match files.load().await {
        Ok(_) => Ok(files),
        Err(error) => Err(UnusedKey::Unloadable { files, error }),
    }
}

/// The limits each build container gets: the two settings this executor
/// declares, read whole from the declared settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tunables {
    /// CPU limit in milli-CPUs, `0` for unlimited (`CPU_LIMIT`).
    pub cpu_limit: u64,
    /// Memory limit in MB, negative for unlimited (`MEMORY_LIMIT`).
    pub memory_limit: i64,
}

/// The default builder image: `aurcache-builder-v2`, not `aurcache-builder`,
/// which is made for building with paru.
const DEFAULT_BUILDER_IMAGE: &str = "ghcr.io/lukas-heiligenbrunner/aurcache-builder-v2:latest";

/// The protocol configuration for this executor, its settings declared
/// beside the protocol's so registration reports one table.
#[must_use]
pub fn core_from_env() -> CoreConfig {
    let mut core = CoreConfig::from_env(
        full_version(Component::WorkerDocker, env!("CARGO_PKG_VERSION")),
        crate::settings::docker_settings(),
    );
    // Every platform unless told otherwise:
    // each build runs in an image pulled for its platform, and the host's
    // binfmt runs a foreign one. Checking for the handlers instead would
    // stop builds that used to work, since a container rarely sees them.
    if env_opt("WORKER_ARCHES").is_none() {
        core.arches = ARCHES.iter().map(ToString::to_string).collect();
    }
    core
}

impl Config {
    /// Build a [`Config`] from the process environment and `settings`, the
    /// worker's resolution of its declared ones.
    ///
    /// Returns `None` when `BUILD_ARTIFACT_DIR` is unset: without a host path
    /// for the bind mount there is nothing this executor can do, and guessing
    /// one would produce containers that silently build into nowhere.
    ///
    /// An SSH key named without the hosts it is used with, or the other way
    /// round, is left out, with a warning.
    #[must_use]
    pub fn from_env(settings: &WorkerSettings) -> Option<Self> {
        let host = env_opt("BUILD_ARTIFACT_DIR").map(PathBuf::from)?;
        let local = env_opt("BUILD_ARTIFACT_DIR_LOCAL")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join("builds")
            });
        let credential = CredentialFiles::from_vars(env_opt).unwrap_or_else(|unpaired| {
            tracing::warn!("{}", UnusedKey::Unpaired(unpaired));
            None
        });
        Some(Self {
            builder_image: env_opt("BUILDER_IMAGE")
                .unwrap_or_else(|| DEFAULT_BUILDER_IMAGE.to_string()),
            dirs: BuildDirs { host, local },
            tunables: Tunables::from_settings(settings),
            credential,
        })
    }

    /// The same configuration with `settings` in force: the limits read
    /// again from them, and nothing else touched -- the image and the build
    /// directory are the machine's.
    #[must_use]
    pub fn with_settings(&self, settings: &WorkerSettings) -> Self {
        Self {
            tunables: Tunables::from_settings(settings),
            ..self.clone()
        }
    }
}

impl Tunables {
    /// Read the limits from `settings`.
    #[must_use]
    pub fn from_settings(settings: &WorkerSettings) -> Self {
        Self {
            // The declared minimum of 0 keeps a negative CPU limit from ever
            // getting here.
            cpu_limit: u64::try_from(
                settings
                    .integer(keys::CPU_LIMIT)
                    .unwrap_or(crate::settings::DEFAULT_CPU_LIMIT),
            )
            .unwrap_or_default(),
            // Negative is unlimited for memory.
            memory_limit: settings
                .integer(keys::MEMORY_LIMIT)
                .unwrap_or(crate::settings::DEFAULT_MEMORY_LIMIT),
        }
    }

    /// The CPUs a build may use, which size its parallelism; `None` for
    /// unlimited.
    #[must_use]
    pub fn cpus(&self) -> Option<f64> {
        #[expect(
            clippy::cast_precision_loss,
            reason = "a CPU count needs no more than f64's 53 bits"
        )]
        let cpus = self.cpu_limit as f64 / 1000.0;
        (self.cpu_limit > 0).then_some(cpus)
    }

    /// Docker's `NanoCpus`, or `None` for unlimited.
    #[must_use]
    pub fn nano_cpus(&self) -> Option<i64> {
        // Saturated, not panicking: these are operator-controlled numbers and
        // the multiplication would otherwise overflow (and panic in debug)
        // on absurd input — including via the `i64::MAX` fallback itself.
        (self.cpu_limit > 0).then(|| {
            i64::try_from(self.cpu_limit)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000_000)
        })
    }

    /// The limit in bytes, for Docker's `Memory` and `MemorySwap` alike, or
    /// `None` for unlimited.
    #[must_use]
    pub fn memory_bytes(&self) -> Option<i64> {
        (self.memory_limit > 0).then(|| self.memory_limit.saturating_mul(1024 * 1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn cfg(cpu_limit: u64, memory_limit: i64) -> Tunables {
        Tunables {
            cpu_limit,
            memory_limit,
        }
    }

    /// The defaults (`0` CPU, `-1` memory) mean "unlimited"; they
    /// must not be passed to Docker as a literal zero, which means something
    /// else entirely.
    #[test]
    fn zero_and_negative_limits_mean_unlimited() {
        assert_eq!(cfg(0, -1).nano_cpus(), None);
        assert_eq!(cfg(0, -1).memory_bytes(), None);
    }

    #[test]
    fn limits_convert_to_docker_units() {
        assert_eq!(cfg(2000, 512).nano_cpus(), Some(2_000_000_000));
        assert_eq!(cfg(1500, 512).cpus(), Some(1.5));
        assert_eq!(cfg(0, 512).cpus(), None);
        assert_eq!(cfg(2000, 512).memory_bytes(), Some(512 * 1024 * 1024));
    }

    /// A limit set on the server reaches the next container in Docker's units,
    /// and removing it goes back to the default of unlimited.
    ///
    /// Reads the process environment, as the worker does, so it asserts nothing
    /// on a machine that pins either limit -- a pin outranks the server, which
    /// is the point of one.
    #[test]
    fn a_delivered_limit_reaches_the_next_container() {
        use aurcache_common::worker_config::ConfigSnapshot;
        let pinned: Vec<_> = ["CPU_LIMIT", "MEMORY_LIMIT"]
            .into_iter()
            .filter(|var| std::env::var_os(var).is_some())
            .collect();
        if !pinned.is_empty() {
            eprintln!("skipped: {pinned:?} set in this environment");
            return;
        }
        let snapshot = |pairs: &[(&str, &str)]| ConfigSnapshot {
            revision: format!("{pairs:?}"),
            settings: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        };
        let declared =
            WorkerSettings::from_env(aurcache_worker_core::settings::protocol_settings())
                .extended(crate::settings::docker_settings());
        assert_eq!(Tunables::from_settings(&declared), cfg(0, -1));

        let set = declared.with_snapshot(&snapshot(&[
            ("cpu_limit", "1500"),
            ("memory_limit", "2048"),
        ]));
        let limits = Tunables::from_settings(&set);
        assert_eq!(limits.nano_cpus(), Some(1_500_000_000));
        assert_eq!(limits.memory_bytes(), Some(2048 * 1024 * 1024));

        let removed = Tunables::from_settings(&set.with_snapshot(&snapshot(&[])));
        assert_eq!(removed.nano_cpus(), None);
        assert_eq!(removed.memory_bytes(), None);
    }

    /// Absurd operator input saturates instead of overflowing: the old
    /// multiplication panicked in debug builds and wrapped in release.
    #[test]
    fn absurd_limits_saturate_rather_than_overflow() {
        assert_eq!(cfg(u64::MAX, 1).nano_cpus(), Some(i64::MAX));
        assert_eq!(cfg(1, i64::MAX).memory_bytes(), Some(i64::MAX));
    }

    fn files(dir: &std::path::Path) -> CredentialFiles {
        CredentialFiles {
            key: dir.join("key"),
            known_hosts: dir.join("known_hosts"),
        }
    }

    /// Write a new ed25519 key to `files.key`, with `passphrase`, and the
    /// hosts' keys beside it.
    fn keygen(files: &CredentialFiles, passphrase: &str) {
        let made = std::process::Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                passphrase,
                "-C",
                "a test key",
                "-f",
            ])
            .arg(&files.key)
            .status()
            .expect("ssh-keygen is needed to make the test keys");
        assert!(made.success());
        std::fs::write(&files.known_hosts, "github.com ssh-ed25519 AAAA\n").unwrap();
    }

    /// The warning for `files` that the worker cannot load the key from.
    async fn unusable(files: &CredentialFiles) -> String {
        match usable(files.clone()).await {
            Ok(_) => panic!("the worker uses a key that it cannot load"),
            Err(unused) => unused.to_string(),
        }
    }

    #[test]
    fn one_variable_without_the_other_says_how_to_fix_it() {
        assert_eq!(
            UnusedKey::Unpaired(Unpaired::KeyAlone).to_string(),
            "WORKER_GIT_SSH_KEY is set and WORKER_SSH_KNOWN_HOSTS is not, so the worker builds \
             without the SSH key. To use the key, set WORKER_SSH_KNOWN_HOSTS to a file with the \
             host keys of its servers, for example the output of `ssh-keyscan github.com`. If \
             not, unset WORKER_GIT_SSH_KEY."
        );
        assert_eq!(
            UnusedKey::Unpaired(Unpaired::HostsAlone).to_string(),
            "WORKER_SSH_KNOWN_HOSTS is set and WORKER_GIT_SSH_KEY is not, so the worker ignores \
             WORKER_SSH_KNOWN_HOSTS. To give builds an SSH key, set WORKER_GIT_SSH_KEY to the \
             file of the key. If not, unset WORKER_SSH_KNOWN_HOSTS."
        );
    }

    #[tokio::test]
    async fn a_key_that_loads_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        keygen(&files, "");
        assert_eq!(usable(files.clone()).await.unwrap(), files);
    }

    #[tokio::test]
    async fn files_that_do_not_exist_are_named_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        assert_eq!(
            unusable(&files).await,
            format!(
                "The worker builds without the SSH key, because WORKER_SSH_KNOWN_HOSTS names {}, \
                 which does not exist. To use the key, put the file there, or set \
                 WORKER_SSH_KNOWN_HOSTS to the right path, then restart the worker. If not, \
                 unset WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS.",
                files.known_hosts.display()
            )
        );
        std::fs::write(&files.known_hosts, "github.com ssh-ed25519 AAAA\n").unwrap();
        assert_eq!(
            unusable(&files).await,
            format!(
                "The worker builds without the SSH key, because WORKER_GIT_SSH_KEY names {}, \
                 which does not exist. To use the key, put the file there, or set \
                 WORKER_GIT_SSH_KEY to the right path, then restart the worker. If not, unset \
                 WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS.",
                files.key.display()
            )
        );
    }

    /// A directory stands for a file that the worker may not read, which a
    /// test run as root cannot make.
    #[tokio::test]
    async fn files_that_cannot_be_read_are_named_with_the_fix() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        std::fs::write(&files.known_hosts, "github.com ssh-ed25519 AAAA\n").unwrap();
        std::fs::create_dir(&files.key).unwrap();
        assert_eq!(
            unusable(&files).await,
            format!(
                "The worker builds without the SSH key, because it cannot read \
                 WORKER_GIT_SSH_KEY {}: Is a directory (os error 21). To use the key, make that \
                 file readable to the worker, then restart the worker. If not, unset \
                 WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS.",
                files.key.display()
            )
        );
    }

    #[tokio::test]
    async fn a_key_with_a_passphrase_says_how_to_remove_it() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("a b");
        std::fs::create_dir(&spaced).unwrap();
        let files = files(&spaced);
        keygen(&files, "a passphrase");
        let key = files.key.display();
        assert_eq!(
            unusable(&files).await,
            format!(
                "The worker builds without the SSH key, because ssh-add refused the key {key} \
                 and gave no reason. ssh-add does this with a key that has a passphrase, which \
                 the worker cannot enter. To use the key, remove its passphrase with \
                 `ssh-keygen -p -N '' -f '{key}'`, then restart the worker. If not, unset \
                 WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS."
            )
        );
    }

    #[tokio::test]
    async fn what_is_not_a_key_says_what_ssh_add_said() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path());
        std::fs::write(&files.known_hosts, "github.com ssh-ed25519 AAAA\n").unwrap();
        std::fs::write(&files.key, "not a key\n").unwrap();
        let said = unusable(&files).await;
        let start = format!(
            "The worker builds without the SSH key, because ssh-add refused the key {}: ",
            files.key.display()
        );
        let end = ". To use the key, set WORKER_GIT_SSH_KEY to a private key that ssh-add \
                   takes, then restart the worker. If not, unset WORKER_GIT_SSH_KEY and \
                   WORKER_SSH_KNOWN_HOSTS.";
        assert!(said.starts_with(&start) && said.ends_with(end), "{said}");
    }

    /// The causes that a test cannot bring about, as they are shown.
    #[test]
    fn an_agent_that_does_not_start_says_how_to_fix_it() {
        let unloadable = |error| {
            UnusedKey::Unloadable {
                files: files(std::path::Path::new("/etc/aurcache")),
                error: LoadError::Agent(error),
            }
            .to_string()
        };
        assert_eq!(
            unloadable(StartError::NoOpenSsh {
                program: "ssh-agent"
            }),
            "The worker builds without the SSH key, because ssh-agent is not installed where \
             the worker runs. To use the key, install OpenSSH there, then restart the worker. \
             If not, unset WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS."
        );
        assert_eq!(
            unloadable(StartError::Failed(
                anyhow::anyhow!("ssh-agent did not make its socket in time")
                    .context("starting ssh-agent")
            )),
            format!(
                "The worker builds without the SSH key, because it cannot start an ssh-agent \
                 with the key /etc/aurcache/key: starting ssh-agent: ssh-agent did not make its \
                 socket in time. The debug log of the worker shows what ssh-agent said. To use \
                 the key, check that the worker can make a socket in its temporary directory \
                 {}, or set TMPDIR to a short path that the worker can write to, then restart \
                 the worker. If not, unset WORKER_GIT_SSH_KEY and WORKER_SSH_KNOWN_HOSTS.",
                std::env::temp_dir().display()
            )
        );
    }
}
