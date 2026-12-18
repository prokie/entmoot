//! Reactive text-chat view state, cached Markdown parsing, unread and mention tracking, and
//! timestamp formatting for `entmoot-app`.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use std::borrow::Cow;
use std::collections::HashMap;

use entmoot_client_core::MessagePage;
use entmoot_client_core::mention;
use entmoot_proto::wire::{
    ChatEvent, ChatMessage, ListMessagesResponse, ReadStateInfo, UserInfo, chat_event,
};
use iced::widget::markdown;

use crate::mentions::{self, MentionPick};

/// Curated quick-reaction emoji palette displayed in the per-message reaction picker.
pub const QUICK_REACTIONS: &[&str] = &["👍", "❤️", "😂", "🔥", "🎉", "👀", "🚀", "🙏"];

/// Default number of messages requested per history page.
pub const MESSAGE_PAGE_LIMIT: u32 = 50;

/// Members' display names by user ID, for showing mentions.
type Names = HashMap<String, String>;

/// Single chat message paired with its pre-parsed Iced Markdown items so rendering never re-parses
/// Markdown on every frame.
#[derive(Debug)]
pub struct RenderedMessage {
    /// Wire message metadata, author, timestamp, attachments, and reactions.
    pub msg: ChatMessage,
    /// Cached Iced Markdown AST items parsed from `msg.content` (with mentions as links), or
    /// `None` while a message with code blocks is parsed by a [`MarkdownJob`].
    pub markdown: Option<Vec<markdown::Item>>,
    /// IDs of the members the message mentions.
    mentions: Vec<String>,
}

impl RenderedMessage {
    /// Wraps a wire [`ChatMessage`] and parses its Markdown, or adds a job to `jobs` for it.
    fn new(msg: ChatMessage, names: &Names, jobs: &mut Vec<MarkdownJob>) -> Self {
        let mut rendered = Self {
            msg,
            markdown: None,
            mentions: Vec::new(),
        };
        rendered.parse(names, jobs);
        rendered
    }

    /// Updates the message in place, parsing its Markdown again if the content changed.
    fn update(&mut self, msg: ChatMessage, names: &Names, jobs: &mut Vec<MarkdownJob>) {
        let content_changed = msg.content != self.msg.content;
        self.msg = msg;
        if content_changed {
            self.parse(names, jobs);
        }
    }

    /// Whether the message mentions the member `user_id`.
    pub fn mentions(&self, user_id: &str) -> bool {
        self.mentions.iter().any(|id| id == user_id)
    }

    /// Parses the content right away, unless it has code blocks: highlighting them can take
    /// tens of milliseconds, so they go to a [`MarkdownJob`] off the UI thread.
    fn parse(&mut self, names: &Names, jobs: &mut Vec<MarkdownJob>) {
        let content = &self.msg.content;
        self.mentions = mention::mentioned_user_ids(content)
            .into_iter()
            .map(str::to_string)
            .collect();
        let source = markdown_source(content, names);
        if source.contains("```") || source.contains("~~~") {
            self.markdown = None;
            jobs.push(MarkdownJob {
                channel_id: self.msg.channel_id.clone(),
                message_id: self.msg.id.clone(),
                content: source.into_owned(),
            });
        } else {
            self.markdown = Some(markdown::parse(&source).collect());
        }
    }
}

/// The Markdown shown for `content`: bare URLs become links and mentions become links reading
/// `@Name`.
fn markdown_source<'a>(content: &'a str, names: &Names) -> Cow<'a, str> {
    match crate::links::autolink_markdown(content) {
        Cow::Borrowed(s) => mentions::to_markdown(s, |id| names.get(id).map(String::as_str)),
        Cow::Owned(s) => Cow::Owned(
            mentions::to_markdown(&s, |id| names.get(id).map(String::as_str)).into_owned(),
        ),
    }
}

/// A message's Markdown to parse off the UI thread, with syntax highlighting of its code blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownJob {
    /// Channel of the message.
    pub channel_id: String,
    /// The message.
    pub message_id: String,
    /// The Markdown to parse: the message's content with mentions as links. The result is
    /// dropped if the message, or a name it mentions, has changed since.
    pub content: String,
}

/// The result of a [`MarkdownJob`].
#[derive(Debug, Clone)]
pub struct ParsedMarkdown {
    /// The job that was run.
    pub job: MarkdownJob,
    /// The parsed Markdown.
    pub items: Vec<markdown::Item>,
}

impl MarkdownJob {
    /// Parses the content on a blocking thread. Returns `None` if parsing panicked, leaving the
    /// message shown as plain text.
    pub async fn run(self) -> Option<ParsedMarkdown> {
        let content = self.content.clone();
        match tokio::task::spawn_blocking(move || markdown::parse(&content).collect()).await {
            Ok(items) => Some(ParsedMarkdown { job: self, items }),
            Err(e) => {
                tracing::error!(
                    message_id = %self.message_id,
                    error = %e,
                    "Markdown parsing failed; showing the message as plain text"
                );
                None
            }
        }
    }
}

/// Cached message history and pagination state for one text channel: its newest messages, or an
/// older part of it while a message found there is shown.
#[derive(Debug, Default)]
pub struct ChannelChatState {
    /// Messages in chronological (oldest-to-newest) order, deduplicated by ULID, with none
    /// missing in between.
    pub messages: Vec<RenderedMessage>,
    /// True if the server indicated older messages exist before `messages[0]`.
    pub has_more: bool,
    /// True while an older part of the channel is shown, with newer messages after the last of
    /// `messages`. New messages are then left out, as they don't follow it.
    pub has_newer: bool,
    /// True after at least one initial page load completed for this channel.
    pub loaded: bool,
    /// The page a `LoadMessages` request in flight asked for.
    pub loading: Option<MessagePage>,
    /// The newest message left out since the request in flight was sent: its answer may claim to
    /// reach the newest message without having this one.
    left_out: Option<String>,
}

/// Pending reply context displayed above the message composer.
#[derive(Debug, Clone)]
pub struct ReplyTarget {
    /// Channel containing the message being replied to.
    pub channel_id: String,
    /// ULID of the parent message.
    pub message_id: String,
    /// Author display name for preview banner.
    pub author_name: String,
    /// Short one-line snippet of the parent message.
    pub snippet: String,
}

