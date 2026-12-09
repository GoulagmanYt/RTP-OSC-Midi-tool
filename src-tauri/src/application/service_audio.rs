use tauri::{AppHandle, Window};

use crate::{
    error::CommandError,
    plugin_probe::probe_plugins_isolated,
    tauri::{
        state::AppState,
        utils::{
            audio_settings_from_config, fallback_vst_path, open_folder_in_explorer,
            retain_instrument_entries, save_vst_cache_to_disk,
        },
    },
    types::{legacy_path_plugin_id, AudioDeviceEntry, BridgeStatus, VstParameter, VstPluginEntry},
    vst_scan::{default_vst_scan_roots, scan_vst_plugins_in_roots_cached},
};

use super::service_common::{
    audio_error, frontend_logger, persist_resolved_audio_device, with_audio_status,
};

pub fn list_audio_backends(state: &AppState) -> Vec<String> {
    state.audio.list_backends()
}

pub fn list_audio_devices(backend: Option<String>, state: &AppState) -> Vec<AudioDeviceEntry> {
    state.audio.list_devices(backend)
}

pub fn list_vst_plugins(state: &AppState) -> Vec<VstPluginEntry> {
    state
        .vst_cache
        .lock()
        .clone()
        .map(retain_instrument_entries)
        .unwrap_or_default()
}

/// Serializes VST catalogue mutations (refresh sweeps and retests).
/// Lock order: `VST_CATALOGUE_LOCK` -> `config_change` -> `vst_cache`; never
/// acquire `VST_CATALOGUE_LOCK` while holding either of the others.
static VST_CATALOGUE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
static VST_REFRESH_IN_FLIGHT: parking_lot::Mutex<bool> = parking_lot::Mutex::new(false);
static VST_REFRESH_DONE: parking_lot::Condvar = parking_lot::Condvar::new();

struct RefreshFlightGuard;

impl Drop for RefreshFlightGuard {
    fn drop(&mut self) {
        *VST_REFRESH_IN_FLIGHT.lock() = false;
        VST_REFRESH_DONE.notify_all();
    }
}

pub fn refresh_vst_plugins(state: &AppState) -> Vec<VstPluginEntry> {
    // Coalesce concurrent refreshes: if another refresh sweep is already in
    // flight, wait until it completes and reuse its populated cache. A
    // concurrent retest only holds `VST_CATALOGUE_LOCK`, so a refresh still
    // runs once the retest finishes.
    let _flight_guard = {
        let mut in_flight = VST_REFRESH_IN_FLIGHT.lock();
        if *in_flight {
            while *in_flight {
                VST_REFRESH_DONE.wait(&mut in_flight);
            }
            drop(in_flight);
            if let Some(entries) = state.vst_cache.lock().clone() {
                return retain_instrument_entries(entries);
            }
            // Cache is still empty (e.g. an unrelated AppState or empty roots):
            // fall through to acquire a fresh flight slot.
            in_flight = VST_REFRESH_IN_FLIGHT.lock();
            while *in_flight {
                VST_REFRESH_DONE.wait(&mut in_flight);
            }
        }
        *in_flight = true;
        RefreshFlightGuard
    };
    let _catalogue = VST_CATALOGUE_LOCK.lock();
    let mut roots = default_vst_scan_roots();
    let cfg = {
        let _guard = state.config_change.lock();
        state.config_store.load()
    };
    for custom in &cfg.audio.vst_scan_paths {
        let path = std::path::PathBuf::from(custom);
        if path.exists() && !roots.iter().any(|root| root == &path) {
            roots.push(path);
        }
    }
    if roots.is_empty() {
        return state
            .vst_cache
            .lock()
            .clone()
            .map(retain_instrument_entries)
            .unwrap_or_default();
    }

    let cached = state.vst_cache.lock().clone().unwrap_or_default();
    let plugins =
        retain_instrument_entries(scan_vst_plugins_in_roots_cached(&roots, &cached, false));
    *state.vst_cache.lock() = Some(plugins.clone());
    save_vst_cache_to_disk(&plugins);
    let configured_id_is_valid = cfg
        .audio
        .vst_plugin_id
        .as_ref()
        .is_some_and(|id| plugins.iter().any(|entry| entry.id == *id));
    if !configured_id_is_valid {
        if let Some(path) = cfg.audio.vst_path.as_deref() {
            let legacy_match = cfg.audio.vst_plugin_id.as_deref().and_then(|legacy_id| {
                plugins.iter().find(|entry| {
                    entry.path.eq_ignore_ascii_case(path)
                        && entry.supported
                        && legacy_path_plugin_id(
                            &entry.format,
                            &entry.path,
                            entry.class_uid.as_deref(),
                            entry.sub_plugin_id,
                            &entry.architecture,
                        ) == legacy_id
                })
            });
            if let Some(entry) = legacy_match.or_else(|| {
                if cfg.audio.vst_plugin_id.is_some() {
                    return None;
                }
                plugins
                    .iter()
                    .find(|entry| entry.path.eq_ignore_ascii_case(path) && entry.supported)
            }) {
                let _guard = state.config_change.lock();
                let mut latest_cfg = state.config_store.load();
                let still_matches_path = latest_cfg
                    .audio
                    .vst_path
                    .as_deref()
                    .is_some_and(|p| p.eq_ignore_ascii_case(path));
                let still_needs_migration = !latest_cfg
                    .audio
                    .vst_plugin_id
                    .as_ref()
                    .is_some_and(|id| plugins.iter().any(|e| e.id == *id));
                if still_matches_path
                    && still_needs_migration
                    && latest_cfg.audio.vst_plugin_id == cfg.audio.vst_plugin_id
                {
                    latest_cfg.audio.vst_plugin_id = Some(entry.id.clone());
                    latest_cfg.version = crate::config::AppConfig::CURRENT_VERSION;
                    let _ = state.config_store.save(&latest_cfg);
                }
            }
        }
    }
    plugins
}

