//! Drive name discovery through the real CLI, including its metadata request.

use std::ffi::{OsStr, OsString};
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
    tokio::task::spawn_blocking(move || {
        let config_home = tempfile::tempdir().unwrap();
        // Nothing to run on `PATH`, so that no regression can reach sudo,
        // pacman-key or gpg on the machine that runs the tests.
        let empty_path = tempfile::tempdir().unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aurcli"));
        command
            .env("XDG_CONFIG_HOME", config_home.path())
            .env("PATH", empty_path.path())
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
