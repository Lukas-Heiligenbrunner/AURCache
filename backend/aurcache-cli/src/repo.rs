//! `aurcli repo config` — the `pacman.conf` stanza for this instance.
//!
//! The last step of setting AURCache up is consuming it, and the documentation
//! can only print a stanza with `<server_ip>` left as an exercise. The CLI
//! already knows the address, because it is talking to the thing: the repo is
//! the same host on the repository port. So this command prints the finished
//! block with nothing left to substitute.

use crate::url::{is_loopback, scheme_from_url};
use anyhow::{Context, Result, anyhow, bail, ensure};
use aurcache_common::api::repo::{RepoInfo, SigningInfo};
use aurcache_common::ports::AURCACHE_REPO_PORT;
use aurcache_common::repo::KeyTrustCommands;
use aurcache_common::repo::host_from_url;
use serde::Serialize;
use std::fmt;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::str::FromStr;

/// The name assumed offline or when a server predates configurable names.
pub use aurcache_common::repo::DEFAULT_REPO_NAME;

/// For an instance that does not sign, or has not signed everything yet: a
/// stricter level refuses its unsigned packages.
pub const DEFAULT_SIGLEVEL: &str = "Optional TrustAll";

/// For an instance that signs every package and both databases.
pub const SIGNED_SIGLEVEL: &str = "Required";

#[derive(Debug, Clone, Serialize)]
pub struct RepoConfig {
    pub name: String,
    pub server: String,
    pub siglevel: String,
    /// The three lines as they go into `pacman.conf`, so a JSON consumer does
    /// not have to reassemble them and get the order or spacing wrong.
    pub block: String,
    /// The key the repository is signed with, when the server said it signs.
    /// pacman checks any signature it finds, even where they are optional, so
    /// it has to trust this key before it syncs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<RepoKey>,
}

/// The key a signed repository is signed with, as the server reports it, and
/// where to get it.
#[derive(Debug, Clone, Serialize)]
pub struct RepoKey {
    /// The primary key's, which clients lsign.
    pub fingerprint: Fingerprint,
    /// Whether packages published before signing began may still be unsigned.
    pub backfilling: bool,
    /// Where the armored public key is served, without authentication.
    pub url: String,
}

impl RepoKey {
    /// The key `signing` reports, served by the API at `api_url`. Refused
    /// unless its fingerprint is one -- 40 hex digits -- since it goes into
    /// the commands printed and run as root.
    pub fn new(signing: &SigningInfo, api_url: &str) -> Result<Self> {
        let fingerprint = signing.fingerprint.parse().map_err(|_| {
            anyhow!(
                "the server reported {:?} as its signing key's fingerprint, which is not one",
                signing.fingerprint
            )
        })?;
        Ok(Self {
            fingerprint,
            backfilling: signing.backfilling,
            url: aurcache_common::repo::key_url(api_url),
        })
    }
}

/// An OpenPGP v4 fingerprint: 40 hex digits, read in either case and kept in
/// upper case, as `pacman-key --lsign-key` takes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fingerprint(String);

