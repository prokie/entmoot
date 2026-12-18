//! Mentions of members in chat message content.
//!
//! A message mentions a member with the token `<@USER_ID>` in its Markdown content, so mentions
//! survive renames and tell apart members who share a display name. Clients show the token as
//! `@Name`. Tokens inside code (fenced code blocks and inline code spans) are plain text and
//! mention nobody.

/// Longest user ID a mention token may hold.
const MAX_USER_ID_LEN: usize = 64;

/// The token mentioning the member `user_id`.
pub fn token(user_id: &str) -> String {
    format!("<@{user_id}>")
}

/// A piece of message content, as [`segments`] splits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment<'a> {
    /// Markdown text outside code.
    Text(&'a str),
    /// A fenced code block (with its fences) or an inline code span (with its backticks).
    Code(&'a str),
    /// A mention token outside code: the ID of the member it mentions.
    Mention(&'a str),
}

/// Splits `content` into text, code and mentions. Concatenating the pieces (each mention as
/// its [`token`]) gives `content` back.
pub fn segments(content: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    // Start of the text since the last fenced code block.
    let mut prose_start = 0;
    let mut line_start = 0;
    // An open fence: its character, length, and where the block starts.
    let mut fence: Option<(u8, usize, usize)> = None;
    for line in content.split_inclusive('\n') {
        let line_end = line_start + line.len();
        match fence {
            None => {
                if let Some((ch, len)) = fence_open(line) {
                    push_prose(&content[prose_start..line_start], &mut out);
                    fence = Some((ch, len, line_start));
                }
            }
            Some((ch, len, start)) => {
                if fence_closes(line, ch, len) {
                    out.push(Segment::Code(&content[start..line_end]));
                    fence = None;
                    prose_start = line_end;
                }
            }
        }
        line_start = line_end;
    }
    match fence {
        // An unclosed fence runs to the end, as in CommonMark.
        Some((_, _, start)) => out.push(Segment::Code(&content[start..])),
        None => push_prose(&content[prose_start..], &mut out),
    }
    out
}

/// The IDs of the members `content` mentions, in order, repeats included.
pub fn mentioned_user_ids(content: &str) -> Vec<&str> {
    if !content.contains("<@") {
        return Vec::new();
    }
    segments(content)
        .into_iter()
        .filter_map(|segment| match segment {
            Segment::Mention(user_id) => Some(user_id),
            _ => None,
        })
        .collect()
}

/// Whether `content` mentions the member `user_id`.
pub fn mentions(content: &str, user_id: &str) -> bool {
    mentioned_user_ids(content).contains(&user_id)
}

/// The fence character and length if `line` opens a fenced code block: at most three spaces,
/// then three or more backticks or tildes. A backtick fence's info string has no backticks.
fn fence_open(line: &str) -> Option<(u8, usize)> {
    let rest = strip_fence_indent(line)?;
    let ch = *rest.as_bytes().first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|&b| b == ch).count();
    if len < 3 || (ch == b'`' && rest[len..].contains('`')) {
        return None;
    }
    Some((ch, len))
}

/// Whether `line` closes a fence of `len` or more `ch` characters.
fn fence_closes(line: &str, ch: u8, len: usize) -> bool {
    let Some(rest) = strip_fence_indent(line) else {
        return false;
    };
    let run = rest.bytes().take_while(|&b| b == ch).count();
    run >= len && rest[run..].trim().is_empty()
}

/// `line` without its indent, if the indent is at most three spaces.
fn strip_fence_indent(line: &str) -> Option<&str> {
    let indent = line.bytes().take_while(|&b| b == b' ').count();
    (indent <= 3).then(|| &line[indent..])
}

/// Splits text outside fenced code blocks into text, inline code spans and mentions.
fn push_prose<'a>(prose: &'a str, out: &mut Vec<Segment<'a>>) {
    let bytes = prose.as_bytes();
    let mut text_start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            // An escaped character, such as a backtick that opens no code span.
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                match closing_backticks(prose, i + run, run) {
                    Some(end) => {
                        push_text(&prose[text_start..i], out);
                        out.push(Segment::Code(&prose[i..end]));
                        i = end;
                        text_start = end;
                    }
                    // Backticks that close nothing are plain text.
                    None => i += run,
                }
            }
            b'<' => match mention_at(&prose[i..]) {
                Some((user_id, len)) => {
                    push_text(&prose[text_start..i], out);
                    out.push(Segment::Mention(user_id));
                    i += len;
                    text_start = i;
                }
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    push_text(&prose[text_start..], out);
}

