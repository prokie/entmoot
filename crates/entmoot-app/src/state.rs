//! Application and per-server UI state for the Entmoot desktop client.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use entmoot_client_core::{
    AudioAppSource, AudioDeviceInfo, CaptureTargetInfo, ClientCommand, ListedInvite,
    MicTestSnapshot, PttKey, PttStatus, SavedInputMode, SavedServer, StreamQuality, UpdateStatus,
    UploadId, VideoFrameSlot, VideoTelemetrySnapshot, VoiceDspConfig, VoiceTelemetrySnapshot,
    WebcamDeviceInfo,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::wire::{
    AttachmentInfo, BanInfo, ChannelInfo, ChannelKind, Role, SoundboardSoundInfo, UserInfo,
    VideoStreamInfo, VideoStreamKind, VoiceParticipant,
};
use entmoot_proto::{is_valid_soundboard_emoji, is_valid_soundboard_name};
use iced::widget::operation;
use iced::{Task, window};
use tokio::sync::mpsc;

use crate::attachments::{ImageCache, PendingUploads, SaveState, inline_image};
use crate::channel_dialog::ChannelDialog;
use crate::channel_drag::ChannelDrag;
use crate::chat::ChatStore;
use crate::emoji::{self, EmojiTab};
use crate::mentions::{self, MentionPick};
use crate::message::{ActiveStage, Message, ParticipantMenu, ServerSettingsPage, SettingsPage};
use crate::search::MessageSearch;
use crate::share_dialog::ShareDialog;
use crate::stats::RateMeter;
use crate::video_stage::VideoStageState;
use crate::{
    COMPOSER_INPUT_ID, MAIN_WINDOW_SIZE, POPOUT_MIN_SIZE, POPOUT_WINDOW_SIZE, SHUTDOWN_TIMEOUT,
    TOAST_FADE, TOAST_SHOWN, icon, window_platform_settings,
};

/// Local outgoing screen-share or webcam state, as reported by the core.
#[derive(Debug, Clone, Default)]
pub(crate) enum LocalVideoState {
    #[default]
    Idle,
    /// The OS source/permission picker is open or the encoder is starting.
    Starting,
    Live {
        info: VideoStreamInfo,
        backend_label: String,
        /// Downscaled frames of our own capture.
        preview: VideoFrameSlot,
        /// Whether the user hid this stream's self-preview from the video stage.
        hidden: bool,
    },
}

/// A voice participant being dragged in the sidebar from one voice channel to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VoiceUserDrag {
    pub(crate) user_id: String,
    pub(crate) from_channel_id: String,
    pub(crate) over_channel_id: Option<String>,
}

/// The mention suggestions' state for the `@name` being typed in the composer; reset whenever
/// the draft changes.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct MentionPicker {
    /// Index of the highlighted suggestion.
    pub(crate) selected: usize,
    /// Whether Esc hid the suggestions.
    pub(crate) dismissed: bool,
}

/// A short confirmation under the header, such as "Invite URI copied to clipboard", that
/// fades out after [`TOAST_SHOWN`].
pub(crate) struct StatusToast {
    pub(crate) text: String,
    pub(crate) shown_at: Instant,
}

impl StatusToast {
    /// How opaque the toast is at `now`: 1 until it starts fading, then down to 0.
    pub(crate) fn opacity(&self, now: Instant) -> f32 {
        let fading = now.saturating_duration_since(self.shown_at + TOAST_SHOWN);
        1.0 - (fading.as_secs_f32() / TOAST_FADE.as_secs_f32()).min(1.0)
    }
}

/// The dialog confirming that we remove a member from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmRemoval {
    pub(crate) user_id: String,
    /// Whether they are banned too.
    pub(crate) ban: bool,
}

/// How long a new invite lasts when nobody picks otherwise, in seconds: the longest a Member's
/// may.
pub(crate) const DEFAULT_INVITE_EXPIRY_SECS: u64 = 24 * 3600;
/// How long the invites Admins and Owners make in Server Settings may last, in seconds; 0
/// means they never expire.
pub(crate) const INVITE_EXPIRY_PRESETS_SECS: [u64; 5] = [
    3600,
    DEFAULT_INVITE_EXPIRY_SECS,
    7 * 24 * 3600,
    30 * 24 * 3600,
    0,
];

/// A server's settings, shown in place of its channel while open, with its invites and bans as
/// last listed.
#[derive(Debug, Clone)]
pub(crate) struct ServerSettings {
    pub(crate) page: ServerSettingsPage,
    /// The invites that can still be used; `None` until the core lists them.
    pub(crate) invites: Option<Vec<ListedInvite>>,
    /// The people banned; `None` until the core lists them.
    pub(crate) bans: Option<Vec<BanInfo>>,
    /// The text filtering the shown page's list (members or clips) by name; cleared when
    /// another page is shown.
    pub(crate) filter: String,
    /// The soundboard clip being renamed on the Soundboard page, if any; dropped when another
    /// page is shown.
    pub(crate) clip_rename: Option<ClipRename>,
    /// How long invites made on the Invites & Bans page last, in seconds (`0` = forever).
    pub(crate) invite_expiry_secs: u64,
}

impl ServerSettings {
    /// The settings at `page`, with nothing listed yet.
    fn new(page: ServerSettingsPage) -> Self {
        Self {
            page,
            invites: None,
            bans: None,
            filter: String::new(),
            clip_rename: None,
            invite_expiry_secs: DEFAULT_INVITE_EXPIRY_SECS,
        }
    }
}

/// A soundboard clip being renamed in Server Settings: which, and the name typed so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipRename {
    pub(crate) sound_id: String,
    pub(crate) draft: String,
}

/// An open emoji picker: what it picks for, the tab shown, and the search typed so far, whose
/// results replace the tab while it is not blank.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EmojiPicker {
    pub(crate) target: EmojiTarget,
    pub(crate) tab: EmojiTab,
    pub(crate) search: String,
    /// Which of the emoji shown is highlighted, for Enter to pick and the footer to name: the
    /// last one hovered or moved to with the arrow keys; the first of a new tab or search.
    pub(crate) highlighted: usize,
    /// How far down the grid of emoji is scrolled.
    pub(crate) scroll_y: f32,
}

impl EmojiPicker {
    /// A picker for `target`, at its suggestions.
    fn new(target: EmojiTarget) -> Self {
        Self {
            target,
            tab: EmojiTab::Suggested,
            search: String::new(),
            highlighted: 0,
            scroll_y: 0.0,
        }
    }

    /// Whether a search replaces the tab.
    pub(crate) fn searching(&self) -> bool {
        !self.search.trim().is_empty()
    }

    /// The emoji shown: what the search finds, or else the tab's.
    pub(crate) fn shown(&self) -> Vec<&'static str> {
        if self.searching() {
            emoji::search(&self.search)
        } else {
            self.tab.emojis()
        }
    }

    /// The highlighted emoji, if any are shown.
    pub(crate) fn highlighted_emoji(&self) -> Option<&'static str> {
        let shown = self.shown();
        shown
            .get(self.highlighted.min(shown.len().saturating_sub(1)))
            .copied()
    }

    /// Back to the first emoji, at the top of the grid, for a new tab or search.
    pub(crate) fn rewind(&mut self) {
        self.highlighted = 0;
        self.scroll_y = 0.0;
    }
}

/// What an [`EmojiPicker`] picks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmojiTarget {
    /// The icon of the clip being added, in Server Settings → Soundboard.
    NewClip,
    /// The icon of the clip with this ID, in Server Settings → Soundboard.
    Clip(String),
    /// A reaction to the chat message with this ID, whose quick reactions are open.
    Reaction(String),
    /// The message being written in the composer of the text channel with this ID.
    Composer(String),
}

