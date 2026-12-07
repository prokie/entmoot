use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::DEFAULT_PORT;

/// SHA-256 fingerprint of a server's DER-encoded leaf TLS certificate (used for TOFU pinning).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CertFingerprint([u8; 32]);

impl CertFingerprint {
    pub const LEN: usize = 32;

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// URL-safe base64 (no padding) representation used in `entmoot://` invite URIs.
    pub fn to_base64_url(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    /// Parses a URL-safe base64 (no padding) SHA-256 fingerprint.
    pub fn from_base64_url(s: &str) -> Result<Self, InviteUriError> {
        let raw = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| InviteUriError::InvalidFingerprint)?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| InviteUriError::InvalidFingerprint)?;
        Ok(Self(bytes))
    }

    /// Colon-separated uppercase hex format for human display / terminal verification.
    pub fn to_colon_hex(&self) -> String {
        self.0
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }
}

impl fmt::Display for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_base64_url())
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CertFingerprint({})", self.to_base64_url())
    }
}

/// Self-hosted Entmoot connection & invite URI:
/// `entmoot://<host>[:<port>][#fp=<base64url>&invite=<code>]`
///
/// The TLS fingerprint and invite token live in the URL fragment (`#...`) so they are
/// never leaked to HTTP proxies or referrer headers if pasted into chat/web links.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteUri {
    pub host: String,
    pub port: u16,
    pub fingerprint: Option<CertFingerprint>,
    pub invite_code: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum InviteUriError {
    #[error("invalid URI syntax: {0}")]
    Parse(String),
    #[error("URI scheme must be 'entmoot'")]
    InvalidScheme,
    #[error("URI is missing a host")]
    MissingHost,
    #[error("invalid TLS certificate fingerprint")]
    InvalidFingerprint,
    #[error("invite code cannot be empty")]
    EmptyInviteCode,
}

impl InviteUri {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        fingerprint: Option<CertFingerprint>,
        invite_code: Option<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            fingerprint,
            invite_code,
        }
    }

    /// Returns `host:port` formatted properly for both IPv4/hostnames and IPv6 literals.
    pub fn socket_host_port(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl fmt::Display for InviteUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let host_display = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };

        write!(f, "entmoot://{host_display}")?;
        if self.port != DEFAULT_PORT {
            write!(f, ":{}", self.port)?;
        }

        let mut parts = Vec::with_capacity(2);
        if let Some(fp) = &self.fingerprint {
            parts.push(format!("fp={}", fp.to_base64_url()));
        }
        if let Some(code) = &self.invite_code {
            parts.push(format!("invite={code}"));
        }
        if !parts.is_empty() {
            write!(f, "#{}", parts.join("&"))?;
        }
        Ok(())
    }
}

impl FromStr for InviteUri {
    type Err = InviteUriError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parsed = Url::parse(s.trim()).map_err(|e| InviteUriError::Parse(e.to_string()))?;
        if parsed.scheme() != "entmoot" {
            return Err(InviteUriError::InvalidScheme);
        }

        let host_raw = parsed.host_str().ok_or(InviteUriError::MissingHost)?;
        // Strip brackets around IPv6 hosts so callers get the canonical address string.
        let host = host_raw
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host_raw)
            .to_string();

        let port = parsed.port().unwrap_or(DEFAULT_PORT);

        let mut fingerprint = None;
        let mut invite_code = None;

        if let Some(fragment) = parsed.fragment() {
            for (k, v) in url::form_urlencoded::parse(fragment.as_bytes()) {
                match k.as_ref() {
                    "fp" => {
                        fingerprint = Some(CertFingerprint::from_base64_url(&v)?);
                    }
                    "invite" => {
                        if v.is_empty() {
                            return Err(InviteUriError::EmptyInviteCode);
                        }
                        invite_code = Some(v.into_owned());
                    }
                    _ => {}
                }
            }
        }

        Ok(Self {
            host,
            port,
            fingerprint,
            invite_code,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_full_invite_uri() {
        let fp = CertFingerprint::from_bytes([7u8; 32]);
        let uri = InviteUri::new(
            "home.example.com",
            4433,
            Some(fp),
            Some("inv_abc123".to_string()),
        );
        let serialized = uri.to_string();
        assert!(serialized.starts_with("entmoot://home.example.com#fp="));
        assert!(serialized.ends_with("&invite=inv_abc123"));

        let parsed: InviteUri = serialized.parse().unwrap();
        assert_eq!(parsed, uri);
    }

    #[test]
    fn roundtrip_ipv6_and_custom_port() {
        let fp = CertFingerprint::from_bytes([42u8; 32]);
        let uri = InviteUri::new("::1", 5500, Some(fp), None);
        let s = uri.to_string();
        assert!(s.starts_with("entmoot://[::1]:5500#fp="));
        let parsed: InviteUri = s.parse().unwrap();
        assert_eq!(parsed, uri);
        assert_eq!(parsed.socket_host_port(), "[::1]:5500");
    }

    #[test]
    fn rejects_bad_scheme_and_fingerprint() {
        assert_eq!(
            "https://example.com".parse::<InviteUri>(),
            Err(InviteUriError::InvalidScheme)
        );
        assert_eq!(
            "entmoot://example.com#fp=not-valid-length".parse::<InviteUri>(),
            Err(InviteUriError::InvalidFingerprint)
        );
        assert_eq!(
            "entmoot://example.com#invite=".parse::<InviteUri>(),
            Err(InviteUriError::EmptyInviteCode)
        );
    }
}
