//! Self-update from the project's GitHub releases.
//!
//! Every build can look for a newer published release and point at its page. Builds made by the
//! release workflow also know the package they shipped in (`ENTMOOT_RELEASE_PACKAGE` at compile
//! time, such as `windows-x64`), and on Windows they install that package in place:
//!
//! 1. Download `entmoot-<version>-<package>.zip` into the cache and check it against the
//!    release's `SHA256SUMS.txt`.
//! 2. Unpack it into a staging folder inside the app's folder, so the moves below stay on one
//!    volume.
//! 3. Move each installed file aside and the new one into its place, putting everything back if
//!    a move fails. Windows lets a running `.exe` or loaded DLL be renamed, but not replaced or
//!    deleted.
//! 4. The new version runs from the next start; [`relaunch`] starts it once the UI has closed.
//!    That start deletes the old files, trying again half a minute later for any the old app
//!    still held while it exited.
//!
//! An update is trusted the way a manual download is: HTTPS to GitHub and the checksum file
//! published with the package.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// The running app's version.
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The release package this build shipped in, set by the release workflow. Other builds only
/// report new releases.
const RELEASE_PACKAGE: Option<&str> = option_env!("ENTMOOT_RELEASE_PACKAGE");

/// How often the actor looks for a new release while automatic checks are on.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);
/// Delay before the first automatic check, so it doesn't compete with startup.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(5);
/// Delay before deleting replaced files a second time, by when an app that restarted into an
/// update has finished exiting.
const SECOND_CLEANUP_DELAY: Duration = Duration::from_secs(30);

/// File name of the app's executable in its folder. Windows releases also ship
/// `entmoot-app.exe`, the app's name up to 0.2.4, as a launcher starting this one: those
/// releases' updaters only install a release that has it, and start it once installed.
const APP_EXE: &str = if cfg!(windows) {
    "Entmoot.exe"
} else {
    "entmoot-app"
};
/// The checksum file attached to every release.
const CHECKSUMS_ASSET: &str = "SHA256SUMS.txt";
/// Staging folder for an update, inside the app's folder.
const STAGING_DIR: &str = ".entmoot-update";
/// Suffix of installed files moved aside by an update, deleted on the next start.
const ASIDE_SUFFIX: &str = ".update-old";

/// Largest accepted release description from the GitHub API.
const MAX_RELEASE_JSON_BYTES: u64 = 4 << 20;
/// Largest accepted checksum file.
const MAX_CHECKSUMS_BYTES: u64 = 64 << 10;
/// Largest accepted package download.
const MAX_PACKAGE_BYTES: u64 = 1 << 30;
/// Largest accepted total size of a package's unpacked files.
const MAX_UNPACKED_BYTES: u64 = 2 << 30;

/// What the UI shows about updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    /// No check has finished yet.
    #[default]
    Unknown,
    /// Looking for a new release, after the user asked to.
    Checking,
    /// The running version is the newest published release.
    UpToDate,
    /// A newer release is published.
    Available(AvailableUpdate),
    /// Downloading the update's package.
    Downloading {
        /// The update being downloaded.
        update: AvailableUpdate,
        /// Bytes downloaded so far.
        downloaded: u64,
        /// Size of the package in bytes.
        total: u64,
    },
    /// Checking, unpacking and moving the update's files into place.
    Installing(AvailableUpdate),
    /// The update is installed and runs from the next start.
    Ready(AvailableUpdate),
    /// A check or an install failed.
    Failed {
        /// What went wrong, for the user.
        error: String,
        /// The update that failed to install, or `None` if checking failed.
        update: Option<AvailableUpdate>,
    },
}

/// A newer published release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// Its version, such as `0.2.0`.
    pub version: String,
    /// The release's web page.
    pub page_url: String,
    /// Whether this build can install it in place. Otherwise the user downloads it from
    /// [`Self::page_url`].
    pub installable: bool,
}

