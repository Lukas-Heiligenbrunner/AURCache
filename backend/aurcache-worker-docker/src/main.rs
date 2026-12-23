//! The AURCache Docker worker.
//!
//! Enrolls and claims jobs exactly like `aurcache-worker` — same protocol, same
//! identity, same worker row — but builds each package in a container spawned
//! from the builder image instead of a `devtools` chroot.
//!
//! Told to stop (SIGTERM, SIGINT), it claims nothing more, stops the builds
//! it holds, which removes their containers and directories, and reports
//! each to the server as interrupted.

use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Component, Path};
use std::time::Duration;

use anyhow::{Result, anyhow};

use aurcache_common::shell::quote_argument;
use aurcache_worker_core::enroll;
use aurcache_worker_core::executor::Executor;
use aurcache_worker_core::identity::Identity;
use aurcache_worker_core::runner::Runner;
use aurcache_worker_core::shutdown::{self, StopSignals};
use aurcache_worker_docker::config::{self, BuildDirs, Config};
use aurcache_worker_docker::executor::DockerExecutor;

/// How long this worker, once told to stop, gives its builds to be stopped,
/// cleaned up after and reported. `docker stop` waits ten seconds
/// before it kills, and a service manager longer.
const WIND_DOWN: Duration = Duration::from_secs(30);
/// Why the build directory must be private, and how to make it so.
const BUILD_DIR_DOCS: &str =
    "https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/docker#build-directory";

#[tokio::main]
async fn main() -> Result<()> {
    aurcache_worker_core::init_tracing();

    let core = config::core_from_env();
    let mut cfg = Config::from_env(&core.settings).ok_or_else(|| {
        anyhow!(
            "BUILD_ARTIFACT_DIR is not set. The Docker worker binds a host directory into each \
             build container and cannot infer that path: set it to a directory the Docker \
             daemon can bind, as it sees it."
        )
    })?;

    let local = make_private(&cfg.dirs.local);
    for warning in startup_warnings(&cfg.dirs, &local) {
        tracing::warn!("{warning}");
    }
    if let Some(files) = cfg.credential.take() {
        // Once now, so that a key that the worker cannot use is left out
        // here, and does not fail every build.
        cfg.credential = match config::usable(files).await {
            Ok(files) => {
                tracing::info!(
                    "Builds fetch their sources with the SSH key {}, as the default key. The \
                     key stays with this worker, in an ssh-agent that it starts for each build",
                    files.key.display()
                );
                Some(files)
            }
            Err(unused) => {
                tracing::warn!("{unused}");
                None
            }
        };
    }
    let identity = Identity::load_or_create(&core.data_dir)?;
    let executor = DockerExecutor::connect(cfg, identity.tag().to_string()).await?;

    // Waits out a server that is not up yet; see `enroll::enroll`.
    let client = enroll::enroll(&core, &identity, DockerExecutor::KIND).await?;

    // From here on, and not before: until something listens, a stop signal
    // ends the process by itself, which is right while it holds no build.
    let mut signals = StopSignals::listen()?;
    let runner = Runner::new(core, client, executor);
    shutdown::run_until_told_to_stop(runner, &mut signals, WIND_DOWN).await?;
    Ok(())
}

/// Create `dir` mode 0700 when it is not there, and return its mode.
///
/// A directory that is there already keeps its mode: [`startup_warnings`]
/// says what to do about one that is open.
fn make_private(dir: &Path) -> std::io::Result<u32> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    Ok(fs::metadata(dir)?.permissions().mode())
}

/// What to warn of at startup about the build directory, given `local`, what
/// [`make_private`] made of its local side.
fn startup_warnings(dirs: &BuildDirs, local: &std::io::Result<u32>) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(warning) = host_warning(dirs) {
        warnings.push(warning);
    }
    match local {
        Err(e) => warnings.push(format!(
            "Cannot create the build directory {}: {e}. Create it, owned by this worker's \
             user and mode 700, or set BUILD_ARTIFACT_DIR_LOCAL to the path at which this \
             worker sees BUILD_ARTIFACT_DIR",
            dirs.local.display()
        )),
        // A build can leave a setuid-root file in the directory, and Docker
        // cannot bind it `nosuid`.
        Ok(mode) if mode & 0o077 != 0 => warnings.push(open_warning(dirs, *mode)),
        Ok(_) => {}
    }
    warnings
}

