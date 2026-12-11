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
    Copy,
    Eye,
    EyeOff,
    GalleryHorizontal,
    HeadphoneOff,
    Headphones,
    LayoutGrid,
    LayoutPanelTop,
    Lock,
    LogOut,
    Maximize,
    Mic,
    MicOff,
    MonitorCog,
    Pencil,
    PhoneOff,
    PictureInPicture2,
    Pin,
    Play,
    Plus,
    RefreshCw,
    Reply,
    ScreenShare,
    Server,
    Settings,
    Shield,
    SmilePlus,
    Trash2,
    Unplug,
    User,
    UserPlus,
    Users,
    Video,
    Volume2,
    VolumeX,
    X,
}

impl Icon {
    /// Every icon.
    #[cfg(test)]
    const ALL: [Self; 39] = [
        Self::AudioLines,
        Self::Bell,
        Self::ChevronDown,
        Self::Copy,
        Self::Eye,
        Self::EyeOff,
        Self::GalleryHorizontal,
        Self::HeadphoneOff,
        Self::Headphones,
        Self::LayoutGrid,
        Self::LayoutPanelTop,
        Self::Lock,
        Self::LogOut,
        Self::Maximize,
        Self::Mic,
        Self::MicOff,
        Self::MonitorCog,
        Self::Pencil,
        Self::PhoneOff,
        Self::PictureInPicture2,
        Self::Pin,
        Self::Play,
        Self::Plus,
        Self::RefreshCw,
        Self::Reply,
        Self::ScreenShare,
        Self::Server,
        Self::Settings,
        Self::Shield,
        Self::SmilePlus,
        Self::Trash2,
        Self::Unplug,
        Self::User,
        Self::UserPlus,
        Self::Users,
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
            Self::Copy => include_bytes!("../../assets/icons/copy.svg"),
            Self::Eye => include_bytes!("../../assets/icons/eye.svg"),
            Self::EyeOff => include_bytes!("../../assets/icons/eye-off.svg"),
            Self::GalleryHorizontal => include_bytes!("../../assets/icons/gallery-horizontal.svg"),
            Self::HeadphoneOff => include_bytes!("../../assets/icons/headphone-off.svg"),
            Self::Headphones => include_bytes!("../../assets/icons/headphones.svg"),
            Self::LayoutGrid => include_bytes!("../../assets/icons/layout-grid.svg"),
            Self::LayoutPanelTop => include_bytes!("../../assets/icons/layout-panel-top.svg"),
            Self::Lock => include_bytes!("../../assets/icons/lock.svg"),
            Self::LogOut => include_bytes!("../../assets/icons/log-out.svg"),
            Self::Maximize => include_bytes!("../../assets/icons/maximize.svg"),
            Self::Mic => include_bytes!("../../assets/icons/mic.svg"),
            Self::MicOff => include_bytes!("../../assets/icons/mic-off.svg"),
            Self::MonitorCog => include_bytes!("../../assets/icons/monitor-cog.svg"),
            Self::Pencil => include_bytes!("../../assets/icons/pencil.svg"),
            Self::PhoneOff => include_bytes!("../../assets/icons/phone-off.svg"),
            Self::PictureInPicture2 => {
                include_bytes!("../../assets/icons/picture-in-picture-2.svg")
            }
            Self::Pin => include_bytes!("../../assets/icons/pin.svg"),
            Self::Play => include_bytes!("../../assets/icons/play.svg"),
            Self::Plus => include_bytes!("../../assets/icons/plus.svg"),
            Self::RefreshCw => include_bytes!("../../assets/icons/refresh-cw.svg"),
            Self::Reply => include_bytes!("../../assets/icons/reply.svg"),
            Self::ScreenShare => include_bytes!("../../assets/icons/screen-share.svg"),
            Self::Server => include_bytes!("../../assets/icons/server.svg"),
            Self::Settings => include_bytes!("../../assets/icons/settings.svg"),
            Self::Shield => include_bytes!("../../assets/icons/shield.svg"),
            Self::SmilePlus => include_bytes!("../../assets/icons/smile-plus.svg"),
            Self::Trash2 => include_bytes!("../../assets/icons/trash-2.svg"),
            Self::Unplug => include_bytes!("../../assets/icons/unplug.svg"),
            Self::User => include_bytes!("../../assets/icons/user.svg"),
            Self::UserPlus => include_bytes!("../../assets/icons/user-plus.svg"),
            Self::Users => include_bytes!("../../assets/icons/users.svg"),
            Self::Video => include_bytes!("../../assets/icons/video.svg"),
            Self::Volume2 => include_bytes!("../../assets/icons/volume-2.svg"),
            Self::VolumeX => include_bytes!("../../assets/icons/volume-x.svg"),
            Self::X => include_bytes!("../../assets/icons/x.svg"),
        }
    }
}

/// `icon`, `size` pixels square, drawn in `color`.
pub(super) fn icon<'a>(icon: Icon, size: f32, color: Color) -> Svg<'a> {
    icon_with_hover(icon, size, color, color)
}

/// `icon`, `size` pixels square, drawn in `color`, or in `hovered` while the cursor is over it.
pub(super) fn icon_with_hover<'a>(icon: Icon, size: f32, color: Color, hovered: Color) -> Svg<'a> {
    svg(svg::Handle::from_memory(icon.svg()))
        .width(size)
        .height(size)
        .style(move |_, status| svg::Style {
            color: Some(match status {
                svg::Status::Hovered => hovered,
                svg::Status::Idle => color,
            }),
        })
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
