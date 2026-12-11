//! Voice, audio settings, Push-to-Talk, Share Screen dialog, webcam, popout, and fullscreen
//! update handlers.

use entmoot_audio::SoundEffect;
use entmoot_client_core::{ClientCommand, PttKey, WebcamShareConfig};
use iced::keyboard::{self, Key, Location};
use iced::{Task, window};

use crate::message::{ActiveStage, Message};
use crate::share_dialog::{ShareDialog, ShareDialogMsg};
use crate::state::{EntmootApp, FullscreenState, LocalVideoState};

impl EntmootApp {
    pub(super) fn handle_join_voice_channel(&mut self, channel_id: String) {
        self.error_banner = None;
        self.show_join_panel = false;
        self.settings_page = None;
        let already_in_channel = self
            .connected
            .as_ref()
            .and_then(|c| c.active_voice_channel.as_deref())
            == Some(channel_id.as_str());
        if already_in_channel {
            if let Some(conn) = self.connected.as_mut() {
                conn.active_stage = ActiveStage::VoiceStage;
            }
        } else {
            self.send_cmd(ClientCommand::JoinVoice { channel_id });
        }
    }

    pub(super) fn handle_open_share_dialog(&mut self, new_source: bool) {
        let opened = self.connected.as_mut().is_some_and(|conn| {
            let can_open = conn.active_voice_channel.is_some()
                && matches!(conn.screen_share, LocalVideoState::Idle);
            if can_open {
                conn.share_dialog = Some(ShareDialog::open(
                    &self.capture_targets,
                    &self.app_audio_sources,
                    new_source,
                ));
            }
            can_open
        });
        if opened {
            self.capture_thumbnails.clear();
            self.send_cmd(ClientCommand::RefreshShareSources);
        }
    }

