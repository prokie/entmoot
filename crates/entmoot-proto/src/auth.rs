use crate::cert::CertFingerprint;

const AUTH_DOMAIN_SEPARATOR: &[u8] = b"entmoot-auth-v1:";

/// Length of the server authentication challenge nonce in bytes.
pub const AUTH_NONCE_LEN: usize = 32;

/// Length of the payload returned by [`build_auth_signing_payload`].
pub const AUTH_SIGNING_PAYLOAD_LEN: usize =
    AUTH_DOMAIN_SEPARATOR.len() + AUTH_NONCE_LEN + CertFingerprint::LEN;

/// Builds the domain-separated, TLS-channel-bound byte buffer signed by a client's Ed25519 key:
/// `domain || nonce || server_fingerprint`, every part fixed-length.
///
/// Binding the signature to the server's leaf certificate SHA-256 fingerprint prevents
/// cross-server replay or relay attacks.
///
/// ```
/// use entmoot_proto::auth::{AUTH_NONCE_LEN, AUTH_SIGNING_PAYLOAD_LEN, build_auth_signing_payload};
/// use entmoot_proto::cert::CertFingerprint;
///
/// let nonce = [1u8; AUTH_NONCE_LEN];
/// let fp = CertFingerprint::from_bytes([2u8; 32]);
/// let payload = build_auth_signing_payload(&nonce, &fp);
/// assert_eq!(payload.len(), AUTH_SIGNING_PAYLOAD_LEN);
/// ```
pub fn build_auth_signing_payload(
    nonce: &[u8; AUTH_NONCE_LEN],
    server_fingerprint: &CertFingerprint,
) -> [u8; AUTH_SIGNING_PAYLOAD_LEN] {
    let mut buf = [0u8; AUTH_SIGNING_PAYLOAD_LEN];
    let (domain_dst, rest) = buf.split_at_mut(AUTH_DOMAIN_SEPARATOR.len());
    let (nonce_dst, fp_dst) = rest.split_at_mut(AUTH_NONCE_LEN);
    domain_dst.copy_from_slice(AUTH_DOMAIN_SEPARATOR);
    nonce_dst.copy_from_slice(nonce);
    fp_dst.copy_from_slice(server_fingerprint.as_bytes());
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

        assert_eq!(payload.len(), AUTH_SIGNING_PAYLOAD_LEN);
        assert_eq!(payload.len(), AUTH_DOMAIN_SEPARATOR.len() + 32 + 32);
        assert!(payload.starts_with(AUTH_DOMAIN_SEPARATOR));
        assert_eq!(
            &payload[AUTH_DOMAIN_SEPARATOR.len()..AUTH_DOMAIN_SEPARATOR.len() + 32],
            &nonce
        );
        assert_eq!(&payload[AUTH_DOMAIN_SEPARATOR.len() + 32..], fp.as_bytes());
    }
}
