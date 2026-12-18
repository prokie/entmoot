//! Chat link autolinking, URL validation, and opening clicked links in the system browser.

use std::borrow::Cow;

use entmoot_client_core::mention::{self, Segment};
use url::Url;

/// Converts bare `http://`, `https://`, and `www.` URLs in `content` into Markdown links so
/// CommonMark parsers highlight them and make them clickable.
///
/// Code blocks, inline code spans, mention tokens (`<@USER_ID>`), existing Markdown links/images,
/// link reference definitions, and angle-bracket autolinks are preserved verbatim.
pub fn autolink_markdown(content: &str) -> Cow<'_, str> {
    if !might_contain_url(content) {
        return Cow::Borrowed(content);
    }

    let mut out = String::with_capacity(content.len() + 16);
    let mut changed = false;

    for segment in mention::segments(content) {
        match segment {
            Segment::Code(s) => out.push_str(s),
            Segment::Mention(user_id) => {
                out.push_str("<@");
                out.push_str(user_id);
                out.push('>');
            }
            Segment::Text(text) => {
                if autolink_text(text, &mut out) {
                    changed = true;
                }
            }
        }
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(content)
    }
}

/// Validates `uri` as a safe `http://` or `https://` URL with a host, returning its normalized
/// string if it may be opened in the system browser.
pub fn parse_browser_url(uri: &str) -> Option<String> {
    let url = Url::parse(uri).ok()?;
    if matches!(url.scheme(), "http" | "https") && url.host().is_some() {
        Some(url.into())
    } else {
        None
    }
}

/// Opens an `http://` or `https://` `url` in the system's default browser.
///
/// Non-HTTP(S) schemes are rejected before touching any OS API.
pub fn open_url(url: &str) -> Result<(), String> {
    let validated = parse_browser_url(url).ok_or_else(|| "unsupported link scheme".to_string())?;
    open_url_os(&validated)
}

#[cfg(target_os = "windows")]
fn open_url_os(url: &str) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let op: Vec<u16> = OsStr::new("open").encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = OsStr::new(url).encode_wide().chain(Some(0)).collect();
    // SAFETY: `op` and `target` are null-terminated UTF-16 strings; all other pointers are null.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as usize) > 32 {
        Ok(())
    } else {
        Err(format!(
            "ShellExecuteW failed with code {}",
            result as usize
        ))
    }
}

#[cfg(target_os = "linux")]
fn open_url_os(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch xdg-open: {e}"))
}

#[cfg(target_os = "macos")]
fn open_url_os(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    Command::new("open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to launch open: {e}"))
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn open_url_os(_url: &str) -> Result<(), String> {
    Err("opening links is not supported on this platform".to_string())
}

/// Fast pre-check so plain messages without URLs allocate nothing.
fn might_contain_url(content: &str) -> bool {
    if content.contains("://") {
        return true;
    }
    content
        .as_bytes()
        .windows(4)
        .any(|w| w.eq_ignore_ascii_case(b"www."))
}

