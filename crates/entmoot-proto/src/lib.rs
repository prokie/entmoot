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

/// Most characters a display name may have.
pub const MAX_DISPLAY_NAME_CHARS: usize = 32;

/// Whether `name`, already trimmed, is a display name servers accept: 1 to
/// [`MAX_DISPLAY_NAME_CHARS`] characters.
pub fn is_valid_display_name(name: &str) -> bool {
    (1..=MAX_DISPLAY_NAME_CHARS).contains(&name.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_have_1_to_32_characters() {
        assert!(!is_valid_display_name(""));
        assert!(is_valid_display_name("Treebeard"));
        assert!(is_valid_display_name(&"é".repeat(32)));
        assert!(!is_valid_display_name(&"a".repeat(33)));
    }
}
