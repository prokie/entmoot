use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::DEFAULT_PORT;
use crate::cert::{CertFingerprint, InvalidCertFingerprint};

/// Self-hosted Entmoot connection & invite URI:
/// `entmoot://<host>[:<port>][#fp=<base64url>&invite=<code>]`
///
/// The TLS fingerprint and invite token live in the URL fragment (`#...`) so they are
/// never leaked to HTTP proxies or referrer headers if pasted into chat/web links.
///
/// ```
/// use entmoot_proto::invite::InviteUri;
///
/// let uri: InviteUri = "entmoot://chat.example.com:5500#invite=welcome".parse()?;
/// assert_eq!(uri.host(), "chat.example.com");
/// assert_eq!(uri.port(), 5500);
/// assert_eq!(uri.invite_code(), Some("welcome"));
/// # Ok::<(), entmoot_proto::invite::InviteUriError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(try_from = "RawInviteUri"))]
pub struct InviteUri {
    host: String,
    port: u16,
    fingerprint: Option<CertFingerprint>,
    invite_code: Option<String>,
}

#[cfg(feature = "serde")]
#[derive(Deserialize)]
struct RawInviteUri {
    host: String,
    port: u16,
    fingerprint: Option<CertFingerprint>,
    invite_code: Option<String>,
}

#[cfg(feature = "serde")]
impl TryFrom<RawInviteUri> for InviteUri {
    type Error = InviteUriError;

    fn try_from(raw: RawInviteUri) -> Result<Self, Self::Error> {
        Self::try_new(raw.host, raw.port, raw.fingerprint, raw.invite_code)
    }
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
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

impl From<InvalidCertFingerprint> for InviteUriError {
    fn from(_: InvalidCertFingerprint) -> Self {
        Self::InvalidFingerprint
    }
}

fn normalize_and_validate_host(host: impl Into<String>) -> Result<String, InviteUriError> {
    let host = host.into();
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if inner.is_empty() {
            return Err(InviteUriError::MissingHost);
        }
        let addr = inner
            .parse::<Ipv6Addr>()
            .map_err(|_| InviteUriError::Parse(format!("invalid IPv6 host '{inner}'")))?;
        return Ok(addr.to_string());
    }
    if host.is_empty() {
        return Err(InviteUriError::MissingHost);
    }
    if host.contains(':') {
        let addr = host
            .parse::<Ipv6Addr>()
            .map_err(|_| InviteUriError::Parse(format!("invalid IPv6 host '{host}'")))?;
        return Ok(addr.to_string());
    }
    if host.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '?' | '#' | '[' | ']' | '%')
    }) {
        return Err(InviteUriError::Parse(format!("invalid host '{host}'")));
    }
    Ok(host)
}

impl InviteUri {
    /// Builds and validates an invite URI, normalized the way [`FromStr`] would parse its
    /// [`Display`](fmt::Display) output: brackets around an IPv6 host are stripped and an
    /// empty invite code becomes `None`.
    pub fn try_new(
        host: impl Into<String>,
        port: u16,
        fingerprint: Option<CertFingerprint>,
        invite_code: Option<String>,
    ) -> Result<Self, InviteUriError> {
        let host = normalize_and_validate_host(host)?;
        if port == 0 {
            return Err(InviteUriError::InvalidPort);
        }
        Ok(Self {
            host,
            port,
            fingerprint,
            invite_code: invite_code.filter(|code| !code.is_empty()),
        })
    }

    /// Server hostname or unbracketed IP literal.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// QUIC UDP port (`1..=65535`).
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Pinned SHA-256 leaf TLS fingerprint, or `None` for WebPKI trust.
    pub const fn fingerprint(&self) -> Option<CertFingerprint> {
        self.fingerprint
    }

    /// Optional invite redemption code.
    pub fn invite_code(&self) -> Option<&str> {
        self.invite_code.as_deref()
    }

    /// Returns `host:port` formatted properly for both IPv4/hostnames and IPv6 literals.
    pub fn socket_host_port(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl fmt::Display for InviteUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "entmoot://[{}]", self.host)?;
        } else {
            write!(f, "entmoot://{}", self.host)?;
        }
        if self.port != DEFAULT_PORT {
            write!(f, ":{}", self.port)?;
        }

        let mut wrote_frag = false;
        if let Some(fp) = &self.fingerprint {
            write!(f, "#fp={fp}")?;
            wrote_frag = true;
        }
        if let Some(code) = &self.invite_code {
            f.write_str(if wrote_frag { "&invite=" } else { "#invite=" })?;
            write_percent_encoded(f, code)?;
        }
        Ok(())
    }
}