/// A failed check or install.
#[derive(Debug, thiserror::Error)]
enum UpdateError {
    #[error("{0}")]
    Http(#[from] ureq::Error),
    #[error("GitHub answered with HTTP {0}")]
    Status(u16),
    #[error("unreadable release information: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unreadable package: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("the download doesn't match its published checksum")]
    ChecksumMismatch,
    #[error("{0}")]
    Release(String),
}

/// A release asset.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Asset {
    name: String,
    url: String,
    size: u64,
}

/// A published release newer than the running version.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Release {
    version: Version,
    page_url: String,
    /// The package for this build, if the release has one.
    package: Option<Asset>,
    checksums: Option<Asset>,
}

impl Release {
    fn available(&self) -> AvailableUpdate {
        AvailableUpdate {
            version: self.version.to_string(),
            page_url: self.page_url.clone(),
            installable: install_dir().is_some()
                && self.package.is_some()
                && self.checksums.is_some(),
        }
    }
}

/// A release as the GitHub API describes it.
#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// `owner/name` of the GitHub repository in the workspace's `repository` field, or `None` if it
/// isn't on GitHub.
fn github_repo() -> Option<&'static str> {
    env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .map(|repo| repo.trim_end_matches('/'))
        .filter(|repo| !repo.is_empty())
}

fn current_version() -> Version {
    Version::parse(CURRENT_VERSION).expect("the crate version is semver")
}

/// Folder of the running app, if this build can replace itself: a Windows build from the
/// release workflow, run as `Entmoot.exe`.
fn install_dir() -> Option<PathBuf> {
    if !cfg!(windows) || RELEASE_PACKAGE.is_none() {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    if exe.file_name()? != APP_EXE {
        return None;
    }
    exe.parent().map(Path::to_path_buf)
}

/// Reads GitHub's description of the latest release. Returns `None` unless it is a published
/// release newer than `current`. `package` names this build's package, such as `windows-x64`.
fn parse_release(
    json: &str,
    current: &Version,
    package: Option<&str>,
    repo: &str,
) -> Result<Option<Release>, UpdateError> {
    let release: GithubRelease = serde_json::from_str(json)?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let tag = release.tag_name.as_str();
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|_| UpdateError::Release(format!("the latest release has the tag {tag:?}")))?;
    if version <= *current || !version.pre.is_empty() {
        return Ok(None);
    }

    // Only files of this repository's releases are downloaded.
    let downloads = format!("https://github.com/{repo}/releases/download/");
    let asset = |name: &str| {
        release
            .assets
            .iter()
            .find(|a| a.name == name && a.browser_download_url.starts_with(&downloads))
            .map(|a| Asset {
                name: a.name.clone(),
                url: a.browser_download_url.clone(),
                size: a.size,
            })
    };
    let page_url = if release
        .html_url
        .starts_with(&format!("https://github.com/{repo}/"))
    {
        release.html_url.clone()
    } else {
        format!("https://github.com/{repo}/releases")
    };
    Ok(Some(Release {
        package: package.and_then(|p| asset(&format!("entmoot-{version}-{p}.zip"))),
        checksums: asset(CHECKSUMS_ASSET),
        version,
        page_url,
    }))
}

/// HTTPS client for GitHub, checking certificates with the OS's verifier.
fn agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .https_only(true)
        .http_status_as_error(false)
        .user_agent(format!("entmoot-app/{CURRENT_VERSION}"))
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .new_agent()
}

/// Asks GitHub for the latest release. `None` if it isn't newer, or there is none.
fn fetch_latest_release(agent: &ureq::Agent) -> Result<Option<Release>, UpdateError> {
    let Some(repo) = github_repo() else {
        return Ok(None);
    };
    let mut response = agent
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .call()?;
    match response.status().as_u16() {
        200 => {}
        // Nothing is published yet.
        404 => return Ok(None),
        code => return Err(UpdateError::Status(code)),
    }
    let json = response
        .body_mut()
        .with_config()
        .limit(MAX_RELEASE_JSON_BYTES)
        .read_to_string()?;
    parse_release(&json, &current_version(), RELEASE_PACKAGE, repo)
}

