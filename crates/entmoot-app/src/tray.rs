//! The system tray icon. While it shows, closing the main window hides the window there instead
//! of quitting Entmoot: clicking the icon shows the window again, and its menu can quit.
//!
//! Only Windows has a tray icon so far. Elsewhere nothing reports one, so closing the main
//! window still quits.

/// What the tray icon asks of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    not(target_os = "windows"),
    allow(dead_code, reason = "only Windows has a tray icon so far")
)]
pub(crate) enum TrayEvent {
    /// The icon is in the tray, so closing the main window can hide it there.
    Ready,
    /// Show the main window: the icon was clicked, `Open Entmoot` was picked from its menu, or
    /// Entmoot was started again with the same profile.
    Show,
    /// `Quit Entmoot` was picked from the icon's menu.
    Quit,
}

/// Asks an Entmoot already running with this profile to show its window, and returns whether
/// there was one. Closing the window leaves Entmoot running in the tray, so starting it again
/// should bring that one back rather than sign in a second time.
pub(crate) fn show_running_instance() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::show_running_instance()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

#[cfg(target_os = "windows")]
pub(crate) use windows::events;

#[cfg(target_os = "windows")]
mod windows {
    use std::cell::{Cell, RefCell};
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{Arc, Mutex, PoisonError};
    use std::{mem, ptr, thread};

