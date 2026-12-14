//! Layout state and geometry helpers for the multi-tile video stage (grid, spotlight, filmstrip).

use entmoot_proto::wire::VideoStreamKind;

/// Width of each thumbnail tile in the horizontal spotlight filmstrip.
pub const FILMSTRIP_TILE_WIDTH: f32 = 220.0;
/// Video area height of each thumbnail tile in the horizontal spotlight filmstrip (16:9).
pub const FILMSTRIP_TILE_HEIGHT: f32 = 124.0;

/// How active video tiles are arranged on the video stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoLayout {
    /// Balanced multi-column grid of equal-sized tiles.
    #[default]
    Grid,
    /// One large primary tile with the remaining tiles in a horizontal filmstrip below it.
    Spotlight,
}

/// UI state for arranging active video tiles across Grid, Spotlight, and Filmstrip modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoStageState {
    pub layout: VideoLayout,
    /// Track pinned to the spotlight slot while in [`VideoLayout::Spotlight`].
    pub spotlight_track: Option<u32>,
    /// Whether the filmstrip of non-spotlighted tiles is shown below the spotlight.
    pub show_filmstrip: bool,
    /// Video track whose `Stream Stats` popover is currently pinned open hands-free.
    pub pinned_stats_track: Option<u32>,
}

impl Default for VideoStageState {
    fn default() -> Self {
        Self {
            layout: VideoLayout::Grid,
            spotlight_track: None,
            show_filmstrip: true,
            pinned_stats_track: None,
        }
    }
}

impl VideoStageState {
    /// Switches to `layout` and ensures a valid spotlight track is chosen when entering Spotlight.
    pub fn set_layout(&mut self, layout: VideoLayout, active_tracks: &[(u32, VideoStreamKind)]) {
        self.layout = layout;
        if layout == VideoLayout::Spotlight {
            self.reconcile(active_tracks);
        }
    }

    /// Pins `track_id` into Spotlight mode if it is currently active.
    pub fn spotlight(&mut self, track_id: u32, active_tracks: &[(u32, VideoStreamKind)]) -> bool {
        if !active_tracks.iter().any(|(id, _)| *id == track_id) {
            return false;
        }
        self.layout = VideoLayout::Spotlight;
        self.spotlight_track = Some(track_id);
        true
    }

    /// Toggles whether the filmstrip is shown below the spotlighted tile.
    pub fn toggle_filmstrip(&mut self) {
        self.show_filmstrip = !self.show_filmstrip;
    }

    /// Toggles the pinned `Stream Stats` popover for `track_id`.
    pub fn toggle_pinned_stats(&mut self, track_id: u32) {
        if self.pinned_stats_track == Some(track_id) {
            self.pinned_stats_track = None;
        } else {
            self.pinned_stats_track = Some(track_id);
        }
    }

    /// Clears any pinned `Stream Stats` popover.
    pub fn unpin_stats(&mut self) {
        self.pinned_stats_track = None;
    }

    /// Resets layout state when leaving a voice channel or disconnecting.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Reconciles `spotlight_track` and `pinned_stats_track` against the currently active video
    /// tracks.
    ///
    /// If the pinned spotlight track ended (or none was picked yet in Spotlight mode), picks the
    /// first active screen share if one is present, otherwise the first active tile. Any pinned
    /// stats popover whose track ended or moved into the filmstrip is cleared.
    pub fn reconcile(&mut self, active_tracks: &[(u32, VideoStreamKind)]) {
        if active_tracks.is_empty() {
            self.spotlight_track = None;
            self.pinned_stats_track = None;
            return;
        }
        let still_active = self
            .spotlight_track
            .is_some_and(|id| active_tracks.iter().any(|(t, _)| *t == id));
        if !still_active
            && (self.layout == VideoLayout::Spotlight || self.spotlight_track.is_some())
        {
            self.spotlight_track = preferred_spotlight(active_tracks);
        }
        if let Some(pinned) = self.pinned_stats_track {
            let visible_on_stage = active_tracks.iter().any(|(t, _)| *t == pinned)
                && (self.layout != VideoLayout::Spotlight
                    || active_tracks.len() <= 1
                    || self.resolved_spotlight(active_tracks) == Some(pinned));
            if !visible_on_stage {
                self.pinned_stats_track = None;
            }
        }
    }

    /// Returns the track ID to display in the primary spotlight slot for `active_tracks`.
    pub fn resolved_spotlight(&self, active_tracks: &[(u32, VideoStreamKind)]) -> Option<u32> {
        if let Some(id) = self.spotlight_track
            && active_tracks.iter().any(|(t, _)| *t == id)
        {
            return Some(id);
        }
        preferred_spotlight(active_tracks)
    }
}

