//! Settings screen: one page at a time (profile, audio, video, notifications, updates), picked
//! from the list the sidebar shows while the settings are open.
//!
//! Every page is built from the same rows, so the pages read alike: a label column on the left,
//! segmented controls for mutually exclusive choices, switches for independent on/off settings,
//! sliders with their value right-aligned at a fixed width, and solid green kept for a page's
//! main action. The server's settings (see `server_settings`) share the page list, header,
//! cards and rows.

use entmoot_client_core::{
    AudioDeviceKind, NoiseSuppressionMode, PttKey, PttStatus, SavedInputMode, SoundEffect,
    StreamQuality,
};
use entmoot_proto::MAX_DISPLAY_NAME_CHARS;
use entmoot_proto::wire::VideoStreamKind;
use iced::widget::{
    Column, Row, Space, button, column, container, pick_list, progress_bar, row, slider, stack,
    text, text_input, toggler,
};
use iced::{Alignment, Color, Element, Length};

use super::icons::{self, Icon};
use super::{CHANNEL_LIST_SPACING, divider};
use crate::{DeviceOption, EntmootApp, Message, SettingsPage, theme};

/// Width of the label column at the left of a setting's row.
const LABEL_WIDTH: f32 = 140.0;
/// Width of the value right of a slider, such as `-40 dBFS`: fixed, so the slider keeps its
/// length while the value changes.
const VALUE_WIDTH: f32 = 72.0;
/// Text size of labels, values and controls in the cards.
pub(super) const BODY_SIZE: f32 = 13.0;
/// Text size of the descriptions under settings.
pub(super) const NOTE_SIZE: f32 = 12.0;
/// Widest a settings page grows.
const PAGE_MAX_WIDTH: f32 = 760.0;
/// Range of the voice activity threshold slider, in dBFS. The level meter behind the slider
/// uses the same scale, so the slider's handle marks the threshold on the meter.
const VAD_RANGE_DBFS: (f32, f32) = (-65.0, -10.0);
/// Height of the voice activity threshold slider and of the level meter behind it.
const THRESHOLD_HEIGHT: f32 = 22.0;
/// Resolutions offered for screen shares, as the stream's maximum height (`0` keeps the
/// source's own).
pub(super) const SCREEN_HEIGHTS: [u32; 5] = [720, 1080, 1440, 2160, 0];
/// Framerates offered for screen shares.
pub(super) const SCREEN_FRAMERATES: [u32; 4] = [15, 30, 60, 120];

/// The name of a stream resolution given as its maximum `height`: `1080p`, `4K`, or `Source`
/// for `0`.
pub(super) fn resolution_label(height: u32) -> String {
    match height {
        0 => "Source".to_string(),
        2160 => "4K".to_string(),
        h => format!("{h}p"),
    }
}

/// The name of `page`, in the sidebar and above the page.
fn page_title(page: SettingsPage) -> &'static str {
    match page {
        SettingsPage::Profile => "Profile",
        SettingsPage::Audio => "Audio & Voice",
        SettingsPage::Video => "Video & Streaming",
        SettingsPage::Notifications => "Notifications",
        SettingsPage::Updates => "Updates",
    }
}

/// The line under `page`'s title.
fn page_description(page: SettingsPage) -> &'static str {
    match page {
        SettingsPage::Profile => "How you appear on every server you join.",
        SettingsPage::Audio => {
            "Your devices, when your mic transmits, and how your voice is processed."
        }
        SettingsPage::Video => {
            "Picking a resolution or framerate also sets a matching bitrate. A bitrate change \
             reaches a live stream at once; resolution and framerate apply the next time it \
             starts."
        }
        SettingsPage::Notifications => "Sounds for calls, mutes and messages.",
        SettingsPage::Updates => "The version you are running, and new releases.",
    }
}

/// The icon beside `page`'s name in the sidebar.
fn page_icon(page: SettingsPage) -> Icon {
    match page {
        SettingsPage::Profile => Icon::User,
        SettingsPage::Audio => Icon::AudioLines,
        SettingsPage::Video => Icon::Video,
        SettingsPage::Notifications => Icon::Bell,
        SettingsPage::Updates => Icon::RefreshCw,
    }
}

