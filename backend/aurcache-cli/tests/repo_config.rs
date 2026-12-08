//! Drive name discovery through the real CLI, including its metadata request.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn detects_names_with_or_without_a_port_override_and_honors_manual_names() {
    for (args, token, name, port) in [
        (vec![], false, "custom_name", 9081),
        (vec!["--port", "9000"], true, "custom_name", 9000),
        (vec!["--name", "manual_name"], true, "manual_name", 9081),
        (
            vec!["--name", "manual_name", "--port", "9000"],
            true,
            "manual_name",
            9000,
        ),
    ] {
        let server = MockServer::start().await;
        let mut mock = Mock::given(method("GET")).and(path("/api/repo/info"));
        if token {
            mock = mock.and(header("authorization", "Bearer test-token"));
        }
        mock.respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "custom_name",
            "public_url": "http://localhost:9081",
            "listen_port": 9081
        })))
        .expect(1)
        .mount(&server)
        .await;

        let config = run_config(server.uri(), args, token).await;
        assert_eq!(config["name"], name);
        assert_eq!(config["server"], format!("http://127.0.0.1:{port}/$arch"));
    }
}

#[tokio::test]
async fn offline_manual_names_do_not_contact_the_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let config = run_config(
        server.uri(),
        vec!["--offline", "--name", "manual_name", "--port", "9000"],
        true,
    )
    .await;
    assert_eq!(config["name"], "manual_name");
    assert_eq!(config["server"], "http://127.0.0.1:9000/$arch");
}

#[tokio::test]
async fn manual_names_work_when_the_server_cannot_report_its_name() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/repo/info"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let config = run_config(
        server.uri(),
        vec!["--name", "manual_name", "--port", "9000"],
        false,
    )
    .await;
    assert_eq!(config["name"], "manual_name");
    assert_eq!(config["server"], "http://127.0.0.1:9000/$arch");
}

/// A server from before signing answers `/repo/signing` with 404, which
/// says it does not sign; any other failure is warned of, and the stanza is
/// written as for an unsigned repository either way.
#[tokio::test]
async fn only_a_missing_signing_route_goes_unremarked() {
    for (status, warned) in [(404, false), (503, true)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/repo/signing"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let output = run_config_output(
            server.uri(),
            vec!["--name", "manual_name", "--port", "9000"],
            false,
        )
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            stderr.contains("whether it signs the repository"),
            warned,
            "{status}: {stderr}"
        );
        let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(config["key"], serde_json::Value::Null, "{config}");
    }
}

/// The fingerprint that the mocked servers sign with.
const SERVED_FINGERPRINT: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

/// A server that signs with another key than the one named is refused before
/// its key is fetched.
#[tokio::test]
async fn trust_key_refuses_another_reported_key() {
    let named = "FEDCBA9876543210FEDCBA9876543210FEDCBA98";
    let stderr = refused_install(
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fingerprint": SERVED_FINGERPRINT,
            "backfilling": false
        })),
        &["--trust-key", named],
        KeyFetches::None,
    )
    .await;
    assert!(stderr.contains(SERVED_FINGERPRINT), "{stderr}");
    assert!(stderr.contains(named), "{stderr}");
}

/// A server from before signing answers 404: it does not sign, so there is
/// no key to trust.
#[tokio::test]
async fn trust_key_refuses_an_unsigned_repository() {
    let stderr = refused_install(
        ResponseTemplate::new(404),
        &["--trust-key", SERVED_FINGERPRINT],
        KeyFetches::None,
    )
    .await;
    assert!(stderr.contains("does not report signing"), "{stderr}");
}

/// While the server says that it is still signing what it published earlier,
/// the stanza would take unsigned packages on its word, which is what the
/// named key is there to avoid; `--siglevel` decides that instead.
#[tokio::test]
async fn trust_key_refuses_a_server_still_signing_unless_siglevel_is_given() {
    let backfilling = || {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fingerprint": SERVED_FINGERPRINT,
            "backfilling": true
        }))
    };
    let stderr = refused_install(
        backfilling(),
        &["--trust-key", SERVED_FINGERPRINT],
        KeyFetches::None,
    )
    .await;
    assert!(stderr.contains("still signing"), "{stderr}");

    // Past that check, the key fetch fails before anything runs as root.
    let stderr = refused_install(
        backfilling(),
        &["--trust-key", SERVED_FINGERPRINT, "--siglevel", "Required"],
        KeyFetches::One,
    )
    .await;
    assert!(
        stderr.contains("failed to fetch the repository's key"),
        "{stderr}"
    );
}