/// Scans a non-code, non-mention `text` segment, appending to `out`. Returns `true` if any bare
/// URL was converted.
fn autolink_text(text: &str, out: &mut String) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut copied = 0;
    let mut changed = false;
    let mut at_line_start = true;

    while i < bytes.len() {
        // Link reference definition at start of a line: `[label]: url` (after 0..=3 spaces).
        if at_line_start && let Some(line_end) = skip_reference_definition(text, i) {
            i = line_end;
            at_line_start = text[..i].ends_with('\n');
            continue;
        }

        let b = bytes[i];
        if b == b'\n' {
            i += 1;
            at_line_start = true;
            continue;
        }
        at_line_start = false;

        // Backslash-escaped ASCII punctuation.
        if b == b'\\' && bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) {
            i += 2;
            continue;
        }

        // Existing angle-bracket autolink: `<http://...>` or `<https://...>`.
        if b == b'<'
            && let Some(end) = skip_angle_autolink(text, i)
        {
            i = end;
            continue;
        }

        // Existing Markdown link/image `[...](...)`, `![...](...)`, or reference link `[...][...]`.
        if b == b'['
            && let Some(end) = skip_markdown_link(text, i)
        {
            i = end;
            continue;
        }

        // Candidate bare `http://` or `https://` URL.
        if let Some(scheme_len) = match_http_scheme(&text[i..]) {
            let prev = text[..i].chars().next_back();
            if !prev.is_some_and(|c| c.is_ascii_alphanumeric()) {
                let raw_end = scan_url_end(text, i + scheme_len);
                let trimmed = trim_trailing_url_punctuation(&text[i..raw_end]);
                if is_valid_http_url(trimmed) {
                    out.push_str(&text[copied..i]);
                    out.push('<');
                    out.push_str(trimmed);
                    out.push('>');
                    i += trimmed.len();
                    copied = i;
                    changed = true;
                    continue;
                }
            }
        }

        // Candidate bare `www.` URL.
        if match_www_prefix(&text[i..]) {
            let prev = text[..i].chars().next_back();
            if !prev.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/')) {
                let raw_end = scan_url_end(text, i + 4);
                let trimmed = trim_trailing_url_punctuation(&text[i..raw_end]);
                if is_valid_www_url(trimmed) {
                    out.push_str(&text[copied..i]);
                    // `!` before `[...]` would make it an image.
                    if out.ends_with('!') && !is_escaped(out, out.len() - 1) {
                        out.insert(out.len() - 1, '\\');
                    }
                    out.push('[');
                    escape_markdown(trimmed, out);
                    out.push_str("](<https://");
                    out.push_str(trimmed);
                    out.push_str(">)");
                    i += trimmed.len();
                    copied = i;
                    changed = true;
                    continue;
                }
            }
        }

        // Advance by one full UTF-8 character.
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
    }

    out.push_str(&text[copied..]);
    changed
}

/// If `text[start..]` begins a Markdown link reference definition (`[label]: ...` after 0–3
/// spaces), returns the byte index after the end of that line (including `\n` if present).
fn skip_reference_definition(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let indent = bytes[start..]
        .iter()
        .take_while(|&&b| b == b' ')
        .take(4)
        .count();
    if indent > 3 || bytes.get(start + indent) != Some(&b'[') {
        return None;
    }
    let close = find_matching_bracket(text, start + indent)?;
    if bytes.get(close + 1) != Some(&b':') {
        return None;
    }
    let line_end = text[close + 2..]
        .find('\n')
        .map_or(text.len(), |off| close + 2 + off + 1);
    Some(line_end)
}

/// If `text[start..]` starts an angle-bracket autolink `<http://...>` or `<https://...>`, returns
/// the byte index right after the closing `>`.
fn skip_angle_autolink(text: &str, start: usize) -> Option<usize> {
    let rest = text.get(start + 1..)?;
    let _ = match_http_scheme(rest)?;
    for (off, ch) in rest.char_indices() {
        if ch == '>' {
            return Some(start + 1 + off + 1);
        }
        if ch.is_whitespace() || ch == '<' {
            return None;
        }
    }
    None
}

/// If `text[start..]` (where `text.as_bytes()[start] == b'['`) is a Markdown inline link
/// `[label](dest)` or reference link `[label][ref]`, returns the byte index right after it.
fn skip_markdown_link(text: &str, start: usize) -> Option<usize> {
    let close_bracket = find_matching_bracket(text, start)?;
    let bytes = text.as_bytes();
    match bytes.get(close_bracket + 1) {
        Some(b'(') => find_matching_link_paren(text, close_bracket + 1).map(|end| end + 1),
        Some(b'[') => find_matching_bracket(text, close_bracket + 1).map(|end| end + 1),
        _ => None,
    }
}

/// Finds the `]` matching the `[` at `open`, respecting backslash escapes and nested `[...]`.
fn find_matching_bracket(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = open + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds the `)` matching the `(` at `open` in an inline Markdown link destination, respecting
/// backslash escapes, `<...>` destinations, and balanced parentheses.
fn find_matching_link_paren(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = open + 1;
    let mut depth = 1usize;
    let mut in_angle = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if bytes.get(i + 1).is_some_and(u8::is_ascii_punctuation) => i += 2,
            b'<' if !in_angle => {
                in_angle = true;
                i += 1;
            }
            b'>' if in_angle => {
                in_angle = false;
                i += 1;
            }
            b'(' if !in_angle => {
                depth += 1;
                i += 1;
            }
            b')' if !in_angle => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            b'\n' if in_angle => return None,
            _ => i += 1,
        }
    }
    None
}

