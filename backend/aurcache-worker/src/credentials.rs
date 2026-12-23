//! Build credentials made available inside the build chroot.
//!
//! Some AUR packages fetch their sources over authenticated transports —
//! `unreal-engine` clones `git+ssh://git@github.com/EpicGames/UnrealEngine`,
//! which requires an SSH key belonging to a GitHub account in the Epic Games
//! organisation. That fetch happens inside the chroot during `makepkg`, not on
//! the server, so the key has to reach the build environment.
//!
//! Two modes, in precedence order:
//!
//! 1. `WORKER_GIT_SSH_KEY` names a key — use exactly that one and generate
//!    nothing. This is the zero-touch path: the credential is provisioned with
//!    the machine, so deployment needs no follow-up action.
//! 2. Otherwise the worker generates an ed25519 keypair under `<data_dir>/ssh`
//!    on first start and logs the **public** half. Onboarding then costs one
//!    manual step: add that public key to the GitHub account. This is the
//!    documented default because a public key can only ever be attached to one
//!    GitHub account while an account may hold many — so N workers each holding
//!    their own key is the shape GitHub wants, not a workaround, and no private
//!    key is ever copied between machines.
//!
//! Generation happens *only* when no key was provided: a second, unused keypair
//! would make "which key is actually in use?" ambiguous at exactly the moment
//! someone is debugging an authentication failure.

use anyhow::{Context, Result};
use aurcache_common::fs::write_public;
use aurcache_common::shell::{pinned_ssh_command, quote_argument};
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::build::{Access, BindMount};
use crate::config::{Config, DroppedEntry};

/// Directory the staged `known_hosts` lives in.
///
/// ssh reads it as the build user in two places: outside the chroot, where
/// `makechrootpkg`'s `download_sources()` runs `makepkg --verifysource`, and
/// inside it, for a PKGBUILD that clones in `prepare()` -- it is bound there,
/// read-only, at the same path (see `job::prepare_bind_mounts`). So
/// [`stage_for_job`] gives it modes that let the build user read it and only
/// the worker write it.
///
/// Not a secret, and so not under the paths `aurcache-sandbox` keeps from the
/// code outside the chroot (`packaging/sandbox-protected`): a `known_hosts`
/// there is one ssh cannot open, which makes every host unknown and every SSH
/// fetch fail at host-key verification. The key is never here: builds use it
/// through the agent.
///
/// The path is stable across jobs: [`stage_for_job`] replaces what is there
/// for each one, and the `known_hosts` path it puts in `GIT_SSH_COMMAND` stays
/// the same.
pub fn known_hosts_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("ssh-known-hosts")
}

/// Where the documentation says how to pin host keys.
const HOST_KEYS_DOCS: &str =
    "https://lukas-heiligenbrunner.github.io/AURCache/docs/workers/credentials#host-keys";

/// Filename of the key the worker generates.
pub const KEY_FILE: &str = "id_ed25519";
/// `known_hosts` filename within that directory.
pub const KNOWN_HOSTS_FILE: &str = "known_hosts";

/// Where the worker generates its own key when none is provided.
pub fn generated_key(data_dir: &Path) -> PathBuf {
    data_dir.join("ssh").join(KEY_FILE)
}

/// A credential staged for a build: the agent holding the key, and the
/// `GIT_SSH_COMMAND` that uses it.
///
/// No key path is carried. The agent loaded the key from where it was
/// configured when the worker started (see [`crate::agent::start`]), and the
/// command must never name it: the build user cannot read the file (see
/// [`git_ssh_command`]).
#[derive(Debug, Clone)]
pub struct StagedCredential {
    pub git_ssh_command: String,
    /// The agent's socket, which builds reach on the same path inside the
    /// chroot and out.
    pub agent_socket: PathBuf,
    /// The host keys that `git_ssh_command` trusts.
    pub host_keys: HostKeys,
}

/// Which host keys a build's ssh trusts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeys {
    /// Only those in the staged copy of `WORKER_SSH_KNOWN_HOSTS`, at this
    /// path, which builds read on the same path inside the chroot and out.
    Pinned(PathBuf),
    /// A host's key on first use, as no `known_hosts` is configured.
    FirstUse,
    /// A host's key on first use, as the configured `known_hosts` does not
    /// exist.
    Missing(MissingHosts),
}

impl HostKeys {
    /// The staged `known_hosts`, when ssh trusts only the hosts it names.
    #[must_use]
    pub fn pinned(&self) -> Option<&Path> {
        match self {
            Self::Pinned(path) => Some(path),
            Self::FirstUse | Self::Missing(_) => None,
        }
    }

    /// The warning for a build, when the configured `known_hosts` does not
    /// exist.
    #[must_use]
    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::Missing(missing) => Some(&missing.warning),
            Self::Pinned(_) | Self::FirstUse => None,
        }
    }
}

/// A `WORKER_SSH_KNOWN_HOSTS` that names a file that does not exist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingHosts {
    /// What the operator is told: the file and how to fix it.
    pub warning: String,
}

/// What `read_known_hosts` found at the path that `WORKER_SSH_KNOWN_HOSTS`
/// names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnownHostsFile {
    /// The file's contents.
    Found(Vec<u8>),
    /// No file.
    Missing(MissingHosts),
}

