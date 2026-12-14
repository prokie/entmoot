//! Closing the main window to the system tray.

use super::{connected_app, watching};
use crate::tray::TrayEvent;
use crate::{FullscreenState, Message};

#[test]
fn closing_the_main_window_hides_it_in_the_tray_until_quit() {
    let mut app = connected_app();
    let main = app.main_window;
    assert!(!app.tray_ready, "there is no tray until its icon shows");

    let _ = app.update(Message::Tray(TrayEvent::Ready));
    assert!(app.tray_ready);

    let _ = app.update(watching(7));
    let _ = app.update(Message::ToggleStreamFullscreen(7));
    assert_eq!(
        app.fullscreen,
        Some(FullscreenState {
            track_id: 7,
            window: main
        })
    );
    let _ = app.update(Message::WindowCloseRequested(main));
    assert!(
        !app.shutting_down,
        "the main window hides rather than quits"
    );
    assert_eq!(app.fullscreen, None, "hiding leaves fullscreen");

    let _ = app.update(Message::Tray(TrayEvent::Show));
    assert!(!app.shutting_down);

    let _ = app.update(Message::Tray(TrayEvent::Quit));
    assert!(app.shutting_down, "quitting from the tray shuts down");
}
