//! A worker on a host without the platform's roots still enrolls: only its
//! repository fetch needs them, and only that fetch fails.
//!
//! An empty `SSL_CERT_FILE` and a missing `SSL_CERT_DIR` stand in for such a
//! host. It is the only test in this binary because it sets those variables
//! for the whole process. Linux only: elsewhere the platform verifier ignores
//! them.
#![cfg(target_os = "linux")]

use aurcache_ca::Ca;
use aurcache_worker_core::client::WorkerClient;

/// An address that nothing listens on: the repository fetch must fail before
/// it connects.
const BASE: &str = "https://127.0.0.1:9";

#[tokio::test]
async fn a_host_without_roots_enrolls_and_fails_only_the_repository() {
    let dir = tempfile::tempdir().unwrap();
    let ca = Ca::load_or_create(&dir.path().join("ca")).unwrap();
    let empty_roots = dir.path().join("roots.pem");
    std::fs::write(&empty_roots, "").unwrap();
    // SAFETY: no other thread reads the environment: this is the binary's
    // only test, and its runtime runs on this thread.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &empty_roots);
        std::env::set_var("SSL_CERT_DIR", dir.path().join("no-such-dir"));
    }

    let worker = WorkerClient::enrollment(BASE, ca.ca_cert_pem())
        .expect("a worker without the platform's roots must still enroll");

    let Err(error) = worker
        .get_repository_file(&format!("{BASE}/repo.db"), None, None)
        .await
    else {
        panic!("the repository fetch has no roots to trust");
    };
    let message = format!("{error:#}");
    assert!(message.contains("building repository client"), "{message}");
}