    use iced::futures::{Stream, stream};
    use tokio::sync::mpsc;
    use tracing::{info, warn};
    use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION,
        NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetMessageW,
        GetSystemMetrics, GetWindowThreadProcessId, HICON, IDI_APPLICATION, IMAGE_ICON,
        LR_DEFAULTCOLOR, LoadIconW, LoadImageW, MF_SEPARATOR, MF_STRING, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON,
        SendMessageW, SetForegroundWindow, SetMenuDefaultItem, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU,
        WM_DESTROY, WM_NULL, WNDCLASSW,
    };

    use super::TrayEvent;
    use crate::profile_store;

    /// Window class of the hidden window that owns the icon and receives its clicks.
    const CLASS_NAME: &str = "EntmootTray";
    /// The icon's ID among those of its window (it has one).
    const ICON_ID: u32 = 1;
    /// Sent by the shell when the icon is clicked or opens its menu.
    const WM_TRAY_ICON: u32 = WM_APP + 1;
    /// Posted by a second launch of Entmoot with the same profile, to show this one instead.
    const WM_SHOW_RUNNING: u32 = WM_APP + 2;
    /// The icon was selected with the keyboard (Space or Enter).
    const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;
    const MENU_OPEN: usize = 1;
    const MENU_QUIT: usize = 2;
    /// ID of the application icon that `build.rs` embeds in the executable.
    const APP_ICON_RESOURCE: u16 = 1;

    thread_local! {
        /// Where the tray thread's window procedure sends what the icon asks for.
        static EVENTS: RefCell<Option<mpsc::UnboundedSender<TrayEvent>>> =
            const { RefCell::new(None) };
        static ICON: Cell<HICON> = const { Cell::new(ptr::null_mut()) };
        /// Broadcast when Explorer (re)starts, so the icon must be added again.
        static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    }

    /// The tray thread's window, once created, and whether the stream has been dropped.
    #[derive(Default)]
    struct TrayWindow {
        /// The window handle as an integer, so it can cross threads; `0` until it exists.
        hwnd: usize,
        stopped: bool,
    }

    /// Closes the tray thread's window (removing the icon and ending the thread) when the
    /// stream it belongs to is dropped.
    struct CloseOnDrop(Arc<Mutex<TrayWindow>>);

    impl Drop for CloseOnDrop {
        fn drop(&mut self) {
            let hwnd = {
                let mut window = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                window.stopped = true;
                window.hwnd
            };
            if hwnd != 0 {
                // SAFETY: `hwnd` is the tray thread's window; once it is destroyed the call
                // fails harmlessly. Sending rather than posting waits for the icon to go, so a
                // relaunch after an update finds no running instance.
                unsafe { SendMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
            }
        }
    }

    /// Shows the tray icon while the stream runs, yielding what it asks of the app. It runs
    /// its own thread, which owns the icon's window and pumps its messages.
    pub(crate) fn events() -> impl Stream<Item = TrayEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let window = Arc::new(Mutex::new(TrayWindow::default()));
        let close = CloseOnDrop(Arc::clone(&window));
        if let Err(e) = thread::Builder::new()
            .name("entmoot-tray".into())
            .spawn(move || run(tx, &window))
        {
            warn!(error = %e, "failed to start the tray icon thread");
        }
        stream::unfold((rx, close), |(mut rx, close)| async move {
            let event = rx.recv().await?;
            Some((event, (rx, close)))
        })
    }

    pub(super) fn show_running_instance() -> bool {
        let class = wide(CLASS_NAME);
        let name = window_name();
        // SAFETY: `class` and `name` are null-terminated UTF-16 strings that outlive the calls;
        // `pid` is a valid out-pointer.
        unsafe {
            let hwnd = FindWindowW(class.as_ptr(), name.as_ptr());
            if hwnd.is_null() {
                return false;
            }
            // We were just started by the user, so we may bring the other one to the front.
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 {
                AllowSetForegroundWindow(pid);
            }
            PostMessageW(hwnd, WM_SHOW_RUNNING, 0, 0) != 0
        }
    }

    /// The tray window's title, naming the profile, so each profile has its own instance.
    fn window_name() -> Vec<u16> {
        wide(&format!(
            "Entmoot tray ({})",
            profile_store().config_path().display()
        ))
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    /// Creates the icon's hidden window, adds the icon, and pumps the window's messages until
    /// it is closed.
    fn run(tx: mpsc::UnboundedSender<TrayEvent>, window: &Mutex<TrayWindow>) {
        EVENTS.set(Some(tx));
        let class = wide(CLASS_NAME);
        let name = window_name();
        // SAFETY: every pointer passed is null or to a live, null-terminated UTF-16 string or
        // a struct on this stack; the window and icon belong to this thread.
        unsafe {
            let instance = GetModuleHandleW(ptr::null());
            let class_info = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..mem::zeroed()
            };
            // Fails harmlessly when an earlier tray icon of this process registered it.
            RegisterClassW(&class_info);
            // A hidden top-level window rather than a message-only one: only top-level windows
            // hear that Explorer restarted, and a second launch can find them by name.
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            );
            if hwnd.is_null() {
                warn!("failed to create the tray icon's window");
                return;
            }
            {
                let mut state = window.lock().unwrap_or_else(PoisonError::into_inner);
                if state.stopped {
                    DestroyWindow(hwnd);
                    return;
                }
                state.hwnd = hwnd as usize;
            }

            TASKBAR_CREATED.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
            ICON.set(load_icon(instance));
            if add_icon(hwnd) {
                info!("tray icon shown");
                send(TrayEvent::Ready);
            } else {
                // Explorer may not be running yet; the icon is added once it says it started.
                warn!("failed to add the tray icon");
            }

            let mut msg: MSG = mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let icon = ICON.replace(ptr::null_mut());
            if !icon.is_null() {
                DestroyIcon(icon);
            }
        }
        info!("tray icon removed");
    }

    /// The application icon at the tray's size, or the stock one if the executable has none.
    ///
    /// # Safety
    /// `instance` must be this executable's module handle.
    unsafe fn load_icon(instance: HINSTANCE) -> HICON {
        // SAFETY: `APP_ICON_RESOURCE` is an integer resource ID, which `LoadImageW` takes in
        // place of a name; `IDI_APPLICATION` is a stock icon.
        unsafe {
            let icon = LoadImageW(
                instance,
                APP_ICON_RESOURCE as usize as *const u16,
                IMAGE_ICON,
                GetSystemMetrics(SM_CXSMICON),
                GetSystemMetrics(SM_CYSMICON),
                LR_DEFAULTCOLOR,
            );
            if icon.is_null() {
                warn!("failed to load the app icon for the tray; using the stock one");
                LoadIconW(ptr::null_mut(), IDI_APPLICATION)
            } else {
                icon
            }
        }
    }

    fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..NOTIFYICONDATAW::default()
        }
    }

    /// Adds the icon to the tray, returning whether the shell took it.
    fn add_icon(hwnd: HWND) -> bool {
        let mut data = icon_data(hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY_ICON;
        data.hIcon = ICON.get();
        for (dst, src) in data.szTip.iter_mut().zip("Entmoot".encode_utf16()) {
            *dst = src;
        }
        // SAFETY: `data` is a fully initialized `NOTIFYICONDATAW` whose `cbSize` is its size.
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
                return false;
            }
            // Version 4 reports clicks as `NIN_SELECT` and `WM_CONTEXTMENU`, with the icon's
            // position, and handles keyboard selection.
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
        true
    }

    fn remove_icon(hwnd: HWND) {
        let data = icon_data(hwnd);
        // SAFETY: `data` names the icon by its window and ID; removing a missing icon fails
        // harmlessly.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    }

    fn send(event: TrayEvent) {
        EVENTS.with_borrow(|tx| {
            if let Some(tx) = tx {
                let _ = tx.send(event);
            }
        });
    }

    /// Shows the icon's menu at `x`, `y` and acts on what is picked.
    fn show_menu(hwnd: HWND, x: i32, y: i32) {
        let open = wide("Open Entmoot");
        let quit = wide("Quit Entmoot");
        // SAFETY: the menu is created, shown and destroyed here; its item labels outlive it;
        // `hwnd` is this thread's window.
        let picked = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
            AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
            SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
            // The menu only closes on a click elsewhere while our window is in front.
            SetForegroundWindow(hwnd);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                x,
                y,
                0,
                hwnd,
                ptr::null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            picked
        };
        match usize::try_from(picked) {
            Ok(MENU_OPEN) => send(TrayEvent::Show),
            Ok(MENU_QUIT) => send(TrayEvent::Quit),
            _ => {}
        }
    }

    /// Low and high signed 16-bit halves of `value`: the coordinates the shell packs into
    /// `wparam` for icon events.
    fn point_from(value: usize) -> (i32, i32) {
        let x = i32::from(value as u16 as i16);
        let y = i32::from((value >> 16) as u16 as i16);
        (x, y)
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // With version 4, the low word of `lparam` is the event, and `wparam` holds where
            // the icon is.
            WM_TRAY_ICON => match lparam as u32 & 0xFFFF {
                NIN_SELECT | NIN_KEYSELECT => send(TrayEvent::Show),
                WM_CONTEXTMENU => {
                    let (x, y) = point_from(wparam);
                    show_menu(hwnd, x, y);
                }
                _ => {}
            },
            WM_SHOW_RUNNING => send(TrayEvent::Show),
            WM_DESTROY => {
                remove_icon(hwnd);
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
            }
            _ if msg != 0 && msg == TASKBAR_CREATED.get() => {
                if add_icon(hwnd) {
                    info!("tray icon added again after Explorer restarted");
                    send(TrayEvent::Ready);
                }
            }
            // SAFETY: the arguments are those this window procedure was called with.
            _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
        0
    }
}