pub fn retest_vst_plugin(id: &str, state: &AppState) -> Result<VstPluginEntry, CommandError> {
    let _catalogue = VST_CATALOGUE_LOCK.lock();
    let cached = state.vst_cache.lock().clone().unwrap_or_default();
    let previous = cached
        .iter()
        .find(|entry| entry.id == id)
        .cloned()
        .ok_or_else(|| audio_error("audio.vst-not-found", "VST catalogue entry not found"))?;
    let validated_path = crate::config::validate_vst_file_path(&previous.path)
        .map_err(|error| audio_error("audio.vst-path-invalid", error))?;
    if crate::config::has_reparse_point_or_symlink(&validated_path).unwrap_or(true) {
        return Err(audio_error(
            "audio.vst-path-invalid",
            "Refusing to probe VST through symbolic link or reparse point",
        ));
    }
    if crate::plugin_probe::is_vst3_path(&validated_path)
        && !crate::plugin_probe::validate_vst3_bundle_interior(&validated_path).unwrap_or(false)
    {
        return Err(audio_error(
            "audio.vst-path-invalid",
            "Refusing to probe VST3 bundle with symbolic link, reparse point, or UNC target",
        ));
    }
    let tested_entries =
        probe_plugins_isolated(&validated_path, std::time::Duration::from_secs(60));
    let tested = tested_entries
        .iter()
        .find(|entry| entry.id == id)
        .or_else(|| tested_entries.iter().find(|entry| entry.supported))
        .or_else(|| tested_entries.first())
        .cloned()
        .ok_or_else(|| audio_error("audio.vst-probe-empty", "VST probe returned no classes"))?;
    let mut cache_guard = state.vst_cache.lock();
    let mut updated = cache_guard.clone().unwrap_or_default();
    updated.retain(|entry| !entry.path.eq_ignore_ascii_case(&previous.path));
    updated.extend(tested_entries);
    updated.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    *cache_guard = Some(updated.clone());
    drop(cache_guard);
    save_vst_cache_to_disk(&updated);
    Ok(tested)
}

pub fn open_vst_folder(id: &str, state: &AppState) -> Result<(), CommandError> {
    let entry = state
        .vst_cache
        .lock()
        .as_ref()
        .and_then(|entries| entries.iter().find(|entry| entry.id == id).cloned())
        .ok_or_else(|| audio_error("audio.vst-not-found", "VST catalogue entry not found"))?;
    let validated = crate::config::validate_local_file_path(&entry.path, &[])
        .map_err(|error| audio_error("audio.open-vst-folder-failed", error))?;
    let target_dir = if validated.is_dir() {
        validated
    } else {
        validated
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or(validated)
    };
    let canonical = target_dir
        .canonicalize()
        .map_err(|error| audio_error("audio.open-vst-folder-failed", error.to_string()))?;
    if crate::config::is_unc_or_device_path(&canonical) || !canonical.is_dir() {
        return Err(audio_error(
            "audio.open-vst-folder-failed",
            "Target VST path is not a valid local directory",
        ));
    }
    open_folder_in_explorer(&canonical)
        .map_err(|error| audio_error("audio.open-vst-folder-failed", error))?;
    Ok(())
}

pub fn list_vst_parameters(state: &AppState) -> Result<Vec<VstParameter>, CommandError> {
    state
        .audio
        .list_vst_parameters()
        .map_err(|err| audio_error("audio.list-vst-parameters-failed", err.to_string()))
}

