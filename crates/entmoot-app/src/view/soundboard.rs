//! Soundboard modal, opened from the voice dock to play clips in our call: local mute and
//! volume, and the clips, each previewed to us alone from its corner. Clips are added and
//! deleted in Server Settings → Soundboard.

use std::time::Duration;

use entmoot_proto::wire::SoundboardSoundInfo;
use entmoot_proto::{MAX_SOUNDBOARD_DURATION_MS, MAX_SOUNDBOARD_SOUNDS};
use iced::widget::text::Wrapping;
use iced::widget::{
    Row, Space, button, column, container, hover, progress_bar, row, scrollable, slider, text,
    text_input, tooltip,
};
use iced::{Alignment, Element, Font, Length};

use super::icons::{self, Icon};
use super::server_settings::preview_button;
use super::{modal_close_button, with_tooltip};
use crate::emoji::EMOJI_FONT;
use crate::{ConnectedServerState, EntmootApp, Message, ServerSettingsPage, theme};

/// Maximum height of the scrollable sound grid inside the modal.
const GRID_MAX_HEIGHT: f32 = 300.0;
/// Fixed width of each soundboard tile so 3 fit cleanly across the 560 px modal.
const TILE_WIDTH: f32 = 164.0;
/// How long a recently triggered clip stays highlighted in the modal.
const RECENT_PLAY_HIGHLIGHT: Duration = Duration::from_secs(4);
/// Thickness of a playing clip's progress bar, and of the gap kept for it while idle.
const PROGRESS_GIRTH: f32 = 2.0;
/// Maximum visible name length before the Unicode ellipsis.
const TILE_NAME_MAX_CHARS: usize = 16;
/// Width of the slot at a tile's left holding its clip's emoji, or the play icon.
const TILE_ICON_WIDTH: f32 = 22.0;
/// Text size of a clip's emoji on its tile.
const TILE_EMOJI_SIZE: f32 = 17.0;

impl EntmootApp {
    /// The soundboard modal: volume and mute, then the clips, played in our call when pressed.
    pub(super) fn view_soundboard_modal<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let count = conn.soundboard_sounds.len();
        let in_voice_here = conn.active_voice_channel.is_some();
        let reconnecting = conn.reconnect_attempt.is_some();