/// Returns the byte length of `http://` (7) or `https://` (8) at the start of `s`, case-insensitively.
fn match_http_scheme(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        Some(8)
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        Some(7)
    } else {
        None
    }
}

/// Whether `s` starts with `www.` (ASCII case-insensitive).
fn match_www_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 4 && bytes[..4].eq_ignore_ascii_case(b"www.")
}

/// Scans forward from `from` until a character that cannot appear in a bare URL.
fn scan_url_end(text: &str, from: usize) -> usize {
    for (off, ch) in text[from..].char_indices() {
        if ch.is_whitespace() || ch.is_ascii_control() || matches!(ch, '<' | '>' | '"' | '`') {
            return from + off;
        }
    }
    text.len()
}

/// Trims trailing sentence punctuation and unmatched closing brackets from a bare URL candidate.
fn trim_trailing_url_punctuation(mut s: &str) -> &str {
    while let Some(last) = s.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '*' | '~' => true,
            ')' => count_byte(s, b')') > count_byte(s, b'('),
            ']' => count_byte(s, b']') > count_byte(s, b'['),
            '}' => count_byte(s, b'}') > count_byte(s, b'{'),
            _ => false,
        };
        if strip {
            s = s.strip_suffix(last).unwrap_or(s);
        } else {
            break;
        }
    }
    s
}

fn count_byte(s: &str, needle: u8) -> usize {
    s.bytes().filter(|&b| b == needle).count()
}

/// Validates a bare `http://` or `https://` candidate URL.
fn is_valid_http_url(candidate: &str) -> bool {
    let Ok(url) = Url::parse(candidate) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .is_some_and(|host| host.bytes().any(|b| b.is_ascii_alphanumeric()))
}

/// Validates a bare `www.` candidate URL (must have a real domain with a 2+ letter TLD).
fn is_valid_www_url(candidate: &str) -> bool {
    let Ok(url) = Url::parse(&format!("https://{candidate}")) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    let Some(after_www) = host.strip_prefix("www.") else {
        return false;
    };
    let Some((label, tld)) = after_www.rsplit_once('.') else {
        return false;
    };
    !label.is_empty() && tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic())
}

/// Writes `text` to `out` with characters that carry inline Markdown meaning escaped, keeping
/// ordinary URL punctuation (`.`, `/`, `-`, `?`, `=`, `&`) unescaped so `pulldown_cmark` emits
/// the link label as one span whenever possible.
fn escape_markdown(text: &str, out: &mut String) {
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '[' | ']' | '*' | '_' | '`' | '~' | '<' | '>' | '!'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
}

/// Whether the byte at `index` of `text` is escaped by an odd number of backslashes.
fn is_escaped(text: &str, index: usize) -> bool {
    text.as_bytes()[..index]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        == 1
}

#[cfg(test)]
mod tests {
    use iced::widget::markdown;

    use super::*;

