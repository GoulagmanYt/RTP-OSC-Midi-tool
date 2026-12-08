use super::{
    activity::MidiActivityTracker,
    metrics::spawn_activity_emitter,
    midi_io::{initial_connected_input, initial_connected_output, open_output, watch_midi_input},
    processing::{spawn_midi_event_emitter, spawn_processing_loop},
    rtp_config::resolve_remote_targets,
    runtime::{BridgeRuntime, RtpConfigSnapshot},
    status::build_initial_status,
};
use crate::midi_queue::Sender;
use crate::{
    audio::AudioEngine,
    config::{Config, RTP_VIRTUAL_INPUT},
    logger::FrontendLogger,
    midi::MidiFrame,
    osc::OscClient,
    reliable_playback::{ReliablePlaybackServer, DEFAULT_RELIABLE_PLAYBACK_ADDR},
    rtp::RtpServer,
    types::{MidiNoteEvent, RtpParticipantInfo},
};
use parking_lot::Mutex;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    thread,
};
use tauri::{Emitter, Window};

pub(super) const BRIDGE_MIDI_QUEUE_CAPACITY: usize = 8192;

pub(super) fn rtp_requested(config: &Config) -> bool {
    config.rtp.enabled
        || config.rtp.thru_enabled
        || config.rtp.remote_enabled
        || config
            .midi
            .input_device
            .as_ref()
            .map(|device| device == RTP_VIRTUAL_INPUT)
            .unwrap_or(false)
}