pub fn set_vst_parameter(index: usize, value: f32, state: &AppState) -> Result<(), CommandError> {
    state
        .audio
        .set_vst_parameter(index, value)
        .map_err(|err| audio_error("audio.set-vst-parameter-failed", err.to_string()))
}

pub fn open_vst_ui(app: &AppHandle, window: &Window, state: &AppState) -> Result<(), CommandError> {
    let _change = state.config_change.lock();
    let cfg = state.config_store.load();
    if !cfg.audio.enabled {
        return Err(audio_error(
            "audio.disabled",
            "Audio engine is disabled in settings",
        ));
    }

    let logger = frontend_logger(window, state);
    if !state.audio.is_running() {
        state
            .audio
            .start(
                audio_settings_from_config(&cfg),
                fallback_vst_path(app),
                logger.clone(),
            )
            .map_err(|err| audio_error("audio.start-failed", err.to_string()))?;
        persist_resolved_audio_device(&cfg, state, &_change);
    }
    state
        .audio
        .open_vst_ui(app.clone())
        .map_err(|err| audio_error("audio.open-vst-ui-failed", err.to_string()))
}

pub fn close_vst_ui(app: &AppHandle, state: &AppState) -> Result<(), CommandError> {
    state
        .audio
        .close_vst_ui(app.clone())
        .map_err(|err| audio_error("audio.close-vst-ui-failed", err.to_string()))
}

pub fn set_master_gain(gain_db: f32, state: &AppState) -> Result<(), CommandError> {
    if !gain_db.is_finite() {
        return Err(audio_error(
            "audio.invalid-gain",
            "Gain must be a finite number",
        ));
    }
    let clamped_gain = gain_db.clamp(-60.0, 12.0);
    state
        .audio
        .set_gain(clamped_gain)
        .map_err(|err| audio_error("audio.set-gain-failed", err.to_string()))
}

pub fn set_audio_limiter(enabled: bool, state: &AppState) -> Result<(), CommandError> {
    state
        .audio
        .set_limiter_enabled(enabled)
        .map_err(|err| audio_error("audio.set-limiter-failed", err.to_string()))
}

pub fn set_vst_eq(
    settings: crate::config::VstEqSettings,
    state: &AppState,
) -> Result<(), CommandError> {
    if !settings.low_shelf.frequency_hz.is_finite()
        || !settings.low_shelf.gain_db.is_finite()
        || !settings.mid_peak.frequency_hz.is_finite()
        || !settings.mid_peak.gain_db.is_finite()
        || !settings.mid_peak.q.is_finite()
        || !settings.high_shelf.frequency_hz.is_finite()
        || !settings.high_shelf.gain_db.is_finite()
    {
        return Err(audio_error(
            "audio.invalid-eq",
            "VST EQ settings must contain only finite numbers",
        ));
    }
    // Avoid ConfigStore disk I/O on the command thread: use the engine's live rate.
    let sample_rate = state
        .audio
        .current_sample_rate()
        .filter(|rate| *rate > 0)
        .unwrap_or(48_000);
    let normalized = settings.normalized(sample_rate);
    state
        .audio
        .set_vst_eq(normalized)
        .map_err(|err| audio_error("audio.set-eq-failed", err.to_string()))
}

pub fn ping_audio(app: &AppHandle, window: &Window, state: &AppState) -> Result<(), CommandError> {
    let _change = state.config_change.lock();
    let cfg = state.config_store.load();
    if !cfg.audio.enabled {
        return Err(audio_error(
            "audio.disabled",
            "Audio engine is disabled in settings",
        ));
    }
    let logger = frontend_logger(window, state);
    if !state.audio.is_running() {
        state
            .audio
            .start(
                audio_settings_from_config(&cfg),
                fallback_vst_path(app),
                logger.clone(),
            )
            .map_err(|err| audio_error("audio.start-failed", err.to_string()))?;
        persist_resolved_audio_device(&cfg, state, &_change);
    }
    state
        .audio
        .ping()
        .map_err(|err| audio_error("audio.ping-failed", err.to_string()))
}

pub fn reload_vst(
    app: &AppHandle,
    window: &Window,
    state: &AppState,
) -> Result<BridgeStatus, CommandError> {
    let _change = state.config_change.lock();
    let cfg = state.config_store.load();
    if !cfg.audio.enabled {
        return Err(audio_error(
            "audio.disabled",
            "Audio engine is disabled in settings",
        ));
    }
    let logger = frontend_logger(window, state);
    state
        .audio
        .reload(
            audio_settings_from_config(&cfg),
            fallback_vst_path(app),
            logger,
        )
        .map_err(|err| audio_error("audio.reload-failed", err.to_string()))?;
    persist_resolved_audio_device(&cfg, state, &_change);
    let status = state.bridge.status(&cfg);
    Ok(with_audio_status(status, &state.audio))
}