/// Active inline edit state for a single message authored by the local user.
#[derive(Debug, Clone)]
pub struct EditTarget {
    /// ULID of the message being edited.
    pub message_id: String,
    /// Live editable text buffer, with mentions as `@Name`.
    pub draft: String,
    /// Whom the `@Name`s in the draft mention.
    pub mention_picks: Vec<MentionPick>,
}

/// Identifies a single selectable text block inside a chat message (paragraph, heading, or code
/// block) so only one block holds an active selection at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionBlock {
    /// ID of the chat message containing this block.
    pub message_id: String,
    /// Zero-based index of this selectable block within the message.
    pub block_index: usize,
}

/// Text currently selected by the user in chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSelection {
    /// Which block holds the selection.
    pub block: SelectionBlock,
    /// Selected plain text ready to copy.
    pub text: String,
}

/// Side effects requested by [`ChatStore`] mutations (such as persisting `MarkRead` or snapping
/// the chat timeline to the bottom).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ChatApplyOutcome {
    /// When `Some((channel_id, message_id))`, the caller should send `ClientCommand::MarkRead`.
    pub mark_read: Option<(String, String)>,
    /// True when the visible chat timeline should snap to the latest message at the bottom.
    pub snap_to_bottom: bool,
    /// True when the timeline should scroll to show [`ChatStore::jumped_to`], now and once
    /// `markdown_jobs` are done (code blocks then change height).
    pub show_jump_target: bool,
    /// Messages whose Markdown the caller should parse with [`MarkdownJob::run`] and hand back
    /// to [`ChatStore::apply_parsed_markdown`].
    pub markdown_jobs: Vec<MarkdownJob>,
    /// True when a new message from someone else mentions us.
    pub mentioned: bool,
}

/// Per-server reactive chat store owning channel timelines, drafts, reply/edit state, and unread
/// and mention counters.
#[derive(Debug, Default)]
pub struct ChatStore {
    channels: HashMap<String, ChannelChatState>,
    read_states: HashMap<String, String>,
    unread_counts: HashMap<String, usize>,
    /// Unread messages that mention us, by channel.
    mention_counts: HashMap<String, usize>,
    drafts: HashMap<String, String>,
    /// Members picked from the mention suggestions for each channel's draft.
    mention_picks: HashMap<String, Vec<MentionPick>>,
    /// Display names of the members, and of those who left since we connected.
    names: Names,
    /// Active reply target shown above the composer.
    pub replying_to: Option<ReplyTarget>,
    /// Active inline edit state, if editing a message.
    pub editing: Option<EditTarget>,
    /// Message ID whose quick-reaction picker strip is currently expanded.
    pub reaction_picker_for: Option<String>,
    /// Message ID whose right-click context menu is currently open.
    pub message_menu: Option<String>,
    /// Text currently highlighted inside a chat message.
    pub selection: Option<ChatSelection>,
    /// The found message we jumped to, lit up in the timeline until we go elsewhere.
    pub jumped_to: Option<String>,
}

impl ChatStore {
    /// Hydrates initial per-channel read markers returned in `AuthSuccess`.
    pub fn from_read_states(read_states: Vec<ReadStateInfo>) -> Self {
        let mut store = Self::default();
        for rs in read_states {
            store
                .read_states
                .insert(rs.channel_id, rs.last_read_message_id);
        }
        store
    }

    /// Returns cached timeline state for `channel_id`, if any.
    pub fn channel(&self, channel_id: &str) -> Option<&ChannelChatState> {
        self.channels.get(channel_id)
    }

    /// Returns the number of unread messages accumulated in `channel_id`.
    pub fn unread_count(&self, channel_id: &str) -> usize {
        self.unread_counts.get(channel_id).copied().unwrap_or(0)
    }

    /// Returns the number of unread messages in `channel_id` that mention us.
    pub fn mention_count(&self, channel_id: &str) -> usize {
        self.mention_counts.get(channel_id).copied().unwrap_or(0)
    }

    /// Learns the members' display names, and shows renamed members' new names on the messages
    /// they wrote, the reply being written to them, and mentions of them. Returns jobs for
    /// messages that mention someone renamed and have code blocks (the others are parsed again
    /// now). Members who left keep their name.
    pub fn set_members(&mut self, users: &[UserInfo]) -> Vec<MarkdownJob> {
        let mut renamed = Vec::new();
        for user in users {
            if self.names.get(&user.id) != Some(&user.display_name) {
                self.names
                    .insert(user.id.clone(), user.display_name.clone());
                renamed.push(user);
            }
        }
        let mut jobs = Vec::new();
        if renamed.is_empty() {
            return jobs;
        }
        let tokens: Vec<String> = renamed.iter().map(|u| mention::token(&u.id)).collect();
        for state in self.channels.values_mut() {
            for rendered in &mut state.messages {
                if let Some(author) = renamed.iter().find(|u| u.id == rendered.msg.author_id) {
                    rendered.msg.author_name.clone_from(&author.display_name);
                }
                if tokens
                    .iter()
                    .any(|token| rendered.msg.content.contains(token))
                {
                    rendered.parse(&self.names, &mut jobs);
                }
            }
        }
        if let Some(reply) = self.replying_to.as_mut()
            && let Some(parent) = self
                .channels
                .get(&reply.channel_id)
                .and_then(|state| state.messages.iter().find(|r| r.msg.id == reply.message_id))
        {
            reply.author_name.clone_from(&parent.msg.author_name);
        }
        jobs
    }

