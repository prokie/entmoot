use std::fs;
use std::path::Path;
use std::sync::Arc;

use entmoot_proto::invite::CertFingerprint;
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, Error as TlsError, SignatureScheme};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};
use tracing::info;

use crate::NetError;

/// Returns the `aws-lc-rs` crypto provider (post-quantum X25519MLKEM768 enabled).
pub(crate) fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// Ensures the `aws-lc-rs` crypto provider is installed for `rustls` 0.23.
pub fn ensure_crypto_provider() {
    let _ = crypto_provider().install_default();
}

/// Server certificate chain, private key, and precomputed SHA-256 leaf fingerprint.
#[derive(Debug)]
pub struct ServerTlsMaterial {
    pub cert_chain: Vec<CertificateDer<'static>>,
    pub private_key: PrivateKeyDer<'static>,
    pub fingerprint: CertFingerprint,
}

impl ServerTlsMaterial {
    pub fn clone_key(&self) -> PrivateKeyDer<'static> {
        self.private_key.clone_key()
    }
}

/// Computes the SHA-256 fingerprint of a DER-encoded X.509 certificate.
pub fn fingerprint_of_cert(cert: &CertificateDer<'_>) -> CertFingerprint {
    let digest: [u8; 32] = Sha256::digest(cert.as_ref()).into();
    CertFingerprint::from_bytes(digest)
}

/// Extracts the peer's leaf TLS certificate SHA-256 fingerprint from an established QUIC connection.
pub fn peer_leaf_fingerprint(conn: &quinn::Connection) -> Option<CertFingerprint> {
    let identity = conn.peer_identity()?;
    let certs = identity.downcast::<Vec<CertificateDer<'static>>>().ok()?;
    certs.first().map(fingerprint_of_cert)
}

/// Returns the ALPN protocol negotiated during `conn`'s TLS 1.3 handshake, if any.
pub fn negotiated_alpn(conn: &quinn::Connection) -> Option<Vec<u8>> {
    let data = conn.handshake_data()?;
    let tls = data
        .downcast::<quinn::crypto::rustls::HandshakeData>()
        .ok()?;
    tls.protocol
}

/// Loads PEM TLS credentials from disk, or generates and persists a new Ed25519 self-signed cert
/// when neither file exists.
///
/// Fails with [`NetError::IncompleteTlsPair`] when only one of the two files exists, and never
/// overwrites an existing file: a new pair would change the fingerprint every client has pinned.
pub fn load_or_generate_self_signed(
    cert_path: &Path,
    key_path: &Path,
    extra_sans: &[String],
) -> Result<ServerTlsMaterial, NetError> {
    match (cert_path.try_exists()?, key_path.try_exists()?) {
        (true, true) => return load_pem_tls(cert_path, key_path),
        (true, false) => {
            return Err(NetError::IncompleteTlsPair {
                present: cert_path.to_path_buf(),
                missing: key_path.to_path_buf(),
            });
        }
        (false, true) => {
            return Err(NetError::IncompleteTlsPair {
                present: key_path.to_path_buf(),
                missing: cert_path.to_path_buf(),
            });
        }
        (false, false) => {}
    }

    if let Some(parent) = cert_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = key_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    for san in extra_sans {
        if !sans.contains(san) {
            sans.push(san.clone());
        }
    }

    let key_pair = KeyPair::generate_for(&PKCS_ED25519)?;
    let mut params = CertificateParams::new(sans)?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Entmoot Server");

    let cert = params.self_signed(&key_pair)?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();

    write_private_key_file(key_path, key_pem.as_bytes())?;
    write_new_file(cert_path, cert_pem.as_bytes())?;

    let cert_der = cert.der().clone();
    let fingerprint = fingerprint_of_cert(&cert_der);
    let private_key = PrivateKeyDer::try_from(key_pair.serialize_der())
        .map_err(|e| NetError::InvalidPem(e.to_string()))?;
    info!(
        cert = %cert_path.display(),
        key = %key_path.display(),
        %fingerprint,
        "generated self-signed TLS certificate"
    );

    Ok(ServerTlsMaterial {
        cert_chain: vec![cert_der],
        private_key,
        fingerprint,
    })
}