/// A paste into the composer: the channel's draft before it and after it.
pub(crate) struct ComposerPaste {
    pub(crate) channel_id: String,
    pub(crate) before: String,
    pub(crate) after: String,
}

/// Per-server UI state for an active (viewed or background voice) connection.
pub(crate) struct ConnectedServerState {
    pub(crate) server_name: String,
    pub(crate) server_avatar_hash: Option<String>,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) fingerprint: CertFingerprint,
    pub(crate) self_user: UserInfo,
    pub(crate) channels: Vec<ChannelInfo>,
    pub(crate) users: Vec<UserInfo>,
    pub(crate) selected_text_channel: Option<String>,
    pub(crate) active_stage: ActiveStage,
    pub(crate) show_members: bool,
    pub(crate) chat: ChatStore,
    pub(crate) active_voice_channel: Option<String>,
    pub(crate) assigned_track_id: Option<u32>,
    pub(crate) voice_participants: Vec<VoiceParticipant>,
    /// Who is in each occupied voice channel, joined or not, keyed by channel ID.
    pub(crate) voice_channel_participants: HashMap<String, Vec<VoiceParticipant>>,
    /// User IDs the SFU reports as speaking in the joined voice channel.
    pub(crate) active_speakers: Vec<String>,
    /// Opus bitrate our voice is sent at in the joined voice channel: the preferred bitrate,
    /// lowered to the channel's cap.
    pub(crate) voice_bitrate_kbps: u32,
    /// Streams live in the joined voice channel, including our own.
    pub(crate) video_streams: Vec<VideoStreamInfo>,
    /// Streams being watched, in the order they were opened, with their decoded-frame slots.
    pub(crate) watched_streams: Vec<(u32, VideoFrameSlot)>,
    /// Who watches each of our own streams (sorted user IDs), by video track ID; a stream is
    /// missing until the server first says, which servers too old to say never do.
    pub(crate) stream_viewers: HashMap<u32, Vec<String>>,
    pub(crate) screen_share: LocalVideoState,
    pub(crate) webcam: LocalVideoState,
    pub(crate) latest_invite: Option<String>,
    /// Channel create / settings dialog, while open.
    pub(crate) channel_dialog: Option<ChannelDialog>,
    /// The channel being dragged in the sidebar to reorder it, while a drag is on.
    pub(crate) channel_drag: Option<ChannelDrag>,
    /// The voice participant being dragged in the sidebar to another voice channel, while on.
    pub(crate) voice_user_drag: Option<VoiceUserDrag>,
    /// Share Screen source & audio picker dialog, while open.
    pub(crate) share_dialog: Option<ShareDialog>,
    /// Whether the dialog confirming that we leave this server is open.
    pub(crate) confirm_leave: bool,
    /// The dialog confirming that we remove or ban a member, while open.
    pub(crate) confirm_removal: Option<ConfirmRemoval>,
    /// The member the open dialog asks to confirm we make an Owner, by user ID.
    pub(crate) confirm_owner: Option<String>,
    /// This server's settings, while they are shown in place of its channel.
    pub(crate) server_settings: Option<ServerSettings>,
    /// Soundboard clips available on this server.
    pub(crate) soundboard_sounds: Vec<SoundboardSoundInfo>,
    /// Whether the soundboard modal is open.
    pub(crate) soundboard_open: bool,
    /// Text used to filter clips in the soundboard.
    pub(crate) soundboard_filter_input: String,
    /// Draft name for a new soundboard clip being uploaded.
    pub(crate) soundboard_name_input: String,
    /// Emoji picked for a new soundboard clip being uploaded; empty for none.
    pub(crate) soundboard_emoji_input: String,
    /// The emoji picker, for a clip's icon or for the chat; one at a time, closed once what it
    /// picks for is no longer shown (see [`EntmootApp::close_hidden_emoji_picker`]).
    pub(crate) emoji_picker: Option<EmojiPicker>,
    /// Audio file chosen to upload to the soundboard.
    pub(crate) soundboard_pending_file: Option<PathBuf>,
    /// True while a soundboard clip is being validated, uploaded, and registered.
    pub(crate) soundboard_uploading: bool,
    /// Most recent soundboard clip triggered in our voice channel: `(sound_id, user_id, at)`.
    pub(crate) last_soundboard_played: Option<(String, String, Instant)>,
    /// Whether the server menu under the sidebar's server name is open.
    pub(crate) server_menu_open: bool,
    /// The voice participant menu, while open.
    pub(crate) participant_menu: Option<ParticipantMenu>,
    /// The member whose profile card is open, by user ID.
    pub(crate) profile: Option<String>,
    /// Files uploading for each channel's next message.
    pub(crate) uploads: PendingUploads,
    /// Decoded thumbnails of the selected channel, the full image in the viewer, and members'
    /// avatars.
    pub(crate) images: ImageCache,
    /// The clock animated images play by, advanced by animation ticks.
    pub(crate) animation_now: Instant,
    /// Attachments being saved or saved, by attachment ID.
    pub(crate) saves: HashMap<String, SaveState>,
    /// The image attachment open in the viewer.
    pub(crate) image_viewer: Option<AttachmentInfo>,
    /// The message search in the panel next to the chat, while open.
    pub(crate) search: Option<MessageSearch>,
    /// Whether files are being dragged over the main window.
    pub(crate) files_hovering: bool,
    /// The latest paste into the composer, undone if the clipboard held files: file managers
    /// also put their paths or names there as text.
    pub(crate) composer_paste: Option<ComposerPaste>,
    /// The mention suggestions for the `@name` being typed in the composer.
    pub(crate) mention_picker: MentionPicker,
    /// The channel whose message goes out once its files finish uploading: Send was pressed
    /// while they uploaded.
    pub(crate) send_after_uploads: Option<String>,
    /// While the core reconnects after the connection dropped: the attempt under way (`0`
    /// before the first).
    pub(crate) reconnect_attempt: Option<u32>,
}

impl ConnectedServerState {
    /// The `@name` typed at the end of the selected channel's draft and the members it could
    /// mean, unless there are none or Esc hid them.
    pub(crate) fn mention_suggestions(&self) -> Option<(mentions::Query<'_>, Vec<&UserInfo>)> {
        if self.mention_picker.dismissed {
            return None;
        }
        let channel_id = self.selected_text_channel.as_deref()?;
        let query = mentions::active_query(self.chat.draft(channel_id))?;
        let found = mentions::suggestions(query.text, &self.users, &self.self_user.id);
        (!found.is_empty()).then_some((query, found))
    }

    /// Completes the `@name` being typed to the highlighted suggestion. Returns false if no
    /// suggestions show.
    pub(crate) fn accept_mention(&mut self) -> bool {
        let Some((_, found)) = self.mention_suggestions() else {
            return false;
        };
        let user_id = found[self.mention_picker.selected.min(found.len() - 1)]
            .id
            .clone();
        self.pick_mention(&user_id)
    }

    /// Completes the `@name` being typed to the member `user_id`, remembering whom it means.
    /// Returns false if no `@name` is being typed or `user_id` is no member.
    pub(crate) fn pick_mention(&mut self, user_id: &str) -> bool {
        let Some(channel_id) = self.selected_text_channel.clone() else {
            return false;
        };
        let Some(name) = self
            .users
            .iter()
            .find(|u| u.id == user_id)
            .map(|u| u.display_name.clone())
        else {
            return false;
        };
        let draft = self.chat.draft(&channel_id);
        let Some(query) = mentions::active_query(draft) else {
            return false;
        };
        let completed = mentions::complete(draft, query, &name);
        self.chat.set_draft(&channel_id, completed);
        self.chat.pick_mention(
            &channel_id,
            MentionPick {
                name,
                user_id: user_id.to_string(),
            },
        );
        self.mention_picker = MentionPicker::default();
        true
    }