/// Downloads a small text asset.
fn fetch_text(agent: &ureq::Agent, asset: &Asset, limit: u64) -> Result<String, UpdateError> {
    let mut response = agent.get(&asset.url).call()?;
    if response.status() != 200 {
        return Err(UpdateError::Status(response.status().as_u16()));
    }
    Ok(response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_string()?)
}

/// Downloads `asset` to `dest`, calling `progress` with the bytes received so far. Returns the
/// file's SHA-256.
fn download(
    agent: &ureq::Agent,
    asset: &Asset,
    dest: &Path,
    mut progress: impl FnMut(u64),
) -> Result<[u8; 32], UpdateError> {
    if asset.size > MAX_PACKAGE_BYTES {
        return Err(UpdateError::Release(format!(
            "the package is too large ({} bytes)",
            asset.size
        )));
    }
    let mut response = agent.get(&asset.url).call()?;
    if response.status() != 200 {
        return Err(UpdateError::Status(response.status().as_u16()));
    }
    let mut body = response.body_mut().with_config().limit(asset.size).reader();
    let mut file = File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 << 10];
    let mut received = 0;
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        received += n as u64;
        progress(received);
    }
    if received != asset.size {
        return Err(UpdateError::Release(
            "the download ended before the whole package arrived".into(),
        ));
    }
    file.sync_all()?;
    Ok(hasher.finalize().into())
}

/// The SHA-256 that a `sha256sum`-style checksum file lists for `file_name`.
fn expected_sha256(checksums: &str, file_name: &str) -> Option<[u8; 32]> {
    checksums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        let name = name.trim_start().trim_start_matches('*');
        if name != file_name || hash.len() != 64 {
            return None;
        }
        let mut out = [0; 32];
        for (byte, pair) in out.iter_mut().zip(hash.as_bytes().chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
        Some(out)
    })
}

/// Whether `name` is a single plain path component, safe to create inside a folder.
fn is_plain_file_name(name: &str) -> bool {
    name != "."
        && name != ".."
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
}

/// Unpacks a package into the empty folder `staging`, returning the names of its files.
///
/// A package holds one folder of files (`entmoot-<version>-<package>/…`), including the app;
/// anything else is refused.
fn unpack(zip_path: &Path, staging: &Path) -> Result<Vec<String>, UpdateError> {
    let bad = |what: &str| UpdateError::Release(format!("the package {what}"));
    let mut archive = zip::ZipArchive::new(File::open(zip_path)?)?;
    let mut root: Option<String> = None;
    let mut names = Vec::new();
    let mut unpacked = 0;

    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        // `Compress-Archive` in Windows PowerShell separates folders with `\`.
        let parts: Vec<String> = entry
            .name()?
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        if !parts.iter().all(|part| is_plain_file_name(part)) {
            return Err(bad("has a file with an unsafe name"));
        }
        let (dir, file) = match (parts.as_slice(), entry.is_dir()) {
            ([dir], true) => (dir, None),
            ([dir, file], false) => (dir, Some(file)),
            _ => return Err(bad("has an unexpected layout")),
        };
        if root.get_or_insert_with(|| dir.clone()) != dir {
            return Err(bad("has more than one folder"));
        }
        let Some(file) = file else {
            continue;
        };
        let mut out = File::create_new(staging.join(file))?;
        let copied = io::copy(
            &mut (&mut entry).take(MAX_UNPACKED_BYTES - unpacked + 1),
            &mut out,
        )?;
        unpacked += copied;
        if unpacked > MAX_UNPACKED_BYTES {
            return Err(bad("is too large unpacked"));
        }
        out.sync_all()?;
        names.push(file.clone());
    }
    if !names.iter().any(|name| name == APP_EXE) {
        return Err(bad(&format!("has no {APP_EXE}")));
    }
    Ok(names)
}

