//! State for the Share Screen picker modal (monitor/window target and stream audio selection).

use std::fmt;

use entmoot_audio::{AudioAppSource, SYSTEM_AUDIO_SOURCE_ID};
use entmoot_client_core::{CaptureSourceKind, CaptureTargetInfo, ScreenShareConfig, StreamQuality};

/// Which category of Windows capture target is shown in the Share Screen dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareTab {
    /// Physical or virtual display monitors.
    Screens,
    /// Open application windows.
    Windows,
}

impl ShareTab {
    /// Matching [`CaptureSourceKind`] for this tab.
    pub const fn kind(self) -> CaptureSourceKind {
        match self {
            Self::Screens => CaptureSourceKind::Monitor,
            Self::Windows => CaptureSourceKind::Window,
        }
    }
}

/// Selectable stream audio option shown in the Share Screen dialog's audio picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioOption {
    /// Backend audio source ID (`None` = video only, no attached audio track).
    pub id: Option<String>,
    /// Human-readable label shown in the dropdown.
    pub label: String,
}

impl AudioOption {
    /// Video-only option (no audio attached to the stream).
    pub fn none() -> Self {
        Self {
            id: None,
            label: "No Audio".to_string(),
        }
    }
}

impl fmt::Display for AudioOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// Input to the open Share Screen picker dialog.
#[derive(Debug, Clone)]
pub enum ShareDialogMsg {
    /// Switch between the Screens and Windows tabs.
    Tab(ShareTab),
    /// Select a monitor or window target by its ID.
    SelectTarget(String),
    /// Explicitly pick an audio source (or No Audio) for the stream.
    SelectAudio(AudioOption),
    /// Toggle whether the OS mouse cursor is captured in the stream.
    ToggleCursor,
    /// Toggle picking a fresh source on Linux instead of reusing the remembered portal token.
    ToggleChooseNewSource,
    /// Re-enumerate monitors, windows, and audio sources.
    Refresh,
    /// Start sharing with the current selections.
    Start,
    /// Close the dialog without sharing.
    Close,
}

/// Open Share Screen picker dialog state.
#[derive(Debug, Clone)]
pub struct ShareDialog {
    /// Active tab (Screens vs. Windows) when OS capture targets are listed (Windows WGC).
    pub tab: ShareTab,
    /// Selected monitor or window target ID (`None` on Linux where the portal picks the source).
    pub selected_target_id: Option<String>,
    /// Selected stream audio source ID (`None` = no audio).
    pub audio_source_id: Option<String>,
    /// Whether the user explicitly chose an audio source (suppresses automatic audio switching
    /// when clicking between screens and windows).
    audio_manually_chosen: bool,
    /// Whether to include the OS mouse cursor in captured frames.
    pub include_cursor: bool,
    /// Linux ScreenCast portal: ask the OS picker again instead of restoring the last source.
    pub choose_new_source: bool,
}

impl ShareDialog {
    /// Opens the Share Screen dialog, pre-selecting the first monitor (or window) and a matching
    /// default audio source.
    pub fn open(
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
        choose_new_source: bool,
    ) -> Self {
        let has_screens = targets.iter().any(|t| t.kind == CaptureSourceKind::Monitor);
        let tab = if has_screens || targets.is_empty() {
            ShareTab::Screens
        } else {
            ShareTab::Windows
        };
        let mut dialog = Self {
            tab,
            selected_target_id: None,
            audio_source_id: None,
            audio_manually_chosen: false,
            include_cursor: true,
            choose_new_source,
        };
        dialog.sync_sources(targets, audio_sources);
        dialog
    }

    /// Reconciles the dialog's selections against newly enumerated `targets` and `audio_sources`.
    pub fn sync_sources(
        &mut self,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) {
        if !targets.is_empty() {
            let still_present = self
                .selected_target_id
                .as_deref()
                .is_some_and(|id| targets.iter().any(|t| t.id == id));
            if !still_present {
                let first_in_tab = targets
                    .iter()
                    .find(|t| t.kind == self.tab.kind())
                    .or_else(|| targets.first());
                if let Some(target) = first_in_tab {
                    self.tab = match target.kind {
                        CaptureSourceKind::Monitor => ShareTab::Screens,
                        CaptureSourceKind::Window => ShareTab::Windows,
                    };
                    self.selected_target_id = Some(target.id.clone());
                }
            }
        } else {
            self.selected_target_id = None;
        }

        if !self.audio_manually_chosen {
            self.audio_source_id = self.default_audio_for_selection(targets, audio_sources);
        } else if let Some(selected_audio) = &self.audio_source_id {
            let paired_pid = self.selected_window_audio_id(targets);
            let exists = paired_pid.as_deref() == Some(selected_audio.as_str())
                || audio_sources.iter().any(|s| s.id == *selected_audio);
            if !exists {
                self.audio_source_id = None;
            }
        }
    }

