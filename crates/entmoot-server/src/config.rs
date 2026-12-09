use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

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
