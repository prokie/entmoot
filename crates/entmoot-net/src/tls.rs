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

/// Loads PEM TLS credentials from disk, or generates and persists a new Ed25519 self-signed cert.
pub fn load_or_generate_self_signed(
    cert_path: &Path,
    key_path: &Path,
    extra_sans: &[String],
) -> Result<ServerTlsMaterial, NetError> {
    if cert_path.exists() && key_path.exists() {
        return load_pem_tls(cert_path, key_path);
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

    fs::write(cert_path, cert_pem.as_bytes())?;
    write_private_key_file(key_path, key_pem.as_bytes())?;

    let cert_der = cert.der().clone();
    let fingerprint = fingerprint_of_cert(&cert_der);
    let private_key = PrivateKeyDer::try_from(key_pair.serialize_der())
        .map_err(|e| NetError::InvalidPem(e.to_string()))?;

    Ok(ServerTlsMaterial {
        cert_chain: vec![cert_der],
        private_key,
        fingerprint,
    })
}

/// Loads existing PEM certificate chain and private key from disk via `rustls-pki-types`.
pub fn load_pem_tls(cert_path: &Path, key_path: &Path) -> Result<ServerTlsMaterial, NetError> {
    let cert_chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| NetError::InvalidPem(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| NetError::InvalidPem(e.to_string()))?;
    if cert_chain.is_empty() {
        return Err(NetError::InvalidPem(
            "certificate PEM file contained no certificates".into(),
        ));
    }

    let private_key =
        PrivateKeyDer::from_pem_file(key_path).map_err(|e| NetError::InvalidPem(e.to_string()))?;

    let fingerprint = fingerprint_of_cert(&cert_chain[0]);

    Ok(ServerTlsMaterial {
        cert_chain,
        private_key,
        fingerprint,
    })
}

#[cfg(unix)]
fn write_private_key_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)
}

#[cfg(not(unix))]
fn write_private_key_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    fs::write(path, contents)
}

/// Controls how a client validates the server's TLS certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsTrustMode {
    /// Trust On First Use (TOFU): exact SHA-256 match against the pinned leaf certificate.
    Pinned(CertFingerprint),
    /// Standard WebPKI validation against Mozilla root CAs (for CA-signed domains).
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
