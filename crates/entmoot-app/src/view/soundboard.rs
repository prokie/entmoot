//! Server soundboard modal: playback grid, local mute & volume controls, and clip upload form.

use std::time::Duration;

use entmoot_proto::wire::SoundboardSoundInfo;
use entmoot_proto::{MAX_SOUNDBOARD_DURATION_MS, MAX_SOUNDBOARD_SOUNDS, is_valid_soundboard_name};
use iced::widget::text::Wrapping;
use iced::widget::{
    Row, Space, button, column, container, hover, progress_bar, row, scrollable, slider, text,
    text_input, tooltip,
};
use iced::{Alignment, Element, Font, Length};

use super::icons::{self, Icon};
use super::{danger_icon_button, hairline, modal_close_button, with_tooltip};
use crate::{ConnectedServerState, EntmootApp, Message, theme};

/// Maximum height of the scrollable sound grid inside the modal.
const GRID_MAX_HEIGHT: f32 = 300.0;
/// Fixed width of each soundboard tile so 3 fit cleanly across the 560 px modal.
const TILE_WIDTH: f32 = 164.0;
/// How long a recently triggered clip stays highlighted in the modal.
const RECENT_PLAY_HIGHLIGHT: Duration = Duration::from_secs(4);
/// Maximum visible name length before the Unicode ellipsis.
const TILE_NAME_MAX_CHARS: usize = 16;

impl EntmootApp {
    /// The server soundboard modal: volume/mute controls, sound grid, and add-clip footer.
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
                        "Add a short MP3, WAV, OGG, or FLAC clip (up to {}s) below.",
                        MAX_SOUNDBOARD_DURATION_MS / 1_000
                    ))
                    .size(12)
                    .color(theme::TEXT_MUTED),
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
                self.view_soundboard_tile(
                    conn,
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
        if !in_voice_here {
            body = body.push(
                text("Join a voice channel on this server to play clips.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        } else if let Some((sound_id, user_id, at)) = &conn.last_soundboard_played
            && at.elapsed() < RECENT_PLAY_HIGHLIGHT
            && let Some(sound) = conn.soundboard_sounds.iter().find(|s| &s.id == sound_id)
        {
            let who = conn
                .users
                .iter()
                .find(|u| &u.id == user_id)
                .map_or("Someone", |u| u.display_name.as_str());
            body = body.push(
                text(format!("{who} played \"{}\"", sound.name))
                    .size(12)
                    .color(theme::SPEAKING_GREEN),
            );
        }

        body = body
            .push(
                container(grid)
                    .max_height(GRID_MAX_HEIGHT)
                    .width(Length::Fill),
            )
            .push(hairline())
            .push(Self::view_soundboard_upload_footer(conn, reconnecting))
            .spacing(12);

        container(body)
            .padding(20)
            .width(Length::Fill)
            .max_width(560)
            .style(theme::elevated_card_style)
            .into()
    }

    fn view_soundboard_tile<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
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
        let play_row = row![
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
            ),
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

        let mut tile_content = column![play_row].spacing(5);
        if let Some(progress) = playback_progress {
            tile_content = tile_content.push(
                progress_bar(0.0..=1.0, progress)
                    .girth(2)
                    .style(theme::level_meter_style(theme::ACCENT)),
            );
        }
        let mut play_btn = button(tile_content)
            .padding([8, 10])
            .width(Length::Fill)
            .style(theme::soundboard_tile_button(playing));
        if can_play {
            play_btn = play_btn.on_press(Message::PlaySoundboardSound(sound.id.clone()));
        }

        let mut tile: Element<'a, Message> = play_btn.into();
        if conn.can_delete_soundboard_sound(sound) && conn.reconnect_attempt.is_none() {
            let delete = danger_icon_button(
                Icon::Trash2,
                "Delete clip",
                Message::DeleteSoundboardSound(sound.id.clone()),
                tooltip::Position::Top,
            );
            let overlay = container(delete)
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::End)
                .align_y(Alignment::Start)
                .padding(3);
            tile = hover(tile, overlay);
        }

        container(tile).width(TILE_WIDTH).into()
    }

    fn view_soundboard_upload_footer(
        conn: &ConnectedServerState,
        reconnecting: bool,
    ) -> Element<'_, Message> {
        if conn.soundboard_sounds.len() >= MAX_SOUNDBOARD_SOUNDS {
            return text(format!(
                "Soundboard limit reached ({MAX_SOUNDBOARD_SOUNDS} clips). Delete a clip to add another."
            ))
            .size(12)
            .color(theme::TEXT_MUTED)
            .into();
        }

        let file_label = conn
            .soundboard_pending_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Choose Audio…");

        let mut choose_btn = button(
            container(
                row![
                    icons::icon(Icon::AudioLines, 13.0, theme::TEXT_PRIMARY),
                    text(file_label).size(12).wrapping(Wrapping::None),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .max_width(150)
            .clip(true),
        )
        .padding([7, 10])
        .style(theme::toggle_button(false, false));
        if !conn.soundboard_uploading && !reconnecting {
            choose_btn = choose_btn.on_press(Message::PickSoundboardFile);
        }

        let name_ok = is_valid_soundboard_name(conn.soundboard_name_input.trim());
        let can_submit = !conn.soundboard_uploading
            && !reconnecting
            && conn.soundboard_pending_file.is_some()
            && name_ok;

        let mut name_input = text_input("Clip name", &conn.soundboard_name_input)
            .size(13)
            .padding([6, 10])
            .width(Length::Fill);
        if !conn.soundboard_uploading {
            name_input = name_input.on_input(Message::SoundboardNameChanged);
            if can_submit {
                name_input = name_input.on_submit(Message::SubmitSoundboardSound);
            }
        }

        let mut add_btn = button(
            text(if conn.soundboard_uploading {
                "Uploading…"
            } else {
                "Add"
            })
            .size(13),
        )
        .padding([6, 14])
        .style(theme::send_button(can_submit));
        if can_submit {
            add_btn = add_btn.on_press(Message::SubmitSoundboardSound);
        }

        column![
            row![choose_btn, name_input, add_btn]
                .spacing(8)
                .align_y(Alignment::Center),
            text(format!(
                "MP3, WAV, OGG, or FLAC • up to {} seconds • shared with everyone on this server",
                MAX_SOUNDBOARD_DURATION_MS / 1_000
            ))
            .size(11)
            .color(theme::TEXT_MUTED),
        ]
        .spacing(6)
        .into()
    }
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

fn format_duration_ms(ms: u32) -> String {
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
