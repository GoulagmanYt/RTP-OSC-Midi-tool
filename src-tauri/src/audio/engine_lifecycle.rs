#![allow(deprecated)]

use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc, Arc,
    },
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    HostId,
};
use windows::Win32::UI::WindowsAndMessaging::DestroyWindow;

use crate::logger::{background_log, FrontendLogger};
use crate::plugin_probe::ensure_plugin_reference_in_app;
use crate::types::AudioDeviceEntry;

use super::{
    callback_midi::reset_all_notes,
    device_selection::{select_device, select_host},
    engine::{db_to_linear, requires_vst3_destructor_quarantine, AudioEngine},
    equalizer::PublishedEq,
    runtime_state::{
        AudioControls, AudioError, AudioLifecycleState, AudioRuntime, AudioSettings,
        AudioTelemetry, EditorWindow,
    },
    state_codec::{load_vst_state, save_vst_state_blocking},
    stream_runtime::build_stream,
    windows_tuning::apply_audio_process_tuning,
};

const ASIO_RETRY_DELAYS_MS: [u64; 6] = [0, 100, 250, 500, 1_000, 1_500];

fn validate_audio_settings(settings: &AudioSettings) -> Result<(), AudioError> {
    if settings.render_ahead_blocks > 2 {
        return Err(AudioError::Message(
            "renderAheadBlocks must be 0, 1 or 2".into(),
        ));
    }
    if !(8_000..=384_000).contains(&settings.sample_rate) {
        return Err(AudioError::Message(
            "Audio sample rate must be within 8000..=384000 Hz".into(),
        ));
    }
    if !(16..=8_192).contains(&settings.buffer_size) {
        return Err(AudioError::Message(
            "Audio buffer size must be within 16..=8192 frames".into(),
        ));
    }
    Ok(())
}

struct RetainedAudioDevice {
    device: cpal::Device,
    backend: String,
    name: String,
    id: Option<String>,
}

// CPAL intentionally makes platform devices !Send for the most restrictive
// backend. This wrapper is used only to hand a Windows ASIO device from the UI
// thread that loads the COM driver to the serialized audio lifecycle caller.
// The resulting runtime is already kept behind the same lifecycle gate.
struct MainThreadAudioDevice(cpal::Device);
unsafe impl Send for MainThreadAudioDevice {}

fn acquire_asio_device_on_main_thread(
    backend: Option<String>,
    preferred_id: Option<String>,
    preferred_name: Option<String>,
    logger: &FrontendLogger,
) -> Result<Option<cpal::Device>, AudioError> {
    let acquire = move || {
        let host = select_host(backend.as_deref())
            .ok_or_else(|| AudioError::Message("ASIO host not available".into()))?;
        Ok(select_device(
            &host,
            preferred_id.as_deref(),
            preferred_name.as_deref(),
        ))
    };

    if super::thread_affinity::is_main_ui_thread() {
        logger.debug("Enumerating ASIO devices directly on the main UI thread");
        return acquire();
    }

    let (tx, rx) = mpsc::sync_channel(1);
    logger.debug("Scheduling ASIO device enumeration on the main UI thread");
    logger
        .app_handle()
        .run_on_main_thread(move || {
            let result = acquire().map(|device| device.map(MainThreadAudioDevice));
            let _ = tx.send(result);
        })
        .map_err(|_| {
            AudioError::Message("Failed to schedule ASIO enumeration on main thread".into())
        })?;

    rx.recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|_| AudioError::Message("Timed out enumerating ASIO devices".into()))?
        .map(|device| device.map(|device| device.0))
}

fn restore_vst_state_thread_affine(
    plugin: &Arc<parking_lot::Mutex<super::runtime_state::PluginBackend>>,
    parameter_cache: &Arc<parking_lot::Mutex<Vec<crate::types::VstParameter>>>,
    vst_plugin: &crate::types::VstPluginEntry,
    logger: &FrontendLogger,
) -> Result<std::collections::BTreeMap<usize, f32>, AudioError> {
    if super::thread_affinity::is_main_ui_thread() {
        load_vst_state(plugin, vst_plugin, logger);
        refresh_vst_parameter_cache(plugin, parameter_cache);
        return super::game_mode::restore_live_parameters(plugin, parameter_cache, vst_plugin);
    }

    let plugin = plugin.clone();
    let parameter_cache = parameter_cache.clone();
    let vst_plugin = vst_plugin.clone();
    let logger_for_main = logger.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    logger.debug("Scheduling VST state restoration on the main UI thread");
    logger
        .app_handle()
        .run_on_main_thread(move || {
            load_vst_state(&plugin, &vst_plugin, &logger_for_main);
            refresh_vst_parameter_cache(&plugin, &parameter_cache);
            let _ = tx.send(super::game_mode::restore_live_parameters(
                &plugin,
                &parameter_cache,
                &vst_plugin,
            ));
        })
        .map_err(|_| {
            AudioError::Message("Failed to schedule VST state restoration on main thread".into())
        })?;
    rx.recv_timeout(std::time::Duration::from_secs(30))
        .map_err(|_| AudioError::Message("Timed out restoring VST state on main thread".into()))?
}

