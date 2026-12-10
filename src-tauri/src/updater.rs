//! Updates, silently: soon after start and then once a day, ask GitHub whether a newer version is out. The
//! download's signature is checked against the key built into the app before anything is used.
//! macOS: the new app replaces this one on disk at once; the running copy carries on, the new one opens next time.
//! Windows: the installer is kept and runs quietly when Deskveet quits, or the next time it starts.
//! Linux: the AppImage file is replaced at once, like the Mac app.
//! Nothing pops up. Off when the "updates.auto" setting is false, and in development builds. Every check is
//! written to updates.log in the data folder and the last one is shown in Settings, where "Check now" runs one
//! by hand. After a failed check (offline, GitHub busy) the next one comes within the hour, not the next day.

use serde::Serialize;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tauri_plugin_updater::UpdaterExt;

const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_secs(24 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
const TIMEOUT: Duration = Duration::from_secs(120);
/// updates.log keeps this many lines.
const LOG_LINES: usize = 200;

/// The version already installed (macOS, Linux) or downloaded (Windows) in this session, so it is not fetched again.
static DONE: Mutex<Option<String>> = Mutex::new(None);
/// The last check's outcome, for Settings.
static LAST: Mutex<Option<Outcome>> = Mutex::new(None);
/// One check at a time: the daily one and "Check now" never overlap.
static CHECKING: Mutex<()> = Mutex::new(());

#[derive(Clone)]
struct Outcome {
    state: &'static str,
    at: u64,
    version: Option<String>,
    error: Option<String>,
}

/// What Settings shows about updates.
#[derive(Serialize, Clone)]
pub struct Status {
    /// The running version.
    pub current: String,
    /// "never" (not checked since start), "checking", "up_to_date", "ready" (a newer version is installed on disk,
    /// or downloaded on Windows, and is used after a restart), "available" (newer, but this copy does not update
    /// itself) or "failed".
    pub state: String,
    /// When the last check finished (unix seconds), 0 when none has.
    pub checked_at: u64,
    /// The newer version, for "ready" and "available".
    pub version: Option<String>,
    pub error: Option<String>,
    /// This copy updates itself (false for the Windows portable zip and the Linux package).
    pub supported: bool,
    /// Automatic updates are on.
    pub auto: bool,
    /// Where the log is, to show it.
    pub log: String,
}

fn auto(app: &AppHandle) -> bool {
    app.state::<crate::commands::AppState>().ui_get("updates.auto").and_then(|v| v.as_bool()).unwrap_or(true)
}

fn enabled(app: &AppHandle) -> bool {
    !cfg!(debug_assertions) && installed() && auto(app)
}

/// Windows: only copies the installer put in place update themselves (it leaves its uninstaller beside the
/// program); the portable zip stays as it is. Linux: only the AppImage (its file is replaced), not the package
/// manager's copy. Always true on macOS.
fn installed() -> bool {
    if cfg!(windows) {
        return std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join("uninstall.exe").exists())).unwrap_or(false);
    }
    if cfg!(target_os = "linux") {
        return std::env::var_os("APPIMAGE").is_some();
    }
    true
}

fn log_path() -> std::path::PathBuf {
    crate::platform::data_dir().join("updates.log")
}

/// Add a line to updates.log, keeping only the last LOG_LINES. Best effort: a log that cannot be written is skipped.
fn log(line: &str) {
    let path = log_path();
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<&str> = old.lines().collect();
    let new = format!("{} {line}", crate::fsutil::iso(crate::scan::now_secs()));
    lines.push(&new);
    let keep = &lines[lines.len().saturating_sub(LOG_LINES)..];
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, keep.join("\n") + "\n");
}

pub fn status(app: &AppHandle) -> Status {
    let last = LAST.lock().unwrap().clone();
    let checking = matches!(CHECKING.try_lock(), Err(std::sync::TryLockError::WouldBlock));
    Status {
        current: app.package_info().version.to_string(),
        state: if checking { "checking".into() } else { last.as_ref().map_or("never", |o| o.state).into() },
        checked_at: last.as_ref().map_or(0, |o| o.at),
        version: last.as_ref().and_then(|o| o.version.clone()),
        error: last.as_ref().and_then(|o| o.error.clone()),
        supported: installed(),
        auto: auto(app),
        log: log_path().to_string_lossy().into_owned(),
    }
}

/// Run one check now and record what happened. Waits for a check already running.
pub fn check_now(app: &AppHandle) -> Status {
    {
        let _one = CHECKING.lock().unwrap_or_else(|e| e.into_inner());
        let current = app.package_info().version.to_string();
        let outcome = match tauri::async_runtime::block_on(check(app)) {
            Ok(None) => {
                log(&format!("{current}: up to date"));
                Outcome { state: "up_to_date", at: crate::scan::now_secs(), version: None, error: None }
            }
            Ok(Some((v, ready))) => {
                log(&format!("{current}: {v} {}", if !ready { "is available (this copy does not update itself)" } else if cfg!(windows) { "downloaded, installs when Deskveet quits" } else { "installed, opens next time" }));
                Outcome { state: if ready { "ready" } else { "available" }, at: crate::scan::now_secs(), version: Some(v), error: None }
            }
            Err(e) => {
                log(&format!("{current}: failed: {e}"));
                Outcome { state: "failed", at: crate::scan::now_secs(), version: None, error: Some(e) }
            }
        };
        *LAST.lock().unwrap() = Some(outcome);
    }
    status(app)
}

/// Start the background checks. Call once at startup.
pub fn start(app: AppHandle) {
    if cfg!(debug_assertions) {
        return;
    }
    #[cfg(windows)]
    win::install_waiting(&app);
    std::thread::spawn(move || {
        std::thread::sleep(FIRST_CHECK);
        loop {
            let wait = if enabled(&app) && check_now(&app).state == "failed" { RETRY } else { EVERY };
            std::thread::sleep(wait);
        }
    });
}

