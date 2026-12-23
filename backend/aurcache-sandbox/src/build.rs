//! The build profile: confine the PKGBUILD code a build runs on the worker,
//! outside its chroot, to that build's own directories.
//!
//! ```text
//! aurcache-sandbox --allow-build-env -- PROGRAM [ARGS]...
//! ```
//!
//! # Why this exists
//!
//! `makechrootpkg` downloads sources **outside** the chroot: its
//! `download_sources()` runs `makepkg --verifysource` on the worker as the
//! build user, and it reads the package's metadata with a plain
//! `source PKGBUILD`. Sourcing a PKGBUILD executes it, so every build runs
//! attacker-supplied code on the worker, outside any chroot, as a user that can
//! write every other build's files -- another package's cached sources, the
//! shared GnuPG keyring, and concurrent jobs' `PKGBUILD`s. Rewriting a
//! neighbour's PKGBUILD also rewrites the checksums it declares, so integrity
//! checks are no defence: they are claims made by the file under attack.
//!
//! # Why only those two sites
//!
//! Landlock refuses `mount(2)` outright for a restricted process -- verified
//! against every combination of handled access rights -- so nothing confined
//! this way can run `arch-nspawn`. The restriction therefore cannot be applied
//! to `makechrootpkg` as a whole; the patched copy the worker runs
//! (`packaging/patch-makechrootpkg.py`) wraps exactly the two sites that
//! execute PKGBUILD code without mounting, and the chroot build proceeds in a
//! process this policy never touched. The worker's own `makepkg
//! --printsrcinfo`, which reads the dependencies a build installs, runs under
//! it too (`aurcache_worker::build_deps`).
//!
//! # Policy
//!
//! - **Writes**: `SRCDEST`, `BUILDDIR` and the working directory, nothing
//!   else. That is right for a build and wrong anywhere else, which is why the
//!   flag says so rather than it being a default.
//! - **Reads**: everything except the paths listed in [`PROTECTED_PATHS_FILE`]
//!   -- the worker's own secrets. A build legitimately reads most of the
//!   filesystem, and reading is not how one build corrupts another; what must
//!   stay secret is short and known. With no list, reads are not restricted.
//!   A link to `/dev/null` in its place, which masks the list, is no list.
//!   A list that is there but cannot be read ([`Ignored`]) protects nothing
//!   either, and the build log has a warning. A FIFO, a device or a list too
//!   large that the build user can open, or an error that can pass, such as
//!   `EIO`, refuses the build.
//! - **UNIX sockets**: on a kernel whose Landlock has
//!   `LANDLOCK_ACCESS_FS_RESOLVE_UNIX` (ABI 9), a build may connect to the
//!   pathname sockets the reads above allow and to nothing beneath a protected
//!   path -- which is where the worker's ssh-agent lives. A build offered the
//!   agent is told so by `SSH_AUTH_SOCK`, and may connect to that one socket
//!   as well. Older kernels cannot say, and leave sockets unrestricted.
//!
//! - **Socket families**: every family but `AF_VSOCK`, and no io_uring
//!   (`seccomp::Policy::NoVsock`, which says why). An emulated process
//!   cannot install the filter, and runs after a warning instead.
//!
//! `--capabilities --agent-dir DIR` builds nothing: it says whether that
//! socket rule would hold for the sockets beneath `DIR`, for a build started
//! now as the user it runs as -- whether this kernel has the right, and the
//! list could be read, protects something and protects `DIR`. The worker asks
//! it, as the build user, before it holds a key only some packages may use.
//!
//! What this cannot do is protect a secret already in the process environment:
//! a PKGBUILD reads it without touching the filesystem. makechrootpkg reaches
//! here through `sudo`, which passes on only what it is told to preserve.

use landlock::{ABI, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr};
use landlock::{RulesetCreatedAttr, RulesetStatus};
use std::convert::Infallible;
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Environment variables naming a directory this build may write.
///
/// `SRCDEST` is the per-package source cache and `BUILDDIR` the per-run work
/// directory; `makechrootpkg` sets both immediately before invoking `makepkg`,
/// so a PKGBUILD cannot influence them.
const WRITABLE_FROM_ENV: [&str; 2] = ["SRCDEST", "BUILDDIR"];

/// The variable naming the ssh-agent socket a build was offered.
///
/// Set by the worker only for a build offered its SSH key, and carried to here
/// by `makechrootpkg`'s `sudo --preserve-env=GNUPGHOME,SSH_AUTH_SOCK` before any
/// PKGBUILD code runs, so a PKGBUILD cannot name one for itself.
const AGENT_SOCKET_FROM_ENV: &str = "SSH_AUTH_SOCK";

/// File listing paths a build may not read, one per line.
///
/// A file rather than an environment variable, because `makechrootpkg` reaches
/// the build through `sudo --preserve-env=GNUPGHOME,SSH_AUTH_SOCK`, which
/// strips everything else -- an env-configured policy silently arrives empty,
/// which looks exactly like a policy that decided to protect nothing.
///
/// It also keeps deployment paths out of the makechrootpkg patch, so that stays
/// a pure mechanical transform.
const PROTECTED_PATHS_FILE: &str = "/etc/aurcache/sandbox-protected";

const USAGE: &str = "usage: aurcache-sandbox --allow-build-env -- PROGRAM [ARGS]...\n       \
                     aurcache-sandbox parse --pkgbuild FILE [--private PATH]... [--network] \
                     -- PROGRAM [ARGS]...\n       \
                     aurcache-sandbox offline -- PROGRAM [ARGS]...\n       \
                     aurcache-sandbox container -- PROGRAM [ARGS]...\n       \
                     aurcache-sandbox --capabilities --agent-dir DIR";

struct Request {
    program: OsString,
    args: Vec<OsString>,
}

/// Why a build was not run.
enum Failure {
    /// The protected-path list is a FIFO or a device, is too large, could not
    /// be read for a reason that can pass, or names a path under a directory
    /// that does not exist.
    BadPolicy(String),
    /// Landlock could not be applied in full.
    Unconfined(String),
    /// The program could not be executed.
    Exec(String),
}