impl Fingerprint {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Fingerprint {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(Self(text.to_ascii_uppercase()));
        }
        Err(format!(
            "{text:?} is not a key fingerprint (40 hex digits, no spaces)"
        ))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The `Server =` value for the repository published by the instance at
/// `api_url`.
///
/// `$arch` is pacman's own variable and is left for pacman to expand — one
/// stanza serves every architecture the instance builds for.
pub fn repo_server_url(api_url: &str, port: u16) -> Result<String> {
    let host = host_from_url(api_url)
        .ok_or_else(|| anyhow!("could not read a host out of the API URL `{api_url}`"))?;
    Ok(format!(
        "{}://{host}:{port}/$arch",
        scheme_from_url(api_url)
    ))
}

/// The `Server =` value for an instance that reported how it publishes its
/// repository, as reached from here at `api_url`.
///
/// Scheme, port and path always come from the server: it is the only party that
/// knows whether the repository sits on a non-default port, under a path, or
/// behind a reverse proxy. The host is decided here, because that is the part
/// the server cannot know — it sees only how it was reached, not how the
/// machine editing `pacman.conf` gets there.
pub fn server_url_from_public(published: &RepoInfo, api_url: &str) -> Result<String> {
    let public_url = published.public_url.as_str();
    let host = match host_from_url(public_url) {
        // A published host naming a real address is a deliberate statement of
        // how clients should reach the repository, and outranks whatever
        // address we happen to be talking to.
        Some(published) if !is_loopback(published) => published.to_string(),
        // `localhost` is the unconfigured default and is only ever right on the
        // server itself. Substitute the address that demonstrably works here.
        _ => host_from_url(api_url)
            .ok_or_else(|| anyhow!("could not read a host out of the API URL `{api_url}`"))?
            .to_string(),
    };
    // A server too old to report its port listens on the default one.
    let listen_port = published.listen_port.unwrap_or(AURCACHE_REPO_PORT);
    Ok(aurcache_common::repo::server_url_for_host(
        public_url,
        &host,
        listen_port,
    ))
}

/// Build the stanza for the instance at `api_url`.
///
/// `published` is what the server said about itself, when it could be asked.
/// An explicit `port` outranks it: someone passing `--port` is correcting us,
/// not asking to be corrected. With neither, the repository is assumed to be
/// on the default port, which is only a guess: the server may listen on
/// another (`AURCACHE_REPO_PORT`). `signing` sets the default `SigLevel`;
/// `siglevel` outranks it.
pub fn repo_config(
    api_url: &str,
    port: Option<u16>,
    name: Option<String>,
    siglevel: Option<String>,
    published: Option<&RepoInfo>,
    signing: Option<&SigningInfo>,
) -> Result<RepoConfig> {
    let server = match (port, published) {
        (None, Some(published)) => server_url_from_public(published, api_url)?,
        (port, _) => repo_server_url(api_url, port.unwrap_or(AURCACHE_REPO_PORT))?,
    };
    check_server_url(&server)?;
    let key = signing
        .map(|signing| RepoKey::new(signing, api_url))
        .transpose()?;
    let name = name.unwrap_or_else(|| {
        published
            .map_or(DEFAULT_REPO_NAME, |info| info.name.as_str())
            .to_string()
    });
    aurcache_common::repo::validate_name(&name).map_err(anyhow::Error::msg)?;
    let siglevel = siglevel.unwrap_or_else(|| {
        match &key {
            Some(key) if !key.backfilling => SIGNED_SIGLEVEL,
            _ => DEFAULT_SIGLEVEL,
        }
        .to_string()
    });
    let block = format!("[{name}]\nSigLevel = {siglevel}\nServer = {server}\n");
    Ok(RepoConfig {
        name,
        server,
        siglevel,
        block,
        key,
    })
}

/// Refuse a `Server` value that pacman would not read as one URL. The host,
/// port and path may come from the server, and a line break there would add a
/// section or an option of its choosing to `pacman.conf`.
fn check_server_url(server: &str) -> Result<()> {
    ensure!(
        !server.contains(|c: char| c.is_control() || c.is_whitespace()),
        "refusing the repository URL {server:?}: it holds whitespace or a control character"
    );
    Ok(())
}

/// The system pacman configuration, which is where a stanza has to end up.
pub const PACMAN_CONF: &str = "/etc/pacman.conf";

/// Whether `conf` already declares a `[name]` repository.
///
/// Appending a second copy of a section pacman already has is not a harmless
/// no-op — it warns, and the duplicate outlives whatever made it — so this is
/// what makes `--install` safe to run twice.
#[must_use]
pub fn has_section(conf: &str, name: &str) -> bool {
    let header = format!("[{name}]");
    // Matched whole, so a commented-out section is not a section: someone who
    // disabled it gets it back, rather than a confusing "already configured".
    conf.lines().any(|line| line.trim() == header)
}

/// `conf` with `block` appended, separated by exactly one blank line.
///
/// pacman does not care about the blank line; a human reading the file after us
/// does, and a file that does not end in a newline would otherwise splice our
/// header onto their last line.
#[must_use]
pub fn append_stanza(conf: &str, block: &str) -> String {
    let mut out = conf.to_string();
    if !out.is_empty() {
        while out.ends_with('\n') {
            out.pop();
        }
        out.push_str("\n\n");
    }
    out.push_str(block);
    out
}

/// Write the stanza into `path`, elevating only if we have to.
///
/// Tries the unprivileged write first: running as root, or against a file the
/// user owns, then never prompts for a password. Only a `PermissionDenied`
/// falls back to `sudo`, which prompts on the terminal — a process cannot raise
/// its own privileges, but it can hand the work to one that has them.
pub fn install_stanza(path: &Path, config: &RepoConfig) -> Result<Install> {
    let existing = read_pacman_conf(path)?;
    if has_section(&existing, &config.name) {
        return Ok(Install::AlreadyPresent);
    }

    let updated = append_stanza(&existing, &config.block);
    match fs::write(path, &updated) {
        Ok(()) => Ok(Install::Appended),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            append_via_sudo(path, &config.block)?;
            Ok(Install::AppendedWithSudo)
        }
        Err(e) => Err(anyhow::Error::new(e))
            .with_context(|| format!("failed to write {}", path.display())),
    }
}

pub fn read_pacman_conf(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(content),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            bail!("{} does not exist; is this an Arch system?", path.display())
        }
        Err(e) => {
            Err(anyhow::Error::new(e)).with_context(|| format!("failed to read {}", path.display()))
        }
    }
}

/// Append through `sudo tee`, which prompts on the terminal.
///
/// `tee -a` rather than rewriting the whole file: appending touches only what we
/// add, so a failure part-way cannot lose a configuration we did not write.
fn append_via_sudo(path: &Path, block: &str) -> Result<()> {
    let mut tee = as_root("tee");
    // tee echoes what it writes; the caller already showed the stanza.
    tee.arg("-a").arg(path).stdout(Stdio::null());
    let status = run_with_input(&mut tee, format!("\n{block}").as_bytes()).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            anyhow!(
                "cannot write {} and sudo is not installed; append the stanza yourself",
                path.display()
            )
        } else {
            anyhow::Error::new(e).context("failed to run sudo")
        }
    })?;
    if !status.success() {
        bail!("sudo did not write {}", path.display());
    }
    Ok(())
}

/// What `--install` did, and to which file.
#[derive(Debug, Clone, Serialize)]
pub struct Installed<'a> {
    pub path: &'a Path,
    pub outcome: Install,
    /// What became of the repository's key, when it is signed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyTrust>,
}

/// What `--install` did to `pacman.conf`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Install {
    /// The section was there already, which is the common case on a second
    /// run.
    AlreadyPresent,
    Appended,
    /// Appended through `sudo`, the file not being writable as is.
    AppendedWithSudo,
}

