//! Ed25519 client identity generation, persistence, and challenge signing.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
        match fs::read_to_string(path) {
            Ok(pem) => return Self::from_pem(&pem),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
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

        match write_secret_file_exclusively(path, pem.as_bytes()) {
            Ok(()) => Ok(identity),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Another process created the identity first; load it so both share one key.
                let existing_pem = fs::read_to_string(path)?;
                Self::from_pem(&existing_pem)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn from_pem(pem: &str) -> Result<Self, IdentityError> {
        let signing_key =
            SigningKey::from_pkcs8_pem(pem).map_err(|e| IdentityError::Pkcs8(e.to_string()))?;
        Ok(Self { signing_key })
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

fn create_secret_file_new(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

fn temp_secret_path(path: &Path) -> PathBuf {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "identity.pem".into());
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// Writes `contents` to a synced temp file and links it to `path` without overwriting an existing
/// identity. Returns `AlreadyExists` if another process created `path` first.
fn write_secret_file_exclusively(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temp = temp_secret_path(path);
    if let Err(e) = create_secret_file_new(&temp, contents) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    let link_res = fs::hard_link(&temp, path);
    let _ = fs::remove_file(&temp);
    match link_res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            // Fall back for filesystems without hard-link support.
            if let Err(e) = create_secret_file_new(path, contents) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    let _ = fs::remove_file(path);
                }
                return Err(e);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};
    use std::thread;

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

    #[test]
    fn concurrent_load_or_generate_converges_on_one_key() {
        let dir = tempdir().unwrap();
        let path = Arc::new(dir.path().join("identity.pem"));
        let barrier = Arc::new(Barrier::new(8));

        let keys: Vec<[u8; 32]> = (0..8)
            .map(|_| {
                let path = Arc::clone(&path);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    ClientIdentity::load_or_generate(&path)
                        .unwrap()
                        .public_key_bytes()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();

        for key in &keys[1..] {
            assert_eq!(key, &keys[0]);
        }

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("identity.pem")]);
    }
}