/// Read the `known_hosts` at `path`, which `WORKER_SSH_KNOWN_HOSTS` names.
///
/// Only a file that does not exist is [`KnownHostsFile::Missing`]. Any other
/// error (a directory, a permission, I/O) is an error: the operator asked
/// for the hosts that the file names and no others.
pub fn read_known_hosts(path: &Path) -> Result<KnownHostsFile> {
    match std::fs::read(path) {
        Ok(hosts) => Ok(KnownHostsFile::Found(hosts)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(KnownHostsFile::Missing(MissingHosts {
                warning: format!(
                    "WORKER_SSH_KNOWN_HOSTS names {path}, which does not exist. SSH sources \
                     accept a host's key on first use until it exists. Create it with \
                     `ssh-keyscan <host> > {path}`, or unset the variable. See {HOST_KEYS_DOCS}",
                    path = path.display()
                ),
            }))
        }
        Err(e) => Err(anyhow::anyhow!(
            "WORKER_SSH_KNOWN_HOSTS names {}, which the worker cannot read: {e}. The worker \
             refuses to build with an SSH key without the host keys that the file pins. Make the \
             file readable to the worker, or set WORKER_SSH_KNOWN_HOSTS to a file that it can read",
            path.display()
        )),
    }
}

/// Which SSH key a build should use, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// Explicitly configured by the operator; never generated or overwritten.
    Provided(PathBuf),
    /// Worker-generated fallback, created on first start if absent.
    Generated(PathBuf),
}

impl KeySource {
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Provided(p) | Self::Generated(p) => p,
        }
    }
}

/// Decide which key this worker builds with.
#[must_use]
pub fn resolve(cfg: &Config) -> KeySource {
    match &cfg.git_ssh_key {
        Some(path) => KeySource::Provided(path.clone()),
        None => KeySource::Generated(generated_key(&cfg.data_dir)),
    }
}

/// Public-key path for a private key, by OpenSSH's `.pub` convention.
#[must_use]
pub fn public_key_path(private: &Path) -> PathBuf {
    let mut name = private.as_os_str().to_os_string();
    name.push(".pub");
    PathBuf::from(name)
}

/// Ensure a generated key exists, creating it on first start.
///
/// A [`KeySource::Provided`] key is never touched — if it is missing that is an
/// operator error, and silently generating a different key in its place would
/// produce authentication failures that look like a server-side problem.
///
/// Returns the public key text when one is available, for logging.
pub async fn ensure(source: &KeySource) -> Result<Option<String>> {
    let path = source.path();
    match source {
        KeySource::Provided(_) => {
            if !path.exists() {
                anyhow::bail!(
                    "WORKER_GIT_SSH_KEY points at {}, which does not exist. Put the key there, \
                     or unset WORKER_GIT_SSH_KEY so that the worker generates one",
                    path.display()
                );
            }
            Ok(None)
        }
        KeySource::Generated(_) => {
            if !path.exists() {
                generate(path).await?;
            }
            Ok(std::fs::read_to_string(public_key_path(path)).ok())
        }
    }
}

/// Generate an ed25519 keypair with `ssh-keygen`.
///
/// Shelling out rather than pulling in an SSH key library keeps the format
/// question with the tool that defines it, and matches how the rest of this
/// crate drives `devtools`.
async fn generate(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            anyhow::anyhow!(
                "The worker cannot make the directory {dir} for its SSH key: {e}. Make {dir} \
                 writable to the worker, or set WORKER_GIT_SSH_KEY to a key of your own",
                dir = dir.display()
            )
        })?;
    }
    let status = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-C", "aurcache-worker", "-f"])
        .arg(path)
        .status()
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "The worker cannot run ssh-keygen to make its SSH key: {e}. Install OpenSSH \
                 where the worker runs, or set WORKER_GIT_SSH_KEY to a key of your own"
            )
        })?;
    anyhow::ensure!(
        status.success(),
        "ssh-keygen did not make the SSH key {} ({status}). Make its directory writable to the \
         worker, or set WORKER_GIT_SSH_KEY to a key of your own",
        path.display()
    );
    Ok(())
}

/// The `GIT_SSH_COMMAND` a build should use.
///
/// The key is **not** named here, and `IdentitiesOnly` is deliberately absent:
/// authentication goes through the ssh-agent the worker runs, reached via
/// `SSH_AUTH_SOCK`. The build user cannot read the key file at all — it belongs
/// to the worker's user and is listed in the sandbox's protected paths — so a
/// `-i` pointing at it would simply fail.
///
/// This is what makes the credential survive the uid split: the agent lets a
/// build *use* the key without ever being able to read it. A hostile PKGBUILD
/// can still ask the agent to authenticate during its own build (agent
/// hijacking is inherent and accepted), but it cannot obtain the key material,
/// so nothing it steals outlives the build.
///
/// With a `known_hosts`, that file is the only say in which hosts are trusted
/// ([`pinned_ssh_command`]).
#[must_use]
pub fn git_ssh_command(known_hosts: Option<&Path>) -> String {
    match known_hosts {
        Some(path) => pinned_ssh_command(path),
        // Without a known_hosts file ssh would prompt, which hangs a
        // non-interactive build forever; accept-new records on first contact
        // and still fails on a *changed* key.
        None => "ssh -o StrictHostKeyChecking=accept-new".to_string(),
    }
}

