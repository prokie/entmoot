//! The emoji the app offers, and the font it draws them in: Noto Color Emoji, bundled so every
//! computer shows the same emoji, including ones with no emoji font of their own.

use emojis::Group;
use iced::Font;

use crate::message::Arrow;

/// Noto Color Emoji, under the SIL Open Font License 1.1 (`assets/fonts/LICENSE`); loaded when
/// the app starts.
pub(crate) const EMOJI_FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/NotoColorEmoji.ttf");

/// The bundled emoji font, for text that is only emoji. Other text falls back to it for emoji
/// the system's fonts lack.
pub(crate) const EMOJI_FONT: Font = Font::with_name("Noto Color Emoji");

/// The emoji suggested for soundboard clip icons: the picker's first tab.
const SUGGESTED_CLIP_ICONS: [&str; 40] = [
    "📢", "📣", "🔔", "🎺", "🥁", "🎸", "🎹", "🎤", "🎵", "🎶", "👏", "🙌", "👋", "😂", "🤣", "😱",
    "😮", "😢", "😡", "🤔", "😴", "🤫", "💥", "💨", "🔥", "⚡", "💣", "🚨", "⏰", "🎉", "🏆", "💀",
    "👻", "🤖", "🐐", "🐶", "🐱", "🦆", "🐔", "💩",
];

/// Most emoji a search shows.
const MAX_SEARCH_RESULTS: usize = 120;

/// Emoji per row of the picker's grid.
pub(crate) const GRID_COLUMNS: usize = 9;
/// Side of an emoji's cell in the picker's grid.
pub(crate) const GRID_CELL: f32 = 32.0;
/// Space between the cells of the picker's grid.
pub(crate) const GRID_GAP: f32 = 4.0;
/// Rows of the picker's grid shown at once; more scroll.
const GRID_ROWS_SHOWN: usize = 6;
/// Height of the picker's grid, whatever it shows, so the picker keeps its height while a
/// search narrows it down.
pub(crate) const GRID_HEIGHT: f32 = GRID_ROWS_SHOWN as f32 * (GRID_CELL + GRID_GAP) - GRID_GAP;

/// Most emoji a message of nothing else may have to be shown large in the chat.
const MAX_JUMBO_EMOJI: usize = 3;
/// Longest an emoji is, in bytes, with room to spare (a family with skin tones is 41).
const MAX_EMOJI_BYTES: usize = 64;

/// A tab of the emoji picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EmojiTab {
    /// The emoji suggested for soundboard clip icons.
    Suggested,
    /// Every emoji in a Unicode category.
    Group(Group),
}

impl EmojiTab {
    /// Every tab, in the picker's order.
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        std::iter::once(Self::Suggested).chain(Group::iter().map(Self::Group))
    }

    /// The tab's name, shown while its button is hovered.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Suggested => "Suggested",
            Self::Group(group) => match group {
                Group::SmileysAndEmotion => "Smileys & Emotion",
                Group::PeopleAndBody => "People & Body",
                Group::AnimalsAndNature => "Animals & Nature",
                Group::FoodAndDrink => "Food & Drink",
                Group::TravelAndPlaces => "Travel & Places",
                Group::Activities => "Activities",
                Group::Objects => "Objects",
                Group::Symbols => "Symbols",
                Group::Flags => "Flags",
            },
        }
    }

    /// The emoji on the tab, in Unicode's order (without skin tones).
    pub(crate) fn emojis(self) -> Vec<&'static str> {
        match self {
            Self::Suggested => SUGGESTED_CLIP_ICONS.to_vec(),
            Self::Group(group) => group.emojis().map(|e| e.as_str()).collect(),
        }
    }
}

/// The emoji `query` finds, at most [`MAX_SEARCH_RESULTS`]: the emoji itself if `query` is one
/// (such as one pasted in); then those with `query` as a shortcode (`dog`, `:+1:`), those with
/// a shortcode starting with it (`do` finds `:dog:`, `:door:`), and those with every word of
/// `query` starting a word of their name or a shortcode; each in Unicode's order.
pub(crate) fn search(query: &str) -> Vec<&'static str> {
    let query = query.trim();
    let pasted = emojis::get(query).map(|e| e.as_str());
    let lowered = query.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| c.is_whitespace() || c == ':')
        .filter(|w| !w.is_empty())
        .collect();
    let code = words.join("_");
    let mut ranked: Vec<(u8, &'static str)> = Vec::new();
    if !words.is_empty() {
        for emoji in emojis::iter() {
            let rank = if emoji.shortcodes().any(|c| c == code) {
                0
            } else if emoji.shortcodes().any(|c| c.starts_with(&code)) {
                1
            } else if starts_words(emoji, &words) {
                2
            } else {
                continue;
            };
            ranked.push((rank, emoji.as_str()));
        }
        ranked.sort_by_key(|(rank, _)| *rank);
    }
    pasted
        .into_iter()
        .chain(
            ranked
                .into_iter()
                .map(|(_, emoji)| emoji)
                .filter(|emoji| Some(*emoji) != pasted),
        )
        .take(MAX_SEARCH_RESULTS)
        .collect()
}