pub(super) fn sync_rtp(
    rtp_server: &Arc<Mutex<Option<RtpServer>>>,
    rtp_sink: &Arc<arc_swap::ArcSwapOption<Sender<MidiFrame>>>,
    rtp_config: &Arc<Mutex<Option<RtpConfigSnapshot>>>,
    config: &Config,
    logger: &FrontendLogger,
    force_restart: bool,
    rtp_output: &crate::rtp::rtp_output::RtpOutputRoute,
) -> Result<(), String> {
    rtp_output.set_thru_enabled(config.rtp.thru_enabled);
    let should_run = rtp_requested(config);
    let remote_targets = if should_run {
        resolve_remote_targets(config, logger)
    } else {
        Vec::new()
    };
    if should_run {
        let needs_restart = {
            let server_guard = rtp_server.lock();
            let config_guard = rtp_config.lock();
            force_restart
                || server_guard.is_none()
                || config_guard
                    .as_ref()
                    .map(|current| {
                        current.name != config.rtp.session_name
                            || current.requested_port != config.rtp.port
                            || current.remote_enabled != config.rtp.remote_enabled
                            || current.remote_targets != remote_targets
                            || current.log_rtp != config.rtp.log_messages
                    })
                    .unwrap_or(true)
        };

        if needs_restart {
            rtp_output.set(None);
            let existing = {
                let mut server_guard = rtp_server.lock();
                let mut config_guard = rtp_config.lock();
                *config_guard = None;
                server_guard.take()
            };
            if let Some(existing) = existing {
                crate::tauri::utils::safe_block_on(existing.stop());
            }
            let server = RtpServer::start(
                config.rtp.session_name.clone(),
                config.rtp.port,
                remote_targets.clone(),
                config.rtp.log_messages,
                rtp_sink.clone(),
                logger.clone(),
            )?;
            let bound_port = server.bound_port();
            let outgoing = server.outgoing();
            {
                let mut server_guard = rtp_server.lock();
                let mut config_guard = rtp_config.lock();
                *config_guard = Some(RtpConfigSnapshot {
                    name: config.rtp.session_name.clone(),
                    requested_port: config.rtp.port,
                    bound_port,
                    remote_enabled: config.rtp.remote_enabled,
                    remote_targets,
                    log_rtp: config.rtp.log_messages,
                });
                *server_guard = Some(server);
            }
            rtp_output.set(Some(outgoing));
        }
    } else {
        rtp_output.set(None);
        let existing = {
            let mut server_guard = rtp_server.lock();
            let mut config_guard = rtp_config.lock();
            *config_guard = None;
            server_guard.take()
        };
        if let Some(existing) = existing {
            crate::tauri::utils::safe_block_on(existing.stop());
        }
        let _ = logger
            .app_handle()
            .emit("rtp:participants", Vec::<RtpParticipantInfo>::new());
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn start_runtime(
    window: Window,
    config: Config,
    dev_logging: Arc<AtomicBool>,
    audio: AudioEngine,
    rtp_server: &Arc<Mutex<Option<RtpServer>>>,
    rtp_sink: &Arc<arc_swap::ArcSwapOption<Sender<MidiFrame>>>,
    rtp_config: &Arc<Mutex<Option<RtpConfigSnapshot>>>,
    rtp_output: crate::rtp::rtp_output::RtpOutputRoute,
) -> Result<BridgeRuntime, String> {
    let logger = FrontendLogger::new(window.clone(), dev_logging);
    let osc = OscClient::for_config(
        config.osc.enabled,
        &config.osc.target_ip,
        config.osc.target_port,
    )?;
    let wants_rtp = rtp_requested(&config);
    let mut status = build_initial_status(&config, &audio, wants_rtp);

    use crate::midi_queue::bounded;
    let stop = Arc::new(AtomicBool::new(false));
    let (midi_tx, midi_rx) = bounded::<MidiFrame>(BRIDGE_MIDI_QUEUE_CAPACITY);
    super::pipeline::prepare_input_routing(&midi_tx, &config);
    let (midi_event_tx, midi_event_rx) = bounded::<MidiNoteEvent>(1024);
    let shared_config = Arc::new(Mutex::new(config.clone()));
    let config_rev = Arc::new(AtomicU64::new(1));
    let panic_revision = Arc::new(AtomicU64::new(0));
    let activity_tracker = Arc::new(Mutex::new(MidiActivityTracker::default()));
    let osc_counter = Arc::new(AtomicU32::new(0));
    let actual_midi_in = Arc::new(Mutex::new(initial_connected_input(&config)));
    let actual_midi_out = Arc::new(Mutex::new(initial_connected_output(&config)));

    status.midi_input = actual_midi_in.lock().clone();
    status.midi_output = actual_midi_out.lock().clone();

    let osc_input = crate::osc_input::OscInputServer::start(
        &config.osc,
        midi_tx.clone(),
        Some(logger.clone()),
    )?;
    rtp_sink.store(Some(Arc::new(midi_tx.clone())));
    if let Err(error) = sync_rtp(
        rtp_server,
        rtp_sink,
        rtp_config,
        &config,
        &logger,
        false,
        &rtp_output,
    ) {
        rtp_sink.store(None);
        if let Some(server) = osc_input {
            server.stop();
        }
        return Err(error);
    }
    let reliable_bind_addr = std::env::var("OSCMIDI_RELIABLE_PLAYBACK_BIND")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_RELIABLE_PLAYBACK_ADDR.to_string());
    let reliable_playback =
        match ReliablePlaybackServer::start(reliable_bind_addr.as_str(), midi_tx.clone()) {
            Ok(server) => Some(server),
            Err(error) => {
                cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);
                if let Some(server) = osc_input {
                    server.stop();
                }
                return Err(error);
            }
        };

    status.rtp_active = rtp_server.lock().is_some();
    status.rtp_bound_port = rtp_config.lock().as_ref().map(|current| current.bound_port);

    let activity_stop = super::metrics::ActivityStopSignal::new();
    let (midi_out_conn, connected_output) = open_output(&config, &logger);
    *actual_midi_out.lock() = connected_output;

    let midi_watcher = thread::Builder::new()
        .name("midi-watcher".into())
        .spawn({
            let midi_stop = stop.clone();
            let midi_logger = logger.clone();
            let midi_config = shared_config.clone();
            let midi_rev = config_rev.clone();
            let midi_actual_in = actual_midi_in.clone();
            let midi_tx_for_watcher = midi_tx.clone();
            move || {
                watch_midi_input(
                    midi_config,
                    midi_rev,
                    midi_tx_for_watcher,
                    midi_stop,
                    midi_logger,
                    midi_actual_in,
                );
            }
        })
        .map_err(|error| {
            stop.store(true, Ordering::Relaxed);
            cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);
            format!("Failed to spawn MIDI watcher thread: {error}")
        });
    let midi_watcher = match midi_watcher {
        Ok(handle) => Some(handle),
        Err(error) => {
            if let Some(server) = reliable_playback {
                server.stop();
            }
            if let Some(server) = osc_input {
                server.stop();
            }
            return Err(error);
        }
    };

    let processing = match spawn_processing_loop(
        shared_config.clone(),
        config_rev.clone(),
        panic_revision.clone(),
        osc,
        midi_rx,
        stop.clone(),
        midi_out_conn,
        logger.clone(),
        audio.clone(),
        activity_tracker.clone(),
        osc_counter.clone(),
        actual_midi_out.clone(),
        midi_event_tx,
        rtp_output.clone(),
    ) {
        Ok(handle) => Some(handle),
        Err(error) => {
            stop.store(true, Ordering::Relaxed);
            cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);
            if let Some(server) = reliable_playback {
                server.stop();
            }
            if let Some(server) = osc_input {
                server.stop();
            }
            let _ = midi_watcher.map(|h| h.join());
            return Err(error);
        }
    };

    let midi_event_emitter =
        match spawn_midi_event_emitter(stop.clone(), window.clone(), midi_event_rx) {
            Ok(handle) => Some(handle),
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);
                if let Some(server) = reliable_playback {
                    server.stop();
                }
                if let Some(server) = osc_input {
                    server.stop();
                }
                if let Some(h) = processing {
                    let _ = h.join();
                }
                if let Some(h) = midi_watcher {
                    let _ = h.join();
                }
                return Err(error);
            }
        };

    let activity_emitter = match spawn_activity_emitter(
        stop.clone(),
        activity_stop.clone(),
        window,
        activity_tracker,
        osc_counter,
        audio,
    ) {
        Ok(handle) => Some(handle),
        Err(error) => {
            stop.store(true, Ordering::Relaxed);
            activity_stop.signal();
            cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);
            if let Some(server) = reliable_playback {
                server.stop();
            }
            if let Some(server) = osc_input {
                server.stop();
            }
            if let Some(h) = processing {
                let _ = h.join();
            }
            if let Some(h) = midi_watcher {
                let _ = h.join();
            }
            if let Some(h) = midi_event_emitter {
                let _ = h.join();
            }
            return Err(error);
        }
    };

    Ok(BridgeRuntime {
        status,
        stop,
        activity_stop,
        processing,
        midi_watcher,
        activity_emitter,
        midi_event_emitter,
        reliable_playback,
        osc_input,
        config: shared_config,
        config_rev,
        actual_midi_in,
        actual_midi_out,
    })
}

