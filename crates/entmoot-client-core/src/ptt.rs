//! Cross-platform global Push-to-Talk hotkey listener.
//!
//! - **Linux Wayland**: Uses XDG Desktop Portal `GlobalShortcuts` (`ashpd 0.13`) so global PTT
//!   works across KDE Plasma, GNOME, and Hyprland without insecure X11 key sniffing.
//! - **Linux X11**: Polls the X server's key and pointer state on a lightweight thread (see
//!   `x11`), falling back to the portal if that fails.
//! - **Windows**: Polls Win32 `GetAsyncKeyState` on a lightweight thread so PTT works reliably
//!   even inside fullscreen DirectX/Vulkan games without installing global hooks.

#[cfg(all(feature = "global-ptt", target_os = "linux"))]
mod x11;

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
#[cfg(all(
    feature = "global-ptt",
    any(target_os = "linux", target_os = "windows")
))]
use tracing::{info, warn};

/// User-selectable Push-to-Talk trigger key preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PttKey {
    /// Right Control key.
    #[default]
    RightControl,
    /// Right Alt / AltGr key.
    RightAlt,
    /// Backtick / Grave accent key.
    Grave,
    /// Caps Lock key.
    CapsLock,
    /// Mouse side button 4 (Back).
    Mouse4,
    /// Mouse side button 5 (Forward).
    Mouse5,
}

impl PttKey {
    /// All supported PTT key presets in display order.
    pub const ALL: &'static [Self] = &[
        Self::RightControl,
        Self::RightAlt,
        Self::Grave,
        Self::CapsLock,
        Self::Mouse4,
        Self::Mouse5,
    ];

    /// Human-readable label shown in Settings dropdowns.
    pub const fn label(self) -> &'static str {
        match self {
            Self::RightControl => "Right Ctrl",
            Self::RightAlt => "Right Alt",
            Self::Grave => "` (Grave / Tilde)",
            Self::CapsLock => "Caps Lock",
            Self::Mouse4 => "Mouse 4 (Back)",
            Self::Mouse5 => "Mouse 5 (Forward)",
        }
    }

    /// Preferred XDG Shortcuts specification hint sent to the Wayland GlobalShortcuts portal.
    #[cfg(all(feature = "global-ptt", target_os = "linux"))]
    pub(crate) const fn wayland_preferred_trigger(self) -> &'static str {
        match self {
            Self::RightControl => "Control_R",
            Self::RightAlt => "Alt_R",
            Self::Grave => "grave",
            Self::CapsLock => "Caps_Lock",
            Self::Mouse4 | Self::Mouse5 => "CTRL+ALT+SPACE",
        }
    }

    /// Win32 Virtual-Key code polled via `GetAsyncKeyState`.
    #[cfg(all(feature = "global-ptt", target_os = "windows"))]
    pub(crate) const fn windows_vk(self) -> i32 {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            VK_CAPITAL, VK_OEM_3, VK_RCONTROL, VK_RMENU, VK_XBUTTON1, VK_XBUTTON2,
        };
        match self {
            Self::RightControl => VK_RCONTROL as i32,
            Self::RightAlt => VK_RMENU as i32,
            Self::Grave => VK_OEM_3 as i32,
            Self::CapsLock => VK_CAPITAL as i32,
            Self::Mouse4 => VK_XBUTTON1 as i32,
            Self::Mouse5 => VK_XBUTTON2 as i32,
        }
    }
}

impl fmt::Display for PttKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Live status of the OS global Push-to-Talk hotkey integration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PttStatus {
    /// Push-to-Talk mode is not currently selected.
    #[default]
    Inactive,
    /// Global OS hotkey is bound and actively monitoring key press/release.
    Active {
        /// Human-readable description of the active binding (e.g. from Wayland portal or Win32).
        binding: String,
    },
    /// OS global shortcut portal is unavailable; UI falls back to in-window hold-to-talk.
    FallbackInApp {
        /// Diagnostic explanation for Settings display.
        reason: String,
    },
}