impl FromStr for InviteUri {
    type Err = InviteUriError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let (scheme, after_colon) = trimmed
            .split_once(':')
            .ok_or_else(|| InviteUriError::Parse("missing URI scheme".into()))?;
        if !scheme.eq_ignore_ascii_case("entmoot") {
            return Err(InviteUriError::InvalidScheme);
        }

        let rest = after_colon
            .strip_prefix("//")
            .ok_or(InviteUriError::MissingHost)?;
        let (before_frag, fragment) = match rest.split_once('#') {
            Some((before, frag)) => (before, Some(frag)),
            None => (rest, None),
        };
        if before_frag.contains('?') {
            return Err(InviteUriError::UnexpectedComponent("query"));
        }
        let (authority, path) = match before_frag.split_once('/') {
            Some((auth, p)) => (auth, Some(p)),
            None => (before_frag, None),
        };
        if matches!(path, Some(p) if !p.is_empty()) {
            return Err(InviteUriError::UnexpectedComponent("path"));
        }
        if authority.contains('@') {
            return Err(InviteUriError::UnexpectedComponent("userinfo"));
        }

        let (host, port) = parse_authority(authority)?;

        let mut fingerprint = None;
        let mut invite_code = None;

        if let Some(fragment) = fragment
            && !fragment.is_empty()
        {
            for pair in fragment.split('&') {
                if pair.is_empty() {
                    continue;
                }
                let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
                let key = percent_decode(raw_k)?;
                let val = percent_decode(raw_v)?;
                match key.as_str() {
                    "fp" => {
                        if fingerprint.is_some() {
                            return Err(InviteUriError::DuplicateParam("fp"));
                        }
                        fingerprint = Some(CertFingerprint::from_base64_url(&val)?);
                    }
                    "invite" => {
                        if invite_code.is_some() {
                            return Err(InviteUriError::DuplicateParam("invite"));
                        }
                        if val.is_empty() {
                            return Err(InviteUriError::EmptyInviteCode);
                        }
                        invite_code = Some(val);
                    }
                    _ => return Err(InviteUriError::UnknownParam(key)),
                }
            }
        }

        Self::try_new(host, port, fingerprint, invite_code)
    }
}

fn parse_authority(authority: &str) -> Result<(String, u16), InviteUriError> {
    if authority.is_empty() {
        return Err(InviteUriError::MissingHost);
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let (ipv6_str, after_close) = after_open
            .split_once(']')
            .ok_or_else(|| InviteUriError::Parse("unclosed IPv6 bracket".into()))?;
        if ipv6_str.is_empty() {
            return Err(InviteUriError::MissingHost);
        }
        let addr = ipv6_str
            .parse::<Ipv6Addr>()
            .map_err(|_| InviteUriError::Parse(format!("invalid IPv6 host '{ipv6_str}'")))?;
        let port =
            match after_close {
                "" => DEFAULT_PORT,
                rest => parse_port(rest.strip_prefix(':').ok_or_else(|| {
                    InviteUriError::Parse("unexpected text after IPv6 host".into())
                })?)?,
            };
        return Ok((addr.to_string(), port));
    }
    if authority.contains('[') || authority.contains(']') {
        return Err(InviteUriError::Parse("unexpected bracket in host".into()));
    }
    match authority.split_once(':') {
        Some((host, port_str)) => {
            if port_str.contains(':') {
                return Err(InviteUriError::Parse(
                    "IPv6 literal host must be enclosed in brackets".into(),
                ));
            }
            if host.is_empty() {
                return Err(InviteUriError::MissingHost);
            }
            Ok((host.to_string(), parse_port(port_str)?))
        }
        None => Ok((authority.to_string(), DEFAULT_PORT)),
    }
}

fn parse_port(port_str: &str) -> Result<u16, InviteUriError> {
    if port_str.is_empty() {
        return Err(InviteUriError::Parse("empty port".into()));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| InviteUriError::Parse(format!("invalid port '{port_str}'")))?;
    if port == 0 {
        return Err(InviteUriError::InvalidPort);
    }
    Ok(port)
}

