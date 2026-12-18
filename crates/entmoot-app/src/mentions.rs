//! Mentions in chat: showing `<@USER_ID>` tokens as `@Name`, turning the `@Name`s typed in the
//! composer into tokens, and suggesting members while an `@name` is typed.

use std::borrow::Cow;
use std::cmp::Reverse;

use entmoot_client_core::mention::{self, Segment};
use entmoot_proto::wire::UserInfo;

/// Links a mention in a message's Markdown to its member: this scheme, then the user ID. The
/// chat view draws these links as mention pills.
pub const LINK_SCHEME: &str = "entmoot-mention:";

/// Most members suggested while an `@name` is typed.
pub const MAX_SUGGESTIONS: usize = 8;

/// Longest display name the server accepts, so the longest `@name` worth suggesting for.
const MAX_NAME_CHARS: usize = 32;

/// Shown for a mention of someone the client has no name for.
const UNKNOWN_NAME: &str = "unknown-user";

/// A member picked from the suggestions under a name, so that `@Name` mentions them even when
/// others share the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionPick {
    /// The display name inserted as `@Name`.
    pub name: String,
    /// The member it mentions.
    pub user_id: String,
}

/// `content`'s Markdown with each mention as a link reading `@Name`, to [`LINK_SCHEME`] and the
/// user ID.
pub fn to_markdown<'a, 'n>(
    content: &'a str,
    name_of: impl Fn(&str) -> Option<&'n str>,
) -> Cow<'a, str> {
    replace_mentions(content, |out, user_id| {
        // `!` before the link would make it an image.
        if out.ends_with('!') && !is_escaped(out, out.len() - 1) {
            out.insert(out.len() - 1, '\\');
        }
        out.push_str("[@");
        escape_markdown(name_of(user_id).unwrap_or(UNKNOWN_NAME), out);
        out.push_str("](");
        out.push_str(LINK_SCHEME);
        out.push_str(user_id);
        out.push(')');
    })
}

/// `content` with each mention as `@Name`, for one-line previews.
pub fn to_plain<'a, 'n>(
    content: &'a str,
    name_of: impl Fn(&str) -> Option<&'n str>,
) -> Cow<'a, str> {
    replace_mentions(content, |out, user_id| {
        out.push('@');
        out.push_str(name_of(user_id).unwrap_or(UNKNOWN_NAME));
    })
}

/// `content` to edit, with the picks that make [`encode`] mention the same members again.
/// Mentions of members show as `@Name`, unless typing that wouldn't mention them (as when the
/// mention runs on into a word, or another member's longer name starts with it); those, and
/// mentions of people who left, keep their token.
pub fn to_editable(content: &str, users: &[UserInfo]) -> (String, Vec<MentionPick>) {
    let segments = mention::segments(content);
    let names = names_longest_first(users);
    let mut out = String::with_capacity(content.len());
    let mut picks = Vec::new();
    for (i, segment) in segments.iter().enumerate() {
        match *segment {
            Segment::Text(s) | Segment::Code(s) => out.push_str(s),
            Segment::Mention(user_id) => {
                let following = match segments.get(i + 1) {
                    Some(Segment::Text(s)) => s,
                    _ => "",
                };
                let pick = users
                    .iter()
                    .find(|u| u.id == user_id)
                    .map(|u| MentionPick {
                        name: u.display_name.clone(),
                        user_id: u.id.clone(),
                    })
                    .filter(|pick| round_trips(pick, following, &names));
                match pick {
                    Some(pick) => {
                        out.push('@');
                        out.push_str(&pick.name);
                        picks.push(pick);
                    }
                    None => out.push_str(&mention::token(user_id)),
                }
            }
        }
    }
    (out, picks)
}

/// `draft` with each `@Name` outside code turned into a mention token.
///
/// The longest matching name wins (`@Ann Lee` mentions Ann Lee, not Ann), compared without
/// regard to case. Among members sharing it, the `@Name`s mention the members picked under
/// that name in `picks` in turn, then the last one picked again; with no pick, the first such
/// member in `users`. An `@` after a letter or digit, as in `me@example.com`, starts no
/// mention, and a name must not run on into more letters or digits: `@Bobby` doesn't mention
/// Bob.
pub fn encode(draft: &str, users: &[UserInfo], picks: &[MentionPick]) -> String {
    if !draft.contains('@') {
        return draft.to_string();
    }
    let names = names_longest_first(users);
    let mut unused: Vec<&MentionPick> = picks.iter().collect();
    let mut out = String::with_capacity(draft.len());
    for segment in mention::segments(draft) {
        match segment {
            Segment::Text(text) => encode_text(text, &names, picks, &mut unused, &mut out),
            Segment::Code(code) => out.push_str(code),
            Segment::Mention(user_id) => out.push_str(&mention::token(user_id)),
        }
    }
    out
}

