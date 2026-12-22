//! A worker's protocol clients trust only the pinned CA. Its repository fetch
//! trusts the platform's roots and not the pinned CA.
//!
//! `SSL_CERT_FILE` stands in for the platform's roots, so the test needs no
//! network and no particular host store. It is the only test in this binary
//! because it sets that variable for the whole process. Linux only: elsewhere
//! the platform verifier ignores `SSL_CERT_FILE`.
#![cfg(target_os = "linux")]

use aurcache_ca::{Ca, ServerCert};
use aurcache_worker_core::client::WorkerClient;
use rustls::ServerConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

/// The address the test server listens on, and the name its certificate is for.
const HOST: &str = "127.0.0.1";
/// How long the server may take to finish a handshake once the client is done.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Any fingerprint: the request only has to reach the handshake.
const FINGERPRINT: &str = "00";

/// A server configuration presenting a certificate for [`HOST`] that `ca` issued.
fn server_config(ca: &Ca) -> Arc<ServerConfig> {
    let ServerCert { cert_pem, key_pem } = ca.issue_server_cert(vec![HOST.to_string()]).unwrap();
    let chain = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
    Arc::new(config)
}

/// The server's side of the handshake that `request` makes to a server on
/// `config`, given its base URL. A client that refuses the server's
/// certificate aborts the handshake, so this is an error exactly when it did.
async fn handshake<F>(
    config: &Arc<ServerConfig>,
    request: impl FnOnce(String) -> F,
) -> io::Result<()>
where
    F: Future<Output = ()>,
{
    let listener = TcpListener::bind((HOST, 0)).await.unwrap();
    let base = format!("https://{HOST}:{}", listener.local_addr().unwrap().port());
    let acceptor = TlsAcceptor::from(Arc::clone(config));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        acceptor.accept(tcp).await.map(drop)
    });
    request(base).await;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, server)
        .await
        .expect("the client never connected")
        .unwrap()
}

/// Ask `base` for a registration status, ignoring the outcome: the server
/// closes the connection after the handshake, so the request fails either way.
async fn poll(base: &str, ca_pem: &str) {
    let worker = WorkerClient::enrollment(base, ca_pem).unwrap();
    let _ = worker.register_status(FINGERPRINT).await;
}

#[tokio::test]
async fn the_pinned_ca_is_the_only_root_of_the_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let issuer = Ca::load_or_create(&dir.path().join("issuer")).unwrap();
    let other = Ca::load_or_create(&dir.path().join("other")).unwrap();
    let platform_roots = dir.path().join("roots.pem");
    std::fs::write(&platform_roots, issuer.ca_cert_pem()).unwrap();
    // SAFETY: no other thread reads the environment: this is the binary's
    // only test, and its runtime runs on this thread.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", &platform_roots);
        std::env::remove_var("SSL_CERT_DIR");
    }
    let config = server_config(&issuer);

    let public = reqwest::Client::builder()
        .tls_backend_rustls()
        .build()
        .unwrap();
    let outcome = handshake(&config, |base| async move {
        let _ = public.get(base).send().await;
    })
    .await;
    assert!(
        outcome.is_ok(),
        "the platform does not trust the server: {outcome:?}"
    );

    let outcome = handshake(&config, |base| async move {
        poll(&base, issuer.ca_cert_pem()).await;
    })
    .await;
    assert!(
        outcome.is_ok(),
        "a worker pinned to the issuer refused it: {outcome:?}"
    );

    let other = &other;
    let outcome = handshake(&config, |base| async move {
        poll(&base, other.ca_cert_pem()).await;
    })
    .await;
    assert!(
        outcome.is_err(),
        "a worker pinned to another CA accepted the server"
    );

    let outcome = handshake(&config, |base| async move {
        let worker = WorkerClient::enrollment(&base, other.ca_cert_pem()).unwrap();
        let _ = worker.get_repository_file(&base, None, None).await;
    })
    .await;
    assert!(
        outcome.is_ok(),
        "a worker pinned to another CA refused a repository the platform trusts: {outcome:?}"
    );
}
