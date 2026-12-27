//! Chrome executable discovery, user-agent probing, profile locking, and graceful browser shutdown.

use std::sync::Mutex;
use std::time::Duration;

use chromiumoxide::browser::Browser;

use super::browser_error;
use crate::error::FetchError;

pub(super) type OpenProfile = (std::sync::Weak<Browser>, std::path::PathBuf, bool);

pub(super) static OPEN_PROFILES: Mutex<Vec<OpenProfile>> = Mutex::new(Vec::new());

/// On Unix, wait for SIGTERM and shut down every browser launched by this
/// process, returning `true` when SIGTERM was received (or `false` if the
/// signal handler could not be installed).
///
/// Binary crates should spawn this and exit with status 143 once it returns
/// `true`; keeping process termination out of the library lets embedded
/// callers coordinate their own graceful shutdown.
#[cfg(unix)]
pub async fn wait_for_terminate_and_close_profiles() -> bool {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        return false;
    };
    terminate.recv().await;
    close_profiles().await;
    true
}

/// Shut down every browser this process launched and wait up to five
/// seconds for each to release its profile, then delete the temporary
/// profiles, so a process that is about to exit leaves no Chrome running.
pub async fn close_profiles() {
    let open = OPEN_PROFILES
        .lock()
        .map(|mut open| std::mem::take(&mut *open))
        .unwrap_or_default();
    futures_util::future::join_all(
        open.into_iter()
            .map(|(browser, dir, persistent)| shut_down(browser, dir, persistent)),
    )
    .await;
}

pub(super) async fn shut_down(
    browser: std::sync::Weak<Browser>,
    dir: std::path::PathBuf,
    persistent: bool,
) {
    let Some(browser) = browser.upgrade() else {
        return;
    };
    let _ = browser.close().await;
    let lock = dir.join("SingletonLock");
    for _ in 0..50 {
        if std::fs::symlink_metadata(&lock).is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !persistent {
        let _ = std::fs::remove_dir_all(dir);
    }
}

pub(super) const INSTALL_PATHS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    "/usr/bin/google-chrome",
    "/usr/bin/google-chrome-stable",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
    r"C:\Program Files\Google\Chrome\Application\chrome.exe",
];

pub(super) fn chrome_executable() -> Option<std::path::PathBuf> {
    std::env::var_os("WEBCLAW_CHROME")
        .map(Into::into)
        .or_else(|| {
            INSTALL_PATHS
                .iter()
                .map(std::path::PathBuf::from)
                .find(|path| path.exists())
        })
        .or_else(|| chromiumoxide::detection::default_executable(Default::default()).ok())
}

pub(super) fn chrome_major(text: &str) -> Option<&str> {
    let (_, version) = text.split_once("Chrome/")?;
    version
        .split('.')
        .next()
        .filter(|major| !major.is_empty() && major.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn is_headless_shell(executable: &std::path::Path) -> bool {
    executable
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains("headless-shell"))
}

pub(super) async fn chrome_agent(executable: &std::path::Path) -> Option<String> {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return None;
    }
    use tokio::io::AsyncReadExt;
    let mut child = tokio::process::Command::new(executable)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut printed = Vec::new();
    let finished = tokio::time::timeout(Duration::from_secs(2), async {
        stdout.read_to_end(&mut printed).await?;
        child.wait().await
    })
    .await;
    if !matches!(finished, Ok(Ok(_))) {
        let _ = child.kill().await;
        return None;
    }
    agent_for_version(&String::from_utf8_lossy(&printed))
}

pub(super) fn agent_for_version(version: &str) -> Option<String> {
    let number = ["Google Chrome for Testing ", "Google Chrome ", "Chromium "]
        .iter()
        .find_map(|name| version.trim_start().strip_prefix(name))?;
    let major: u32 = number.split('.').next()?.parse().ok()?;
    let platform = if cfg!(target_os = "macos") {
        "Macintosh; Intel Mac OS X 10_15_7"
    } else {
        "X11; Linux x86_64"
    };
    Some(format!(
        "Mozilla/5.0 ({platform}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    ))
}

pub(super) const PROFILE_MARKER: &str = ".webclaw-profile";

pub(super) fn prepare_profile(dir: &std::path::Path, persistent: bool) -> Result<(), String> {
    if persistent {
        claim_profile(dir)?;
    }
    let default = dir.join("Default");
    std::fs::create_dir_all(&default).map_err(|e| e.to_string())?;
    let path = default.join("Preferences");
    let existing = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let preferences = without_prediction(existing.as_deref())
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let staged = default.join("Preferences.webclaw");
    std::fs::write(&staged, preferences)
        .and_then(|()| std::fs::rename(&staged, &path))
        .map_err(|e| e.to_string())?;
    if persistent {
        let _ = std::fs::remove_dir_all(default.join("Sessions"));
        let _ = std::fs::remove_dir_all(default.join("Service Worker"));
    }
    Ok(())
}

pub(super) fn claim_profile(dir: &std::path::Path) -> Result<(), String> {
    let marker = dir.join(PROFILE_MARKER);
    let found = match std::fs::symlink_metadata(dir) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|e| e.to_string())?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            return std::fs::write(&marker, b"").map_err(|e| e.to_string());
        }
        Err(e) => return Err(e.to_string()),
    };
    if found.file_type().is_symlink() {
        return Err("it is a symbolic link; give the directory itself".into());
    }
    if !found.is_dir() {
        return Err("it is not a directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if found.permissions().mode() & 0o022 != 0 {
            return Err("other users can write to it; make it private with chmod 700".into());
        }
    }
    if marker.exists() {
        return Ok(());
    }
    let empty = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .next()
        .is_none();
    if !empty {
        return Err(
            "it is not empty and webclaw did not make it; give webclaw a new or empty directory, \
             not the profile of a Chrome you browse with"
                .into(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    std::fs::write(&marker, b"").map_err(|e| e.to_string())
}

pub(super) fn without_prediction(existing: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let mut preferences = match existing {
        Some(bytes) => serde_json::from_slice(bytes).map_err(|e| e.to_string())?,
        None => serde_json::json!({}),
    };
    let net = preferences
        .as_object_mut()
        .ok_or("not a JSON object")?
        .entry("net")
        .or_insert_with(|| serde_json::json!({}));
    net.as_object_mut()
        .ok_or("\"net\" is not a JSON object")?
        .insert("network_prediction_options".into(), 2.into());
    serde_json::to_vec(&preferences).map_err(|e| e.to_string())
}

pub(super) fn launch_error(
    profile: &std::path::Path,
    persistent: bool,
    error: String,
) -> FetchError {
    if !persistent {
        let _ = std::fs::remove_dir_all(profile);
    }
    if !persistent || !error.contains("ProcessSingleton") {
        return browser_error(error);
    }
    let owner = std::fs::read_link(profile.join("SingletonLock"))
        .map(|owner| format!(" (its lock names {})", owner.display()))
        .unwrap_or_default();
    FetchError::Build(format!(
        "the browser profile {} is in use by another browser{owner}, and a profile takes one browser at a time",
        profile.display()
    ))
}