pub fn main(args: impl Iterator<Item = OsString>) -> ExitCode {
    let request = match parse_args(args) {
        Ok(request) => request,
        Err(e) => {
            eprintln!("aurcache-sandbox: {e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&request) {
        Ok(never) => match never {},
        Err(Failure::BadPolicy(e)) => {
            eprintln!("aurcache-sandbox: {e}");
            ExitCode::from(2)
        }
        Err(Failure::Unconfined(e)) => {
            // Fail closed. Running unconfined would silently reinstate the very
            // cross-build write channel this exists to remove, and it would
            // look exactly like success.
            eprintln!("aurcache-sandbox: refusing to run unconfined: {e}");
            ExitCode::from(1)
        }
        Err(Failure::Exec(e)) => {
            eprintln!("aurcache-sandbox: {e}");
            ExitCode::from(127)
        }
    }
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<Request, String> {
    if args.next().is_none_or(|arg| arg != "--allow-build-env") {
        return Err("expected `--allow-build-env`".into());
    }
    if args.next().is_none_or(|arg| arg != "--") {
        return Err("expected `--` after `--allow-build-env`".into());
    }
    let program = args.next().ok_or("missing PROGRAM after `--`")?;
    Ok(Request {
        program,
        args: args.collect(),
    })
}

/// `--capabilities --agent-dir DIR` (the first argument already taken): print
/// [`crate::RESOLVE_UNIX`] when a build started now would be refused the
/// sockets beneath `DIR` but the one it is offered, and otherwise
/// [`crate::NO_RESOLVE_UNIX`] and why not. Runs nothing.
///
/// Asked of the same checks a build makes, as the user this runs as, so it
/// cannot say yes where that user's build would not hold to it: a policy that
/// user cannot read protects nothing from its builds.
pub fn capabilities(args: impl Iterator<Item = OsString>) -> ExitCode {
    let agents = match parse_capabilities_args(args) {
        Ok(agents) => agents,
        Err(e) => {
            eprintln!("aurcache-sandbox: {e}");
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    // No warning about `/` in the list here: the worker drops this stderr
    // when the answer comes, and each build warns in its own log.
    let sockets = agent_sockets(
        resolve_unix_supported(),
        &protected_paths(Path::new(PROTECTED_PATHS_FILE)),
        &agents,
    );
    println!("{}", capability_line(&sockets));
    ExitCode::SUCCESS
}

fn parse_capabilities_args(mut args: impl Iterator<Item = OsString>) -> Result<PathBuf, String> {
    if args.next().is_none_or(|arg| arg != crate::AGENT_DIR_ARG) {
        return Err(format!(
            "expected `{}` after `{}`",
            crate::AGENT_DIR_ARG,
            crate::CAPABILITIES_ARG
        ));
    }
    let dir = args
        .next()
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| format!("missing DIR after `{}`", crate::AGENT_DIR_ARG))?;
    if let Some(extra) = args.next() {
        return Err(format!("unexpected `{}`", extra.to_string_lossy()));
    }
    Ok(PathBuf::from(dir))
}

/// Whether a build would be refused the sockets beneath the agents' directory.
#[derive(Debug, PartialEq, Eq)]
enum AgentSockets {
    /// Refused, but for the one socket a build is offered.
    Refused,
    /// This kernel's Landlock cannot restrict UNIX sockets.
    KernelCannot,
    /// There is no list, or it lists nothing: nothing is protected.
    NothingProtected,
    /// The list is there but cannot be read: nothing is protected.
    Ignored {
        /// What is wrong with it ([`Ignored::what`]).
        what: String,
        /// How to fix it ([`Ignored::fix`]).
        fix: String,
    },
    /// The list names only `/`, which is ignored: nothing is protected.
    OnlyRoot,
    /// The list is a FIFO or a device, is too large, could not be read for a
    /// reason that can pass, or names a path under a missing directory: every
    /// build is refused.
    BadPolicy(String),
    /// The list does not protect the agents' directory.
    AgentsUnprotected(PathBuf),
}

/// The [`AgentSockets`] for `agents`, from whether this kernel can restrict
/// UNIX sockets (`kernel_can`) and the protected-path list as it was read,
/// or why it could not be.
fn agent_sockets(kernel_can: bool, policy: &Result<Listed, String>, agents: &Path) -> AgentSockets {
    // A list that is wrong first, whatever the kernel: it is what an
    // administrator must fix.
    let (protected, roots) = match policy {
        Ok(Listed::Read(Policy { protected, roots })) => (protected, roots),
        Ok(Listed::Ignored(ignored)) => {
            let file = Path::new(PROTECTED_PATHS_FILE);
            return AgentSockets::Ignored {
                what: ignored.what(file),
                fix: ignored.fix(file),
            };
        }
        Err(e) => return AgentSockets::BadPolicy(e.clone()),
    };
    if let Err(e) = check_parents(protected) {
        return AgentSockets::BadPolicy(e);
    }
    if !kernel_can {
        return AgentSockets::KernelCannot;
    }
    if protected.is_empty() && !roots.is_empty() {
        return AgentSockets::OnlyRoot;
    }
    if protected.is_empty() {
        return AgentSockets::NothingProtected;
    }
    if !protects(protected, agents) {
        return AgentSockets::AgentsUnprotected(agents.to_path_buf());
    }
    AgentSockets::Refused
}

/// Whether `protected` keeps builds out of `dir`: where `dir` really is, it
/// is one of its paths, where that really is, or beneath one.
///
/// Judged by real paths alone, as a rule applies to what a path resolves to:
/// `dir` spelled beneath a protected path -- through a symlink out of it, or
/// with `..` -- may be anywhere. A path that cannot be resolved protects
/// nothing, and a `dir` that cannot be is not protected.
fn protects(protected: &[PathBuf], dir: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(dir) else {
        return false;
    };
    protected
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .any(|path| real.starts_with(path))
}

/// What `--capabilities` prints for `sockets`: one line, the capability or
/// its absence and why.
fn capability_line(sockets: &AgentSockets) -> String {
    let why = match sockets {
        AgentSockets::Refused => return crate::RESOLVE_UNIX.to_string(),
        AgentSockets::KernelCannot => "kernel (this kernel's Landlock cannot restrict UNIX \
                                       sockets: that takes Landlock ABI 9, Linux 7.1 or later)"
            .to_string(),
        AgentSockets::BadPolicy(e) => format!("bad policy ({e})"),
        AgentSockets::NothingProtected => format!(
            "no policy ({PROTECTED_PATHS_FILE} is missing or lists nothing, so builds \
             are not kept from any path)"
        ),
        AgentSockets::Ignored { what, fix } => {
            format!("no policy ({what}, so builds are not kept from any path; {fix})")
        }
        AgentSockets::OnlyRoot => format!(
            "no policy ({PROTECTED_PATHS_FILE} names only `/`, which protects nothing and is \
             ignored, so builds are not kept from any path; list the directories to protect, \
             see {}/setup/native#aurcache-build-the-patched-makechrootpkg)",
            crate::DOCS_URL
        ),
        AgentSockets::AgentsUnprotected(agents) => format!(
            "policy misses the agents ({PROTECTED_PATHS_FILE} lists neither {} nor a \
             directory above it, where it really is; add it, and create it if it is missing)",
            agents.display()
        ),
    };
    format!("{}: {why}", crate::NO_RESOLVE_UNIX)
}

/// Confine this process and exec the program; returns only on failure.
fn run(request: &Request) -> Result<Infallible, Failure> {
    let file = Path::new(PROTECTED_PATHS_FILE);
    let Policy { protected, roots } = match protected_paths(file).map_err(Failure::BadPolicy)? {
        Listed::Read(policy) => policy,
        Listed::Ignored(ignored) => {
            eprintln!("{}", ignored.warning(file));
            Policy::default()
        }
    };
    crate::warn_about_roots(
        &roots,
        &format!("the protected-path list {}", file.display()),
        &format!(
            "{}/setup/native#aurcache-build-the-patched-makechrootpkg",
            crate::DOCS_URL
        ),
    );
    check_parents(&protected).map_err(Failure::BadPolicy)?;
    let read = if protected.is_empty() {
        Vec::new()
    } else {
        crate::read_grants_excluding(&protected, crate::list_dir)
    };
    let sockets = unix_sockets(!read.is_empty() && resolve_unix_supported(), |key| {
        std::env::var_os(key).map(PathBuf::from)
    });
    restrict(&writable_dirs(), &read, &sockets).map_err(|e| Failure::Unconfined(e.to_string()))?;
    let vsock = crate::seccomp::refuse_vsock().map_err(Failure::Unconfined)?;
    if let Some(warning) = vsock.warning() {
        eprintln!("{warning}");
    }

    let err = std::process::Command::new(&request.program)
        .args(&request.args)
        .exec();
    Err(Failure::Exec(format!(
        "cannot execute {}: {err}",
        request.program.to_string_lossy()
    )))
}

/// Refuse a protected path whose parent does not exist.
///
/// The path itself need not exist -- a worker protects its identity file
/// before enrollment has written it, and the walk is path-based, so a name
/// absent from the listing is simply never granted, and a file created there
/// later inherits that (its parent is an exclusion ancestor, so it is never
/// blanket-granted).
///
/// The *parent* must exist, though. A typo there -- `/vr/lib/...` for
/// `/var/lib/...` -- would leave the real directory granted wholesale,
/// producing a policy that reads as protection and is not. It is checked
/// where the path is protected ([`placed`]), so a path reached through a
/// symlink into a missing directory is refused the same way. A listed path
/// that is itself such a link is not: it is placed where the link is.
fn check_parents(protected: &[PathBuf]) -> Result<(), String> {
    for path in protected {
        let parent = path.parent().unwrap_or_else(|| Path::new("/"));
        if !parent.is_dir() {
            return Err(format!(
                "parent of protected path {} does not exist ({}); \
                 refusing to build a policy that would leave it granted",
                path.display(),
                parent.display()
            ));
        }
    }
    Ok(())
}

/// Collect the directories this build is allowed to write.
fn writable_dirs() -> Vec<PathBuf> {
    resolve_writable_dirs(
        |key| std::env::var_os(key).map(PathBuf::from),
        std::env::current_dir().ok(),
    )
}

/// Pure form of [`writable_dirs`], so the policy inputs can be tested without
/// mutating the process environment.
///
/// `cwd` is the extracted package directory: makepkg's working directory,
/// holding the PKGBUILD it is about to source. It is writable because makepkg
/// writes logs there and VCS packages rewrite the PKGBUILD in place.
fn resolve_writable_dirs(
    lookup: impl Fn(&str) -> Option<PathBuf>,
    cwd: Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = WRITABLE_FROM_ENV
        .iter()
        .filter_map(|key| lookup(key))
        .filter(|v| !v.as_os_str().is_empty())
        .collect();
    dirs.extend(cwd);
    dirs
}

/// Which pathname UNIX sockets made outside the sandbox a build may connect to.
#[derive(Debug, PartialEq, Eq)]
enum UnixSockets {
    /// Any: this kernel cannot restrict them, or nothing is protected.
    Any,
    /// Those beneath the read grants, and `agent` -- the ssh-agent's socket,
    /// when the build was offered it.
    Granted { agent: Option<PathBuf> },
}

/// The socket policy for a build, from whether it can be enforced (`enforce`)
/// and what the environment the build was started with names.
fn unix_sockets(enforce: bool, lookup: impl Fn(&str) -> Option<PathBuf>) -> UnixSockets {
    if !enforce {
        return UnixSockets::Any;
    }
    UnixSockets::Granted {
        agent: lookup(AGENT_SOCKET_FROM_ENV).filter(|path| !path.as_os_str().is_empty()),
    }
}

/// Whether this kernel's Landlock can restrict connecting to pathname UNIX
/// sockets (`LANDLOCK_ACCESS_FS_RESOLVE_UNIX`, ABI 9, Linux 7.1).
///
/// Asked by creating a ruleset that requires the right, which restricts
/// nothing: it is only a file descriptor, dropped at once.
fn resolve_unix_supported() -> bool {
    Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::ResolveUnix)
        .and_then(Ruleset::create)
        .is_ok()
}

/// Read the deployment's protected-path list, if it has one.
///
/// A missing file means "protect nothing", which is the correct default for a
/// worker with no secrets on disk. Blank lines and comments are ignored: as in
/// a shell, a `#` at the start of a line or after whitespace begins one, and a
/// `#` within a path, as in `/srv/a#b`, is part of it.
///
/// A list that is there but cannot be read protects nothing as well
/// ([`Listed::Ignored`]): the build runs, and its log says why and what to
/// fix. A FIFO, a device other than `/dev/null` or a list larger than
/// [`MAX_POLICY_BYTES`] that can be opened, or an error that can pass
/// ([`listed_after`]), is an error instead.
///
/// Each listed path is protected where it really is ([`placed`]), whether or
/// not it exists yet. One that really is `/` is left out
/// ([`crate::without_root`]).
fn protected_paths(file: &Path) -> Result<Listed, String> {
    let contents = match read_policy(file) {
        Ok(contents) => contents,
        Err(Unreadable::Io(e)) => return listed_after(e, file, || dangles(file)),
        Err(unreadable) => return Err(unreadable.refusal(file)),
    };
    let listed: Vec<PathBuf> = contents
        .lines()
        .map(|line| {
            let comment = line
                .match_indices('#')
                .map(|(at, _)| at)
                .find(|&at| at == 0 || line[..at].ends_with(char::is_whitespace));
            line[..comment.unwrap_or(line.len())].trim()
        })
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    let crate::WithoutRoot { kept, roots } = crate::without_root(listed);
    Ok(Listed::Read(Policy {
        protected: kept.into_iter().map(placed).collect(),
        roots,
    }))
}

/// What the error `e`, met reading the list at `file`, means for a build.
/// `dangles` says whether `file` is, or is reached through, a symlink to
/// nothing: it is asked only when `e` is `NotFound`.
///
/// Only the errors that last until someone fixes the file make it ignored: a
/// symlink to nothing, no permission, a directory, text that is not UTF-8, a
/// link loop, a file on the way to it, or a socket in its place (`ENXIO`).
/// Any other error, such as `EIO` or `EMFILE`, can pass, and refuses the
/// build rather than run it with nothing protected.
fn listed_after(
    e: std::io::Error,
    file: &Path,
    dangles: impl FnOnce() -> bool,
) -> Result<Listed, String> {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound if dangles() => return Ok(Listed::Ignored(Ignored::Dangling)),
        ErrorKind::NotFound => return Ok(Listed::Read(Policy::default())),
        ErrorKind::PermissionDenied
        | ErrorKind::IsADirectory
        | ErrorKind::NotADirectory
        | ErrorKind::InvalidData => return Ok(Listed::Ignored(Ignored::Io(e))),
        _ => {}
    }
    if matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENXIO)) {
        return Ok(Listed::Ignored(Ignored::Io(e)));
    }
    Err(Unreadable::Io(e).refusal(file))
}

