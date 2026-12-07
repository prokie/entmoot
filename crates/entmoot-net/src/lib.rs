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
}
