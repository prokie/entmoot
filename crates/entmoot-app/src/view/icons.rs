//! Monochrome [Lucide](https://lucide.dev) icons (ISC license, see `assets/icons/LICENSE`),
//! tinted when drawn.

use iced::Color;
use iced::widget::{Svg, svg};

/// An icon embedded from `assets/icons`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Icon {
    AudioLines,
    Bell,
    ChevronDown,
    Eye,
    EyeOff,
    GalleryHorizontal,
    HeadphoneOff,
    Headphones,
    LayoutGrid,
    LayoutPanelTop,
    LogOut,
    Maximize,
    Mic,
    MicOff,
    MonitorCog,
    PhoneOff,
    PictureInPicture2,
    Pin,
    Play,
    RefreshCw,
    ScreenShare,
    Server,
    Settings,
    Shield,
    Unplug,
    User,
    UserPlus,
    Video,
    Volume2,
    VolumeX,
    X,
}

impl Icon {
    /// Every icon.
    #[cfg(test)]
    const ALL: [Self; 31] = [
        Self::AudioLines,
        Self::Bell,
        Self::ChevronDown,
        Self::Eye,
        Self::EyeOff,
        Self::GalleryHorizontal,
        Self::HeadphoneOff,
        Self::Headphones,
        Self::LayoutGrid,
        Self::LayoutPanelTop,
        Self::LogOut,
        Self::Maximize,
        Self::Mic,
        Self::MicOff,
        Self::MonitorCog,
        Self::PhoneOff,
        Self::PictureInPicture2,
        Self::Pin,
        Self::Play,
        Self::RefreshCw,
        Self::ScreenShare,
        Self::Server,
        Self::Settings,
        Self::Shield,
        Self::Unplug,
        Self::User,
        Self::UserPlus,
        Self::Video,
        Self::Volume2,
        Self::VolumeX,
        Self::X,
    ];

    const fn svg(self) -> &'static [u8] {
        match self {
            Self::AudioLines => include_bytes!("../../assets/icons/audio-lines.svg"),
            Self::Bell => include_bytes!("../../assets/icons/bell.svg"),
            Self::ChevronDown => include_bytes!("../../assets/icons/chevron-down.svg"),
            Self::Eye => include_bytes!("../../assets/icons/eye.svg"),
            Self::EyeOff => include_bytes!("../../assets/icons/eye-off.svg"),
            Self::GalleryHorizontal => include_bytes!("../../assets/icons/gallery-horizontal.svg"),
            Self::HeadphoneOff => include_bytes!("../../assets/icons/headphone-off.svg"),
            Self::Headphones => include_bytes!("../../assets/icons/headphones.svg"),
            Self::LayoutGrid => include_bytes!("../../assets/icons/layout-grid.svg"),
            Self::LayoutPanelTop => include_bytes!("../../assets/icons/layout-panel-top.svg"),
            Self::LogOut => include_bytes!("../../assets/icons/log-out.svg"),
            Self::Maximize => include_bytes!("../../assets/icons/maximize.svg"),
            Self::Mic => include_bytes!("../../assets/icons/mic.svg"),
            Self::MicOff => include_bytes!("../../assets/icons/mic-off.svg"),
            Self::MonitorCog => include_bytes!("../../assets/icons/monitor-cog.svg"),
            Self::PhoneOff => include_bytes!("../../assets/icons/phone-off.svg"),
            Self::PictureInPicture2 => {
                include_bytes!("../../assets/icons/picture-in-picture-2.svg")
            }
            Self::Pin => include_bytes!("../../assets/icons/pin.svg"),
            Self::Play => include_bytes!("../../assets/icons/play.svg"),
            Self::RefreshCw => include_bytes!("../../assets/icons/refresh-cw.svg"),
            Self::ScreenShare => include_bytes!("../../assets/icons/screen-share.svg"),
            Self::Server => include_bytes!("../../assets/icons/server.svg"),
            Self::Settings => include_bytes!("../../assets/icons/settings.svg"),
            Self::Shield => include_bytes!("../../assets/icons/shield.svg"),
            Self::Unplug => include_bytes!("../../assets/icons/unplug.svg"),
            Self::User => include_bytes!("../../assets/icons/user.svg"),
            Self::UserPlus => include_bytes!("../../assets/icons/user-plus.svg"),
            Self::Video => include_bytes!("../../assets/icons/video.svg"),
            Self::Volume2 => include_bytes!("../../assets/icons/volume-2.svg"),
            Self::VolumeX => include_bytes!("../../assets/icons/volume-x.svg"),
            Self::X => include_bytes!("../../assets/icons/x.svg"),
        }
    }
}

/// `icon`, `size` pixels square, drawn in `color`.
pub(super) fn icon<'a>(icon: Icon, size: f32, color: Color) -> Svg<'a> {
    svg(svg::Handle::from_memory(icon.svg()))
        .width(size)
        .height(size)
        .style(move |_, _| svg::Style { color: Some(color) })
}

#[cfg(test)]
mod tests {
    use super::Icon;

    #[test]
    fn icons_are_tintable_svgs() {
        for icon in Icon::ALL {
            let svg = std::str::from_utf8(icon.svg()).unwrap();
            assert!(svg.trim_start().starts_with("<svg"), "{icon:?}");
            assert!(svg.contains(r#"stroke="currentColor""#), "{icon:?}");
        }
    }
}
