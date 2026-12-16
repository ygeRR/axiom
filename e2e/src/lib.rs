pub mod fixtures;
pub mod harness;
pub mod mocks;

use std::sync::Once;

static CRYPTO_INIT: Once = Once::new();

/// Installs the `rustls` `ring` CryptoProvider once per test process.
/// Safe to call repeatedly from every test or client constructor.
pub fn init_crypto() {
    CRYPTO_INIT.call_once(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Alias for [`init_crypto`].
pub fn init_crypto_provider() {
    init_crypto();
}
