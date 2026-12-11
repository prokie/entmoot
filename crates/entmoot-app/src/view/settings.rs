//! Settings screen: devices, voice, mic test, stream quality and updates.

use entmoot_audio::{AudioDeviceKind, NoiseSuppressionMode, SoundEffect};
use entmoot_client_core::{PttKey, PttStatus, SavedInputMode, StreamQuality};
use entmoot_proto::wire::VideoStreamKind;
use iced::widget::{
    Row, Space, button, column, container, pick_list, progress_bar, row, slider, text,
};
use iced::{Alignment, Element, Length};

use crate::{DeviceOption, EntmootApp, Message, SettingsPage, theme};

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

    /// Resolution, framerate and bitrate pickers for screen shares or the camera.
    fn view_stream_quality(&self, kind: VideoStreamKind) -> Element<'_, Message> {
        let quality = self.stream_quality(kind);
        let (title, heights, framerates): (&str, &[u32], &[u32]) = match kind {
            VideoStreamKind::VideoStreamScreen => (
                "Screen Share",
                &[720, 1080, 1440, 2160, 0],
                &[15, 30, 60, 120],
            ),
            VideoStreamKind::VideoStreamWebcam => ("Camera", &[720, 1080], &[15, 30, 60]),
        };
        let label = |s: &'static str| text(s).size(12).color(theme::TEXT_MUTED).width(80);

        let mut resolution_row = Row::new()
            .spacing(6)
            .align_y(Alignment::Center)
            .push(label("Resolution"));
        for &height in heights {
            let name = match height {
                0 => "Source".to_string(),
                2160 => "4K".to_string(),
                h => format!("{h}p"),
            };
            resolution_row = resolution_row.push(
                button(text(name).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, quality.max_height == height))
                    .on_press(Message::SetStreamQuality(
                        kind,
                        StreamQuality::recommended(kind, height, quality.fps),
                    )),
            );
        }

        let mut framerate_row = Row::new()
            .spacing(6)
            .align_y(Alignment::Center)
            .push(label("Framerate"));
        for &fps in framerates {
            framerate_row = framerate_row.push(
                button(text(format!("{fps} fps")).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, quality.fps == fps))
                    .on_press(Message::SetStreamQuality(
                        kind,
                        StreamQuality::recommended(kind, quality.max_height, fps),
                    )),
            );
        }

        let step = match kind {
            VideoStreamKind::VideoStreamScreen => 500u32,
            VideoStreamKind::VideoStreamWebcam => 100,
        };
        let bitrate_row = row![
            label("Bitrate"),
            slider(
                StreamQuality::bitrate_range_kbps(kind),
                quality.bitrate_kbps,
                move |kbps| Message::StreamBitrateDragged(kind, kbps),
            )
            .step(step)
            .style(theme::slider_style)
            .on_release(Message::StreamBitrateReleased(kind)),
            text(format!(
                "{:.1} Mbps",
                f64::from(quality.bitrate_kbps) / 1000.0
            ))
            .size(12)
            .color(theme::TEXT_PRIMARY)
            .width(70),
        ]
        .spacing(12)
        .align_y(Alignment::Center);

        column![
            text(title).size(13).color(theme::TEXT_PRIMARY),
            resolution_row,
            framerate_row,
            bitrate_row,
        ]
        .spacing(8)
        .into()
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
                .size(12)
                .color(theme::WARN_AMBER)
                .into()
        })
    }

    /// The settings screen showing `page`.
    pub(super) fn view_settings(&self, page: SettingsPage) -> Element<'_, Message> {
        let all = page == SettingsPage::All;
        let input_opts = self.device_options(AudioDeviceKind::Input);
        let output_opts = self.device_options(AudioDeviceKind::Output);
        let selected_in =
            self.selected_device_option(AudioDeviceKind::Input, self.capture_device_id.as_deref());
        let selected_out = self
            .selected_device_option(AudioDeviceKind::Output, self.playback_device_id.as_deref());

        let mut devices_col = column![
            row![
                text(if all {
                    "Audio & Video Devices"
                } else {
                    "Audio Devices"
                })
                .size(16)
                .color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Refresh Devices").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::RefreshDevicesPressed),
            ]
            .align_y(Alignment::Center),
            text("Input Device (Microphone)")
                .size(12)
                .color(theme::TEXT_MUTED),
            pick_list(input_opts, Some(selected_in), Message::SelectCaptureDevice)
                .width(Length::Fill),
            text("Output Device (Speakers / Headset)")
                .size(12)
                .color(theme::TEXT_MUTED),
            pick_list(
                output_opts,
                Some(selected_out),
                Message::SelectPlaybackDevice
            )
            .width(Length::Fill),
        ]
        .spacing(8);
        if all {
            devices_col = devices_col
                .push(text("Camera (Webcam)").size(12).color(theme::TEXT_MUTED))
                .push(
                    pick_list(
                        self.webcam_options(),
                        Some(self.selected_webcam_option()),
                        Message::SelectWebcamDevice,
                    )
                    .width(Length::Fill),
                );
        }
        let devices_card = container(devices_col)
            .padding(18)
            .width(Length::Fill)
            .style(theme::card_style);

        // Input mode + VAD threshold / PTT controls
        let mode_row = row![
            button(text("Voice Activity (VAD)").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::VoiceActivity,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::VoiceActivity)),
            button(text("Push-to-Talk").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::PushToTalk,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::PushToTalk)),
            button(text("Open Mic").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::OpenMic,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::OpenMic)),
        ]
        .spacing(8);

        let mut gating_col = column![
            text("Input Mode & Push-to-Talk")
                .size(16)
                .color(theme::TEXT_PRIMARY),
            mode_row,
        ]
        .spacing(10);

        match self.input_mode {
            SavedInputMode::VoiceActivity => {
                gating_col = gating_col.push(
                    row![
                        text(format!(
                            "VAD Open Threshold: {:.0} dBFS",
                            self.vad_threshold_dbfs
                        ))
                        .size(12)
                        .color(theme::TEXT_MUTED)
                        .width(210),
                        slider(
                            -65.0_f32..=-10.0_f32,
                            self.vad_threshold_dbfs,
                            Message::SetVadThresholdDbfs,
                        )
                        .step(1.0_f32)
                        .style(theme::slider_style),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                );
            }
            SavedInputMode::PushToTalk => {
                let ptt_status_text = match &self.ptt_status {
                    PttStatus::Inactive => "Binding global Push-to-Talk…".to_string(),
                    PttStatus::Active { binding } => format!("Active ({binding})"),
                    PttStatus::FallbackInApp { reason } => reason.clone(),
                };
                gating_col = gating_col
                    .push(
                        row![
                            text("Preferred PTT Key:").size(12).color(theme::TEXT_MUTED),
                            pick_list(PttKey::ALL, Some(self.ptt_key), Message::SetPttKey),
                            Space::new().width(10),
                            text(if self.ptt_pressed { "PTT HELD" } else { "Idle" })
                                .size(12)
                                .color(if self.ptt_pressed {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                }),
                        ]
                        .spacing(10)
                        .align_y(Alignment::Center),
                    )
                    .push(text(ptt_status_text).size(12).color(theme::TEXT_MUTED));
            }
            SavedInputMode::OpenMic => {
                gating_col = gating_col.push(
                    text("Transmits continuously while unmuted (Opus DTX still compresses pure silence).")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                );
            }
        }

        let gating_card = container(gating_col)
            .padding(18)
            .width(Length::Fill)
            .style(theme::card_style);

        // DSP & Bitrate card
        let mut bitrate_row = Row::new().spacing(6).align_y(Alignment::Center).push(
            text("Opus Bitrate (48 kHz Stereo):")
                .size(12)
                .color(theme::TEXT_MUTED),
        );
        for kbps in [96u32, 128, 192, 256, 320] {
            bitrate_row = bitrate_row.push(
                button(text(format!("{kbps}k")).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, self.bitrate_kbps == kbps))
                    .on_press(Message::SetBitrateKbps(kbps)),
            );
        }

        let mut dsp_col = column![
            text("Voice Processing (DSP)")
                .size(16)
                .color(theme::TEXT_PRIMARY),
            row![
                text("Noise Suppression:").size(12).color(theme::TEXT_MUTED),
                button(text("DeepFilterNet").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.noise_suppression == NoiseSuppressionMode::DeepFilter,
                    ))
                    .on_press(Message::SetNoiseSuppression(
                        NoiseSuppressionMode::DeepFilter
                    )),
                button(text("RNNoise (Light)").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.noise_suppression == NoiseSuppressionMode::Neural,
                    ))
                    .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Neural)),
                button(text("Classic").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.noise_suppression == NoiseSuppressionMode::Classic,
                    ))
                    .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Classic)),
                button(text("Off (Studio)").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.noise_suppression == NoiseSuppressionMode::Off,
                    ))
                    .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Off)),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            row![
                button(text("AEC3 Echo Cancellation").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.echo_cancellation,
                    ))
                    .on_press(Message::ToggleAec),
                button(text("AGC2 Auto Gain").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.auto_gain_control,
                    ))
                    .on_press(Message::ToggleAgc),
                button(text("High-Pass Filter (80 Hz)").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(
                        false,
                        self.dsp_config.high_pass_filter,
                    ))
                    .on_press(Message::ToggleHpf),
            ]
            .spacing(8),
            bitrate_row,
        ]
        .spacing(10);
        if let Some(note) = self.view_bitrate_cap_note() {
            dsp_col = dsp_col.push(note);
        }
        dsp_col = dsp_col.push(
            row![
                button(text("Show Audio Information").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, self.show_audio_info))
                    .on_press(Message::ToggleAudioInfo),
                text(
                    "Packet counts, xruns, AEC ERLE, RTT, uplink loss, throughput and per-track \
                     jitter in the voice stage.",
                )
                .size(12)
                .color(theme::TEXT_MUTED),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );
        let dsp_card = container(dsp_col)
            .padding(18)
            .width(Length::Fill)
            .style(theme::card_style);

        // Local Mic Test loopback card
        let meter_db = if self.mic_test_running {
            self.mic_test_snapshot.dbfs
        } else {
            -120.0
        };
        let meter_norm = ((meter_db + 65.0) / 65.0).clamp(0.0, 1.0);

        let mic_test_card = container(
            column![
                row![
                    column![
                        text("Local Mic Test (Live Opus + DSP Loopback)")
                            .size(16)
                            .color(theme::TEXT_PRIMARY),
                        text("Hear your exact processed voice through the selected mic, DSP chain, gate, and 48 kHz Opus codec.")
                            .size(12)
                            .color(theme::TEXT_MUTED),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    button(
                        text(if self.mic_test_running {
                            "Stop Mic Test"
                        } else {
                            "Start Mic Test"
                        })
                        .size(13),
                    )
                    .padding([8, 14])
                    .style(theme::toggle_button(
                        self.mic_test_running,
                        !self.mic_test_running,
                    ))
                    .on_press(Message::ToggleMicTest),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                progress_bar(0.0..=1.0, meter_norm).girth(10),
                row![
                    text(if self.mic_test_running {
                        format!("Post-DSP level: {meter_db:.1} dBFS")
                    } else {
                        "Press Start Mic Test to preview your microphone".to_string()
                    })
                    .size(12)
                    .color(theme::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    text(if !self.mic_test_running {
                        ""
                    } else if self.mic_test_snapshot.gate_open {
                        "Gate Open (Transmitting)"
                    } else {
                        "Gate Closed"
                    })
                    .size(12)
                    .color(if self.mic_test_snapshot.gate_open {
                        theme::SPEAKING_GREEN
                    } else {
                        theme::TEXT_MUTED
                    }),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style);

        let sounds_card = container(
            column![
                row![
                    column![
                        text("Notification Sounds")
                            .size(16)
                            .color(theme::TEXT_PRIMARY),
                        text("Play audio cues when joining or leaving voice calls, muting, deafening, and sending or receiving messages.")
                            .size(12)
                            .color(theme::TEXT_MUTED),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    button(
                        text(if self.sounds_enabled { "On" } else { "Off" }).size(12),
                    )
                    .padding([5, 12])
                    .style(theme::toggle_button(false, self.sounds_enabled))
                    .on_press(Message::ToggleSoundsEnabled),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                row![
                    text("Volume").size(12).color(theme::TEXT_MUTED).width(60),
                    slider(
                        0.0_f32..=1.0_f32,
                        self.sound_volume,
                        Message::SoundVolumeDragged,
                    )
                    .step(0.05_f32)
                    .style(theme::slider_style)
                    .on_release(Message::SoundVolumeReleased),
                    text(format!("{:.0}%", self.sound_volume * 100.0))
                        .size(12)
                        .color(theme::TEXT_PRIMARY)
                        .width(42),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                row![
                    text("Preview:").size(12).color(theme::TEXT_MUTED),
                    button(text("Voice Join").size(12))
                        .padding([4, 9])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::PreviewSound(SoundEffect::VoiceJoin)),
                    button(text("Voice Leave").size(12))
                        .padding([4, 9])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::PreviewSound(SoundEffect::VoiceLeave)),
                    button(text("Message").size(12))
                        .padding([4, 9])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::PreviewSound(SoundEffect::MessageReceived)),
                    button(text("Sent").size(12))
                        .padding([4, 9])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::PreviewSound(SoundEffect::MessageSent)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style);

        let mut col = column![
            row![
                text(if all { "Settings" } else { "Audio Settings" })
                    .size(22)
                    .color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Done").size(13))
                    .padding([6, 14])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::ToggleSettings(page)),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(14)
        .max_width(760);
        if all {
            col = col.push(self.view_profile_card());
        }
        col = col
            .push(devices_card)
            .push(gating_card)
            .push(dsp_card)
            .push(mic_test_card)
            .push(sounds_card);
        if all {
            col = col
                .push(self.view_streaming_card())
                .push(self.view_update_settings());
        }
        col.into()
    }

    fn view_profile_card(&self) -> Element<'_, Message> {
        container(
            column![
                text("Profile").size(16).color(theme::TEXT_PRIMARY),
                self.view_avatar_picker(),
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style)
        .into()
    }

    fn view_streaming_card(&self) -> Element<'_, Message> {
        container(
            column![
                text("Streaming").size(16).color(theme::TEXT_PRIMARY),
                self.view_stream_quality(VideoStreamKind::VideoStreamScreen),
                self.view_stream_quality(VideoStreamKind::VideoStreamWebcam),
                text(
                    "Picking a resolution or framerate also sets a matching bitrate. A bitrate \
                     change reaches a live stream at once; resolution and framerate apply the \
                     next time it starts.",
                )
                .size(12)
                .color(theme::TEXT_MUTED),
                row![
                    button(text("Show Stream Information").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(false, self.show_stream_info))
                        .on_press(Message::ToggleStreamInfo),
                    text(
                        "A format badge on each video, such as 1440p60 • AV1. Hover it for \
                         the encoder, frame rates, bitrate and timings.",
                    )
                    .size(12)
                    .color(theme::TEXT_MUTED),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            ]
            .spacing(14),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style)
        .into()
    }
}