/// Append worker-local exports to the server-rendered `makepkg.conf`.
///
/// `makepkg.conf` is sourced by `makepkg`, so an `export` here reaches `git`
/// without `makechrootpkg` having to forward environment variables. Keeping it
/// worker-side means credentials never enter the server's job configuration.
///
/// `SSH_AUTH_SOCK` is **set here rather than inherited**, and that is what makes
/// the credential work inside the chroot as well as outside.
///
/// `makechrootpkg` preserves `SSH_AUTH_SOCK` for `download_sources()`, which
/// runs on the worker -- but the build proper runs through a generated
/// `chrootbuild` script under `arch-nspawn`, which carries no environment in at
/// all. So a guard on the variable already being set holds only outside, and a
/// PKGBUILD that clones in `prepare()` -- as `unreal-engine` must, makepkg
/// having no shallow-clone support -- saw no agent.
///
/// Naming the socket explicitly works in both: the same path is bound into the
/// chroot, so the guard is on the socket *existing* rather than on an
/// environment this file cannot count on. Where there is no agent the guard
/// fails and git behaves as if AURCache had never touched the config.
#[must_use]
pub fn augment_makepkg_conf(base: &str, credential: Option<&StagedCredential>) -> String {
    let Some(cred) = credential else {
        return base.to_string();
    };
    let mut out = base.to_string();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("# Added by aurcache-worker: build credentials (see credentials.rs).\n");
    out.push_str("# The socket is named rather than inherited: arch-nspawn carries no\n");
    out.push_str("# environment into the chroot, so a build that fetches there would\n");
    out.push_str("# otherwise see no agent. Guarded on the socket existing, so a worker\n");
    out.push_str("# without a credential is unaffected.\n");
    out.push_str(&format!(
        "if [ -S {sock} ]; then\n    \
         export SSH_AUTH_SOCK={sock}\n    \
         export GIT_SSH_COMMAND={cmd}\nfi\n",
        sock = quote_argument(&cred.agent_socket.display().to_string()),
        cmd = quote_argument(&cred.git_ssh_command)
    ));
    out
}

/// Parse `WORKER_BIND_MOUNTS` (`host:chroot,host:chroot`).
///
/// Entries without exactly one `:` are dropped rather than guessed at: a
/// half-parsed bind mount would silently expose the wrong path into a build.
/// Each one dropped is reported, since a mount the operator asked for and
/// the build never sees is otherwise only discovered as a failing build.
///
/// Each is bound read-write: the variable has no way to ask for less.
#[must_use]
pub fn parse_bind_mounts(raw: &str) -> Vec<BindMount> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter_map(|entry| {
            let pair = entry
                .split_once(':')
                .map(|(host, chroot)| (host.trim(), chroot.trim()))
                .filter(|(host, chroot)| {
                    !host.is_empty() && !chroot.is_empty() && !chroot.contains(':')
                });
            if pair.is_none() {
                let warning = DroppedEntry {
                    var: "WORKER_BIND_MOUNTS",
                    entry,
                    problem: "expected host:chroot",
                };
                tracing::warn!("{warning}");
            }
            pair.map(|(host, chroot)| BindMount {
                host: PathBuf::from(host),
                chroot: PathBuf::from(chroot),
                access: Access::ReadWrite,
            })
        })
        .collect()
}

/// A key `WORKER_GIT_SSH_KEYS` names: the key at `path`, offered to the
/// builds whose package's `build_ssh_key` setting is `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedKey {
    pub name: String,
    pub path: PathBuf,
}

/// The variable that names the keys other than the default one.
const NAMED_KEYS_VAR: &str = "WORKER_GIT_SSH_KEYS";

/// Parse `WORKER_GIT_SSH_KEYS` (`name:path,name:path`).
///
/// An entry is dropped, and reported, when its name is not a key name (see
/// [`aurcache_common::ssh_key::validate_name`]), when it is `default` -- the
/// key `WORKER_GIT_SSH_KEY` names, or the generated one, which this cannot
/// redefine -- when an earlier entry has the name already, or when it has no
/// path. A key the operator meant and the worker does not hold is otherwise
/// only discovered as a build that fails at its fetch.
#[must_use]
pub fn parse_named_keys(raw: &str) -> Vec<NamedKey> {
    let mut keys: Vec<NamedKey> = Vec::new();
    for entry in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((name, path)) = entry
            .split_once(':')
            .map(|(name, path)| (name.trim(), path.trim()))
            .filter(|(_, path)| !path.is_empty())
        else {
            let warning = DroppedEntry {
                var: NAMED_KEYS_VAR,
                entry,
                problem: "expected name:path",
            };
            tracing::warn!("{warning}");
            continue;
        };
        let refusal = if let Err(e) = aurcache_common::ssh_key::validate_name(name) {
            Some(e)
        } else if name == aurcache_common::ssh_key::DEFAULT {
            Some(
                "`default` is the key that WORKER_GIT_SSH_KEY names, or the generated one"
                    .to_string(),
            )
        } else if keys.iter().any(|key| key.name == name) {
            Some(format!("an earlier entry names {name:?} already"))
        } else {
            None
        };
        if let Some(problem) = refusal {
            let warning = DroppedEntry {
                var: NAMED_KEYS_VAR,
                entry,
                problem: &problem,
            };
            tracing::warn!("{warning}");
            continue;
        }
        keys.push(NamedKey {
            name: name.to_string(),
            path: PathBuf::from(path),
        });
    }
    keys
}

/// The warning for the key `name`, which `WORKER_GIT_SSH_KEYS` names at
/// `path`, where there is no file.
#[must_use]
pub fn missing_named_key(name: &str, path: &Path) -> String {
    let path = path.display();
    format!(
        "SSH key {name:?}: {path} does not exist, so a build whose package names the key goes \
         ahead without it. Put the key at {path}, or remove its entry from {NAMED_KEYS_VAR}."
    )
}

/// The warning for the key `name`, from the file `path`, whose agent did not
/// start because of `error`. `socket_dir` is where the build user makes the
/// agent's socket.
#[must_use]
pub fn unstarted_agent(
    name: &str,
    path: &Path,
    error: &anyhow::Error,
    build_user: &str,
    socket_dir: &Path,
) -> String {
    let file = path.display();
    let quoted = aurcache_common::shell::quote_argument(&path.to_string_lossy());
    format!(
        "The worker cannot start an ssh-agent for the SSH key {name:?} ({file}): {error:#}. A \
         build that is offered the key goes ahead without it. To use the key, check that OpenSSH \
         is installed and that the worker can read {file}. Check also that the build user \
         {build_user} can make a socket in {socket_dir}. If the key has a passphrase, remove it \
         with `ssh-keygen -p -N '' -f {quoted}`. Then restart the worker.",
        socket_dir = socket_dir.display()
    )
}