/// The settings pages, listed in the sidebar while the settings are open, with `current`
/// highlighted.
pub(super) fn view_settings_nav<'a>(current: SettingsPage) -> Element<'a, Message> {
    Column::with_children(SettingsPage::ALL.into_iter().map(|page| {
        nav_item(
            page_icon(page),
            page_title(page),
            page == current,
            Message::ShowSettingsPage(page),
        )
    }))
    .spacing(CHANNEL_LIST_SPACING)
    .into()
}

/// A page in the sidebar's list of settings pages: its `icon` and `label`, highlighted while
/// `active`.
pub(super) fn nav_item<'a>(
    icon: Icon,
    label: &'a str,
    active: bool,
    on_press: Message,
) -> Element<'a, Message> {
    let color = if active {
        theme::TEXT_PRIMARY
    } else {
        theme::ICON
    };
    button(
        row![icons::icon(icon, 16.0, color), text(label).size(14)]
            .spacing(10)
            .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::channel_button(active))
    .on_press(on_press)
    .into()
}

/// The top of a settings page: its `title` and `description`, with Esc and Done (sending
/// `on_done`) at the top right. Top-aligned, so Done stays put however many lines the
/// description takes.
pub(super) fn page_header<'a>(
    title: &'a str,
    description: impl text::IntoFragment<'a>,
    on_done: Message,
) -> Element<'a, Message> {
    row![
        column![
            text(title).size(22).color(theme::TEXT_PRIMARY),
            text(description).size(13).color(theme::TEXT_MUTED),
        ]
        .spacing(4)
        .width(Length::Fill),
        row![
            container(text("Esc").size(11))
                .padding([1, 6])
                .style(theme::keycap_style),
            button(text("Done").size(13))
                .padding([6, 16])
                .style(theme::done_button)
                .on_press(on_done),
        ]
        .spacing(10)
        .align_y(Alignment::Center),
    ]
    .spacing(10)
    .align_y(Alignment::Start)
    .into()
}

/// A settings page: `header`, then `cards` stacked under it.
pub(super) fn settings_page<'a>(
    header: Element<'a, Message>,
    cards: impl IntoIterator<Item = Element<'a, Message>>,
) -> Element<'a, Message> {
    Column::with_children(std::iter::once(header).chain(cards))
        .spacing(14)
        .max_width(PAGE_MAX_WIDTH)
        .into()
}

/// A card holding a group of settings under `title`.
pub(super) fn card<'a>(title: &'a str, body: Column<'a, Message>) -> Element<'a, Message> {
    card_with_header(text(title).size(16).color(theme::TEXT_PRIMARY).into(), body)
}

/// A card holding a group of settings under `header`.
pub(super) fn card_with_header<'a>(
    header: Element<'a, Message>,
    body: Column<'a, Message>,
) -> Element<'a, Message> {
    container(column![header, body.spacing(12)].spacing(14))
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style)
        .into()
}

/// A card's header: its `title` and a `note` under it, then `trailing` (such as a button or a
/// switch) at the right.
pub(super) fn header_with<'a>(
    title: &'a str,
    note: impl text::IntoFragment<'a>,
    trailing: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    row![
        column![
            text(title).size(16).color(theme::TEXT_PRIMARY),
            text(note).size(NOTE_SIZE).color(theme::TEXT_MUTED),
        ]
        .spacing(2)
        .width(Length::Fill),
        trailing.into(),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// The label of a setting's row, in the label column.
fn row_label<'a>(label: &'a str) -> Element<'a, Message> {
    text(label)
        .size(BODY_SIZE)
        .color(theme::TEXT_MUTED)
        .width(LABEL_WIDTH)
        .into()
}

/// A setting's row: `label` in the label column, then `control`.
pub(super) fn setting_row<'a>(
    label: &'a str,
    control: impl Into<Element<'a, Message>>,
) -> Element<'a, Message> {
    row![row_label(label), control.into()]
        .spacing(12)
        .align_y(Alignment::Center)
        .into()
}

/// `content` under the controls of the rows above it, past the label column.
fn indented<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    row![Space::new().width(LABEL_WIDTH), content.into()]
        .spacing(12)
        .into()
}

/// A muted description, past the label column.
pub(super) fn indented_note<'a>(note: impl text::IntoFragment<'a>) -> Element<'a, Message> {
    indented(text(note).size(NOTE_SIZE).color(theme::TEXT_MUTED))
}