/// The warning for a build directory of mode `mode` that others can reach.
///
/// It names the directory as the user sees it: the host side of the bind
/// when the worker runs in a container, where `dirs.local` is a path inside
/// that container. A host side that is not a path is left out.
fn open_warning(dirs: &BuildDirs, mode: u32) -> String {
    let mode = mode & 0o7777;
    let chmod = |dir: &Path| format!("chmod 700 {}", quote_argument(&dir.to_string_lossy()));
    let (subject, fix) = if !dirs.host.is_absolute() {
        (
            format!("The build directory {}", dirs.local.display()),
            format!("Run `{}`", chmod(&dirs.local)),
        )
    } else if dirs.host == dirs.local {
        (
            format!("BUILD_ARTIFACT_DIR {}", dirs.host.display()),
            format!("Run `{}`", chmod(&dirs.host)),
        )
    } else {
        (
            format!(
                "BUILD_ARTIFACT_DIR {} ({} in this container)",
                dirs.host.display(),
                dirs.local.display()
            ),
            format!("On the Docker host, run `{}`", chmod(&dirs.host)),
        )
    };
    format!(
        "{subject} is mode {mode:o}: whatever else can reach it can run a setuid file that a \
         build leaves there. {fix}, and keep it owned by this worker's user. See \
         {BUILD_DIR_DOCS}"
    )
}