/// The users a key's file is judged for: the worker, which reads it into the
/// key's agent, and the build user, which must not be able to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyReaders {
    /// The uid the worker runs as.
    pub worker: u32,
    /// The build user's uid; `None` when there is no such user.
    pub build: Option<u32>,
}

impl KeyReaders {
    /// This process, and builds run as `build_user`.
    #[must_use]
    pub fn of(build_user: &str) -> Self {
        Self {
            worker: aurcache_chroot::Owner::current().uid,
            build: aurcache_chroot::Owner::of_user(build_user).map(|owner| owner.uid),
        }
    }
}

/// Whether a build could read a key's file itself, rather than only have the
/// key's agent sign with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyFile {
    /// There is none, or the worker cannot look at it: no agent loads it
    /// either, which the worker says when it tries.
    Absent,
    /// A build cannot read it.
    Kept,
    /// A build could read it; `why` names the file, its owner and its mode,
    /// and what of them lets a build in.
    Readable { why: String },
}

/// Whether a build could read the key file at `path`, for `readers`.
///
/// No key file is ever mounted into a chroot, so what matters is the
/// PKGBUILD code that runs outside it, as the build user. That code cannot
/// read a regular file of the worker's own with no permission bit for its
/// group or anyone else, unless the build user is its owner or root. A
/// symlink is judged by the file it leads to.
///
/// Only the owner and mode are judged: whatever grants access past them (an
/// NFSv4 ACL, a FUSE or CIFS mount that does not check permissions) is not
/// seen. A POSIX ACL is, as its mask shows in the group bits.
#[must_use]
pub fn key_file(path: &Path, readers: KeyReaders) -> KeyFile {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return KeyFile::Absent;
    };
    let owner = metadata.uid();
    let mode = metadata.mode() & 0o7777;
    let gap = if !metadata.is_file() {
        "it is not a regular file".to_string()
    } else if owner != readers.worker {
        format!("it is not the worker's own (uid {})", readers.worker)
    } else if readers.build == Some(owner) {
        "builds run as its owner".to_string()
    } else if readers.build == Some(0) {
        "builds run as root, which reads every file".to_string()
    } else if mode & 0o077 != 0 {
        "its mode lets its group or others in".to_string()
    } else {
        return KeyFile::Kept;
    };
    KeyFile::Readable {
        why: format!(
            "{} belongs to uid {owner} and has mode {mode:04o}: {gap}",
            path.display()
        ),
    }
}

/// Refuse to start with a named key whose file a build could read, and warn
/// of a default key's (`default`).
///
/// A build is offered a key through its agent, which signs and never hands
/// the key back; a build that reads the file itself can keep the key. A named
/// key's would then be every build's, not only that of the packages naming
/// it: refused. The default key is offered to every build anyway, and must no
/// more be one a build can keep, but workers have run with such a file: a
/// loud warning, then, rather than a worker that no longer starts.
pub fn check_key_files(default: &Path, named: &[NamedKey], readers: KeyReaders) -> Result<()> {
    let fix = "make it a regular file of the worker's own, with mode 0600 or 0400";
    if let KeyFile::Readable { why } = key_file(default, readers) {
        tracing::warn!(
            "A build can read the default SSH key's file itself, not only use the key through \
             its agent, and so keep the key: {why}. To keep it from builds, {fix}"
        );
    }
    let readable: Vec<String> = named
        .iter()
        .filter_map(|key| match key_file(&key.path, readers) {
            KeyFile::Readable { why } => Some(format!("SSH key {:?}: {why}", key.name)),
            KeyFile::Absent | KeyFile::Kept => None,
        })
        .collect();
    anyhow::ensure!(
        readable.is_empty(),
        "refusing to start: a build could read the file of a key WORKER_GIT_SSH_KEYS names, \
         and so keep the key, whichever package it is for. {}. For each, {fix}",
        readable.join("; ")
    );
    Ok(())
}

/// Stage the build credentials for one job into `dir`, returning the
/// `GIT_SSH_COMMAND` to export; `None` when there is no credential to use.
///
/// A credential is the ssh-agent at `agent_socket`, which loaded the key when
/// the worker started: without one, there is none, whatever key is on disk.
/// So replacing the key takes effect when the worker restarts, not at the
/// next build.
///
/// What is staged is `known_hosts`, **copied** rather than bind-mounted from
/// wherever the operator put it: a docker-secret or root-owned mount would not
/// be readable by the unprivileged build user. Read per job, so a replaced
/// file takes effect on the next build. The destination is shared by every
/// job (see [`known_hosts_dir`]) and replaced each time.
///
/// A configured `known_hosts` that does not exist leaves ssh accepting a
/// host's key on first use, as with none configured, and [`HostKeys::warning`]
/// says so. Any other error reading it fails the job.
pub fn stage_for_job(
    known_hosts: Option<&Path>,
    dir: &Path,
    agent_socket: Option<&Path>,
) -> Result<Option<StagedCredential>> {
    let Some(agent_socket) = agent_socket else {
        return Ok(None);
    };
    let host_keys = match known_hosts.map(read_known_hosts).transpose()? {
        None => HostKeys::FirstUse,
        Some(KnownHostsFile::Found(hosts)) => HostKeys::Pinned(stage_known_hosts(&hosts, dir)?),
        Some(KnownHostsFile::Missing(missing)) => HostKeys::Missing(missing),
    };
    Ok(Some(StagedCredential {
        git_ssh_command: git_ssh_command(host_keys.pinned()),
        agent_socket: agent_socket.to_path_buf(),
        host_keys,
    }))
}