    /// Switches between Screens and Windows tabs, selecting the first item in the new tab if the
    /// current selection belongs to the other tab.
    pub fn set_tab(
        &mut self,
        tab: ShareTab,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) {
        self.tab = tab;
        let in_tab = self
            .selected_target_id
            .as_deref()
            .and_then(|id| targets.iter().find(|t| t.id == id))
            .is_some_and(|t| t.kind == tab.kind());
        if !in_tab {
            self.selected_target_id = targets
                .iter()
                .find(|t| t.kind == tab.kind())
                .map(|t| t.id.clone());
            if !self.audio_manually_chosen {
                self.audio_source_id = self.default_audio_for_selection(targets, audio_sources);
            }
        }
    }

    /// Selects capture target `id` and updates the default audio source unless overridden.
    pub fn select_target(
        &mut self,
        id: String,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) {
        if let Some(target) = targets.iter().find(|t| t.id == id) {
            self.tab = match target.kind {
                CaptureSourceKind::Monitor => ShareTab::Screens,
                CaptureSourceKind::Window => ShareTab::Windows,
            };
        }
        self.selected_target_id = Some(id);
        if !self.audio_manually_chosen {
            self.audio_source_id = self.default_audio_for_selection(targets, audio_sources);
        }
    }

    /// Explicitly chooses an audio source (or `None` for video only).
    pub fn select_audio(&mut self, source_id: Option<String>) {
        self.audio_source_id = source_id;
        self.audio_manually_chosen = true;
    }

    /// Whether the Start Sharing button can proceed.
    pub fn can_start(&self, targets: &[CaptureTargetInfo]) -> bool {
        targets.is_empty()
            || self
                .selected_target_id
                .as_deref()
                .is_some_and(|id| targets.iter().any(|t| t.id == id))
    }

    /// Builds the audio dropdown options for the current selection and enumerated `audio_sources`.
    pub fn audio_options(
        &self,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) -> Vec<AudioOption> {
        let mut opts = vec![AudioOption::none()];
        let paired = self.selected_window_audio_option(targets);
        if let Some(opt) = &paired {
            opts.push(opt.clone());
        }
        for src in audio_sources {
            if paired
                .as_ref()
                .is_some_and(|p| p.id.as_deref() == Some(src.id.as_str()))
            {
                continue;
            }
            opts.push(AudioOption {
                id: Some(src.id.clone()),
                label: src.name.clone(),
            });
        }
        opts
    }

    /// Returns the currently selected [`AudioOption`] matching `audio_options(...)`.
    pub fn selected_audio_option(
        &self,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) -> AudioOption {
        let Some(selected) = self.audio_source_id.as_deref() else {
            return AudioOption::none();
        };
        self.audio_options(targets, audio_sources)
            .into_iter()
            .find(|o| o.id.as_deref() == Some(selected))
            .unwrap_or_else(AudioOption::none)
    }

    /// Builds the [`ScreenShareConfig`] to submit to the client core.
    pub fn build_config(&self, quality: StreamQuality) -> ScreenShareConfig {
        ScreenShareConfig {
            capture_source_id: self.selected_target_id.clone(),
            choose_new_source: self.choose_new_source,
            include_cursor: self.include_cursor,
            audio_source_id: self.audio_source_id.clone(),
            ..ScreenShareConfig::with_quality(quality)
        }
    }