    /// `content` with each mention as `@Name`, for plain text.
    pub fn display_text<'a>(&self, content: &'a str) -> Cow<'a, str> {
        mentions::to_plain(content, |id| self.names.get(id).map(String::as_str))
    }

    /// A one-line preview of `msg` for replies: its text, or else what it attaches.
    pub fn snippet(&self, msg: &ChatMessage, max_chars: usize) -> String {
        if !msg.content.trim().is_empty() {
            return single_line_snippet(&self.display_text(&msg.content), max_chars);
        }
        match msg.attachments.as_slice() {
            [] => String::new(),
            [only] => single_line_snippet(&format!("[{}]", only.filename), max_chars),
            many => format!("[{} files]", many.len()),
        }
    }

    /// Remembers that `pick` was chosen from the suggestions while writing in `channel_id`.
    pub fn pick_mention(&mut self, channel_id: &str, pick: MentionPick) {
        self.mention_picks
            .entry(channel_id.to_string())
            .or_default()
            .push(pick);
    }

    /// Takes the members picked from the suggestions for `channel_id`'s draft.
    pub fn take_mention_picks(&mut self, channel_id: &str) -> Vec<MentionPick> {
        self.mention_picks.remove(channel_id).unwrap_or_default()
    }

    /// Returns the current unsent composer draft for `channel_id`.
    pub fn draft(&self, channel_id: &str) -> &str {
        self.drafts
            .get(channel_id)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Updates the unsent composer draft for `channel_id`.
    pub fn set_draft(&mut self, channel_id: &str, value: String) {
        self.drafts.insert(channel_id.to_string(), value);
    }

    /// Whether an older part of `channel_id` is loaded instead of its newest messages.
    pub fn shows_older_part(&self, channel_id: &str) -> bool {
        self.channels
            .get(channel_id)
            .is_some_and(|state| state.has_newer)
    }

    /// Marks `channel_id` as loading and returns `true` if a fresh `LoadMessages` should be
    /// issued. An older part of the channel is dropped for its newest messages.
    pub fn begin_initial_load(&mut self, channel_id: &str) -> bool {
        let state = self.channels.entry(channel_id.to_string()).or_default();
        if state.has_newer {
            *state = ChannelChatState::default();
        }
        if state.loaded || state.loading.is_some() {
            return false;
        }
        state.loading = Some(MessagePage::Newest);
        true
    }

    /// Marks `channel_id` as loading an older page and returns the page to load if pagination is
    /// possible.
    pub fn begin_load_older(&mut self, channel_id: &str) -> Option<MessagePage> {
        let state = self.channels.get_mut(channel_id)?;
        if state.loading.is_some() || !state.has_more {
            return None;
        }
        let page = MessagePage::Before(state.messages.first()?.msg.id.clone());
        state.loading = Some(page.clone());
        Some(page)
    }

    /// Marks `channel_id` as loading the messages after the older part shown, and returns the
    /// page to load if there are any.
    pub fn begin_load_newer(&mut self, channel_id: &str) -> Option<MessagePage> {
        let state = self.channels.get_mut(channel_id)?;
        if state.loading.is_some() || !state.has_newer {
            return None;
        }
        let page = MessagePage::After(state.messages.last()?.msg.id.clone());
        state.loading = Some(page.clone());
        state.left_out = None;
        Some(page)
    }

    /// Lights up `message_id` in `channel_id`. Unless it is loaded already, drops the channel's
    /// messages for those around it and returns the page to load.
    pub fn begin_jump(&mut self, channel_id: &str, message_id: &str) -> Option<MessagePage> {
        self.jumped_to = Some(message_id.to_string());
        if self.channels.get(channel_id).is_some_and(|state| {
            state.loaded && state.messages.iter().any(|r| r.msg.id == message_id)
        }) {
            return None;
        }
        let page = MessagePage::Around(message_id.to_string());
        self.channels.insert(
            channel_id.to_string(),
            ChannelChatState {
                has_newer: true,
                loading: Some(page.clone()),
                ..ChannelChatState::default()
            },
        );
        Some(page)
    }

    /// Clears any local unread badge for `channel_id` and returns `(channel_id, latest_msg_id)` if
    /// the read marker advanced and should be persisted via `ClientCommand::MarkRead`. Does
    /// nothing while an older part of the channel is shown.
    pub fn mark_channel_visible(&mut self, channel_id: &str) -> Option<(String, String)> {
        if self.shows_older_part(channel_id) {
            return None;
        }
        self.unread_counts.remove(channel_id);
        self.mention_counts.remove(channel_id);
        let latest_id = self
            .channels
            .get(channel_id)
            .and_then(|ch| ch.messages.last())
            .map(|r| r.msg.id.clone())?;
        self.advance_read_marker(channel_id, &latest_id)
    }

    /// Applies a page returned by `ClientUpdate::MessagesLoaded`, unless we have asked for
    /// another part of the channel since.
    pub fn apply_messages_loaded(
        &mut self,
        channel_id: String,
        page: &MessagePage,
        history: ListMessagesResponse,
        visible_channel: Option<&str>,
    ) -> ChatApplyOutcome {
        let mut outcome = ChatApplyOutcome::default();
        let Some(state) = self
            .channels
            .get_mut(&channel_id)
            .filter(|state| state.loading.as_ref() == Some(page))
        else {
            return outcome;
        };
        state.loading = None;
        state.loaded = true;
        if !matches!(page, MessagePage::After(_)) {
            state.has_more = history.has_more;
        }
        for msg in history.messages {
            upsert_sorted_message(
                &mut state.messages,
                msg,
                &self.names,
                &mut outcome.markdown_jobs,
            );
        }

        if matches!(page, MessagePage::After(_) | MessagePage::Around(_)) {
            let last = state.messages.last().map(|r| r.msg.id.as_str());
            state.has_newer = history.has_newer || state.left_out.as_deref() > last;
        }

        if visible_channel == Some(channel_id.as_str()) {
            if !matches!(page, MessagePage::Before(_)) {
                outcome.mark_read = self.mark_channel_visible(&channel_id);
            }
            outcome.snap_to_bottom = *page == MessagePage::Newest;
            outcome.show_jump_target = matches!(page, MessagePage::Around(_));
        }
        outcome
    }

    /// Forgets that `page` was loading, as that failed. Returns true if the channel's newest
    /// messages should be loaded in its place: a jump that failed left the channel empty.
    pub fn load_failed(&mut self, channel_id: &str, page: &MessagePage) -> bool {
        let Some(state) = self
            .channels
            .get_mut(channel_id)
            .filter(|state| state.loading.as_ref() == Some(page))
        else {
            return false;
        };
        state.loading = None;
        matches!(page, MessagePage::Around(_)) && self.begin_initial_load(channel_id)
    }

    /// Applies a real-time [`ChatEvent`] pushed by the server.
    pub fn apply_chat_event(
        &mut self,
        ev: ChatEvent,
        self_user_id: &str,
        visible_channel: Option<&str>,
    ) -> ChatApplyOutcome {
        let mut outcome = ChatApplyOutcome::default();
        match ev.event {
            Some(chat_event::Event::MessageCreated(msg)) => {
                let channel_id = msg.channel_id.clone();
                let msg_id = msg.id.clone();
                let is_self = msg.author_id == self_user_id;
                let mentions_us = !is_self && mention::mentions(&msg.content, self_user_id);

                let state = self.channels.entry(channel_id.clone()).or_default();
                let left_out = state.has_newer;
                let is_new = if left_out {
                    state.left_out = state.left_out.take().max(Some(msg_id.clone()));
                    true
                } else {
                    upsert_sorted_message(
                        &mut state.messages,
                        msg,
                        &self.names,
                        &mut outcome.markdown_jobs,
                    )
                };
                outcome.mentioned = is_new && mentions_us;

                if !left_out && visible_channel == Some(channel_id.as_str()) {
                    self.unread_counts.remove(&channel_id);
                    self.mention_counts.remove(&channel_id);
                    outcome.mark_read = self.advance_read_marker(&channel_id, &msg_id);
                    outcome.snap_to_bottom = true;
                } else if is_new && !is_self && self.is_unread(&channel_id, &msg_id) {
                    *self.unread_counts.entry(channel_id.clone()).or_insert(0) += 1;
                    if mentions_us {
                        *self.mention_counts.entry(channel_id).or_insert(0) += 1;
                    }
                }
            }
            Some(chat_event::Event::MessageEdited(msg)) => {
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|s| s.block.message_id == msg.id)
                {
                    self.selection = None;
                }
                if let Some(state) = self.channels.get_mut(&msg.channel_id)
                    && let Some(existing) = state.messages.iter_mut().find(|r| r.msg.id == msg.id)
                {
                    existing.update(msg, &self.names, &mut outcome.markdown_jobs);
                }
            }
            Some(chat_event::Event::MessageDeleted(del)) => {
                if let Some(state) = self.channels.get_mut(&del.channel_id) {
                    state.messages.retain(|r| r.msg.id != del.message_id);
                }
                if self
                    .replying_to
                    .as_ref()
                    .is_some_and(|r| r.message_id == del.message_id)
                {
                    self.replying_to = None;
                }
                if self
                    .editing
                    .as_ref()
                    .is_some_and(|e| e.message_id == del.message_id)
                {
                    self.editing = None;
                }
                if self.reaction_picker_for.as_deref() == Some(del.message_id.as_str()) {
                    self.reaction_picker_for = None;
                }
                if self.message_menu.as_deref() == Some(del.message_id.as_str()) {
                    self.message_menu = None;
                }
                if self
                    .selection
                    .as_ref()
                    .is_some_and(|s| s.block.message_id == del.message_id)
                {
                    self.selection = None;
                }
            }
            Some(chat_event::Event::ReactionsUpdated(upd)) => {
                if let Some(state) = self.channels.get_mut(&upd.channel_id)
                    && let Some(existing) = state
                        .messages
                        .iter_mut()
                        .find(|r| r.msg.id == upd.message_id)
                {
                    existing.msg.reactions = upd.reactions;
                }
            }
            None => {}
        }
        outcome
    }

    /// Stores Markdown parsed by a [`MarkdownJob`], unless the message was edited or deleted,
    /// or a member it mentions renamed, since. Returns true if it is the newest message in its
    /// channel, which the timeline should still be at the bottom for.
    pub fn apply_parsed_markdown(&mut self, parsed: ParsedMarkdown) -> bool {
        let ParsedMarkdown { job, items } = parsed;
        let Some(state) = self.channels.get_mut(&job.channel_id) else {
            return false;
        };
        let Some(index) = state
            .messages
            .iter()
            .position(|r| r.msg.id == job.message_id)
        else {
            return false;
        };
        let rendered = &mut state.messages[index];
        if markdown_source(&rendered.msg.content, &self.names) != job.content {
            return false;
        }
        rendered.markdown = Some(items);
        index + 1 == state.messages.len() && !state.has_newer && self.jumped_to.is_none()
    }

    /// Drops the loaded messages, and an edit or reaction picker on one of them, so channels
    /// load afresh. Read markers, unread counts, drafts and the reply target stay.
    pub fn forget_messages(&mut self) {
        self.channels.clear();
        self.editing = None;
        self.reaction_picker_for = None;
        self.message_menu = None;
        self.selection = None;
        self.jumped_to = None;
    }

    /// Drops everything kept for channels `keep` rejects (deleted channels), including a reply
    /// or edit in progress there.
    pub fn retain_channels(&mut self, keep: impl Fn(&str) -> bool) {
        let editing_in_dropped_channel = self.editing.as_ref().is_some_and(|edit| {
            self.channels.iter().any(|(id, ch)| {
                !keep(id) && ch.messages.iter().any(|r| r.msg.id == edit.message_id)
            })
        });
        if editing_in_dropped_channel {
            self.editing = None;
        }
        let menu_in_dropped_channel = self.message_menu.as_ref().is_some_and(|menu_id| {
            self.channels
                .iter()
                .any(|(id, ch)| !keep(id) && ch.messages.iter().any(|r| &r.msg.id == menu_id))
        });
        if menu_in_dropped_channel {
            self.message_menu = None;
        }
        let selection_in_dropped_channel = self.selection.as_ref().is_some_and(|sel| {
            self.channels.iter().any(|(id, ch)| {
                !keep(id) && ch.messages.iter().any(|r| r.msg.id == sel.block.message_id)
            })
        });
        if selection_in_dropped_channel {
            self.selection = None;
        }
        if self
            .replying_to
            .as_ref()
            .is_some_and(|r| !keep(&r.channel_id))
        {
            self.replying_to = None;
        }
        self.channels.retain(|id, _| keep(id));
        self.read_states.retain(|id, _| keep(id));
        self.unread_counts.retain(|id, _| keep(id));
        self.mention_counts.retain(|id, _| keep(id));
        self.drafts.retain(|id, _| keep(id));
        self.mention_picks.retain(|id, _| keep(id));
    }

    /// Looks up a cached message inside `channel_id` (used for rendering reply previews).
    pub fn find_message(&self, channel_id: &str, message_id: &str) -> Option<&ChatMessage> {
        self.channels
            .get(channel_id)?
            .messages
            .iter()
            .find(|r| r.msg.id == message_id)
            .map(|r| &r.msg)
    }

    fn is_unread(&self, channel_id: &str, msg_id: &str) -> bool {
        self.read_states
            .get(channel_id)
            .is_none_or(|last_read| msg_id > last_read.as_str())
    }

    fn advance_read_marker(&mut self, channel_id: &str, msg_id: &str) -> Option<(String, String)> {
        let should_advance = self
            .read_states
            .get(channel_id)
            .is_none_or(|prev| msg_id > prev.as_str());
        if should_advance {
            self.read_states
                .insert(channel_id.to_string(), msg_id.to_string());
            Some((channel_id.to_string(), msg_id.to_string()))
        } else {
            None
        }
    }
}