/// Where the listed `path` is protected: where it really is
/// ([`crate::real_path`]), so a secret behind a symlink is protected where
/// a build would read it.
///
/// When there is no directory at the parent of that real path, for a reason
/// that lasts ([`lacks_dir`]), such as a symlink into a missing directory,
/// the path is placed where it is itself instead, if that is in a directory.
/// Its target is then not protected until that directory exists, and
/// [`check_parents`] does not refuse it. Otherwise it stays where it really
/// is, which [`check_parents`] refuses: a lookup error that can pass, such as
/// `EIO`, refuses the build.
fn placed(path: PathBuf) -> PathBuf {
    let Some(real) = crate::real_path(&path) else {
        return path;
    };
    if !real.parent().is_some_and(lacks_dir) {
        return real;
    }
    path.parent()
        .zip(path.file_name())
        .and_then(|(parent, name)| Some(crate::real_path(parent)?.join(name)))
        .filter(|at| at.parent().is_some_and(Path::is_dir))
        .unwrap_or(real)
}

/// Whether there is no directory at `dir` until someone changes the file
/// system: `dir` is missing, is not a directory, is behind a file, or cannot
/// be looked up (`EACCES`). Any other error, such as `EIO`, can pass, and is
/// not taken as an answer.
fn lacks_dir(dir: &Path) -> bool {
    use std::io::ErrorKind;
    match std::fs::metadata(dir) {
        Ok(metadata) => !metadata.is_dir(),
        Err(e) => matches!(
            e.kind(),
            ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
        ),
    }
}

/// The protected-path list, as found.
#[derive(Debug)]
enum Listed {
    /// Read, or missing, which reads as empty.
    Read(Policy),
    /// There but unreadable: nothing is protected.
    Ignored(Ignored),
}

