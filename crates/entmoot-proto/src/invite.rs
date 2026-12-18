use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::de::{self, IgnoredAny, SeqAccess, Unexpected, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use url::Url;

use crate::DEFAULT_PORT;

/// SHA-256 fingerprint of a server's DER-encoded leaf TLS certificate (used for TOFU pinning).
///
/// Serializes as a URL-safe base64 string. Deserializing also accepts the array of 32
/// integers that earlier releases wrote to `config.toml`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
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

impl Serialize for CertFingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_base64_url())
    }
}

impl<'de> Deserialize<'de> for CertFingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(FingerprintVisitor)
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

    /// Legacy format: an array of 32 integers.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut bytes = [0u8; CertFingerprint::LEN];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = seq
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(i, &self))?;
        }
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(de::Error::invalid_length(CertFingerprint::LEN + 1, &self));
        }
        Ok(CertFingerprint(bytes))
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
    #[error("URI port must be 1..=65535")]
    InvalidPort,
    #[error("invalid TLS certificate fingerprint")]
    InvalidFingerprint,
    #[error("invite code cannot be empty")]
    EmptyInviteCode,
    /// The URI has a userinfo, path or query, which could disguise the real host.
    #[error("URI must not contain a {0}")]
    UnexpectedComponent(&'static str),
    #[error("URI fragment repeats the '{0}' parameter")]
    DuplicateParam(&'static str),
    #[error("URI fragment has unknown parameter '{0}'")]
    UnknownParam(String),
}

/// Strips the brackets around an IPv6 literal host, if present.
fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

impl InviteUri {
    /// Builds an invite URI, normalized the way [`FromStr`] would parse its
    /// [`Display`](fmt::Display) output: brackets around an IPv6 host are stripped and an
    /// empty invite code becomes `None`.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        fingerprint: Option<CertFingerprint>,
        invite_code: Option<String>,
    ) -> Self {
        Self {
            host: strip_ipv6_brackets(&host.into()).to_string(),
            port,
            fingerprint,
            invite_code: invite_code.filter(|code| !code.is_empty()),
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

        let mut fragment = url::form_urlencoded::Serializer::new(String::new());
        if let Some(fp) = &self.fingerprint {
            fragment.append_pair("fp", &fp.to_base64_url());
        }
        if let Some(code) = &self.invite_code {
            fragment.append_pair("invite", code);
        }
        let fragment = fragment.finish();
        if !fragment.is_empty() {
            write!(f, "#{fragment}")?;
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

        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(InviteUriError::UnexpectedComponent("userinfo"));
        }
        if !matches!(parsed.path(), "" | "/") {
            return Err(InviteUriError::UnexpectedComponent("path"));
        }
        if parsed.query().is_some() {
            return Err(InviteUriError::UnexpectedComponent("query"));
        }

        let host_raw = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or(InviteUriError::MissingHost)?;
        // Strip brackets around IPv6 hosts so callers get the canonical address string.
        let host = strip_ipv6_brackets(host_raw).to_string();

        let port = parsed.port().unwrap_or(DEFAULT_PORT);
        if port == 0 {
            return Err(InviteUriError::InvalidPort);
        }

        let mut fingerprint = None;
        let mut invite_code = None;

        if let Some(fragment) = parsed.fragment() {
            for (k, v) in url::form_urlencoded::parse(fragment.as_bytes()) {
                match k.as_ref() {
                    "fp" => {
                        if fingerprint.is_some() {
                            return Err(InviteUriError::DuplicateParam("fp"));
                        }
                        fingerprint = Some(CertFingerprint::from_base64_url(&v)?);
                    }
                    "invite" => {
                        if invite_code.is_some() {
                            return Err(InviteUriError::DuplicateParam("invite"));
                        }
                        if v.is_empty() {
                            return Err(InviteUriError::EmptyInviteCode);
                        }
                        invite_code = Some(v.into_owned());
                    }
                    other => return Err(InviteUriError::UnknownParam(other.to_owned())),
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

    #[test]
    fn rejects_empty_host_and_port_zero() {
        for input in ["entmoot://", "entmoot:///", "entmoot://#invite=abc"] {
            assert_eq!(
                input.parse::<InviteUri>(),
                Err(InviteUriError::MissingHost),
                "{input}"
            );
        }
        assert_eq!(
            "entmoot://example.com:0".parse::<InviteUri>(),
            Err(InviteUriError::InvalidPort)
        );
    }

    #[test]
    fn invite_code_with_reserved_characters_roundtrips() {
        let uri = InviteUri::new("example.com", 4433, None, Some("a&b=c+d %#".to_string()));
        let parsed: InviteUri = uri.to_string().parse().unwrap();
        assert_eq!(parsed, uri);
    }

    #[test]
    fn new_normalizes_like_from_str() {
        let uri = InviteUri::new("[::1]", 4433, None, Some(String::new()));
        assert_eq!(uri.host, "::1");
        assert_eq!(uri.invite_code, None);
        let parsed: InviteUri = uri.to_string().parse().unwrap();
        assert_eq!(parsed, uri);
    }

    #[test]
    fn rejects_userinfo_path_and_query() {
        for (input, component) in [
            ("entmoot://trusted.com@evil.com", "userinfo"),
            ("entmoot://user:pw@evil.com", "userinfo"),
            ("entmoot://example.com/path", "path"),
            ("entmoot://example.com?x=1", "query"),
        ] {
            assert_eq!(
                input.parse::<InviteUri>(),
                Err(InviteUriError::UnexpectedComponent(component)),
                "{input}"
            );
        }
        assert!("entmoot://example.com/".parse::<InviteUri>().is_ok());
    }

    #[test]
    fn rejects_duplicate_fragment_params() {
        let fp = CertFingerprint::from_bytes([1u8; 32]).to_base64_url();
        assert_eq!(
            format!("entmoot://example.com#fp={fp}&fp={fp}").parse::<InviteUri>(),
            Err(InviteUriError::DuplicateParam("fp"))
        );
        assert_eq!(
            "entmoot://example.com#invite=a&invite=b".parse::<InviteUri>(),
            Err(InviteUriError::DuplicateParam("invite"))
        );
    }

    #[test]
    fn rejects_unknown_fragment_params() {
        assert_eq!(
            "entmoot://example.com#fpp=abc".parse::<InviteUri>(),
            Err(InviteUriError::UnknownParam("fpp".to_string()))
        );
        assert_eq!(
            "entmoot://example.com#fingerprint=abc".parse::<InviteUri>(),
            Err(InviteUriError::UnknownParam("fingerprint".to_string()))
        );
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Saved {
        fingerprint: CertFingerprint,
    }

    #[test]
    fn fingerprint_serializes_as_base64_and_reads_legacy_array() {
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
        assert_eq!(toml::from_str::<Saved>(&legacy).unwrap(), saved);

        let short = format!("fingerprint = {:?}", [7u8; 31]);
        assert!(toml::from_str::<Saved>(&short).is_err());
        let long = format!("fingerprint = {:?}", [7u8; 33]);
        assert!(toml::from_str::<Saved>(&long).is_err());
    }
}
