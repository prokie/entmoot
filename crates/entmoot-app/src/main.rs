//! Entmoot pure-Rust desktop client built on Iced 0.14 (`wgpu` backend).
//!
//! All networking, Ed25519 identity management, profile persistence, global Push-to-Talk,
//! and 48 kHz Opus voice I/O live in `entmoot-client-core`; this binary is a thin reactive view.
//!
//! Set `ENTMOOT_PROFILE=alice` to run instances with separate identities side by side for
//! testing; each named profile is kept next to the default one, so it survives reboots.
//! `ENTMOOT_PROFILE_DIR=<dir>` puts a profile at an explicit path instead.

// Release builds on Windows open no console window; logs go to the profile's log file instead.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod attachments;
mod channel_dialog;
mod channel_drag;
mod chat;
mod emoji;
mod icon;
mod links;
mod logging;
mod mentions;
mod message;
mod search;
mod share_dialog;
mod state;
mod stats;
mod subscription;
#[cfg(test)]
mod tests;
mod theme;
mod tray;
mod update;
mod video_stage;
mod video_tile;
mod view;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use entmoot_client_core::ClientProfileStore;
use iced::widget::Id;
use iced::{Size, Theme, window};

#[cfg(test)]
pub(crate) use message::MentionKey;
pub(crate) use message::{
    ActiveStage, DeviceOption, MenuPlace, Message, ParticipantMenu, ServerSettingsPage,
    SettingsPage,
};
#[cfg(test)]
pub(crate) use state::FullscreenState;
pub(crate) use state::{
    ClipRename, ConfirmRemoval, ConnectedServerState, EmojiPicker, EmojiTarget, EntmootApp,
    LocalVideoState, ServerSettings,
};

pub(crate) const CHAT_TIMELINE_ID: Id = Id::new("chat-timeline");
/// The row in the chat timeline of the found message we jumped to, scrolled to.
pub(crate) const JUMP_TARGET_ID: Id = Id::new("jump-target");
/// The field of the message search, focused when the search opens.
pub(crate) const SEARCH_INPUT_ID: Id = Id::new("search-input");
/// The scrolling list of messages found, back at its top for a new search.
pub(crate) const SEARCH_RESULTS_ID: Id = Id::new("search-results");
/// The message composer, focused again after completing an `@name` in it.
pub(crate) const COMPOSER_INPUT_ID: Id = Id::new("chat-composer");
/// Name field of the channel dialog, focused when the dialog opens.
pub(crate) const CHANNEL_NAME_INPUT_ID: Id = Id::new("channel-name-input");
/// Name field of the soundboard clip being renamed in Server Settings, focused when it opens.
pub(crate) const CLIP_RENAME_INPUT_ID: Id = Id::new("clip-rename-input");
/// The search field of the emoji picker, focused when it opens.
pub(crate) const EMOJI_SEARCH_ID: Id = Id::new("emoji-search");
/// The scrolling grid of the emoji picker, scrolled to show the emoji the arrow keys highlight.
pub(crate) const EMOJI_GRID_ID: Id = Id::new("emoji-grid");

/// Initial logical size of the main Entmoot window.
pub(crate) const MAIN_WINDOW_SIZE: Size = Size::new(1180.0, 760.0);
/// How long a status toast shows before it fades out.
pub(crate) const TOAST_SHOWN: Duration = Duration::from_secs(4);
/// How long a status toast takes to fade out.
pub(crate) const TOAST_FADE: Duration = Duration::from_millis(500);
/// Initial logical size of the video popout window.
pub(crate) const POPOUT_WINDOW_SIZE: Size = Size::new(960.0, 600.0);
/// Minimum logical size of the video popout window (allows compact PiP resizing).
pub(crate) const POPOUT_MIN_SIZE: Size = Size::new(360.0, 240.0);
/// Maximum time to wait for the core actor to close its QUIC sessions before forcing exit.
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "linux")]
pub(crate) fn window_platform_settings() -> window::settings::PlatformSpecific {
    window::settings::PlatformSpecific {
        application_id: "entmoot".to_string(),
        ..window::settings::PlatformSpecific::default()
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn window_platform_settings() -> window::settings::PlatformSpecific {
    window::settings::PlatformSpecific::default()
}

/// Set when the user restarts to finish an update: once the UI has closed, `main` starts the
/// updated app.
pub(crate) static RESTART_AFTER_EXIT: AtomicBool = AtomicBool::new(false);

fn main() -> iced::Result {
    // Before logging starts, so a second launch leaves the running one's log alone.
    if tray::show_running_instance() {
        return Ok(());
    }
    logging::init(&profile_store().log_dir());

    let result = iced::daemon(EntmootApp::boot, EntmootApp::update, EntmootApp::view)
        .title(EntmootApp::title)
        .theme(Theme::Dark)
        .subscription(EntmootApp::subscription)
        .font(emoji::EMOJI_FONT_BYTES)
        .run();

    if RESTART_AFTER_EXIT.load(Ordering::Relaxed) {
        match entmoot_client_core::update::relaunch() {
            Ok(()) => tracing::info!("started the updated app"),
            Err(e) => tracing::warn!(error = %e, "failed to start the updated app"),
        }
    }
    result
}

/// The profile at `ENTMOOT_PROFILE_DIR`, else the named profile `ENTMOOT_PROFILE`, else the
/// OS-standard one.
///
/// # Panics
/// If `ENTMOOT_PROFILE` isn't a valid name, rather than silently using another identity.
pub(crate) fn profile_store() -> ClientProfileStore {
    if let Some(dir) = std::env::var_os("ENTMOOT_PROFILE_DIR") {
        let p = PathBuf::from(dir);
        return ClientProfileStore::open_at(p.join("config"), p.join("data"));
    }
    match std::env::var("ENTMOOT_PROFILE") {
        Ok(name) => ClientProfileStore::open_named(&name)
            .expect("ENTMOOT_PROFILE may only contain letters, digits, '-' and '_'"),
        Err(_) => ClientProfileStore::open_default(),
    }
}