/// Write `hosts` into `dir` as `known_hosts`, readable by every user and
/// writable by the worker alone, and return where it went.
///
/// Written beside the previous copy and renamed over it, never written
/// through it ([`write_public`]):
/// - whatever is at the path is replaced, not followed, whatever the bind
///   keeps out (see `job::known_hosts_bind`): a symlink planted there -- to
///   the worker's mTLS key, say -- gives way to the copy, and what it pointed
///   at is left as it was;
/// - every job reads this one file, and another job's ssh may have it open:
///   that ssh reads the previous copy whole, and one starting after the
///   rename reads this copy whole. Neither ever sees a file being truncated
///   and rewritten under it.
///
/// A directory at the path fails the job instead: the worker never makes one
/// there, so it is not the worker's to remove.
///
/// The modes are the copy's own rather than the source's, so a `0600` secret
/// mount still stages as a file the build user can read.
fn stage_known_hosts(hosts: &[u8], dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("setting the mode of {}", dir.display()))?;
    let staged = dir.join(KNOWN_HOSTS_FILE);
    match write_public(&staged, hosts) {
        Ok(()) => Ok(staged),
        Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => anyhow::bail!(
            "{} is a directory, where the worker stages known_hosts; remove it",
            staged.display()
        ),
        Err(e) => Err(e).with_context(|| format!("writing {}", staged.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str, path: &str) -> NamedKey {
        NamedKey {
            name: name.to_string(),
            path: PathBuf::from(path),
        }
    }

    #[test]
    fn an_agent_that_does_not_start_says_how_to_fix_it() {
        let error =
            anyhow::anyhow!("Permission denied (os error 13)").context("reading /keys/my key");
        assert_eq!(
            unstarted_agent(
                "gitlab",
                Path::new("/keys/my key"),
                &error,
                "aurbuild",
                Path::new("/var/lib/aurcache-worker/agent/gitlab"),
            ),
            "The worker cannot start an ssh-agent for the SSH key \"gitlab\" (/keys/my key): \
             reading /keys/my key: Permission denied (os error 13). A build that is offered the \
             key goes ahead without it. To use the key, check that OpenSSH is installed and that \
             the worker can read /keys/my key. Check also that the build user aurbuild can make a \
             socket in /var/lib/aurcache-worker/agent/gitlab. If the key has a passphrase, \
             remove it with `ssh-keygen -p -N '' -f '/keys/my key'`. Then restart the worker."
        );
    }

    #[test]
    fn a_missing_named_key_says_how_to_fix_it() {
        assert_eq!(
            missing_named_key("gitlab", Path::new("/keys/gitlab")),
            "SSH key \"gitlab\": /keys/gitlab does not exist, so a build whose package names the \
             key goes ahead without it. Put the key at /keys/gitlab, or remove its entry from \
             WORKER_GIT_SSH_KEYS."
        );
    }

    #[test]
    fn named_keys_are_name_path_pairs() {
        assert_eq!(
            parse_named_keys(
                "gitlab:/etc/aurcache-worker/gitlab_ed25519, epic : /run/secrets/epic,"
            ),
            vec![
                named("gitlab", "/etc/aurcache-worker/gitlab_ed25519"),
                named("epic", "/run/secrets/epic"),
            ]
        );
        assert_eq!(parse_named_keys(""), Vec::new());
    }

    /// Only the first `:` separates, so a path may hold one.
    #[test]
    fn a_named_keys_path_may_hold_a_colon() {
        assert_eq!(
            parse_named_keys("gitlab:/keys/a:b"),
            vec![named("gitlab", "/keys/a:b")]
        );
    }

    /// What is no key name, `default`, a name given twice and an entry
    /// without a path are dropped; the rest are kept.
    #[test]
    fn a_named_key_that_cannot_be_one_is_dropped() {
        assert_eq!(
            parse_named_keys(
                "default:/k/d,Gitlab:/k/g,../x:/k/x,gitlab,epic:,gitlab:/k/1,gitlab:/k/2"
            ),
            vec![named("gitlab", "/k/1")]
        );
    }

    /// A key file `name` in `dir`, with `mode`.
    fn key_with_mode(dir: &Path, name: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "key").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    /// This process as the worker, and builds run as another user.
    fn readers() -> KeyReaders {
        let me = aurcache_chroot::Owner::current().uid;
        KeyReaders {
            worker: me,
            build: Some(me + 1),
        }
    }

    /// Why a build could read `path`; panics when it could not.
    fn readable(path: &Path, readers: KeyReaders) -> String {
        match key_file(path, readers) {
            KeyFile::Readable { why } => why,
            other => panic!("{}: {other:?}", path.display()),
        }
    }

    /// A file of the worker's own that only its owner may read is kept from
    /// builds.
    #[test]
    fn a_key_only_the_worker_may_read_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        for mode in [0o600, 0o400] {
            let key = key_with_mode(tmp.path(), &format!("k{mode:o}"), mode);
            assert_eq!(key_file(&key, readers()), KeyFile::Kept);
        }
    }

    /// Any permission bit for the group or others lets a build in, and the
    /// reason names the file, its owner and its mode.
    #[test]
    fn a_key_others_may_read_is_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let me = readers().worker;
        for mode in [0o644, 0o640, 0o604, 0o620] {
            let key = key_with_mode(tmp.path(), &format!("k{mode:o}"), mode);
            let why = readable(&key, readers());
            assert_eq!(
                why,
                format!(
                    "{} belongs to uid {me} and has mode {mode:04o}: its mode lets its group \
                     or others in",
                    key.display()
                )
            );
        }
    }

    /// Mode `0600` keeps no one out who is its owner, or root: a build run
    /// as either reads it.
    #[test]
    fn a_key_the_build_user_owns_or_root_reads_is_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let key = key_with_mode(tmp.path(), "k", 0o600);
        let me = readers().worker;
        let same = KeyReaders {
            worker: me,
            build: Some(me),
        };
        assert!(readable(&key, same).ends_with("builds run as its owner"));
        if me != 0 {
            let root = KeyReaders {
                worker: me,
                build: Some(0),
            };
            assert!(readable(&key, root).ends_with("builds run as root, which reads every file"));
        }
    }

    /// A file of another user's is not one the worker can vouch for.
    #[test]
    fn a_key_of_another_users_is_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let key = key_with_mode(tmp.path(), "k", 0o600);
        let me = readers().worker;
        let elsewhere = KeyReaders {
            worker: me + 2,
            build: Some(me + 1),
        };
        assert!(
            readable(&key, elsewhere)
                .ends_with(&format!("it is not the worker's own (uid {})", me + 2))
        );
    }

    /// A symlink is judged by the file it leads to, not by its own mode.
    #[test]
    fn a_symlink_is_judged_by_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let kept = key_with_mode(tmp.path(), "kept", 0o600);
        let loose = key_with_mode(tmp.path(), "loose", 0o644);
        let to_kept = tmp.path().join("to-kept");
        std::os::unix::fs::symlink(&kept, &to_kept).unwrap();
        let to_loose = tmp.path().join("to-loose");
        std::os::unix::fs::symlink(&loose, &to_loose).unwrap();

        assert_eq!(key_file(&to_kept, readers()), KeyFile::Kept);
        assert!(readable(&to_loose, readers()).contains("its mode lets"));
    }

    /// A directory is no key file, and a missing file no file at all.
    #[test]
    fn a_directory_is_readable_and_a_missing_file_absent() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(readable(tmp.path(), readers()).ends_with("it is not a regular file"));
        assert_eq!(
            key_file(&tmp.path().join("missing"), readers()),
            KeyFile::Absent
        );
    }

    /// A named key a build could read stops the worker from starting, and
    /// says which, with its file, owner and mode. The default key's only
    /// warns.
    #[test]
    fn a_named_key_a_build_could_read_refuses_the_start() {
        let tmp = tempfile::tempdir().unwrap();
        let loose = key_with_mode(tmp.path(), "loose", 0o644);
        let kept = key_with_mode(tmp.path(), "kept", 0o600);
        let me = readers().worker;
        let gitlab = |path: &Path| vec![named("gitlab", path.to_str().unwrap())];

        let error = check_key_files(&kept, &gitlab(&loose), readers())
            .expect_err("a named key a build could read must refuse the start");
        let message = error.to_string();
        assert!(message.starts_with("refusing to start"), "{message}");
        assert!(
            message.contains(&format!(
                "SSH key \"gitlab\": {} belongs to uid {me} and has mode 0644",
                loose.display()
            )),
            "{message}"
        );
        assert!(message.contains("mode 0600 or 0400"), "{message}");

        check_key_files(&loose, &gitlab(&kept), readers())
            .expect("the default key's file only warns");
        check_key_files(&tmp.path().join("missing"), &[], readers())
            .expect("no key at all is no refusal");
    }

    fn cfg_with(key: Option<&str>, data_dir: &str) -> Config {
        let mut cfg = Config::from_process_env();
        cfg.git_ssh_key = key.map(PathBuf::from);
        cfg.data_dir = PathBuf::from(data_dir);
        cfg.ssh_known_hosts = None;
        cfg
    }

    fn credential(socket: &str) -> StagedCredential {
        StagedCredential {
            git_ssh_command: "ssh -o StrictHostKeyChecking=accept-new".to_string(),
            agent_socket: PathBuf::from(socket),
            host_keys: HostKeys::FirstUse,
        }
    }

    #[test]
    fn an_explicit_key_takes_precedence_and_is_never_generated() {
        let source = resolve(&cfg_with(Some("/run/secrets/epic"), "/var/lib/w"));
        assert_eq!(
            source,
            KeySource::Provided(PathBuf::from("/run/secrets/epic"))
        );
    }

    #[test]
    fn without_an_explicit_key_one_is_generated_under_data_dir() {
        let source = resolve(&cfg_with(None, "/var/lib/w"));
        assert_eq!(
            source,
            KeySource::Generated(PathBuf::from("/var/lib/w/ssh/id_ed25519"))
        );
    }

    /// A missing *provided* key must be an error, not a silent fallback to a
    /// generated one — the resulting auth failures would look server-side.
    #[tokio::test]
    async fn a_missing_provided_key_is_an_error() {
        let source = KeySource::Provided(PathBuf::from("/nonexistent/key"));
        assert!(ensure(&source).await.is_err());
    }

    #[test]
    fn public_key_path_follows_openssh_convention() {
        assert_eq!(
            public_key_path(Path::new("/k/id_ed25519")),
            PathBuf::from("/k/id_ed25519.pub")
        );
    }

    /// Authentication goes through the agent, so the command must name no key
    /// and must not set `IdentitiesOnly`, which would suppress agent identities
    /// and break authenticated fetches outright.
    #[test]
    fn git_ssh_command_uses_the_agent_and_sets_host_policy() {
        let with_hosts = git_ssh_command(Some(Path::new("/staged/known_hosts")));
        assert!(!with_hosts.contains("-i "), "must not name a key file");
        assert!(!with_hosts.contains("IdentitiesOnly"));
        assert!(with_hosts.contains("UserKnownHostsFile=/staged/known_hosts"));
        // The configured file is the only one trusted, and a host it does not
        // name is refused rather than accepted.
        for option in [
            "-o GlobalKnownHostsFile=/dev/null",
            "-o KnownHostsCommand=none",
            "-o VerifyHostKeyDNS=no",
            "-o StrictHostKeyChecking=yes",
        ] {
            assert!(with_hosts.contains(option), "{with_hosts}");
        }
        assert!(!with_hosts.contains("accept-new"), "{with_hosts}");
        // No known_hosts must not leave ssh prompting, which would hang a build.
        let without = git_ssh_command(None);
        assert!(without.contains("StrictHostKeyChecking=accept-new"));
    }

    #[test]
    fn makepkg_conf_gains_the_export_only_when_a_credential_exists() {
        let base = "PKGDEST=/output";
        assert_eq!(augment_makepkg_conf(base, None), base);

        let cred = credential("/run/a/agent.sock");
        let augmented = augment_makepkg_conf(base, Some(&cred));
        assert!(augmented.starts_with("PKGDEST=/output\n"));
        assert!(
            augmented.contains("export GIT_SSH_COMMAND='ssh -o StrictHostKeyChecking=accept-new'")
        );
    }

    /// The socket is named, not inherited, and the export is guarded on it
    /// existing.
    ///
    /// `arch-nspawn` carries no environment into the chroot, so a guard on
    /// `$SSH_AUTH_SOCK` already being set held only outside it -- and a
    /// PKGBUILD that clones in `prepare()` therefore saw no agent at all. The
    /// same path is bound into the chroot, so naming it works in both places
    /// while a worker without an agent is still left alone.
    #[test]
    fn the_export_names_the_socket_and_is_guarded_on_it() {
        let cred = credential("/var/lib/aurcache-worker/agent/default/agent.sock");
        let conf = augment_makepkg_conf("PKGDEST=/output", Some(&cred));

        assert!(
            conf.contains("export SSH_AUTH_SOCK=/var/lib/aurcache-worker/agent/default/agent.sock")
        );
        assert!(conf.trim_end().ends_with("fi"));
        // The guard must wrap both exports, not sit beside them.
        let guard = conf
            .find("if [ -S /var/lib/aurcache-worker/agent/default/agent.sock ]")
            .expect("guard names the socket");
        let sock = conf.find("export SSH_AUTH_SOCK").expect("socket export");
        let git = conf.find("export GIT_SSH_COMMAND").expect("git export");
        assert!(
            guard < sock && guard < git,
            "exports must be inside the guard"
        );
        // The key path must never leak into a config the chroot also reads.
        assert!(!conf.contains("/staged/id_ed25519"));
    }

    /// Quoting is load-bearing for operator-controlled paths (a data dir with
    /// a space, `$` or backticks), so it round-trips through a real shell.
    #[test]
    fn hostile_paths_survive_a_real_shell_as_one_value() {
        for hostile in [
            "/data/my dir/agent.sock",
            "/data/$x/`id`/agent.sock",
            "/it's/agent.sock",
        ] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "export PROBE={}; printf %s \"$PROBE\"",
                    quote_argument(hostile)
                ))
                .output()
                .expect("sh should run");
            assert!(out.status.success(), "shell rejected {hostile:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), hostile);
        }
    }

    /// No agent means no credential, and no exports at all, so a worker
    /// without one builds exactly as it would if none of this existed --
    /// whatever key lies on disk.
    #[test]
    fn without_an_agent_there_is_no_credential() {
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("hosts");
        std::fs::write(&hosts, "github.com ssh-ed25519 AAAA").unwrap();
        let staged = stage_for_job(Some(&hosts), &known_hosts_dir(tmp.path()), None).unwrap();
        assert!(staged.is_none());
        assert_eq!(
            augment_makepkg_conf("PKGDEST=/output", staged.as_ref()),
            "PKGDEST=/output"
        );
    }

    #[test]
    fn bind_mounts_parse_pairs_and_drop_malformed_entries() {
        let parsed = parse_bind_mounts("/host/a:/chroot/a, /host/b:/chroot/b");
        assert_eq!(
            parsed,
            vec![
                BindMount {
                    host: PathBuf::from("/host/a"),
                    chroot: PathBuf::from("/chroot/a"),
                    access: Access::ReadWrite,
                },
                BindMount {
                    host: PathBuf::from("/host/b"),
                    chroot: PathBuf::from("/chroot/b"),
                    access: Access::ReadWrite,
                },
            ]
        );
        // Guessing at a half-specified mount could expose the wrong path.
        assert!(parse_bind_mounts("/host/a").is_empty());
        assert!(parse_bind_mounts(":/chroot").is_empty());
        assert!(parse_bind_mounts("/host:").is_empty());
        assert!(parse_bind_mounts("/a:/b:/c").is_empty());
        assert!(parse_bind_mounts("").is_empty());
    }

    /// The key stays where the agent loaded it from: nothing copies it beside
    /// `known_hosts`. `known_hosts` is staged, and named in the command.
    #[test]
    fn staging_copies_known_hosts_and_no_key() {
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("src-hosts");
        std::fs::write(&hosts, "github.com ssh-ed25519 AAAA").unwrap();

        let dest = known_hosts_dir(tmp.path());
        let socket = tmp.path().join("agent.sock");
        let cred = stage_for_job(Some(&hosts), &dest, Some(&socket))
            .unwrap()
            .expect("staged");

        assert_eq!(cred.agent_socket, socket);
        let staged = dest.join(KNOWN_HOSTS_FILE);
        assert_eq!(cred.host_keys, HostKeys::Pinned(staged.clone()));
        assert!(cred.git_ssh_command.contains(&staged.display().to_string()));
        assert!(!cred.git_ssh_command.contains("-i "));
        assert!(!dest.join(KEY_FILE).exists(), "no key is staged");
    }

    /// Staged readable by every user and writable by the worker alone,
    /// whatever modes the source had: a `0600` secret mount copied as it is
    /// would be one the build user's ssh cannot open.
    #[test]
    fn staged_known_hosts_is_readable_by_the_build_user_only_to_read() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("src-hosts");
        std::fs::write(&hosts, "github.com ssh-ed25519 AAAA").unwrap();
        std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o600)).unwrap();

        let dest = known_hosts_dir(tmp.path());
        stage_for_job(Some(&hosts), &dest, Some(&tmp.path().join("agent.sock"))).unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dest.join(KNOWN_HOSTS_FILE)), 0o644);
        assert_eq!(mode(&dest), 0o755);
    }

    /// A configured `known_hosts` that does not exist leaves the build
    /// accepting a host's key on first use, with a warning that names the
    /// setting and the file and says how to fix it. Nothing is staged or
    /// named in the command.
    #[test]
    fn a_configured_known_hosts_that_does_not_exist_accepts_on_first_use() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("no-such-known_hosts");
        let dest = known_hosts_dir(tmp.path());

        let cred = stage_for_job(Some(&missing), &dest, Some(&tmp.path().join("agent.sock")))
            .unwrap()
            .expect("staged");

        assert_eq!(cred.git_ssh_command, git_ssh_command(None));
        assert_eq!(cred.host_keys.pinned(), None);
        let missing = missing.display();
        assert_eq!(
            cred.host_keys.warning(),
            Some(
                format!(
                    "WORKER_SSH_KNOWN_HOSTS names {missing}, which does not exist. SSH sources \
                     accept a host's key on first use until it exists. Create it with \
                     `ssh-keyscan <host> > {missing}`, or unset the variable. See {HOST_KEYS_DOCS}"
                )
                .as_str()
            )
        );
        assert!(!dest.join(KNOWN_HOSTS_FILE).exists());
    }

    /// A `known_hosts` that can be read pins the hosts it names, and warns of
    /// nothing.
    #[test]
    fn a_configured_known_hosts_that_can_be_read_is_pinned() {
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("src-hosts");
        std::fs::write(&hosts, "github.com ssh-ed25519 AAAA").unwrap();
        let dest = known_hosts_dir(tmp.path());

        let cred = stage_for_job(Some(&hosts), &dest, Some(&tmp.path().join("agent.sock")))
            .unwrap()
            .expect("staged");

        let staged = dest.join(KNOWN_HOSTS_FILE);
        assert_eq!(cred.git_ssh_command, git_ssh_command(Some(&staged)));
        assert!(cred.git_ssh_command.contains("StrictHostKeyChecking=yes"));
        assert_eq!(cred.host_keys.warning(), None);
    }

    /// A configured `known_hosts` that exists but cannot be read refuses the
    /// job, naming the setting and the file, rather than building with no
    /// pinned hosts -- which would accept any host on first use. Nothing is
    /// staged.
    #[test]
    fn a_configured_known_hosts_that_cannot_be_read_refuses_the_job() {
        let tmp = tempfile::tempdir().unwrap();
        let unreadable = tmp.path().join("a-directory");
        std::fs::create_dir(&unreadable).unwrap();
        let dest = known_hosts_dir(tmp.path());

        let error = stage_for_job(
            Some(&unreadable),
            &dest,
            Some(&tmp.path().join("agent.sock")),
        )
        .expect_err("an unreadable known_hosts must refuse the job");

        let message = format!("{error:#}");
        assert!(message.contains("WORKER_SSH_KNOWN_HOSTS"), "{message}");
        assert!(
            message.contains(&unreadable.display().to_string()),
            "{message}"
        );
        assert!(message.contains("refuses to build"), "{message}");
        assert!(!dest.join(KNOWN_HOSTS_FILE).exists());
    }

    /// A directory where the copy goes fails the job, naming it, and stays
    /// where it is.
    #[test]
    fn a_directory_where_known_hosts_goes_fails_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let hosts = tmp.path().join("src-hosts");
        std::fs::write(&hosts, "github.com ssh-ed25519 AAAA").unwrap();
        let dest = known_hosts_dir(tmp.path());
        let planted = dest.join(KNOWN_HOSTS_FILE);
        std::fs::create_dir_all(planted.join("inside")).unwrap();

        let error = stage_for_job(Some(&hosts), &dest, Some(&tmp.path().join("agent.sock")))
            .expect_err("a directory is not replaced");

        assert_eq!(
            error.to_string(),
            format!(
                "{} is a directory, where the worker stages known_hosts; remove it",
                planted.display()
            )
        );
        assert!(planted.join("inside").is_dir());
    }

    /// The sandbox keeps the paths in its policy from the PKGBUILD code that
    /// runs outside the chroot -- ssh included -- so `known_hosts` must be
    /// staged outside all of them, or every host is unknown there.
    #[test]
    fn known_hosts_is_staged_where_the_sandbox_lets_ssh_read_it() {
        let policy = include_str!("../../../packaging/sandbox-protected");
        let staged = known_hosts_dir(Path::new("/var/lib/aurcache-worker")).join(KNOWN_HOSTS_FILE);
        for line in policy
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            assert!(
                !staged.starts_with(line),
                "{} is under {line}, which the sandbox protects",
                staged.display()
            );
        }
    }
}
