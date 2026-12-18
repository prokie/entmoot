//! TLS leaf certificate SHA-256 fingerprints used for TOFU pinning.

use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::{self, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// A string that is not a valid URL-safe base64 SHA-256 certificate fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid TLS certificate fingerprint")]
pub struct InvalidCertFingerprint;

/// SHA-256 fingerprint of a server's DER-encoded leaf TLS certificate (used for TOFU pinning).
///
/// Serializes and deserializes as a URL-safe base64 string.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CertFingerprint([u8; 32]);

impl CertFingerprint {
    /// Length of a SHA-256 certificate fingerprint in bytes.
    pub const LEN: usize = 32;

    /// Wraps a raw 32-byte SHA-256 certificate fingerprint.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 32-byte SHA-256 fingerprint.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// URL-safe base64 (no padding) representation used in `entmoot://` invite URIs.
    pub fn to_base64_url(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    /// Parses a URL-safe base64 (no padding) SHA-256 fingerprint.
    pub fn from_base64_url(s: &str) -> Result<Self, InvalidCertFingerprint> {
        let raw = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| InvalidCertFingerprint)?;
        let bytes: [u8; 32] = raw.try_into().map_err(|_| InvalidCertFingerprint)?;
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

impl AsRef<[u8]> for CertFingerprint {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<[u8; 32]> for CertFingerprint {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl From<CertFingerprint> for [u8; 32] {
    fn from(fp: CertFingerprint) -> Self {
        fp.0
    }
}

impl FromStr for CertFingerprint {
    type Err = InvalidCertFingerprint;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_base64_url(s)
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

impl Serialize for CertFingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_base64_url())
    }
}

impl<'de> Deserialize<'de> for CertFingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(FingerprintVisitor)
    }
}

struct FingerprintVisitor;

impl<'de> Visitor<'de> for FingerprintVisitor {
    type Value = CertFingerprint;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a URL-safe base64 SHA-256 fingerprint")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        CertFingerprint::from_base64_url(v).map_err(|_| E::invalid_value(Unexpected::Str(v), &self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Saved {
        fingerprint: CertFingerprint,
    }

    #[test]
    fn serializes_and_deserializes_as_base64_url() {
        let saved = Saved {
            fingerprint: CertFingerprint::from_bytes([7u8; 32]),
        };
        let rendered = toml::to_string(&saved).unwrap();
        assert_eq!(
            rendered.trim(),
            format!("fingerprint = \"{}\"", saved.fingerprint.to_base64_url())
        );
        assert_eq!(toml::from_str::<Saved>(&rendered).unwrap(), saved);

        let legacy = format!("fingerprint = {:?}", [7u8; 32]);
        assert!(toml::from_str::<Saved>(&legacy).is_err());
    }
}
