//! Embedded Entmoot application icon for window titlebars, taskbars, and in-app branding.

use std::sync::OnceLock;

use iced::widget::image;
use iced::window;

/// Embedded 256×256 RGBA PNG of the Entmoot application icon.
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

struct DecodedIcon {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

fn decoded() -> Option<&'static DecodedIcon> {
    static CACHE: OnceLock<Option<DecodedIcon>> = OnceLock::new();
    CACHE
        .get_or_init(|| match ::image::load_from_memory(APP_ICON_PNG) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (width, height) = rgba.dimensions();
                Some(DecodedIcon {
                    rgba: rgba.into_raw(),
                    width,
                    height,
                })
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to decode embedded app icon PNG");
                None
            }
        })
        .as_ref()
}

/// Returns the Iced [`window::Icon`] used for the main and popout windows.
pub fn window_icon() -> Option<window::Icon> {
    let icon = decoded()?;
    match window::icon::from_rgba(icon.rgba.clone(), icon.width, icon.height) {
        Ok(icon) => Some(icon),
        Err(e) => {
            tracing::error!(error = %e, "failed to build window icon from RGBA pixels");
            None
        }
    }
}

/// Returns an Iced [`image::Handle`] for displaying the Entmoot logo inside the UI.
pub fn brand_handle() -> Option<image::Handle> {
    let icon = decoded()?;
    Some(image::Handle::from_rgba(
        icon.width,
        icon.height,
        icon.rgba.clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_decodes_to_valid_window_icon() {
        let icon = decoded().expect("embedded icon PNG should decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert!(window_icon().is_some());
        assert!(brand_handle().is_some());
    }
}
