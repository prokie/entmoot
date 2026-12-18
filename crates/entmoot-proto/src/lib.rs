#[cfg(feature = "cert")]
pub mod auth;
pub mod blob;
#[cfg(feature = "cert")]
pub mod cert;
#[cfg(feature = "invite")]
pub mod invite;
pub mod media;

#[cfg(feature = "wire")]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/entmoot.v1.rs"));
}

/// Current wire protocol version negotiated during `ClientHello` / `ServerChallenge`.
pub const PROTOCOL_VERSION: u32 = 1;

/// ALPN protocol identifier advertised over QUIC/TLS 1.3.
pub const ALPN_PROTOCOL: &[u8] = b"entmoot/1";

/// ALPN protocol identifier for the secondary QUIC connection dedicated to video GOP streams
/// and blob transfers on the same UDP port.
pub const ALPN_BULK_PROTOCOL: &[u8] = b"entmoot-bulk/1";

/// Length in bytes of the one-time secret token binding a bulk QUIC connection to its session.
pub const BULK_ATTACH_TOKEN_LEN: usize = 32;

/// Default UDP port for Entmoot servers.
pub const DEFAULT_PORT: u16 = 4433;

/// Most characters a display name may have.
pub const MAX_DISPLAY_NAME_CHARS: usize = 32;

/// Most characters a soundboard clip name may have.
pub const MAX_SOUNDBOARD_NAME_CHARS: usize = 32;

/// Maximum duration of a soundboard audio clip in milliseconds (10 seconds).
pub const MAX_SOUNDBOARD_DURATION_MS: u32 = 10_000;

/// Maximum raw file size of a soundboard audio clip in bytes (5 MiB).
pub const MAX_SOUNDBOARD_FILE_BYTES: u64 = 5 * 1024 * 1024;

/// Maximum number of soundboard sounds stored per server.
pub const MAX_SOUNDBOARD_SOUNDS: usize = 64;

/// Most characters (Unicode scalar values) a soundboard clip's emoji may have: room for the
/// longest emoji sequences, such as a family with skin tones.
pub const MAX_SOUNDBOARD_EMOJI_CHARS: usize = 16;

/// Longest channel name, in Unicode scalar values.
pub const MAX_CHANNEL_NAME_CHARS: usize = 64;

/// AFK timeouts a voice channel may have, in seconds: a minute to a day.
pub const AFK_TIMEOUT_RANGE_SECS: std::ops::RangeInclusive<u32> = 60..=86_400;

/// Most files one chat message can attach.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

/// Longest attachment file name, in characters.
pub const MAX_FILENAME_CHARS: usize = 255;

/// Maximum permitted length of a single chat message in Unicode scalar values.
pub const MAX_MESSAGE_CHARS: usize = 8_000;

/// Maximum permitted length of a reaction emoji token in Unicode scalar values.
pub const MAX_EMOJI_CHARS: usize = 32;

/// Maximum messages returned in one `ListMessages` page.
pub const MAX_LIST_MESSAGES_LIMIT: u32 = 100;

/// Maximum permitted length of a message search query in Unicode scalar values.
pub const MAX_SEARCH_QUERY_CHARS: usize = 200;

fn has_valid_chars(s: &str, min: usize, max: usize, reject: impl Fn(char) -> bool) -> bool {
    if s.len() > max.saturating_mul(4) {
        return false;
    }
    let mut count = 0usize;
    for c in s.chars() {
        if reject(c) {
            return false;
        }
        count += 1;
        if count > max {
            return false;
        }
    }
    count >= min
}

/// Whether `name`, already trimmed, is a display name servers accept: 1 to
/// [`MAX_DISPLAY_NAME_CHARS`] non-control characters.
pub fn is_valid_display_name(name: &str) -> bool {
    has_valid_chars(name, 1, MAX_DISPLAY_NAME_CHARS, char::is_control)
}

/// Whether `name`, already trimmed, is a soundboard clip name servers accept: 1 to
/// [`MAX_SOUNDBOARD_NAME_CHARS`] non-control characters.
pub fn is_valid_soundboard_name(name: &str) -> bool {
    has_valid_chars(name, 1, MAX_SOUNDBOARD_NAME_CHARS, char::is_control)
}

/// Whether `emoji`, already trimmed, is a soundboard clip emoji servers accept: empty (none),
/// or 1 to [`MAX_SOUNDBOARD_EMOJI_CHARS`] characters with no spaces or control characters.
pub fn is_valid_soundboard_emoji(emoji: &str) -> bool {
    has_valid_chars(emoji, 0, MAX_SOUNDBOARD_EMOJI_CHARS, |c| {
        c.is_control() || c.is_whitespace()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_have_1_to_32_non_control_characters() {
        assert!(!is_valid_display_name(""));
        assert!(is_valid_display_name("Treebeard"));
        assert!(is_valid_display_name(&"é".repeat(32)));
        assert!(!is_valid_display_name(&"a".repeat(33)));
        assert!(!is_valid_display_name("Alice\nBob"));
        assert!(!is_valid_display_name("Alice\rBob"));
        assert!(!is_valid_display_name("Alice\x1b[31m"));
        assert!(!is_valid_display_name("a\0b"));
    }

    #[test]
    fn soundboard_names_reject_control_characters() {
        assert!(!is_valid_soundboard_name(""));
        assert!(is_valid_soundboard_name("Airhorn"));
        assert!(!is_valid_soundboard_name(&"a".repeat(33)));
        assert!(!is_valid_soundboard_name("Air\nhorn"));
        assert!(!is_valid_soundboard_name("Air\x1bhorn"));
    }

    #[test]
    fn soundboard_emoji_are_empty_or_short_without_spaces() {
        assert!(is_valid_soundboard_emoji(""));
        assert!(is_valid_soundboard_emoji("📢"));
        assert!(is_valid_soundboard_emoji("❤️"));
        assert!(is_valid_soundboard_emoji("👨🏻‍👩🏻‍👧🏻‍👦🏻"));
        assert!(!is_valid_soundboard_emoji("📢 📢"));
        assert!(!is_valid_soundboard_emoji("📢\n"));
        assert!(!is_valid_soundboard_emoji(&"📢".repeat(17)));
    }
}
