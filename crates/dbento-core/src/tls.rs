//! The one rustls crypto provider every TLS client and server in the crate uses.

/// ring's provider. ring is the single backend on purpose, since aws-lc-rs needs a C toolchain,
/// and rustls offers no undeprecated ring constructor, so this is the one place that calls it.
#[expect(
    deprecated,
    reason = "rustls has no undeprecated way to build its ring provider"
)]
pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