/// An `@name` being typed at the end of a draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query<'a> {
    /// Byte offset of the `@` in the draft.
    pub at: usize,
    /// What follows the `@`.
    pub text: &'a str,
}

/// The `@name` typed at the end of `draft`, if it ends with one: an `@` that starts a word,
/// outside code, followed by at most a display name's length of text on the same line.
pub fn active_query(draft: &str) -> Option<Query<'_>> {
    let at = draft.rfind('@')?;
    let text = &draft[at + 1..];
    if text.contains('\n')
        || text.starts_with(char::is_whitespace)
        || text.chars().count() > MAX_NAME_CHARS
        || !starts_word(&draft[..at])
    {
        return None;
    }
    // The `@` must be in the text after the last code span or block.
    match mention::segments(draft).last() {
        Some(Segment::Text(last)) if draft.len() - last.len() <= at => Some(Query { at, text }),
        _ => None,
    }
}

/// Members other than `self_id` that `query` could mean: those whose name starts with it, then
/// those with a later word starting with it, compared without regard to case. Online members
/// come first within each, then by name. At most [`MAX_SUGGESTIONS`].
pub fn suggestions<'a>(query: &str, users: &'a [UserInfo], self_id: &str) -> Vec<&'a UserInfo> {
    let query = query.to_lowercase();
    let mut found: Vec<(u8, &UserInfo)> = users
        .iter()
        .filter(|u| u.id != self_id)
        .filter_map(|u| {
            let name = u.display_name.to_lowercase();
            if name.starts_with(&query) {
                Some((0, u))
            } else if name
                .split_whitespace()
                .skip(1)
                .any(|w| w.starts_with(&query))
            {
                Some((1, u))
            } else {
                None
            }
        })
        .collect();
    found.sort_by(|(rank_a, a), (rank_b, b)| {
        rank_a
            .cmp(rank_b)
            .then_with(|| b.online.cmp(&a.online))
            .then_with(|| {
                a.display_name
                    .to_lowercase()
                    .cmp(&b.display_name.to_lowercase())
            })
    });
    found
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, u)| u)
        .collect()
}

/// `draft` with the `@name` typed at `query.at` completed to `@Name ` (with a space after).
pub fn complete(draft: &str, query: Query<'_>, name: &str) -> String {
    format!("{}@{name} ", &draft[..query.at])
}

/// Copies `content`, writing each mention with `write`. Borrows `content` if it has none.
fn replace_mentions<'a>(
    content: &'a str,
    mut write: impl FnMut(&mut String, &str),
) -> Cow<'a, str> {
    if !content.contains("<@") {
        return Cow::Borrowed(content);
    }
    let segments = mention::segments(content);
    if !segments.iter().any(|s| matches!(s, Segment::Mention(_))) {
        return Cow::Borrowed(content);
    }
    let mut out = String::with_capacity(content.len());
    for segment in segments {
        match segment {
            Segment::Text(s) | Segment::Code(s) => out.push_str(s),
            Segment::Mention(user_id) => write(&mut out, user_id),
        }
    }
    Cow::Owned(out)
}

/// Members' names and IDs, longest name first; members sharing a name keep their order.
fn names_longest_first(users: &[UserInfo]) -> Vec<(&str, &str)> {
    let mut names: Vec<(&str, &str)> = users
        .iter()
        .filter(|u| !u.display_name.is_empty())
        .map(|u| (u.display_name.as_str(), u.id.as_str()))
        .collect();
    names.sort_by_key(|(name, _)| Reverse(name.chars().count()));
    names
}

/// Whether `@Name` typed before `following` would mention the member `pick` picked.
fn round_trips(pick: &MentionPick, following: &str, names: &[(&str, &str)]) -> bool {
    let typed = format!("{}{following}", pick.name);
    let picks = std::slice::from_ref(pick);
    match_name(&typed, names, picks, &mut picks.iter().collect())
        == Some((pick.name.len(), pick.user_id.as_str()))
}

