//! Message search: the words searched for and the messages found, for the search panel.

use std::ops::Range;

use entmoot_proto::wire::{ChatEvent, ChatMessage, SearchMessagesResponse, chat_event};

/// Messages asked for at a time.
pub const SEARCH_PAGE_LIMIT: u32 = 25;

/// Query words at least this many bytes long also find longer words that start with them, as on
/// the server.
const MIN_PREFIX_BYTES: usize = 3;

/// Characters shown before the first word found when an excerpt starts further into its message.
const EXCERPT_LEAD: usize = 30;

/// A search of the server's messages, while its panel is open.
#[derive(Debug, Default)]
pub struct MessageSearch {
    /// The text in the search field.
    pub input: String,
    /// The words last searched for; empty before the first search.
    pub query: String,
    /// The messages found so far, newest first.
    pub results: Vec<ChatMessage>,
    /// Whether there are more, older ones to load.
    pub has_more: bool,
    /// What the search is doing.
    pub status: SearchStatus,
}

/// What a [`MessageSearch`] is doing.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum SearchStatus {
    /// Nothing: there was no search yet, or its results are in.
    #[default]
    Idle,
    /// Waiting for the messages older than this one (`None` = the newest).
    Searching(Option<String>),
    /// The last request failed, for this reason.
    Failed(String),
}

impl MessageSearch {
    /// Starts a search for the typed words, and returns them, unless there are none.
    pub fn submit(&mut self) -> Option<String> {
        let query = self.input.trim();
        if query.is_empty() {
            return None;
        }
        *self = Self {
            input: self.input.clone(),
            query: query.to_string(),
            status: SearchStatus::Searching(None),
            ..Self::default()
        };
        Some(self.query.clone())
    }

    /// Starts loading more results, and returns the words and the message to go on from, unless
    /// there are no more or a request is under way.
    pub fn begin_load_more(&mut self) -> Option<(String, Option<String>)> {
        if !self.has_more || matches!(self.status, SearchStatus::Searching(_)) {
            return None;
        }
        let last = self.results.last().map(|r| r.id.clone());
        self.status = SearchStatus::Searching(last.clone());
        Some((self.query.clone(), last))
    }

    /// Applies the answer to the search for `query` from `before_message_id` on, unless it is no
    /// longer the one we wait for.
    pub fn apply_results(
        &mut self,
        query: &str,
        before_message_id: Option<String>,
        result: Result<SearchMessagesResponse, String>,
    ) {
        if query != self.query || self.status != SearchStatus::Searching(before_message_id) {
            return;
        }
        match result {
            Ok(found) => {
                self.results.extend(found.messages);
                self.has_more = found.has_more;
                self.status = SearchStatus::Idle;
            }
            Err(error) => self.status = SearchStatus::Failed(error),
        }
    }

    /// Keeps the results in step with the messages edited and deleted since.
    pub fn apply_chat_event(&mut self, ev: &ChatEvent) {
        match &ev.event {
            Some(chat_event::Event::MessageEdited(msg)) => {
                if let Some(result) = self.results.iter_mut().find(|r| r.id == msg.id) {
                    result.clone_from(msg);
                }
            }
            Some(chat_event::Event::MessageDeleted(deleted)) => {
                self.results.retain(|r| r.id != deleted.message_id);
            }
            _ => {}
        }
    }

    /// Drops the messages found in channels `keep` rejects (deleted channels).
    pub fn retain_channels(&mut self, keep: impl Fn(&str) -> bool) {
        self.results.retain(|r| keep(&r.channel_id));
    }

    /// Drops the results and any request under way, but keeps the text in the search field.
    pub fn reset(&mut self) {
        *self = Self {
            input: std::mem::take(&mut self.input),
            ..Self::default()
        };
    }
}

/// At most `max_chars` characters of `text` on one line, around the first word that `query`
/// finds, in pieces that each are such a word (`true`) or the text between them. Words found
/// only once accents are ignored are not pointed out.
pub fn excerpt(text: &str, query: &str, max_chars: usize) -> Vec<(String, bool)> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted: Vec<String> = word_ranges(query)
        .map(|range| query[range].to_lowercase())
        .collect();
    let found: Vec<Range<usize>> = word_ranges(&line)
        .filter(|range| {
            let word = line[range.clone()].to_lowercase();
            wanted.iter().any(|wanted| {
                word == *wanted || wanted.len() >= MIN_PREFIX_BYTES && word.starts_with(wanted)
            })
        })
        .collect();

    let mut start = 0;
    if line.chars().count() > max_chars
        && let Some(first) = found.first()
        && let Some((lead, _)) = line[..first.start].char_indices().nth_back(EXCERPT_LEAD)
    {
        // At the start of a word, if one starts before the first word found.
        start = line[lead..first.start]
            .find(' ')
            .map_or(lead, |space| lead + space + 1);
    }
    let end = line[start..]
        .char_indices()
        .nth(max_chars)
        .map_or(line.len(), |(length, _)| start + length);

    let mut pieces = Vec::new();
    let mut plain = String::from(if start > 0 { "…" } else { "" });
    let mut at = start;
    for range in found {
        let range = range.start..range.end.min(end);
        if range.is_empty() {
            break;
        }
        plain.push_str(&line[at..range.start]);
        if !plain.is_empty() {
            pieces.push((std::mem::take(&mut plain), false));
        }
        at = range.end;
        pieces.push((line[range].to_string(), true));
    }
    plain.push_str(&line[at..end]);
    if end < line.len() {
        plain.push('…');
    }
    if !plain.is_empty() {
        pieces.push((plain, false));
    }
    pieces
}