fn refresh_vst_parameter_cache(
    plugin: &Arc<parking_lot::Mutex<super::runtime_state::PluginBackend>>,
    parameter_cache: &Arc<parking_lot::Mutex<Vec<crate::types::VstParameter>>>,
) {
    use rack::PluginInstance as _;
    use vst::plugin::Plugin as _;

    let mut plugin_guard = plugin.lock();
    let mut cache = parameter_cache.lock();
    match &mut *plugin_guard {
        super::runtime_state::PluginBackend::Vst2 { instance, .. } => {
            let parameters = instance.get_parameter_object();
            for parameter in cache.iter_mut() {
                parameter.value = super::plugin_host::normalized_parameter_value(
                    parameters.get_parameter(parameter.index as i32),
                );
            }
        }
        super::runtime_state::PluginBackend::Vst3 { instance, .. } => {
            for parameter in cache.iter_mut() {
                if let Ok(value) = instance.get_parameter(parameter.index) {
                    parameter.value = super::plugin_host::normalized_parameter_value(value);
                }
            }
        }
        #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
        super::runtime_state::PluginBackend::Remote { .. } => {}
    }
}

fn finalize_checkpoint_save(
    live_parameters: &parking_lot::Mutex<std::collections::BTreeMap<usize, f32>>,
    result: Result<(), String>,
) -> Result<(), String> {
    if result.is_ok() {
        live_parameters.lock().clear();
    }
    result
}

fn try_enter_immediate_panic<'a>(
    maintenance: &AtomicBool,
    telemetry: &'a AudioTelemetry,
) -> Option<super::callback_gate::CallbackAdmission<'a>> {
    if maintenance.load(Ordering::Acquire) {
        return None;
    }
    telemetry.callback_gate.try_enter()
}

pub(super) fn drop_plugin_thread_affine(
    plugin: Arc<parking_lot::Mutex<super::runtime_state::PluginBackend>>,
    vst_path: &Path,
    class_uid: Option<&str>,
    app_handle: Option<tauri::AppHandle>,
) {
    #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
    {
        let is_remote = matches!(
            &*plugin.lock(),
            super::runtime_state::PluginBackend::Remote { .. }
        );
        if is_remote {
            drop(plugin);
            return;
        }
    }

    if requires_vst3_destructor_quarantine(vst_path, class_uid) {
        background_log(
            "warn",
            format!(
                "Quarantining VST3 instance {:?}: native destructor is known to crash or block; memory will be reclaimed when the hosting process exits",
                vst_path
            ),
        );
        std::mem::forget(plugin);
        return;
    }

    if super::thread_affinity::is_main_ui_thread() {
        drop(plugin);
        return;
    }

    if let Some(handle) = app_handle {
        let (tx, rx) = mpsc::channel();
        // Keep ownership outside the closure so a fatal dispatch failure never
        // drops a thread-affine native plugin on the calling background thread.
        let pending_drop = Arc::new(parking_lot::Mutex::new(Some(plugin)));
        let pending_for_main = Arc::clone(&pending_drop);
        let scheduled = handle.run_on_main_thread(move || {
            let plugin = pending_for_main.lock().take();
            drop(plugin);
            let _ = tx.send(());
        });
        if scheduled.is_ok() {
            if rx
                .recv_timeout(super::runtime_state::vst_shutdown_timeout())
                .is_err()
            {
                background_log(
                    "warn",
                    "Timed out waiting for VST plugin drop on main thread",
                );
            }
        } else if let Some(plugin) = pending_drop.lock().take() {
            background_log(
                "warn",
                "Failed to schedule VST drop on main thread; leaking thread-affine plugin",
            );
            std::mem::forget(plugin);
        }
        return;
    }

    background_log(
        "warn",
        "Dropping native VST without AppHandle off main UI thread; leaking thread-affine plugin",
    );
    std::mem::forget(plugin);
}

impl AudioEngine {
    pub fn checkpoint_vst_state(&self, app_handle: tauri::AppHandle) -> Result<(), AudioError> {
        #[cfg(target_os = "windows")]
        if self.is_worker_enabled() {
            return crate::tauri::utils::safe_block_on(self.worker.save_state())
                .map_err(AudioError::Message);
        }

        let _control = self.control_gate.lock();
        if self.game_mode.load(Ordering::Acquire) {
            self.deferred_save_generation.fetch_add(1, Ordering::AcqRel);
            self.deferred_save.store(true, Ordering::Release);
            return self.persist_live_parameters();
        }
        // `begin_maintenance()` snapshots and persists accepted live parameters
        // after closing concurrent parameter admission, then drains pending updates.
        let maintenance = self.begin_maintenance()?;
        let Some(_lifecycle_guard) = self.lifecycle_gate.try_lock() else {
            return Err(AudioError::Message(
                "An audio start/reload/stop operation is already in progress".into(),
            ));
        };
        let (plugin, vst_plugin) = {
            let mut runtime_guard = self.runtime.lock();
            let runtime = runtime_guard
                .as_mut()
                .ok_or_else(|| AudioError::Message("Audio not started".into()))?;
            (runtime.plugin.clone(), runtime.vst_plugin.clone())
        };

        if super::thread_affinity::is_main_ui_thread() {
            let result = finalize_checkpoint_save(
                &self.live_parameters,
                super::state_codec::save_vst_state_checked(&plugin, &vst_plugin),
            );
            drop(maintenance);
            return result.map_err(AudioError::Message);
        }

        let plugin_for_main = plugin.clone();
        let live_parameters = self.live_parameters.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let scheduled = app_handle.run_on_main_thread(move || {
            let _maintenance = maintenance;
            let result = finalize_checkpoint_save(
                &live_parameters,
                super::state_codec::save_vst_state_checked(&plugin_for_main, &vst_plugin),
            );
            super::game_mode::finish_maintenance(_maintenance, || {
                let _ = tx.send(result);
            });
        });
        match scheduled {
            Ok(()) => rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .map_err(|_| AudioError::Message("Timed out saving VST state".into()))
                .and_then(|result| result.map_err(AudioError::Message)),
            Err(_) => Err(AudioError::Message(
                "Failed to schedule VST state save on main thread".into(),
            )),
        }
    }