/// A server that cannot be asked is not taken for an unsigned one, whether
/// the key is named or taken unchecked.
#[tokio::test]
async fn approvals_refuse_when_the_server_cannot_be_asked() {
    for approval in [&["--trust-key", SERVED_FINGERPRINT][..], &["--yes"]] {
        let stderr = refused_install(ResponseTemplate::new(503), approval, KeyFetches::None).await;
        assert!(
            stderr.contains("could not be asked"),
            "{approval:?}: {stderr}"
        );
        assert!(!stderr.contains("unsigned"), "{approval:?}: {stderr}");
    }
}

/// A line break in the published URL would add lines of the server's
/// choosing to `pacman.conf`. The stanza is refused before the key is
/// fetched, even though `--siglevel` would have it written without trusting
/// the key.
#[tokio::test]
async fn a_published_url_with_a_line_break_is_refused() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/repo/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "name": "aurcache",
            "public_url": "http://mirror/repo\n[injected]\nSigLevel = Never\nServer = http://attacker/$arch\n#",
            "listen_port": 8081
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/repo/signing"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fingerprint": "0123456789ABCDEF0123456789ABCDEF01234567",
            "backfilling": false
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/repo/key"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let stderr = refused(&server, &["--siglevel", "Required"]).await;
    assert!(stderr.contains("refusing the repository URL"), "{stderr}");
}

/// The fingerprint of `tests/fixtures/genuine-key.asc`.
const GENUINE_FINGERPRINT: &str = "373BC690DDF1E066ACF0DD5006F2F1385868E024";

/// `--trust-key`, and `--yes`, against a server that serves the named key:
/// pacman-key sets the keyring up, adds the served key and lsigns it, in that
/// order, its output kept off the JSON on stdout, and the section requires
/// signatures. A second run leaves the section alone; under `--trust-key` it
/// says that the section's `SigLevel` is as it was.
#[tokio::test]
async fn trust_key_adds_and_signs_the_named_key() {
    let Some(gpg) = installed_gpg() else {
        return;
    };
    let served = include_str!("fixtures/genuine-key.asc");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/repo/signing"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fingerprint": GENUINE_FINGERPRINT,
            "backfilling": false
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/repo/key"))
        .respond_with(ResponseTemplate::new(200).set_body_string(served))
        .expect(4)
        .mount(&server)
        .await;

    for approval in [&["--trust-key", GENUINE_FINGERPRINT][..], &["--yes"]] {
        let dir = tempfile::tempdir().unwrap();
        let keyring = FakeKeyring::new(dir.path(), &gpg);
        let conf = dir.path().join("pacman.conf");
        fs::write(&conf, "[options]\nArchitecture = auto\n").unwrap();
        let mut args: Vec<OsString> = vec![
            "--install".into(),
            "--pacman-conf".into(),
            conf.clone().into_os_string(),
            "--name".into(),
            "manual_name".into(),
            "--port".into(),
            "9000".into(),
        ];
        args.extend(approval.iter().map(OsString::from));

        let output = run_config_on_path(server.uri(), args.clone(), keyring.bin.clone()).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{approval:?}: {stderr}");
        assert_eq!(
            fs::read_to_string(&keyring.calls).unwrap(),
            format!("--init\n--add -\n--lsign-key {GENUINE_FINGERPRINT}\n"),
            "{approval:?}"
        );
        assert_eq!(fs::read_to_string(&keyring.added).unwrap(), served);
        let installed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(installed["outcome"], "appended", "{installed}");
        assert_eq!(installed["key"], "trusted", "{installed}");
        let written = fs::read_to_string(&conf).unwrap();
        assert!(
            written.contains("\n[manual_name]\nSigLevel = Required\n"),
            "{written}"
        );

        let output = run_config_on_path(server.uri(), args, keyring.bin.clone()).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{approval:?}: {stderr}");
        assert_eq!(
            stderr.contains("SigLevel is as it was"),
            approval[0] == "--trust-key",
            "{approval:?}: {stderr}"
        );
        assert_eq!(fs::read_to_string(&conf).unwrap(), written);
    }
}

/// Where gpg is installed, or `None` after saying that it is not. Under CI
/// it must be: there a missing gpg fails the test instead of skipping it.
fn installed_gpg() -> Option<PathBuf> {
    let found = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join("gpg"))
            .find(|gpg| gpg.is_file())
    });
    if found.is_none() {
        assert!(std::env::var_os("CI").is_none(), "gpg is not installed");
        // Past the test harness, which hides what a passing test prints.
        std::io::stderr()
            .write_all(b"skipped: gpg is not installed\n")
            .unwrap();
    }
    found
}

/// A directory to put alone on `PATH`: the real gpg, and `sudo` and
/// `pacman-key` scripts that record what they are asked rather than touch
/// the machine's keyring. `sudo` runs only what is in that directory.
struct FakeKeyring {
    bin: PathBuf,
    /// Each `pacman-key` call's arguments, a line each.
    calls: PathBuf,
    /// What `pacman-key --add` read.
    added: PathBuf,
}