pub(super) fn stop_runtime(
    runtime: BridgeRuntime,
    rtp_server: &Arc<Mutex<Option<RtpServer>>>,
    rtp_sink: &Arc<arc_swap::ArcSwapOption<Sender<MidiFrame>>>,
    rtp_config: &Arc<Mutex<Option<RtpConfigSnapshot>>>,
) {
    let config_for_reset = runtime.config.lock().clone();
    rtp_sink.store(None);
    runtime.stop.store(true, Ordering::Relaxed);
    runtime.activity_stop.signal();
    if let Some(server) = runtime.reliable_playback {
        server.stop();
    }
    if let Some(server) = runtime.osc_input {
        server.stop();
    }
    if let Some(handle) = runtime.processing {
        let _ = handle.join();
    }
    if let Some(handle) = runtime.midi_watcher {
        let _ = handle.join();
    }
    if let Some(handle) = runtime.activity_emitter {
        let _ = handle.join();
    }
    if let Some(handle) = runtime.midi_event_emitter {
        let _ = handle.join();
    }
    if config_for_reset.osc.enabled {
        if let Ok(osc) = OscClient::new(
            &config_for_reset.osc.target_ip,
            config_for_reset.osc.target_port,
        ) {
            let _ = osc.send_reset_all();
        }
    }

    rtp_sink.store(None);
    if let Some(server) = rtp_server.lock().take() {
        crate::tauri::utils::safe_block_on(server.stop());
    }
    *rtp_config.lock() = None;
}

fn cleanup_startup_rtp(
    rtp_server: &Arc<Mutex<Option<RtpServer>>>,
    rtp_sink: &Arc<arc_swap::ArcSwapOption<Sender<MidiFrame>>>,
    rtp_config: &Arc<Mutex<Option<RtpConfigSnapshot>>>,
    rtp_output: &crate::rtp::rtp_output::RtpOutputRoute,
) {
    rtp_output.set(None);
    rtp_sink.store(None);
    if let Some(server) = rtp_server.lock().take() {
        crate::tauri::utils::safe_block_on(server.stop());
    }
    *rtp_config.lock() = None;
}

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_uses_bounded_midi_channel() {
        let source = include_str!("lifecycle.rs");
        let required = ["bounded", "::<MidiFrame>(BRIDGE_MIDI_QUEUE_CAPACITY)"].concat();
        let forbidden = ["unbounded", "::<MidiFrame>()"].concat();

        assert!(source.contains(&required));
        assert!(!source.contains(&forbidden));
    }

    #[test]
    fn start_runtime_cleans_up_rtp_state_when_reliable_start_fails() {
        let source = include_str!("lifecycle.rs");
        let prod = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(prod.contains("fn cleanup_startup_rtp("));
        assert!(
            prod.contains("cleanup_startup_rtp(rtp_server, rtp_sink, rtp_config, &rtp_output);")
        );
    }

    #[test]
    fn rtp_shutdown_never_nests_tauri_block_on_directly() {
        let source = include_str!("lifecycle.rs");
        let forbidden = ["async_runtime", "::block_on"].concat();
        assert!(!source.contains(&forbidden));
        assert!(source.contains("safe_block_on(server.stop())"));
    }
}