/// Picks the default spotlight tile: the first screen share if any, otherwise the first tile.
fn preferred_spotlight(active_tracks: &[(u32, VideoStreamKind)]) -> Option<u32> {
    active_tracks
        .iter()
        .find(|(_, kind)| *kind == VideoStreamKind::VideoStreamScreen)
        .or_else(|| active_tracks.first())
        .map(|(id, _)| *id)
}

/// Number of columns in a balanced multi-tile grid for `count` active tiles.
pub fn grid_columns(count: usize) -> usize {
    match count {
        0 | 1 => 1,
        2..=4 => 2,
        5..=9 => 3,
        _ => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: VideoStreamKind = VideoStreamKind::VideoStreamScreen;
    const CAM: VideoStreamKind = VideoStreamKind::VideoStreamWebcam;

    #[test]
    fn grid_columns_scales_cleanly_with_tile_count() {
        assert_eq!(grid_columns(0), 1);
        assert_eq!(grid_columns(1), 1);
        assert_eq!(grid_columns(2), 2);
        assert_eq!(grid_columns(4), 2);
        assert_eq!(grid_columns(5), 3);
        assert_eq!(grid_columns(9), 3);
        assert_eq!(grid_columns(10), 4);
    }

    #[test]
    fn spotlight_prefers_screen_share_and_recovers_when_stream_ends() {
        let mut stage = VideoStageState::default();
        let tracks = [(10, CAM), (20, SCREEN), (30, CAM)];

        stage.set_layout(VideoLayout::Spotlight, &tracks);
        assert_eq!(stage.layout, VideoLayout::Spotlight);
        assert_eq!(stage.spotlight_track, Some(20));

        // Pinning a webcam keeps it pinned across reconciles while active.
        assert!(stage.spotlight(30, &tracks));
        stage.reconcile(&tracks);
        assert_eq!(stage.spotlight_track, Some(30));

        // When the pinned webcam leaves, spotlight falls back to the screen share.
        let remaining = [(10, CAM), (20, SCREEN)];
        stage.reconcile(&remaining);
        assert_eq!(stage.spotlight_track, Some(20));

        // When the screen share leaves too, spotlight falls back to the remaining webcam.
        let last = [(10, CAM)];
        stage.reconcile(&last);
        assert_eq!(stage.spotlight_track, Some(10));

        // When all tiles are gone, spotlight clears.
        stage.reconcile(&[]);
        assert_eq!(stage.spotlight_track, None);
    }

    #[test]
    fn spotlight_ignores_unknown_tracks() {
        let mut stage = VideoStageState::default();
        let tracks = [(1, CAM)];
        assert!(!stage.spotlight(99, &tracks));
        assert_eq!(stage.layout, VideoLayout::Grid);
        assert_eq!(stage.spotlight_track, None);
    }

    #[test]
    fn filmstrip_toggles_and_reset_restores_defaults() {
        let mut stage = VideoStageState::default();
        assert!(stage.show_filmstrip);
        stage.toggle_filmstrip();
        assert!(!stage.show_filmstrip);
        stage.spotlight(5, &[(5, SCREEN)]);
        stage.reset();
        assert_eq!(stage, VideoStageState::default());
    }

    #[test]
    fn pinned_stats_toggle_unpin_and_clear_when_track_leaves_or_demotes() {
        let mut stage = VideoStageState::default();
        let tracks = [(10, CAM), (20, SCREEN)];

        stage.toggle_pinned_stats(10);
        assert_eq!(stage.pinned_stats_track, Some(10));
        stage.reconcile(&tracks);
        assert_eq!(stage.pinned_stats_track, Some(10));

        // Clicking again unpins.
        stage.toggle_pinned_stats(10);
        assert_eq!(stage.pinned_stats_track, None);

        // Pinning track 10 then switching to Spotlight demotes 10 to the filmstrip (20 takes
        // spotlight), which clears the pin automatically.
        stage.toggle_pinned_stats(10);
        stage.set_layout(VideoLayout::Spotlight, &tracks);
        assert_eq!(stage.pinned_stats_track, None);

        // Pinning the spotlighted track survives reconcile until it leaves.
        stage.toggle_pinned_stats(20);
        stage.reconcile(&tracks);
        assert_eq!(stage.pinned_stats_track, Some(20));
        stage.reconcile(&[(10, CAM)]);
        assert_eq!(stage.pinned_stats_track, None);

        stage.toggle_pinned_stats(10);
        stage.unpin_stats();
        assert_eq!(stage.pinned_stats_track, None);
    }
}