fn write_percent_encoded(f: &mut fmt::Formatter<'_>, input: &str) -> fmt::Result {
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            write!(f, "{}", byte as char)?;
        } else {
            write!(f, "%{byte:02X}")?;
        }
    }
    Ok(())
}

fn percent_decode(input: &str) -> Result<String, InviteUriError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' => {
                let hi = *bytes
                    .get(i + 1)
                    .ok_or_else(|| InviteUriError::Parse("truncated percent-encoding".into()))?;
                let lo = *bytes
                    .get(i + 2)
                    .ok_or_else(|| InviteUriError::Parse("truncated percent-encoding".into()))?;
                let val = (hex_nibble(hi)? << 4) | hex_nibble(lo)?;
                out.push(val);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| InviteUriError::Parse("invalid UTF-8 in fragment".into()))
}

fn hex_nibble(b: u8) -> Result<u8, InviteUriError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(InviteUriError::Parse("invalid hex escape".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_full_invite_uri() {
        let fp = CertFingerprint::from_bytes([7u8; 32]);
        let uri = InviteUri::try_new(
            "home.example.com",
            4433,
            Some(fp),
            Some("inv_abc123".to_string()),
        )
        .unwrap();
        let serialized = uri.to_string();
        assert!(serialized.starts_with("entmoot://home.example.com#fp="));
        assert!(serialized.ends_with("&invite=inv_abc123"));

        let parsed: InviteUri = serialized.parse().unwrap();
        assert_eq!(parsed, uri);
    }

    #[test]
    fn roundtrip_ipv6_and_custom_port() {
        let fp = CertFingerprint::from_bytes([42u8; 32]);
        let uri = InviteUri::try_new("::1", 5500, Some(fp), None).unwrap();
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
        let uri =
            InviteUri::try_new("example.com", 4433, None, Some("a&b=c+d %#".to_string())).unwrap();
        let parsed: InviteUri = uri.to_string().parse().unwrap();
        assert_eq!(parsed, uri);
    }

    #[test]
    fn try_new_normalizes_and_validates() {
        let uri = InviteUri::try_new("[::1]", 4433, None, Some(String::new())).unwrap();
        assert_eq!(uri.host(), "::1");
        assert_eq!(uri.invite_code(), None);
        let parsed: InviteUri = uri.to_string().parse().unwrap();
        assert_eq!(parsed, uri);

        assert_eq!(
            InviteUri::try_new("", 4433, None, None),
            Err(InviteUriError::MissingHost)
        );
        assert_eq!(
            InviteUri::try_new("example.com", 0, None, None),
            Err(InviteUriError::InvalidPort)
        );
        assert!(InviteUri::try_new("user@evil.com", 4433, None, None).is_err());
        assert!(InviteUri::try_new("evil.com/path", 4433, None, None).is_err());
        assert!(InviteUri::try_new("[not-ipv6]", 4433, None, None).is_err());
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

    #[test]
    fn parses_case_insensitive_scheme_canonical_ipv6_and_legacy_plus_escapes() {
        let uri: InviteUri = "ENTMOOT://[::0:1]:5500#invite=hello+world%21"
            .parse()
            .unwrap();
        assert_eq!(uri.host(), "::1");
        assert_eq!(uri.port(), 5500);
        assert_eq!(uri.invite_code(), Some("hello world!"));
    }

    #[test]
    fn rejects_malformed_authority_ports_and_escapes() {
        for bad in [
            "entmoot",
            "entmoot://[::1",
            "entmoot://[::1]extra",
            "entmoot://[not-ipv6]",
            "entmoot://example.com:",
            "entmoot://example.com:abc",
            "entmoot://example.com:70000",
            "entmoot://::1:4433",
            "entmoot://example.com#invite=%",
            "entmoot://example.com#invite=%ZZ",
        ] {
            assert!(
                matches!(bad.parse::<InviteUri>(), Err(InviteUriError::Parse(_))),
                "{bad}"
            );
        }
        assert_eq!(
            "entmoot://[]".parse::<InviteUri>(),
            Err(InviteUriError::MissingHost)
        );
    }
}