/// The protected-path list, as read.
#[derive(Debug, Default, PartialEq, Eq)]
struct Policy {
    /// The paths to keep unreadable, each where it really is.
    protected: Vec<PathBuf>,
    /// The listed paths that really are `/`, as written: they protect
    /// nothing.
    roots: Vec<PathBuf>,
}

/// Why a protected-path list that is there protects nothing.
#[derive(Debug)]
enum Ignored {
    /// It is, or is reached through, a symlink to nothing.
    Dangling,
    /// Opening or reading it failed in a way that lasts ([`listed_after`]), as
    /// for a file at `0600 root` read as the build user.
    Io(std::io::Error),
}

impl Ignored {
    /// What is wrong with the list at `file`.
    fn what(&self, file: &Path) -> String {
        let file = file.display();
        match self {
            Self::Dangling => format!("{file} is, or is reached through, a symlink to nothing"),
            Self::Io(e) => format!("cannot read {file} ({e})"),
        }
    }

    /// How to fix the list at `file`, as a clause that starts in lower case.
    fn fix(&self, file: &Path) -> String {
        let file = file.display();
        let Self::Io(e) = self else {
            return "repair or remove the symlink that leads nowhere".to_string();
        };
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            return format!(
                "make {file}, and the directories above it, readable by the build user: it \
                 lists paths, not secrets"
            );
        }
        if e.kind() == std::io::ErrorKind::NotADirectory {
            return format!("replace the file on the way to {file} with a directory");
        }
        if e.raw_os_error() == Some(libc::ELOOP) {
            return format!("break the symlink loop at {file} or on the way to it");
        }
        format!("replace {file} with a regular file of UTF-8 text, or remove it")
    }

    /// The warning a build prints to its log: what is wrong, its effect and
    /// the fix.
    fn warning(&self, file: &Path) -> String {
        format!(
            "aurcache-sandbox: WARNING: {}, so builds can read every path and connect to \
             every UNIX socket. To fix this, {}.",
            self.what(file),
            self.fix(file)
        )
    }
}

/// The most a protected-path list may hold: far more than any list of paths
/// needs, and little enough to read whole.
const MAX_POLICY_BYTES: u64 = 1 << 20;

/// The device number of `/dev/null` on Linux, character device 1:3. Known by
/// number, not by a link's text, so any path to it counts.
const DEV_NULL: libc::dev_t = libc::makedev(1, 3);

/// Why the protected-path list could not be read.
enum Unreadable {
    /// A FIFO or a device other than `/dev/null` is in its place.
    NotAFile,
    /// It holds more than [`MAX_POLICY_BYTES`].
    TooLarge,
    /// Opening or reading it failed.
    Io(std::io::Error),
}

impl Unreadable {
    /// The message refusing the build, with what to do about it.
    fn refusal(&self, file: &Path) -> String {
        let cannot = format!("cannot read the protected-path list {}", file.display());
        let refusing = "refusing to build without knowing what it protects";
        match self {
            Self::NotAFile => {
                format!("{cannot} (not a regular file); {refusing}: replace it with a regular file")
            }
            Self::TooLarge => format!(
                "{cannot} (larger than {MAX_POLICY_BYTES} bytes); {refusing}: \
                 list only the paths a build must never read"
            ),
            Self::Io(e) => {
                format!("{cannot} ({e}); {refusing}: fix what the error names, then retry")
            }
        }
    }
}

/// Check that an opened list with `metadata` can be read: a regular file no
/// larger than [`MAX_POLICY_BYTES`], or `/dev/null`, which reads as empty.
/// A directory fails as reading it would, with `EISDIR`.
fn readable(metadata: &std::fs::Metadata) -> Result<(), Unreadable> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    if metadata.is_dir() {
        return Err(Unreadable::Io(std::io::Error::from_raw_os_error(
            libc::EISDIR,
        )));
    }
    let dev_null = metadata.file_type().is_char_device() && metadata.rdev() == DEV_NULL;
    if !metadata.is_file() && !dev_null {
        return Err(Unreadable::NotAFile);
    }
    if metadata.len() > MAX_POLICY_BYTES {
        return Err(Unreadable::TooLarge);
    }
    Ok(())
}

/// Read the protected-path list whole, if it is a regular file.
///
/// Opened without blocking and checked before reading: a FIFO in its place
/// would block the build forever, and a device such as `/dev/zero` never ends.
/// The size is checked before the text, and the read is bounded too, for a
/// file that grows after the check.
fn read_policy(file: &Path) -> Result<String, Unreadable> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(file)
        .map_err(Unreadable::Io)?;
    readable(&opened.metadata().map_err(Unreadable::Io)?)?;
    let mut contents = String::new();
    opened
        .take(MAX_POLICY_BYTES + 1)
        .read_to_string(&mut contents)
        .map_err(Unreadable::Io)?;
    if contents.len() as u64 > MAX_POLICY_BYTES {
        return Err(Unreadable::TooLarge);
    }
    Ok(contents)
}

/// Whether `path`, or a directory on the way to it, is a symlink that cannot
/// be resolved.
fn dangles(path: &Path) -> bool {
    path.ancestors().any(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
            && std::fs::canonicalize(path).is_err()
    })
}

