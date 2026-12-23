//! The process-level rustls crypto provider.

/// Install aws-lc-rs as the process-level rustls provider, unless a provider
/// is already installed.
///
/// rustls has both ring and aws-lc-rs compiled in, so it cannot choose one
/// itself. Without an installed provider, the OAuth client and sqlx with
/// `sslmode=verify-ca` panic. reqwest also uses an installed provider, and
/// it falls back to aws-lc-rs. Call this before anything makes a TLS
/// configuration.
pub fn install_provider() {
    // An error only says that a provider is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}