/// Whether every one of `words` starts a word of `emoji`'s name or of one of its shortcodes:
/// `ant` finds the ant, not the elephant.
fn starts_words(emoji: &emojis::Emoji, words: &[&str]) -> bool {
    let name = emoji.name().to_lowercase();
    words.iter().all(|word| {
        name.split(|c: char| !c.is_alphanumeric())
            .chain(emoji.shortcodes().flat_map(|code| code.split('_')))
            .any(|part| part.starts_with(word))
    })
}

/// What `emoji` is called, capitalized (“Dog”), and its first shortcode (`dog2`), if it is an
/// emoji.
pub(crate) fn describe(emoji: &str) -> Option<(String, Option<&'static str>)> {
    let emoji = emojis::get(emoji)?;
    let mut chars = emoji.name().chars();
    let name = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    Some((name, emoji.shortcode()))
}

/// Whether `text` is 1 to [`MAX_JUMBO_EMOJI`] emoji and nothing else (spaces aside), which the
/// chat shows large.
pub(crate) fn is_jumbo(text: &str) -> bool {
    if text.len() > MAX_JUMBO_EMOJI * MAX_EMOJI_BYTES {
        return false;
    }
    let mut rest = text.trim_start();
    let mut count = 0;
    while !rest.is_empty() {
        let Some(len) = leading_emoji_len(rest) else {
            return false;
        };
        count += 1;
        if count > MAX_JUMBO_EMOJI {
            return false;
        }
        rest = rest[len..].trim_start();
    }
    count > 0
}

/// The length in bytes of the longest emoji `text` starts with, if it starts with one.
fn leading_emoji_len(text: &str) -> Option<usize> {
    (1..=text.len().min(MAX_EMOJI_BYTES))
        .rev()
        .filter(|&end| text.is_char_boundary(end))
        .find(|&end| emojis::get(&text[..end]).is_some())
}

/// The cell `arrow` moves to from cell `index` of the `count` in the picker's grid: the one
/// beside it, or the one above or below it (the last, going down onto a shorter last row);
/// `index` itself at an edge.
pub(crate) fn step(index: usize, count: usize, arrow: Arrow) -> usize {
    let Some(last) = count.checked_sub(1) else {
        return 0;
    };
    let index = index.min(last);
    match arrow {
        Arrow::Left => index.saturating_sub(1),
        Arrow::Right => (index + 1).min(last),
        Arrow::Up => index.checked_sub(GRID_COLUMNS).unwrap_or(index),
        Arrow::Down if index / GRID_COLUMNS < last / GRID_COLUMNS => {
            (index + GRID_COLUMNS).min(last)
        }
        Arrow::Down => index,
    }
}