    /// Whether we may create, change and delete channels.
    pub(crate) fn can_manage_channels(&self) -> bool {
        matches!(
            Role::try_from(self.self_user.role),
            Ok(Role::Admin | Role::Owner)
        )
    }

    /// Whether we may rename or delete `sound` (our own upload, or Admin/Owner).
    pub(crate) fn can_manage_soundboard_sound(&self, sound: &SoundboardSoundInfo) -> bool {
        self.can_manage_channels()
            || sound.created_by_user_id.as_deref() == Some(self.self_user.id.as_str())
    }

    /// Whether we may remove `user_id` from voice: Admins remove Members and Admins, Owners
    /// anyone, and nobody themselves. The server checks the same.
    pub(crate) fn can_kick_from_voice(&self, user_id: &str) -> bool {
        self.can_manage_channels()
            && user_id != self.self_user.id
            && self
                .users
                .iter()
                .find(|u| u.id == user_id)
                .is_some_and(|u| u.role <= self.self_user.role)
    }

    /// Whether we may remove `user_id` from the server or change their role: Owners anyone,
    /// Admins only Members, and nobody themselves. The server checks the same.
    pub(crate) fn can_manage_member(&self, user_id: &str) -> bool {
        let own = Role::try_from(self.self_user.role).unwrap_or(Role::Member);
        user_id != self.self_user.id
            && self
                .users
                .iter()
                .find(|u| u.id == user_id)
                .is_some_and(|u| match own {
                    Role::Owner => true,
                    Role::Admin => u.role == Role::Member as i32,
                    Role::Member => false,
                })
    }