/// A free name to move the installed `name` aside to.
fn aside_path(dir: &Path, name: &str) -> PathBuf {
    let free = |path: &Path| !path.exists() || fs::remove_file(path).is_ok();
    let first = dir.join(format!("{name}{ASIDE_SUFFIX}"));
    if free(&first) {
        return first;
    }
    // The old file is still in use, by an app that hasn't restarted since the last update.
    (2..)
        .map(|n| dir.join(format!("{name}{ASIDE_SUFFIX}-{n}")))
        .find(|path| free(path))
        .expect("some suffix is free")
}

/// Moves the staged files `names` into `install_dir`, moving each file they replace aside. If a
/// move fails, puts back everything moved so far.
fn swap_in(install_dir: &Path, staging: &Path, names: &[String]) -> io::Result<()> {
    // (staged file, installed path, where the replaced file went)
    let mut done: Vec<(PathBuf, PathBuf, Option<PathBuf>)> = Vec::new();
    let undo = |done: &[(PathBuf, PathBuf, Option<PathBuf>)]| {
        for (staged, target, aside) in done.iter().rev() {
            let _ = fs::rename(target, staged);
            if let Some(aside) = aside {
                let _ = fs::rename(aside, target);
            }
        }
    };

    for name in names {
        let staged = staging.join(name);
        let target = install_dir.join(name);
        let aside = if target.exists() {
            let aside = aside_path(install_dir, name);
            if let Err(e) = fs::rename(&target, &aside) {
                undo(&done);
                return Err(e);
            }
            Some(aside)
        } else {
            None
        };
        if let Err(e) = fs::rename(&staged, &target) {
            if let Some(aside) = &aside {
                let _ = fs::rename(aside, &target);
            }
            undo(&done);
            return Err(e);
        }
        done.push((staged, target, aside));
    }
    Ok(())
}

/// Downloads, checks and installs `release` into `install_dir`.
fn install_release(
    release: &Release,
    cache_dir: &Path,
    install_dir: &Path,
    progress: impl FnMut(u64),
) -> Result<(), UpdateError> {
    let missing = || UpdateError::Release("the release has no package for this build".into());
    let package = release.package.as_ref().ok_or_else(missing)?;
    let checksums = release.checksums.as_ref().ok_or_else(missing)?;

    let agent = agent();
    let sums = fetch_text(&agent, checksums, MAX_CHECKSUMS_BYTES)?;
    let expected = expected_sha256(&sums, &package.name).ok_or_else(|| {
        UpdateError::Release(format!("{CHECKSUMS_ASSET} doesn't list {}", package.name))
    })?;

    fs::create_dir_all(cache_dir)?;
    let zip_path = cache_dir.join(&package.name);
    let result = download(&agent, package, &zip_path, progress).and_then(|actual| {
        if actual != expected {
            return Err(UpdateError::ChecksumMismatch);
        }
        let staging = install_dir.join(STAGING_DIR);
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir(&staging).map_err(|e| match e.kind() {
            io::ErrorKind::PermissionDenied => UpdateError::Release(format!(
                "Entmoot can't write to {}. Download the update from the release page instead",
                install_dir.display()
            )),
            _ => e.into(),
        })?;
        let result = unpack(&zip_path, &staging)
            .and_then(|names| swap_in(install_dir, &staging, &names).map_err(UpdateError::from));
        let _ = fs::remove_dir_all(&staging);
        result
    });
    let _ = fs::remove_file(&zip_path);
    result
}