/// Where the picker's grid, scrolled `scroll_y` down, must scroll for cell `index` to show
/// whole, if it does not.
pub(crate) fn scroll_to_show(index: usize, scroll_y: f32) -> Option<f32> {
    let top = (index / GRID_COLUMNS) as f32 * (GRID_CELL + GRID_GAP);
    let bottom = top + GRID_CELL;
    if top < scroll_y {
        Some(top)
    } else if bottom > scroll_y + GRID_HEIGHT {
        Some(bottom - GRID_HEIGHT)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, fontdb};
    use entmoot_proto::is_valid_soundboard_emoji;

    use super::*;
    use crate::chat::QUICK_REACTIONS;

    #[test]
    fn searches_find_emoji_by_name_shortcode_or_the_emoji_itself() {
        assert!(search("").is_empty());
        assert!(search("duck").contains(&"🦆"));
        assert!(search(":duck:").contains(&"🦆"));
        assert!(search("Red HEART").contains(&"❤️"));
        assert_eq!(search(" 🦆 ").first(), Some(&"🦆"));
        assert!(search("🦆 🦆").is_empty());
        assert!(search(":+1:").contains(&"👍"));
        let ant = search("ant");
        assert!(ant.contains(&"🐜"));
        assert!(
            !ant.contains(&"🐘"),
            "a word matches the starts of words: “ant” does not find “elephant”"
        );
        assert_eq!(search("a").len(), MAX_SEARCH_RESULTS);
    }

    #[test]
    fn searches_put_shortcodes_first() {
        let dog = search("dog");
        assert_eq!(
            dog.first(),
            Some(&"🐶"),
            "the exact shortcode leads: {dog:?}"
        );
        let found = search("do");
        let at = |emoji| found.iter().position(|e| *e == emoji).unwrap();
        // `:dolphin:` starts with the search; “down arrow” only has a word that does.
        assert!(at("🐬") < at("⬇️"), "{found:?}");
        assert_eq!(search(":+1:").first(), Some(&"👍"));
    }

    #[test]
    fn emoji_describe_themselves() {
        assert_eq!(describe("🐕"), Some(("Dog".to_string(), Some("dog2"))));
        assert_eq!(describe("dog"), None);
    }

    #[test]
    fn only_one_to_three_emoji_are_jumbo() {
        for text in ["🐕", "🐕🐕🐕", " 🐕 🎉 ", "👨‍👩‍👧‍👦", "🇸🇪🇸🇪", "❤️"]
        {
            assert!(is_jumbo(text), "{text}");
        }
        for text in ["", "   ", "🐕🐕🐕🐕", "hi 🐕", "🐕!", "1", "123", "ok"] {
            assert!(!is_jumbo(text), "{text}");
        }
    }

    #[test]
    fn arrows_move_through_the_grid() {
        // 20 emoji: rows of 9, 9 and 2.
        assert_eq!(step(0, 20, Arrow::Left), 0);
        assert_eq!(step(0, 20, Arrow::Right), 1);
        assert_eq!(step(19, 20, Arrow::Right), 19);
        assert_eq!(step(4, 20, Arrow::Up), 4);
        assert_eq!(step(13, 20, Arrow::Up), 4);
        assert_eq!(step(4, 20, Arrow::Down), 13);
        assert_eq!(step(16, 20, Arrow::Down), 19, "onto the shorter last row");
        assert_eq!(step(19, 20, Arrow::Down), 19);
        assert_eq!(step(5, 0, Arrow::Down), 0);
    }

    #[test]
    fn the_grid_scrolls_to_show_the_highlighted_emoji() {
        let row = GRID_CELL + GRID_GAP;
        assert_eq!(scroll_to_show(0, 0.0), None);
        assert_eq!(
            scroll_to_show(GRID_COLUMNS * 5, 0.0),
            None,
            "the sixth row shows"
        );
        assert_eq!(
            scroll_to_show(GRID_COLUMNS * 6, 0.0),
            Some(6.0 * row + GRID_CELL - GRID_HEIGHT)
        );
        assert_eq!(scroll_to_show(GRID_COLUMNS, 3.0 * row), Some(row));
    }

    #[test]
    fn every_emoji_offered_is_a_valid_clip_icon() {
        for tab in EmojiTab::all() {
            for emoji in tab.emojis() {
                assert!(emojis::get(emoji).is_some(), "{emoji} is not an emoji");
                assert!(is_valid_soundboard_emoji(emoji), "{emoji} is no clip icon");
            }
        }
    }

    /// Every emoji the app offers is one glyph of the bundled font, as `iced` shapes it, with
    /// no other font to fall back to: the font knows each, sequences (flags, families) included.
    #[test]
    fn the_bundled_font_draws_every_emoji_offered() {
        let mut fonts = fontdb::Database::new();
        fonts.load_font_data(EMOJI_FONT_BYTES.to_vec());
        let family = fonts.faces().next().map(|face| face.families[0].0.clone());
        let Font {
            family: iced::font::Family::Name(name),
            ..
        } = EMOJI_FONT
        else {
            panic!("EMOJI_FONT names no family");
        };
        assert_eq!(family.as_deref(), Some(name));

        let mut system = FontSystem::new_with_locale_and_db("en-US".into(), fonts);
        let attrs = Attrs::new().family(Family::Name(name));
        let offered = emojis::iter()
            .map(|e| e.as_str())
            .chain(QUICK_REACTIONS.iter().copied());
        let missing: Vec<&str> = offered
            .filter(|emoji| {
                let mut buffer = Buffer::new(&mut system, Metrics::new(18.0, 22.0));
                buffer.set_text(&mut system, emoji, &attrs, Shaping::Advanced, None);
                buffer.shape_until_scroll(&mut system, false);
                let glyphs: Vec<u16> = buffer
                    .layout_runs()
                    .flat_map(|run| run.glyphs.iter().map(|glyph| glyph.glyph_id))
                    .collect();
                glyphs.len() != 1 || glyphs[0] == 0
            })
            .collect();
        assert!(missing.is_empty(), "not in the emoji font: {missing:?}");
    }
}