/// A slider's row: `label`, then `slider`, then `value` right-aligned at a fixed width.
fn slider_row<'a>(
    label: &'a str,
    slider: impl Into<Element<'a, Message>>,
    value: String,
) -> Element<'a, Message> {
    row![
        row_label(label),
        container(slider).width(Length::Fill),
        text(value)
            .size(BODY_SIZE)
            .color(theme::TEXT_PRIMARY)
            .width(VALUE_WIDTH)
            .align_x(Alignment::End),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// A segmented control: one bar of mutually exclusive `options`, `selected` raised out of it.
pub(super) fn segmented<'a, T: Copy + PartialEq>(
    options: impl IntoIterator<Item = (T, String)>,
    selected: T,
    on_select: impl Fn(T) -> Message,
) -> Element<'a, Message> {
    let mut bar = Row::new().spacing(2);
    for (value, label) in options {
        bar = bar.push(
            button(text(label).size(BODY_SIZE))
                .padding([4, 12])
                .style(theme::segment_button(value == selected))
                .on_press(on_select(value)),
        );
    }
    container(bar)
        .padding(2)
        .style(theme::segmented_bar_style)
        .into()
}

/// An on/off switch that sends `message` when flipped.
fn switch<'a>(on: bool, message: Message) -> Element<'a, Message> {
    toggler(on)
        .on_toggle(move |_| message.clone())
        .size(18)
        .style(theme::toggler_style)
        .into()
}

/// A switch with `label` beside it, for a list of switches in a row's control column.
pub(super) fn switch_row<'a>(label: &'a str, on: bool, message: Message) -> Element<'a, Message> {
    row![
        switch(on, message),
        text(label).size(BODY_SIZE).color(theme::TEXT_PRIMARY),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// A setting across the whole card: `label` and `note` on the left, its switch at the card's
/// right edge, where a card's master switch also sits.
pub(super) fn switch_setting<'a>(
    label: &'a str,
    note: &'a str,
    on: bool,
    message: Message,
) -> Element<'a, Message> {
    row![
        column![
            text(label).size(BODY_SIZE).color(theme::TEXT_PRIMARY),
            text(note).size(NOTE_SIZE).color(theme::TEXT_MUTED),
        ]
        .spacing(2)
        .width(Length::Fill),
        switch(on, message),
    ]
    .spacing(12)
    .align_y(Alignment::Center)
    .into()
}

/// A secondary button, such as Refresh Devices.
pub(super) fn secondary_button<'a>(label: &'a str, message: Message) -> Element<'a, Message> {
    button(text(label).size(12))
        .padding([5, 10])
        .style(theme::toggle_button(false, false))
        .on_press(message)
        .into()
}

