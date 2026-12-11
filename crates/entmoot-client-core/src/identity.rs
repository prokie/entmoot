//! Ed25519 client identity generation, persistence, and challenge signing.

use std::fs;
use std::path::Path;

use ed25519_dalek::pkcs8::spki::der::pem::LineEnding;
use ed25519_dalek::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use ed25519_dalek::{Signer, SigningKey};
use entmoot_proto::auth::{AUTH_NONCE_LEN, build_auth_signing_payload};
use entmoot_proto::invite::CertFingerprint;
use rand::Rng;
use thiserror::Error;

/// Errors returned while loading, generating, or persisting an Ed25519 identity.
#[derive(Debug, Error)]
pub enum IdentityError {
    /// Underlying filesystem error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// PKCS#8 PEM encoding or decoding failed.
    #[error("PKCS#8 key encoding error: {0}")]
    Pkcs8(String),
}

/// Passwordless Ed25519 client identity shared across self-hosted Entmoot servers.
#[derive(Clone)]
pub struct ClientIdentity {
    signing_key: SigningKey,
}

impl std::fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("public_key_len", &32usize)
            .finish()
    }
}

impl ClientIdentity {
    /// Generates a fresh cryptographically random Ed25519 identity.
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        rand::rng().fill_bytes(&mut seed);
        Self {
            signing_key: SigningKey::from_bytes(&seed),
        }
    }

    /// Loads an Ed25519 identity from a PKCS#8 PEM file, or generates and saves one if absent.
    pub fn load_or_generate(path: &Path) -> Result<Self, IdentityError> {
        if path.exists() {
            let pem = fs::read_to_string(path)?;
            let signing_key = SigningKey::from_pkcs8_pem(&pem)
                .map_err(|e| IdentityError::Pkcs8(e.to_string()))?;
            return Ok(Self { signing_key });
        }

        let identity = Self::generate();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let pem = identity
            .signing_key
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|e| IdentityError::Pkcs8(e.to_string()))?;
        write_secret_file(path, pem.as_bytes())?;
        Ok(identity)
    }

    /// Returns the raw 32-byte Ed25519 public verifying key.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// Signs a server authentication challenge bound to the server's TLS certificate fingerprint.
    pub fn sign_auth_challenge(
        &self,
        nonce: &[u8; AUTH_NONCE_LEN],
        server_fingerprint: &CertFingerprint,
    ) -> [u8; 64] {
        let payload = build_auth_signing_payload(nonce, server_fingerprint);
        self.signing_key.sign(&payload).to_bytes()
    }
}

#[cfg(unix)]
fn write_secret_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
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
fn write_secret_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    fs::write(path, contents)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn identity_persists_and_reloads_identical_pubkey() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("identity.pem");

        let id1 = ClientIdentity::load_or_generate(&path).unwrap();
        let id2 = ClientIdentity::load_or_generate(&path).unwrap();
        assert_eq!(id1.public_key_bytes(), id2.public_key_bytes());
    }
}
