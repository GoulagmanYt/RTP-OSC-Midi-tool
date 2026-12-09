use chrono::Utc;
use serde::Serialize;
use tauri::Window;

use crate::{
    audio::AudioEngine,
    config::Config,
    error::CommandError,
    logger::{self, FrontendLogger},
    tauri::state::AppState,
    types::{BridgeStatus, RtpParticipantInfo, RtpSessionInfo},
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiagnosticExport {
    pub(crate) timestamp: String,
    pub(crate) config: Config,
    pub(crate) status: BridgeStatus,
    pub(crate) rtp_participants: Vec<RtpParticipantInfo>,
    pub(crate) rtp_sessions: Vec<RtpSessionInfo>,
    pub(crate) logs: String,
}

/// Replace occurrences of the user's profile directory (ASCII case-insensitive)
/// with `%USERPROFILE%`. Also matches the `/` form and the JSON-escaped `\\\\` form.
pub(crate) fn redact_profile_dir(text: &str, profile: &str) -> String {
    let profile = profile.trim_end_matches(['\\', '/']);
    if profile.is_empty() {
        return text.to_string();
    }
    let mut variants = vec![
        profile.to_string(),
        profile.replace('\\', "/"),
        profile.replace('\\', "\\\\"),
    ];
    variants.sort_by_key(|v| std::cmp::Reverse(v.len()));
    variants.dedup();
    let mut out = text.to_string();
    for variant in variants {
        let needle = variant.to_ascii_lowercase();
        let mut result = String::with_capacity(out.len());
        let mut rest = out.as_str();
        loop {
            match rest.to_ascii_lowercase().find(&needle) {
                Some(idx) => {
                    result.push_str(&rest[..idx]);
                    result.push_str("%USERPROFILE%");
                    rest = &rest[idx + needle.len()..];
                }
                None => {
                    result.push_str(rest);
                    break;
                }
            }
        }
        out = result;
    }
    out
}

fn current_profile_dir() -> Option<String> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .filter(|value| !value.trim().is_empty())
}

pub(crate) fn build_diagnostic_export(state: &AppState) -> DiagnosticExport {
    let mut cfg = state.config_store.load();
    let profile = current_profile_dir();
    if let Some(profile) = profile.as_deref() {
        if let Ok(json) = serde_json::to_string(&cfg) {
            if let Ok(redacted) = serde_json::from_str(&redact_profile_dir(&json, profile)) {
                cfg = redacted;
            }
        }
    }
    let status = with_audio_status(state.bridge.status(&cfg), &state.audio);
    let mut logs = crate::tauri::utils::read_log_tail(200_000);
    if let Some(profile) = profile.as_deref() {
        logs = redact_profile_dir(&logs, profile);
    }
    DiagnosticExport {
        timestamp: Utc::now().to_rfc3339(),
        config: cfg,
        status,
        rtp_participants: state.bridge.rtp_participants(),
        rtp_sessions: state.rtp_discovery.cached(),
        logs,
    }
}

pub(crate) fn with_audio_status(mut status: BridgeStatus, audio: &AudioEngine) -> BridgeStatus {
    status.audio_running = audio.is_running();
    status.vst_loaded = audio.is_vst_loaded();
    status.audio_latency_ms = audio.current_latency_ms();
    status.audio_buffer_period_ms = audio.audio_buffer_period_ms();
    status.audio_backend_latency_ms = audio.backend_latency_ms();
    status.plugin_latency_samples = audio.plugin_latency_samples();
    status.bridge_latency_samples = audio.bridge_latency_samples();
    status.vst_hosting_mode = audio.vst_hosting_mode();
    status.audio_backend = audio.current_backend();
    status.audio_device = audio.current_device();
    status.audio_device_id = audio.current_device_id();
    status.audio_sample_rate = audio.current_sample_rate();
    status.audio_buffer_size = audio.current_buffer_size();
    status.audio_requested_buffer_size = audio.requested_buffer_size();
    status.audio_stream_buffer_size = audio.stream_buffer_size();
    status.audio_buffer_mismatch = audio.buffer_size_mismatch();
    status.vst_midi_compatible = audio.vst_midi_compatible();
    status.audio_xruns = audio.xrun_count();
    status.audio_stream_recovery_requests = audio.stream_recovery_requests();
    status.audio_stream_route_changes = audio.stream_route_changes();
    status.audio_midi_drops = audio.midi_drop_count();
    status.audio_lock_misses = audio.audio_lock_miss_count();
    status.audio_emergency_resets = audio.emergency_reset_count();
    status.audio_callback_max_us = audio.callback_max_us();
    status.audio_callback_last_us = audio.callback_last_us();
    status.audio_callback_over_budget_count = audio.callback_over_budget_count();
    status.consecutive_deadline_misses = audio.consecutive_deadline_misses();
    status.dsp_process_last_us = audio.dsp_process_last_us();
    status.dsp_process_p95_us = audio.dsp_process_percentile_us(95);
    status.dsp_process_p99_us = audio.dsp_process_percentile_us(99);
    status.dsp_process_max_us = audio.dsp_process_max_us();
    status.audio_midi_queue_depth = audio.audio_midi_queue_depth();
    status.audio_midi_queue_max_depth = audio.audio_midi_queue_max_depth();
    status.audio_midi_oldest_us = audio.audio_midi_oldest_us();
    status.audio_lifecycle_state = audio.lifecycle_state().to_string();
    status.vst_worker_state = audio.vst_worker_state();
    status.vst_worker_restarts = audio.vst_worker_restarts();
    status.vst_worker_last_exit = audio.vst_worker_last_exit();
    status.realtime = audio.realtime_diagnostics();
    status.audio_mmcss_enabled = audio.mmcss_enabled();
    status.audio_power_throttling_disabled = audio.power_throttling_disabled();
    status.audio_limiter_enabled = audio.limiter_enabled();
    let (underruns, overruns, worker_alive) = audio.x86_bridge_metrics();
    status.x86_bridge_underruns = Some(underruns);
    status.x86_bridge_overruns = Some(overruns);
    status.x86_worker_alive = Some(worker_alive);
    status
}