/// Where the words of `text` are: its runs of letters and digits, as the server splits it.
fn word_ranges(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut rest = 0;
    std::iter::from_fn(move || {
        let start = rest + text[rest..].find(char::is_alphanumeric)?;
        rest = text[start..]
            .find(|c: char| !c.is_alphanumeric())
            .map_or(text.len(), |length| start + length);
        Some(start..rest)
    })
}

#[cfg(test)]
mod tests {
    use entmoot_proto::wire::MessageDeleted;

    use super::*;

    fn msg(id: &str) -> ChatMessage {
        ChatMessage {
            id: id.into(),
            channel_id: format!("channel of {id}"),
            content: "words".into(),
            ..ChatMessage::default()
        }
    }

    fn found(ids: &[&str], has_more: bool) -> Result<SearchMessagesResponse, String> {
        Ok(SearchMessagesResponse {
            messages: ids.iter().map(|id| msg(id)).collect(),
            has_more,
        })
    }

    fn ids(search: &MessageSearch) -> Vec<&str> {
        search.results.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn results_come_in_page_by_page_and_stale_ones_are_ignored() {
        let mut search = MessageSearch {
            input: "  ".into(),
            ..MessageSearch::default()
        };
        assert_eq!(search.submit(), None);
        search.input = " old ".into();
        assert_eq!(search.submit().as_deref(), Some("old"));
        search.input = "new".into();
        assert_eq!(search.submit().as_deref(), Some("new"));
        search.apply_results("old", None, found(&["9"], false));
        assert_eq!(ids(&search), [""; 0], "searched for something else since");
        search.apply_results("new", None, found(&["5", "4"], true));
        assert_eq!(ids(&search), ["5", "4"]);

        // The next page goes on from the last result, though that is deleted meanwhile.
        let next = search.begin_load_more();
        assert_eq!(next, Some(("new".into(), Some("4".into()))));
        assert_eq!(search.begin_load_more(), None, "already loading");
        search.apply_chat_event(&ChatEvent {
            event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
                message_id: "4".into(),
                channel_id: "channel of 4".into(),
            })),
        });
        search.apply_results("new", Some("4".into()), found(&["3", "2"], false));
        assert_eq!(ids(&search), ["5", "3", "2"]);
        assert_eq!(search.begin_load_more(), None, "no more");

        // Edits show; results in deleted channels go.
        search.apply_chat_event(&ChatEvent {
            event: Some(chat_event::Event::MessageEdited(ChatMessage {
                content: "edited".into(),
                ..msg("3")
            })),
        });
        assert_eq!(search.results[1].content, "edited");
        search.retain_channels(|id| id != "channel of 5");
        assert_eq!(ids(&search), ["3", "2"]);

        // A failure leaves the results there were, and can be retried.
        search.has_more = true;
        assert!(search.begin_load_more().is_some());
        search.apply_results("new", Some("2".into()), Err("no".into()));
        assert_eq!(search.status, SearchStatus::Failed("no".into()));
        assert_eq!(ids(&search), ["3", "2"]);
        assert!(search.begin_load_more().is_some());

        search.reset();
        assert_eq!((search.input.as_str(), search.query.as_str()), ("new", ""));
        assert_eq!(search.status, SearchStatus::Idle);
    }

    #[test]
    fn excerpts_point_out_the_words_found() {
        let marked = |text: &str, query: &str, max_chars: usize| {
            excerpt(text, query, max_chars)
                .into_iter()
                .map(|(piece, hit)| if hit { format!("[{piece}]") } else { piece })
                .collect::<String>()
        };
        assert_eq!(
            marked("The streams'\n AUDIO is ok, okay?", "audio stream ok", 80),
            "The [streams]' [AUDIO] is [ok], okay?"
        );
        assert_eq!(marked("Ärlig ärla", "ärl", 80), "[Ärlig] [ärla]");
        assert_eq!(
            marked("`track_id` here", "track_id", 80),
            "`[track]_[id]` here"
        );
        assert_eq!(marked("nothing here", "", 80), "nothing here");
        assert_eq!(marked("", "word", 80), "");

        // A long text is cut to a few words before the first one found.
        let long = format!("{}needle {}", "hay ".repeat(50), "straw ".repeat(50));
        assert_eq!(
            marked(&long, "needle", 50),
            "…hay hay hay hay hay hay hay [needle] straw straw str…"
        );
        assert_eq!(marked(&long, "hay", 10), "[hay] [hay] [ha]…");
        assert_eq!(marked("åäöåäöåäö", "other", 3), "åäö…");
    }
}