    /// The roles we may give `user_id`, lowest first; none if we may not change theirs.
    /// Admins can make Members into Admins, Owners give anyone any role.
    pub(crate) fn assignable_roles(&self, user_id: &str) -> &'static [Role] {
        if !self.can_manage_member(user_id) {
            return &[];
        }
        match Role::try_from(self.self_user.role) {
            Ok(Role::Owner) => &[Role::Member, Role::Admin, Role::Owner],
            Ok(Role::Admin) => &[Role::Member, Role::Admin],
            _ => &[],
        }
    }

    /// Whether we may drag `user_id` between voice channels: anyone can drag themselves, and
    /// Admins/Owners can move anyone they may kick from voice.
    pub(crate) fn can_move_voice_user(&self, user_id: &str) -> bool {
        user_id == self.self_user.id || self.can_kick_from_voice(user_id)
    }

    /// Cancels `voice_user_drag` if the dragged user is no longer in `from_channel_id`.
    pub(crate) fn sync_voice_user_drag(&mut self) {
        let Some(drag) = &self.voice_user_drag else {
            return;
        };
        let in_source =
            if self.active_voice_channel.as_deref() == Some(drag.from_channel_id.as_str()) {
                self.voice_participants
                    .iter()
                    .any(|p| p.user_id == drag.user_id)
            } else {
                self.voice_channel_participants
                    .get(&drag.from_channel_id)
                    .is_some_and(|people| people.iter().any(|p| p.user_id == drag.user_id))
            };
        if !in_source {
            self.voice_user_drag = None;
        }
    }

    /// The voice channel `user_id` is in, if any.
    pub(crate) fn voice_channel_of(&self, user_id: &str) -> Option<&ChannelInfo> {
        let ours = self
            .active_voice_channel
            .as_deref()
            .filter(|_| self.voice_participants.iter().any(|p| p.user_id == user_id));
        let channel_id = ours.or_else(|| {
            self.voice_channel_participants
                .iter()
                .find(|(_, people)| people.iter().any(|p| p.user_id == user_id))
                .map(|(id, _)| id.as_str())
        })?;
        self.channels.iter().find(|c| c.id == channel_id)
    }

    /// The voice track of `user_id` while they are in our voice channel with us, which mutes
    /// them for us and sets how loud we hear them.
    pub(crate) fn voice_track_of(&self, user_id: &str) -> Option<u32> {
        if user_id == self.self_user.id {
            return None;
        }
        self.voice_participants
            .iter()
            .find(|p| p.user_id == user_id)
            .map(|p| p.voice_track_id)
    }

    /// Whether we are the server's only owner, who may not leave it.
    pub(crate) fn is_last_owner(&self) -> bool {
        let owner = Role::Owner as i32;
        self.self_user.role == owner
            && !self
                .users
                .iter()
                .any(|u| u.role == owner && u.id != self.self_user.id)
    }

    /// Drops what is kept for channels no longer in `channels`, closes the dialog of a deleted
    /// channel and moves the text channel selection off a deleted one. Returns the newly
    /// selected text channel if its messages need loading.
    pub(crate) fn forget_deleted_channels(&mut self) -> (Option<String>, Vec<UploadId>) {
        let ids: HashSet<&str> = self.channels.iter().map(|c| c.id.as_str()).collect();
        self.chat.retain_channels(|id| ids.contains(id));
        if let Some(search) = &mut self.search {
            search.retain_channels(|id| ids.contains(id));
        }
        let cancelled = self.uploads.retain_channels(|id| ids.contains(id));
        self.send_after_uploads
            .take_if(|id| !ids.contains(id.as_str()));
        self.voice_channel_participants
            .retain(|id, _| ids.contains(id.as_str()));
        if self
            .channel_drag
            .as_ref()
            .is_some_and(|drag| !ids.contains(drag.channel_id.as_str()))
        {
            self.channel_drag = None;
        }
        if let Some(drag) = &mut self.voice_user_drag {
            if !ids.contains(drag.from_channel_id.as_str()) {
                self.voice_user_drag = None;
            } else if drag
                .over_channel_id
                .as_deref()
                .is_some_and(|id| !ids.contains(id))
            {
                drag.over_channel_id = None;
            }
        }
        if self
            .channel_dialog
            .as_ref()
            .and_then(ChannelDialog::editing_channel_id)
            .is_some_and(|id| !ids.contains(id))
        {
            self.channel_dialog = None;
        }
        if self
            .selected_text_channel
            .as_deref()
            .is_some_and(|id| ids.contains(id))
        {
            return (None, cancelled);
        }
        self.selected_text_channel = self
            .channels
            .iter()
            .find(|c| c.kind == ChannelKind::ChannelText as i32)
            .map(|c| c.id.clone());
        let load = self
            .selected_text_channel
            .clone()
            .filter(|id| self.chat.begin_initial_load(id));
        (load, cancelled)
    }

    /// The images the view shows: the selected channel's thumbnails (newest message first), and
    /// the others: the viewer's thumbnail (shown while the full image loads) and full image, and
    /// the members' avatars.
    pub(crate) fn needed_images(&self) -> (Vec<BlobHash>, Vec<BlobHash>) {
        let mut inline = Vec::new();
        if let Some(state) = self
            .selected_text_channel
            .as_deref()
            .and_then(|id| self.chat.channel(id))
        {
            for rendered in state.messages.iter().rev() {
                for attachment in &rendered.msg.attachments {
                    if let Some((thumb, _, _)) = inline_image(attachment) {
                        inline.push(thumb);
                    }
                }
            }
        }
        let mut others = Vec::new();
        if let Some(attachment) = &self.image_viewer {
            if let Some((thumb, _, _)) = inline_image(attachment) {
                others.push(thumb);
            }
            if let Ok(full) = BlobHash::parse(&attachment.blob_hash) {
                others.push(full);
            }
        }
        others.extend(
            self.users
                .iter()
                .filter_map(|u| BlobHash::parse(u.avatar_hash.as_deref()?).ok()),
        );
        if let Some(hash) = self
            .server_avatar_hash
            .as_deref()
            .and_then(|h| BlobHash::parse(h).ok())
        {
            others.push(hash);
        }
        (inline, others)
    }

    /// Forgets who watched `ended`, our stream that stopped.
    pub(crate) fn forget_viewers(&mut self, ended: &LocalVideoState) {
        if let LocalVideoState::Live { info, .. } = ended {
            self.stream_viewers.remove(&info.video_track_id);
        }
    }

    /// Whether our own live stream `track_id` has its self-preview hidden, or `None` if `track_id`
    /// is not one of our live local streams.
    pub(crate) fn local_video_hidden(&self, track_id: u32) -> Option<bool> {
        for state in [&self.screen_share, &self.webcam] {
            if let LocalVideoState::Live { info, hidden, .. } = state
                && info.video_track_id == track_id
            {
                return Some(*hidden);
            }
        }
        None
    }

    /// Hides or shows our own live stream `track_id`'s self-preview. Returns whether the state
    /// changed.
    pub(crate) fn set_local_video_hidden(&mut self, track_id: u32, new_hidden: bool) -> bool {
        for state in [&mut self.screen_share, &mut self.webcam] {
            if let LocalVideoState::Live { info, hidden, .. } = state
                && info.video_track_id == track_id
            {
                if *hidden == new_hidden {
                    return false;
                }
                *hidden = new_hidden;
                return true;
            }
        }
        false
    }

    /// Whether any of our live local streams currently has its self-preview hidden.
    pub(crate) fn has_hidden_own_stream(&self) -> bool {
        [&self.screen_share, &self.webcam]
            .into_iter()
            .any(|state| matches!(state, LocalVideoState::Live { hidden: true, .. }))
    }

    /// Display names of the people watching our stream `track_id`, or `None` until the server
    /// says.
    pub(crate) fn stream_viewer_names(&self, track_id: u32) -> Option<Vec<String>> {
        self.stream_viewers
            .get(&track_id)
            .map(|ids| self.display_names(ids))
    }

    /// Display names of the people watching any of our streams, each once, or `None` while the
    /// server has said nothing about any stream we share.
    pub(crate) fn own_viewer_names(&self) -> Option<Vec<String>> {
        let mut ids: Option<HashSet<&String>> = None;
        for state in [&self.screen_share, &self.webcam] {
            if let LocalVideoState::Live { info, .. } = state
                && let Some(watching) = self.stream_viewers.get(&info.video_track_id)
            {
                ids.get_or_insert_default().extend(watching);
            }
        }
        ids.map(|ids| self.display_names(ids))
    }

    /// The display names of `user_ids`, sorted.
    pub(crate) fn display_names<'a>(
        &self,
        user_ids: impl IntoIterator<Item = &'a String>,
    ) -> Vec<String> {
        let mut names: Vec<String> = user_ids
            .into_iter()
            .map(|id| {
                self.voice_participants
                    .iter()
                    .find(|p| &p.user_id == id)
                    .map(|p| p.display_name.clone())
                    .or_else(|| {
                        self.users
                            .iter()
                            .find(|u| &u.id == id)
                            .map(|u| u.display_name.clone())
                    })
                    .unwrap_or_else(|| id.clone())
            })
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names
    }

    /// Resets all per-voice-channel video state (on join and leave).
    pub(crate) fn reset_video(&mut self) {
        self.video_streams.clear();
        self.watched_streams.clear();
        self.stream_viewers.clear();
        self.screen_share = LocalVideoState::Idle;
        self.webcam = LocalVideoState::Idle;
        self.share_dialog = None;
    }

    /// Drops what ended with the connection: the call's participants and streams (the channel
    /// stays, to be rejoined), uploads, saves and open dialogs. Messages stay readable.
    pub(crate) fn connection_lost(&mut self) {
        self.reconnect_attempt = Some(0);
        self.assigned_track_id = None;
        self.voice_participants.clear();
        self.active_speakers.clear();
        self.reset_video();
        self.uploads = PendingUploads::default();
        self.saves.clear();
        self.channel_dialog = None;
        self.channel_drag = None;
        self.voice_user_drag = None;
        self.share_dialog = None;
        self.confirm_leave = false;
        self.confirm_owner = None;
        self.soundboard_open = false;
        self.soundboard_uploading = false;
        self.server_menu_open = false;
        // Its pages act on the server, and its lists would go stale.
        self.server_settings = None;
        self.participant_menu = None;
    }

    /// Closes the message search and puts out the light on the message it led to. Returns false
    /// if it was not open.
    pub(crate) fn close_search(&mut self) -> bool {
        self.chat.jumped_to = None;
        self.search.take().is_some()
    }

    /// Whether a dialog, or the image viewer, covers the window.
    pub(crate) fn dialog_open(&self) -> bool {
        self.channel_dialog.is_some()
            || self.share_dialog.is_some()
            || self.confirm_leave
            || self.confirm_removal.is_some()
            || self.confirm_owner.is_some()
            || self.soundboard_open
            || self.profile.is_some()
            || self.image_viewer.is_some()
    }

    /// Drops what only the viewed server keeps, as this one goes to the background: the core
    /// stops its uploads, image loads and saves, and its chat is reloaded when we come back.
    pub(crate) fn set_aside(&mut self) {
        self.chat.forget_messages();
        if let Some(search) = &mut self.search {
            search.reset();
        }
        self.uploads = PendingUploads::default();
        self.images = ImageCache::default();
        self.saves.clear();
        self.image_viewer = None;
        self.channel_dialog = None;
        self.channel_drag = None;
        self.voice_user_drag = None;
        self.share_dialog = None;
        self.confirm_leave = false;
        self.confirm_owner = None;
        self.soundboard_open = false;
        self.soundboard_uploading = false;
        self.server_menu_open = false;
        self.server_settings = None;
        self.participant_menu = None;
        self.profile = None;
        self.files_hovering = false;
    }
}

/// How things stand with a saved server, as its rail icon, its row in the saved servers and its
/// status card show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerStatus<'a> {
    /// We hold a live session with it.
    Connected,
    /// We asked to connect to it, and it has not answered yet.
    Connecting,
    /// Its connection dropped, and the core is reconnecting to it.
    Reconnecting,
    /// Our last try to connect to it failed, or its session dropped, for this reason.
    Failed(&'a str),
    /// We hold no session with it: we never tried, cancelled, or disconnected on purpose. This
    /// says nothing of whether the server is up: we do not poll servers to find out.
    NotConnected,
}

/// Which video track is currently fullscreen, and which window is hosting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FullscreenState {
    pub(crate) track_id: u32,
    pub(crate) window: window::Id,
}

