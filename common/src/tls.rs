//! The process-wide TLS crypto backend.

/// Installs rustls's `ring` backend as the process default. Call it first thing in `main`, before
/// any TLS connection.
///
/// rustls picks a default backend on its own only when exactly one of `ring` and `aws-lc-rs` is
/// compiled in. The dependency tree enables both (alloy 2's reqwest brings `aws-lc-rs`, the
/// service's own reqwest `ring`), so without this the first `wss://` or `https://` connection
/// panics. `ring` is the backend the service ran on before both were enabled.
pub fn install_crypto_provider() {
    // Errs only if a provider is already installed, which is equally fine.
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_default_provider_is_installed() {
        super::install_crypto_provider();
        super::install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }
}