/// Apply the Landlock policy to this process (inherited by the exec'd child).
/// `read` empty leaves reads unrestricted; `sockets` says which UNIX sockets
/// made outside it the build may connect to.
fn restrict(
    allow: &[PathBuf],
    read: &[PathBuf],
    sockets: &UnixSockets,
) -> Result<(), Box<dyn std::error::Error>> {
    // Writing implies being able to move things around inside a writable tree,
    // and makepkg renames across directories as a matter of course (tar
    // extraction, breezy staging a pack into `packs/`, ...). Landlock only
    // permits such renames when it explicitly grants `Refer`, a right added in
    // ABI V2 (kernel 5.19); a V1 ruleset makes every one of them fail with
    // EXDEV. V2 is therefore the floor, not V1.
    let abi = ABI::V2;
    let write = AccessFs::from_write(abi);
    let read_only = AccessFs::from_read(abi);

    // Handling reads with nothing to keep from them would deny the build every
    // library and config it legitimately needs.
    let handled = if read.is_empty() {
        write
    } else {
        write | read_only
    };
    // Connecting to a socket is granted where reading is: everywhere but the
    // protected paths, of which the ssh-agent's directory is one. Handled only
    // where the kernel has the right, so the ruleset stays fully enforced on
    // one that does not.
    let resolve = match sockets {
        UnixSockets::Any => landlock::BitFlags::<AccessFs>::empty(),
        UnixSockets::Granted { .. } => AccessFs::ResolveUnix.into(),
    };
    let handled = handled | resolve;
    let read_only = read_only | resolve;
    // The floor is V2, whose shortfalls the `FullyEnforced` check below
    // catches anyway.
    let mut ruleset = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(handled)?
        .create()?;

    for path in read {
        ruleset = crate::grant(ruleset, path, read_only)?;
    }

    for path in allow {
        ruleset = crate::grant(ruleset, path, handled)?;
    }

    // The agent's own socket, for a build that was offered it. A socket and
    // nothing else: a variable naming a directory, or `/`, would grant every
    // socket beneath it.
    if let UnixSockets::Granted {
        agent: Some(socket),
    } = sockets
        && std::fs::metadata(socket).is_ok_and(|m| {
            use std::os::unix::fs::FileTypeExt;
            m.file_type().is_socket()
        })
    {
        ruleset = crate::grant(ruleset, socket, resolve)?;
    }

    // makepkg and the PKGBUILDs it sources redirect to and from /dev/null
    // constantly; denying it breaks the build without protecting anything.
    //
    // The grant is intersected with what the ruleset handles: Landlock rejects
    // a rule granting a right the ruleset never took responsibility for, so
    // asking for `ReadFile` when only writes are handled is a hard error.
    let devnull = (AccessFs::WriteFile | AccessFs::ReadFile) & handled;
    if !devnull.is_empty()
        && let Ok(fd) = PathFd::new("/dev/null")
    {
        ruleset = ruleset.add_rule(PathBeneath::new(fd, devnull))?;
    }

    match ruleset.restrict_self()?.ruleset {
        RulesetStatus::FullyEnforced => Ok(()),
        // Partial enforcement means the kernel silently dropped part of the
        // policy. Treat it as failure: a policy with unknown holes is worse
        // than a loud refusal, because it reads as protection.
        status => Err(format!("Landlock not fully enforced ({status:?})").into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<PathBuf> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key| map.get(key).map(PathBuf::from)
    }

    /// The list at `file`, which must be read.
    fn read(file: &Path) -> Policy {
        match protected_paths(file) {
            Ok(Listed::Read(policy)) => policy,
            other => panic!("{} not read: {other:?}", file.display()),
        }
    }

    /// Why the list at `file`, which must be ignored, was.
    fn ignored(file: &Path) -> Ignored {
        match protected_paths(file) {
            Ok(Listed::Ignored(ignored)) => ignored,
            other => panic!("{} not ignored: {other:?}", file.display()),
        }
    }

    /// A path set to mode `0000`, which gets its mode back when dropped, even
    /// when an assertion fails first.
    struct Locked {
        path: PathBuf,
        permissions: std::fs::Permissions,
    }

    impl Locked {
        fn new(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let permissions = std::fs::metadata(path).unwrap().permissions();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
            Self {
                path: path.to_path_buf(),
                permissions,
            }
        }
    }

    impl Drop for Locked {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.path, self.permissions.clone());
        }
    }

    fn args(list: &[&str]) -> impl Iterator<Item = OsString> {
        list.iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Where sockets can be restricted, a build is granted the agent's socket
    /// only when its environment names one; where they cannot, nothing is
    /// claimed about them.
    #[test]
    fn the_agent_socket_is_granted_only_to_a_build_offered_it() {
        let offered = lookup_from(&[(
            "SSH_AUTH_SOCK",
            "/var/lib/aurcache-worker/agent/default/agent.sock",
        )]);
        assert_eq!(
            unix_sockets(true, &offered),
            UnixSockets::Granted {
                agent: Some(PathBuf::from(
                    "/var/lib/aurcache-worker/agent/default/agent.sock"
                ))
            }
        );
        assert_eq!(
            unix_sockets(true, lookup_from(&[])),
            UnixSockets::Granted { agent: None }
        );
        assert_eq!(
            unix_sockets(true, lookup_from(&[("SSH_AUTH_SOCK", "")])),
            UnixSockets::Granted { agent: None }
        );
        assert_eq!(unix_sockets(false, offered), UnixSockets::Any);
    }

    /// The shipped policy protects the agent's directory, which is what keeps
    /// a build that was not offered the key from its socket.
    #[test]
    fn the_shipped_policy_protects_the_agent() {
        let policy = include_str!("../../../packaging/sandbox-protected");
        assert!(
            policy
                .lines()
                .any(|line| line.trim() == "/var/lib/aurcache-worker/agent"),
            "packaging/sandbox-protected must list the agent's directory"
        );
    }

    /// The question takes the agents' directory, and nothing else.
    #[test]
    fn capabilities_take_the_agents_directory() {
        assert_eq!(
            parse_capabilities_args(args(&["--agent-dir", "/var/lib/aurcache-worker/agent"])),
            Ok(PathBuf::from("/var/lib/aurcache-worker/agent"))
        );
        for list in [
            &[][..],
            &["--agent-dir"],
            &["--agent-dir", ""],
            &["/var/lib/aurcache-worker/agent"],
            &["--agent-dir", "/a", "/b"],
        ] {
            assert!(parse_capabilities_args(args(list)).is_err(), "{list:?}");
        }
    }

    /// The socket rule is claimed only where a build started now would hold
    /// to it: a kernel that has the right, and a list that could be read,
    /// protects something, names no path under a missing directory, and
    /// protects the agents' directory.
    #[test]
    fn resolve_unix_is_claimed_only_where_a_build_would_enforce_it() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-capabilities-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("worker/agent")).unwrap();
        let agents = dir.join("worker/agent");
        let policy = |paths: &[&str]| -> Result<Listed, String> {
            Ok(Listed::Read(Policy {
                protected: paths.iter().map(|path| dir.join(path)).collect(),
                ..Policy::default()
            }))
        };

        for protecting in [
            &["worker/agent"][..],
            &["worker"],
            &["worker/ssh", "worker/agent"],
        ] {
            assert_eq!(
                agent_sockets(true, &policy(protecting), &agents),
                AgentSockets::Refused,
                "{protecting:?}"
            );
        }
        assert_eq!(
            agent_sockets(false, &policy(&["worker/agent"]), &agents),
            AgentSockets::KernelCannot
        );
        assert_eq!(
            agent_sockets(true, &policy(&[]), &agents),
            AgentSockets::NothingProtected
        );
        assert!(matches!(
            agent_sockets(true, &policy(&["missing/agent"]), &agents),
            AgentSockets::BadPolicy(_)
        ));
        for missing in [
            &["worker/ssh"][..],
            &["worker/agent/default"],
            &["worker/agen"],
        ] {
            assert_eq!(
                agent_sockets(true, &policy(missing), &agents),
                AgentSockets::AgentsUnprotected(agents.clone()),
                "{missing:?}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A list the build user cannot read protects nothing, whatever the
    /// kernel, and the answer says why. A directory in its place stands in
    /// for a list at `0600 root`, as root reads any file whatever its mode.
    #[test]
    fn an_unreadable_policy_protects_no_agents() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-agents-unreadable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("list")).unwrap();
        std::fs::create_dir_all(dir.join("worker/agent")).unwrap();

        let protected = protected_paths(&dir.join("list"));
        for kernel_can in [true, false] {
            let sockets = agent_sockets(kernel_can, &protected, &dir.join("worker/agent"));
            assert!(
                matches!(sockets, AgentSockets::Ignored { .. }),
                "{sockets:?}"
            );
            assert_eq!(
                capability_line(&sockets),
                format!(
                    "{}: no policy (cannot read {PROTECTED_PATHS_FILE} ({}), so builds are not \
                     kept from any path; replace {PROTECTED_PATHS_FILE} with a regular file of \
                     UTF-8 text, or remove it)",
                    crate::NO_RESOLVE_UNIX,
                    std::io::Error::from_raw_os_error(libc::EISDIR)
                )
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A list that protects only `/` protects nothing, whatever the kernel,
    /// and the answer says so.
    #[test]
    fn a_root_policy_protects_no_agents() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-agents-root-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("worker/agent")).unwrap();
        let file = dir.join("list");
        std::fs::write(&file, "/\n").unwrap();

        let protected = protected_paths(&file);
        assert_eq!(
            agent_sockets(true, &protected, &dir.join("worker/agent")),
            AgentSockets::OnlyRoot
        );
        let line = capability_line(&AgentSockets::OnlyRoot);
        assert!(line.contains("names only `/`"), "{line}");
        assert!(line.contains("list the directories to protect"), "{line}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The agents' directory reached through a symlink is protected where it
    /// really is, as the read walk protects a listed path at its real path.
    #[test]
    fn the_agents_directory_is_judged_where_it_really_is() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-agents-link-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real/agent")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let real = std::fs::canonicalize(dir.join("real/agent")).unwrap();

        assert!(protects(
            std::slice::from_ref(&real),
            &dir.join("link/agent")
        ));
        assert!(!protects(&[dir.join("real/ssh")], &dir.join("link/agent")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Spelled beneath a protected path, the agents' directory is not
    /// protected where it really is elsewhere: a symlink out of a listed
    /// directory, or `..` out of one. Nor is one that does not exist.
    #[test]
    fn the_agents_directory_is_not_judged_by_its_spelling() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-agents-spelling-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("w/agent")).unwrap();
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("w/agent2")).unwrap();

        assert!(protects(&[dir.join("w")], &dir.join("w/agent")));
        assert!(!protects(&[dir.join("w")], &dir.join("w/agent2")));
        assert!(!protects(
            &[dir.join("w/agent")],
            &dir.join("w/agent/../../elsewhere")
        ));
        assert!(!protects(&[dir.join("w")], &dir.join("w/missing")));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// One line: the capability, or its absence and why, which the worker
    /// logs as its reason.
    #[test]
    fn the_answer_is_one_line_naming_the_reason() {
        assert_eq!(capability_line(&AgentSockets::Refused), "resolve-unix");
        for (sockets, reason) in [
            (AgentSockets::KernelCannot, "kernel"),
            (AgentSockets::NothingProtected, "no policy"),
            (AgentSockets::OnlyRoot, "no policy"),
            (
                AgentSockets::Ignored {
                    what: "why".into(),
                    fix: "how".into(),
                },
                "no policy",
            ),
            (AgentSockets::BadPolicy("typo".into()), "bad policy"),
            (
                AgentSockets::AgentsUnprotected(PathBuf::from("/srv/agent")),
                "policy misses the agents",
            ),
        ] {
            let line = capability_line(&sockets);
            assert!(
                line.starts_with(&format!("no-resolve-unix: {reason} (")),
                "{line}"
            );
            assert!(!line.contains('\n'), "{line}");
        }
        assert!(
            capability_line(&AgentSockets::AgentsUnprotected(PathBuf::from(
                "/srv/agent"
            )))
            .contains("/srv/agent")
        );
    }

    /// The one form the patched makechrootpkg uses.
    #[test]
    fn accepts_the_build_invocation() {
        let request = parse_args(args(&[
            "--allow-build-env",
            "--",
            "makepkg",
            "--verifysource",
        ]))
        .unwrap();
        assert_eq!(request.program, "makepkg");
        assert_eq!(request.args, vec![OsString::from("--verifysource")]);
    }

    /// Anything else is a usage error, never a differently-shaped policy.
    #[test]
    fn refuses_any_other_invocation() {
        for list in [
            &[][..],
            &["--", "makepkg"],
            &["--allow-build-env", "makepkg"],
            &["--allow-build-env", "--"],
            &["--allow", "/tmp", "--allow-build-env", "--", "makepkg"],
        ] {
            assert!(parse_args(args(list)).is_err(), "{list:?}");
        }
    }

    #[test]
    fn grants_the_build_its_own_directories() {
        let dirs = resolve_writable_dirs(
            lookup_from(&[("SRCDEST", "/cache/srcdest/demo"), ("BUILDDIR", "/tmp/wd")]),
            Some(PathBuf::from("/work/42/demo")),
        );
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/cache/srcdest/demo"),
                PathBuf::from("/tmp/wd"),
                PathBuf::from("/work/42/demo"),
            ]
        );
    }

    /// The write set must carry `Refer` (ABI V2+): without it every
    /// cross-directory rename inside a writable tree fails with EXDEV, and
    /// builds rename constantly. This keeps the ABI from being downgraded back
    /// to V1 as a "compatibility" measure.
    #[test]
    fn the_write_set_carries_refer() {
        assert!(AccessFs::from_write(ABI::V2).contains(AccessFs::Refer));
    }

    /// An unset or blank variable must not become a rule. `PathBeneath` on ""
    /// would fail, but an empty value silently resolving to the current
    /// directory would be worse: it would widen the policy without saying so.
    #[test]
    fn ignores_unset_and_blank_variables() {
        let dirs = resolve_writable_dirs(lookup_from(&[("SRCDEST", "")]), None);
        assert!(dirs.is_empty());
    }

    /// With no environment at all the policy must still be a policy — writable
    /// nowhere except the working directory — rather than degrading to
    /// unrestricted.
    #[test]
    fn without_environment_only_the_working_directory_is_writable() {
        let dirs = resolve_writable_dirs(lookup_from(&[]), Some(PathBuf::from("/work/42/demo")));
        assert_eq!(dirs, vec![PathBuf::from("/work/42/demo")]);
    }

    /// A typo in a protected path's directory must refuse, not leave the real
    /// directory granted wholesale.
    #[test]
    fn refuses_a_protected_path_under_a_missing_directory() {
        assert!(check_parents(&[PathBuf::from("/nonexistent-aurcache-dir/secret")]).is_err());
        assert!(check_parents(&[PathBuf::from("/etc/not-yet-written")]).is_ok());
    }

    #[test]
    fn reads_protected_paths_ignoring_comments_and_blanks() {
        let dir = std::env::temp_dir().join("aurcache-sandbox-test-protected");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list");
        std::fs::write(
            &file,
            "# secrets\n/var/lib/aurcache-worker/ssh\n\n  /etc/aurcache/identity  \n",
        )
        .unwrap();
        assert_eq!(
            read(&file).protected,
            vec![
                PathBuf::from("/var/lib/aurcache-worker/ssh"),
                PathBuf::from("/etc/aurcache/identity"),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Comments are read as a shell reads them: from a `#` at the start of a
    /// line or after a space or tab, but not from one within a path.
    #[test]
    fn comments_start_where_a_shell_starts_them() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-inline-comment-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list");
        std::fs::write(
            &file,
            "# secrets\n/var/lib/aurcache-worker/ssh  # the key\n/etc/aurcache/identity\t#id\n\
             /srv/a#b\n  \t# only a comment\n",
        )
        .unwrap();
        assert_eq!(
            read(&file).protected,
            vec![
                PathBuf::from("/var/lib/aurcache-worker/ssh"),
                PathBuf::from("/etc/aurcache/identity"),
                PathBuf::from("/srv/a#b"),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed path behind a symlink is protected where it really is.
    #[test]
    fn a_listed_symlink_is_protected_at_its_real_path() {
        let dir =
            std::env::temp_dir().join(format!("aurcache-sandbox-test-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stamped = dir.join("secret/..2026_11_17");
        std::fs::create_dir_all(&stamped).unwrap();
        std::fs::write(stamped.join("key"), "secret").unwrap();
        std::os::unix::fs::symlink("..2026_11_17", dir.join("secret/..data")).unwrap();
        std::os::unix::fs::symlink("..data/key", dir.join("secret/key")).unwrap();
        let file = dir.join("list");
        std::fs::write(&file, format!("{}\n", dir.join("secret/key").display())).unwrap();

        let protected = read(&file).protected;
        assert_eq!(
            protected,
            vec![std::fs::canonicalize(stamped.join("key")).unwrap()]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed path not written yet, under a linked directory, is protected
    /// where it will really be: the walk would otherwise grant it there once
    /// it is created.
    #[test]
    fn a_missing_path_under_a_linked_directory_is_protected_at_its_real_path() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink("real", dir.join("alias")).unwrap();
        let file = dir.join("list");
        std::fs::write(&file, format!("{}\n", dir.join("alias/identity").display())).unwrap();

        let protected = read(&file).protected;
        assert!(check_parents(&protected).is_ok(), "{protected:?}");
        assert_eq!(
            protected,
            vec![
                std::fs::canonicalize(dir.join("real"))
                    .unwrap()
                    .join("identity"),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed path that is a dangling link is protected where its target
    /// will be, not only at the link: the walk would grant the target's
    /// directory, and the target with it once written. A path through a link
    /// into a missing directory is refused like one under a missing parent.
    #[test]
    fn a_dangling_symlink_is_protected_where_its_target_will_be() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-dangling-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("w")).unwrap();
        std::fs::create_dir_all(dir.join("store")).unwrap();
        std::os::unix::fs::symlink("../store/worker-key.pem", dir.join("w/worker-key.pem"))
            .unwrap();
        std::os::unix::fs::symlink("../gone/ssh", dir.join("w/ssh")).unwrap();
        let file = dir.join("list");
        std::fs::write(
            &file,
            format!("{}\n", dir.join("w/worker-key.pem").display()),
        )
        .unwrap();

        let protected = read(&file).protected;
        assert!(check_parents(&protected).is_ok(), "{protected:?}");
        assert_eq!(
            protected,
            vec![
                std::fs::canonicalize(dir.join("store"))
                    .unwrap()
                    .join("worker-key.pem"),
            ]
        );

        std::fs::write(
            &file,
            format!("{}\n", dir.join("w/ssh/id_ed25519").display()),
        )
        .unwrap();
        assert!(check_parents(&read(&file).protected).is_err());

        // A `..` after a missing part: `gone/..` is `w` once `gone` exists.
        std::fs::create_dir_all(dir.join("w/store")).unwrap();
        std::os::unix::fs::symlink("gone/../store/key", dir.join("w/k")).unwrap();
        std::fs::write(&file, format!("{}\n", dir.join("w/k").display())).unwrap();
        let protected = read(&file).protected;
        assert!(check_parents(&protected).is_ok(), "{protected:?}");
        assert_eq!(
            protected,
            vec![
                std::fs::canonicalize(dir.join("w/store"))
                    .unwrap()
                    .join("key"),
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed path that really is `/` is left out, and the rest of the list
    /// still holds: protecting `/` cannot mean anything a build can run under.
    #[test]
    fn protecting_the_root_is_ignored() {
        let dir =
            std::env::temp_dir().join(format!("aurcache-sandbox-test-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("root");
        std::os::unix::fs::symlink("/", &root).unwrap();
        let file = dir.join("list");

        for listed in ["/", "//", "/.", "/usr/..", root.to_str().unwrap()] {
            std::fs::write(&file, format!("/etc/aurcache/identity\n{listed}\n")).unwrap();
            assert_eq!(
                read(&file),
                Policy {
                    protected: crate::with_real_paths(vec![PathBuf::from(
                        "/etc/aurcache/identity"
                    )]),
                    roots: vec![PathBuf::from(listed)],
                },
                "{listed}"
            );
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A missing list must mean "nothing to protect", not a crash — a worker
    /// with no on-disk secrets is a normal deployment.
    #[test]
    fn a_missing_protected_list_protects_nothing() {
        assert_eq!(
            read(Path::new("/nonexistent/aurcache/list")),
            Policy::default()
        );
    }

    /// A link to `/dev/null` masks the list: it reads as no list, with no
    /// warning, and `--capabilities` answers as for a missing file.
    #[test]
    fn a_list_linked_to_dev_null_is_no_list() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-dev-null-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("worker/agent")).unwrap();
        let masked = dir.join("list");
        std::os::unix::fs::symlink("/dev/null", &masked).unwrap();

        assert_eq!(read(&masked), Policy::default());
        let agents = dir.join("worker/agent");
        let sockets = agent_sockets(true, &protected_paths(&masked), &agents);
        assert!(
            matches!(sockets, AgentSockets::NothingProtected),
            "{sockets:?}"
        );
        for kernel_can in [true, false] {
            let missing = agent_sockets(kernel_can, &protected_paths(&dir.join("none")), &agents);
            let sockets = agent_sockets(kernel_can, &protected_paths(&masked), &agents);
            assert_eq!(capability_line(&sockets), capability_line(&missing));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A list that is there but cannot be read protects nothing, as no list
    /// does, and the warning in the build log says why and how to fix it.
    #[test]
    fn an_unreadable_protected_list_is_ignored() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-unreadable-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("list")).unwrap();
        std::fs::write(dir.join("file"), "").unwrap();
        std::fs::write(dir.join("binary"), b"/srv/\xff\n").unwrap();
        std::os::unix::fs::symlink(dir.join("nothing"), dir.join("dangling")).unwrap();
        std::os::unix::fs::symlink(dir.join("loop-b"), dir.join("loop-a")).unwrap();
        std::os::unix::fs::symlink(dir.join("loop-a"), dir.join("loop-b")).unwrap();
        let file = Path::new(PROTECTED_PATHS_FILE);
        let effect = "so builds can read every path and connect to every UNIX socket. To fix \
                      this,";

        for path in [dir.join("dangling"), dir.join("dangling/list")] {
            let dangling = ignored(&path);
            assert!(matches!(dangling, Ignored::Dangling), "{dangling:?}");
            assert_eq!(
                dangling.warning(file),
                format!(
                    "aurcache-sandbox: WARNING: /etc/aurcache/sandbox-protected is, or is \
                     reached through, a symlink to nothing, {effect} repair or remove the \
                     symlink that leads nowhere."
                )
            );
        }
        for (path, kind) in [
            (dir.join("list"), std::io::ErrorKind::IsADirectory),
            (dir.join("binary"), std::io::ErrorKind::InvalidData),
            (dir.join("file/list"), std::io::ErrorKind::NotADirectory),
        ] {
            let io = ignored(&path);
            assert!(matches!(&io, Ignored::Io(e) if e.kind() == kind), "{io:?}");
        }
        let looped = ignored(&dir.join("loop-a"));
        assert!(
            matches!(&looped, Ignored::Io(e) if e.raw_os_error() == Some(libc::ELOOP)),
            "{looped:?}"
        );
        assert_eq!(
            looped.fix(file),
            "break the symlink loop at /etc/aurcache/sandbox-protected or on the way to it"
        );
        assert_eq!(
            ignored(&dir.join("file/list")).fix(file),
            "replace the file on the way to /etc/aurcache/sandbox-protected with a directory"
        );
        assert_eq!(
            ignored(&dir.join("list")).warning(file),
            format!(
                "aurcache-sandbox: WARNING: cannot read /etc/aurcache/sandbox-protected ({}), \
                 {effect} replace /etc/aurcache/sandbox-protected with a regular file of UTF-8 \
                 text, or remove it.",
                std::io::Error::from_raw_os_error(libc::EISDIR)
            )
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Only the errors of a list that stays wrong make it ignored. Any other
    /// can pass, and refuses the build with the error and what to do.
    #[test]
    fn an_error_that_can_pass_refuses() {
        let file = Path::new(PROTECTED_PATHS_FILE);
        let lasting = [
            libc::EACCES,
            libc::EPERM,
            libc::EISDIR,
            libc::ENOTDIR,
            libc::ELOOP,
            libc::ENXIO,
        ]
        .map(std::io::Error::from_raw_os_error);
        let not_utf8 = std::io::Error::from(std::io::ErrorKind::InvalidData);
        for error in lasting.into_iter().chain([not_utf8]) {
            let what = error.to_string();
            assert!(
                matches!(
                    listed_after(error, file, || false),
                    Ok(Listed::Ignored(Ignored::Io(_)))
                ),
                "{what}"
            );
        }
        for errno in [libc::EIO, libc::ENOMEM, libc::EMFILE, libc::ENFILE] {
            let error = std::io::Error::from_raw_os_error(errno);
            let refused = listed_after(error, file, || false).unwrap_err();
            assert!(
                refused.starts_with(&format!(
                    "cannot read the protected-path list {PROTECTED_PATHS_FILE} ({})",
                    std::io::Error::from_raw_os_error(errno)
                )),
                "{refused}"
            );
            assert!(
                refused.ends_with("fix what the error names, then retry"),
                "{refused}"
            );
        }
        let missing = || std::io::Error::from_raw_os_error(libc::ENOENT);
        assert!(matches!(
            listed_after(missing(), file, || false),
            Ok(Listed::Read(policy)) if policy == Policy::default()
        ));
        assert!(matches!(
            listed_after(missing(), file, || true),
            Ok(Listed::Ignored(Ignored::Dangling))
        ));
    }

    /// A list at `0600 root`, read as the build user, protects nothing, and
    /// the warning says to make it readable. Root reads any file whatever its
    /// mode, so this proves nothing as root.
    #[test]
    fn a_list_the_user_cannot_read_is_ignored() {
        let dir =
            std::env::temp_dir().join(format!("aurcache-sandbox-test-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("list");
        std::fs::write(&file, "/srv/secret\n").unwrap();
        let locked = Locked::new(&file);

        if std::fs::read(&file).is_ok() {
            eprintln!("skipped: this user reads a file at mode 0000");
        } else {
            let unreadable = ignored(&file);
            assert!(
                matches!(&unreadable, Ignored::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied),
                "{unreadable:?}"
            );
            let warning = unreadable.warning(Path::new(PROTECTED_PATHS_FILE));
            assert!(
                warning.ends_with(
                    "so builds can read every path and connect to every UNIX socket. To fix \
                     this, make /etc/aurcache/sandbox-protected, and the directories above it, \
                     readable by the build user: it lists paths, not secrets."
                ),
                "{warning}"
            );
        }
        drop(locked);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A list under a directory at mode `0000`, read as the build user,
    /// protects nothing, and the warning says to make that directory
    /// readable too. Root searches any directory, so this proves nothing as
    /// root.
    #[test]
    fn a_list_under_a_directory_the_user_cannot_search_is_ignored() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-locked-list-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let locked = dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("list"), "/srv/secret\n").unwrap();
        let unlock = Locked::new(&locked);

        if locked.join("list").symlink_metadata().is_ok() {
            eprintln!("skipped: this user searches a directory at mode 0000");
        } else {
            let unreadable = ignored(&locked.join("list"));
            assert_eq!(
                unreadable.warning(Path::new(PROTECTED_PATHS_FILE)),
                format!(
                    "aurcache-sandbox: WARNING: cannot read {PROTECTED_PATHS_FILE} ({}), so \
                     builds can read every path and connect to every UNIX socket. To fix this, \
                     make {PROTECTED_PATHS_FILE}, and the directories above it, readable by the \
                     build user: it lists paths, not secrets.",
                    std::io::Error::from_raw_os_error(libc::EACCES)
                )
            );
        }
        drop(unlock);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A FIFO in the list's place is refused without being read: reading one
    /// would block until something writes to it, so the build would hang.
    /// So is a device, such as `/dev/zero` behind a link, which never ends.
    /// A socket cannot be opened (`ENXIO`), so it is ignored, as 0.6.0 did.
    #[test]
    fn a_protected_list_that_is_not_a_file_is_refused_unread() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-not-a-file-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("fifo");
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_fifo` is a NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        std::os::unix::fs::symlink("/dev/zero", dir.join("zero")).unwrap();

        for not_a_file in [fifo, dir.join("zero")] {
            let refused = protected_paths(&not_a_file).unwrap_err();
            assert!(refused.contains("(not a regular file)"), "{refused}");
        }

        // A socket's path must fit in 108 bytes, so it gets a short name.
        let socket = std::env::temp_dir().join(format!("as-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        match std::os::unix::net::UnixListener::bind(&socket) {
            Ok(_listener) => {
                let io = ignored(&socket);
                assert!(
                    matches!(&io, Ignored::Io(e) if e.raw_os_error() == Some(libc::ENXIO)),
                    "{io:?}"
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                eprintln!("skipped the socket: cannot bind {} ({e})", socket.display());
            }
            Err(e) => panic!("cannot bind {}: {e}", socket.display()),
        }
        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A list of exactly [`MAX_POLICY_BYTES`] is read. One byte more is
    /// refused as too large, even when that byte splits a character in two:
    /// the size of the file is judged before its text.
    #[test]
    fn a_list_over_the_size_limit_is_refused() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-too-large-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let limit = usize::try_from(MAX_POLICY_BYTES).unwrap();
        let file = dir.join("list");

        let mut at_limit = "#".repeat(limit - 1);
        at_limit.push('\n');
        std::fs::write(&file, &at_limit).unwrap();
        assert_eq!(read(&file), Policy::default());

        // `é` is two bytes: the limit falls between them.
        let mut over = "#".repeat(limit - 1);
        over.push_str("é\n");
        std::fs::write(&file, &over).unwrap();
        let refused = protected_paths(&file).unwrap_err();
        assert!(refused.contains("larger than"), "{refused}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed symlink into a directory that does not exist does not refuse
    /// the build: it is protected where the link is, and its target is not
    /// protected until that directory exists. A path reached through such a
    /// link is still refused, as is one under a missing directory.
    #[test]
    fn a_listed_link_into_a_missing_directory_builds() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-link-to-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink("real", dir.join("alias")).unwrap();
        std::os::unix::fs::symlink("../gone/ssh", dir.join("real/ssh")).unwrap();
        let file = dir.join("list");
        let real = std::fs::canonicalize(&dir).unwrap();
        let gone = real.join("gone");

        for listed in ["real/ssh", "alias/ssh"] {
            std::fs::write(&file, format!("{}\n", dir.join(listed).display())).unwrap();
            let protected = read(&file).protected;
            assert!(check_parents(&protected).is_ok(), "{protected:?}");
            assert_eq!(protected, vec![real.join("real/ssh")], "{listed}");
        }

        std::fs::write(&file, format!("{}\n", dir.join("real/ssh/key").display())).unwrap();
        assert!(check_parents(&read(&file).protected).is_err());

        // Once the directory exists, the target is protected where it is.
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(&file, format!("{}\n", dir.join("real/ssh").display())).unwrap();
        assert_eq!(read(&file).protected, vec![gone.join("ssh")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A listed symlink whose target's directory is a file builds, protected
    /// where the link is. One whose target's directory fails to look up for
    /// another reason, here `ENAMETOOLONG`, is refused, as an `EIO` would be:
    /// such an error does not say that the directory is missing.
    #[test]
    fn a_listed_link_whose_directory_fails_to_look_up_refuses() {
        let dir = std::env::temp_dir().join(format!(
            "aurcache-sandbox-test-link-lookup-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), "").unwrap();
        std::os::unix::fs::symlink("file/ssh", dir.join("through-file")).unwrap();
        // A name longer than any file system takes (`NAME_MAX`, 255 bytes).
        std::os::unix::fs::symlink(format!("{}/ssh", "x".repeat(300)), dir.join("too-long"))
            .unwrap();
        let file = dir.join("list");
        let real = std::fs::canonicalize(&dir).unwrap();

        std::fs::write(&file, format!("{}\n", dir.join("through-file").display())).unwrap();
        let protected = read(&file).protected;
        assert_eq!(protected, vec![real.join("through-file")]);
        assert!(check_parents(&protected).is_ok(), "{protected:?}");

        std::fs::write(&file, format!("{}\n", dir.join("too-long").display())).unwrap();
        let protected = read(&file).protected;
        let parent = real.join("x".repeat(300));
        assert_eq!(protected, vec![parent.join("ssh")]);
        let refused = check_parents(&protected).unwrap_err();
        assert!(refused.contains(&parent.display().to_string()), "{refused}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