/// Print the stanza on stdout and the what-to-do-with-it on stderr.
///
/// Split that way on purpose: `aurcli repo config >> pacman.conf` has to
/// append three usable lines and nothing else, so the instructions cannot share
/// the stream with them.
pub fn print_repo_config(config: &RepoConfig) {
    print!("{}", config.block);
    eprintln!();
    if let Some(key) = &config.key {
        print_trust_instructions(&config.name, key);
        print_backfill_note(config);
        eprintln!();
    }
    eprintln!("Add it to /etc/pacman.conf (asks for sudo only if it has to):");
    eprintln!("  aurcli repo config --install");
}

/// What to run so that pacman trusts `key`, on stderr.
pub fn print_trust_instructions(name: &str, key: &RepoKey) {
    eprintln!(
        "[{name}] is signed with key {}. pacman refuses it if it does not trust that key yet:",
        key.fingerprint
    );
    let commands = KeyTrustCommands::new(&key.url, key.fingerprint.as_str());
    eprintln!("  {} &&\n  {}", commands.add, commands.lsign);
}

/// On stderr, while the server is still signing what it published before
/// and `config` keeps signatures optional for it, when to require them.
pub fn print_backfill_note(config: &RepoConfig) {
    if config.key.as_ref().is_some_and(|key| key.backfilling) && config.siglevel == DEFAULT_SIGLEVEL
    {
        eprintln!(
            "The server has not signed everything yet. Once `aurcli repo config` prints \
             SigLevel = {SIGNED_SIGLEVEL}, set that in the [{}] section.",
            config.name
        );
    }
}

/// What `--install` did about the repository's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyTrust {
    /// Added to pacman's keyring and locally signed.
    Trusted,
    /// Left alone: declined at the prompt, or there was no one to ask.
    NotTrusted,
}

/// What decides whether `--install` trusts a signed repository's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyApproval {
    /// `--trust-key`: the key is trusted if the server reports this
    /// fingerprint, and refused otherwise.
    Fingerprint(Fingerprint),
    /// `--yes`: whatever key the server reports is trusted.
    Unchecked,
    /// Someone at the terminal, shown the fingerprint, says yes or no.
    Prompt,
}

/// Refuse `approval` when what the server answered about signing, `signing`,
/// leaves it nothing to approve or would defeat it. `siglevel` is the one
/// given on the command line, if any.
///
/// The prompt takes any answer. `--yes` and `--trust-key` refuse a server
/// that could not be asked, rather than take it for one that does not sign.
/// `--trust-key` also refuses one that does not sign or that reports another
/// fingerprint, and, without `siglevel`, one that is still signing what it
/// published earlier. That server's word alone would make the stanza take
/// unsigned packages.
pub fn check_approval(
    approval: &KeyApproval,
    signing: Result<Option<&SigningInfo>, &anyhow::Error>,
    siglevel: Option<&str>,
) -> Result<()> {
    if matches!(approval, KeyApproval::Prompt) {
        return Ok(());
    }
    let signing = match signing {
        Ok(signing) => signing,
        Err(e) => bail!(
            "not trusting a key: the server could not be asked which key it signs with: {e:#}"
        ),
    };
    let KeyApproval::Fingerprint(stated) = approval else {
        return Ok(());
    };
    let Some(signing) = signing else {
        bail!("--trust-key names a key, but the server does not report signing the repository");
    };
    // `stated` is 40 upper-case hex digits, so this is equality as fingerprints.
    if !signing.fingerprint.eq_ignore_ascii_case(stated.as_str()) {
        bail!(
            "the server signs with key {}, not {stated}; not trusting it",
            signing.fingerprint
        );
    }
    if signing.backfilling && siglevel.is_none() {
        bail!(
            "not trusting a key yet: the server reports that it is still signing what it \
             published earlier, so a new stanza would accept unsigned packages; retry once it \
             is done, or pass --siglevel for a new section"
        );
    }
    Ok(())
}

/// Add the served key to pacman's keyring and lsign it by the reported
/// fingerprint, as root, if `armored` holds that key and no other.
pub fn trust_key(armored: &str, key: &RepoKey) -> Result<()> {
    check_key_listing(&list_keys(armored)?, &key.fingerprint)?;
    // A fresh container's keyring has no secret key for --lsign-key to sign
    // with; --init makes one, and creates no key in a keyring that already
    // has one.
    if !pacman_key(&["--init"])
        .status()
        .map_err(spawn_error)?
        .success()
    {
        bail!("`pacman-key --init` (as root) failed to set up pacman's keyring");
    }
    if !run_with_input(&mut pacman_key(&["--add", "-"]), armored.as_bytes())
        .map_err(spawn_error)?
        .success()
    {
        bail!("`pacman-key --add` (as root) failed to add the repository's key");
    }
    if !pacman_key(&["--lsign-key", key.fingerprint.as_str()])
        .status()
        .map_err(spawn_error)?
        .success()
    {
        bail!(
            "`pacman-key --lsign-key {}` (as root) failed",
            key.fingerprint
        );
    }
    Ok(())
}

/// `pacman-key args`, as root, with its output on our stderr: stdout is for
/// the command's result, `--format json` included.
fn pacman_key(args: &[&str]) -> Command {
    let mut command = as_root("pacman-key");
    command.args(args).stdout(std::io::stderr());
    command
}