/// Loads existing PEM certificate chain and private key from disk via `rustls-pki-types`.
pub fn load_pem_tls(cert_path: &Path, key_path: &Path) -> Result<ServerTlsMaterial, NetError> {
    let pem_error = |path: &Path, e: &dyn std::fmt::Display| {
        NetError::InvalidPem(format!("{}: {e}", path.display()))
    };
    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| pem_error(cert_path, &e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| pem_error(cert_path, &e))?;
    if cert_chain.is_empty() {
        return Err(pem_error(cert_path, &"contains no certificates"));
    }

    let private_key =
        PrivateKeyDer::from_pem_file(key_path).map_err(|e| pem_error(key_path, &e))?;

    let fingerprint = fingerprint_of_cert(&cert_chain[0]);

    Ok(ServerTlsMaterial {
        cert_chain,
        private_key,
        fingerprint,
    })
}

/// Writes a file that must not exist yet, so a pinned certificate is never overwritten.
fn write_new_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents)
}

/// Writes a new private key file, readable only by its owner.
#[cfg(unix)]
fn write_private_key_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)
}

/// Writes a new private key file.
#[cfg(not(unix))]
fn write_private_key_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    write_new_file(path, contents)
}

/// Controls how a client validates the server's TLS certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsTrustMode {
    /// Trust On First Use (TOFU): exact SHA-256 match against the pinned leaf certificate.
    Pinned(CertFingerprint),
    /// Standard WebPKI validation against the operating system's trust store (via
    /// `rustls-platform-verifier`), for CA-signed domains.
    WebPki,
}

/// Custom `rustls` server certificate verifier implementing exact TOFU SHA-256 fingerprint pinning
/// while still enforcing full cryptographic TLS 1.3 handshake signature verification.
#[derive(Debug)]
pub struct TofuCertVerifier {
    expected: CertFingerprint,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl TofuCertVerifier {
    pub fn new(expected: CertFingerprint) -> Self {
        ensure_crypto_provider();
        let provider = Arc::new(crypto_provider());
        Self { expected, provider }
    }
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = fingerprint_of_cert(end_entity);
        if actual == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(CertificateError::Other(
                rustls::OtherError(Arc::new(FingerprintMismatchError {
                    expected: self.expected,
                    actual,
                })),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct FingerprintMismatchError {
    expected: CertFingerprint,
    actual: CertFingerprint,
}

impl std::fmt::Display for FingerprintMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "server certificate fingerprint mismatch (expected {}, got {})",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for FingerprintMismatchError {}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn generates_a_pair_once_and_then_loads_it() {
        let dir = tempdir().unwrap();
        let cert_path = dir.path().join("tls").join("cert.pem");
        let key_path = dir.path().join("tls").join("key.pem");

        let generated = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap();
        let loaded = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap();
        assert_eq!(generated.fingerprint, loaded.fingerprint);
    }

    #[test]
    fn refuses_to_replace_half_a_pair() {
        let dir = tempdir().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap();
        let cert_before = fs::read(&cert_path).unwrap();
        let key_before = fs::read(&key_path).unwrap();

        fs::remove_file(&key_path).unwrap();
        let err = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap_err();
        assert!(
            matches!(&err, NetError::IncompleteTlsPair { present, missing }
                if *present == cert_path && *missing == key_path),
            "{err}"
        );
        assert_eq!(
            fs::read(&cert_path).unwrap(),
            cert_before,
            "cert left untouched"
        );
        assert!(!key_path.exists(), "no key generated");

        fs::write(&key_path, &key_before).unwrap();
        fs::remove_file(&cert_path).unwrap();
        let err = load_or_generate_self_signed(&cert_path, &key_path, &[]).unwrap_err();
        assert!(
            matches!(&err, NetError::IncompleteTlsPair { present, missing }
                if *present == key_path && *missing == cert_path),
            "{err}"
        );
        assert_eq!(
            fs::read(&key_path).unwrap(),
            key_before,
            "key left untouched"
        );
        assert!(!cert_path.exists(), "no cert generated");
    }

    #[test]
    fn load_errors_name_the_missing_file() {
        let dir = tempdir().unwrap();
        let cert_path = dir.path().join("missing-cert.pem");
        let key_path = dir.path().join("missing-key.pem");

        let err = load_pem_tls(&cert_path, &key_path).unwrap_err();
        assert!(err.to_string().contains("missing-cert.pem"), "{err}");
    }
}
