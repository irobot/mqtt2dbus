//! TLS backend feature exclusivity guard.
//!
//! The `rustls` and `native-tls` Cargo features select alternative TLS
//! backends and must not be enabled together. When both are enabled, this
//! module fails the build with a `compile_error!` instead of silently
//! picking one backend. When only one (or neither) is enabled, this
//! module has no effect.

#[cfg(all(feature = "rustls", feature = "native-tls"))]
compile_error!(
    "features `rustls` and `native-tls` are mutually exclusive: enable only one TLS backend (for example, `cargo build --no-default-features --features native-tls`)"
);