impl FakeKeyring {
    fn new(dir: &Path, gpg: &Path) -> Self {
        let bin = dir.join("bin");
        let calls = dir.join("calls");
        let added = dir.join("added.asc");
        fs::create_dir(&bin).unwrap();
        symlink(gpg, bin.join("gpg")).unwrap();
        write_script(
            &bin.join("sudo"),
            &format!("exec '{}'/\"$@\"\n", bin.display()),
        );
        // Says something on stdout, as pacman-key does, and reads its input
        // with shell builtins only: nothing else is on PATH.
        write_script(
            &bin.join("pacman-key"),
            &format!(
                "echo \"$*\" >> '{}'\n\
                 echo \"==> pacman-key $1\"\n\
                 if [ \"$1\" = --add ]; then\n\
                 while IFS= read -r line; do printf '%s\\n' \"$line\"; done > '{}'\n\
                 fi\n",
                calls.display(),
                added.display()
            ),
        );
        Self { bin, calls, added }
    }
}

fn write_script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// How often a refused `--install` asks for the key.
#[derive(Clone, Copy)]
enum KeyFetches {
    None,
    One,
}

/// Run `--install` with `approval` against a server that answers
/// `/repo/signing` with `signing`, `/repo/key` with an error and nothing
/// else, check that it fails after asking for the key `key_fetches` times
/// without touching `pacman.conf`, and return its stderr. Answering the key
/// with an error keeps a regression from reaching `pacman-key`. The
/// `/repo/info` warning does not suggest `--offline`, which `approval`
/// excludes.
async fn refused_install(
    signing: ResponseTemplate,
    approval: &[&str],
    key_fetches: KeyFetches,
) -> String {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/repo/signing"))
        .respond_with(signing)
        .expect(1)
        .mount(&server)
        .await;
    mount_failing_key(&server, key_fetches).await;
    let mut args = vec!["--name", "manual_name", "--port", "9000"];
    args.extend(approval);
    let stderr = refused(&server, &args).await;
    assert!(stderr.contains("how it publishes"), "{stderr}");
    assert!(!stderr.contains("--offline"), "{stderr}");
    stderr
}

/// Answer `/repo/key` with an error, expecting `key_fetches` requests.
async fn mount_failing_key(server: &MockServer, key_fetches: KeyFetches) {
    Mock::given(method("GET"))
        .and(path("/api/repo/key"))
        .respond_with(ResponseTemplate::new(500))
        .expect(match key_fetches {
            KeyFetches::None => 0,
            KeyFetches::One => 1,
        })
        .mount(server)
        .await;
}

/// Run `--install` with `args` against `server`, check that it fails without
/// touching `pacman.conf`, and return its stderr.
async fn refused(server: &MockServer, args: &[&str]) -> String {
    const CONF: &str = "[options]\nArchitecture = auto\n";
    let dir = tempfile::tempdir().unwrap();
    let conf = dir.path().join("pacman.conf");
    std::fs::write(&conf, CONF).unwrap();

    let mut all_args: Vec<OsString> = vec!["--install".into(), "--pacman-conf".into()];
    all_args.push(conf.clone().into_os_string());
    all_args.extend(args.iter().map(OsString::from));

    let output = run_config_output(server.uri(), all_args, false).await;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{stderr}");
    assert_eq!(std::fs::read_to_string(&conf).unwrap(), CONF);
    stderr
}

async fn run_config(server: String, args: Vec<&'static str>, token: bool) -> serde_json::Value {
    let output = run_config_output(server, args, token).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn run_config_output<S: AsRef<OsStr> + Send + 'static>(
    server: String,
    args: Vec<S>,
    token: bool,
) -> std::process::Output {
    // Nothing to run on `PATH`, so that no regression can reach sudo,
    // pacman-key or gpg on the machine that runs the tests.
    let empty_path = tempfile::tempdir().unwrap();
    run_config_with(server, args, token, empty_path.path().to_path_buf()).await
}

/// Run without a token, with `bin` alone on `PATH`.
async fn run_config_on_path<S: AsRef<OsStr> + Send + 'static>(
    server: String,
    args: Vec<S>,
    bin: PathBuf,
) -> std::process::Output {
    run_config_with(server, args, false, bin).await
}

async fn run_config_with<S: AsRef<OsStr> + Send + 'static>(
    server: String,
    args: Vec<S>,
    token: bool,
    bin: PathBuf,
) -> std::process::Output {
    tokio::task::spawn_blocking(move || {
        let config_home = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aurcli"));
        command
            .env("XDG_CONFIG_HOME", config_home.path())
            .env("PATH", &bin)
            .env_remove("AURCACHE_TOKEN")
            .args(["--url", &format!("{server}/api"), "--format", "json"]);
        if token {
            command.args(["--token", "test-token"]);
        }
        command
            .args(["repo", "config"])
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}
