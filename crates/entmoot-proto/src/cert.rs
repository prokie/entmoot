//! TLS leaf certificate SHA-256 fingerprints used for TOFU pinning.

use std::fmt::{self, Write as _};
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
#[cfg(feature = "serde")]
use serde::de::{self, Unexpected, Visitor};
#[cfg(feature = "serde")]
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
    const BASE64_URL_LEN: usize = 43;

    /// Wraps a raw 32-byte SHA-256 certificate fingerprint.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Returns the raw 32-byte SHA-256 fingerprint.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn encode_base64_url(&self) -> [u8; Self::BASE64_URL_LEN] {
        let mut buf = [0u8; Self::BASE64_URL_LEN];
        let written = URL_SAFE_NO_PAD
            .encode_slice(self.0, &mut buf)
            .expect("43 bytes holds 32 bytes in unpadded base64");
        debug_assert_eq!(written, Self::BASE64_URL_LEN);
        buf
    }

    /// URL-safe base64 (no padding) representation used in `entmoot://` invite URIs.
    pub fn to_base64_url(&self) -> String {
        let buf = self.encode_base64_url();
        String::from_utf8(buf.to_vec()).expect("base64 output is valid ASCII/UTF-8")
    }

    /// Parses a URL-safe base64 (no padding) SHA-256 fingerprint.
    ///
    /// ```
    /// use entmoot_proto::cert::CertFingerprint;
    ///
    /// let fp = CertFingerprint::from_bytes([7u8; 32]);
    /// let encoded = fp.to_base64_url();
    /// assert_eq!(CertFingerprint::from_base64_url(&encoded)?, fp);
    /// # Ok::<(), entmoot_proto::cert::InvalidCertFingerprint>(())
    /// ```
    pub fn from_base64_url(s: &str) -> Result<Self, InvalidCertFingerprint> {
        if s.len() != Self::BASE64_URL_LEN {
            return Err(InvalidCertFingerprint);
        }
        let mut raw = [0u8; Self::LEN + 1];
        let decoded_len = URL_SAFE_NO_PAD
            .decode_slice(s, &mut raw)
            .map_err(|_| InvalidCertFingerprint)?;
        let bytes: [u8; Self::LEN] = raw[..decoded_len]
            .try_into()
            .map_err(|_| InvalidCertFingerprint)?;
        Ok(Self(bytes))
    }

    /// Colon-separated uppercase hex format for human display / terminal verification.
    pub fn to_colon_hex(&self) -> String {
        let mut out = String::with_capacity(Self::LEN * 3 - 1);
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(':');
            }
            let _ = write!(out, "{b:02X}");
        }
        out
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
        let buf = self.encode_base64_url();
        let s = std::str::from_utf8(&buf).map_err(|_| fmt::Error)?;
        f.write_str(s)
    }
}

impl fmt::Debug for CertFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buf = self.encode_base64_url();
        let s = std::str::from_utf8(&buf).map_err(|_| fmt::Error)?;
        write!(f, "CertFingerprint({s})")
    }
}

#[cfg(feature = "serde")]
impl Serialize for CertFingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let buf = self.encode_base64_url();
        let s = std::str::from_utf8(&buf)
            .map_err(|_| serde::ser::Error::custom("invalid base64 output"))?;
        serializer.serialize_str(s)
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for CertFingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(FingerprintVisitor)
    }
}

#[cfg(feature = "serde")]
struct FingerprintVisitor;

#[cfg(feature = "serde")]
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

    #[cfg(feature = "serde")]
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Saved {
        fingerprint: CertFingerprint,
    }

    #[cfg(feature = "serde")]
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

    #[test]
    fn formats_colon_hex_display_debug_and_parses_str() {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        let fp = CertFingerprint::from_bytes(bytes);

        let colon = fp.to_colon_hex();
        assert_eq!(colon.len(), 32 * 3 - 1);
        assert!(colon.starts_with("00:01:02:03"));
        assert!(colon.ends_with("1D:1E:1F"));

        let b64 = fp.to_base64_url();
        assert_eq!(fp.to_string(), b64);
        assert_eq!(format!("{fp:?}"), format!("CertFingerprint({b64})"));
        assert_eq!(b64.parse::<CertFingerprint>(), Ok(fp));

        assert_eq!(
            CertFingerprint::from_base64_url(&"A".repeat(42)),
            Err(InvalidCertFingerprint)
        );
        assert_eq!(
            CertFingerprint::from_base64_url(&"A".repeat(44)),
            Err(InvalidCertFingerprint)
        );
        assert_eq!(
            CertFingerprint::from_base64_url(&"A".repeat(4096)),
            Err(InvalidCertFingerprint)
        );
    }
}
