//! Opt-in monospace voice diagnostics HUD, anomaly highlighting, and per-track card telemetry.

use entmoot_client_core::{AudioTrackCodecInfo, JitterStats, OpusMode};
use entmoot_proto::media::AudioCodecId;
use iced::widget::text::Wrapping;
use iced::widget::{Row, Space, column, container, row, text, tooltip};
use iced::{Alignment, Color, Element, Font, Length};

use crate::stats::{Counter, format_bitrate};
use crate::{ConnectedServerState, EntmootApp, Message, theme};

/// Visual alert level for a single telemetry value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetricSeverity {
    Normal,
    Warn,
    Danger,
}

impl MetricSeverity {
    fn color(self) -> Color {
        match self {
            Self::Normal => theme::HUD_VALUE,
            Self::Warn => theme::WARN_AMBER,
            Self::Danger => theme::DANGER_RED,
        }
    }
}

/// RTT threshold severity: amber at `>= 100 ms`, red at `>= 200 ms`.
fn rtt_severity(rtt_ms: u128) -> MetricSeverity {
    if rtt_ms >= 200 {
        MetricSeverity::Danger
    } else if rtt_ms >= 100 {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Packet loss threshold severity: amber at `>= 1.0%`, red at `>= 5.0%`.
fn loss_severity(loss_pct: f64) -> MetricSeverity {
    if loss_pct >= 5.0 {
        MetricSeverity::Danger
    } else if loss_pct >= 1.0 {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Audio xrun threshold severity: amber when `> 0`.
fn xrun_severity(count: u64) -> MetricSeverity {
    if count > 0 {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Per-track PLC / late-packet severity: amber when `> 0`.
fn track_issue_severity(count: u64) -> MetricSeverity {
    if count > 0 {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Active remote audio track entry shown in the second HUD row during focused stream view.
#[derive(Debug, Clone, PartialEq)]
struct RemoteTrackHudEntry {
    label: String,
    jitter: JitterStats,
    codec_summary: Option<String>,
}

/// Pure view model for the voice debug HUD, extracted for clean rendering and unit testing.
#[derive(Debug, Clone, PartialEq)]
struct AudioHudModel {
    rtt_ms: Option<u128>,
    uplink_loss_pct: Option<f64>,
    downlink_loss_pct: Option<f64>,
    throughput_bps: Option<(f64, f64)>,
    packets_sent: u64,
    packets_received: u64,
    capture_xruns: u64,
    playback_xruns: u64,
    erle_db: Option<f64>,
    remote_tracks: Vec<RemoteTrackHudEntry>,
}

impl EntmootApp {
    /// Builds the pure HUD view model when "Show Audio Information" is enabled, or `None` when
    /// hidden. Populates `remote_tracks` only when `include_remote_tracks` is true (focused
    /// stream view, where participant cards collapse into compact pills).
    fn audio_hud_model(
        &self,
        conn: &ConnectedServerState,
        include_remote_tracks: bool,
    ) -> Option<AudioHudModel> {
        if !self.show_audio_info {
            return None;
        }
        let path = &self.telemetry.path;
        let has_path = !path.rtt.is_zero();
        let rtt_ms = has_path.then_some(path.rtt.as_millis());
        let uplink_loss_pct = has_path
            .then(|| {
                let sent = self.rates.rate(Counter::PathSentPackets)?;
                let lost = self.rates.rate(Counter::PathLostPackets)?;
                (sent > 0.0).then(|| (lost / sent * 100.0).clamp(0.0, 100.0))
            })
            .flatten();
        let downlink_loss_pct = has_path
            .then(|| {
                let sent = self.rates.rate(Counter::PathDownlinkSentPackets)?;
                let lost = self.rates.rate(Counter::PathDownlinkLostPackets)?;
                (sent > 0.0).then(|| (lost / sent * 100.0).clamp(0.0, 100.0))
            })
            .flatten();
        let throughput_bps = has_path
            .then(|| {
                let tx = self.rates.rate(Counter::PathTxBytes)?;
                let rx = self.rates.rate(Counter::PathRxBytes)?;
                Some((tx * 8.0, rx * 8.0))
            })
            .flatten();

        let mut remote_tracks = Vec::new();
        if include_remote_tracks {
            for p in &conn.voice_participants {
                if p.user_id == conn.self_user.id {
                    continue;
                }
                if let Some(tel) = self.telemetry.remote_tracks.get(&p.voice_track_id) {
                    remote_tracks.push(RemoteTrackHudEntry {
                        label: p.display_name.clone(),
                        jitter: tel.jitter,
                        codec_summary: self.remote_audio_summary(p.voice_track_id),
                    });
                }
            }
            for stream in &conn.video_streams {
                if stream.audio_track_id == 0 || stream.owner_user_id == conn.self_user.id {
                    continue;
                }
                if let Some(tel) = self.telemetry.remote_tracks.get(&stream.audio_track_id) {
                    remote_tracks.push(RemoteTrackHudEntry {
                        label: format!("{} · Audio", stream.owner_display_name),
                        jitter: tel.jitter,
                        codec_summary: self.remote_audio_summary(stream.audio_track_id),
                    });
                }
            }
        }

        Some(AudioHudModel {
            rtt_ms,
            uplink_loss_pct,
            downlink_loss_pct,
            throughput_bps,
            packets_sent: self.telemetry.packets_sent,
            packets_received: self.telemetry.packets_received,
            capture_xruns: self.telemetry.capture_xruns,
            playback_xruns: self.telemetry.playback_xruns,
            erle_db: self.telemetry.echo_return_loss_enhancement_db,
            remote_tracks,
        })
    }

    /// Slim, bordered monospace debug HUD bar tucked beneath the voice channel header when
    /// "Show Audio Information" is enabled. When `focused` is true (watching a video stream),
    /// appends a hairline-separated second row listing active remote tracks.
    pub(super) fn view_audio_hud<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        focused: bool,
    ) -> Option<Element<'a, Message>> {
        let model = self.audio_hud_model(conn, focused)?;

        let mut groups: Vec<Element<'a, Message>> = Vec::with_capacity(6);

        // Network: RTT
        if let Some(rtt_ms) = model.rtt_ms {
            let group = row![
                hud_label("RTT", 11.0),
                hud_value(format!("{rtt_ms} ms"), 11.0, rtt_severity(rtt_ms).color()),
            ]
            .spacing(5)
            .align_y(Alignment::Center);
            groups.push(super::with_tooltip(
                group,
                "Round-trip time to server",
                tooltip::Position::Bottom,
            ));
        }

        // Network: Uplink / Downlink loss (each direction highlighted independently)
        if model.uplink_loss_pct.is_some() || model.downlink_loss_pct.is_some() {
            let mut loss_row = row![hud_label("Loss", 11.0)]
                .spacing(4)
                .align_y(Alignment::Center);
            if let Some(up) = model.uplink_loss_pct {
                loss_row = loss_row.push(hud_value(
                    format!("↑ {up:.1}%"),
                    11.0,
                    loss_severity(up).color(),
                ));
            }
            if model.uplink_loss_pct.is_some() && model.downlink_loss_pct.is_some() {
                loss_row = loss_row.push(hud_sep("/", 11.0));
            }
            if let Some(down) = model.downlink_loss_pct {
                loss_row = loss_row.push(hud_value(
                    format!("↓ {down:.1}%"),
                    11.0,
                    loss_severity(down).color(),
                ));
            }
            groups.push(super::with_tooltip(
                loss_row,
                "Uplink / Downlink loss",
                tooltip::Position::Bottom,
            ));
        }

        // Network: Uplink / Downlink bitrate
        if let Some((tx_bps, rx_bps)) = model.throughput_bps {
            let (up, down, shared_unit) = format_bitrate_pair(tx_bps, rx_bps);
            let mut bw_row = row![
                hud_value(format!("↑ {up}"), 11.0, theme::HUD_VALUE),
                hud_sep("/", 11.0),
                hud_value(format!("↓ {down}"), 11.0, theme::HUD_VALUE),
            ]
            .spacing(4)
            .align_y(Alignment::Center);
            if let Some(unit) = shared_unit {
                bw_row = bw_row.push(hud_value(unit, 11.0, theme::TEXT_MUTED));
            }
            groups.push(super::with_tooltip(
                bw_row,
                "Uplink / Downlink bitrate",
                tooltip::Position::Bottom,
            ));
        }

        // Packets: TX / RX
        let pkts_group = row![
            hud_label("Pkts", 11.0),
            hud_value(model.packets_sent.to_string(), 11.0, theme::HUD_VALUE),
            hud_sep("/", 11.0),
            hud_value(model.packets_received.to_string(), 11.0, theme::HUD_VALUE),
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        groups.push(super::with_tooltip(
            pkts_group,
            "TX / RX packets",
            tooltip::Position::Bottom,
        ));

        // Audio Engine: Capture / Playback xruns (each side highlighted independently)
        let xruns_group = row![
            hud_label("Xruns", 11.0),
            hud_value(
                model.capture_xruns.to_string(),
                11.0,
                xrun_severity(model.capture_xruns).color(),
            ),
            hud_sep("/", 11.0),
            hud_value(
                model.playback_xruns.to_string(),
                11.0,
                xrun_severity(model.playback_xruns).color(),
            ),
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        groups.push(super::with_tooltip(
            xruns_group,
            "Capture / Playback xruns",
            tooltip::Position::Bottom,
        ));

        // Audio Engine: AEC ERLE
        if let Some(erle_db) = model.erle_db {
            let erle_group = row![
                hud_label("ERLE", 11.0),
                hud_value(format!("{erle_db:.1} dB"), 11.0, theme::HUD_VALUE),
            ]
            .spacing(5)
            .align_y(Alignment::Center);
            groups.push(super::with_tooltip(
                erle_group,
                "AEC Echo Return Loss Enhancement",
                tooltip::Position::Bottom,
            ));
        }

        let mut primary = Row::new().spacing(10).align_y(Alignment::Center);
        for (idx, group) in groups.into_iter().enumerate() {
            if idx > 0 {
                primary = primary.push(hud_vsep());
            }
            primary = primary.push(group);
        }
        let primary = primary.wrap().vertical_spacing(4);

        let content: Element<'a, Message> = if model.remote_tracks.is_empty() {
            primary.into()
        } else {
            let mut track_row = Row::new().spacing(12).align_y(Alignment::Center);
            for (idx, entry) in model.remote_tracks.into_iter().enumerate() {
                if idx > 0 {
                    track_row = track_row.push(hud_vsep());
                }
                let item = row![
                    text(format!("{}:", entry.label))
                        .size(11)
                        .color(theme::TEXT_MUTED)
                        .wrapping(Wrapping::None),
                    render_track_jitter_metrics(entry.jitter, 11.0),
                ]
                .spacing(5)
                .align_y(Alignment::Center);
                let elem: Element<'a, Message> = match entry.codec_summary {
                    Some(tip) => super::with_tooltip(item, tip, tooltip::Position::Bottom),
                    None => item.into(),
                };
                track_row = track_row.push(elem);
            }
            let track_row = track_row.wrap().vertical_spacing(4);
            column![primary, super::hairline(), track_row]
                .spacing(6)
                .into()
        };

        Some(
            container(content)
                .width(Length::Fill)
                .padding([6, 12])
                .style(theme::audio_hud_style)
                .into(),
        )
    }

    /// Observed codec settings and live bitrate for remote audio track `track_id`, ungated so
    /// watched video stream stats and focused HUD tooltips can reuse it.
    pub(super) fn remote_audio_summary(&self, track_id: u32) -> Option<String> {
        let track_tel = self.telemetry.remote_tracks.get(&track_id)?;
        let rate = self
            .rates
            .rate(Counter::VoiceTrackBytes(track_id))
            .map(|b| format_bitrate(b * 8.0));
        match (track_tel.codec, rate) {
            (Some(codec), Some(bitrate)) => {
                Some(format!("{}  •  {bitrate}", format_audio_codec(&codec)))
            }
            (Some(codec), None) => Some(format!("{}  •  –", format_audio_codec(&codec))),
            (None, Some(bitrate)) => Some(format!("Bitrate: {bitrate}")),
            (None, None) => None,
        }
    }

    /// Per-participant codec, live bitrate, and tightened monospace jitter diagnostics shown on
    /// remote participant cards in stage grid view when "Show Audio Information" is enabled.
    pub(super) fn view_remote_track_card_stats<'a>(
        &'a self,
        track_id: u32,
    ) -> Option<Element<'a, Message>> {
        if !self.show_audio_info {
            return None;
        }
        let track_tel = self.telemetry.remote_tracks.get(&track_id)?;
        let rate = self
            .rates
            .rate(Counter::VoiceTrackBytes(track_id))
            .map(|b| format_bitrate(b * 8.0));

        let mut lines = column![].spacing(2).align_x(Alignment::Center);
        if track_tel.codec.is_some() || rate.is_some() {
            let mut codec_row = row![].spacing(4).align_y(Alignment::Center);
            if let Some(codec) = track_tel.codec {
                codec_row = codec_row.push(hud_label(format_audio_codec(&codec), 10.0));
                codec_row = codec_row.push(hud_sep("·", 10.0));
                codec_row = codec_row.push(hud_value(
                    rate.unwrap_or_else(|| "–".to_string()),
                    10.0,
                    theme::HUD_VALUE,
                ));
            } else if let Some(bitrate) = rate {
                codec_row = codec_row.push(hud_label("Bitrate", 10.0));
                codec_row = codec_row.push(hud_value(bitrate, 10.0, theme::HUD_VALUE));
            }
            lines = lines.push(codec_row);
        }
        lines = lines.push(render_track_jitter_metrics(track_tel.jitter, 10.0));
        Some(lines.into())
    }

    /// Local voice track codec settings and live/target bitrate shown on our own participant card
    /// when "Show Audio Information" is enabled.
    pub(super) fn view_local_track_card_stats<'a>(&'a self) -> Option<Element<'a, Message>> {
        if !self.show_audio_info {
            return None;
        }
        let codec = self.telemetry.local_codec?;
        let sent = self
            .rates
            .rate(Counter::VoiceTxBytes)
            .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0));

        let mut bitrate_row = row![
            hud_label("Bitrate", 10.0),
            hud_value(sent, 10.0, theme::HUD_VALUE),
        ]
        .spacing(4)
        .align_y(Alignment::Center);
        if let Some(target) = codec.target_bitrate_kbps {
            bitrate_row = bitrate_row.push(hud_sep("/", 10.0)).push(hud_value(
                format_bitrate(f64::from(target) * 1_000.0),
                10.0,
                theme::TEXT_MUTED,
            ));
        }

        Some(
            column![hud_label(format_audio_codec(&codec), 10.0), bitrate_row]
                .spacing(2)
                .align_x(Alignment::Center)
                .into(),
        )
    }
}