/// The keys in `armored`, as `gpg --show-keys --with-colons` lists them.
///
/// Run as the user, in a home of its own that is removed afterwards, so it
/// reads no configuration and touches no keyring of anyone's. Without
/// `--no-autostart`, a secret key in `armored` would start a gpg-agent there.
fn list_keys(armored: &str) -> Result<String> {
    let home = tempfile::tempdir().context("failed to create a home for gpg")?;
    // Not on stdin: gpg lists as it reads, so it would stall on a full stdout
    // while a large blob is still being written to it.
    let served = home.path().join("served.asc");
    fs::write(&served, armored).context("failed to write the served key for gpg")?;
    let output = Command::new("gpg")
        .arg("--homedir")
        .arg(home.path())
        .args([
            "--batch",
            "--quiet",
            "--no-options",
            "--no-autostart",
            "--with-colons",
            "--show-keys",
        ])
        .arg(&served)
        .output()
        .map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                anyhow!("cannot run gpg to read the served key; is gnupg installed?")
            } else {
                anyhow::Error::new(e).context("failed to run gpg")
            }
        })?;
    if !output.status.success() {
        bail!(
            "gpg could not read the served key: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // Lossy: a user ID need not be UTF-8, and only ASCII fields are read.
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Refuse a `gpg --with-colons` listing unless it holds exactly one primary
/// key, and that key is `reported`.
///
/// `pacman-key --lsign-key` signs the primary key of whichever block holds a
/// key with that fingerprint, subkeys included: a served key that carries the
/// reported one as a subkey would otherwise be trusted in its place. A
/// primary key is a `pub` record, and its fingerprint the first `fpr` record
/// before the next key's record (a designated revoker's `rvk` may come
/// between). A server serves no secret key (`sec`, `ssb`) unless it leaked.
fn check_key_listing(listing: &str, reported: &Fingerprint) -> Result<()> {
    let mut records = listing.lines().peekable();
    let mut primaries = Vec::new();
    while let Some(record) = records.next() {
        match record_type(record) {
            "sec" | "ssb" => bail!(
                "the server serves secret key material, so its signing key has leaked; not \
                 trusting it"
            ),
            "pub" => {
                let mut fingerprint = None;
                while let Some(next) = records.next_if(|next| !is_key_record(next)) {
                    fingerprint = fingerprint.or_else(|| fingerprint_field(next));
                }
                primaries.push(fingerprint);
            }
            _ => {}
        }
    }
    match primaries.as_slice() {
        [Some(served)]
            if served
                .parse::<Fingerprint>()
                .is_ok_and(|served| served == *reported) =>
        {
            Ok(())
        }
        [Some(served)] => bail!(
            "the server serves key {served}, but reports signing with {reported}; not trusting it"
        ),
        [None] => bail!("gpg listed the served key without its fingerprint; not trusting it"),
        [] => bail!("the server serves no key"),
        served => bail!(
            "the server serves {} keys, not only {reported}; not trusting any of them",
            served.len()
        ),
    }
}

/// The type of a `gpg --with-colons` record, its first field.
fn record_type(record: &str) -> &str {
    record.split(':').next().unwrap_or_default()
}

/// Whether `record` starts a key, primary or subkey, public or secret.
fn is_key_record(record: &str) -> bool {
    matches!(record_type(record), "pub" | "sub" | "sec" | "ssb")
}

/// The fingerprint in an `fpr` record, its tenth field; `None` for any other
/// record.
fn fingerprint_field(record: &str) -> Option<&str> {
    record.strip_prefix("fpr:")?.split(':').nth(8)
}

/// `program`, run as root: directly when we are, else through `sudo`, which
/// prompts on the terminal.
fn as_root(program: &str) -> Command {
    if running_as_root() {
        Command::new(program)
    } else {
        let mut command = Command::new("sudo");
        command.arg(program);
        command
    }
}

/// Run `command` with `input` on its standard input, and wait for it.
fn run_with_input(command: &mut Command, input: &[u8]) -> std::io::Result<ExitStatus> {
    let mut child = command.stdin(Stdio::piped()).spawn()?;
    // Dropped once written, so the command sees the end of its input.
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input));
    let status = child.wait()?;
    // A command that failed says more than the pipe it closed on us.
    match written {
        Err(e) if status.success() => Err(e),
        _ => Ok(status),
    }
}

/// Whether this process runs as root: `/proc/self` belongs to the
/// effective user.
fn running_as_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0)
}

