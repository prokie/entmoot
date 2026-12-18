//! BLAKE3 content hashes naming the blobs (uploaded files) a server stores.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// A blob's BLAKE3 hash. On the wire and on disk it is 64 lowercase hex characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobHash([u8; 32]);

/// A string that is not 64 lowercase hex characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("blob hashes are 64 lowercase hex characters")]
pub struct InvalidBlobHash;

impl BlobHash {
    /// Wraps the 32 bytes of a BLAKE3 hash.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw hash bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses exactly 64 lowercase hex characters. Anything else is refused, which keeps the
    /// hash safe to use as a file name.
    pub fn parse(s: &str) -> Result<Self, InvalidBlobHash> {
        let digits = s.as_bytes();
        if digits.len() != 64 {
            return Err(InvalidBlobHash);
        }
        let mut bytes = [0u8; 32];
        let (pairs, _) = digits.as_chunks::<2>();
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (hex_value(*high)? << 4) | hex_value(*low)?;
        }
        Ok(Self(bytes))
    }

    /// The first two hex characters, naming the directory the blob is stored in.
    pub fn shard(&self) -> String {
        format!("{:02x}", self.0[0])
    }
}

fn hex_value(digit: u8) -> Result<u8, InvalidBlobHash> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        _ => Err(InvalidBlobHash),
    }
}

impl AsRef<[u8]> for BlobHash {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<[u8; 32]> for BlobHash {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl From<BlobHash> for [u8; 32] {
    fn from(hash: BlobHash) -> Self {
        hash.0
    }
}

impl FromStr for BlobHash {
    type Err = InvalidBlobHash;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Display for BlobHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BlobHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlobHash({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_round_trip_through_lowercase_hex() {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37);
        }
        let hash = BlobHash::from_bytes(bytes);
        let hex = hash.to_string();
        assert_eq!(hex.len(), 64);
        assert_eq!(hex, hex.to_lowercase());
        assert_eq!(BlobHash::parse(&hex), Ok(hash));
        assert_eq!(hash.shard(), &hex[..2]);
    }

    #[test]
    fn anything_but_64_lowercase_hex_characters_is_refused() {
        let valid = "ab".repeat(32);
        assert!(BlobHash::parse(&valid).is_ok());
        for bad in [
            String::new(),
            "ab".repeat(31),
            "ab".repeat(33),
            "AB".repeat(32),
            format!("../{}", &valid[3..]),
            format!("{}/x", &valid[..62]),
            format!("{}zz", &valid[..62]),
        ] {
            assert_eq!(BlobHash::parse(&bad), Err(InvalidBlobHash), "{bad:?}");
        }
    }
}