/// Renders `Jitter 0/2 · FEC 0 · PLC 265 · Late 147` in monospace with amber highlighting on
/// non-zero `PLC` and `Late` counters.
fn render_track_jitter_metrics<'a>(jitter: JitterStats, size: f32) -> Element<'a, Message> {
    row![
        hud_label("Jitter", size),
        hud_value(
            format!(
                "{}/{}",
                jitter.current_depth_frames, jitter.target_depth_frames
            ),
            size,
            theme::HUD_VALUE,
        ),
        hud_sep("·", size),
        hud_label("FEC", size),
        hud_value(
            jitter.packets_fec_recovered.to_string(),
            size,
            theme::HUD_VALUE,
        ),
        hud_sep("·", size),
        hud_label("PLC", size),
        hud_value(
            jitter.packets_concealed.to_string(),
            size,
            track_issue_severity(jitter.packets_concealed).color(),
        ),
        hud_sep("·", size),
        hud_label("Late", size),
        hud_value(
            jitter.packets_late.to_string(),
            size,
            track_issue_severity(jitter.packets_late).color(),
        ),
    ]
    .spacing(4)
    .align_y(Alignment::Center)
    .into()
}

fn hud_label<'a>(label: impl text::IntoFragment<'a>, size: f32) -> Element<'a, Message> {
    text(label)
        .size(size)
        .color(theme::TEXT_MUTED)
        .wrapping(Wrapping::None)
        .into()
}

