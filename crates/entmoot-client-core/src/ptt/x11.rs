//! Global Push-to-Talk for X11 sessions, where the `GlobalShortcuts` portal is often missing.
//!
//! Like the Windows poller, a background thread polls the X server's keyboard and pointer state,
//! so no key is grabbed and other apps still see every press. This is never used on Wayland:
//! there, X11 clients only see input while one of their own windows has focus.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use thiserror::Error;
use tracing::{info, warn};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ConnectionError, ReplyError};
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, Keycode, Keysym, Window};
use x11rb::rust_connection::RustConnection;

use super::PttKey;

const POLL_INTERVAL: Duration = Duration::from_millis(15);

// Keysyms from `X11/keysymdef.h`.
const XK_GRAVE: Keysym = 0x0060;
const XK_ISO_LEVEL3_SHIFT: Keysym = 0xfe03;
const XK_CONTROL_R: Keysym = 0xffe4;
const XK_CAPS_LOCK: Keysym = 0xffe5;
const XK_ALT_R: Keysym = 0xffea;

/// Why the X11 Push-to-Talk poller could not start or keep running.
#[derive(Debug, Error)]
pub(super) enum X11PttError {
    /// `$DISPLAY` is unset or the X server refused the connection.
    #[error("cannot connect to the X server: {0}")]
    Connect(#[from] ConnectError),
    /// The connection to the X server broke.
    #[error("X11 connection failed: {0}")]
    Connection(#[from] ConnectionError),
    /// The X server answered a request with an error.
    #[error("X11 request failed: {0}")]
    Request(#[from] ReplyError),
    /// Mouse buttons 8 and 9 are only visible through XInput 2.
    #[error("the X server lacks XInput 2, which mouse side buttons need")]
    NoXInput2,
    /// XInput 2 lists no master pointer to read mouse buttons from.
    #[error("the X server has no master pointer device")]
    NoMasterPointer,
    /// No keycode produces any of the key's keysyms in the current keyboard mapping.
    #[error("no key produces {0} in the current keyboard layout")]
    KeyNotInLayout(&'static str),
    /// The polling thread could not be spawned.
    #[error("cannot spawn the X11 PTT thread: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Background thread polling the X server for the Push-to-Talk key; stops when dropped.
pub(super) struct X11PttPoller {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl X11PttPoller {
    /// Connects to `$DISPLAY` and starts polling for `key`, calling `on_state(true)` on press and
    /// `on_state(false)` on release. Returns the poller and a description of the binding.
    ///
    /// Blocks on X server round trips, so call it off the async runtime.
    pub(super) fn start(
        key: PttKey,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> Result<(Self, String), X11PttError> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let mut watch = Watch::new(&conn, root, key)?;
        // One poll up front so setup errors surface here instead of in the thread.
        let mut was_pressed = watch.pressed(&conn)?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);
        let thread = std::thread::Builder::new()
            .name("entmoot-x11-ptt".to_string())
            .spawn(move || {
                if was_pressed {
                    on_state(true);
                }
                while !worker_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(POLL_INTERVAL);
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match watch.pressed(&conn) {
                        Ok(pressed) if pressed != was_pressed => {
                            was_pressed = pressed;
                            on_state(pressed);
                        }
                        Ok(_) => {}
                        Err(e) => {
                            warn!(error = %e, "X11 global PTT stopped polling");
                            break;
                        }
                    }
                }
                if was_pressed {
                    on_state(false);
                }
            })?;

        let binding = format!("X11 Global: {}", key.label());
        info!(%binding, "started X11 global PTT poller");
        Ok((
            Self {
                stop_flag,
                thread: Some(thread),
            },
            binding,
        ))
    }
}

impl Drop for X11PttPoller {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped X11 global PTT poller");
    }
}

/// The input state one [`PttKey`] is read from.
enum Watch {
    /// Keys whose keysyms include any of `keysyms`, re-resolved when the keyboard mapping
    /// changes. Several keysyms because layouts differ: AltGr layouts make Right Alt
    /// `ISO_Level3_Shift` instead of `Alt_R`.
    Keys {
        keysyms: &'static [Keysym],
        keycodes: Vec<Keycode>,
    },
    /// An X pointer button (8 = back, 9 = forward) on a master pointer, whose button state
    /// combines every mouse attached to it.
    Button {
        button: u8,
        device: xinput::DeviceId,
        root: Window,
    },
}

impl Watch {
    fn new(conn: &RustConnection, root: Window, key: PttKey) -> Result<Self, X11PttError> {
        let keysyms: &'static [Keysym] = match key {
            PttKey::RightControl => &[XK_CONTROL_R],
            PttKey::RightAlt => &[XK_ALT_R, XK_ISO_LEVEL3_SHIFT],
            PttKey::Grave => &[XK_GRAVE],
            PttKey::CapsLock => &[XK_CAPS_LOCK],
            PttKey::Mouse4 => return Self::button(conn, root, 8),
            PttKey::Mouse5 => return Self::button(conn, root, 9),
        };
        let keycodes = keycodes_for(conn, keysyms)?;
        if keycodes.is_empty() {
            return Err(X11PttError::KeyNotInLayout(key.label()));
        }
        Ok(Self::Keys { keysyms, keycodes })
    }

    fn button(conn: &RustConnection, root: Window, button: u8) -> Result<Self, X11PttError> {
        if conn
            .extension_information(xinput::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Err(X11PttError::NoXInput2);
        }
        // XI2 requests are refused until the client has announced the version it speaks.
        let version = conn.xinput_xi_query_version(2, 0)?.reply()?;
        if version.major_version < 2 {
            return Err(X11PttError::NoXInput2);
        }
        // The client pointer is only "set" once a client picks one; until then (the usual case
        // with a single mouse) it reads as device 0, so take the first master pointer instead.
        let client_pointer = conn.xinput_xi_get_client_pointer(x11rb::NONE)?.reply()?;
        let device = if client_pointer.set && client_pointer.deviceid != 0 {
            client_pointer.deviceid
        } else {
            conn.xinput_xi_query_device(xinput::Device::ALL_MASTER)?
                .reply()?
                .infos
                .iter()
                .find(|info| info.type_ == xinput::DeviceType::MASTER_POINTER)
                .map(|info| info.deviceid)
                .ok_or(X11PttError::NoMasterPointer)?
        };
        Ok(Self::Button {
            button,
            device,
            root,
        })
    }

    /// Whether the key or button is held right now.
    fn pressed(&mut self, conn: &RustConnection) -> Result<bool, X11PttError> {
        // The server sends `MappingNotify` to every client when the keyboard mapping changes,
        // e.g. after `setxkbmap`, which can move the keysyms to other keycodes.
        while let Some(event) = conn.poll_for_event()? {
            if let (Event::MappingNotify(_), Self::Keys { keysyms, keycodes }) =
                (&event, &mut *self)
            {
                *keycodes = keycodes_for(conn, keysyms)?;
            }
        }
        match self {
            Self::Keys { keycodes, .. } => {
                let keys = conn.query_keymap()?.reply()?.keys;
                Ok(keycodes.iter().any(|&kc| key_bit(&keys, kc)))
            }
            Self::Button {
                button,
                device,
                root,
            } => {
                let reply = conn.xinput_xi_query_pointer(*root, *device)?.reply()?;
                Ok(button_bit(&reply.buttons, *button))
            }
        }
    }
}

/// Keycodes whose keysym list contains any of `keysyms` in the current keyboard mapping.
fn keycodes_for(conn: &RustConnection, keysyms: &[Keysym]) -> Result<Vec<Keycode>, X11PttError> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let count = max.saturating_sub(min).saturating_add(1);
    let mapping = conn.get_keyboard_mapping(min, count)?.reply()?;
    let per_keycode = usize::from(mapping.keysyms_per_keycode);
    if per_keycode == 0 {
        return Ok(Vec::new());
    }
    Ok(mapping
        .keysyms
        .chunks(per_keycode)
        .zip(min..=max)
        .filter(|(syms, _)| syms.iter().any(|s| keysyms.contains(s)))
        .map(|(_, keycode)| keycode)
        .collect())
}

/// Reads `keycode` from a `QueryKeymap` bit vector.
fn key_bit(keys: &[u8; 32], keycode: Keycode) -> bool {
    keys[usize::from(keycode / 8)] & (1 << (keycode % 8)) != 0
}

/// Reads `button` from an `XIQueryPointer` button mask.
fn button_bit(buttons: &[u32], button: u8) -> bool {
    buttons
        .get(usize::from(button / 32))
        .is_some_and(|word| word & (1 << (button % 32)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_and_button_bits_are_read_from_the_right_positions() {
        let mut keys = [0u8; 32];
        keys[105 / 8] |= 1 << (105 % 8);
        assert!(key_bit(&keys, 105));
        assert!(!key_bit(&keys, 104));
        assert!(!key_bit(&keys, 255));

        assert!(button_bit(&[1 << 8], 8));
        assert!(!button_bit(&[1 << 8], 9));
        assert!(!button_bit(&[], 8));
        assert!(button_bit(&[0, 1 << 1], 33));
    }
}