    pub fn stop(&self, app_handle: Option<tauri::AppHandle>) {
        #[cfg(target_os = "windows")]
        if self.is_worker_enabled() {
            let _lifecycle_guard = self.lifecycle_gate.lock();
            self.lifecycle_state
                .store(AudioLifecycleState::Stopping as u8, Ordering::Release);
            if let Err(error) = crate::tauri::utils::safe_block_on(self.worker.stop()) {
                background_log("error", format!("Failed to stop VST worker: {error}"));
                self.lifecycle_state
                    .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
                return;
            }
            self.worker_enabled.store(false, Ordering::Release);
            self.lifecycle_state
                .store(AudioLifecycleState::Stopped as u8, Ordering::Release);
            return;
        }
        let _control = self.control_gate.lock();
        if let Err(error) = self.wait_for_maintenance_completion() {
            background_log(
                "error",
                format!("Cannot stop audio during native maintenance: {error}"),
            );
            return;
        }
        let _lifecycle_guard = self.lifecycle_gate.lock();
        if let Err(error) = self.stop_locked(app_handle, false) {
            background_log("error", format!("Failed to stop audio: {error}"));
        }
    }

    fn stop_locked(
        &self,
        app_handle: Option<tauri::AppHandle>,
        retain_audio_device: bool,
    ) -> Result<Option<RetainedAudioDevice>, AudioError> {
        self.lifecycle_state
            .store(AudioLifecycleState::Stopping as u8, Ordering::Release);
        let app_handle_for_drop = app_handle.clone();
        let runtime = self.runtime.lock().take();
        self.health_telemetry.store(None);
        let mut retained_device = None;
        let midi_ingress = self.midi_tx.swap(None);
        if let Some(runtime) = runtime {
            let values = {
                let changes = self.live_parameters.lock();
                let cache = runtime.parameter_cache.lock();
                changes
                    .keys()
                    .filter_map(|index| cache.get(*index).cloned())
                    .collect()
            };
            if let Err(error) =
                super::game_mode::persist_parameter_snapshot(&runtime.vst_plugin, values)
            {
                background_log(
                    "error",
                    format!("Failed to preserve accepted VST parameters before shutdown: {error}"),
                );
            }
            let parameters_applied = match super::game_mode::wait_for_parameters(
                &runtime.telemetry,
                std::time::Duration::from_secs(5),
            ) {
                Ok(()) => true,
                Err(error) => {
                    background_log("warn", format!("Native shutdown capture deferred; live parameter snapshot retained: {error}"));
                    false
                }
            };
            if !runtime
                .telemetry
                .callback_gate
                .close_and_wait(std::time::Duration::from_secs(5))
            {
                // No native teardown is safe until every admitted callback exits.
                // Preserve the runtime so a stalled callback can finish and stop can be retried.
                runtime.telemetry.callback_gate.reopen();
                self.health_telemetry.store(Some(runtime.telemetry.clone()));
                *self.runtime.lock() = Some(runtime);
                self.midi_tx.store(midi_ingress);
                self.lifecycle_state
                    .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
                return Err(AudioError::Message(
                    "Timed out waiting for audio callback before shutdown".into(),
                ));
            }
            self.midi_emergency_reset_requested
                .store(false, Ordering::Relaxed);
            self.editor_open.store(false, Ordering::Release);
            runtime
                .telemetry
                .editor_open
                .store(false, Ordering::Release);
            if retain_audio_device {
                retained_device = Some(RetainedAudioDevice {
                    device: runtime._device.clone(),
                    backend: runtime.backend.clone(),
                    name: runtime.device.clone(),
                    id: runtime.device_id.clone(),
                });
            }
            if let Err(error) = runtime._stream.pause() {
                background_log(
                    "warn",
                    format!("Failed to pause audio stream during shutdown: {error}"),
                );
            }
            let plugin = runtime.plugin.clone();
            let vst_path = runtime.vst_path.clone();
            let vst_class_uid = runtime.vst_class_uid.clone();
            let vst_plugin = runtime.vst_plugin.clone();
            let editor_window_arc = runtime.editor_window.clone();

            // An editor close can outlive its UI wait timeout. Reset while native
            // access is still exclusive; all later close/save/drop work is queued on UI.
            reset_all_notes(plugin.clone());

            if super::thread_affinity::is_main_ui_thread() {
                let editor_win = editor_window_arc.lock().take();
                if let Some(mut editor_win) = editor_win {
                    match &mut editor_win {
                        EditorWindow::Vst2 { editor, hwnd } => {
                            editor.close();
                            unsafe {
                                let _ = DestroyWindow(*hwnd);
                            }
                        }
                        EditorWindow::Vst3 { gui, hwnd } => {
                            let _ = gui.detach();
                            unsafe {
                                let _ = DestroyWindow(*hwnd);
                            }
                        }
                    }
                }
            } else if let Some(handle) = app_handle {
                let (tx, rx) = mpsc::channel();
                let scheduled = handle.run_on_main_thread(move || {
                    let editor_win = editor_window_arc.lock().take();
                    if let Some(mut editor_win) = editor_win {
                        match &mut editor_win {
                            EditorWindow::Vst2 { editor, hwnd } => {
                                editor.close();
                                unsafe {
                                    let _ = DestroyWindow(*hwnd);
                                }
                            }
                            EditorWindow::Vst3 { gui, hwnd } => {
                                let _ = gui.detach();
                                unsafe {
                                    let _ = DestroyWindow(*hwnd);
                                }
                            }
                        }
                    }
                    let _ = tx.send(());
                });

                if scheduled.is_ok() {
                    if rx
                        .recv_timeout(super::runtime_state::vst_shutdown_timeout())
                        .is_err()
                    {
                        background_log(
                            "warn",
                            "Timed out waiting for VST editor to close on main thread",
                        );
                    }
                } else if let Some(editor_win) = runtime.editor_window.lock().take() {
                    background_log(
                        "warn",
                        "Failed to schedule VST editor close on main thread; leaking thread-affine editor",
                    );
                    std::mem::forget(editor_win);
                }
            } else if let Some(editor_win) = editor_window_arc.lock().take() {
                background_log(
                    "warn",
                    "Stopping audio without AppHandle; leaking thread-affine VST editor",
                );
                std::mem::forget(editor_win);
            }

            drop(runtime);
            if parameters_applied {
                if super::thread_affinity::is_main_ui_thread() {
                    save_vst_state_blocking(&plugin, &vst_plugin);
                } else if let Some(handle) = app_handle_for_drop.as_ref() {
                    let plugin_for_save = plugin.clone();
                    let vst_plugin_for_save = vst_plugin.clone();
                    let (tx, rx) = mpsc::sync_channel(1);
                    let scheduled = handle.run_on_main_thread(move || {
                        save_vst_state_blocking(&plugin_for_save, &vst_plugin_for_save);
                        let _ = tx.send(());
                    });
                    if scheduled.is_err()
                        || rx.recv_timeout(std::time::Duration::from_secs(5)).is_err()
                    {
                        background_log("warn", "Timed out saving VST state on the main thread");
                    }
                } else {
                    save_vst_state_blocking(&plugin, &vst_plugin);
                }
            }
            self.live_parameters.lock().clear();
            drop_plugin_thread_affine(
                plugin,
                &vst_path,
                vst_class_uid.as_deref(),
                app_handle_for_drop,
            );
        }
        self.lifecycle_state
            .store(AudioLifecycleState::Stopped as u8, Ordering::Release);
        Ok(retained_device)
    }