pub(crate) fn persist_resolved_audio_device(
    config: &Config,
    state: &AppState,
    _config_change_guard: &parking_lot::MutexGuard<'_, ()>,
) {
    if config.audio.device_id.is_some() || config.audio.device.is_none() {
        return;
    }
    let (Some(device_id), Some(active_name)) = (
        state.audio.current_device_id(),
        state.audio.current_device(),
    ) else {
        return;
    };
    if config
        .audio
        .device
        .as_deref()
        .is_some_and(|configured| configured != active_name)
    {
        return;
    }
    let mut migrated = state.config_store.load();
    if migrated.audio.device_id.is_none() && migrated.audio.device == config.audio.device {
        migrated.audio.device_id = Some(device_id);
        migrated.version = crate::config::AppConfig::CURRENT_VERSION;
        if let Err(error) = state.config_store.save(&migrated) {
            crate::logger::background_log(
                "warn",
                format!("Failed to persist stable audio device identity: {error}"),
            );
        }
    }
}

pub(crate) fn frontend_logger(window: &Window, state: &AppState) -> FrontendLogger {
    FrontendLogger::new(window.clone(), state.dev_logging.clone())
}

pub(crate) fn paths_error(code: &str, message: impl Into<String>) -> CommandError {
    CommandError::new(code, "paths", message)
}

pub(crate) fn config_error(code: &str, message: impl Into<String>) -> CommandError {
    CommandError::new(code, "config", message)
}

pub(crate) fn runtime_error(code: &str, message: impl Into<String>) -> CommandError {
    CommandError::new(code, "runtime", message)
}

pub(crate) fn audio_error(code: &str, message: impl Into<String>) -> CommandError {
    CommandError::new(code, "audio", message)
}

pub(crate) fn io_to_error(code: &str, domain: &str, err: impl ToString) -> CommandError {
    CommandError::new(code, domain, err.to_string())
}

pub(crate) fn clear_log_file() -> Result<(), CommandError> {
    logger::clear_log_file().map_err(|err| paths_error("paths.clear-log-failed", err))
}

#[cfg(test)]
mod tests {
    use super::redact_profile_dir;

    #[test]
    fn profile_directory_is_redacted_in_all_forms() {
        let profile = r"C:\Users\Alice";
        let text = r#"a C:\Users\Alice\x b c:/users/alice/y c "C:\\Users\\Alice\\z" d"#;
        let out = redact_profile_dir(text, profile);
        assert!(!out.to_lowercase().contains("alice"), "{out}");
        assert_eq!(out.matches("%USERPROFILE%").count(), 3);
        assert_eq!(redact_profile_dir("none", ""), "none");
    }

    #[test]
    fn with_audio_status_includes_audio_health_counters() {
        let source = include_str!("service_common.rs");

        for required in [
            "status.audio_midi_drops = audio.midi_drop_count();",
            "status.audio_lock_misses = audio.audio_lock_miss_count();",
            "status.audio_emergency_resets = audio.emergency_reset_count();",
            "status.audio_callback_max_us = audio.callback_max_us();",
            "status.audio_callback_last_us = audio.callback_last_us();",
            "status.audio_callback_over_budget_count = audio.callback_over_budget_count();",
            "status.audio_mmcss_enabled = audio.mmcss_enabled();",
            "status.audio_power_throttling_disabled = audio.power_throttling_disabled();",
        ] {
            assert!(
                source.contains(required),
                "missing status assignment: {required}"
            );
        }
    }
}
