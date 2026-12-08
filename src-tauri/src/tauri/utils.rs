//! Fonctions utilitaires pour l'interface Tauri.

use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

use crate::{config::Config, types::VstPluginEntry};
use tauri::{AppHandle, Manager};

use crate::tauri::state::AppState;

/// Run a Tauri/Tokio future from synchronous lifecycle code without nesting a
/// runtime on a Tokio worker. Tokio's Runtime::block_on deliberately panics in
/// that situation; an external scoped thread may safely drive the same runtime.
pub fn safe_block_on<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            match scope
                .spawn(move || ::tauri::async_runtime::block_on(future))
                .join()
            {
                Ok(output) => output,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        })
    } else {
        ::tauri::async_runtime::block_on(future)
    }
}

pub fn config_dir_path() -> Result<PathBuf, String> {
    crate::app_paths::config_dir()
        .ok_or_else(|| "Impossible de determiner le dossier de configuration".to_string())
}

pub fn log_file_path() -> Result<PathBuf, String> {
    Ok(config_dir_path()?.join("app.log"))
}

pub fn read_log_tail(max_bytes: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    if max_bytes == 0 {
        return String::new();
    }
    let Ok(path) = log_file_path() else {
        return String::new();
    };
    let Ok(mut file) = crate::config::open_file_no_reparse(&path) else {
        return String::new();
    };
    let Ok(metadata) = file.metadata() else {
        return String::new();
    };
    let len = metadata.len();
    let to_read = (max_bytes as u64).min(len) as usize;
    if len > to_read as u64 && file.seek(SeekFrom::End(-(to_read as i64))).is_err() {
        return String::new();
    }
    let mut data = Vec::with_capacity(to_read);
    if file.take(to_read as u64).read_to_end(&mut data).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&data).to_string()
}

pub fn vst_cache_path() -> Result<PathBuf, String> {
    Ok(config_dir_path()?.join("vst_cache.json"))
}

pub fn retain_instrument_entries(entries: Vec<VstPluginEntry>) -> Vec<VstPluginEntry> {
    entries
        .into_iter()
        .map(|mut entry| {
            entry.refresh_derived_fields();
            entry
        })
        .collect::<Vec<_>>()
}

const MAX_VST_CACHE_BYTES: usize = 16 * 1024 * 1024;

pub fn load_vst_cache_from_disk() -> Option<Vec<VstPluginEntry>> {
    let path = vst_cache_path().ok()?;
    let raw = crate::config::read_bounded_string(&path, MAX_VST_CACHE_BYTES).ok()?;
    serde_json::from_str::<Vec<VstPluginEntry>>(&raw)
        .ok()
        .map(|entries| {
            let valid = entries
                .into_iter()
                .filter(|entry| {
                    crate::config::validate_vst_file_path(&entry.path).is_ok_and(|validated| {
                        !crate::config::has_reparse_point_or_symlink(&validated).unwrap_or(true)
                    })
                })
                .collect();
            retain_instrument_entries(valid)
        })
}

pub fn save_vst_cache_to_disk(entries: &[VstPluginEntry]) {
    let Ok(path) = vst_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let Ok(raw) = serde_json::to_string(entries) else {
        return;
    };
    let _ = crate::atomic_file::write_atomically(&path, raw.as_bytes());
}

pub fn open_folder_in_explorer(path: &Path) -> Result<(), String> {
    if !path.is_dir()
        || crate::config::is_unc_or_device_path(path)
        || crate::config::has_reparse_point_or_symlink(path).unwrap_or(true)
    {
        return Err("Target path must be an existing local directory".to_string());
    }
    #[cfg(target_os = "windows")]
    {
        let raw = path.to_string_lossy();
        if raw.starts_with('/') {
            return Err("Invalid Windows directory path".to_string());
        }
        let display_path = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let explorer = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map(|root| root.join("explorer.exe"))
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\explorer.exe"));
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = Command::new(explorer);
        command.arg(display_path).creation_flags(CREATE_NO_WINDOW);
        command.spawn().map_err(|e| e.to_string()).map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())
            .map(|_| ())
    }
    #[cfg(target_os = "linux")]
    {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())
            .map(|_| ())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err("Open folder not supported on this platform".to_string())
    }
}

pub fn sync_runtime_logging(config: &Config, dev_logging: &Arc<std::sync::atomic::AtomicBool>) {
    let verbose = config.ui.developer_mode && config.logging.verbose;
    dev_logging.store(verbose, std::sync::atomic::Ordering::Relaxed);
    crate::logger::set_global_dev_mode(verbose);
}

pub fn sync_rtp_discovery(config: &Config, state: &AppState, app: &AppHandle) {
    let local_port = state
        .bridge
        .status(config)
        .rtp_bound_port
        .unwrap_or(config.rtp.port);
    state
        .rtp_discovery
        .set_local_session(config.rtp.session_name.clone(), local_port);
    if config.rtp.remote_enabled {
        state.rtp_discovery.start(app.clone());
    } else {
        state.rtp_discovery.stop();
    }
}

pub fn audio_settings_from_config(config: &Config) -> crate::audio::AudioSettings {
    let eq_key = config
        .audio
        .vst_plugin_id
        .as_deref()
        .unwrap_or(crate::config::BUNDLED_VST_EQ_KEY);
    crate::audio::AudioSettings {
        enabled: config.audio.enabled,
        game_mode: config.audio.game_mode,
        backend: config.audio.backend.clone(),
        device: config.audio.device.clone(),
        device_id: config.audio.device_id.clone(),
        sample_rate: config.audio.sample_rate,
        buffer_size: config.audio.buffer_size,
        render_ahead_blocks: config.audio.render_ahead_blocks,
        dsp_thread_priority: config.audio.dsp_thread_priority,
        gain_db: config.audio.gain_db,
        limiter_enabled: config.audio.limiter_enabled,
        vst_eq: config
            .audio
            .vst_eq_by_plugin
            .get(eq_key)
            .cloned()
            .unwrap_or_default(),
        vst_plugin_id: config.audio.vst_plugin_id.clone(),
        vst_path: config.audio.vst_path.clone(),
    }
}

pub fn fallback_vst_path(app: &AppHandle) -> Option<PathBuf> {
    let resolver = app.path();
    resolver
        .resolve("Keyzone Classic.dll", tauri::path::BaseDirectory::Resource)
        .ok()
        .or_else(|| {
            resolver
                .resolve(
                    "Bitsonic/Keyzone Classic.dll",
                    tauri::path::BaseDirectory::Resource,
                )
                .ok()
        })
}

#[cfg(test)]
mod async_tests {
    use super::safe_block_on;

    #[test]
    fn safe_block_on_does_not_nest_the_current_tokio_runtime() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        runtime.block_on(async {
            assert_eq!(safe_block_on(async { 42u32 }), 42);
        });
    }
}