    pub fn list_backends(&self) -> Vec<String> {
        cpal::available_hosts()
            .into_iter()
            .map(|h| h.name().to_string())
            .collect()
    }

    pub fn list_devices(&self, backend: Option<String>) -> Vec<AudioDeviceEntry> {
        let host = select_host(backend.as_deref());
        host.and_then(|h| h.output_devices().ok())
            .map(|iter| {
                iter.map(|device| AudioDeviceEntry {
                    id: device.id().ok().map(|id| id.to_string()),
                    name: device.to_string(),
                })
                .collect()
            })
            .unwrap_or_default()
    }

    pub fn start(
        &self,
        settings: AudioSettings,
        vst_fallback: Option<PathBuf>,
        logger: FrontendLogger,
    ) -> Result<(), AudioError> {
        #[cfg(target_os = "windows")]
        {
            self.start_isolated_worker(settings, vst_fallback, logger)
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.start_in_process(settings, vst_fallback, logger)
        }
    }

    /// Starts the worker-owned audio runtime without spawning another worker.
    ///
    /// This entry point is compiled only into the worker build. Desktop code
    /// must use [`Self::start`], which always crosses the process boundary.
    #[cfg(target_os = "windows")]
    #[doc(hidden)]
    pub fn start_worker_runtime(
        &self,
        settings: AudioSettings,
        vst_fallback: Option<PathBuf>,
        logger: FrontendLogger,
    ) -> Result<(), AudioError> {
        self.start_in_process(settings, vst_fallback, logger)
    }

    fn start_in_process(
        &self,
        settings: AudioSettings,
        vst_fallback: Option<PathBuf>,
        logger: FrontendLogger,
    ) -> Result<(), AudioError> {
        validate_audio_settings(&settings)?;
        let _control = self.control_gate.lock();
        self.wait_for_maintenance_completion()?;
        let Some(_lifecycle_guard) = self.lifecycle_gate.try_lock() else {
            return Err(AudioError::Message(
                "An audio start/reload/stop operation is already in progress".into(),
            ));
        };
        let retained_device = self.stop_locked(Some(logger.app_handle()), true)?;
        self.game_mode.store(settings.game_mode, Ordering::Release);
        self.game_mode_generation.fetch_add(1, Ordering::AcqRel);
        self.deferred_editor.store(0, Ordering::Release);
        self.deferred_save.store(false, Ordering::Release);
        self.deferred_editor_generation
            .fetch_add(1, Ordering::AcqRel);
        self.deferred_save_generation.fetch_add(1, Ordering::AcqRel);
        self.lifecycle_state
            .store(AudioLifecycleState::Loading as u8, Ordering::Release);

        let enabled = settings.enabled;
        let result = self.start_locked_after_stop(settings, vst_fallback, logger, retained_device);
        let final_state = if result.is_ok() {
            if enabled {
                AudioLifecycleState::Running
            } else {
                AudioLifecycleState::Stopped
            }
        } else {
            AudioLifecycleState::Faulted
        };
        self.lifecycle_state
            .store(final_state as u8, Ordering::Release);
        result
    }