/// Deletes the files a previous update moved aside, and its staging folder, in the background.
///
/// Right after [`relaunch`] the old app may still be exiting, and Windows can't delete a file
/// that is still in use, so any left over are tried again after [`SECOND_CLEANUP_DELAY`]. Files
/// in use after that, by another instance still running the old version, wait for a later start.
pub fn spawn_cleanup() {
    let Some(dir) = install_dir() else {
        return;
    };
    tokio::spawn(async move {
        let first = dir.clone();
        let left = tokio::task::spawn_blocking(move || remove_replaced_files_in(&first))
            .await
            .unwrap_or(false);
        if left {
            debug!("retrying in a moment to delete files replaced by an update");
            tokio::time::sleep(SECOND_CLEANUP_DELAY).await;
            let _ = tokio::task::spawn_blocking(move || remove_replaced_files_in(&dir)).await;
        }
    });
}

/// Deletes the replaced files and the staging folder in `dir`. Returns whether any replaced file
/// couldn't be deleted.
fn remove_replaced_files_in(dir: &Path) -> bool {
    let _ = fs::remove_dir_all(dir.join(STAGING_DIR));
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    let mut left = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let replaced = name.ends_with(ASIDE_SUFFIX)
            || name
                .rsplit_once(&format!("{ASIDE_SUFFIX}-"))
                .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if replaced {
            match fs::remove_file(entry.path()) {
                Ok(()) => debug!(file = %name, "deleted a file replaced by an update"),
                Err(e) => {
                    debug!(file = %name, error = %e, "replaced file is still in use");
                    left = true;
                }
            }
        }
    }
    left
}

/// Starts the app again from its folder, with the same arguments, for after the UI has closed
/// to finish an update.
pub fn relaunch() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .ok_or_else(|| io::Error::other("the app has no folder"))?;
    Command::new(dir.join(APP_EXE))
        .args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Result of background update work, handled by [`Updater::handle`] on the actor.
#[derive(Debug)]
pub struct UpdateEvent(UpdateEventKind);

#[derive(Debug)]
enum UpdateEventKind {
    /// A check finished.
    Checked {
        result: Result<Option<Release>, String>,
        /// The user asked for it, so a failure is shown.
        manual: bool,
    },
    /// Bytes of the package downloaded so far.
    Progress(u64),
    /// An install finished.
    Installed(Result<(), String>),
}

/// The client actor's update state: runs checks and installs in the background and turns their
/// results into [`UpdateStatus`]es for the UI.
pub struct Updater {
    status: UpdateStatus,
    /// The newest release found, kept for installing it.
    release: Option<Release>,
    checking: bool,
    cache_dir: PathBuf,
    events_tx: mpsc::UnboundedSender<UpdateEvent>,
}

impl Updater {
    /// An updater downloading into `cache_dir`, and the receiver of its background events.
    pub fn new(cache_dir: PathBuf) -> (Self, mpsc::UnboundedReceiver<UpdateEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let updater = Self {
            status: UpdateStatus::Unknown,
            release: None,
            checking: false,
            cache_dir,
            events_tx,
        };
        (updater, events_rx)
    }

    fn installing(&self) -> bool {
        matches!(
            self.status,
            UpdateStatus::Downloading { .. } | UpdateStatus::Installing(_) | UpdateStatus::Ready(_)
        )
    }

