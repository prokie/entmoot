use crate::invite::CertFingerprint;

const AUTH_DOMAIN_SEPARATOR: &[u8] = b"entmoot-auth-v1:";

/// Length of the server authentication challenge nonce in bytes.
pub const AUTH_NONCE_LEN: usize = 32;

/// Builds the domain-separated, TLS-channel-bound byte buffer signed by a client's Ed25519 key.
///
/// Binding the signature to the server's leaf certificate SHA-256 fingerprint prevents
/// cross-server replay or relay attacks.
pub fn build_auth_signing_payload(nonce: &[u8], server_fingerprint: &CertFingerprint) -> Vec<u8> {
    let mut buf =
        Vec::with_capacity(AUTH_DOMAIN_SEPARATOR.len() + nonce.len() + CertFingerprint::LEN);
    buf.extend_from_slice(AUTH_DOMAIN_SEPARATOR);
    buf.extend_from_slice(nonce);
    buf.extend_from_slice(server_fingerprint.as_bytes());
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_payload_includes_domain_nonce_and_fingerprint() {
        let nonce = [0xAAu8; AUTH_NONCE_LEN];
        let fp = CertFingerprint::from_bytes([0xBBu8; 32]);
        let payload = build_auth_signing_payload(&nonce, &fp);

        assert_eq!(payload.len(), AUTH_DOMAIN_SEPARATOR.len() + 32 + 32);
        assert!(payload.starts_with(AUTH_DOMAIN_SEPARATOR));
        assert_eq!(
            &payload[AUTH_DOMAIN_SEPARATOR.len()..AUTH_DOMAIN_SEPARATOR.len() + 32],
            &nonce
        );
        assert_eq!(&payload[AUTH_DOMAIN_SEPARATOR.len() + 32..], fp.as_bytes());
    }
}