    #[cfg(target_os = "windows")]
    fn start_isolated_worker(
        &self,
        mut settings: AudioSettings,
        vst_fallback: Option<PathBuf>,
        logger: FrontendLogger,
    ) -> Result<(), AudioError> {
        validate_audio_settings(&settings)?;
        let _control = self.control_gate.lock();
        self.wait_for_maintenance_completion()?;
        let Some(_lifecycle_guard) = self.lifecycle_gate.try_lock() else {
            return Err(AudioError::Message(
                "An audio start/reload/stop operation is already in progress".into(),
            ));
        };

        self.stop_locked(Some(logger.app_handle()), false)?;
        self.lifecycle_state
            .store(AudioLifecycleState::Loading as u8, Ordering::Release);
        self.worker_enabled.store(true, Ordering::Release);

        if !settings.enabled {
            crate::tauri::utils::safe_block_on(self.worker.stop()).map_err(AudioError::Message)?;
            self.worker_enabled.store(false, Ordering::Release);
            self.lifecycle_state
                .store(AudioLifecycleState::Stopped as u8, Ordering::Release);
            return Ok(());
        }

        let vst_path = match super::plugin_host::resolve_vst_path(&settings, vst_fallback, &logger)
        {
            Ok(path) => path,
            Err(error) => {
                self.lifecycle_state
                    .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
                return Err(error);
            }
        };
        let vst_probe =
            match ensure_plugin_reference_in_app(&vst_path, settings.vst_plugin_id.as_deref()) {
                Ok(probe) => probe,
                Err(error) => {
                    self.lifecycle_state
                        .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
                    return Err(AudioError::Message(error));
                }
            };
        settings.vst_path = Some(vst_path.to_string_lossy().to_string());
        logger.info(format!(
            "Launching isolated VST worker for '{}' ({}, {})",
            vst_probe.name, vst_probe.format, vst_probe.architecture
        ));

        match crate::tauri::utils::safe_block_on(
            self.worker.start(settings, vst_probe.class_uid.clone()),
        ) {
            Ok(status) => {
                *self.last_vst.lock() = Some(vst_path);
                self.lifecycle_state
                    .store(AudioLifecycleState::Running as u8, Ordering::Release);
                logger.info(format!(
                    "VST worker ready on '{}' ({} Hz / {} samples)",
                    status.device, status.sample_rate, status.stream_buffer_size
                ));
                Ok(())
            }
            Err(error) => {
                self.lifecycle_state
                    .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
                logger.error(format!("VST worker failed: {error}"));
                Err(AudioError::Message(error))
            }
        }
    }