    fn selected_target<'a>(
        &self,
        targets: &'a [CaptureTargetInfo],
    ) -> Option<&'a CaptureTargetInfo> {
        let id = self.selected_target_id.as_deref()?;
        targets.iter().find(|t| t.id == id)
    }

    fn selected_window_audio_id(&self, targets: &[CaptureTargetInfo]) -> Option<String> {
        let target = self.selected_target(targets)?;
        (target.kind == CaptureSourceKind::Window)
            .then_some(target.process_id)
            .flatten()
            .map(|pid| format!("pid:{pid}"))
    }

    fn selected_window_audio_option(&self, targets: &[CaptureTargetInfo]) -> Option<AudioOption> {
        let target = self.selected_target(targets)?;
        if target.kind != CaptureSourceKind::Window {
            return None;
        }
        let pid = target.process_id?;
        Some(AudioOption {
            id: Some(format!("pid:{pid}")),
            label: format!("App Audio — {}", truncate_label(&target.name, 42)),
        })
    }

    /// Picks a sensible default audio source for the current selection:
    /// - Window with a known PID (Windows WASAPI process loopback): that window's app audio.
    /// - Screen (monitor): System Audio (excluding Entmoot), if the backend offers it.
    /// - Otherwise: No Audio.
    fn default_audio_for_selection(
        &self,
        targets: &[CaptureTargetInfo],
        audio_sources: &[AudioAppSource],
    ) -> Option<String> {
        if let Some(pid_id) = self.selected_window_audio_id(targets) {
            return Some(pid_id);
        }
        if audio_sources.iter().any(|s| s.id == SYSTEM_AUDIO_SOURCE_ID) {
            return Some(SYSTEM_AUDIO_SOURCE_ID.to_string());
        }
        None
    }
}

/// Truncates long window titles for compact dropdown and button labels.
pub fn truncate_label(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_targets() -> Vec<CaptureTargetInfo> {
        vec![
            CaptureTargetInfo {
                id: "monitor:1".into(),
                name: "Display 1 (2560×1440)".into(),
                kind: CaptureSourceKind::Monitor,
                width: 2560,
                height: 1440,
                process_id: None,
            },
            CaptureTargetInfo {
                id: "monitor:2".into(),
                name: "Display 2 (1920×1080)".into(),
                kind: CaptureSourceKind::Monitor,
                width: 1920,
                height: 1080,
                process_id: None,
            },
            CaptureTargetInfo {
                id: "window:100".into(),
                name: "Counter-Strike 2".into(),
                kind: CaptureSourceKind::Window,
                width: 2560,
                height: 1440,
                process_id: Some(777),
            },
        ]
    }

    fn sample_audio() -> Vec<AudioAppSource> {
        vec![
            AudioAppSource {
                id: SYSTEM_AUDIO_SOURCE_ID.into(),
                name: "System Audio (excluding Entmoot)".into(),
                process_id: None,
            },
            AudioAppSource {
                id: "pid:777".into(),
                name: "Counter-Strike 2".into(),
                process_id: Some(777),
            },
            AudioAppSource {
                id: "pid:888".into(),
                name: "Spotify".into(),
                process_id: Some(888),
            },
        ]
    }

    #[test]
    fn screen_selection_defaults_to_system_audio_and_window_defaults_to_app_audio() {
        let targets = sample_targets();
        let audio = sample_audio();
        let mut dialog = ShareDialog::open(&targets, &audio, false);

        assert_eq!(dialog.tab, ShareTab::Screens);
        assert_eq!(dialog.selected_target_id.as_deref(), Some("monitor:1"));
        assert_eq!(
            dialog.audio_source_id.as_deref(),
            Some(SYSTEM_AUDIO_SOURCE_ID)
        );
        assert!(dialog.can_start(&targets));

        // Switching to a window automatically pairs that window's app audio and deduplicates it
        // in the dropdown.
        dialog.select_target("window:100".into(), &targets, &audio);
        assert_eq!(dialog.tab, ShareTab::Windows);
        assert_eq!(dialog.audio_source_id.as_deref(), Some("pid:777"));
        let opts = dialog.audio_options(&targets, &audio);
        assert_eq!(
            opts.iter()
                .filter(|o| o.id.as_deref() == Some("pid:777"))
                .count(),
            1
        );

        // Once the user manually turns audio off, changing targets respects that choice.
        dialog.select_audio(None);
        dialog.select_target("monitor:2".into(), &targets, &audio);
        assert_eq!(dialog.audio_source_id, None);
    }

    #[test]
    fn linux_portal_mode_starts_without_capture_targets() {
        let audio = vec![AudioAppSource {
            id: "42".into(),
            name: "Firefox".into(),
            process_id: Some(1234),
        }];
        let mut dialog = ShareDialog::open(&[], &audio, false);
        assert!(dialog.can_start(&[]));
        assert_eq!(dialog.selected_target_id, None);
        assert_eq!(dialog.audio_source_id, None);

        dialog.select_audio(Some("42".into()));
        let cfg = dialog.build_config(StreamQuality::SCREEN_DEFAULT);
        assert_eq!(cfg.capture_source_id, None);
        assert_eq!(cfg.audio_source_id.as_deref(), Some("42"));
    }
}
