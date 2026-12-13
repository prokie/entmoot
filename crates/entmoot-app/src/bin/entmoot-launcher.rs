//! Starts the app, `Entmoot.exe`, from this launcher's folder with the same arguments, then
//! exits.
//!
//! Releases up to 0.2.4 named the app `entmoot-app.exe`. Their updater installs a release only
//! if it has a file of that name, and starts that file once it has. Windows releases ship this
//! launcher under that name, so those installs still update (into `Entmoot.exe`), and shortcuts
//! to `entmoot-app.exe` keep working. It can be dropped from the release package once installs
//! that old are gone.

// Opens no console window, like the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

/// File name of the app next to the launcher.
const APP_EXE: &str = if cfg!(windows) {
    "Entmoot.exe"
} else {
    "Entmoot"
};

fn main() -> ExitCode {
    let app = match app_path() {
        Ok(app) => app,
        Err(e) => return failed(&format!("Entmoot couldn't find its folder: {e}")),
    };
    let started = Command::new(&app)
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match started {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => failed(&format!("Entmoot couldn't start {}: {e}", app.display())),
    }
}

/// The app's path, next to the launcher.
fn app_path() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("the launcher has no folder"))?;
    Ok(dir.join(APP_EXE))
}

/// Says why the app didn't start, in a dialog: a windowless launcher has nowhere else to.
fn failed(why: &str) -> ExitCode {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Entmoot")
        .set_description(why)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    ExitCode::FAILURE
}