/// Root reactive UI state of the Entmoot Iced application.
pub(crate) struct EntmootApp {
    pub(crate) main_window: window::Id,
    /// Separate popout window hosting the multi-tile video stage, if open.
    pub(crate) popout_window: Option<window::Id>,
    /// Whether the popout window is pinned always-on-top.
    pub(crate) popout_on_top: bool,
    /// Cached Entmoot app icon handle for in-app branding headers.
    pub(crate) brand_icon: Option<iced::widget::image::Handle>,
    pub(crate) cmd_tx: Option<mpsc::UnboundedSender<ClientCommand>>,
    /// Our display name, as saved with the profile.
    pub(crate) display_name: String,
    /// The display name being typed, in the join view or Settings → Profile.
    pub(crate) display_name_input: String,
    /// Our avatar, as set on every server.
    pub(crate) own_avatar: Option<iced::widget::image::Handle>,
    /// Cached server avatar handles keyed by `(host, port)`, kept across server switches and
    /// loaded from disk at startup so the server rail shows icons before reconnecting.
    pub(crate) server_avatars: HashMap<(String, u16), iced::widget::image::Handle>,
    pub(crate) invite_uri_input: String,
    pub(crate) public_key_short: String,
    pub(crate) saved_servers: Vec<SavedServer>,
    /// The saved server whose removal the open dialog asks to confirm.
    pub(crate) confirm_remove_saved: Option<SavedServer>,
    /// The `(host, port)` of each server we asked to connect to that has not answered yet.
    pub(crate) connecting: HashSet<(String, u16)>,
    /// Why the last try to connect to a saved server failed, or `Connection lost` if its
    /// session dropped and we stopped reconnecting, keyed by `(host, port)`. Cleared by the next
    /// try. A server we disconnected from on purpose has none.
    pub(crate) connect_failures: HashMap<(String, u16), String>,
    pub(crate) connected: Option<ConnectedServerState>,
    /// The server of a voice call that continues while `connected` is another server, as it
    /// was when we left it.
    pub(crate) background: Option<ConnectedServerState>,
    /// Whether the main pane shows something else than `connected`: the join panel, or the
    /// status card of `offline_server`.
    pub(crate) show_join_panel: bool,
    /// The saved server we are not connected to, picked in the rail, whose status card (with
    /// Retry and Remove) the join panel's place shows, as `(host, port)`. Only meaningful while
    /// `show_join_panel` is set.
    pub(crate) offline_server: Option<(String, u16)>,
    /// The settings page shown in place of the main stage, if any.
    pub(crate) settings_page: Option<SettingsPage>,
    pub(crate) self_muted: bool,
    pub(crate) self_deafened: bool,
    pub(crate) bitrate_kbps: u32,
    pub(crate) input_mode: SavedInputMode,
    pub(crate) vad_threshold_dbfs: f32,
    pub(crate) ptt_key: PttKey,
    pub(crate) ptt_status: PttStatus,
    pub(crate) ptt_pressed: bool,
    pub(crate) dsp_config: VoiceDspConfig,
    pub(crate) audio_devices: Vec<AudioDeviceInfo>,
    pub(crate) webcam_devices: Vec<WebcamDeviceInfo>,
    pub(crate) capture_targets: Vec<CaptureTargetInfo>,
    /// Preview thumbnails for the open Share Screen picker, keyed by target ID.
    pub(crate) capture_thumbnails: HashMap<String, iced::widget::image::Handle>,
    pub(crate) app_audio_sources: Vec<AudioAppSource>,
    pub(crate) capture_device_id: Option<String>,
    pub(crate) playback_device_id: Option<String>,
    pub(crate) webcam_device_id: Option<String>,
    /// Whether local notification sounds play for voice and chat events.
    pub(crate) sounds_enabled: bool,
    /// Linear notification sound volume (`0.0..=1.0`).
    pub(crate) sound_volume: f32,
    /// Linear server soundboard playback volume (`0.0..=1.0`).
    pub(crate) soundboard_volume: f32,
    /// Whether local server soundboard playback is muted.
    pub(crate) soundboard_muted: bool,
    /// Resolution, framerate and bitrate for screen shares.
    pub(crate) screen_quality: StreamQuality,
    /// Resolution, framerate and bitrate for the camera.
    pub(crate) webcam_quality: StreamQuality,
    /// Whether the sharing line, the stream list and video tiles show stream details.
    pub(crate) show_stream_info: bool,
    /// Whether the voice stage shows audio diagnostics (packet counts, xruns, RTT,
    /// uplink/downlink loss, and per-track codec, bitrate and jitter).
    pub(crate) show_audio_info: bool,
    /// What the core knows about app updates.
    pub(crate) update_status: UpdateStatus,
    /// The user put off the update banner ("Later"), until there is news about another update.
    pub(crate) update_banner_dismissed: bool,
    /// Look for a new release at startup and every 12 hours.
    pub(crate) check_for_updates: bool,
    /// Whether the next screen share can skip the OS source picker (see
    /// [`entmoot_client_core::ClientUpdate::ScreenShareSourceRemembered`]).
    pub(crate) screen_source_remembered: bool,
    pub(crate) mic_test_running: bool,
    pub(crate) mic_test_snapshot: MicTestSnapshot,
    pub(crate) track_volumes: HashMap<u32, f32>,
    pub(crate) track_mutes: HashMap<u32, bool>,
    /// Voice track ID of the participant card currently hovered, to reveal its volume controls.
    pub(crate) hovered_participant: Option<u32>,
    /// Voice track ID whose volume slider is currently being dragged, keeping it mounted even
    /// if the pointer drifts outside the card.
    pub(crate) dragging_volume_track: Option<u32>,
    pub(crate) telemetry: VoiceTelemetrySnapshot,
    pub(crate) video_telemetry: VideoTelemetrySnapshot,
    /// Per-second rates of the voice and video telemetry counters.
    pub(crate) rates: RateMeter,
    /// Last `PathTelemetry::downlink_sample_seq` sampled into `rates`, so downlink loss rates
    /// only advance when fresh server counters arrive.
    pub(crate) last_downlink_sample_seq: u64,
    pub(crate) error_banner: Option<String>,
    pub(crate) status_toast: Option<StatusToast>,
    /// Multi-tile video stage layout (grid, spotlight, filmstrip).
    pub(crate) video_stage: VideoStageState,
    /// Video tile shown fullscreen in place of its host window's UI.
    pub(crate) fullscreen: Option<FullscreenState>,
    /// Our windows that have focus (at most one, unless focus events arrive out of order).
    pub(crate) focused_windows: HashSet<window::Id>,
    /// Waiting for the core actor to close its QUIC sessions before calling `iced::exit()`.
    pub(crate) shutting_down: bool,
    /// Whether our icon is in the system tray, so closing the main window hides it there
    /// instead of quitting.
    pub(crate) tray_ready: bool,
}

impl EntmootApp {
    /// Opens the main window and initializes default UI state.
    pub(crate) fn boot() -> (Self, Task<Message>) {
        let (main_window, open_main) = window::open(window::Settings {
            size: MAIN_WINDOW_SIZE,
            position: window::Position::Centered,
            icon: icon::window_icon(),
            platform_specific: window_platform_settings(),
            // Closing it hides it in the tray while there is one; see `WindowCloseRequested`.
            exit_on_close_request: false,
            ..window::Settings::default()
        });
        (
            Self {
                main_window,
                popout_window: None,
                popout_on_top: false,
                brand_icon: icon::brand_handle(),
                cmd_tx: None,
                display_name: String::new(),
                display_name_input: String::new(),
                own_avatar: None,
                server_avatars: HashMap::new(),
                invite_uri_input: String::new(),
                public_key_short: String::from("loading…"),
                saved_servers: Vec::new(),
                confirm_remove_saved: None,
                connecting: HashSet::new(),
                connect_failures: HashMap::new(),
                connected: None,
                background: None,
                show_join_panel: true,
                offline_server: None,
                settings_page: None,
                self_muted: false,
                self_deafened: false,
                bitrate_kbps: 192,
                input_mode: SavedInputMode::default(),
                vad_threshold_dbfs: -40.0,
                ptt_key: PttKey::default(),
                ptt_status: PttStatus::Inactive,
                ptt_pressed: false,
                dsp_config: VoiceDspConfig::default(),
                audio_devices: Vec::new(),
                webcam_devices: Vec::new(),
                capture_targets: Vec::new(),
                capture_thumbnails: HashMap::new(),
                app_audio_sources: Vec::new(),
                capture_device_id: None,
                playback_device_id: None,
                webcam_device_id: None,
                sounds_enabled: true,
                sound_volume: 0.75,
                soundboard_volume: 0.75,
                soundboard_muted: false,
                screen_quality: StreamQuality::SCREEN_DEFAULT,
                webcam_quality: StreamQuality::WEBCAM_DEFAULT,
                show_stream_info: false,
                show_audio_info: false,
                update_status: UpdateStatus::Unknown,
                update_banner_dismissed: false,
                check_for_updates: true,
                screen_source_remembered: false,
                mic_test_running: false,
                mic_test_snapshot: MicTestSnapshot::default(),
                track_volumes: HashMap::new(),
                track_mutes: HashMap::new(),
                hovered_participant: None,
                dragging_volume_track: None,
                telemetry: VoiceTelemetrySnapshot::default(),
                video_telemetry: VideoTelemetrySnapshot::default(),
                rates: RateMeter::default(),
                last_downlink_sample_seq: 0,
                error_banner: None,
                status_toast: None,
                video_stage: VideoStageState::default(),
                fullscreen: None,
                focused_windows: HashSet::from([main_window]),
                shutting_down: false,
                tray_ready: false,
            },
            open_main.discard(),
        )
    }