/// A button that plays a notification sound once.
fn sound_preview<'a>(label: &'a str, sound: SoundEffect) -> Element<'a, Message> {
    button(
        row![
            icons::icon(Icon::Play, 11.0, theme::ICON),
            text(label).size(12),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding([4, 10])
    .style(theme::chip_button(false))
    .on_press(Message::PreviewSound(sound))
    .into()
}

impl EntmootApp {
    fn device_options(&self, kind: AudioDeviceKind) -> Vec<DeviceOption> {
        let mut opts = vec![DeviceOption::system_default()];
        for dev in &self.audio_devices {
            if dev.kind == kind {
                opts.push(DeviceOption {
                    id: Some(dev.id.clone()),
                    label: dev.name.clone(),
                });
            }
        }
        opts
    }

    fn selected_device_option(
        &self,
        kind: AudioDeviceKind,
        current_id: Option<&str>,
    ) -> DeviceOption {
        let Some(id) = current_id else {
            return DeviceOption::system_default();
        };
        self.audio_devices
            .iter()
            .find(|d| d.kind == kind && d.id == id)
            .map(|d| DeviceOption {
                id: Some(d.id.clone()),
                label: d.name.clone(),
            })
            .unwrap_or_else(|| DeviceOption {
                id: Some(id.to_string()),
                label: format!("{id} (disconnected)"),
            })
    }

    fn webcam_options(&self) -> Vec<DeviceOption> {
        let mut opts = vec![DeviceOption::system_default()];
        for dev in &self.webcam_devices {
            opts.push(DeviceOption {
                id: Some(dev.id.clone()),
                label: dev.name.clone(),
            });
        }
        opts
    }

    fn selected_webcam_option(&self) -> DeviceOption {
        let Some(id) = self.webcam_device_id.as_deref() else {
            return DeviceOption::system_default();
        };
        self.webcam_devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| DeviceOption {
                id: Some(d.id.clone()),
                label: d.name.clone(),
            })
            .unwrap_or_else(|| DeviceOption {
                id: Some(id.to_string()),
                label: format!("{id} (disconnected)"),
            })
    }

    /// Our mic's level after voice processing, in dBFS, and whether the gate is open: from the
    /// mic test while it runs, else from the voice channel we are in. `None` when neither
    /// reads the mic.
    fn live_input_level(&self) -> Option<(f32, bool)> {
        if self.mic_test_running {
            return Some((
                self.mic_test_snapshot.dbfs,
                self.mic_test_snapshot.gate_open,
            ));
        }
        let in_voice = self
            .voice_server()
            .is_some_and(|conn| conn.active_voice_channel.is_some());
        (in_voice && !self.self_muted).then(|| {
            let rms = self.telemetry.local_mic_rms.max(1e-6);
            (20.0 * rms.log10(), self.telemetry.local_speaking)
        })
    }

    /// Resolution, framerate and bitrate rows for screen shares or the camera.
    fn stream_quality_rows(&self, kind: VideoStreamKind) -> [Element<'_, Message>; 3] {
        let quality = self.stream_quality(kind);
        let (heights, framerates, step): (&[u32], &[u32], u32) = match kind {
            VideoStreamKind::VideoStreamScreen => (&SCREEN_HEIGHTS, &SCREEN_FRAMERATES, 500),
            VideoStreamKind::VideoStreamWebcam => (&[720, 1080], &[15, 30, 60], 100),
        };

        let resolutions = heights
            .iter()
            .map(|&height| (height, resolution_label(height)));
        let framerates = framerates.iter().map(|&fps| (fps, format!("{fps} fps")));

        [
            setting_row(
                "Resolution",
                segmented(resolutions, quality.max_height, move |height| {
                    Message::SetStreamQuality(
                        kind,
                        StreamQuality::recommended(kind, height, quality.fps),
                    )
                }),
            ),
            setting_row(
                "Framerate",
                segmented(framerates, quality.fps, move |fps| {
                    Message::SetStreamQuality(
                        kind,
                        StreamQuality::recommended(kind, quality.max_height, fps),
                    )
                }),
            ),
            slider_row(
                "Bitrate",
                slider(
                    StreamQuality::bitrate_range_kbps(kind),
                    quality.bitrate_kbps,
                    move |kbps| Message::StreamBitrateDragged(kind, kbps),
                )
                .step(step)
                .style(theme::slider_style)
                .on_release(Message::StreamBitrateReleased(kind)),
                format!("{:.1} Mbps", f64::from(quality.bitrate_kbps) / 1000.0),
            ),
        ]
    }

    /// Says when the joined voice channel's cap lowers the bitrate picked above.
    pub(crate) fn view_bitrate_cap_note(&self) -> Option<Element<'_, Message>> {
        let capped_channel = self.voice_server().and_then(|conn| {
            let channel_id = conn.active_voice_channel.as_deref()?;
            let channel = conn.channels.iter().find(|c| c.id == channel_id)?;
            (conn.voice_bitrate_kbps < self.bitrate_kbps)
                .then_some((channel.name.as_str(), conn.voice_bitrate_kbps))
        });
        capped_channel.map(|(name, kbps)| {
            text(format!("{name} caps voice at {kbps} kbps."))
                .size(NOTE_SIZE)
                .color(theme::WARN_AMBER)
                .into()
        })
    }

    /// The settings screen showing `page`.
    pub(super) fn view_settings(&self, page: SettingsPage) -> Element<'_, Message> {
        let header = page_header(
            page_title(page),
            page_description(page),
            Message::CloseSettings,
        );
        let cards = match page {
            SettingsPage::Profile => vec![self.view_display_name_card(), self.view_avatar_card()],
            SettingsPage::Audio => vec![
                self.view_audio_devices_card(),
                self.view_mic_test_card(),
                self.view_input_mode_card(),
                self.view_voice_processing_card(),
                self.view_soundboard_audio_card(),
            ],
            SettingsPage::Video => vec![
                self.view_camera_card(),
                card(
                    "Screen Share",
                    Column::with_children(
                        self.stream_quality_rows(VideoStreamKind::VideoStreamScreen),
                    ),
                ),
                card(
                    "Video Stage",
                    column![switch_setting(
                        "Show Stream Information",
                        "A format badge on each video, such as 1440p60 • AV1. Hover it for the \
                         encoder, frame rates, bitrate and timings.",
                        self.show_stream_info,
                        Message::ToggleStreamInfo,
                    )],
                ),
            ],
            SettingsPage::Notifications => vec![self.view_sounds_card()],
            SettingsPage::Updates => vec![self.view_update_settings()],
        };
        settings_page(header, cards)
    }

    /// Our display name, with Save enabled once the typed name is valid and new.
    fn view_display_name_card(&self) -> Element<'_, Message> {
        let input = text_input("Your display name", &self.display_name_input)
            .on_input(Message::DisplayNameChanged)
            .on_submit(Message::SaveDisplayName)
            .size(BODY_SIZE)
            .padding([6, 10])
            .width(Length::Fill);
        let save = if self.display_name_savable() {
            button(text("Save").size(12))
                .padding([5, 14])
                .style(theme::primary_button(false))
                .on_press(Message::SaveDisplayName)
        } else {
            button(text("Save").size(12))
                .padding([5, 14])
                .style(theme::toggle_button(false, false))
        };
        card(
            "Display Name",
            column![
                row![input, save].spacing(8).align_y(Alignment::Center),
                text(format!("1 to {MAX_DISPLAY_NAME_CHARS} characters."))
                    .size(NOTE_SIZE)
                    .color(theme::TEXT_MUTED),
            ],
        )
    }

    fn view_avatar_card(&self) -> Element<'_, Message> {
        // The page's description already says where the avatar is shown.
        card(
            "Avatar",
            column![self.view_avatar_picker("The middle square of the image is used.")],
        )
    }

    fn view_audio_devices_card(&self) -> Element<'_, Message> {
        let input =
            pick_list(
                self.device_options(AudioDeviceKind::Input),
                Some(self.selected_device_option(
                    AudioDeviceKind::Input,
                    self.capture_device_id.as_deref(),
                )),
                Message::SelectCaptureDevice,
            )
            .text_size(BODY_SIZE)
            .padding([6, 10])
            .width(Length::Fill);
        let output = pick_list(
            self.device_options(AudioDeviceKind::Output),
            Some(self.selected_device_option(
                AudioDeviceKind::Output,
                self.playback_device_id.as_deref(),
            )),
            Message::SelectPlaybackDevice,
        )
        .text_size(BODY_SIZE)
        .padding([6, 10])
        .width(Length::Fill);

        card_with_header(
            row![
                text("Devices").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                secondary_button("Refresh Devices", Message::RefreshDevicesPressed),
            ]
            .align_y(Alignment::Center)
            .into(),
            column![
                setting_row("Microphone", input),
                setting_row("Speakers / Headset", output),
            ],
        )
    }

    /// The mic test: its start button, and the level and gate state while it runs.
    fn view_mic_test_card(&self) -> Element<'_, Message> {
        let running = self.mic_test_running;
        let snapshot = self.mic_test_snapshot;
        let meter_db = if running { snapshot.dbfs } else { -120.0 };
        let meter_norm = ((meter_db + 65.0) / 65.0).clamp(0.0, 1.0);

        let start_stop = button(
            row![
                icons::icon(
                    if running { Icon::X } else { Icon::Play },
                    13.0,
                    theme::TEXT_PRIMARY,
                ),
                text(if running {
                    "Stop Mic Test"
                } else {
                    "Start Mic Test"
                })
                .size(13),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([7, 14])
        .style(theme::primary_button(running))
        .on_press(Message::ToggleMicTest);

        card_with_header(
            header_with(
                "Mic Test",
                "Hear yourself through your mic, voice processing, gate and the Opus codec, \
                 exactly as others will.",
                start_stop,
            ),
            column![
                progress_bar(0.0..=1.0, meter_norm)
                    .girth(8)
                    .style(theme::level_meter_style(gate_color(snapshot.gate_open))),
                row![
                    text(if running {
                        format!("Level after processing: {meter_db:.1} dBFS")
                    } else {
                        "Start the test to hear and measure your microphone.".to_string()
                    })
                    .size(NOTE_SIZE)
                    .color(theme::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    text(if !running {
                        ""
                    } else if snapshot.gate_open {
                        "Gate Open (Transmitting)"
                    } else {
                        "Gate Closed"
                    })
                    .size(NOTE_SIZE)
                    .color(if snapshot.gate_open {
                        theme::SPEAKING_GREEN
                    } else {
                        theme::TEXT_MUTED
                    }),
                ]
                .align_y(Alignment::Center),
            ],
        )
    }

    /// Input mode, with the voice activity threshold drawn over our live level, or the
    /// Push-to-Talk key.
    fn view_input_mode_card(&self) -> Element<'_, Message> {
        let modes = [
            (SavedInputMode::VoiceActivity, "Voice Activity".to_string()),
            (SavedInputMode::PushToTalk, "Push-to-Talk".to_string()),
            (SavedInputMode::OpenMic, "Open Mic".to_string()),
        ];
        let mut body = column![setting_row(
            "Mode",
            segmented(modes, self.input_mode, Message::SetInputMode),
        )];

        match self.input_mode {
            SavedInputMode::VoiceActivity => {
                let level = self.live_input_level();
                let (min, max) = VAD_RANGE_DBFS;
                let level_norm = level.map_or(0.0, |(dbfs, _)| {
                    ((dbfs - min) / (max - min)).clamp(0.0, 1.0)
                });
                // The meter fills the slider's height, under its bar-shaped handle.
                let threshold = stack![
                    container(progress_bar(0.0..=1.0, level_norm).girth(10).style(
                        theme::level_meter_style(gate_color(level.is_some_and(|(_, open)| open),))
                    ),)
                    .center_y(THRESHOLD_HEIGHT),
                    slider(
                        min..=max,
                        self.vad_threshold_dbfs,
                        Message::SetVadThresholdDbfs
                    )
                    .step(1.0_f32)
                    .height(THRESHOLD_HEIGHT)
                    .style(theme::threshold_slider_style),
                ];
                body = body
                    .push(slider_row(
                        "Open Threshold",
                        threshold,
                        format!("{:.0} dBFS", self.vad_threshold_dbfs),
                    ))
                    .push(indented_note(if level.is_some() {
                        "Speak normally: your voice should pass the marker, and background noise \
                         stay left of it."
                    } else {
                        "Start the mic test above, or join a voice channel, to see your live \
                         level behind the slider."
                    }));
            }
            SavedInputMode::PushToTalk => {
                let ptt_status = match &self.ptt_status {
                    PttStatus::Inactive => "Binding global Push-to-Talk…".to_string(),
                    PttStatus::Active { binding } => format!("Active ({binding})"),
                    PttStatus::FallbackInApp { reason } => reason.clone(),
                };
                body = body
                    .push(setting_row(
                        "Key",
                        row![
                            pick_list(PttKey::ALL, Some(self.ptt_key), Message::SetPttKey)
                                .text_size(BODY_SIZE)
                                .padding([6, 10]),
                            text(if self.ptt_pressed { "PTT HELD" } else { "Idle" })
                                .size(NOTE_SIZE)
                                .color(if self.ptt_pressed {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                }),
                        ]
                        .spacing(12)
                        .align_y(Alignment::Center),
                    ))
                    .push(indented_note(ptt_status));
            }
            SavedInputMode::OpenMic => {
                body = body.push(indented_note(
                    "Transmits continuously while unmuted (Opus DTX still compresses pure \
                     silence).",
                ));
            }
        }

        card("Input Mode", body)
    }

    /// Noise suppression, the other voice filters, the voice bitrate and the audio
    /// information switch.
    fn view_voice_processing_card(&self) -> Element<'_, Message> {
        let dsp = &self.dsp_config;
        let suppression = [
            (NoiseSuppressionMode::Neural, "RNNoise (Light)".to_string()),
            (NoiseSuppressionMode::Classic, "Classic".to_string()),
            (NoiseSuppressionMode::Off, "Off (Studio)".to_string()),
        ];
        let bitrates = [96u32, 128, 192, 256, 320].map(|kbps| (kbps, format!("{kbps}k")));

        let mut body = column![
            setting_row(
                "Noise Suppression",
                segmented(
                    suppression,
                    dsp.noise_suppression,
                    Message::SetNoiseSuppression,
                ),
            ),
            row![
                // Nudged down to line up with the first switch's label.
                container(row_label("Filters")).padding([1, 0]),
                column![
                    switch_row(
                        "Echo Cancellation (AEC3)",
                        dsp.echo_cancellation,
                        Message::ToggleAec,
                    ),
                    switch_row(
                        "Auto Gain Control (AGC2)",
                        dsp.auto_gain_control,
                        Message::ToggleAgc,
                    ),
                    switch_row(
                        "High-Pass Filter (80 Hz)",
                        dsp.high_pass_filter,
                        Message::ToggleHpf,
                    ),
                ]
                .spacing(10),
            ]
            .spacing(12),
            setting_row(
                "Opus Bitrate",
                row![
                    segmented(bitrates, self.bitrate_kbps, Message::SetBitrateKbps),
                    text("48 kHz stereo")
                        .size(NOTE_SIZE)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            ),
        ];
        if let Some(note) = self.view_bitrate_cap_note() {
            body = body.push(indented(note));
        }
        body = body.push(divider()).push(switch_setting(
            "Show Audio Information",
            "Packet counts, xruns, AEC ERLE, RTT, uplink and downlink loss, throughput, and \
             per-track codec, bitrate and jitter in the voice stage.",
            self.show_audio_info,
            Message::ToggleAudioInfo,
        ));

        card("Voice Processing", body)
    }

    fn view_soundboard_audio_card(&self) -> Element<'_, Message> {
        card_with_header(
            header_with(
                "Soundboard",
                "Adjust local volume or mute server soundboard clips without muting voice calls.",
                switch(!self.soundboard_muted, Message::ToggleSoundboardMuted),
            ),
            column![slider_row(
                "Volume",
                slider(
                    0.0_f32..=1.0_f32,
                    self.soundboard_volume,
                    Message::SoundboardVolumeDragged,
                )
                .step(0.05_f32)
                .style(theme::slider_style)
                .on_release(Message::SoundboardVolumeReleased),
                format!("{:.0}%", self.soundboard_volume * 100.0),
            )],
        )
    }

    /// The camera, next to the quality it streams at.
    fn view_camera_card(&self) -> Element<'_, Message> {
        let device = pick_list(
            self.webcam_options(),
            Some(self.selected_webcam_option()),
            Message::SelectWebcamDevice,
        )
        .text_size(BODY_SIZE)
        .padding([6, 10])
        .width(Length::Fill);

        card_with_header(
            row![
                text("Camera").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                secondary_button("Refresh Devices", Message::RefreshDevicesPressed),
            ]
            .align_y(Alignment::Center)
            .into(),
            Column::with_children(
                std::iter::once(setting_row("Device", device))
                    .chain(self.stream_quality_rows(VideoStreamKind::VideoStreamWebcam)),
            ),
        )
    }

    fn view_sounds_card(&self) -> Element<'_, Message> {
        card_with_header(
            header_with(
                "Notification Sounds",
                "Play audio cues when joining or leaving voice calls, muting, deafening, and \
                 sending or receiving messages.",
                switch(self.sounds_enabled, Message::ToggleSoundsEnabled),
            ),
            column![
                slider_row(
                    "Volume",
                    slider(
                        0.0_f32..=1.0_f32,
                        self.sound_volume,
                        Message::SoundVolumeDragged,
                    )
                    .step(0.05_f32)
                    .style(theme::slider_style)
                    .on_release(Message::SoundVolumeReleased),
                    format!("{:.0}%", self.sound_volume * 100.0),
                ),
                setting_row(
                    "Preview",
                    row![
                        sound_preview("Voice Join", SoundEffect::VoiceJoin),
                        sound_preview("Voice Leave", SoundEffect::VoiceLeave),
                        sound_preview("Message", SoundEffect::MessageReceived),
                        sound_preview("Mention", SoundEffect::Mention),
                        sound_preview("Sent", SoundEffect::MessageSent),
                    ]
                    .spacing(8),
                ),
            ],
        )
    }
}

/// The color of a live level meter: green while the gate is open (we transmit), else slate.
fn gate_color(open: bool) -> Color {
    if open {
        Color {
            a: 0.85,
            ..theme::SPEAKING_GREEN
        }
    } else {
        Color::from_rgb(0.50, 0.56, 0.67)
    }
}