/// Inserts `msg` into a ULID-sorted chronological vector, updating in place if already present.
/// Returns `true` if a new message was inserted.
fn upsert_sorted_message(
    list: &mut Vec<RenderedMessage>,
    msg: ChatMessage,
    names: &Names,
    jobs: &mut Vec<MarkdownJob>,
) -> bool {
    if let Some(existing) = list.iter_mut().find(|r| r.msg.id == msg.id) {
        existing.update(msg, names, jobs);
        return false;
    }
    let pos = list
        .binary_search_by(|r| r.msg.id.cmp(&msg.id))
        .unwrap_or_else(|idx| idx);
    list.insert(pos, RenderedMessage::new(msg, names, jobs));
    true
}

/// Collapses newlines and truncates text to at most `max_chars` characters for reply previews.
pub fn single_line_snippet(content: &str, max_chars: usize) -> String {
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// How long after a message its author's next one still joins it, shown without their name.
const GROUP_WINDOW_MS: i64 = 7 * 60_000;

/// Whether `msg` follows `previous` closely enough to be shown as part of it: the same author,
/// soon after, and not a reply (whose quote would separate them).
pub fn continues_group(previous: &ChatMessage, msg: &ChatMessage) -> bool {
    previous.author_id == msg.author_id
        && msg.reply_to_id.is_none()
        && (0..GROUP_WINDOW_MS).contains(&(msg.created_at_ms - previous.created_at_ms))
}

/// When a message sent at Unix millisecond `ms` was, in local time: `Today at 17:22`,
/// `Yesterday at 17:22` or `2026-12-03 17:22`.
pub fn format_timestamp_ms(ms: i64) -> String {
    local_time(ms).map_or_else(String::new, |at| {
        format_day_and_time(&at, Local::now().date_naive())
    })
}

/// The local time of day at Unix millisecond `ms`, such as `17:22`.
pub fn format_time_of_day_ms(ms: i64) -> String {
    local_time(ms).map_or_else(String::new, |at| at.format("%H:%M").to_string())
}

/// Unix millisecond `ms` in full, in local time and then in UTC, such as `Friday, 11 December
/// 2026 at 17:22:05` and `2026-12-11 16:22:05 UTC` on two lines.
pub fn format_full_timestamp_ms(ms: i64) -> String {
    match (local_time(ms), Utc.timestamp_millis_opt(ms).single()) {
        (Some(local), Some(utc)) => format!(
            "{}\n{}",
            local.format("%A, %-d %B %Y at %H:%M:%S"),
            utc.format("%Y-%m-%d %H:%M:%S UTC")
        ),
        _ => String::new(),
    }
}

/// Unix millisecond `ms` in the local time zone.
fn local_time(ms: i64) -> Option<DateTime<Local>> {
    Local.timestamp_millis_opt(ms).single()
}

/// `at` as its time of day, after `Today`, `Yesterday` or its date, as seen on `today`.
fn format_day_and_time<Tz: TimeZone>(at: &DateTime<Tz>, today: NaiveDate) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let time = at.format("%H:%M");
    let date = at.date_naive();
    if date == today {
        format!("Today at {time}")
    } else if today.pred_opt() == Some(date) {
        format!("Yesterday at {time}")
    } else {
        format!("{} {time}", at.format("%Y-%m-%d"))
    }
}