/// Running OS global Push-to-Talk listener; dropping it releases the hotkey session/thread.
pub struct GlobalPttListener {
    #[cfg(all(feature = "global-ptt", target_os = "linux"))]
    linux: LinuxPtt,
    #[cfg(all(feature = "global-ptt", target_os = "windows"))]
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(all(feature = "global-ptt", target_os = "windows"))]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl fmt::Debug for GlobalPttListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(all(feature = "global-ptt", target_os = "linux"))]
        let backend = match &self.linux {
            LinuxPtt::Portal { .. } => "wayland-portal",
            LinuxPtt::X11 { .. } => "x11",
        };
        #[cfg(all(feature = "global-ptt", target_os = "windows"))]
        let backend = "win32";
        #[cfg(not(all(
            feature = "global-ptt",
            any(target_os = "linux", target_os = "windows")
        )))]
        let backend = "disabled";
        f.debug_struct("GlobalPttListener")
            .field("backend", &backend)
            .finish()
    }
}

impl GlobalPttListener {
    /// Attempts to register a global OS Push-to-Talk hotkey for `key`, invoking `on_state(true)`
    /// on key down and `on_state(false)` on key up.
    pub async fn start(
        key: PttKey,
        on_state: Arc<dyn Fn(bool) + Send + Sync>,
    ) -> (Option<Self>, PttStatus) {
        #[cfg(all(feature = "global-ptt", target_os = "linux"))]
        {
            start_linux(key, on_state).await
        }
        #[cfg(all(feature = "global-ptt", target_os = "windows"))]
        {
            start_windows_poller(key, on_state)
        }
        #[cfg(not(all(
            feature = "global-ptt",
            any(target_os = "linux", target_os = "windows")
        )))]
        {
            let _ = (key, on_state);
            let reason = if cfg!(feature = "global-ptt") {
                "Global PTT is only implemented on Linux and Windows"
            } else {
                "Global PTT support is disabled in this build"
            };
            (
                None,
                PttStatus::FallbackInApp {
                    reason: reason.into(),
                },
            )
        }
    }
}

impl Drop for GlobalPttListener {
    fn drop(&mut self) {
        // The X11 poller stops its thread in its own `Drop`.
        #[cfg(all(feature = "global-ptt", target_os = "linux"))]
        if let LinuxPtt::Portal { stop_tx } = &mut self.linux {
            if let Some(tx) = stop_tx.take() {
                let _ = tx.send(());
            }
            info!("stopped Linux GlobalShortcuts PTT listener");
        }
        #[cfg(all(feature = "global-ptt", target_os = "windows"))]
        {
            self.stop_flag
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            info!("stopped Windows Win32 PTT listener");
        }
    }
}

#[cfg(all(feature = "global-ptt", target_os = "linux"))]
enum LinuxPtt {
    /// Signals the `GlobalShortcuts` portal task to release PTT and close its D-Bus session.
    Portal {
        stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    },
    /// X11 key and pointer state poller, held only to keep it running.
    X11 { _poller: x11::X11PttPoller },
}

/// True in an X11 session. X11 clients can't see global input under Wayland (via XWayland).
#[cfg(all(feature = "global-ptt", target_os = "linux"))]
fn is_x11_session() -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    set("DISPLAY") && !set("WAYLAND_DISPLAY")
}

/// Uses the X11 poller in X11 sessions and the `GlobalShortcuts` portal otherwise, or when the
/// X11 poller fails.
#[cfg(all(feature = "global-ptt", target_os = "linux"))]
async fn start_linux(
    key: PttKey,
    on_state: Arc<dyn Fn(bool) + Send + Sync>,
) -> (Option<GlobalPttListener>, PttStatus) {
    if !is_x11_session() {
        return start_linux_portal(key, on_state).await;
    }

    let x11_on_state = Arc::clone(&on_state);
    let x11_error = match tokio::task::spawn_blocking(move || {
        x11::X11PttPoller::start(key, x11_on_state)
    })
    .await
    {
        Ok(Ok((poller, binding))) => {
            return (
                Some(GlobalPttListener {
                    linux: LinuxPtt::X11 { _poller: poller },
                }),
                PttStatus::Active { binding },
            );
        }
        Ok(Err(e)) => e.to_string(),
        Err(e) => format!("X11 PTT setup task failed: {e}"),
    };
    warn!(error = %x11_error, "X11 global PTT unavailable; trying the GlobalShortcuts portal");

    match start_linux_portal(key, on_state).await {
        (listener, PttStatus::FallbackInApp { reason }) => (
            listener,
            PttStatus::FallbackInApp {
                reason: format!("X11: {x11_error}. {reason}"),
            },
        ),
        started => started,
    }
}