    fn start_locked_after_stop(
        &self,
        settings: AudioSettings,
        vst_fallback: Option<PathBuf>,
        logger: FrontendLogger,
        retained_device: Option<RetainedAudioDevice>,
    ) -> Result<(), AudioError> {
        if !settings.enabled {
            return Ok(());
        }

        let process_tuning = apply_audio_process_tuning(&logger);
        #[cfg(feature = "audio-diagnostics")]
        crate::audio_trace::record_power_policy(3);

        let vst_path = super::plugin_host::resolve_vst_path(&settings, vst_fallback, &logger)?;
        let vst_probe =
            ensure_plugin_reference_in_app(&vst_path, settings.vst_plugin_id.as_deref())
                .map_err(AudioError::Message)?;
        logger.info(format!(
            "Selected plugin '{}' ({}, {}, editor={})",
            vst_probe.name, vst_probe.format, vst_probe.architecture, vst_probe.has_editor
        ));

        let mut last_err: Option<AudioError> = None;
        let mut stream_opt = None;
        let mut selected_backend: Option<String> = None;
        let mut selected_device: Option<String> = None;
        let mut selected_device_id: Option<String> = None;
        let mut selected_device_handle: Option<cpal::Device> = None;
        let controls = Arc::new(AudioControls {
            gain_bits: AtomicU32::new(db_to_linear(settings.gain_db).to_bits()),
            limiter_enabled: AtomicBool::new(settings.limiter_enabled),
            equalizer: PublishedEq::new(&settings.vst_eq, settings.sample_rate),
        });
        let telemetry = Arc::new(AudioTelemetry::new());

        let mut candidates: Vec<(Option<String>, Option<String>, u8, bool)> = Vec::new();
        let preferred_backend = settings.backend.as_deref().unwrap_or("auto").to_lowercase();
        let asio_available = cpal::available_hosts().contains(&HostId::Asio);

        let push_asio = |list: &mut Vec<_>| {
            if asio_available {
                for attempt in 0..ASIO_RETRY_DELAYS_MS.len() as u8 {
                    list.push((
                        Some("asio".to_string()),
                        settings.device.clone(),
                        attempt,
                        true,
                    ));
                }
            }
        };
        let push_wasapi = |list: &mut Vec<_>| {
            list.push((
                Some("wasapi".to_string()),
                settings.device.clone(),
                0,
                false,
            ));
        };

        match preferred_backend.as_str() {
            "auto" | "" => {
                push_asio(&mut candidates);
                push_wasapi(&mut candidates);
            }
            val if val.contains("asio") => {
                push_asio(&mut candidates);
                if !asio_available {
                    logger.warn(
                        "ASIO requested but no ASIO host found. Falling back to WASAPI."
                            .to_string(),
                    );
                    push_wasapi(&mut candidates);
                }
            }
            val if val.contains("wasapi") => push_wasapi(&mut candidates),
            _ => {
                let prefer_low_latency = preferred_backend.contains("asio");
                candidates.push((
                    settings.backend.clone(),
                    settings.device.clone(),
                    0,
                    prefer_low_latency,
                ));
            }
        }

        let mut retained_device = retained_device.filter(|retained| {
            let backend_matches = retained.backend.eq_ignore_ascii_case(&preferred_backend)
                || (preferred_backend == "auto" && retained.backend.eq_ignore_ascii_case("asio"));
            let device_matches = settings
                .device_id
                .as_deref()
                .map(|requested| retained.id.as_deref() == Some(requested))
                .unwrap_or_else(|| {
                    settings
                        .device
                        .as_deref()
                        .map(|requested| requested == retained.name)
                        .unwrap_or(true)
                });
            backend_matches && device_matches
        });

        for (backend, device_pref, attempt, prefer_low_latency) in candidates {
            if attempt > 0 {
                let delay_ms = ASIO_RETRY_DELAYS_MS[attempt as usize];
                logger.debug(format!(
                    "Retrying ASIO device acquisition (attempt {}/{}), waiting {}msâ€¦",
                    attempt + 1,
                    ASIO_RETRY_DELAYS_MS.len(),
                    delay_ms
                ));
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }

            let backend_name = backend.as_deref().unwrap_or("auto");
            logger.info(format!("Attempting audio backend: {}", backend_name));

            let retained_for_attempt = if attempt == 0 {
                retained_device.take()
            } else {
                None
            };
            let device = if let Some(retained) = retained_for_attempt {
                logger.debug(format!(
                    "Reusing active audio device handle '{}' for hot VST reload",
                    retained.name
                ));
                Some(retained.device)
            } else if backend_name.contains("asio") {
                match acquire_asio_device_on_main_thread(
                    backend.clone(),
                    settings.device_id.clone(),
                    device_pref.clone(),
                    &logger,
                ) {
                    Ok(device) => device,
                    Err(error) => {
                        logger.warn(format!(
                            "ASIO device enumeration failed on main thread: {error}"
                        ));
                        last_err = Some(error);
                        continue;
                    }
                }
            } else {
                let host = match select_host(backend.as_deref()) {
                    Some(h) => h,
                    None => {
                        if backend_name.contains("asio") {
                            logger.warn(
                                "ASIO host not available. Install ASIO4ALL or a vendor ASIO driver."
                                    .to_string(),
                            );
                        } else {
                            logger.warn(format!("Host '{}' not available", backend_name));
                        }
                        last_err = Some(AudioError::Message(format!(
                            "Host {} not available",
                            backend_name
                        )));
                        continue;
                    }
                };
                select_device(&host, settings.device_id.as_deref(), device_pref.as_deref())
            };
            let Some(device) = device else {
                logger.warn(format!(
                    "Audio device '{}' is temporarily unavailable on host '{}' (attempt {}/{})",
                    device_pref.as_deref().unwrap_or("default"),
                    backend_name,
                    attempt + 1,
                    if backend_name.contains("asio") {
                        ASIO_RETRY_DELAYS_MS.len()
                    } else {
                        1
                    }
                ));
                last_err = Some(AudioError::Message(
                    "No audio output device found for this host.".into(),
                ));
                continue;
            };

            let dev_name = device.to_string();
            let dev_id = device.id().ok().map(|id| id.to_string());
            let mut supported_configs = match device.supported_output_configs() {
                Ok(configs) => configs,
                Err(e) => {
                    logger.warn(format!(
                        "Failed to query supported configs for candidate '{}': {e}",
                        dev_name
                    ));
                    last_err = Some(AudioError::Message(format!(
                        "Failed to query configs for '{dev_name}': {e}"
                    )));
                    continue;
                }
            };

            let has_stereo = supported_configs.any(|cfg| cfg.channels() >= 2);

            if !has_stereo {
                logger.info(format!(
                    "Device '{}' skipped — VST requires stereo output.",
                    dev_name
                ));
                continue;
            }

            match build_stream(
                &device,
                settings.sample_rate,
                settings.buffer_size,
                Arc::clone(&controls),
                Arc::clone(&telemetry),
                self.midi_emergency_reset_requested.clone(),
                vst_path.clone(),
                &logger,
                backend_name,
                &dev_name,
                prefer_low_latency,
                &vst_probe,
                &settings.vst_eq,
                settings.render_ahead_blocks,
                settings.dsp_thread_priority,
            ) {
                Ok(res) => {
                    let (
                        stream,
                        plugin,
                        midi_tx,
                        active_sample_rate,
                        stream_buffer_size,
                        vst_midi_compatible,
                        plugin_latency_samples,
                        parameter_tx,
                        parameter_cache,
                        renderer,
                    ) = res;
                    stream_opt = Some((
                        stream,
                        plugin,
                        midi_tx,
                        active_sample_rate,
                        stream_buffer_size,
                        vst_midi_compatible,
                        plugin_latency_samples,
                        parameter_tx,
                        parameter_cache,
                        renderer,
                    ));
                    logger.debug(format!(
                        "Audio stream built on '{}' ({}) and waiting for VST state restoration",
                        dev_name, backend_name
                    ));
                    selected_backend = Some(backend_name.to_string());
                    selected_device = Some(dev_name);
                    selected_device_id = dev_id;
                    selected_device_handle = Some(device.clone());
                    if !vst_midi_compatible {
                        logger.warn(
                            "VST does not advertise MIDI input support; note routing may not work."
                                .to_string(),
                        );
                    }
                    break;
                }
                Err(err) => {
                    let err_str = err.to_string();

                    if err_str.contains("no longer available") || err_str.contains("unplugged") {
                        logger.warn(format!(
                            "Device '{}' reported unavailable (attempt {}). Retryingâ€¦",
                            dev_name,
                            attempt + 1
                        ));
                    } else if err_str.contains("0x8889000A") || err_str.contains("exclusive") {
                        logger.warn(format!(
                            "Device '{}' is in exclusive mode. Close other audio applications first.",
                            dev_name
                        ));
                    } else {
                        logger.warn(format!(
                            "Failed to build stream on '{}': {}",
                            dev_name, err_str
                        ));
                    }

                    last_err = Some(err);
                    continue;
                }
            }
        }

        struct StartupCleanupGuard {
            plugin: Option<Arc<parking_lot::Mutex<super::runtime_state::PluginBackend>>>,
            vst_path: PathBuf,
            class_uid: Option<String>,
            app_handle: tauri::AppHandle,
        }
        impl StartupCleanupGuard {
            fn disarm(&mut self) {
                self.plugin = None;
            }
        }
        impl Drop for StartupCleanupGuard {
            fn drop(&mut self) {
                if let Some(plugin) = self.plugin.take() {
                    drop_plugin_thread_affine(
                        plugin,
                        &self.vst_path,
                        self.class_uid.as_deref(),
                        Some(self.app_handle.clone()),
                    );
                }
            }
        }
        // Declared before destructuring `stream_opt` so `stream`, `renderer`,
        // `plugin`, and `runtime` always drop before `StartupCleanupGuard::drop`
        // dispatches the final `Arc<Mutex<PluginBackend>>` to the main UI thread.
        let mut cleanup_guard = StartupCleanupGuard {
            plugin: None,
            vst_path: vst_path.clone(),
            class_uid: vst_probe.class_uid.clone(),
            app_handle: logger.app_handle(),
        };

        let (
            stream,
            plugin,
            midi_tx,
            active_sample_rate,
            stream_buffer_size,
            vst_midi_compatible,
            plugin_latency_samples,
            parameter_tx,
            parameter_cache,
            renderer,
        ) = stream_opt.ok_or_else(|| {
            let final_err = last_err.unwrap_or_else(|| {
                AudioError::Message("All audio backends failed to initialise.".into())
            });
            logger.error(format!("Audio initialisation failed: {}", final_err));
            final_err
        })?;
        cleanup_guard.plugin = Some(plugin.clone());

        let active_backend = selected_backend.unwrap_or_else(|| "unknown".to_string());
        #[cfg(feature = "audio-diagnostics")]
        crate::audio_trace::record_power_policy(4);
        let active_device = selected_device.unwrap_or_else(|| "unknown".to_string());
        let active_device_id = selected_device_id;
        let active_device_handle = match selected_device_handle {
            Some(handle) => handle,
            None => {
                let _ = stream.pause();
                drop(stream);
                drop(renderer);
                return Err(AudioError::Message(
                    "Selected audio device handle was lost during startup".into(),
                ));
            }
        };

        // Some ASIO drivers can begin invoking a freshly-built stream before
        // `play()` is called. Keep it explicitly paused while VST state and
        // parameters are restored: that work takes the plug-in mutex and must
        // never be counted as an audio-thread lock miss.
        if let Err(error) = stream.pause().map_err(|error| {
            AudioError::Message(format!(
                "Failed to pause stream on '{}' before VST state restoration: {}",
                active_device, error
            ))
        }) {
            drop(stream);
            drop(renderer);
            return Err(error);
        }
        let restored =
            restore_vst_state_thread_affine(&plugin, &parameter_cache, &vst_probe, &logger);
        let restored = match restored {
            Ok(restored) => restored,
            Err(error) => {
                let _ = stream.pause();
                drop(stream);
                drop(renderer);
                return Err(error);
            }
        };
        if let Err(error) = super::game_mode::queue_restored_parameters(
            &parameter_tx,
            &parameter_cache.lock(),
            &restored,
            &telemetry,
        ) {
            let _ = stream.pause();
            drop(stream);
            drop(renderer);
            return Err(error);
        }
        *self.live_parameters.lock() = restored;
        #[cfg(all(target_os = "windows", target_pointer_width = "64"))]
        let is_x86_bridge = matches!(
            &*plugin.lock(),
            super::runtime_state::PluginBackend::Remote { .. }
        );
        #[cfg(not(all(target_os = "windows", target_pointer_width = "64")))]
        let is_x86_bridge = false;
        telemetry.audio_lock_miss_count.store(0, Ordering::Relaxed);
        let runtime = AudioRuntime {
            _stream: stream,
            renderer,
            _process_tuning: process_tuning,
            _device: active_device_handle,
            plugin: plugin.clone(),
            is_x86_bridge,
            editor_window: Arc::new(parking_lot::Mutex::new(None)),
            controls,
            telemetry,
            sample_rate: active_sample_rate,
            requested_buffer_size: settings.buffer_size,
            stream_buffer_size,
            plugin_latency_samples,
            parameter_tx,
            parameter_cache,
            vst_midi_compatible,
            backend: active_backend,
            device: active_device,
            device_id: active_device_id,
            vst_path: vst_path.clone(),
            vst_class_uid: vst_probe.class_uid.clone(),
            vst_plugin: vst_probe.clone(),
        };

        // Retain the complete runtime if native processing stalls during priming.
        // The existing quiescence timeout/supervisor may terminate an isolated worker;
        // dropping the thread or plugin here could wait forever or free active native code.
        let prime_result = runtime
            .renderer
            .as_ref()
            .map_or(Ok(()), |renderer| renderer.prime(stream_buffer_size));
        if let Err(error) = prime_result {
            self.health_telemetry.store(Some(runtime.telemetry.clone()));
            *self.runtime.lock() = Some(runtime);
            self.lifecycle_state
                .store(AudioLifecycleState::Faulted as u8, Ordering::Release);
            cleanup_guard.disarm();
            return Err(error);
        }
        if let Err(error) = runtime
            ._stream
            .play()
            .map_err(|error| AudioError::Message(format!("Failed to start audio stream: {error}")))
        {
            let _ = runtime._stream.pause();
            drop(runtime);
            return Err(error);
        }
        // Native driver/plugin initialization can replace process power policy.
        // Reassert the requested role and timer policy after it completes, before
        // publishing Ready. This remains entirely off the audio callback.
        super::windows_tuning::apply_process_priority(&logger);
        #[cfg(feature = "audio-diagnostics")]
        crate::audio_trace::record_power_policy(5);
        logger.info("Audio stream started after state restoration and render priming".to_string());

        self.health_telemetry.store(Some(runtime.telemetry.clone()));
        *self.last_vst.lock() = Some(vst_path);
        self.midi_tx
            .store(Some(Arc::new(super::engine::MidiIngress::new(
                midi_tx,
                runtime.telemetry.clone(),
            ))));
        *self.runtime.lock() = Some(runtime);
        cleanup_guard.disarm();
        Ok(())
    }

