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
use std::path::Path;

use anyhow::{Result, anyhow};
use std::time::Duration;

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

    make_private(&cfg.dirs);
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

/// Make the build directory mode 0700 when it is not there, and warn when it
/// is open to others: a build can leave a setuid-root file in it, and Docker
/// cannot bind a directory `nosuid`.
fn make_private(dirs: &BuildDirs) {
    let dir = &dirs.local;
    let made = DirBuilder::new().recursive(true).mode(0o700).create(dir);
    match made.and_then(|()| fs::metadata(dir)) {
        Err(e) => tracing::warn!("creating {}: {e}", dir.display()),
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
            tracing::warn!("{}", open_warning(dirs, meta.permissions().mode()));
        }
        Ok(_) => {}
    }
}

/// The warning for a build directory of mode `mode` that others can reach.
///
/// It names the directory as the user sees it: the host side of the bind
/// when the worker runs in a container, where `dirs.local` is a path inside
/// that container.
fn open_warning(dirs: &BuildDirs, mode: u32) -> String {
    let mode = mode & 0o7777;
    let chmod = format!("chmod 700 {}", shell_quote(&dirs.host));
    let (place, fix) = if dirs.host == dirs.local {
        (String::new(), format!("Run `{chmod}`"))
    } else {
        (
            format!(" ({} in this container)", dirs.local.display()),
            format!("On the Docker host, run `{chmod}`"),
        )
    };
    format!(
        "BUILD_ARTIFACT_DIR {}{place} is mode {mode:o}: whatever else can reach it can run \
         a setuid file that a build leaves there. {fix}, and keep it owned by this worker's \
         user. See {BUILD_DIR_DOCS}",
        dirs.host.display()
    )
}

/// `path` as one word for a POSIX shell: in single quotes, each `'` in it
/// written `'\''`.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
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
        make_private(&host_dirs(&dir));
        assert_eq!(mode(&dir), 0o700);
        // One that is there already is left as it is, only warned about.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        make_private(&host_dirs(&dir));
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
            warning.contains("On the Docker host, run `chmod 700 '/srv/aurcache/builds'`"),
            "{warning}"
        );
        assert!(warning.ends_with(BUILD_DIR_DOCS), "{warning}");

        let warning = open_warning(&host_dirs(Path::new("/var/lib/builds")), 0o775);
        assert!(
            warning.starts_with("BUILD_ARTIFACT_DIR /var/lib/builds is mode 775:"),
            "{warning}"
        );
        assert!(
            warning.contains("Run `chmod 700 '/var/lib/builds'`"),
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
            warning.contains(r"Run `chmod 700 '/srv/it'\''s'`"),
            "{warning}"
        );
    }
}