#[cfg(all(feature = "global-ptt", target_os = "linux"))]
async fn start_linux_portal(
    key: PttKey,
    on_state: Arc<dyn Fn(bool) + Send + Sync>,
) -> (Option<GlobalPttListener>, PttStatus) {
    use ashpd::desktop::CreateSessionOptions;
    use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
    use futures_util::StreamExt;

    const SHORTCUT_ID: &str = "push-to-talk";

    let setup = async {
        let proxy = GlobalShortcuts::new().await?;
        let session = proxy
            .create_session(CreateSessionOptions::default())
            .await?;
        let shortcut = NewShortcut::new(SHORTCUT_ID, "Entmoot Push-to-Talk")
            .preferred_trigger(key.wayland_preferred_trigger());
        let bound = proxy
            .bind_shortcuts(&session, &[shortcut], None, BindShortcutsOptions::default())
            .await?
            .response()?;
        let trigger_desc = bound
            .shortcuts()
            .iter()
            .find(|s| s.id() == SHORTCUT_ID)
            .map(|s| s.trigger_description().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| key.label().to_string());

        let activated = proxy.receive_activated().await?;
        let deactivated = proxy.receive_deactivated().await?;
        Ok::<_, ashpd::Error>((proxy, session, trigger_desc, activated, deactivated))
    }
    .await;

    match setup {
        Ok((proxy, session, trigger_desc, mut activated, mut deactivated)) => {
            let session_path = toml::Value::try_from(&session)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned));
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            info!(binding = %trigger_desc, "bound Wayland GlobalShortcuts PTT hotkey");
            tokio::spawn(async move {
                // Keep `proxy` alive while the subscription runs, and close `session` cleanly on exit.
                let _keep_alive = proxy;
                let mut pressed = false;
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        ev = activated.next() => {
                            let Some(ev) = ev else { break; };
                            if ev.shortcut_id() == SHORTCUT_ID
                                && session_path
                                    .as_deref()
                                    .is_none_or(|p| ev.session_handle().as_str() == p)
                            {
                                pressed = true;
                                on_state(true);
                            }
                        }
                        ev = deactivated.next() => {
                            let Some(ev) = ev else { break; };
                            if ev.shortcut_id() == SHORTCUT_ID
                                && session_path
                                    .as_deref()
                                    .is_none_or(|p| ev.session_handle().as_str() == p)
                            {
                                pressed = false;
                                on_state(false);
                            }
                        }
                    }
                }
                if pressed {
                    on_state(false);
                }
                if let Err(e) = session.close().await {
                    warn!(error = %e, "failed to close Wayland GlobalShortcuts session");
                }
            });

            (
                Some(GlobalPttListener {
                    linux: LinuxPtt::Portal {
                        stop_tx: Some(stop_tx),
                    },
                }),
                PttStatus::Active {
                    binding: format!("Wayland Portal: {trigger_desc}"),
                },
            )
        }
        Err(e) => {
            warn!(error = %e, "Wayland GlobalShortcuts portal unavailable; using in-app PTT fallback");
            (
                None,
                PttStatus::FallbackInApp {
                    reason: format!(
                        "Portal unavailable ({e}); hold PTT button or Right Ctrl in app"
                    ),
                },
            )
        }
    }
}

#[cfg(all(feature = "global-ptt", target_os = "windows"))]
fn start_windows_poller(
    key: PttKey,
    on_state: Arc<dyn Fn(bool) + Send + Sync>,
) -> (Option<GlobalPttListener>, PttStatus) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop_flag);
    let vk = key.windows_vk();

    let thread = std::thread::Builder::new()
        .name("entmoot-win32-ptt".to_string())
        .spawn(move || {
            let mut was_pressed = false;
            while !worker_stop.load(Ordering::Relaxed) {
                // SAFETY: `GetAsyncKeyState` is a stateless Win32 query taking a VK code.
                let state = unsafe { GetAsyncKeyState(vk) };
                let pressed = (state as u16 & 0x8000) != 0;
                if pressed != was_pressed {
                    was_pressed = pressed;
                    on_state(pressed);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            if was_pressed {
                on_state(false);
            }
        });

    match thread {
        Ok(handle) => {
            let binding = format!("Win32 Global: {}", key.label());
            info!(%binding, "started Windows global PTT poller");
            (
                Some(GlobalPttListener {
                    stop_flag,
                    thread: Some(handle),
                }),
                PttStatus::Active { binding },
            )
        }
        Err(e) => {
            warn!(error = %e, "failed to spawn Win32 PTT thread");
            (
                None,
                PttStatus::FallbackInApp {
                    reason: format!("Win32 poller failed: {e}"),
                },
            )
        }
    }
}
