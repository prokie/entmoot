pub mod auth;
pub mod blob;
pub mod invite;
pub mod media;
pub mod mention;

#[allow(clippy::large_enum_variant)]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/entmoot.v1.rs"));
}

/// Current wire protocol version negotiated during `ClientHello` / `ServerChallenge`.
pub const PROTOCOL_VERSION: u32 = 1;

/// ALPN protocol identifier advertised over QUIC/TLS 1.3.
pub const ALPN_PROTOCOL: &[u8] = b"entmoot/1";

/// Default UDP port for Entmoot servers.
pub const DEFAULT_PORT: u16 = 4433;