/// The end of the run of exactly `len` backticks that closes a code span opened just before
/// `from`. Code spans don't cross a blank line.
fn closing_backticks(prose: &str, from: usize, len: usize) -> Option<usize> {
    let bytes = prose.as_bytes();
    let paragraph_end = find_blank_line(prose, from).unwrap_or(prose.len());
    let mut i = from;
    while i < paragraph_end {
        if bytes[i] == b'`' {
            let run = bytes[i..paragraph_end]
                .iter()
                .take_while(|&&b| b == b'`')
                .count();
            if run == len {
                return Some(i + run);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

/// Byte offset in `prose` of the first blank line (empty or whitespace-only) after the line
/// containing `from`.
fn find_blank_line(prose: &str, from: usize) -> Option<usize> {
    let first_nl = prose[from..].find('\n')?;
    let mut offset = from + first_nl + 1;
    for line in prose[offset..].split_inclusive('\n') {
        if line.trim_matches([' ', '\t', '\r', '\n']).is_empty() {
            return Some(offset);
        }
        offset += line.len();
    }
    None
}

/// The user ID and length of the mention token `text` starts with, if it starts with one.
fn mention_at(text: &str) -> Option<(&str, usize)> {
    let rest = text.strip_prefix("<@")?;
    let id_len = rest
        .bytes()
        .take_while(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        .count();
    if !(1..=MAX_USER_ID_LEN).contains(&id_len) || rest.as_bytes().get(id_len) != Some(&b'>') {
        return None;
    }
    Some((&rest[..id_len], id_len + 3))
}

fn push_text<'a>(text: &'a str, out: &mut Vec<Segment<'a>>) {
    if !text.is_empty() {
        out.push(Segment::Text(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Segment::{Code, Mention, Text};

    fn rejoin(segments: &[Segment<'_>]) -> String {
        segments
            .iter()
            .map(|segment| match segment {
                Text(s) | Code(s) => (*s).to_string(),
                Mention(id) => token(id),
            })
            .collect()
    }

    #[test]
    fn finds_mentions_in_text() {
        let content = "hi <@01ABC>, meet <@bob_2>!";
        assert_eq!(
            segments(content),
            [
                Text("hi "),
                Mention("01ABC"),
                Text(", meet "),
                Mention("bob_2"),
                Text("!")
            ]
        );
        assert_eq!(mentioned_user_ids(content), ["01ABC", "bob_2"]);
        assert!(mentions(content, "bob_2"));
        assert!(!mentions(content, "bob"));
        assert_eq!(rejoin(&segments(content)), content);
    }

    #[test]
    fn ignores_malformed_tokens() {
        for content in ["<@>", "<@ab", "<@a b>", "< @ab>", "<@a.b>", "a <b> c"] {
            assert!(mentioned_user_ids(content).is_empty(), "{content}");
            assert_eq!(rejoin(&segments(content)), content);
        }
        let long = format!("<@{}>", "a".repeat(MAX_USER_ID_LEN + 1));
        assert!(mentioned_user_ids(&long).is_empty());
    }

    #[test]
    fn mentions_in_code_are_plain_text() {
        let content = "`<@a>` and ``x ` <@b>`` but <@c>\n```\n<@d>\n```\n<@e>";
        assert_eq!(mentioned_user_ids(content), ["c", "e"]);
        assert_eq!(
            segments(content),
            [
                Code("`<@a>`"),
                Text(" and "),
                Code("``x ` <@b>``"),
                Text(" but "),
                Mention("c"),
                Text("\n"),
                Code("```\n<@d>\n```\n"),
                Mention("e"),
            ]
        );
        assert_eq!(rejoin(&segments(content)), content);
    }

    #[test]
    fn handles_unclosed_code_and_escapes() {
        // A lone backtick is text, and so is an escaped one.
        assert_eq!(mentioned_user_ids("it`s <@a>"), ["a"]);
        assert_eq!(mentioned_user_ids("\\`<@a>`"), ["a"]);
        // An unclosed fence runs to the end; a tilde fence needs tildes to close it.
        assert!(mentioned_user_ids("~~~\n<@a>\n```\n<@b>").is_empty());
        // A code span doesn't cross a blank line.
        assert_eq!(mentioned_user_ids("`a\n\n<@b>`"), ["b"]);
        assert_eq!(mentioned_user_ids("`a\r\n\r\n<@b>`"), ["b"]);
        assert_eq!(mentioned_user_ids("`a\n   \n<@b>`"), ["b"]);
        assert_eq!(mentioned_user_ids("`a\r\n \t \r\n<@b>`"), ["b"]);
    }

    #[test]
    fn multibyte_text_round_trips() {
        let content = "héllo <@a> — `ünï <@b>` 👋<@c>";
        assert_eq!(mentioned_user_ids(content), ["a", "c"]);
        assert_eq!(rejoin(&segments(content)), content);
    }
}
