pub mod framing;
pub mod tls;
pub mod transport;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS configuration error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("QUIC TLS error: {0}")]
    QuicTls(#[from] quinn::crypto::rustls::NoInitialCipherSuite),
    #[error("certificate generation error: {0}")]
    CertGen(#[from] rcgen::Error),
    #[error("invalid PEM certificate or private key: {0}")]
    InvalidPem(String),
    /// Only one file of a TLS certificate and key pair exists. A new pair is not generated in
    /// its place, because that would change the fingerprint clients have pinned.
    #[error(
        "TLS file {} exists but {} is missing: restore it, or remove both files to generate a \
         new self-signed pair (clients then need new invites)",
        present.display(),
        missing.display()
    )]
    IncompleteTlsPair {
        /// The file that exists.
        present: std::path::PathBuf,
        /// The file that is missing.
        missing: std::path::PathBuf,
    },
}
