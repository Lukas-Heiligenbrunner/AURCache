//! The OAuth client uses the process-level rustls provider. Each test file is
//! a separate process, so no other test installs a provider here.
//!
//! This test does not check that `main` calls `install_provider`. A run of
//! the server with the `OAUTH_*` variables set covers that.

use std::path::Path;

use rocket_oauth2::HyperRustlsAdapter;

#[test]
fn oauth_client_builds() {
    // The adapter loads the native root certificates and panics without one.
    // A fixture CA keeps the test independent of the host's trust store.
    let ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/test-ca.pem");
    // SAFETY: this file has one test, so no other thread reads or writes the
    // environment now. The test harness only waits for this test to end.
    unsafe {
        std::env::set_var("SSL_CERT_FILE", ca);
        std::env::remove_var("SSL_CERT_DIR");
    }
    aurcache_api::tls::install_provider();
    let _client = HyperRustlsAdapter::default();
}