    pub(super) fn handle_share_dialog(&mut self, msg: ShareDialogMsg) {
        match msg {
            ShareDialogMsg::Refresh => {
                self.send_cmd(ClientCommand::RefreshShareSources);
            }
            ShareDialogMsg::Close => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.share_dialog = None;
                }
                self.capture_thumbnails.clear();
            }
            ShareDialogMsg::Tab(tab) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.set_tab(tab, &self.capture_targets, &self.app_audio_sources);
                }
            }
            ShareDialogMsg::SelectTarget(id) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.select_target(id, &self.capture_targets, &self.app_audio_sources);
                }
            }
            ShareDialogMsg::SelectAudio(opt) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.select_audio(opt.id);
                }
            }
            ShareDialogMsg::ToggleCursor => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.include_cursor = !dialog.include_cursor;
                }
            }
            ShareDialogMsg::ToggleChooseNewSource => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.choose_new_source = !dialog.choose_new_source;
                }
            }
            ShareDialogMsg::Start => {
                let config = self.connected.as_mut().and_then(|conn| {
                    let ready = conn.active_voice_channel.is_some()
                        && matches!(conn.screen_share, LocalVideoState::Idle)
                        && conn
                            .share_dialog
                            .as_ref()
                            .is_some_and(|d| d.can_start(&self.capture_targets));
                    if !ready {
                        return None;
                    }
                    let dialog = conn.share_dialog.take()?;
                    conn.screen_share = LocalVideoState::Starting;
                    Some(dialog.build_config(self.screen_quality))
                });
                if let Some(cfg) = config {
                    self.capture_thumbnails.clear();
                    self.send_cmd(ClientCommand::StartScreenShare(cfg));
                }
            }
        }
    }

    pub(super) fn handle_start_webcam(&mut self) {
        let start = self.voice_server_mut().is_some_and(|conn| {
            let idle =
                conn.active_voice_channel.is_some() && matches!(conn.webcam, LocalVideoState::Idle);
            if idle {
                conn.webcam = LocalVideoState::Starting;
            }
            idle
        });
        if start {
            self.send_cmd(ClientCommand::StartWebcam(WebcamShareConfig {
                device_id: self.webcam_device_id.clone(),
                ..WebcamShareConfig::with_quality(self.webcam_quality)
            }));
        }
    }

    pub(super) fn handle_toggle_popout_on_top(&mut self) -> Task<Message> {
        if let Some(id) = self.popout_window {
            self.popout_on_top = !self.popout_on_top;
            let level = if self.popout_on_top {
                window::Level::AlwaysOnTop
            } else {
                window::Level::Normal
            };
            return window::set_level(id, level);
        }
        Task::none()
    }

    pub(super) fn handle_toggle_stream_fullscreen(&mut self, track_id: u32) -> Task<Message> {
        if self.fullscreen.is_some_and(|fs| fs.track_id == track_id) {
            return self.exit_stream_fullscreen();
        }
        if self.find_video_slot(track_id).is_some() {
            let target_window = self.popout_window.unwrap_or(self.main_window);
            tracing::debug!(track_id, "stream entered fullscreen");
            let prev = self.fullscreen.replace(FullscreenState {
                track_id,
                window: target_window,
            });
            match prev {
                Some(old) if old.window == target_window => {}
                Some(old) => {
                    return Task::batch([
                        window::set_mode(old.window, window::Mode::Windowed),
                        window::set_mode(target_window, window::Mode::Fullscreen),
                    ]);
                }
                None => {
                    return window::set_mode(target_window, window::Mode::Fullscreen);
                }
            }
        }
        Task::none()
    }

    pub(super) fn handle_toggle_self_mute(&mut self) {
        self.self_muted = !self.self_muted;
        if !self.self_muted && self.self_deafened {
            self.self_deafened = false;
            self.send_cmd(ClientCommand::SetSelfDeafened(false));
        }
        self.send_cmd(ClientCommand::SetSelfMuted(self.self_muted));
    }

    pub(super) fn handle_toggle_self_deafen(&mut self) {
        self.self_deafened = !self.self_deafened;
        if self.self_deafened {
            self.self_muted = true;
        }
        self.send_cmd(ClientCommand::SetSelfDeafened(self.self_deafened));
    }

    pub(super) fn handle_toggle_sounds_enabled(&mut self) {
        self.sounds_enabled = !self.sounds_enabled;
        self.send_cmd(ClientCommand::SetSoundsEnabled(self.sounds_enabled));
        if self.sounds_enabled {
            self.send_cmd(ClientCommand::PreviewSound(SoundEffect::Unmute));
        }
    }

    pub(super) fn handle_sound_volume_released(&mut self) {
        self.send_cmd(ClientCommand::SetSoundVolume(self.sound_volume));
        if self.sounds_enabled {
            self.send_cmd(ClientCommand::PreviewSound(SoundEffect::MessageReceived));
        }
    }

    pub(super) fn handle_toggle_mic_test(&mut self) {
        if self.mic_test_running {
            self.send_cmd(ClientCommand::StopMicTest);
        } else {
            self.error_banner = None;
            self.send_cmd(ClientCommand::StartMicTest);
        }
    }

    pub(super) fn handle_keyboard_ptt(&mut self, event: keyboard::Event) {
        let matches_key = |key: &Key, location: Location| match self.ptt_key {
            PttKey::RightControl => {
                matches!(key, Key::Named(keyboard::key::Named::Control))
                    && location == Location::Right
            }
            PttKey::RightAlt => {
                matches!(key, Key::Named(keyboard::key::Named::Alt)) && location == Location::Right
            }
            PttKey::CapsLock => matches!(key, Key::Named(keyboard::key::Named::CapsLock)),
            PttKey::Grave => {
                matches!(key, Key::Character(c) if c.as_str() == "`" || c.as_str() == "~")
            }
            // Mouse buttons are handled by OS global hooks; in-app fallback uses Right Control.
            PttKey::Mouse4 | PttKey::Mouse5 => {
                matches!(key, Key::Named(keyboard::key::Named::Control))
                    && location == Location::Right
            }
        };

        match event {
            keyboard::Event::KeyPressed {
                key,
                location,
                repeat: false,
                ..
            } if matches_key(&key, location) => {
                self.ptt_pressed = true;
                self.send_cmd(ClientCommand::SetPttPressed(true));
            }
            keyboard::Event::KeyReleased { key, location, .. } if matches_key(&key, location) => {
                self.ptt_pressed = false;
                self.send_cmd(ClientCommand::SetPttPressed(false));
            }
            _ => {}
        }
    }
}