fn hud_value<'a>(
    value: impl text::IntoFragment<'a>,
    size: f32,
    color: Color,
) -> Element<'a, Message> {
    text(value)
        .size(size)
        .font(Font::MONOSPACE)
        .color(color)
        .wrapping(Wrapping::None)
        .into()
}

fn hud_sep<'a>(sep: &'a str, size: f32) -> Element<'a, Message> {
    text(sep)
        .size(size)
        .color(theme::TEXT_HINT)
        .wrapping(Wrapping::None)
        .into()
}

/// Faint 1 px vertical divider separating metric groups inside the debug HUD.
fn hud_vsep<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(1)
        .height(12)
        .style(theme::hairline_style)
        .into()
}

/// Formats an uplink/downlink bitrate pair, sharing a single trailing unit when both sides fall
/// in the same scale (e.g. `("151", "11", Some("kbps"))` for `↑ 151 / ↓ 11 kbps`).
fn format_bitrate_pair(tx_bps: f64, rx_bps: f64) -> (String, String, Option<&'static str>) {
    if tx_bps < 1_000_000.0 && rx_bps < 1_000_000.0 {
        (
            format!("{:.0}", tx_bps / 1_000.0),
            format!("{:.0}", rx_bps / 1_000.0),
            Some("kbps"),
        )
    } else if tx_bps >= 1_000_000.0 && rx_bps >= 1_000_000.0 {
        (
            format!("{:.1}", tx_bps / 1_000_000.0),
            format!("{:.1}", rx_bps / 1_000_000.0),
            Some("Mbps"),
        )
    } else {
        (format_bitrate(tx_bps), format_bitrate(rx_bps), None)
    }
}