    pub fn panic_all_notes(&self) -> Result<(), AudioError> {
        #[cfg(target_os = "windows")]
        if self.is_worker_enabled() {
            return crate::tauri::utils::safe_block_on(self.worker.panic_all_notes())
                .map_err(AudioError::Message);
        }
        let (telemetry, plugin) = {
            let guard = self.runtime.lock();
            let Some(runtime) = guard.as_ref() else {
                background_log("warn", "panic_all_notes: Audio runtime not started");
                return Err(AudioError::Message("Audio runtime not started".into()));
            };
            self.midi_emergency_reset_requested
                .store(true, Ordering::Release);
            (runtime.telemetry.clone(), runtime.plugin.clone())
        };
        if let Some(_admission) = try_enter_immediate_panic(&self.maintenance, &telemetry) {
            reset_all_notes(plugin);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_is_paused_before_vst_state_restoration() {
        let source = include_str!("engine_lifecycle.rs");
        let pause = source
            .find("stream.pause().map_err")
            .expect("startup must explicitly pause the stream");
        let restore = source
            .find("restore_vst_state_thread_affine(&plugin")
            .expect("startup must restore VST state");
        let reset = source
            .find(".audio_lock_miss_count.store(0, Ordering::Relaxed)")
            .expect("startup must reset pre-play lock metrics");

        assert!(
            pause < restore,
            "stream must be paused before VST state restoration"
        );
        assert!(restore < reset, "only startup lock misses may be reset");
    }

    #[test]
    fn checkpoint_save_clears_live_parameters_only_on_success() {
        let live_parameters = parking_lot::Mutex::new(std::collections::BTreeMap::from([
            (0usize, 0.25f32),
            (3usize, 0.75f32),
        ]));
        assert!(finalize_checkpoint_save(&live_parameters, Err("disk full".into())).is_err());
        assert_eq!(live_parameters.lock().len(), 2);

        assert!(finalize_checkpoint_save(&live_parameters, Ok(())).is_ok());
        assert!(live_parameters.lock().is_empty());
    }

    #[test]
    fn immediate_panic_respects_maintenance_and_callback_gate() {
        let maintenance = AtomicBool::new(false);
        let telemetry = AudioTelemetry::new();

        let admission = try_enter_immediate_panic(&maintenance, &telemetry);
        assert!(admission.is_some());
        assert!(!telemetry
            .callback_gate
            .close_and_wait(std::time::Duration::ZERO));
        drop(admission);
        telemetry.callback_gate.reopen();

        maintenance.store(true, Ordering::Release);
        assert!(try_enter_immediate_panic(&maintenance, &telemetry).is_none());

        maintenance.store(false, Ordering::Release);
        assert!(telemetry
            .callback_gate
            .close_and_wait(std::time::Duration::ZERO));
        assert!(try_enter_immediate_panic(&maintenance, &telemetry).is_none());
    }
}