        let header = row![
            icons::icon(Icon::AudioLines, 18.0, theme::TEXT_PRIMARY),
            text("Soundboard").size(19).color(theme::TEXT_PRIMARY),
            container(
                text(format!("{count} / {MAX_SOUNDBOARD_SOUNDS}"))
                    .size(11)
                    .color(theme::TEXT_MUTED),
            )
            .padding([3, 7])
            .style(theme::video_overlay_pill_style),
            Space::new().width(Length::Fill),
            with_tooltip(
                button(
                    row![
                        icons::icon(Icon::Settings, 13.0, theme::ICON),
                        text("Manage").size(12),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                )
                .padding([4, 8])
                .style(theme::subtle_action_button)
                .on_press(manage_clips()),
                "Add and delete clips in Server Settings",
                tooltip::Position::Bottom,
            ),
            modal_close_button(Message::ShowSoundboard(false)),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let (mute_icon, mute_tip) = if self.soundboard_muted {
            (Icon::VolumeX, "Unmute soundboard for me")
        } else {
            (Icon::Volume2, "Mute soundboard for me")
        };
        let mute_btn = with_tooltip(
            button(icons::icon(
                mute_icon,
                15.0,
                if self.soundboard_muted {
                    theme::DANGER_RED
                } else {
                    theme::ICON
                },
            ))
            .padding(4)
            .style(theme::subtle_action_button)
            .on_press(Message::ToggleSoundboardMuted),
            mute_tip,
            tooltip::Position::Bottom,
        );

        let volume_bar = row![
            text("Volume")
                .size(12)
                .color(theme::TEXT_MUTED)
                .width(Length::Fixed(48.0)),
            mute_btn,
            slider(
                0.0_f32..=1.0_f32,
                self.soundboard_volume,
                Message::SoundboardVolumeDragged,
            )
            .step(0.05_f32)
            .width(Length::Fill)
            .style(theme::slider_style)
            .on_release(Message::SoundboardVolumeReleased),
            text(format!("{:.0}%", self.soundboard_volume * 100.0))
                .size(12)
                .font(Font::MONOSPACE)
                .color(theme::TEXT_PRIMARY)
                .width(Length::Fixed(42.0))
                .align_x(Alignment::End),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let filter = conn.soundboard_filter_input.trim().to_lowercase();
        let sounds: Vec<_> = conn
            .soundboard_sounds
            .iter()
            .filter(|sound| filter.is_empty() || sound.name.to_lowercase().contains(&filter))
            .collect();
        let grid: Element<'a, Message> = if conn.soundboard_sounds.is_empty() {
            container(
                column![
                    icons::icon(Icon::AudioLines, 28.0, theme::TEXT_MUTED),
                    text("No soundboard clips yet")
                        .size(14)
                        .color(theme::TEXT_PRIMARY),
                    text(format!(
                        "Add short MP3, WAV, OGG or FLAC clips (up to {}s) in Server Settings.",
                        MAX_SOUNDBOARD_DURATION_MS / 1_000
                    ))
                    .size(12)
                    .color(theme::TEXT_MUTED),
                    Space::new().height(4),
                    button(text("Add Clips").size(12))
                        .padding([5, 12])
                        .style(theme::toggle_button(false, false))
                        .on_press(manage_clips()),
                ]
                .spacing(6)
                .align_x(Alignment::Center),
            )
            .width(Length::Fill)
            .padding([28, 16])
            .center_x(Length::Fill)
            .into()
        } else if sounds.is_empty() {
            container(
                text("No clips match your filter.")
                    .size(13)
                    .color(theme::TEXT_MUTED),
            )
            .width(Length::Fill)
            .height(Length::Fixed(72.0))
            .center(Length::Fill)
            .into()
        } else {
            let tiles = sounds.iter().map(|sound| {
                let playback_progress = conn
                    .last_soundboard_played
                    .as_ref()
                    .filter(|(sound_id, _, _)| sound_id == &sound.id)
                    .and_then(|(_, _, at)| {
                        let elapsed = conn.animation_now.saturating_duration_since(*at);
                        let duration = Duration::from_millis(u64::from(sound.duration_ms));
                        (duration > Duration::ZERO && elapsed < duration).then_some(
                            (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0),
                        )
                    });
                let recently_played =
                    conn.last_soundboard_played
                        .as_ref()
                        .is_some_and(|(sound_id, _, at)| {
                            sound_id == &sound.id
                                && conn.animation_now.saturating_duration_since(*at)
                                    < RECENT_PLAY_HIGHLIGHT
                        });
                Self::view_soundboard_tile(
                    sound,
                    in_voice_here && !reconnecting,
                    playback_progress,
                    recently_played,
                )
            });
            scrollable(
                Row::with_children(tiles)
                    .spacing(8)
                    .wrap()
                    .vertical_spacing(8),
            )
            .height(Length::Shrink)
            .width(Length::Fill)
            .into()
        };

        let mut body = column![header, volume_bar];
        if count > 6 || !conn.soundboard_filter_input.is_empty() {
            body = body.push(
                text_input("Filter clips…", &conn.soundboard_filter_input)
                    .size(12)
                    .padding([6, 10])
                    .width(Length::Fill)
                    .on_input(Message::SoundboardFilterChanged),
            );
        }
        // Always one line, so the modal keeps its height when a play is announced.
        let (status, status_color) = if !in_voice_here {
            (
                "Join a voice channel on this server to play clips. Previews still play."
                    .to_owned(),
                theme::TEXT_MUTED,
            )
        } else if let Some((sound_id, user_id, at)) = &conn.last_soundboard_played
            && at.elapsed() < RECENT_PLAY_HIGHLIGHT
            && let Some(sound) = conn.soundboard_sounds.iter().find(|s| &s.id == sound_id)
        {
            let who = conn
                .users
                .iter()
                .find(|u| &u.id == user_id)
                .map_or("Someone", |u| u.display_name.as_str());
            (
                format!("{who} played \"{}\"", sound.name),
                theme::SPEAKING_GREEN,
            )
        } else {
            (
                "Click a clip to play it to everyone in your voice channel.".to_owned(),
                theme::TEXT_MUTED,
            )
        };
        body = body
            .push(
                container(
                    text(status)
                        .size(12)
                        .color(status_color)
                        .wrapping(Wrapping::None),
                )
                .width(Length::Fill)
                .clip(true),
            )
            .push(
                container(grid)
                    .max_height(GRID_MAX_HEIGHT)
                    .width(Length::Fill),
            )
            .spacing(12);

        container(body)
            .padding(20)
            .width(Length::Fill)
            .max_width(560)
            .style(theme::elevated_card_style)
            .into()
    }

    /// Clip `sound`, played in our call when pressed if `can_play`, led by its emoji (or a play
    /// icon), with its preview button shown while hovered.
    fn view_soundboard_tile<'a>(
        sound: &'a SoundboardSoundInfo,
        can_play: bool,
        playback_progress: Option<f32>,
        recently_played: bool,
    ) -> Element<'a, Message> {
        let duration_label = format_duration_ms(sound.duration_ms);
        let playing = playback_progress.is_some();
        // Faded back while it cannot play, under the note saying why.
        let (name_color, detail_color) = if can_play {
            (theme::TEXT_PRIMARY, theme::TEXT_MUTED)
        } else {
            (theme::TEXT_MUTED, theme::TEXT_HINT)
        };
        let icon: Element<'a, Message> = if sound.emoji.is_empty() {
            icons::icon(
                Icon::Play,
                13.0,
                if playing || recently_played {
                    theme::ACCENT
                } else if can_play {
                    theme::TEXT_PRIMARY
                } else {
                    theme::TEXT_HINT
                },
            )
            .into()
        } else {
            text(&sound.emoji)
                .font(EMOJI_FONT)
                .size(TILE_EMOJI_SIZE)
                .wrapping(Wrapping::None)
                .into()
        };
        let play_row = row![
            container(icon)
                .center_x(Length::Fixed(TILE_ICON_WIDTH))
                .clip(true),
            column![
                with_tooltip(
                    text(ellipsize_name(&sound.name, TILE_NAME_MAX_CHARS))
                        .size(13)
                        .color(name_color)
                        .wrapping(Wrapping::None),
                    sound.name.as_str(),
                    tooltip::Position::Top,
                ),
                text(duration_label).size(11).color(detail_color),
            ]
            .spacing(1)
            .width(Length::Fill)
            .clip(true),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        // The bar's row is kept while idle, so a tile keeps its height as a clip plays.
        let progress: Element<'a, Message> = match playback_progress {
            Some(progress) => progress_bar(0.0..=1.0, progress)
                .girth(PROGRESS_GIRTH)
                .style(theme::level_meter_style(theme::ACCENT))
                .into(),
            None => Space::new().height(PROGRESS_GIRTH).into(),
        };
        let tile_content = column![play_row, progress].spacing(5);
        let mut play_btn = button(tile_content)
            .padding([8, 10])
            .width(Length::Fill)
            .style(theme::soundboard_tile_button(playing));
        if can_play {
            play_btn = play_btn.on_press(Message::PlaySoundboardSound(sound.id.clone()));
        }

        // Previewing works out of a call too, while the tile itself cannot play.
        let overlay = container(preview_button(&sound.id))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::End)
            .align_y(Alignment::Center)
            .padding([0, 4]);
        container(hover(play_btn, overlay)).width(TILE_WIDTH).into()
    }
}

/// Shows the soundboard's page of Server Settings, where clips are added and deleted.
fn manage_clips() -> Message {
    Message::ShowServerSettings(ServerSettingsPage::Soundboard)
}

fn ellipsize_name(name: &str, max_chars: usize) -> String {
    let mut chars = name.chars();
    let visible: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut shortened: String = visible.chars().take(max_chars.saturating_sub(1)).collect();
        shortened.push('…');
        shortened
    } else {
        visible
    }
}

/// A clip's length, `ms` milliseconds, to a tenth of a second: `2.4s`.
pub(super) fn format_duration_ms(ms: u32) -> String {
    let tenths = (ms.max(100) + 50) / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

#[cfg(test)]
mod tests {
    use super::ellipsize_name;

    #[test]
    fn clip_names_are_ellipsized_without_splitting_unicode_characters() {
        assert_eq!(ellipsize_name("Short", 5), "Short");
        assert_eq!(ellipsize_name("123456789", 5), "1234…");
        assert_eq!(ellipsize_name("音声クリップ名", 5), "音声クリ…");
    }
}