    /// Title bar text for `window_id` (main window or video popout window).
    pub(crate) fn title(&self, window_id: window::Id) -> String {
        if self.popout_window == Some(window_id) {
            return self.popout_window_title();
        }
        match &self.connected {
            Some(s) => format!("Entmoot — {}", s.server_name),
            None => "Entmoot".to_string(),
        }
    }

    fn popout_window_title(&self) -> String {
        let Some(conn) = self.voice_server() else {
            return "Entmoot — Video".to_string();
        };
        let channel = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str());
        if let Some(fs) = self.fullscreen
            && self.popout_window == Some(fs.window)
            && let Some(owner) = self.track_owner_label(conn, fs.track_id)
        {
            return format!("Entmoot — {owner}");
        }
        let count = self.active_video_tracks().len();
        match (channel, count) {
            (Some(ch), 1) => {
                let owner = self
                    .active_video_tracks()
                    .first()
                    .and_then(|(id, _)| self.track_owner_label(conn, *id));
                match owner {
                    Some(name) => format!("Entmoot — {name} ({ch})"),
                    None => format!("Entmoot Video — {ch}"),
                }
            }
            (Some(ch), n) if n > 1 => format!("Entmoot Video — {ch} ({n} streams)"),
            (Some(ch), _) => format!("Entmoot Video — {ch}"),
            (None, _) => "Entmoot — Video".to_string(),
        }
    }

    /// Whether the typed display name is valid and differs from the saved one.
    pub(crate) fn display_name_savable(&self) -> bool {
        let typed = self.display_name_input.trim();
        entmoot_proto::is_valid_display_name(typed) && typed != self.display_name
    }

    /// Shows `text` under the header until it fades out.
    pub(crate) fn show_toast(&mut self, text: impl Into<String>) {
        self.status_toast = Some(StatusToast {
            text: text.into(),
            shown_at: Instant::now(),
        });
    }

    /// Sends `cmd` to the background `entmoot-client-core` actor.
    pub(crate) fn send_cmd(&self, cmd: ClientCommand) {
        if let Some(tx) = &self.cmd_tx
            && tx.send(cmd).is_err()
        {
            tracing::warn!("client actor channel closed; command undelivered");
        }
    }

    /// The saved resolution, framerate and bitrate for screen shares or the camera.
    pub(crate) fn stream_quality(&self, kind: VideoStreamKind) -> StreamQuality {
        match kind {
            VideoStreamKind::VideoStreamScreen => self.screen_quality,
            VideoStreamKind::VideoStreamWebcam => self.webcam_quality,
        }
    }

    pub(crate) fn stream_quality_mut(&mut self, kind: VideoStreamKind) -> &mut StreamQuality {
        match kind {
            VideoStreamKind::VideoStreamScreen => &mut self.screen_quality,
            VideoStreamKind::VideoStreamWebcam => &mut self.webcam_quality,
        }
    }

    /// Whether `srv` is the viewed server or the background voice call's.
    pub(crate) fn is_connected_to(&self, srv: &SavedServer) -> bool {
        self.held_server(&srv.host, srv.port).is_some()
    }

    /// The viewed server or the background voice call's, if it is the one at `host:port`.
    fn held_server(&self, host: &str, port: u16) -> Option<&ConnectedServerState> {
        [&self.connected, &self.background]
            .into_iter()
            .flatten()
            .find(|c| c.host == host && c.port == port)
    }

    /// How things stand with the server at `host:port`. Only a live session counts as
    /// connected: servers we hold none with are not polled.
    pub(crate) fn server_status(&self, host: &str, port: u16) -> ServerStatus<'_> {
        if let Some(conn) = self.held_server(host, port) {
            return if conn.reconnect_attempt.is_some() {
                ServerStatus::Reconnecting
            } else {
                ServerStatus::Connected
            };
        }
        let key = (host.to_string(), port);
        if self.connecting.contains(&key) {
            ServerStatus::Connecting
        } else if let Some(reason) = self.connect_failures.get(&key) {
            ServerStatus::Failed(reason)
        } else {
            ServerStatus::NotConnected
        }
    }

    /// The saved server whose status card the main pane shows, with its index.
    pub(crate) fn shown_offline_server(&self) -> Option<(usize, &SavedServer)> {
        let (host, port) = self
            .offline_server
            .as_ref()
            .filter(|_| self.show_join_panel)?;
        self.saved_servers
            .iter()
            .enumerate()
            .find(|(_, s)| s.host == *host && s.port == *port)
    }

    /// Whether the saved server `srv` may be removed: not while we are connected or
    /// connecting to it.
    pub(crate) fn can_remove_saved(&self, srv: &SavedServer) -> bool {
        matches!(
            self.server_status(&srv.host, srv.port),
            ServerStatus::NotConnected | ServerStatus::Failed(_)
        )
    }

    /// Shows the connected server in the main pane, in place of the join panel or a status
    /// card.
    pub(crate) fn show_connected_server(&mut self) {
        self.show_join_panel = false;
        self.offline_server = None;
    }

    /// Forgets what we know of servers no longer saved, and leaves the status card of one.
    pub(crate) fn forget_unsaved_servers(&mut self) {
        let saved = |(host, port): &(String, u16)| {
            self.saved_servers
                .iter()
                .any(|s| s.host == *host && s.port == *port)
        };
        self.connect_failures.retain(|key, _| saved(key));
        if self.offline_server.as_ref().is_some_and(|key| !saved(key)) {
            self.offline_server = None;
        }
    }

    /// The server voice and video updates are about: the background server while there is
    /// one, or else the viewed one.
    pub(crate) fn voice_server(&self) -> Option<&ConnectedServerState> {
        self.background.as_ref().or(self.connected.as_ref())
    }

    /// The server voice and video updates are about: the background server while there is
    /// one, or else the viewed one.
    pub(crate) fn voice_server_mut(&mut self) -> Option<&mut ConnectedServerState> {
        self.background.as_mut().or(self.connected.as_mut())
    }

    /// Shows the settings at `page`, in place of the viewed server's settings if they are open,
    /// refreshing the devices it lists.
    pub(crate) fn show_settings_page(&mut self, page: SettingsPage) {
        if let Some(conn) = self.connected.as_mut() {
            conn.server_settings = None;
        }
        if self.settings_page == Some(page) {
            return;
        }
        self.settings_page = Some(page);
        match page {
            SettingsPage::Audio => self.send_cmd(ClientCommand::RefreshDevices),
            SettingsPage::Video => self.send_cmd(ClientCommand::RefreshVideoSources),
            SettingsPage::Profile | SettingsPage::Notifications | SettingsPage::Updates => {}
        }
    }

    /// Closes the settings, back to the channel (or join panel) they covered.
    pub(crate) fn close_settings(&mut self) {
        self.settings_page = None;
        self.mark_visible_channel_read();
    }

    /// Shows the viewed server's settings at `page`, in place of its channel, the join panel
    /// or the settings. Invites & Bans, only for Admins and Owners, lists both again.
    pub(crate) fn show_server_settings(&mut self, page: ServerSettingsPage) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        // The menu offers no settings while reconnecting, and Invites & Bans only to admins.
        if conn.reconnect_attempt.is_some()
            || (page == ServerSettingsPage::InvitesAndBans && !conn.can_manage_channels())
        {
            return;
        }
        conn.server_menu_open = false;
        // Its Manage button leads from the soundboard to its page here.
        conn.soundboard_open = false;
        let settings = conn
            .server_settings
            .get_or_insert_with(|| ServerSettings::new(page));
        if settings.page != page {
            settings.page = page;
            settings.filter.clear();
            settings.clip_rename = None;
        }
        self.settings_page = None;
        self.show_connected_server();
        if page == ServerSettingsPage::InvitesAndBans {
            self.send_cmd(ClientCommand::ListInvites);
            self.send_cmd(ClientCommand::ListBans);
        }
    }

    /// Starts renaming soundboard clip `sound_id` in the viewed server's settings, from its
    /// current name, if we may. Returns whether it started.
    pub(crate) fn start_clip_rename(&mut self, sound_id: String) -> bool {
        let Some(conn) = self.connected.as_mut() else {
            return false;
        };
        let Some(name) = conn
            .soundboard_sounds
            .iter()
            .find(|s| s.id == sound_id && conn.can_manage_soundboard_sound(s))
            .map(|s| s.name.clone())
        else {
            return false;
        };
        let Some(settings) = conn.server_settings.as_mut() else {
            return false;
        };
        settings.clip_rename = Some(ClipRename {
            sound_id,
            draft: name,
        });
        true
    }

    /// Renames the clip being renamed in the viewed server's settings to the typed name, and
    /// stops renaming it. A name that is not valid keeps it open; an unchanged one sends nothing.
    pub(crate) fn submit_clip_rename(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let Some(settings) = conn.server_settings.as_mut() else {
            return;
        };
        let Some(rename) = settings
            .clip_rename
            .take_if(|rename| is_valid_soundboard_name(rename.draft.trim()))
        else {
            return;
        };
        let name = rename.draft.trim().to_string();
        let changed = conn
            .soundboard_sounds
            .iter()
            .find(|s| s.id == rename.sound_id)
            .is_some_and(|s| s.name != name && conn.can_manage_soundboard_sound(s));
        if changed {
            self.send_cmd(ClientCommand::RenameSoundboardSound {
                sound_id: rename.sound_id,
                name,
            });
        }
    }

    /// Opens the emoji picker for `target`, at its suggestions, or closes it if it is open for
    /// `target` already. A clip we may not change gets none. Returns whether it opened.
    pub(crate) fn toggle_emoji_picker(&mut self, target: EmojiTarget) -> bool {
        let Some(conn) = self.connected.as_mut() else {
            return false;
        };
        if let EmojiTarget::Clip(sound_id) = &target
            && !conn
                .soundboard_sounds
                .iter()
                .any(|s| &s.id == sound_id && conn.can_manage_soundboard_sound(s))
        {
            return false;
        }
        if conn
            .emoji_picker
            .take_if(|picker| picker.target == target)
            .is_some()
        {
            return false;
        }
        conn.emoji_picker = Some(EmojiPicker::new(target));
        true
    }

    /// Closes the emoji picker; the composer gets the focus back if it was for that.
    pub(crate) fn close_emoji_picker(&mut self) -> Task<Message> {
        let closed = self
            .connected
            .as_mut()
            .and_then(|conn| conn.emoji_picker.take());
        match closed {
            Some(EmojiPicker {
                target: EmojiTarget::Composer(_),
                ..
            }) => operation::focus(COMPOSER_INPUT_ID),
            _ => Task::none(),
        }
    }

    /// The open emoji picker, if any.
    pub(crate) fn emoji_picker_mut(&mut self) -> Option<&mut EmojiPicker> {
        self.connected.as_mut()?.emoji_picker.as_mut()
    }

    /// Picks `emoji` (trimmed) in the open emoji picker, and closes it: it becomes the clip's
    /// icon (empty removes it; an unchanged one sends nothing), a reaction to the message (and
    /// its quick reactions close), or the end of the message being written, focused again.
    /// An emoji the target cannot take keeps the picker open.
    pub(crate) fn pick_emoji(&mut self, emoji: &str) -> Task<Message> {
        let emoji = emoji.trim();
        let Some(conn) = self.connected.as_mut() else {
            return Task::none();
        };
        let Some(target) = conn.emoji_picker.as_ref().map(|p| p.target.clone()) else {
            return Task::none();
        };
        let fits = match target {
            EmojiTarget::NewClip | EmojiTarget::Clip(_) => is_valid_soundboard_emoji(emoji),
            EmojiTarget::Reaction(_) | EmojiTarget::Composer(_) => !emoji.is_empty(),
        };
        if !fits {
            return Task::none();
        }
        conn.emoji_picker = None;
        match target {
            EmojiTarget::NewClip => conn.soundboard_emoji_input = emoji.to_owned(),
            EmojiTarget::Clip(sound_id) => {
                let changed = conn
                    .soundboard_sounds
                    .iter()
                    .find(|s| s.id == sound_id)
                    .is_some_and(|s| s.emoji != emoji && conn.can_manage_soundboard_sound(s));
                if changed {
                    self.send_cmd(ClientCommand::SetSoundboardSoundEmoji {
                        sound_id,
                        emoji: emoji.to_owned(),
                    });
                }
            }
            EmojiTarget::Reaction(message_id) => {
                conn.chat.reaction_picker_for = None;
                self.send_cmd(ClientCommand::ToggleReaction {
                    message_id,
                    emoji: emoji.to_owned(),
                });
            }
            EmojiTarget::Composer(channel_id) => {
                let draft = format!("{}{emoji}", conn.chat.draft(&channel_id));
                conn.chat.set_draft(&channel_id, draft);
                conn.mention_picker = MentionPicker::default();
                return operation::focus(COMPOSER_INPUT_ID);
            }
        }
        Task::none()
    }

    /// Closes the emoji picker once what it picks for is no longer shown: a clip's icon off the
    /// Soundboard page of Server Settings (or while the new clip uploads, or once the clip is
    /// gone), a message's reactions once its quick reactions have closed (such as when it was
    /// deleted), or the composer of a channel no longer shown.
    pub(crate) fn close_hidden_emoji_picker(&mut self) {
        let chat_channel = self.visible_text_channel_id();
        let app_page_shown = self.show_join_panel || self.settings_page.is_some();
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let Some(picker) = &conn.emoji_picker else {
            return;
        };
        let soundboard_page = !app_page_shown
            && conn
                .server_settings
                .as_ref()
                .is_some_and(|settings| settings.page == ServerSettingsPage::Soundboard);
        let shown = match &picker.target {
            EmojiTarget::NewClip => soundboard_page && !conn.soundboard_uploading,
            EmojiTarget::Clip(sound_id) => {
                soundboard_page
                    && conn
                        .soundboard_sounds
                        .iter()
                        .any(|s| &s.id == sound_id && conn.can_manage_soundboard_sound(s))
            }
            EmojiTarget::Reaction(message_id) => {
                chat_channel.is_some()
                    && conn.chat.reaction_picker_for.as_deref() == Some(message_id.as_str())
            }
            EmojiTarget::Composer(channel_id) => chat_channel.as_deref() == Some(channel_id),
        };
        if !shown {
            conn.emoji_picker = None;
        }
    }

    /// Closes the viewed server's settings, back to the channel they covered.
    pub(crate) fn close_server_settings(&mut self) {
        if self
            .connected
            .as_mut()
            .is_some_and(|conn| conn.server_settings.take().is_some())
        {
            self.mark_visible_channel_read();
        }
    }

    /// Closes the settings and the viewed server's settings, for a view that takes their place.
    pub(crate) fn close_all_settings(&mut self) {
        self.settings_page = None;
        if let Some(conn) = self.connected.as_mut() {
            conn.server_settings = None;
        }
    }

    /// The text channel currently displayed on screen, if any.
    pub(crate) fn visible_text_channel_id(&self) -> Option<String> {
        if self.show_join_panel || self.settings_page.is_some() {
            return None;
        }
        let conn = self.connected.as_ref()?;
        if conn.active_stage != ActiveStage::TextChat || conn.server_settings.is_some() {
            return None;
        }
        conn.selected_text_channel.clone()
    }

    /// Ordered `(track_id, kind)` list of every active video tile: watched remote streams first,
    /// then live local screen share and webcam previews.
    pub(crate) fn active_video_tracks(&self) -> Vec<(u32, VideoStreamKind)> {
        let Some(conn) = self.voice_server() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(conn.watched_streams.len() + 2);
        for (track_id, _) in &conn.watched_streams {
            let kind = conn
                .video_streams
                .iter()
                .find(|s| s.video_track_id == *track_id)
                .map_or(VideoStreamKind::VideoStreamScreen, VideoStreamInfo::kind);
            out.push((*track_id, kind));
        }
        if let LocalVideoState::Live {
            info,
            hidden: false,
            ..
        } = &conn.screen_share
        {
            out.push((info.video_track_id, VideoStreamKind::VideoStreamScreen));
        }
        if let LocalVideoState::Live {
            info,
            hidden: false,
            ..
        } = &conn.webcam
        {
            out.push((info.video_track_id, VideoStreamKind::VideoStreamWebcam));
        }
        out
    }

    /// Returns the frame slot for any active video tile (`watched_streams` or local preview).
    pub(crate) fn find_video_slot(&self, track_id: u32) -> Option<VideoFrameSlot> {
        let conn = self.voice_server()?;
        if let Some((_, slot)) = conn.watched_streams.iter().find(|(id, _)| *id == track_id) {
            return Some(slot.clone());
        }
        for state in [&conn.screen_share, &conn.webcam] {
            if let LocalVideoState::Live {
                info,
                preview,
                hidden: false,
                ..
            } = state
                && info.video_track_id == track_id
            {
                return Some(preview.clone());
            }
        }
        None
    }

    /// Human-readable owner name for an active video track (watched or local).
    pub(crate) fn track_owner_label(
        &self,
        conn: &ConnectedServerState,
        track_id: u32,
    ) -> Option<String> {
        if let Some(info) = conn
            .video_streams
            .iter()
            .find(|s| s.video_track_id == track_id)
        {
            if info.owner_user_id == conn.self_user.id {
                return Some(format!("{} (You)", info.owner_display_name));
            }
            return Some(info.owner_display_name.clone());
        }
        for state in [&conn.screen_share, &conn.webcam] {
            if let LocalVideoState::Live { info, .. } = state
                && info.video_track_id == track_id
            {
                return Some(format!("{} (You)", conn.self_user.display_name));
            }
        }
        None
    }

    /// Leaves stream fullscreen and restores whichever window entered it.
    pub(crate) fn exit_stream_fullscreen(&mut self) -> Task<Message> {
        let Some(fs) = self.fullscreen.take() else {
            return Task::none();
        };
        tracing::debug!(track_id = fs.track_id, "stream left fullscreen");
        window::set_mode(fs.window, window::Mode::Windowed)
    }

    /// Opens the video popout window (or focuses it if already open).
    pub(crate) fn open_popout_window(&mut self) -> Task<Message> {
        if let Some(id) = self.popout_window {
            return window::gain_focus(id);
        }
        if self.active_video_tracks().is_empty() {
            return Task::none();
        }
        let exit_main_fs = if self
            .fullscreen
            .is_some_and(|fs| fs.window == self.main_window)
        {
            self.exit_stream_fullscreen()
        } else {
            Task::none()
        };
        let (id, open_task) = window::open(window::Settings {
            size: POPOUT_WINDOW_SIZE,
            min_size: Some(POPOUT_MIN_SIZE),
            resizable: true,
            icon: icon::window_icon(),
            platform_specific: window_platform_settings(),
            ..window::Settings::default()
        });
        self.popout_window = Some(id);
        self.popout_on_top = false;
        tracing::info!("video popout window opened");
        Task::batch([exit_main_fs, open_task.discard()])
    }

    /// Closes the video popout window and returns video tiles to the main window.
    pub(crate) fn close_popout_window(&mut self) -> Task<Message> {
        let Some(id) = self.popout_window.take() else {
            return Task::none();
        };
        self.popout_on_top = false;
        if self.fullscreen.is_some_and(|fs| fs.window == id) {
            self.fullscreen = None;
        }
        tracing::info!("video popout window closed");
        window::close(id)
    }

    /// Begins graceful shutdown: closes any popout window, drops the core actor's command
    /// channel so it immediately sends QUIC `CONNECTION_CLOSE` and leaves voice, and waits for
    /// [`Message::ActorStopped`] (bounded by [`SHUTDOWN_TIMEOUT`]) before exiting.
    pub(crate) fn begin_shutdown(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        if let Some(popout) = self.popout_window.take() {
            tasks.push(window::close(popout));
        }
        if self.shutting_down {
            return Task::batch(tasks);
        }
        self.shutting_down = true;
        if self.cmd_tx.take().is_none() {
            return iced::exit();
        }
        tasks.push(
            Task::future(async { tokio::time::sleep(SHUTDOWN_TIMEOUT).await })
                .map(|()| Message::ShutdownTimedOut),
        );
        Task::batch(tasks)
    }

    /// Marks the visible text channel read, as far as it is loaded.
    pub(crate) fn mark_visible_channel_read(&mut self) {
        let Some(ch_id) = self.visible_text_channel_id() else {
            return;
        };
        let mark = self
            .connected
            .as_mut()
            .and_then(|c| c.chat.mark_channel_visible(&ch_id));
        if let Some((channel_id, last_read_message_id)) = mark {
            self.send_cmd(ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            });
        }
    }

    /// Asks the core for the images the view needs, and drops the others.
    pub(crate) fn sync_images(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let (inline, others) = conn.needed_images();
        for hash in conn.images.sync(inline, &others) {
            self.send_cmd(ClientCommand::LoadImage { hash });
        }
    }

    /// Whether `participant` is currently speaking, combining SFU active-speaker events and
    /// local audio activity.
    pub(crate) fn is_participant_speaking(
        &self,
        participant: &VoiceParticipant,
        is_self: bool,
    ) -> bool {
        if is_self {
            return !self.self_muted && self.telemetry.local_speaking;
        }
        // The SFU's view also works while deafened, when no remote audio reaches the mixer.
        let sfu_speaking = self
            .voice_server()
            .is_some_and(|conn| conn.active_speakers.contains(&participant.user_id));
        sfu_speaking
            || self
                .telemetry
                .remote_tracks
                .get(&participant.voice_track_id)
                .is_some_and(|t| t.activity.speaking)
    }
}