fn spawn_error(error: std::io::Error) -> anyhow::Error {
    if error.kind() == ErrorKind::NotFound {
        anyhow!("cannot run pacman-key (or sudo); trust the key by hand")
    } else {
        anyhow::Error::new(error).context("failed to run pacman-key")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_REPO_NAME, DEFAULT_SIGLEVEL, Fingerprint, Install, KeyApproval, RepoKey,
        SIGNED_SIGLEVEL, append_stanza, check_approval, check_key_listing, has_section,
        install_stanza, list_keys, repo_config, repo_server_url,
    };
    use aurcache_common::api::repo::{RepoInfo, SigningInfo};
    use aurcache_common::repo::KeyTrustCommands;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    /// What a server answers, `listen_port` absent as from
    /// one too old to report it.
    fn published(public_url: &str, listen_port: Option<u16>) -> RepoInfo {
        RepoInfo {
            name: DEFAULT_REPO_NAME.to_string(),
            public_url: public_url.to_string(),
            listen_port,
        }
    }

    fn signing(backfilling: bool) -> SigningInfo {
        SigningInfo {
            fingerprint: "0123456789ABCDEF0123456789ABCDEF01234567".to_string(),
            backfilling,
        }
    }

    #[test]
    fn the_server_name_is_used_unless_explicitly_overridden() {
        let mut info = published("http://localhost:8081", Some(8081));
        info.name = "custom_name".to_string();
        let config =
            repo_config("http://host:8080/api", None, None, None, Some(&info), None).unwrap();
        assert_eq!(config.name, "custom_name");
        assert!(config.block.starts_with("[custom_name]\n"));
        let config = repo_config(
            "http://host:8080/api",
            None,
            Some("override".into()),
            None,
            Some(&info),
            None,
        )
        .unwrap();
        assert_eq!(config.name, "override");
    }

    #[test]
    fn an_invalid_section_name_is_rejected() {
        assert!(
            repo_config(
                "http://host:8080/api",
                None,
                Some("bad]\nServer = bad".into()),
                None,
                None,
                None
            )
            .is_err()
        );
    }

    /// A line break in the published URL would add lines of the server's
    /// choosing to `pacman.conf`, such as a repository with `SigLevel = Never`.
    #[test]
    fn a_published_url_must_be_one_url() {
        for public_url in [
            "http://mirror/repo\n[injected]\nSigLevel = Never",
            "http://mirror/repo\r[injected]",
            "http://mirror/repo\tpath",
            "http://mirror/repo path",
        ] {
            let error = repo_config(
                "http://host:8080/api",
                None,
                None,
                None,
                Some(&published(public_url, Some(8081))),
                None,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("whitespace or a control"), "{error}");
            assert!(!error.contains(['\n', '\r', '\t']), "{error}");
        }
    }

    #[test]
    fn the_repo_is_the_api_host_on_the_repository_port() {
        let server = repo_server_url("http://192.168.1.10:8080/api", 8081).unwrap();
        assert_eq!(server, "http://192.168.1.10:8081/$arch");
    }

    /// A TLS-terminated API means a TLS-terminated repo on the same host; the
    /// alternative is emitting a URL that a reverse-proxied deployment cannot
    /// reach.
    #[test]
    fn the_scheme_follows_the_api_url() {
        let server = repo_server_url("https://aurcache.example.com/api", 8081).unwrap();
        assert_eq!(server, "https://aurcache.example.com:8081/$arch");
    }

    #[test]
    fn an_ipv6_host_stays_bracketed() {
        let server = repo_server_url("http://[::1]:8080/api", 8081).unwrap();
        assert_eq!(server, "http://[::1]:8081/$arch");
    }

    /// `$arch` belongs to pacman: one stanza has to serve every architecture
    /// the instance builds, so the CLI must not expand it.
    #[test]
    fn the_block_is_three_lines_and_keeps_the_arch_variable() {
        let config =
            repo_config("http://localhost:8080/api", None, None, None, None, None).unwrap();
        let lines: Vec<&str> = config.block.lines().collect();
        assert_eq!(lines.len(), 3, "{:?}", config.block);
        assert_eq!(lines[0], format!("[{DEFAULT_REPO_NAME}]"));
        assert!(lines[1].starts_with("SigLevel = "), "{:?}", lines[1]);
        assert!(lines[2].ends_with("/$arch"), "{:?}", lines[2]);
        assert!(config.block.ends_with('\n'), "must append cleanly");
    }

    #[test]
    fn the_name_port_and_siglevel_can_be_overridden() {
        let config = repo_config(
            "http://localhost:8080/api",
            Some(9000),
            Some("mine".to_string()),
            Some("Never".to_string()),
            None,
            None,
        )
        .unwrap();
        assert!(config.block.contains("[mine]"), "{:?}", config.block);
        assert!(
            config.block.contains("SigLevel = Never"),
            "{:?}",
            config.block
        );
        assert!(config.server.contains(":9000/"), "{:?}", config.server);
    }

    #[test]
    fn a_url_without_a_host_is_an_error() {
        assert!(repo_server_url("http://", 8081).is_err());
    }

    /// What makes `--install` safe to run twice.
    #[test]
    fn an_existing_section_is_detected() {
        let conf = "[options]\nHoldPkg = pacman\n\n[repo]\nServer = http://x/$arch\n";
        assert!(has_section(conf, "repo"));
        assert!(!has_section(conf, "other"));
    }

    /// A section someone commented out is a section they turned off, and they
    /// should get it back rather than "already configured".
    #[test]
    fn a_commented_out_section_does_not_count() {
        assert!(!has_section("#[repo]\n", "repo"));
        assert!(!has_section("# [repo]\n", "repo"));
    }

    /// `[repo-testing]` is a different repository and must not be mistaken for
    /// `[repo]` by a prefix match.
    #[test]
    fn a_longer_name_is_not_the_same_section() {
        assert!(!has_section("[repo-testing]\n", "repo"));
    }

    #[test]
    fn a_section_is_found_despite_indentation() {
        assert!(has_section("  [repo]  \n", "repo"));
    }

    /// A file that does not end in a newline would otherwise get our header
    /// spliced onto its last line.
    #[test]
    fn appending_always_separates_with_one_blank_line() {
        let appended = append_stanza("[options]\nHoldPkg = pacman", "[repo]\n");
        assert_eq!(appended, "[options]\nHoldPkg = pacman\n\n[repo]\n");
    }

    #[test]
    fn trailing_newlines_are_collapsed_not_multiplied() {
        let appended = append_stanza("[options]\n\n\n", "[repo]\n");
        assert_eq!(appended, "[options]\n\n[repo]\n");
    }

    #[test]
    fn appending_to_an_empty_file_adds_no_leading_blank_line() {
        assert_eq!(append_stanza("", "[repo]\n"), "[repo]\n");
    }

    /// The unprivileged path: a writable file must never invoke sudo.
    #[test]
    fn a_writable_file_is_installed_without_elevation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pacman.conf");
        std::fs::write(&path, "[options]\nHoldPkg = pacman\n").unwrap();

        let config =
            repo_config("http://localhost:8080/api", None, None, None, None, None).unwrap();
        assert_eq!(install_stanza(&path, &config).unwrap(), Install::Appended);
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("[repo]"), "{written}");
        assert!(
            written.contains("Server = http://localhost:8081/$arch"),
            "{written}"
        );
    }

    /// Running it twice must not leave two `[repo]` sections behind.
    #[test]
    fn installing_twice_changes_nothing_the_second_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pacman.conf");
        std::fs::write(&path, "[options]\n").unwrap();

        let config =
            repo_config("http://localhost:8080/api", None, None, None, None, None).unwrap();
        assert_eq!(install_stanza(&path, &config).unwrap(), Install::Appended);
        let once = std::fs::read_to_string(&path).unwrap();

        assert_eq!(
            install_stanza(&path, &config).unwrap(),
            Install::AlreadyPresent
        );
        assert_eq!(once, std::fs::read_to_string(&path).unwrap());
        assert_eq!(once.matches("[repo]").count(), 1, "{once}");
    }

    /// A deployment publishing on a non-default port is given that port, not
    /// 8081.
    #[test]
    fn the_servers_port_and_path_are_taken_over_the_default() {
        let config = repo_config(
            "http://192.168.1.5:8080/api",
            None,
            None,
            None,
            Some(&published("http://localhost:9000/arch", Some(8081))),
            None,
        )
        .unwrap();
        assert_eq!(config.server, "http://192.168.1.5:9000/arch/$arch");
    }

    /// A published host that names a real address was configured deliberately —
    /// a reverse proxy, say — and the client should use it rather than the
    /// address we happen to be talking to.
    #[test]
    fn a_real_published_host_outranks_the_api_host() {
        let config = repo_config(
            "http://192.168.1.5:8080/api",
            None,
            None,
            None,
            Some(&published("https://aurcache.example.com/repo", None)),
            None,
        )
        .unwrap();
        assert_eq!(
            config.server,
            "https://aurcache.example.com:8081/repo/$arch"
        );
    }

    /// `localhost` is the unconfigured default: right only on the server
    /// itself, so the address that works from here replaces it.
    #[test]
    fn a_localhost_publication_is_replaced_with_a_usable_host() {
        let config = repo_config(
            "http://192.168.1.5:8080/api",
            None,
            None,
            None,
            Some(&published("http://localhost:8081", Some(8081))),
            None,
        )
        .unwrap();
        assert_eq!(config.server, "http://192.168.1.5:8081/$arch");
    }

    /// Someone passing `--port` is correcting us, not asking to be corrected.
    #[test]
    fn an_explicit_port_outranks_the_servers_answer() {
        let config = repo_config(
            "http://192.168.1.5:8080/api",
            Some(9999),
            None,
            None,
            Some(&published("http://localhost:9000", Some(9000))),
            None,
        )
        .unwrap();
        assert!(config.server.contains(":9999/"), "{}", config.server);
    }

    /// A server listening on another port reports it, both in its default
    /// published URL and on its own; a URL that names no port means that one.
    #[test]
    fn the_servers_listen_port_fills_in_a_url_without_one() {
        let config = repo_config(
            "http://192.168.1.5:9080/api",
            None,
            None,
            None,
            Some(&published("http://localhost:9081", Some(9081))),
            None,
        )
        .unwrap();
        assert_eq!(config.server, "http://192.168.1.5:9081/$arch");

        let config = repo_config(
            "http://192.168.1.5:9080/api",
            None,
            None,
            None,
            Some(&published("http://aurcache.example.com/repo", Some(9081))),
            None,
        )
        .unwrap();
        assert_eq!(config.server, "http://aurcache.example.com:9081/repo/$arch");
    }

    /// Without the server's answer the port is the default: a guess, and the
    /// API URL's own port says nothing about the repository's.
    #[test]
    fn without_the_server_the_default_port_is_assumed() {
        let config =
            repo_config("http://192.168.1.5:9080/api", None, None, None, None, None).unwrap();
        assert_eq!(config.server, "http://192.168.1.5:8081/$arch");
    }

    #[test]
    fn a_missing_pacman_conf_is_a_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let config =
            repo_config("http://localhost:8080/api", None, None, None, None, None).unwrap();
        let err = install_stanza(&dir.path().join("nope.conf"), &config).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    /// A signed repository gets signatures required, and the key to trust;
    /// one that does not sign keeps them optional and names no key.
    #[test]
    fn a_signed_repository_requires_signatures() {
        let api = "http://192.168.1.5:8080/api";
        let signed = repo_config(api, None, None, None, None, Some(&signing(false))).unwrap();
        assert_eq!(signed.siglevel, SIGNED_SIGLEVEL);
        let key = signed.key.unwrap();
        assert_eq!(
            key.fingerprint.as_str(),
            "0123456789ABCDEF0123456789ABCDEF01234567"
        );
        assert_eq!(key.url, "http://192.168.1.5:8080/api/repo/key");

        let unsigned =
            repo_config(api, None, None, None, Some(&published(api, None)), None).unwrap();
        assert_eq!(unsigned.siglevel, DEFAULT_SIGLEVEL);
        assert!(unsigned.key.is_none());
    }

    /// Until everything published before is signed, requiring signatures
    /// would refuse what is not yet; the key is still to be trusted, for what
    /// is signed already.
    #[test]
    fn a_repository_still_backfilling_keeps_signatures_optional() {
        let config = repo_config(
            "http://localhost:8080/api",
            None,
            None,
            None,
            None,
            Some(&signing(true)),
        )
        .unwrap();
        assert_eq!(config.siglevel, DEFAULT_SIGLEVEL);
        assert!(config.key.unwrap().backfilling);
    }

    #[test]
    fn an_explicit_siglevel_outranks_signing() {
        let config = repo_config(
            "http://localhost:8080/api",
            None,
            None,
            Some("Never".to_string()),
            None,
            Some(&signing(false)),
        )
        .unwrap();
        assert_eq!(config.siglevel, "Never");
    }

    /// A fingerprint goes into commands run as root, so anything but 40 hex
    /// digits is refused before it gets there, whether the server reports it
    /// or `--trust-key` states it. Either case is taken, as the same key.
    #[test]
    fn only_a_fingerprint_is_taken_for_one() {
        let upper = "0123456789ABCDEF0123456789ABCDEF01234567";
        let parsed = upper.parse::<Fingerprint>().unwrap();
        assert_eq!(parsed.as_str(), upper);
        assert_eq!(upper.to_lowercase().parse::<Fingerprint>().unwrap(), parsed);
        for not in [
            "",
            "0123456789ABCDEF0123456789ABCDEF0123456",
            "0123456789ABCDEF0123456789ABCDEF012345678",
            "0123456789ABCDEF0123456789ABCDEF0123456G",
            "--homedir=/tmp/x 0123456789ABCDEF01234567",
            "0123456789ABCDEF0123456789ABCDEF0123456 ",
            "0123 4567 89AB CDEF 0123 4567 89AB CDEF 0123 4567",
        ] {
            assert!(not.parse::<Fingerprint>().is_err(), "{not:?}");
            let reported = SigningInfo {
                fingerprint: not.to_string(),
                backfilling: false,
            };
            assert!(RepoKey::new(&reported, "http://localhost:8080/api").is_err());
        }
    }

    /// The key is trusted only if it is the stated one, and a mismatch names
    /// both, so the log says which key the server offered.
    #[test]
    fn only_the_stated_key_is_trusted() {
        let mut reported = signing(false);
        reported.fingerprint = reported.fingerprint.to_lowercase();
        let approve = |stated: &str| {
            check_approval(
                &KeyApproval::Fingerprint(fingerprint(stated)),
                Ok(Some(&reported)),
                None,
            )
        };
        approve("0123456789ABCDEF0123456789ABCDEF01234567").unwrap();

        let other = "FEDCBA9876543210FEDCBA9876543210FEDCBA98";
        let err = approve(other).unwrap_err().to_string();
        assert!(err.contains(other), "{err}");
        assert!(err.contains(&reported.fingerprint), "{err}");
    }

    fn fingerprint(text: &str) -> Fingerprint {
        text.parse().unwrap()
    }

    /// The genuine key, as `gpg --show-keys --with-colons` lists it.
    const GENUINE_KEY: &str = "\
pub:-:2048:1:2752DD098AF3E054:1796757080:::-:::scSC::::::23::0:
fpr:::::::::B6C546C17E1C4009C6DAE31C2752DD098AF3E054:
uid:-::::1796757080::000C3BCA78110C5E2C70BC62A68718365B940441::Genuine <g@x>::::::::::0:
";

    /// Another key, which carries the genuine key's public material as an
    /// encryption subkey: that takes no signature by the genuine key.
    const KEY_WITH_GENUINE_SUBKEY: &str = "\
pub:-:2048:1:0BF735182AC1AFFB:1796757080:::-:::scESC::::::23::0:
fpr:::::::::132D0C6068CA724F759D1C7F0BF735182AC1AFFB:
uid:-::::1796757080::1105EE8DC16E3A7C822CC19C438BC323FAC90D03::Attacker <a@x>::::::::::0:
sub:-:2048:1:2752DD098AF3E054:1796757080::::::e::::::23:
fpr:::::::::B6C546C17E1C4009C6DAE31C2752DD098AF3E054:
";

    /// A key with a designated revoker: gpg lists the revoker, by its own
    /// fingerprint, between the key and the key's fingerprint.
    const KEY_WITH_REVOKER: &str = "\
pub:-:255:22:5A1F296DAAB96F93:1767225600:::-:::scSC:::::ed25519:::0:
rvk:::22::::::373BC690DDF1E066ACF0DD5006F2F1385868E024:80:
fpr:::::::::BECA95BBBE79A978ACEA73FE5A1F296DAAB96F93:
uid:-::::1767225600::A37B1B5AA33129CFAE8A41A0664BFD59E3F0F69D::Revocable <revocable@example.org>::::::::::0:
";

    const GENUINE_FINGERPRINT: &str = "B6C546C17E1C4009C6DAE31C2752DD098AF3E054";

    /// Only a served key that is the reported one, alone, is added: gpg
    /// would lsign the primary key of whichever block holds the fingerprint.
    #[test]
    fn only_the_reported_key_alone_is_added() {
        let genuine = fingerprint(GENUINE_FINGERPRINT);
        check_key_listing(GENUINE_KEY, &genuine).unwrap();
        check_key_listing(
            KEY_WITH_REVOKER,
            &fingerprint("BECA95BBBE79A978ACEA73FE5A1F296DAAB96F93"),
        )
        .unwrap();

        let refused = |listing: &str| {
            check_key_listing(listing, &genuine)
                .unwrap_err()
                .to_string()
        };
        let err = refused(KEY_WITH_GENUINE_SUBKEY);
        assert!(
            err.contains("132D0C6068CA724F759D1C7F0BF735182AC1AFFB"),
            "{err}"
        );
        assert!(refused(&format!("{GENUINE_KEY}{KEY_WITH_GENUINE_SUBKEY}")).contains("2 keys"));
        assert!(refused("").contains("no key"));
        assert!(
            refused("pub:-:2048:1:2752DD098AF3E054:1796757080:::-:::scSC::::::23::0:\n")
                .contains("without its fingerprint")
        );
        // A primary key without a fingerprint does not take its subkey's.
        let without = KEY_WITH_GENUINE_SUBKEY.replacen(
            "fpr:::::::::132D0C6068CA724F759D1C7F0BF735182AC1AFFB:\n",
            "",
            1,
        );
        assert!(refused(&without).contains("without its fingerprint"));
    }

    /// A served secret key is refused, whatever its fingerprint: the server
    /// never serves one unless its key has leaked.
    #[test]
    fn a_secret_key_is_refused() {
        let genuine = fingerprint(GENUINE_FINGERPRINT);
        for listing in [
            GENUINE_KEY.replacen("pub:", "sec:", 1),
            KEY_WITH_GENUINE_SUBKEY.replacen("sub:", "ssb:", 1),
        ] {
            let err = check_key_listing(&listing, &genuine).unwrap_err();
            assert!(err.to_string().contains("secret key"), "{err}");
        }
    }

    /// The fingerprint of `tests/fixtures/genuine-key.asc`.
    const FIXTURE_FINGERPRINT: &str = "373BC690DDF1E066ACF0DD5006F2F1385868E024";
    const GENUINE_ASC: &str = include_str!("../tests/fixtures/genuine-key.asc");
    const ATTACK_ASC: &str = include_str!("../tests/fixtures/subkey-attack.asc");
    /// A key whose `rvk` record names the genuine key as its revoker.
    const REVOKER_ASC: &str = include_str!("../tests/fixtures/designated-revoker.asc");

    /// Whether gpg runs here, saying so when it does not. Under CI it must:
    /// there a missing gpg fails the test instead of skipping it.
    fn has_gpg() -> bool {
        if Command::new("gpg").arg("--version").output().is_ok() {
            return true;
        }
        assert!(std::env::var_os("CI").is_none(), "gpg is not installed");
        // Past the test harness, which hides what a passing test prints.
        std::io::stderr()
            .write_all(b"skipped: gpg is not installed\n")
            .unwrap();
        false
    }

    /// The check on what gpg itself lists for real keys: the genuine one, a
    /// key that carries it as a subkey, and one with a designated revoker.
    #[test]
    fn served_keys_are_checked_as_gpg_lists_them() {
        if !has_gpg() {
            return;
        }
        let check = |armored: &str, reported: &str| {
            check_key_listing(&list_keys(armored).unwrap(), &fingerprint(reported))
        };
        check(GENUINE_ASC, FIXTURE_FINGERPRINT).unwrap();
        check(REVOKER_ASC, "BECA95BBBE79A978ACEA73FE5A1F296DAAB96F93").unwrap();

        let err = check(ATTACK_ASC, FIXTURE_FINGERPRINT).unwrap_err();
        assert!(
            err.to_string()
                .contains("6CAB171822E5DD5ADF3C8AD572678BAA3BA19E14"),
            "{err}"
        );
        // The revoker's fingerprint in `rvk` is not the key's own.
        let err = check(REVOKER_ASC, FIXTURE_FINGERPRINT).unwrap_err();
        assert!(
            err.to_string()
                .contains("BECA95BBBE79A978ACEA73FE5A1F296DAAB96F93"),
            "{err}"
        );
    }

    /// The commands printed for trusting the key by hand add the genuine key,
    /// and add nothing when the served key only carries it as a subkey, only
    /// names it as its revoker, or comes with another key.
    #[test]
    fn the_manual_recipe_adds_only_the_reported_key() {
        if !has_gpg() {
            return;
        }
        let added = |armored: &str| {
            let dir = tempfile::tempdir().unwrap();
            // Records what the recipe runs as root, rather than running it.
            let bin = dir.path().join("bin");
            fs::create_dir(&bin).unwrap();
            let sudo = bin.join("sudo");
            fs::write(&sudo, "#!/bin/sh\necho \"$@\" >> \"$SUDO_LOG\"\n").unwrap();
            fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();
            let log = dir.path().join("sudo.log");
            let served = dir.path().join("served.asc");
            fs::write(&served, armored).unwrap();
            let url = format!("file://{}", served.display());
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            Command::new("sh")
                .arg("-c")
                .arg(KeyTrustCommands::new(&url, FIXTURE_FINGERPRINT).add)
                .current_dir(dir.path())
                .env("PATH", path)
                .env("GNUPGHOME", dir.path())
                .env("SUDO_LOG", &log)
                .output()
                .unwrap();
            fs::read_to_string(&log).unwrap_or_default()
        };
        assert_eq!(added(GENUINE_ASC), "pacman-key --add aurcache-key.asc\n");
        assert_eq!(added(ATTACK_ASC), "");
        assert_eq!(added(REVOKER_ASC), "");
        assert_eq!(added(&format!("{GENUINE_ASC}{REVOKER_ASC}")), "");
    }
}