#[cfg(test)]
mod tests {
    use entmoot_proto::wire::{MessageDeleted, ReactionSummary, ReactionsUpdated};

    use super::*;

    fn sample_msg(id: &str, channel_id: &str, author_id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: id.to_string(),
            channel_id: channel_id.to_string(),
            author_id: author_id.to_string(),
            author_name: author_id.to_string(),
            content: content.to_string(),
            reply_to_id: None,
            created_at_ms: 1_700_000_000_000,
            edited_at_ms: None,
            attachments: Vec::new(),
            reactions: Vec::new(),
        }
    }

    /// A page of messages in channel `ch` with these IDs, saying whether there are older and
    /// newer ones.
    fn history(
        ids: &[&str],
        content: &str,
        has_more: bool,
        has_newer: bool,
    ) -> ListMessagesResponse {
        ListMessagesResponse {
            messages: ids
                .iter()
                .map(|id| sample_msg(id, "ch", "bob", content))
                .collect(),
            has_more,
            has_newer,
        }
    }

    fn message_created(id: &str) -> ChatEvent {
        ChatEvent {
            event: Some(chat_event::Event::MessageCreated(sample_msg(
                id, "ch", "bob", "hi",
            ))),
        }
    }

    fn shown(store: &ChatStore) -> Vec<&str> {
        let state = store.channel("ch").unwrap();
        state.messages.iter().map(|r| r.msg.id.as_str()).collect()
    }

    #[test]
    fn a_jump_shows_an_older_part_of_the_channel_until_it_is_back_at_the_newest() {
        let mut store = ChatStore::default();
        let around = MessagePage::Around("05".into());
        assert!(store.begin_initial_load("ch"));
        store.apply_messages_loaded(
            "ch".into(),
            &MessagePage::Newest,
            history(&["20", "21"], "hi", true, false),
            Some("ch"),
        );

        // A message that is loaded is only lit up.
        assert_eq!(store.begin_jump("ch", "20"), None);
        assert_eq!(store.jumped_to.as_deref(), Some("20"));
        assert_eq!(shown(&store), ["20", "21"]);

        // For an older one, those around it take the place of the newest, and what was asked for
        // before that no longer fits.
        let older = store.begin_load_older("ch").unwrap();
        assert_eq!(store.begin_jump("ch", "05"), Some(around.clone()));
        store.apply_messages_loaded(
            "ch".into(),
            &older,
            history(&["18", "19"], "hi", true, false),
            Some("ch"),
        );
        assert_eq!(shown(&store), [""; 0]);
        let out = store.apply_messages_loaded(
            "ch".into(),
            &around,
            history(&["04", "05", "06"], "hi", true, true),
            Some("ch"),
        );
        assert!(out.show_jump_target && !out.snap_to_bottom);
        assert_eq!(out.mark_read, None);
        assert!(store.shows_older_part("ch"));

        // New messages don't follow what is shown: they are left out, and stay unread.
        let out = store.apply_chat_event(message_created("22"), "me", Some("ch"));
        assert!(!out.snap_to_bottom);
        assert_eq!(out.mark_read, None);
        assert_eq!(shown(&store), ["04", "05", "06"]);
        assert_eq!(store.mark_channel_visible("ch"), None);
        assert_eq!(store.unread_count("ch"), 1);

        // Loading on reaches the newest message, unless another arrives in the meantime.
        let newer = store.begin_load_newer("ch").unwrap();
        assert_eq!(newer, MessagePage::After("06".into()));
        assert_eq!(store.begin_load_newer("ch"), None, "already loading");
        store.apply_chat_event(message_created("23"), "me", Some("ch"));
        let out = store.apply_messages_loaded(
            "ch".into(),
            &newer,
            history(&["20", "21", "22"], "hi", false, false),
            Some("ch"),
        );
        assert_eq!(out.mark_read, None);
        assert!(store.shows_older_part("ch"), "23 is still missing");
        let newer = store.begin_load_newer("ch").unwrap();
        let out = store.apply_messages_loaded(
            "ch".into(),
            &newer,
            history(&["23"], "hi", false, false),
            Some("ch"),
        );
        assert!(!store.shows_older_part("ch"));
        assert!(store.channel("ch").unwrap().has_more);
        assert_eq!(out.mark_read, Some(("ch".into(), "23".into())));
        assert!(!out.snap_to_bottom, "we keep our place");
        assert_eq!(store.unread_count("ch"), 0);

        // New messages show again.
        let out = store.apply_chat_event(message_created("24"), "me", Some("ch"));
        assert!(out.snap_to_bottom);
        assert_eq!(shown(&store).last(), Some(&"24"));

        // Choosing the channel again leaves an older part of it for the newest messages.
        assert!(store.begin_jump("ch", "01").is_some());
        assert!(store.begin_initial_load("ch"));
        assert!(!store.shows_older_part("ch"));

        // A jump that fails does too.
        assert!(store.begin_jump("ch", "05").is_some());
        assert!(!store.load_failed("ch", &MessagePage::Newest), "stale");
        assert!(store.load_failed("ch", &around));
        assert_eq!(
            store.channel("ch").unwrap().loading,
            Some(MessagePage::Newest)
        );
        assert!(!store.load_failed("ch", &MessagePage::Newest));
        assert_eq!(store.channel("ch").unwrap().loading, None);
    }

    #[test]
    fn messages_group_under_their_author_while_they_follow_soon() {
        let first = sample_msg("m1", "ch", "ann", "hi");
        let at = |minutes: i64, author: &str| ChatMessage {
            created_at_ms: first.created_at_ms + minutes * 60_000,
            ..sample_msg("m2", "ch", author, "again")
        };
        assert!(continues_group(&first, &at(6, "ann")));
        assert!(!continues_group(&first, &at(7, "ann")), "too late");
        assert!(!continues_group(&first, &at(1, "bob")), "someone else");
        let reply = ChatMessage {
            reply_to_id: Some("m1".into()),
            ..at(1, "ann")
        };
        assert!(!continues_group(&first, &reply), "a reply shows its quote");
    }

    #[test]
    fn tracks_unread_counts_edits_reactions_and_deletions() {
        let mut store = ChatStore::from_read_states(vec![ReadStateInfo {
            channel_id: "ch-2".into(),
            last_read_message_id: "01A".into(),
        }]);

        // Message arriving in background channel increments unread counter.
        let ev1 = ChatEvent {
            event: Some(chat_event::Event::MessageCreated(sample_msg(
                "01B",
                "ch-2",
                "bob",
                "Hello **world**",
            ))),
        };
        let out = store.apply_chat_event(ev1, "alice", Some("ch-1"));
        assert_eq!(out.mark_read, None);
        assert!(!out.snap_to_bottom);
        assert_eq!(store.unread_count("ch-2"), 1);

        // Message arriving in the currently visible channel advances read state and snaps to bottom.
        let ev2 = ChatEvent {
            event: Some(chat_event::Event::MessageCreated(sample_msg(
                "01C", "ch-1", "bob", "Visible",
            ))),
        };
        let out = store.apply_chat_event(ev2, "alice", Some("ch-1"));
        assert_eq!(out.mark_read, Some(("ch-1".into(), "01C".into())));
        assert!(out.snap_to_bottom);
        assert_eq!(store.unread_count("ch-1"), 0);

        // Selecting ch-2 clears unread count and returns MarkRead for 01B.
        assert_eq!(
            store.mark_channel_visible("ch-2"),
            Some(("ch-2".into(), "01B".into()))
        );
        assert_eq!(store.unread_count("ch-2"), 0);

        // Edit and reaction updates mutate cached message in place.
        let mut edited = sample_msg("01B", "ch-2", "bob", "Updated *markdown*");
        edited.edited_at_ms = Some(1_700_000_005_000);
        store.apply_chat_event(
            ChatEvent {
                event: Some(chat_event::Event::MessageEdited(edited)),
            },
            "alice",
            Some("ch-2"),
        );
        assert_eq!(
            store.find_message("ch-2", "01B").unwrap().content,
            "Updated *markdown*"
        );

        store.apply_chat_event(
            ChatEvent {
                event: Some(chat_event::Event::ReactionsUpdated(ReactionsUpdated {
                    message_id: "01B".into(),
                    channel_id: "ch-2".into(),
                    reactions: vec![ReactionSummary {
                        emoji: "🔥".into(),
                        user_ids: vec!["alice".into()],
                    }],
                })),
            },
            "alice",
            Some("ch-2"),
        );
        assert_eq!(
            store.find_message("ch-2", "01B").unwrap().reactions.len(),
            1
        );

        // Deletion removes message and clears any editing state referencing it.
        store.editing = Some(EditTarget {
            message_id: "01B".into(),
            draft: "wip".into(),
            mention_picks: Vec::new(),
        });
        store.apply_chat_event(
            ChatEvent {
                event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
                    message_id: "01B".into(),
                    channel_id: "ch-2".into(),
                })),
            },
            "alice",
            Some("ch-2"),
        );
        assert!(store.find_message("ch-2", "01B").is_none());
        assert!(store.editing.is_none());
    }

    #[test]
    fn deleted_channels_are_forgotten_with_their_reply_and_edit() {
        let mut store = ChatStore::default();
        for (id, channel) in [("01A", "gone"), ("01B", "kept")] {
            store.apply_chat_event(
                ChatEvent {
                    event: Some(chat_event::Event::MessageCreated(sample_msg(
                        id, channel, "bob", "hi",
                    ))),
                },
                "alice",
                None,
            );
        }
        store.set_draft("gone", "unsent".into());
        store.replying_to = Some(ReplyTarget {
            channel_id: "gone".into(),
            message_id: "01A".into(),
            author_name: "bob".into(),
            snippet: "hi".into(),
        });
        store.editing = Some(EditTarget {
            message_id: "01B".into(),
            draft: "hi!".into(),
            mention_picks: Vec::new(),
        });

        store.retain_channels(|id| id != "gone");
        assert!(store.channel("gone").is_none());
        assert_eq!(store.unread_count("gone"), 0);
        assert_eq!(store.draft("gone"), "");
        assert!(store.replying_to.is_none());
        // The edit is in a channel that still exists.
        assert!(store.editing.is_some());
        assert_eq!(store.unread_count("kept"), 1);

        store.retain_channels(|_| false);
        assert!(store.editing.is_none());
    }

    fn created(msg: ChatMessage) -> ChatEvent {
        ChatEvent {
            event: Some(chat_event::Event::MessageCreated(msg)),
        }
    }

    fn edited(msg: ChatMessage) -> ChatEvent {
        ChatEvent {
            event: Some(chat_event::Event::MessageEdited(msg)),
        }
    }

    const CODE: &str = "Look:\n```rust\nfn main() {}\n```";

    #[test]
    fn code_blocks_are_parsed_by_jobs_and_stale_results_dropped() {
        let mut store = ChatStore::default();

        // Plain Markdown is parsed right away.
        let out =
            store.apply_chat_event(created(sample_msg("01A", "ch", "bob", "*hi*")), "me", None);
        assert!(out.markdown_jobs.is_empty());
        assert!(store.channel("ch").unwrap().messages[0].markdown.is_some());

        // Code blocks wait for a job.
        let out = store.apply_chat_event(created(sample_msg("01B", "ch", "bob", CODE)), "me", None);
        let job = MarkdownJob {
            channel_id: "ch".into(),
            message_id: "01B".into(),
            content: CODE.into(),
        };
        assert_eq!(out.markdown_jobs, vec![job.clone()]);
        assert!(store.channel("ch").unwrap().messages[1].markdown.is_none());

        // Loading the same message again starts no second job.
        assert!(store.begin_initial_load("ch"));
        let out = store.apply_messages_loaded(
            "ch".into(),
            &MessagePage::Newest,
            history(&["01B"], CODE, false, false),
            None,
        );
        assert!(out.markdown_jobs.is_empty());

        // An edit made while the job ran makes its result stale.
        let new_code = format!("{CODE}\nedited");
        let out = store.apply_chat_event(
            edited(sample_msg("01B", "ch", "bob", &new_code)),
            "me",
            None,
        );
        assert_eq!(out.markdown_jobs.len(), 1);
        let parsed = |job: MarkdownJob| ParsedMarkdown {
            items: markdown::parse(&job.content).collect(),
            job,
        };
        assert!(!store.apply_parsed_markdown(parsed(job)));
        assert!(store.channel("ch").unwrap().messages[1].markdown.is_none());

        // The current result lands, on the newest message.
        let job = out.markdown_jobs.into_iter().next().unwrap();
        assert!(store.apply_parsed_markdown(parsed(job.clone())));
        assert!(store.channel("ch").unwrap().messages[1].markdown.is_some());

        // Results for deleted messages are dropped.
        store.apply_chat_event(
            ChatEvent {
                event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
                    message_id: "01B".into(),
                    channel_id: "ch".into(),
                })),
            },
            "me",
            None,
        );
        assert!(!store.apply_parsed_markdown(parsed(job)));
    }

    fn member(id: &str, name: &str) -> UserInfo {
        UserInfo {
            id: id.into(),
            display_name: name.into(),
            ..UserInfo::default()
        }
    }

    /// The text of the message's first paragraph, as shown.
    fn shown_text(store: &ChatStore, channel_id: &str, message_id: &str) -> String {
        let rendered = store
            .channel(channel_id)
            .unwrap()
            .messages
            .iter()
            .find(|r| r.msg.id == message_id)
            .unwrap();
        let style = markdown::Style::from_palette(iced::Theme::Dark.palette());
        match &rendered.markdown.as_ref().unwrap()[0] {
            markdown::Item::Paragraph(text) => {
                text.spans(style).iter().map(|s| s.text.as_ref()).collect()
            }
            item => panic!("expected a paragraph, got {item:?}"),
        }
    }

    #[test]
    fn counts_unread_mentions_and_shows_names() {
        let mut store = ChatStore::default();
        assert!(
            store
                .set_members(&[member("me", "Me"), member("bob", "Bob")])
                .is_empty()
        );

        // Mentions of us in a background channel are counted; others' mentions aren't.
        let out = store.apply_chat_event(
            created(sample_msg("01A", "ch-2", "bob", "hey <@me>")),
            "me",
            Some("ch-1"),
        );
        assert!(out.mentioned);
        store.apply_chat_event(
            created(sample_msg("01B", "ch-2", "bob", "and <@bob>, `<@me>`")),
            "me",
            Some("ch-1"),
        );
        assert_eq!(store.unread_count("ch-2"), 2);
        assert_eq!(store.mention_count("ch-2"), 1);
        assert_eq!(shown_text(&store, "ch-2", "01A"), "hey @Me");
        assert!(store.channel("ch-2").unwrap().messages[0].mentions("me"));
        assert!(!store.channel("ch-2").unwrap().messages[1].mentions("me"));

        // Mentioning ourselves doesn't count.
        let out = store.apply_chat_event(
            created(sample_msg("01C", "ch-2", "me", "note to <@me>")),
            "me",
            Some("ch-1"),
        );
        assert!(!out.mentioned);
        assert_eq!(store.mention_count("ch-2"), 1);

        // Opening the channel clears the count.
        store.mark_channel_visible("ch-2");
        assert_eq!(store.mention_count("ch-2"), 0);

        // Renames show at once; members who leave keep their name.
        assert!(store.set_members(&[member("me", "Me Too")]).is_empty());
        assert_eq!(shown_text(&store, "ch-2", "01A"), "hey @Me Too");
        assert_eq!(shown_text(&store, "ch-2", "01B"), "and @Bob, <@me>");
        let reply_to = store.find_message("ch-2", "01A").unwrap().clone();
        assert_eq!(store.snippet(&reply_to, 80), "hey @Me Too");
    }

    #[test]
    fn renamed_authors_show_their_new_name_on_old_messages() {
        let mut store = ChatStore::default();
        store.set_members(&[member("bob", "Bob")]);
        store.apply_chat_event(created(sample_msg("01A", "ch", "bob", "hi")), "me", None);
        store.apply_chat_event(created(sample_msg("01B", "ch", "ann", "yo")), "me", None);
        store.replying_to = Some(ReplyTarget {
            channel_id: "ch".into(),
            message_id: "01A".into(),
            author_name: "Bob".into(),
            snippet: "hi".into(),
        });

        store.set_members(&[member("bob", "Robert")]);
        assert_eq!(
            store.find_message("ch", "01A").unwrap().author_name,
            "Robert"
        );
        assert_eq!(store.find_message("ch", "01B").unwrap().author_name, "ann");
        assert_eq!(store.replying_to.as_ref().unwrap().author_name, "Robert");
    }

    #[test]
    fn stale_names_drop_parsed_markdown() {
        let mut store = ChatStore::default();
        store.set_members(&[member("bob", "Bob")]);
        let content = format!("<@bob>\n{CODE}");
        let out =
            store.apply_chat_event(created(sample_msg("01A", "ch", "me", &content)), "me", None);
        let stale = out.markdown_jobs.into_iter().next().unwrap();
        assert!(stale.content.starts_with("[@Bob](entmoot-mention:bob)"));

        let jobs = store.set_members(&[member("bob", "Robert")]);
        let fresh = jobs.into_iter().next().unwrap();
        assert!(fresh.content.starts_with("[@Robert](entmoot-mention:bob)"));
        let parsed = |job: MarkdownJob| ParsedMarkdown {
            items: markdown::parse(&job.content).collect(),
            job,
        };
        assert!(!store.apply_parsed_markdown(parsed(stale)));
        assert!(store.apply_parsed_markdown(parsed(fresh)));
    }

    #[tokio::test]
    async fn jobs_highlight_code_blocks_by_language() {
        let job = MarkdownJob {
            channel_id: "ch".into(),
            message_id: "01A".into(),
            content: CODE.into(),
        };
        let parsed = job.run().await.unwrap();
        let lines = parsed
            .items
            .iter()
            .find_map(|item| match item {
                markdown::Item::CodeBlock {
                    language, lines, ..
                } => {
                    assert_eq!(language.as_deref(), Some("rust"));
                    Some(lines)
                }
                _ => None,
            })
            .expect("a code block");
        let style = markdown::Style::from_palette(iced::Theme::Dark.palette());
        let spans = lines[0].spans(style);
        let colors: Vec<_> = spans.iter().map(|span| span.color).collect();
        assert!(
            colors.iter().any(|c| *c != colors[0]),
            "`fn main() {{}}` should get more than one color: {colors:?}"
        );
    }

    #[test]
    fn formats_timestamps_and_snippets_cleanly() {
        // 2023-11-14 22:13:20 UTC = 1_700_000_000_000 ms, 23:13 an hour east of UTC: the time
        // and day are the local ones.
        let at = chrono::FixedOffset::east_opt(3_600)
            .unwrap()
            .timestamp_millis_opt(1_700_000_000_000)
            .unwrap();
        let day = |d| NaiveDate::from_ymd_opt(2023, 11, d).unwrap();
        assert_eq!(format_day_and_time(&at, day(14)), "Today at 23:13");
        assert_eq!(format_day_and_time(&at, day(15)), "Yesterday at 23:13");
        assert_eq!(format_day_and_time(&at, day(20)), "2023-11-14 23:13");
        assert_eq!(single_line_snippet("hello\n\n   world", 20), "hello world");
        assert_eq!(single_line_snippet("abcdefghij", 5), "abcde…");
    }

    #[test]
    fn autolinks_bare_urls_alongside_mentions_without_linking_url_names() {
        let mut store = ChatStore::default();
        store.set_members(&[member("u1", "www.bob.com")]);
        store.apply_chat_event(
            created(sample_msg(
                "01A",
                "ch",
                "alice",
                "hey <@u1> see https://example.com/a and www.rust-lang.org",
            )),
            "me",
            None,
        );
        let rendered = &store.channel("ch").unwrap().messages[0];
        let style = markdown::Style::from_palette(iced::Theme::Dark.palette());
        let markdown::Item::Paragraph(p) = &rendered.markdown.as_ref().unwrap()[0] else {
            panic!("expected paragraph");
        };
        let spans = p.spans(style);
        // `pulldown_cmark` splits text at backslash escapes (used in mention labels), so merge
        // adjacent spans that share the same link target.
        let mut links: Vec<(String, String)> = Vec::new();
        for span in spans.iter() {
            let Some(href) = span.link.as_deref() else {
                continue;
            };
            if let Some((text, last_href)) = links.last_mut()
                && last_href == href
            {
                text.push_str(span.text.as_ref());
            } else {
                links.push((span.text.to_string(), href.to_string()));
            }
        }
        assert_eq!(
            links,
            vec![
                ("@www.bob.com".into(), "entmoot-mention:u1".into()),
                (
                    "https://example.com/a".into(),
                    "https://example.com/a".into()
                ),
                (
                    "www.rust-lang.org".into(),
                    "https://www.rust-lang.org".into()
                ),
            ]
        );

        // Message context menu clears on delete and when its channel is dropped.
        store.message_menu = Some("01A".into());
        store.apply_chat_event(
            ChatEvent {
                event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
                    message_id: "01A".into(),
                    channel_id: "ch".into(),
                })),
            },
            "me",
            None,
        );
        assert!(store.message_menu.is_none());

        store.apply_chat_event(created(sample_msg("01B", "ch", "alice", "hi")), "me", None);
        store.message_menu = Some("01B".into());
        store.retain_channels(|_| false);
        assert!(store.message_menu.is_none());
    }
}
