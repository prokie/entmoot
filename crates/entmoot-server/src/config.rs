use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use entmoot_net::NetError;
use entmoot_net::tls::{ServerTlsMaterial, load_or_generate_self_signed, load_pem_tls};
use entmoot_proto::DEFAULT_PORT;
use serde::{Deserialize, Serialize};

use crate::blobs::BlobLimits;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub server_name: String,
    pub bind_addr: SocketAddr,
    pub public_host: String,
    pub data_dir: PathBuf,
    /// Upload bandwidth the server may use, in Mbps (`0` = unlimited). Voice always goes out;
    /// video gets what is left, file downloads what video leaves over, and new viewers are
    /// refused once watched streams would need more.
    pub max_egress_mbps: u32,
    pub tls_cert_path: Option<PathBuf>,
    pub tls_key_path: Option<PathBuf>,
    pub extra_tls_sans: Vec<String>,
    /// Maximum duration (in milliseconds) allowed for a new QUIC connection to complete
    /// the Ed25519 authentication handshake before being closed (default: 10 000 ms).
    pub auth_timeout_ms: u64,
    /// Largest file members can upload, in MiB.
    pub max_file_size_mb: u64,
    /// Disk space all uploaded files together may use, in GiB.
    pub blob_quota_gb: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            server_name: "Entmoot".to_string(),
            bind_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            public_host: "127.0.0.1".to_string(),
            data_dir: PathBuf::from("./data"),
            max_egress_mbps: 900,
            tls_cert_path: None,
            tls_key_path: None,
            extra_tls_sans: Vec::new(),
            auth_timeout_ms: 10_000,
            max_file_size_mb: 1024,
            blob_quota_gb: 20,
        }
    }
}

impl ServerConfig {
    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("entmoot.db")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.data_dir.join("blobs")
    }

    /// Upload size limit and total disk quota of the blob store, in bytes.
    pub fn blob_limits(&self) -> BlobLimits {
        BlobLimits {
            max_file_bytes: self.max_file_size_mb.saturating_mul(1 << 20),
            quota_bytes: self.blob_quota_gb.saturating_mul(1 << 30),
        }
    }

    pub fn cert_path(&self) -> PathBuf {
        self.tls_cert_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("tls").join("cert.pem"))
    }

    pub fn key_path(&self) -> PathBuf {
        self.tls_key_path
            .clone()
            .unwrap_or_else(|| self.data_dir.join("tls").join("key.pem"))
    }

    /// Loads the server's TLS certificate and key.
    ///
    /// When `tls_cert_path` or `tls_key_path` is set, both files are only loaded: a missing or
    /// broken file is an error, never replaced by a generated one. Otherwise the self-signed pair
    /// in `data_dir/tls/` is loaded, or generated on first start with `public_host` and
    /// `extra_tls_sans` as its names.
    pub fn load_tls(&self) -> Result<ServerTlsMaterial, NetError> {
        if self.tls_cert_path.is_some() || self.tls_key_path.is_some() {
            return load_pem_tls(&self.cert_path(), &self.key_path());
        }
        let mut sans = self.extra_tls_sans.clone();
        if !sans.contains(&self.public_host) {
            sans.push(self.public_host.clone());
        }
        load_or_generate_self_signed(&self.cert_path(), &self.key_path(), &sans)
    }

    pub fn load_or_create(path: &Path) -> anyhow::Result<Self> {
        if path.exists() {
            let raw = fs::read_to_string(path)?;
            let cfg: Self = toml::from_str(&raw)?;
            return Ok(cfg);
        }

        let cfg = Self::default();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let rendered = toml::to_string_pretty(&cfg)?;
        fs::write(path, rendered)?;
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn generates_self_signed_pair_in_data_dir() {
        let dir = tempdir().unwrap();
        let config = ServerConfig {
            data_dir: dir.path().to_path_buf(),
            ..ServerConfig::default()
        };

        let generated = config.load_tls().unwrap();
        assert!(dir.path().join("tls").join("cert.pem").exists());
        assert_eq!(
            config.load_tls().unwrap().fingerprint,
            generated.fingerprint
        );
    }

    #[test]
    fn configured_paths_are_never_generated() {
        let dir = tempdir().unwrap();
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        let config = ServerConfig {
            data_dir: dir.path().to_path_buf(),
            tls_cert_path: Some(cert_path.clone()),
            tls_key_path: Some(key_path.clone()),
            ..ServerConfig::default()
        };

        let err = config.load_tls().unwrap_err();
        assert!(err.to_string().contains("cert.pem"), "{err}");
        assert!(
            !cert_path.exists() && !key_path.exists(),
            "nothing generated"
        );
    }
}