    /// Starts looking for a new release, unless a check or install is under way. Returns the
    /// status to show, if it changed.
    pub fn check(&mut self, manual: bool) -> Option<UpdateStatus> {
        if self.checking || self.installing() {
            return None;
        }
        self.checking = true;
        let tx = self.events_tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = fetch_latest_release(&agent()).map_err(|e| e.to_string());
            let _ = tx.send(UpdateEvent(UpdateEventKind::Checked { result, manual }));
        });
        manual.then(|| self.set(UpdateStatus::Checking))
    }

    /// Starts installing the release found by the last check, if this build can. Returns the
    /// status to show, if it changed.
    pub fn install(&mut self) -> Option<UpdateStatus> {
        if self.checking || self.installing() {
            return None;
        }
        let release = self.release.clone()?;
        let update = release.available();
        let (Some(install_dir), Some(total)) = (
            install_dir().filter(|_| update.installable),
            release.package.as_ref().map(|p| p.size),
        ) else {
            warn!(version = %update.version, "refused to install an update this build can't");
            return None;
        };
        info!(version = %update.version, "installing update");
        let tx = self.events_tx.clone();
        let cache_dir = self.cache_dir.clone();
        tokio::task::spawn_blocking(move || {
            // About a hundred progress events, and always the last one, which starts unpacking.
            let step = (total / 100).max(1);
            let mut reported = 0;
            let result = install_release(&release, &cache_dir, &install_dir, |received| {
                if received - reported >= step || received == total {
                    reported = received;
                    let _ = tx.send(UpdateEvent(UpdateEventKind::Progress(received)));
                }
            });
            let _ = tx.send(UpdateEvent(UpdateEventKind::Installed(
                result.map_err(|e| e.to_string()),
            )));
        });
        Some(self.set(UpdateStatus::Downloading {
            update,
            downloaded: 0,
            total,
        }))
    }

    /// Applies the result of background work. Returns the status to show, if it changed.
    pub fn handle(&mut self, event: UpdateEvent) -> Option<UpdateStatus> {
        match event.0 {
            UpdateEventKind::Checked { result, manual } => {
                self.checking = false;
                match result {
                    Ok(Some(release)) => {
                        let update = release.available();
                        if self.release.as_ref() != Some(&release) {
                            info!(
                                version = %update.version,
                                installable = update.installable,
                                "update available"
                            );
                        }
                        self.release = Some(release);
                        Some(self.set(UpdateStatus::Available(update)))
                    }
                    Ok(None) => {
                        debug!(version = CURRENT_VERSION, "no newer release");
                        self.release = None;
                        Some(self.set(UpdateStatus::UpToDate))
                    }
                    Err(error) => {
                        warn!(%error, "failed to check for updates");
                        // A failed background check keeps showing what the last one found.
                        manual.then(|| {
                            self.set(UpdateStatus::Failed {
                                error: format!("Couldn't check for updates: {error}"),
                                update: None,
                            })
                        })
                    }
                }
            }
            UpdateEventKind::Progress(received) => match &self.status {
                UpdateStatus::Downloading { update, total, .. } => {
                    let status = if received >= *total {
                        UpdateStatus::Installing(update.clone())
                    } else {
                        UpdateStatus::Downloading {
                            update: update.clone(),
                            downloaded: received,
                            total: *total,
                        }
                    };
                    Some(self.set(status))
                }
                _ => None,
            },
            UpdateEventKind::Installed(result) => {
                let update = self.release.as_ref()?.available();
                Some(match result {
                    Ok(()) => {
                        info!(version = %update.version, "update installed; it runs from the next start");
                        self.set(UpdateStatus::Ready(update))
                    }
                    Err(error) => {
                        warn!(version = %update.version, %error, "failed to install update");
                        self.set(UpdateStatus::Failed {
                            error: format!("Couldn't update to {}: {error}", update.version),
                            update: Some(update),
                        })
                    }
                })
            }
        }
    }

    fn set(&mut self, status: UpdateStatus) -> UpdateStatus {
        self.status = status.clone();
        status
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO: &str = "prokie/entmoot";

    fn release_json(tag: &str, assets: &[&str]) -> String {
        let assets: Vec<_> = assets
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "browser_download_url":
                        format!("https://github.com/{REPO}/releases/download/{tag}/{name}"),
                    "size": 1234,
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag,
            "html_url": format!("https://github.com/{REPO}/releases/tag/{tag}"),
            "draft": false,
            "prerelease": false,
            "assets": assets,
        })
        .to_string()
    }

    fn parse(json: &str, current: &str, package: Option<&str>) -> Option<Release> {
        parse_release(json, &Version::parse(current).unwrap(), package, REPO).unwrap()
    }

    #[test]
    fn only_newer_releases_are_offered() {
        let json = release_json("v0.2.0", &[]);
        assert!(parse(&json, "0.1.0", None).is_some());
        assert!(parse(&json, "0.2.0", None).is_none());
        assert!(
            parse(&json, "0.10.0", None).is_none(),
            "compared as versions"
        );
        assert!(parse(&release_json("v0.3.0-rc.1", &[]), "0.2.0", None).is_none());
        assert!(
            parse_release(
                &release_json("nightly", &[]),
                &Version::new(0, 1, 0),
                None,
                REPO
            )
            .is_err()
        );
    }

    #[test]
    fn finds_this_builds_package_and_the_checksums() {
        let json = release_json(
            "v0.2.0",
            &[
                "entmoot-0.2.0-windows-x64.zip",
                "entmoot-server-0.2.0-linux-x64.tar.gz",
                "SHA256SUMS.txt",
            ],
        );
        let release = parse(&json, "0.1.0", Some("windows-x64")).unwrap();
        assert_eq!(
            release.package.unwrap().url,
            "https://github.com/prokie/entmoot/releases/download/v0.2.0/entmoot-0.2.0-windows-x64.zip"
        );
        assert_eq!(release.checksums.unwrap().name, "SHA256SUMS.txt");
        assert_eq!(
            release.page_url,
            "https://github.com/prokie/entmoot/releases/tag/v0.2.0"
        );

        let source_build = parse(&json, "0.1.0", None).unwrap();
        assert!(source_build.package.is_none());
        assert!(!source_build.available().installable);
    }

    #[test]
    fn ignores_assets_hosted_elsewhere() {
        let json = release_json("v0.2.0", &[]).replace(
            "\"assets\":[]",
            r#""assets":[{"name":"entmoot-0.2.0-windows-x64.zip","browser_download_url":"https://example.com/entmoot-0.2.0-windows-x64.zip","size":1}]"#,
        );
        let release = parse(&json, "0.1.0", Some("windows-x64")).unwrap();
        assert!(release.package.is_none());
    }

    #[test]
    fn reads_sha256sum_files() {
        let hash = "ab".repeat(32);
        let sums = format!(
            "{}  entmoot-server-0.2.0-linux-x64.tar.gz\n{hash} *entmoot-0.2.0-windows-x64.zip\n",
            "00".repeat(32)
        );
        assert_eq!(
            expected_sha256(&sums, "entmoot-0.2.0-windows-x64.zip"),
            Some([0xab; 32])
        );
        assert_eq!(expected_sha256(&sums, "other.zip"), None);
        assert_eq!(expected_sha256("zz  a.zip", "a.zip"), None);
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in entries {
            if name.ends_with('/') {
                zip.add_directory(*name, options).unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(data).unwrap();
            }
        }
        zip.finish().unwrap();
    }

    #[test]
    fn unpacks_a_package_folder() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("package.zip");
        let app = format!("entmoot-0.2.0-windows-x64/{APP_EXE}");
        write_zip(
            &zip_path,
            &[
                ("entmoot-0.2.0-windows-x64/", b""),
                (&app, b"new app"),
                ("entmoot-0.2.0-windows-x64\\avcodec-62.dll", b"dll"),
            ],
        );
        let staging = dir.path().join("staging");
        fs::create_dir(&staging).unwrap();

        let mut names = unpack(&zip_path, &staging).unwrap();
        names.sort();
        let mut expected = ["avcodec-62.dll", APP_EXE];
        expected.sort_unstable();
        assert_eq!(names, expected);
        assert_eq!(fs::read(staging.join(APP_EXE)).unwrap(), b"new app");
    }

    #[test]
    fn refuses_packages_that_reach_outside_their_folder() {
        let app = format!("pkg/{APP_EXE}");
        for bad in [
            "pkg/../evil.dll",
            "pkg/sub/evil.dll",
            "evil.dll",
            "other/evil.dll",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let zip_path = dir.path().join("package.zip");
            write_zip(&zip_path, &[(&app, b"app"), (bad, b"evil")]);
            let staging = dir.path().join("staging");
            fs::create_dir(&staging).unwrap();
            assert!(unpack(&zip_path, &staging).is_err(), "{bad}");
            assert!(!dir.path().join("evil.dll").exists());
        }

        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("package.zip");
        write_zip(&zip_path, &[("pkg/readme.md", b"no app")]);
        assert!(unpack(&zip_path, dir.path()).is_err(), "the app is missing");
    }

    #[test]
    fn swaps_files_in_and_cleans_up_on_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let staging = install.join(STAGING_DIR);
        fs::create_dir_all(&staging).unwrap();
        fs::write(install.join(APP_EXE), "old app").unwrap();
        fs::write(install.join("entmoot.toml"), "user config").unwrap();
        fs::write(staging.join(APP_EXE), "new app").unwrap();
        fs::write(staging.join("avcodec-62.dll"), "new dll").unwrap();

        let names = [APP_EXE.to_string(), "avcodec-62.dll".to_string()];
        swap_in(&install, &staging, &names).unwrap();
        assert_eq!(
            fs::read_to_string(install.join(APP_EXE)).unwrap(),
            "new app"
        );
        assert_eq!(
            fs::read_to_string(install.join("avcodec-62.dll")).unwrap(),
            "new dll"
        );
        let aside = install.join(format!("{APP_EXE}{ASIDE_SUFFIX}"));
        assert_eq!(fs::read_to_string(&aside).unwrap(), "old app");

        // A second update before the cleanup moves aside under another name.
        fs::write(staging.join(APP_EXE), "newer app").unwrap();
        swap_in(&install, &staging, &[APP_EXE.to_string()]).unwrap();
        assert_eq!(
            fs::read_to_string(install.join(APP_EXE)).unwrap(),
            "newer app"
        );

        fs::write(install.join("notes.old"), "the user's").unwrap();
        assert!(!remove_replaced_files_in(&install), "nothing left behind");
        let mut left: Vec<_> = fs::read_dir(&install)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut expected = ["avcodec-62.dll", APP_EXE, "entmoot.toml", "notes.old"];
        expected.sort_unstable();
        assert_eq!(left, expected);
    }

    /// A replaced file still held by the exiting old app is reported, and deleted by a later
    /// pass once it is free.
    #[cfg(windows)]
    #[test]
    fn a_replaced_file_in_use_is_deleted_by_a_later_pass() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let aside = dir.path().join(format!("{APP_EXE}{ASIDE_SUFFIX}"));
        fs::write(&aside, "old app").unwrap();
        // Like a running exe: others may read it, but not delete it.
        const FILE_SHARE_READ: u32 = 1;
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&aside)
            .unwrap();

        assert!(remove_replaced_files_in(dir.path()), "still in use");
        assert!(aside.exists());

        drop(held);
        assert!(!remove_replaced_files_in(dir.path()));
        assert!(!aside.exists());
    }

    #[test]
    fn a_failed_swap_puts_the_old_files_back() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let staging = install.join(STAGING_DIR);
        fs::create_dir_all(&staging).unwrap();
        fs::write(install.join(APP_EXE), "old app").unwrap();
        fs::write(install.join("avutil-60.dll"), "old dll").unwrap();
        fs::write(staging.join(APP_EXE), "new app").unwrap();
        fs::write(staging.join("avutil-60.dll"), "new dll").unwrap();

        // The last staged file is missing, so its move fails after the others.
        let names = [
            APP_EXE.to_string(),
            "avutil-60.dll".to_string(),
            "missing.dll".to_string(),
        ];
        assert!(swap_in(&install, &staging, &names).is_err());
        assert_eq!(
            fs::read_to_string(install.join(APP_EXE)).unwrap(),
            "old app"
        );
        assert_eq!(
            fs::read_to_string(install.join("avutil-60.dll")).unwrap(),
            "old dll"
        );
        assert_eq!(
            fs::read_to_string(staging.join(APP_EXE)).unwrap(),
            "new app"
        );
        assert!(!install.join("missing.dll").exists());
    }
}
