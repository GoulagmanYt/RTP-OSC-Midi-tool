use std::{
    fs::{create_dir_all, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
};

use chrono::Local;
use parking_lot::Mutex;
use tauri::{Emitter, Manager, Window};

use crate::types::LogEvent;

static LOG_FILE: LazyLock<Mutex<Option<(std::fs::File, u64)>>> = LazyLock::new(|| Mutex::new(None));
static LAST_LOG_OPEN_ATTEMPT: LazyLock<Mutex<Option<std::time::Instant>>> =
    LazyLock::new(|| Mutex::new(None));
static LOG_FILE_NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;
const LOG_OPEN_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

pub fn set_log_file_name(name: &'static str) {
    let _ = LOG_FILE_NAME.set(name);
}
static GLOBAL_DEV_MODE: AtomicBool = AtomicBool::new(false);
static LOG_ALL_TO_FILE: AtomicBool = AtomicBool::new(false);
static LOGS_ENABLED: AtomicBool = AtomicBool::new(true);

fn refresh_log_level() {
    if !LOGS_ENABLED.load(Ordering::Relaxed) {
        log::set_max_level(log::LevelFilter::Off);
    } else if GLOBAL_DEV_MODE.load(Ordering::Relaxed) || LOG_ALL_TO_FILE.load(Ordering::Relaxed) {
        log::set_max_level(log::LevelFilter::Debug);
    } else {
        log::set_max_level(log::LevelFilter::Info);
    }
}

pub fn set_global_dev_mode(enabled: bool) {
    GLOBAL_DEV_MODE.store(enabled, Ordering::Relaxed);
    refresh_log_level();
}

pub fn set_log_all_to_file(enabled: bool) {
    LOG_ALL_TO_FILE.store(enabled, Ordering::Relaxed);
    refresh_log_level();
}

pub fn set_logs_enabled(enabled: bool) {
    LOGS_ENABLED.store(enabled, Ordering::Relaxed);
    refresh_log_level();
}

pub fn logs_enabled() -> bool {
    LOGS_ENABLED.load(Ordering::Relaxed)
}

pub fn should_log_debug() -> bool {
    LOGS_ENABLED.load(Ordering::Relaxed)
        && (GLOBAL_DEV_MODE.load(Ordering::Relaxed) || LOG_ALL_TO_FILE.load(Ordering::Relaxed))
}

#[derive(Clone)]
pub struct FrontendLogger {
    window: Window,
    dev_enabled: Arc<AtomicBool>,
}

impl FrontendLogger {
    pub fn new(window: Window, dev_enabled: Arc<AtomicBool>) -> Self {
        let _ = &*LOG_DISPATCH;
        // Sync global state on init
        set_global_dev_mode(dev_enabled.load(Ordering::Relaxed));
        Self {
            window,
            dev_enabled,
        }
    }

    pub fn app_handle(&self) -> tauri::AppHandle {
        self.window.app_handle().clone()
    }

    pub fn info(&self, message: impl Into<String>) {
        self.emit("info", message);
    }

    pub fn warn(&self, message: impl Into<String>) {
        self.emit("warn", message);
    }

    pub fn error(&self, message: impl Into<String>) {
        self.emit("error", message);
    }

    pub fn debug(&self, message: impl Into<String>) {
        self.emit("debug", message);
    }

    fn emit(&self, level: &str, message: impl Into<String>) {
        if !LOGS_ENABLED.load(Ordering::Relaxed) {
            return;
        }
        let dev = self.dev_enabled.load(Ordering::Relaxed);
        if dev != GLOBAL_DEV_MODE.load(Ordering::Relaxed) {
            set_global_dev_mode(dev);
        }
        dispatch_log(LogJob {
            level: level.into(),
            message: message.into(),
            window: Some((
                self.window.app_handle().clone(),
                self.window.label().to_owned(),
            )),
            dev,
        });
    }
}

struct LogJob {
    level: String,
    message: String,
    window: Option<(tauri::AppHandle, String)>,
    dev: bool,
}
pub static DROPPED_LOGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const LOG_QUEUE_CAPACITY: usize = 256;
const LOG_HEADROOM_THRESHOLD: usize = 192;
static LOG_DISPATCH: LazyLock<Option<crossbeam_channel::Sender<LogJob>>> = LazyLock::new(|| {
    let (tx, rx) = crossbeam_channel::bounded::<LogJob>(LOG_QUEUE_CAPACITY);
    match std::thread::Builder::new()
        .name("diagnostic-logs".into())
        .spawn(move || {
            ensure_file_logger();
            for job in rx {
                if let Some((app, label)) = job.window {
                    if job.level != "debug" || job.dev {
                        let _ = app.emit_to(
                            label,
                            "log:entry",
                            LogEvent::new(&job.level, job.message.clone()),
                        );
                    }
                }
                if job.dev
                    || LOG_ALL_TO_FILE.load(Ordering::Relaxed)
                    || job.level == "error"
                    || job.level == "warn"
                {
                    append_file_log(&job.level, &job.message);
                }
                match job.level.as_str() {
                    "error" => log::error!("{}", job.message),
                    "warn" => log::warn!("{}", job.message),
                    "debug" => log::debug!("{}", job.message),
                    _ => log::info!("{}", job.message),
                }
            }
        }) {
        Ok(_) => Some(tx),
        Err(error) => {
            log::error!("Failed to spawn diagnostic logging thread: {error}");
            None
        }
    }
});
fn dispatch_log(job: LogJob) {
    let Some(tx) = LOG_DISPATCH.as_ref() else {
        DROPPED_LOGS.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if tx.len() >= LOG_HEADROOM_THRESHOLD && !matches!(job.level.as_str(), "warn" | "error") {
        // Reserve the remaining queue slots for warnings and errors.
        DROPPED_LOGS.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if tx.try_send(job).is_err() {
        DROPPED_LOGS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Escape CR/LF so untrusted text cannot forge additional log lines.
fn sanitize_log_message(message: &str) -> std::borrow::Cow<'_, str> {
    if message.contains(['\r', '\n']) {
        std::borrow::Cow::Owned(message.replace('\r', "\\r").replace('\n', "\\n"))
    } else {
        std::borrow::Cow::Borrowed(message)
    }
}

fn open_log_file_checked(
    path: &std::path::Path,
    truncate: bool,
) -> std::io::Result<(std::fs::File, u64)> {
    if crate::config::has_reparse_point_or_symlink(path)? {
        return Err(std::io::Error::other(
            "refusing to open log file through symlink or reparse point",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if !truncate {
        opts.append(true);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(path)?;
    crate::config::verify_handle_not_reparse(&file)?;
    if truncate {
        file.set_len(0)?;
    }
    let len = if truncate {
        0
    } else {
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };
    Ok((file, len))
}

fn try_reopen_log_file(guard: &mut Option<(std::fs::File, u64)>, respect_backoff: bool) {
    if respect_backoff {
        let mut last_attempt = LAST_LOG_OPEN_ATTEMPT.lock();
        if last_attempt.is_some_and(|prev| prev.elapsed() < LOG_OPEN_RETRY_BACKOFF) {
            return;
        }
        *last_attempt = Some(std::time::Instant::now());
    } else {
        *LAST_LOG_OPEN_ATTEMPT.lock() = Some(std::time::Instant::now());
    }
    if let Some(path) = log_file_path() {
        if let Some(parent) = path.parent() {
            let _ = create_dir_all(parent);
        }
        if let Ok(entry) = open_log_file_checked(&path, false) {
            *guard = Some(entry);
        }
    }
}

fn ensure_file_logger() {
    let mut guard = LOG_FILE.lock();
    if guard.is_some() {
        return;
    }
    try_reopen_log_file(&mut guard, false);
}

/// Logger utilisable hors UI (ex: thread audio) pour consigner dans app.log et dans env_logger.
pub fn background_log(level: &str, message: impl Into<String>) {
    if !LOGS_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    dispatch_log(LogJob {
        level: level.into(),
        message: message.into(),
        window: None,
        dev: GLOBAL_DEV_MODE.load(Ordering::Relaxed),
    });
}

pub fn clear_log_file() -> Result<(), String> {
    let path = log_file_path().ok_or_else(|| "Log file path unavailable".to_string())?;
    if let Some(parent) = path.parent() {
        create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut guard = LOG_FILE.lock();
    *guard = None;
    let reopened = open_log_file_checked(&path, true).map_err(|e| e.to_string())?;
    *guard = Some(reopened);
    Ok(())
}

fn log_file_path() -> Option<PathBuf> {
    let file_name = LOG_FILE_NAME.get().copied().unwrap_or("app.log");
    crate::app_paths::config_dir().map(|dir| dir.join(file_name))
}

fn rotate_log_if_needed(guard: &mut Option<(std::fs::File, u64)>) {
    let Some((_, len)) = guard.as_ref() else {
        return;
    };
    if *len < MAX_LOG_FILE_BYTES {
        return;
    }
    let Some(path) = log_file_path() else {
        return;
    };
    *guard = None;
    let backup = path.with_extension("log.1");
    if crate::config::has_reparse_point_or_symlink(&backup).unwrap_or(true) {
        let _ = std::fs::remove_file(&path);
    } else {
        let _ = std::fs::remove_file(&backup);
        if std::fs::rename(&path, &backup).is_err() {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(entry) = open_log_file_checked(&path, false) {
        *guard = Some(entry);
    } else {
        *LAST_LOG_OPEN_ATTEMPT.lock() = Some(std::time::Instant::now());
    }
}

fn append_file_log(level: &str, message: &str) {
    let mut guard = LOG_FILE.lock();
    rotate_log_if_needed(&mut guard);
    if guard.is_none() {
        try_reopen_log_file(&mut guard, true);
    }
    if let Some((file, len)) = guard.as_mut() {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let message = sanitize_log_message(message);
        let line = format!("[{ts}] {level}: {message}\n");
        if file.write_all(line.as_bytes()).is_ok() {
            *len = len.saturating_add(line.len() as u64);
        }
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::sanitize_log_message;

    #[test]
    fn crlf_is_escaped_so_lines_cannot_be_forged() {
        assert_eq!(
            sanitize_log_message("dev\r\n[2026] error: fake"),
            "dev\\r\\n[2026] error: fake"
        );
        assert_eq!(sanitize_log_message("plain"), "plain");
    }

    #[test]
    fn headroom_threshold_leaves_room_for_warnings() {
        const { assert!(super::LOG_HEADROOM_THRESHOLD < super::LOG_QUEUE_CAPACITY) };
    }
}