/// The warning for a `BUILD_ARTIFACT_DIR` that is not an absolute path.
///
/// Each build binds a directory under it. Docker reads a source that is not
/// absolute as a volume name, and refuses one with a `/` in it. Podman does
/// too, except for a `./` or `../` path, which it reads from its service's
/// working directory.
fn host_warning(dirs: &BuildDirs) -> Option<String> {
    let host = &dirs.host;
    if host.is_absolute() {
        return None;
    }
    let engines = match host.components().next() {
        Some(Component::CurDir | Component::ParentDir) => {
            "Docker refuses it as a volume name, and Podman reads it from its service's \
             working directory, not from this worker's"
        }
        _ => {
            "Docker and Podman read it as a volume name, and refuse to bind a build's \
              directory inside a volume"
        }
    };
    Some(format!(
        "BUILD_ARTIFACT_DIR {} is not an absolute path. {engines}. Set BUILD_ARTIFACT_DIR to \
         an absolute directory on the container host. If this worker runs in a container, \
         mount that directory at {} in it. If this worker runs on the host, set \
         BUILD_ARTIFACT_DIR_LOCAL to the same path. See {BUILD_DIR_DOCS}",
        host.display(),
        dirs.local.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(dir: &Path) -> u32 {
        fs::metadata(dir).unwrap().permissions().mode() & 0o777
    }

    /// The directories of a worker that runs on the host: one path for both.
    fn host_dirs(dir: &Path) -> BuildDirs {
        BuildDirs {
            host: dir.to_path_buf(),
            local: dir.to_path_buf(),
        }
    }

    #[test]
    fn the_directory_is_made_for_its_owner_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("above/builds");
        assert_eq!(make_private(&dir).unwrap() & 0o777, 0o700);
        assert_eq!(mode(&dir), 0o700);
        // One that is there already is left as it is, only warned about.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(make_private(&dir).unwrap() & 0o777, 0o755);
        assert_eq!(mode(&dir), 0o755);
    }

    /// In a container, the warning names the host path that the user can
    /// change, and the fix for it.
    #[test]
    fn the_warning_names_the_host_directory_and_the_fix() {
        let dirs = BuildDirs {
            host: "/srv/aurcache/builds".into(),
            local: "/app/builds".into(),
        };
        let warning = open_warning(&dirs, 0o40755);
        assert!(
            warning.starts_with(
                "BUILD_ARTIFACT_DIR /srv/aurcache/builds (/app/builds in this container) \
                 is mode 755:"
            ),
            "{warning}"
        );
        assert!(
            warning.contains("On the Docker host, run `chmod 700 /srv/aurcache/builds`"),
            "{warning}"
        );
        assert!(warning.ends_with(BUILD_DIR_DOCS), "{warning}");

        let warning = open_warning(&host_dirs(Path::new("/var/lib/builds")), 0o775);
        assert!(
            warning.starts_with("BUILD_ARTIFACT_DIR /var/lib/builds is mode 775:"),
            "{warning}"
        );
        assert!(
            warning.contains("Run `chmod 700 /var/lib/builds`"),
            "{warning}"
        );
    }

    /// The suggested command changes the named directory, whatever is in
    /// its path.
    #[test]
    fn the_fix_quotes_the_path_for_the_shell() {
        let warning = open_warning(&host_dirs(Path::new("/srv/my builds")), 0o755);
        assert!(
            warning.contains("Run `chmod 700 '/srv/my builds'`"),
            "{warning}"
        );
        let warning = open_warning(&host_dirs(Path::new("/srv/it's")), 0o755);
        assert!(
            warning.contains(r#"Run `chmod 700 '/srv/it'"'"'s'`"#),
            "{warning}"
        );
    }

    /// The directories of a worker in a container, whose `BUILD_ARTIFACT_DIR`
    /// is `host`.
    fn in_container(host: &str) -> BuildDirs {
        BuildDirs {
            host: host.into(),
            local: "/app/builds".into(),
        }
    }

    /// The steps that follow either text for a path that is not absolute.
    const HOST_STEPS: &str = "Set BUILD_ARTIFACT_DIR to an absolute directory on the container \
                              host. If this worker runs in a container, mount that directory at \
                              /app/builds in it. If this worker runs on the host, set \
                              BUILD_ARTIFACT_DIR_LOCAL to the same path.";

    /// An absolute directory that only its owner can reach is not warned of.
    #[test]
    fn a_private_absolute_directory_gives_no_warning() {
        let dirs = in_container("/srv/aurcache/builds");
        assert_eq!(startup_warnings(&dirs, &Ok(0o40700)), Vec::<String>::new());
    }

    /// An absolute directory that others can reach is told to be `chmod`ed.
    #[test]
    fn an_open_absolute_directory_gives_the_chmod() {
        let dirs = in_container("/srv/aurcache/builds");
        let warnings = startup_warnings(&dirs, &Ok(0o40755));
        assert_eq!(warnings, vec![open_warning(&dirs, 0o40755)]);
    }

    /// A volume name cannot hold build directories: the fix is a host
    /// directory. Whether the local side is open is still checked, and its
    /// fix names the local path, as the volume name is not one.
    #[test]
    fn a_volume_name_is_told_to_be_a_host_directory() {
        let dirs = in_container("artifact_cache");
        let warnings = startup_warnings(&dirs, &Ok(0o40755));
        let [volume, open] = warnings.as_slice() else {
            panic!("{warnings:?}");
        };
        assert!(
            volume.starts_with(
                "BUILD_ARTIFACT_DIR artifact_cache is not an absolute path. Docker and \
                 Podman read it as a volume name"
            ),
            "{volume}"
        );
        assert!(volume.contains(HOST_STEPS), "{volume}");
        assert!(!volume.contains("chmod"), "{volume}");
        assert!(volume.ends_with(BUILD_DIR_DOCS), "{volume}");
        assert!(
            open.starts_with("The build directory /app/builds is mode 755:"),
            "{open}"
        );
        assert!(open.contains("Run `chmod 700 /app/builds`"), "{open}");

        let warnings = startup_warnings(&dirs, &Ok(0o40700));
        assert_eq!(warnings, vec![volume.clone()]);
    }

    /// Podman binds a `./` or `../` path from its own working directory, so
    /// it is told apart from a volume name.
    #[test]
    fn a_relative_path_is_told_to_be_absolute() {
        for host in ["./builds", "../builds"] {
            let warnings = startup_warnings(&in_container(host), &Ok(0o40700));
            let [relative] = warnings.as_slice() else {
                panic!("{warnings:?}");
            };
            assert!(
                relative.starts_with(&format!(
                    "BUILD_ARTIFACT_DIR {host} is not an absolute path. Docker refuses it as a \
                     volume name, and Podman reads it from its service's working directory"
                )),
                "{relative}"
            );
            assert!(relative.contains(HOST_STEPS), "{relative}");
        }
    }

    /// A directory that the worker cannot create is told how to make it.
    #[test]
    fn a_directory_not_created_is_told_how_to_make_it() {
        let dirs = in_container("/srv/aurcache/builds");
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let warnings = startup_warnings(&dirs, &Err(denied));
        let [missing] = warnings.as_slice() else {
            panic!("{warnings:?}");
        };
        assert!(
            missing.starts_with("Cannot create the build directory /app/builds: "),
            "{missing}"
        );
        assert!(
            missing.contains("set BUILD_ARTIFACT_DIR_LOCAL"),
            "{missing}"
        );
    }
}
