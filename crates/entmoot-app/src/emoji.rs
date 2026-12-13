//! The emoji the app offers, and the font it draws them in: Noto Color Emoji, bundled so every
//! computer shows the same emoji, including ones with no emoji font of their own.

use emojis::Group;
use iced::Font;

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

    /// The emoji on the tab's button.
    pub(crate) fn icon(self) -> &'static str {
        match self {
            Self::Suggested => "⭐",
            Self::Group(group) => match group {
                Group::SmileysAndEmotion => "😀",
                Group::PeopleAndBody => "👋",
                Group::AnimalsAndNature => "🐶",
                Group::FoodAndDrink => "🍔",
                Group::TravelAndPlaces => "🚗",
                Group::Activities => "⚽",
                Group::Objects => "💡",
                Group::Symbols => "🔣",
                Group::Flags => "🏁",
            },
        }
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

/// The emoji `query` finds: the emoji itself if `query` is one (such as one pasted in), then
/// those with every word of `query` starting a word of their name or of a shortcode (as in
/// `:duck:`); at most [`MAX_SEARCH_RESULTS`].
pub(crate) fn search(query: &str) -> Vec<&'static str> {
    let query = query.trim();
    let mut found: Vec<&'static str> = emojis::get(query).map(|e| e.as_str()).into_iter().collect();
    let lowered = query.to_lowercase();
    let words: Vec<&str> = lowered
        .split(|c: char| c.is_whitespace() || c == ':')
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return found;
    }
    for emoji in emojis::iter() {
        if found.len() >= MAX_SEARCH_RESULTS {
            break;
        }
        let name = emoji.name().to_lowercase();
        let matches = words.iter().all(|word| {
            name.split(|c: char| !c.is_alphanumeric())
                .chain(emoji.shortcodes().flat_map(|code| code.split('_')))
                .any(|part| part.starts_with(word))
        });
        if matches && !found.contains(&emoji.as_str()) {
            found.push(emoji.as_str());
        }
    }
    found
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
            .chain(EmojiTab::all().map(EmojiTab::icon))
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