/// Formats an audio track's codec settings, e.g. `Opus 48 kHz stereo 10 ms (CELT, FEC, DTX)`.
pub(super) fn format_audio_codec(codec: &AudioTrackCodecInfo) -> String {
    let name = match codec.codec {
        AudioCodecId::Opus => "Opus",
    };
    let khz = codec.bandwidth.sample_rate_hz() / 1_000;
    let channels = if codec.channels == 1 {
        "mono"
    } else {
        "stereo"
    };
    let frame = if codec.frame_duration_us.is_multiple_of(1_000) {
        format!("{} ms", codec.frame_duration_us / 1_000)
    } else {
        format!("{:.1} ms", f64::from(codec.frame_duration_us) / 1_000.0)
    };
    let mut flags: Vec<&'static str> = Vec::new();
    if let Some(mode) = codec.opus_mode {
        flags.push(match mode {
            OpusMode::Silk => "SILK",
            OpusMode::Hybrid => "Hybrid",
            OpusMode::Celt => "CELT",
        });
    }
    if codec.inband_fec == Some(true) {
        flags.push("FEC");
    }
    if codec.dtx == Some(true) {
        flags.push("DTX");
    }
    if flags.is_empty() {
        format!("{name} {khz} kHz {channels} {frame}")
    } else {
        format!("{name} {khz} kHz {channels} {frame} ({})", flags.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use entmoot_client_core::{
        AudioTrackCodecInfo, ClientUpdate, JitterStats, OpusBandwidth, OpusMode,
        RemoteTrackTelemetry, TrackActivity,
    };
    use entmoot_proto::media::AudioCodecId;
    use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind, VoiceParticipant};

    use super::*;
    use crate::tests::connected_app;

    #[test]
    fn anomaly_thresholds_match_specification() {
        assert_eq!(rtt_severity(0), MetricSeverity::Normal);
        assert_eq!(rtt_severity(99), MetricSeverity::Normal);
        assert_eq!(rtt_severity(100), MetricSeverity::Warn);
        assert_eq!(rtt_severity(199), MetricSeverity::Warn);
        assert_eq!(rtt_severity(200), MetricSeverity::Danger);

        assert_eq!(loss_severity(0.0), MetricSeverity::Normal);
        assert_eq!(loss_severity(0.99), MetricSeverity::Normal);
        assert_eq!(loss_severity(1.0), MetricSeverity::Warn);
        assert_eq!(loss_severity(4.99), MetricSeverity::Warn);
        assert_eq!(loss_severity(5.0), MetricSeverity::Danger);

        assert_eq!(xrun_severity(0), MetricSeverity::Normal);
        assert_eq!(xrun_severity(1), MetricSeverity::Warn);

        assert_eq!(track_issue_severity(0), MetricSeverity::Normal);
        assert_eq!(track_issue_severity(1), MetricSeverity::Warn);
    }

    #[test]
    fn bitrate_pairs_share_unit_when_same_scale() {
        assert_eq!(
            format_bitrate_pair(151_000.0, 11_000.0),
            ("151".into(), "11".into(), Some("kbps"))
        );
        assert_eq!(
            format_bitrate_pair(1_200_000.0, 2_400_000.0),
            ("1.2".into(), "2.4".into(), Some("Mbps"))
        );
        assert_eq!(
            format_bitrate_pair(1_500_000.0, 11_000.0),
            ("1.5 Mbps".into(), "11 kbps".into(), None)
        );
    }

    #[test]
    fn hud_is_gated_on_toggle_and_includes_remote_tracks_only_when_focused() {
        let mut app = connected_app();
        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let remote = VoiceParticipant {
            user_id: "alice".into(),
            display_name: "Alice".into(),
            voice_track_id: 5,
            ..VoiceParticipant::default()
        };
        let me = VoiceParticipant {
            user_id: self_id,
            display_name: "Me".into(),
            voice_track_id: 1,
            ..VoiceParticipant::default()
        };
        let stream = VideoStreamInfo {
            video_track_id: 10,
            audio_track_id: 11,
            owner_user_id: "alice".into(),
            owner_display_name: "Alice".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: vec![me, remote],
            active_streams: vec![stream],
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));

        app.telemetry.packets_sent = 382;
        app.telemetry.packets_received = 40;
        app.telemetry.capture_xruns = 0;
        app.telemetry.playback_xruns = 2;
        app.telemetry.echo_return_loss_enhancement_db = Some(0.2);
        app.telemetry.path.rtt = Duration::from_millis(12);
        app.telemetry.local_codec = Some(AudioTrackCodecInfo {
            codec: AudioCodecId::Opus,
            bandwidth: OpusBandwidth::Fullband,
            channels: 2,
            frame_duration_us: 10_000,
            opus_mode: Some(OpusMode::Celt),
            target_bitrate_kbps: Some(192),
            inband_fec: Some(true),
            dtx: Some(true),
        });
        let remote_tel = RemoteTrackTelemetry {
            activity: TrackActivity::default(),
            jitter: JitterStats {
                current_depth_frames: 0,
                target_depth_frames: 2,
                packets_fec_recovered: 0,
                packets_concealed: 265,
                packets_late: 147,
                ..JitterStats::default()
            },
            codec: Some(AudioTrackCodecInfo {
                codec: AudioCodecId::Opus,
                bandwidth: OpusBandwidth::Fullband,
                channels: 2,
                frame_duration_us: 10_000,
                opus_mode: Some(OpusMode::Celt),
                target_bitrate_kbps: None,
                inband_fec: None,
                dtx: Some(true),
            }),
        };
        app.telemetry.remote_tracks.insert(5, remote_tel);
        app.telemetry.remote_tracks.insert(11, remote_tel);

        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        app.rates.sample(Counter::PathSentPackets, 100, t0);
        app.rates.sample(Counter::PathSentPackets, 200, t1);
        app.rates.sample(Counter::PathLostPackets, 0, t0);
        app.rates.sample(Counter::PathLostPackets, 2, t1);
        app.rates.sample(Counter::PathDownlinkSentPackets, 100, t0);
        app.rates.sample(Counter::PathDownlinkSentPackets, 200, t1);
        app.rates.sample(Counter::PathDownlinkLostPackets, 0, t0);
        app.rates.sample(Counter::PathDownlinkLostPackets, 5, t1);
        app.rates.sample(Counter::PathTxBytes, 0, t0);
        app.rates.sample(Counter::PathTxBytes, 18_875, t1);
        app.rates.sample(Counter::PathRxBytes, 0, t0);
        app.rates.sample(Counter::PathRxBytes, 1_375, t1);
        app.rates.sample(Counter::VoiceTrackBytes(5), 0, t0);
        app.rates.sample(Counter::VoiceTrackBytes(5), 24_000, t1);

        // Strictly gated off by default.
        let conn = app.connected.as_ref().unwrap();
        assert!(app.audio_hud_model(conn, false).is_none());
        assert!(app.audio_hud_model(conn, true).is_none());
        assert!(app.view_audio_hud(conn, false).is_none());
        assert!(app.view_local_track_card_stats().is_none());
        assert!(app.view_remote_track_card_stats(5).is_none());

        // Turn on "Show Audio Information".
        let _ = app.update(Message::ToggleAudioInfo);
        let conn = app.connected.as_ref().unwrap();

        let grid_model = app
            .audio_hud_model(conn, false)
            .expect("HUD visible when enabled");
        assert_eq!(grid_model.rtt_ms, Some(12));
        assert_eq!(grid_model.uplink_loss_pct, Some(2.0));
        assert_eq!(grid_model.downlink_loss_pct, Some(5.0));
        assert_eq!(grid_model.packets_sent, 382);
        assert_eq!(grid_model.packets_received, 40);
        assert_eq!(grid_model.capture_xruns, 0);
        assert_eq!(grid_model.playback_xruns, 2);
        assert_eq!(grid_model.erle_db, Some(0.2));
        assert!(
            grid_model.remote_tracks.is_empty(),
            "stage grid view shows per-track stats on participant cards, not in the HUD"
        );

        let focused_model = app
            .audio_hud_model(conn, true)
            .expect("HUD visible in focused view");
        assert_eq!(focused_model.remote_tracks.len(), 2);
        assert_eq!(focused_model.remote_tracks[0].label, "Alice");
        assert_eq!(focused_model.remote_tracks[0].jitter.packets_concealed, 265);
        assert_eq!(focused_model.remote_tracks[0].jitter.packets_late, 147);
        assert_eq!(
            focused_model.remote_tracks[0].codec_summary.as_deref(),
            Some("Opus 48 kHz stereo 10 ms (CELT, DTX)  •  192 kbps")
        );
        assert_eq!(focused_model.remote_tracks[1].label, "Alice · Audio");

        assert!(app.view_audio_hud(conn, false).is_some());
        assert!(app.view_audio_hud(conn, true).is_some());
        assert!(app.view_local_track_card_stats().is_some());
        assert!(app.view_remote_track_card_stats(5).is_some());

        // Loss percentages clamp to 100.0% when delayed losses exceed a quiet window's sends.
        let t2 = t1 + Duration::from_secs(1);
        app.rates.sample(Counter::PathDownlinkSentPackets, 202, t2);
        app.rates.sample(Counter::PathDownlinkLostPackets, 15, t2);
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(
            app.audio_hud_model(conn, false).unwrap().downlink_loss_pct,
            Some(100.0)
        );
    }
}