/// Turns the `@Name`s in a text segment into tokens; see [`encode`].
fn encode_text<'a>(
    text: &str,
    names: &[(&str, &'a str)],
    picks: &'a [MentionPick],
    unused: &mut Vec<&'a MentionPick>,
    out: &mut String,
) {
    let mut copied = 0;
    let mut search_from = 0;
    while let Some(offset) = text[search_from..].find('@') {
        let at = search_from + offset;
        let after = at + 1;
        search_from = after;
        if !starts_word(&text[..at]) {
            continue;
        }
        let Some((len, user_id)) = match_name(&text[after..], names, picks, unused) else {
            continue;
        };
        out.push_str(&text[copied..at]);
        out.push_str(&mention::token(user_id));
        copied = after + len;
        search_from = copied;
    }
    out.push_str(&text[copied..]);
}

/// The byte length of the longest name `rest` starts with, and the member it mentions: the
/// first pick under that name in `unused` (which it uses up), else the last in `picks`, else
/// the first member of that name.
fn match_name<'a>(
    rest: &str,
    names: &[(&str, &'a str)],
    picks: &'a [MentionPick],
    unused: &mut Vec<&'a MentionPick>,
) -> Option<(usize, &'a str)> {
    let &(name, user_id) = names.iter().find(|&&(name, _)| {
        prefix_len_ignoring_case(rest, name)
            .is_some_and(|len| !rest[len..].starts_with(char::is_alphanumeric))
    })?;
    let len = prefix_len_ignoring_case(rest, name)?;
    let same_name =
        |pick: &&MentionPick| prefix_len_ignoring_case(&pick.name, name) == Some(pick.name.len());
    let picked = match unused.iter().position(same_name) {
        Some(index) => Some(unused.remove(index)),
        None => picks.iter().rev().find(|pick| same_name(pick)),
    };
    Some((len, picked.map_or(user_id, |pick| pick.user_id.as_str())))
}

/// The byte length of the start of `text` that equals `prefix` without regard to case.
fn prefix_len_ignoring_case(text: &str, prefix: &str) -> Option<usize> {
    let mut chars = text.char_indices();
    for p in prefix.chars() {
        let (_, t) = chars.next()?;
        if t != p && !t.to_lowercase().eq(p.to_lowercase()) {
            return None;
        }
    }
    Some(chars.next().map_or(text.len(), |(i, _)| i))
}

/// Whether an `@` after `before` starts a word: `before` doesn't end in a letter or digit.
fn starts_word(before: &str) -> bool {
    !before.ends_with(char::is_alphanumeric)
}

/// Writes `text` to `out` with Markdown's special characters escaped.
fn escape_markdown(text: &str, out: &mut String) {
    for c in text.chars() {
        if c.is_ascii_punctuation() {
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
    use super::*;

    fn user(id: &str, name: &str, online: bool) -> UserInfo {
        UserInfo {
            id: id.into(),
            display_name: name.into(),
            online,
            ..UserInfo::default()
        }
    }

    fn name_of(user_id: &str) -> Option<&'static str> {
        match user_id {
            "a" => Some("Ann"),
            "b" => Some("B*b [x]"),
            _ => None,
        }
    }

    #[test]
    fn shows_mentions_as_names() {
        assert_eq!(
            to_plain("hi <@a> and <@zz>", name_of),
            "hi @Ann and @unknown-user"
        );
        assert_eq!(to_plain("`<@a>`", name_of), "`<@a>`");
        assert!(matches!(to_plain("no mentions", name_of), Cow::Borrowed(_)));
    }

    #[test]
    fn markdown_links_mentions_with_escaped_names() {
        assert_eq!(
            to_markdown("hi <@a>", name_of),
            "hi [@Ann](entmoot-mention:a)"
        );
        assert_eq!(
            to_markdown("<@b>", name_of),
            r"[@B\*b \[x\]](entmoot-mention:b)"
        );
        // A `!` before the link is escaped so the link isn't an image, unless it already is.
        assert_eq!(
            to_markdown("hey!<@a>", name_of),
            r"hey\![@Ann](entmoot-mention:a)"
        );
        assert_eq!(
            to_markdown(r"hey\!<@a>", name_of),
            r"hey\![@Ann](entmoot-mention:a)"
        );
        assert_eq!(
            to_markdown(r"hey\\!<@a>", name_of),
            r"hey\\\![@Ann](entmoot-mention:a)"
        );
    }

    #[test]
    fn encodes_typed_names() {
        let users = [
            user("1", "Ann", true),
            user("2", "Ann Lee", true),
            user("3", "Bob", false),
            user("4", "Åsa", true),
        ];
        let encode = |draft| encode(draft, &users, &[]);
        assert_eq!(encode("hi @Ann"), "hi <@1>");
        assert_eq!(encode("@ann lee, @bob!"), "<@2>, <@3>!");
        assert_eq!(encode("@Ann Leen"), "<@1> Leen");
        assert_eq!(encode("@åsa"), "<@4>");
        // Words running on, addresses and code mention nobody.
        assert_eq!(encode("@Bobby me@Bob"), "@Bobby me@Bob");
        assert_eq!(encode("`@Bob` @Bob"), "`@Bob` <@3>");
        assert_eq!(encode("(@Bob)"), "(<@3>)");
        // Tokens already in the draft stay.
        assert_eq!(encode("<@9> @Nobody"), "<@9> @Nobody");
    }

    #[test]
    fn picks_tell_apart_members_sharing_a_name() {
        let users = [user("1", "Alex", true), user("2", "Alex", true)];
        let pick = |user_id: &str| MentionPick {
            name: "Alex".into(),
            user_id: user_id.into(),
        };
        assert_eq!(encode("@Alex", &users, &[]), "<@1>");
        assert_eq!(encode("@alex", &users, &[pick("2")]), "<@2>");
        // Picks are used in turn, then the last one again.
        assert_eq!(
            encode("@Alex @Alex @Alex", &users, &[pick("2"), pick("1")]),
            "<@2> <@1> <@1>"
        );

        // Editing a message keeps whom it mentioned; people who left stay tokens.
        let content = "<@2> <@1> <@9>";
        let (draft, picks) = to_editable(content, &users);
        assert_eq!(draft, "@Alex @Alex <@9>");
        assert_eq!(encode(&draft, &users, &picks), content);
    }

    #[test]
    fn editing_keeps_mentions_that_names_would_lose() {
        let users = [user("1", "Ann", true), user("2", "Ann Lee", true)];
        let content = "<@1> Lee, <@1>s and <@1>!";
        let (draft, picks) = to_editable(content, &users);
        assert_eq!(draft, "<@1> Lee, <@1>s and @Ann!");
        assert_eq!(encode(&draft, &users, &picks), content);
        assert_eq!(
            to_editable("plain", &users),
            ("plain".to_string(), Vec::new())
        );
    }

    #[test]
    fn finds_the_name_being_typed() {
        assert_eq!(active_query("hi @an"), Some(Query { at: 3, text: "an" }));
        assert_eq!(active_query("@"), Some(Query { at: 0, text: "" }));
        assert_eq!(
            active_query("@Ann L"),
            Some(Query {
                at: 0,
                text: "Ann L"
            })
        );
        for draft in ["no at", "me@an", "@ an", "@an\nx", "`@an`", "```\n@an"] {
            assert_eq!(active_query(draft), None, "{draft}");
        }
        assert_eq!(active_query(&format!("@{}", "x".repeat(33))), None);

        let query = active_query("hi @an").unwrap();
        assert_eq!(complete("hi @an", query, "Ann Lee"), "hi @Ann Lee ");
    }

    #[test]
    fn suggests_matching_members() {
        let users = [
            user("me", "Annika", true),
            user("1", "Bob Anderson", true),
            user("2", "anna", false),
            user("3", "Anton", true),
            user("4", "Carl", true),
        ];
        let ids = |query| {
            suggestions(query, &users, "me")
                .iter()
                .map(|u| u.id.as_str())
                .collect::<Vec<_>>()
        };
        // Name starts first (online first), then later words; never ourselves.
        assert_eq!(ids("an"), ["3", "2", "1"]);
        assert_eq!(ids(""), ["3", "1", "4", "2"]);
        assert_eq!(ids("bob a"), ["1"]);
        assert!(ids("z").is_empty());
    }
}