/// Ask GitHub for a newer version. `Ok(None)`: up to date. `Ok(Some((version, true)))`: it is installed on disk
/// (downloaded on Windows) and used after a restart. `Ok(Some((version, false)))`: newer, but this copy does not
/// update itself. The errors say which step failed.
async fn check(app: &AppHandle) -> Result<Option<(String, bool)>, String> {
    let updater = app.updater_builder().timeout(TIMEOUT).build().map_err(|e| format!("Could not start the check: {e}"))?;
    let Some(update) = updater.check().await.map_err(|e| format!("Could not reach GitHub: {e}"))? else { return Ok(None) };
    if !installed() {
        return Ok(Some((update.version.clone(), false)));
    }
    if DONE.lock().unwrap().as_deref() == Some(update.version.as_str()) {
        return Ok(Some((update.version.clone(), true)));
    }
    let bytes = update.download(|_, _| {}, || {}).await.map_err(|e| format!("Download failed: {e}"))?;
    #[cfg(not(windows))]
    update.install(bytes).map_err(|e| format!("Could not install it: {e}"))?;
    #[cfg(windows)]
    win::keep(&update, bytes).map_err(|e| format!("Could not keep the installer: {e}"))?;
    *DONE.lock().unwrap() = Some(update.version.clone());
    Ok(Some((update.version.clone(), true)))
}

// ───────────────────────────── commands ─────────────────────────────

#[tauri::command(async)]
pub fn update_status(app: AppHandle) -> Status {
    status(&app)
}

/// Run on a plain thread of its own. A check uses `block_on`, which panics (and so aborts the app) when called
/// from a thread of the async runtime, and that is where Tauri runs commands.
fn off_runtime<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    std::thread::spawn(f).join().map_err(|_| "The update check stopped unexpectedly".to_string())
}

/// "Check now" in Settings: works whether automatic updates are on or off.
#[tauri::command(async)]
pub fn update_check(app: AppHandle) -> Result<Status, String> {
    off_runtime(move || check_now(&app))
}

/// "Restart now": open the new version. macOS and Linux already have it on disk; on Windows this runs the
/// downloaded installer quietly and reopens.
#[tauri::command(async)]
pub fn update_restart(app: AppHandle) -> Result<(), String> {
    log("restart to update");
    #[cfg(windows)]
    {
        let a = app.clone();
        off_runtime(move || win::install_now(&a))??;
    }
    app.restart()
}

/// Windows: run a downloaded installer when Deskveet quits. Call from the exit event; does not return when
/// an update is installed.
pub fn on_exit(app: &AppHandle) {
    #[cfg(windows)]
    win::install_on_exit(app);
    #[cfg(not(windows))]
    let _ = app;
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::path::PathBuf;
    use tauri_plugin_updater::Update;

    /// The downloaded installer of the newest version, named after it; at most one is kept.
    fn dir() -> PathBuf {
        crate::platform::cache_dir().join("update")
    }

    fn waiting() -> Option<(String, PathBuf)> {
        std::fs::read_dir(dir()).ok()?.flatten().find_map(|e| {
            let p = e.path();
            let v = p.file_stem()?.to_str()?.to_string();
            (p.extension()? == "exe").then_some((v, p))
        })
    }

    /// Keep a verified installer for later (replacing an older one).
    pub fn keep(update: &Update, bytes: Vec<u8>) -> Result<(), String> {
        let _ = std::fs::remove_dir_all(dir());
        std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
        std::fs::write(dir().join(format!("{}.exe", update.version)), bytes).map_err(|e| e.to_string())
    }

    /// Install the waiting update through the updater, which checks it again and runs the installer quietly.
    /// `restart` opens the new version afterwards. Does not return when the installer starts.
    fn install(app: &AppHandle, restart: bool) -> Result<(), String> {
        let Some((version, path)) = waiting() else { return Ok(()) };
        let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
        let updater = app.updater_builder().timeout(Duration::from_secs(8)).restart_after_install(restart).build().map_err(|e| e.to_string())?;
        let update = tauri::async_runtime::block_on(updater.check()).map_err(|e| e.to_string())?;
        match update {
            Some(u) if u.version == version => u.install(bytes).map_err(|e| e.to_string()),
            // a newer one came out (it downloads later), or this one was withdrawn
            _ => {
                let _ = std::fs::remove_dir_all(dir());
                Ok(())
            }
        }
    }

    /// At start: when an installer is waiting from last time, install it before the window is used, and
    /// reopen as the new version.
    pub fn install_waiting(app: &AppHandle) {
        if waiting().is_none() || !enabled(app) {
            return;
        }
        let w = app.get_webview_window("main");
        if let Some(w) = &w {
            let _ = w.hide();
        }
        // returns only when it could not install (offline, say); then carry on with this version
        let _ = install(app, true);
        if let Some(w) = &w {
            let _ = w.show();
        }
    }

    /// "Install and restart" in Settings.
    pub fn install_now(app: &AppHandle) -> Result<(), String> {
        install(app, true)
    }

    pub fn install_on_exit(app: &AppHandle) {
        if enabled(app) {
            let _ = install(app, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::off_runtime;

    #[test]
    fn a_check_started_from_a_command_does_not_block_on_inside_the_runtime() {
        // Commands run on the async runtime; calling block_on there panics. off_runtime moves it to a plain thread.
        let got = tauri::async_runtime::block_on(async { off_runtime(|| tauri::async_runtime::block_on(async { 7 })) });
        assert_eq!(got, Ok(7));
    }
}
