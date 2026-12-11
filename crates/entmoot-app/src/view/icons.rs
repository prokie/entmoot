//! Monochrome [Lucide](https://lucide.dev) icons (ISC license, see `assets/icons/LICENSE`),
//! tinted when drawn.

use iced::Color;
use iced::widget::{Svg, svg};

/// An icon embedded from `assets/icons`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Icon {
    AudioLines,
    ChevronDown,
    HeadphoneOff,
    Headphones,
    LogOut,
    Mic,
    MicOff,
    Server,
    Settings,
    Unplug,
    UserPlus,
}

impl Icon {
    const fn svg(self) -> &'static [u8] {
        match self {
            Self::AudioLines => include_bytes!("../../assets/icons/audio-lines.svg"),
            Self::ChevronDown => include_bytes!("../../assets/icons/chevron-down.svg"),
            Self::HeadphoneOff => include_bytes!("../../assets/icons/headphone-off.svg"),
            Self::Headphones => include_bytes!("../../assets/icons/headphones.svg"),
            Self::LogOut => include_bytes!("../../assets/icons/log-out.svg"),
            Self::Mic => include_bytes!("../../assets/icons/mic.svg"),
            Self::MicOff => include_bytes!("../../assets/icons/mic-off.svg"),
            Self::Server => include_bytes!("../../assets/icons/server.svg"),
            Self::Settings => include_bytes!("../../assets/icons/settings.svg"),
            Self::Unplug => include_bytes!("../../assets/icons/unplug.svg"),
            Self::UserPlus => include_bytes!("../../assets/icons/user-plus.svg"),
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
        for icon in [
            Icon::AudioLines,
            Icon::ChevronDown,
            Icon::HeadphoneOff,
            Icon::Headphones,
            Icon::LogOut,
            Icon::Mic,
            Icon::MicOff,
            Icon::Server,
            Icon::Settings,
            Icon::Unplug,
            Icon::UserPlus,
        ] {
            let svg = std::str::from_utf8(icon.svg()).unwrap();
            assert!(svg.trim_start().starts_with("<svg"), "{icon:?}");
            assert!(svg.contains(r#"stroke="currentColor""#), "{icon:?}");
        }
    }
}