    #[test]
    fn autolinks_bare_http_https_and_www_urls() {
        assert_eq!(
            autolink_markdown("https://example.com"),
            "<https://example.com>"
        );
        assert_eq!(
            autolink_markdown("http://localhost:8080/test?a=1&b=2#frag"),
            "<http://localhost:8080/test?a=1&b=2#frag>"
        );
        assert_eq!(
            autolink_markdown("check out https://github.com/prokie/entmoot!"),
            "check out <https://github.com/prokie/entmoot>!"
        );
        assert_eq!(
            autolink_markdown("visit www.example.com/path_1 today"),
            r"visit [www.example.com/path\_1](<https://www.example.com/path_1>) today"
        );
        assert_eq!(
            autolink_markdown("kolla här: https://example.com/åäö 👍"),
            "kolla här: <https://example.com/åäö> 👍"
        );
        assert_eq!(
            autolink_markdown("https://a.com and https://b.com/x"),
            "<https://a.com> and <https://b.com/x>"
        );
        assert!(matches!(
            autolink_markdown("just plain text"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn trims_trailing_punctuation_and_respects_balanced_brackets() {
        assert_eq!(
            autolink_markdown("See https://example.com."),
            "See <https://example.com>."
        );
        assert_eq!(
            autolink_markdown("See https://example.com, ok?"),
            "See <https://example.com>, ok?"
        );
        assert_eq!(
            autolink_markdown("(https://example.com/a)"),
            "(<https://example.com/a>)"
        );
        assert_eq!(
            autolink_markdown("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
            "<https://en.wikipedia.org/wiki/Rust_(programming_language)>"
        );
        assert_eq!(
            autolink_markdown("(https://en.wikipedia.org/wiki/Rust_(programming_language))."),
            "(<https://en.wikipedia.org/wiki/Rust_(programming_language)>)."
        );
        assert_eq!(
            autolink_markdown("**https://example.com** and ~~https://example.org~~"),
            "**<https://example.com>** and ~~<https://example.org>~~"
        );
        assert_eq!(
            autolink_markdown("https://example.com/foo)"),
            "<https://example.com/foo>)"
        );
        assert_eq!(
            autolink_markdown("https://example.com/foo?x=[1]"),
            "<https://example.com/foo?x=[1]>"
        );
        assert_eq!(
            autolink_markdown("[https://example.com]"),
            "[<https://example.com>]"
        );
        assert_eq!(
            autolink_markdown("hey!www.example.com"),
            r"hey\![www.example.com](<https://www.example.com>)"
        );
    }

    #[test]
    fn preserves_existing_markdown_links_code_and_mentions() {
        for unchanged in [
            "[click](https://example.com)",
            "[https://example.com](https://example.com)",
            "[see https://a.com](https://b.com)",
            "![logo](https://example.com/logo.png)",
            "<https://example.com>",
            "[docs](https://en.wikipedia.org/wiki/Rust_(programming_language))",
            "[ref]: https://example.com",
            "[label][ref]\n\n[ref]: https://example.com",
            "`https://example.com`",
            "```\nhttps://example.com\n```",
            "~~~\nwww.example.com\n~~~",
        ] {
            assert_eq!(autolink_markdown(unchanged), unchanged, "{unchanged}");
            assert!(
                matches!(autolink_markdown(unchanged), Cow::Borrowed(_)),
                "should borrow: {unchanged}"
            );
        }

        assert_eq!(
            autolink_markdown("hey <@alice> check https://example.com"),
            "hey <@alice> check <https://example.com>"
        );
    }

    #[test]
    fn ignores_invalid_or_disallowed_candidates() {
        for unchanged in [
            "https://",
            "http://",
            "https://.",
            "www.",
            "www.a",
            "foohttps://example.com",
            "foo.www.example.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:user@example.com",
        ] {
            assert_eq!(autolink_markdown(unchanged), unchanged, "{unchanged}");
        }
    }

    #[test]
    fn iced_markdown_produces_clickable_spans_for_autolinked_urls() {
        let style = markdown::Style::from_palette(iced::Theme::Dark.palette());
        let src = autolink_markdown("See https://example.com/a?x=1&y=2 and www.rust-lang.org!");
        let items: Vec<_> = markdown::parse(&src).collect();
        let markdown::Item::Paragraph(p) = &items[0] else {
            panic!("expected paragraph, got {items:?}");
        };
        let spans = p.spans(style);
        let links: Vec<(&str, &str)> = spans
            .iter()
            .filter_map(|span| Some((span.text.as_ref(), span.link.as_deref()?)))
            .collect();
        assert_eq!(
            links,
            vec![
                (
                    "https://example.com/a?x=1&y=2",
                    "https://example.com/a?x=1&y=2"
                ),
                ("www.rust-lang.org", "https://www.rust-lang.org"),
            ]
        );
    }

    #[test]
    fn parse_browser_url_allows_only_http_and_https() {
        assert_eq!(
            parse_browser_url("https://example.com/a?b=1&c=2"),
            Some("https://example.com/a?b=1&c=2".to_string())
        );
        assert_eq!(
            parse_browser_url("http://localhost:8080"),
            Some("http://localhost:8080/".to_string())
        );
        for rejected in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "entmoot://host:4433#fp=abc",
            "entmoot-mention:user1",
            "mailto:user@example.com",
            "not a url",
            "https://",
        ] {
            assert_eq!(parse_browser_url(rejected), None, "{rejected}");
        }
    }
}
