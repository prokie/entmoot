//! Log output to stdout and to a file in the profile's log directory. Windows release builds
//! have no console, so the file is the only place their logs (and panics) end up.

use std::fs::{self, File};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, fmt};

/// Log of the current run.
const LOG_FILE: &str = "entmoot-app.log";
/// Log of the run before, kept so a crash's log survives restarting the app.
const PREVIOUS_LOG_FILE: &str = "entmoot-app.previous.log";

/// Installs the global `tracing` subscriber and a panic hook that logs panics.
///
/// Logging to the file is skipped (with a warning) if `log_dir` can't be written.
pub fn init(log_dir: &Path) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let (writer, log_file) = match open_log_file(log_dir) {
        Ok((file, path)) => (Some(Mutex::new(file)), Ok(path)),
        Err(e) => (None, Err(e)),
    };
    let file_layer = writer.map(|w| fmt::layer().with_ansi(false).with_writer(w));
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_ansi(io::stdout().is_terminal()))
        .with(file_layer)
        .init();

    match log_file {
        Ok(path) => info!(
            version = env!("CARGO_PKG_VERSION"),
            log_file = %path.display(),
            "entmoot-app starting"
        ),
        Err(e) => warn!(
            version = env!("CARGO_PKG_VERSION"),
            log_dir = %log_dir.display(),
            error = %e,
            "entmoot-app starting without a log file"
        ),
    }

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        error!(%panic, "entmoot-app panicked");
        default_hook(panic);
    }));
}

/// Moves the last run's log aside and creates a fresh one.
fn open_log_file(dir: &Path) -> io::Result<(File, PathBuf)> {
    fs::create_dir_all(dir)?;
    let path = dir.join(LOG_FILE);
    match fs::rename(&path, dir.join(PREVIOUS_LOG_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    Ok((File::create(&path)?, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_previous_runs_log() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");

        let (_, path) = open_log_file(&logs).unwrap();
        fs::write(&path, "first run").unwrap();
        open_log_file(&logs).unwrap();

        assert_eq!(
            fs::read_to_string(logs.join(PREVIOUS_LOG_FILE)).unwrap(),
            "first run"
        );
        assert_eq!(fs::read_to_string(logs.join(LOG_FILE)).unwrap(), "");
    }
}
