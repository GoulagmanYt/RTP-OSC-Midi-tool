use super::{
    activity::{record_activity, MidiActivityTracker},
    midi_io::{open_output, reset_midi_output},
    pipeline::{
        handle_midi_frame, midi_reset_generation, record_fanout_drop, request_critical_midi_reset,
        take_critical_midi_reset_request, update_pipeline_queue_depth, ConfigSnapshot,
    },
};
use crate::midi_queue::{bounded, generation_action, GenerationAction, Receiver, Sender};
use crate::{
    audio::AudioEngine,
    config::Config,
    logger::FrontendLogger,
    midi::{is_critical_release_message, MidiFrame},
    osc::OscClient,
    types::MidiNoteEvent,
};
use crossbeam_channel::RecvTimeoutError;
use midir::MidiOutputConnection;
use parking_lot::Mutex;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use tauri::{Emitter, Window};

const MIDI_NOTE_EVENT: &str = "midi:note";
// Absorb the same bounded burst as the input after a scheduling interruption.
const FANOUT_QUEUE_CAPACITY: usize = super::lifecycle::BRIDGE_MIDI_QUEUE_CAPACITY;
const PROCESSING_BATCH_LIMIT: usize = 256;

fn spawn_named(
    name: &str,
    run: impl FnOnce() + Send + 'static,
) -> Result<thread::JoinHandle<()>, String> {
    thread::Builder::new()
        .name(name.into())
        .spawn(run)
        .map_err(|error| format!("Failed to spawn {name} thread: {error}"))
}

struct FanoutFrame {
    frame: MidiFrame,
    generation: u64,
    route_generation: u64,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_processing_loop(
    shared_config: Arc<Mutex<Config>>,
    config_rev: Arc<AtomicU64>,
    panic_revision: Arc<AtomicU64>,
    osc: OscClient,
    midi_rx: Receiver<MidiFrame>,
    stop: Arc<AtomicBool>,
    midi_out: Option<MidiOutputConnection>,
    logger: FrontendLogger,
    audio: AudioEngine,
    activity: Arc<Mutex<MidiActivityTracker>>,
    osc_counter: Arc<AtomicU32>,
    actual_midi_out: Arc<Mutex<Option<String>>>,
    midi_event_tx: Sender<MidiNoteEvent>,
    rtp_output: crate::rtp::rtp_output::RtpOutputRoute,
) -> Result<thread::JoinHandle<()>, String> {
    spawn_named("midi-routing", move || {
        processing_loop(
            shared_config,
            config_rev,
            panic_revision,
            osc,
            midi_rx,
            stop,
            midi_out,
            logger,
            audio,
            activity,
            osc_counter,
            actual_midi_out,
            midi_event_tx,
            rtp_output,
        );
    })
}

#[allow(clippy::too_many_arguments)]
fn processing_loop(
    shared_config: Arc<Mutex<Config>>,
    config_rev: Arc<AtomicU64>,
    panic_revision: Arc<AtomicU64>,
    osc: OscClient,
    midi_rx: Receiver<MidiFrame>,
    stop: Arc<AtomicBool>,
    midi_out: Option<MidiOutputConnection>,
    logger: FrontendLogger,
    audio: AudioEngine,
    activity: Arc<Mutex<MidiActivityTracker>>,
    osc_counter: Arc<AtomicU32>,
    actual_midi_out: Arc<Mutex<Option<String>>>,
    midi_event_tx: Sender<MidiNoteEvent>,
    rtp_output: crate::rtp::rtp_output::RtpOutputRoute,
) {
    let _priority = crate::audio::windows_tuning::prioritize_midi_thread();
    let initial_cfg = shared_config.lock().clone();
    logger.info(format!(
        "Bridge actif vers {}:{}",
        initial_cfg.osc.target_ip, initial_cfg.osc.target_port
    ));

    let (midi_thru_tx, midi_thru_rx) = bounded::<FanoutFrame>(FANOUT_QUEUE_CAPACITY);
    let (osc_tx, osc_rx) = bounded::<FanoutFrame>(FANOUT_QUEUE_CAPACITY);
    let midi_worker = match spawn_midi_thru_worker(
        shared_config.clone(),
        config_rev.clone(),
        Arc::clone(&panic_revision),
        midi_thru_rx,
        stop.clone(),
        midi_out,
        logger.clone(),
        audio.clone(),
        actual_midi_out.clone(),
        osc_counter.clone(),
        midi_event_tx.clone(),
    ) {
        Ok(worker) => worker,
        Err(error) => {
            logger.error(error);
            return;
        }
    };
    let osc_worker = match spawn_osc_worker(
        shared_config.clone(),
        config_rev.clone(),
        osc_rx,
        stop.clone(),
        osc,
        logger.clone(),
        audio.clone(),
        osc_counter.clone(),
        midi_event_tx.clone(),
    ) {
        Ok(worker) => worker,
        Err(error) => {
            logger.error(error);
            drop(midi_thru_tx);
            let _ = midi_worker.join();
            return;
        }
    };

    let mut snapshot = ConfigSnapshot::from(&initial_cfg);
    snapshot.rtp_output = Some(rtp_output.clone());
    let mut cached_rev = config_rev.load(Ordering::Relaxed);
    let mut sustain_pressed_state = super::pipeline::OscOutputState::default();
    let mut unused_midi_out = None;
    let mut unused_notes = crate::midi::ActiveNotes::default();
    let mut generation = midi_reset_generation();
    let mut pending = None;
    let mut source_state = crate::midi::SourceMidiState::default();
    let mut scoped_releases = std::collections::VecDeque::new();

    while !stop.load(Ordering::Relaxed) {
        let observed_generation = midi_reset_generation();
        let _ = take_critical_midi_reset_request();
        if generation != observed_generation {
            generation = observed_generation;
            source_state = crate::midi::SourceMidiState::default();
            scoped_releases.clear();
            // Invalidate queued work before allowing new notes after the reset.
            audio.request_emergency_midi_reset();
            panic_revision.fetch_add(1, Ordering::AcqRel);
        }
        let rev_now = config_rev.load(Ordering::Relaxed);
        if rev_now != cached_rev {
            let cfg = shared_config.lock().clone();
            snapshot = ConfigSnapshot::from(&cfg);
            snapshot.rtp_output = Some(rtp_output.clone());
            cached_rev = rev_now;
        }

        update_pipeline_queue_depth(midi_rx.len());

        // Batch-drain the bounded input queue. Audio injection happens first;
        // OSC and MIDI Thru are dispatched to independent bounded workers.
        let first = scoped_releases
            .pop_front()
            .or_else(|| pending.take())
            .map_or_else(|| midi_rx.recv_timeout(Duration::from_millis(1)), Ok);
        match first {
            Ok(frame) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match generation_action(
                    (frame.generation, 0),
                    (generation, 0),
                    (midi_reset_generation(), 0),
                ) {
                    GenerationAction::Discard => continue,
                    GenerationAction::Defer => {
                        pending = Some(frame);
                        continue;
                    }
                    GenerationAction::Ready => {}
                }
                update_pipeline_queue_depth(midi_rx.len());
                if frame.source.starts_with("RTP:") && frame.data.as_slice() == [0xFF] {
                    for bytes in source_state.release_source(&frame.source) {
                        let mut release =
                            crate::midi::MidiFrame::copy_realtime(&bytes, frame.source.clone())
                                .expect("inline release");
                        release.generation = frame.generation;
                        scoped_releases.push_back(release);
                    }
                    send_fanout(&osc_tx, frame, generation, snapshot.osc_enabled);
                    continue;
                }
                source_state.observe(&frame);
                record_activity(&activity, &frame);
                dispatch_processing_frame(
                    &snapshot,
                    &mut unused_midi_out,
                    &logger,
                    frame,
                    &audio,
                    &osc_counter,
                    &mut sustain_pressed_state,
                    &midi_event_tx,
                    &mut unused_notes,
                    &midi_thru_tx,
                    &osc_tx,
                    generation,
                );
                // Drain remaining buffered messages without waiting.
                for _ in 1..PROCESSING_BATCH_LIMIT {
                    if stop.load(Ordering::Relaxed) || midi_reset_generation() != generation {
                        break;
                    }
                    let Ok(frame) = scoped_releases
                        .pop_front()
                        .map_or_else(|| midi_rx.try_recv(), Ok)
                    else {
                        break;
                    };
                    match generation_action(
                        (frame.generation, 0),
                        (generation, 0),
                        (midi_reset_generation(), 0),
                    ) {
                        GenerationAction::Discard => continue,
                        GenerationAction::Defer => {
                            pending = Some(frame);
                            break;
                        }
                        GenerationAction::Ready => {}
                    }
                    update_pipeline_queue_depth(midi_rx.len());
                    if frame.source.starts_with("RTP:") && frame.data.as_slice() == [0xFF] {
                        for bytes in source_state.release_source(&frame.source) {
                            let mut release =
                                crate::midi::MidiFrame::copy_realtime(&bytes, frame.source.clone())
                                    .expect("inline release");
                            release.generation = frame.generation;
                            scoped_releases.push_back(release);
                        }
                        send_fanout(&osc_tx, frame, generation, snapshot.osc_enabled);
                        continue;
                    }
                    source_state.observe(&frame);
                    record_activity(&activity, &frame);
                    dispatch_processing_frame(
                        &snapshot,
                        &mut unused_midi_out,
                        &logger,
                        frame,
                        &audio,
                        &osc_counter,
                        &mut sustain_pressed_state,
                        &midi_event_tx,
                        &mut unused_notes,
                        &midi_thru_tx,
                        &osc_tx,
                        generation,
                    );
                }
                update_pipeline_queue_depth(midi_rx.len());
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }

    for ch in 0..16u8 {
        audio.send_midi(&[0xB0 | ch, 120, 0]);
        audio.send_midi(&[0xB0 | ch, 121, 0]);
        audio.send_midi(&[0xB0 | ch, 123, 0]);
    }
    drop(midi_thru_tx);
    drop(osc_tx);
    let _ = midi_worker.join();
    let _ = osc_worker.join();
}

#[allow(clippy::too_many_arguments)]
fn dispatch_processing_frame(
    snapshot: &ConfigSnapshot,
    unused_midi_out: &mut Option<MidiOutputConnection>,
    logger: &FrontendLogger,
    frame: MidiFrame,
    audio: &AudioEngine,
    osc_counter: &Arc<AtomicU32>,
    sustain_pressed_state: &mut super::pipeline::OscOutputState,
    midi_event_tx: &Sender<MidiNoteEvent>,
    unused_notes: &mut crate::midi::ActiveNotes,
    midi_thru_tx: &Sender<FanoutFrame>,
    osc_tx: &Sender<FanoutFrame>,
    generation: u64,
) {
    let is_critical = is_critical_release_message(frame.data.as_slice());
    let midi_thru_frame = if snapshot.midi_thru {
        match frame.clone_realtime() {
            Some(cloned) => Some(cloned),
            None => {
                record_fanout_drop();
                if is_critical {
                    request_critical_midi_reset();
                    return;
                }
                None
            }
        }
    } else {
        None
    };
    let is_sysex = frame.data.first() == Some(&0xF0);
    let osc_frame = if is_sysex {
        None
    } else {
        match frame.clone_realtime() {
            Some(cloned) => Some(cloned),
            None => {
                record_fanout_drop();
                if is_critical {
                    request_critical_midi_reset();
                    return;
                }
                None
            }
        }
    };
    handle_midi_frame(
        snapshot,
        None,
        unused_midi_out,
        logger,
        frame,
        audio,
        osc_counter,
        sustain_pressed_state,
        midi_event_tx,
        true,
        false,
        false,
        unused_notes,
        None,
    );
    if let Some(midi_thru_frame) = midi_thru_frame {
        send_fanout(midi_thru_tx, midi_thru_frame, generation, true);
    }
    if let Some(osc_frame) = osc_frame {
        send_fanout(osc_tx, osc_frame, generation, snapshot.osc_enabled);
    }
}

fn midi_output_route_changed(previous: &Config, next: &Config) -> bool {
    previous.midi.output_device != next.midi.output_device
        || previous.midi.channel_filter != next.midi.channel_filter
        || previous.midi.thru_enabled != next.midi.thru_enabled
        || !ConfigSnapshot::from(previous).same_profiles(&ConfigSnapshot::from(next))
}

fn osc_output_route_changed(previous: &Config, next: &Config) -> bool {
    previous.osc.enabled != next.osc.enabled
        || previous.osc.target_ip != next.osc.target_ip
        || previous.osc.target_port != next.osc.target_port
        || previous.midi.channel_filter != next.midi.channel_filter
        || !ConfigSnapshot::from(previous).same_profiles(&ConfigSnapshot::from(next))
}

fn send_fanout(tx: &Sender<FanoutFrame>, frame: MidiFrame, generation: u64, carries_output: bool) {
    if let Err(error) = tx.try_send(FanoutFrame {
        frame,
        generation,
        route_generation: tx.recovery().generation(),
    }) {
        let lost = error.into_inner();
        record_fanout_drop();
        // The OSC worker also feeds the UI when OSC is disabled. Losing a UI
        // update must never silence audio or release the sustain pedal.
        if carries_output && is_critical_release_message(lost.frame.data.as_slice()) {
            tx.recovery().request_reset();
        }
    }
}

fn flush_midi_output(
    out: &mut MidiOutputConnection,
    notes: &mut crate::midi::ActiveNotes,
    logger: &FrontendLogger,
) {
    notes.release_all(|message| {
        let _ = out.send(&message);
    });
    reset_midi_output(out, logger);
}

#[allow(clippy::too_many_arguments)]
fn spawn_midi_thru_worker(
    shared_config: Arc<Mutex<Config>>,
    config_rev: Arc<AtomicU64>,
    panic_revision: Arc<AtomicU64>,
    rx: Receiver<FanoutFrame>,
    stop: Arc<AtomicBool>,
    mut midi_out: Option<MidiOutputConnection>,
    logger: FrontendLogger,
    audio: AudioEngine,
    actual_midi_out: Arc<Mutex<Option<String>>>,
    osc_counter: Arc<AtomicU32>,
    midi_event_tx: Sender<MidiNoteEvent>,
) -> Result<thread::JoinHandle<()>, String> {
    spawn_named("midi-thru", move || {
        let _priority = crate::audio::windows_tuning::prioritize_midi_thread();
        let mut cached_rev = config_rev.load(Ordering::Acquire);
        let initial = shared_config.lock().clone();
        let mut snapshot = ConfigSnapshot::from(&initial);
        let mut previous_config = initial.clone();
        let mut cached_panic_revision = panic_revision.load(Ordering::Acquire);
        let mut midi_out_name = initial.midi.output_device;
        let mut next_output_reconnect = std::time::Instant::now();
        let mut output_reconnect_backoff = Duration::from_millis(500);
        let mut sustain = super::pipeline::OscOutputState::default();
        let mut active_notes = crate::midi::ActiveNotes::default();
        let mut cached_generation = midi_reset_generation();
        let mut route_generation = rx.recovery().generation();
        let mut pending = None;
        if let Some(out) = midi_out.as_mut() {
            flush_midi_output(out, &mut active_notes, &logger);
        }
        while !stop.load(Ordering::Relaxed) {
            let current_panic_revision = panic_revision.load(Ordering::Acquire);
            if current_panic_revision != cached_panic_revision
                || cached_generation != midi_reset_generation()
                || route_generation != rx.recovery().generation()
            {
                cached_generation = midi_reset_generation();
                route_generation = rx.recovery().generation();
                if let Some(out) = midi_out.as_mut() {
                    flush_midi_output(out, &mut active_notes, &logger);
                }
                sustain.clear();
                cached_panic_revision = current_panic_revision;
            }
            let observed_rev = config_rev.load(Ordering::Acquire);
            if observed_rev != cached_rev {
                let config = shared_config.lock().clone();
                snapshot = ConfigSnapshot::from(&config);
                cached_rev = observed_rev;
                if midi_output_route_changed(&previous_config, &config) {
                    if let Some(out) = midi_out.as_mut() {
                        flush_midi_output(out, &mut active_notes, &logger);
                    }
                    sustain.clear();
                }
                previous_config = config.clone();
                if config.midi.output_device != midi_out_name {
                    drop(midi_out.take());
                    *actual_midi_out.lock() = None;
                    let (connection, connected) = open_output(&config, &logger);
                    midi_out = connection;
                    *actual_midi_out.lock() = connected;
                    midi_out_name = config.midi.output_device;
                    if let Some(out) = midi_out.as_mut() {
                        flush_midi_output(out, &mut active_notes, &logger);
                    }
                    output_reconnect_backoff = Duration::from_millis(500);
                    next_output_reconnect = std::time::Instant::now() + Duration::from_millis(500);
                }
            }
            if midi_out.is_none()
                && snapshot.midi_thru
                && midi_out_name.as_deref().is_some_and(|name| {
                    name != crate::config::VST_INTERNAL_OUTPUT
                        && name != crate::config::VST_INTERNAL_OUTPUT_LEGACY
                })
                && std::time::Instant::now() >= next_output_reconnect
            {
                let config = shared_config.lock().clone();
                let (connection, connected) = open_output(&config, &logger);
                midi_out = connection;
                *actual_midi_out.lock() = connected;
                if let Some(out) = midi_out.as_mut() {
                    flush_midi_output(out, &mut active_notes, &logger);
                    output_reconnect_backoff = Duration::from_millis(500);
                } else {
                    output_reconnect_backoff =
                        (output_reconnect_backoff * 2).min(Duration::from_secs(10));
                }
                next_output_reconnect = std::time::Instant::now() + output_reconnect_backoff;
            }
            match pending
                .take()
                .map_or_else(|| rx.recv_timeout(Duration::from_millis(5)), Ok)
            {
                Ok(envelope) => {
                    match generation_action(
                        (envelope.generation, envelope.route_generation),
                        (cached_generation, route_generation),
                        (midi_reset_generation(), rx.recovery().generation()),
                    ) {
                        GenerationAction::Discard => continue,
                        GenerationAction::Defer => {
                            pending = Some(envelope);
                            continue;
                        }
                        GenerationAction::Ready => {}
                    }
                    let frame = envelope.frame;
                    let deliver_external = !frame.source.starts_with("StressTest");
                    let was_connected = midi_out.is_some();
                    handle_midi_frame(
                        &snapshot,
                        None,
                        &mut midi_out,
                        &logger,
                        frame,
                        &audio,
                        &osc_counter,
                        &mut sustain,
                        &midi_event_tx,
                        false,
                        deliver_external,
                        false,
                        &mut active_notes,
                        Some(rx.recovery()),
                    );
                    if was_connected && midi_out.is_none() {
                        *actual_midi_out.lock() = None;
                    }
                    for _ in 1..PROCESSING_BATCH_LIMIT {
                        if stop.load(Ordering::Relaxed)
                            || midi_reset_generation() != cached_generation
                            || rx.recovery().generation() != route_generation
                        {
                            break;
                        }
                        let Ok(envelope) = rx.try_recv() else {
                            break;
                        };
                        match generation_action(
                            (envelope.generation, envelope.route_generation),
                            (cached_generation, route_generation),
                            (midi_reset_generation(), rx.recovery().generation()),
                        ) {
                            GenerationAction::Discard => continue,
                            GenerationAction::Defer => {
                                pending = Some(envelope);
                                break;
                            }
                            GenerationAction::Ready => {}
                        }
                        let frame = envelope.frame;
                        let deliver_external = !frame.source.starts_with("StressTest");
                        let was_connected = midi_out.is_some();
                        handle_midi_frame(
                            &snapshot,
                            None,
                            &mut midi_out,
                            &logger,
                            frame,
                            &audio,
                            &osc_counter,
                            &mut sustain,
                            &midi_event_tx,
                            false,
                            deliver_external,
                            false,
                            &mut active_notes,
                            Some(rx.recovery()),
                        );
                        if was_connected && midi_out.is_none() {
                            *actual_midi_out.lock() = None;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(out) = midi_out.as_mut() {
            flush_midi_output(out, &mut active_notes, &logger);
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_osc_worker(
    shared_config: Arc<Mutex<Config>>,
    config_rev: Arc<AtomicU64>,
    rx: Receiver<FanoutFrame>,
    stop: Arc<AtomicBool>,
    osc: OscClient,
    logger: FrontendLogger,
    audio: AudioEngine,
    osc_counter: Arc<AtomicU32>,
    midi_event_tx: Sender<MidiNoteEvent>,
) -> Result<thread::JoinHandle<()>, String> {
    spawn_named("osc-send", move || {
        let _priority = crate::audio::windows_tuning::prioritize_midi_thread();
        let mut cached_rev = config_rev.load(Ordering::Acquire);
        let initial = shared_config.lock().clone();
        let mut snapshot = ConfigSnapshot::from(&initial);
        let mut previous_config = initial.clone();
        let mut osc_client = Some(osc);
        let mut current_target = (initial.osc.target_ip, initial.osc.target_port);
        let mut sustain = super::pipeline::OscOutputState::default();
        let mut active_notes = crate::midi::ActiveNotes::default();
        let mut cached_generation = midi_reset_generation();
        let mut route_generation = rx.recovery().generation();
        let mut pending = None;
        let mut no_midi_out = None;
        let mut reset_pending = false;
        let mut reset_retry = RetrySchedule::new();
        let mut client_retry = RetrySchedule::new();
        while !stop.load(Ordering::Relaxed) {
            let generation = midi_reset_generation();
            if cached_generation != generation || route_generation != rx.recovery().generation() {
                route_generation = rx.recovery().generation();
                cached_generation = generation;
                reset_pending = true;
                reset_retry.reset();
                sustain.clear();
            }
            let observed_rev = config_rev.load(Ordering::Acquire);
            if observed_rev != cached_rev {
                let config = shared_config.lock().clone();
                if osc_output_route_changed(&previous_config, &config) {
                    if let Some(client) = osc_client.as_ref() {
                        let _ = client.send_reset_all();
                    }
                    sustain.clear();
                    reset_pending = true;
                    reset_retry.reset();
                }
                previous_config = config.clone();
                snapshot = ConfigSnapshot::from(&config);
                cached_rev = observed_rev;
            }
            match update_osc_client(
                &snapshot,
                &mut osc_client,
                &mut current_target,
                &mut client_retry,
            ) {
                Some(OscClientUpdate::Connected) => logger.info(format!(
                    "Cible OSC mise a jour -> {}:{}",
                    current_target.0, current_target.1
                )),
                Some(OscClientUpdate::Failed(error)) => {
                    logger.error(format!("Impossible de creer le client OSC: {error}"))
                }
                Some(OscClientUpdate::Suspended) => logger.debug("OSC desactive (client suspendu)"),
                None => {}
            }
            if reset_pending && reset_retry.ready() {
                if !snapshot.osc_enabled {
                    reset_pending = false;
                } else if let Some(client) = osc_client.as_ref() {
                    match client.send_reset_all() {
                        Ok(()) => {
                            reset_pending = false;
                            reset_retry.reset();
                            // Notes observed while the destination was unavailable still need sending.
                            sustain.reset_sent();
                            if let Err(error) = sustain.flush(|index, pressed| {
                                match index {
                                    Some(index) => client.send_note(index, pressed),
                                    None => client.send_sustain(pressed),
                                }?;
                                osc_counter.fetch_add(1, Ordering::Relaxed);
                                Ok(())
                            }) {
                                logger.warn(format!("Reprise OSC en attente: {error}"));
                                reset_pending = true;
                                reset_retry.failed();
                            }
                        }
                        Err(error) => {
                            logger.warn(format!("Reset OSC en attente: {error}"));
                            reset_retry.failed();
                        }
                    }
                }
            }
            match pending
                .take()
                .map_or_else(|| rx.recv_timeout(Duration::from_millis(5)), Ok)
            {
                Ok(envelope) => {
                    match generation_action(
                        (envelope.generation, envelope.route_generation),
                        (cached_generation, route_generation),
                        (midi_reset_generation(), rx.recovery().generation()),
                    ) {
                        GenerationAction::Discard => continue,
                        GenerationAction::Defer => {
                            pending = Some(envelope);
                            continue;
                        }
                        GenerationAction::Ready => {}
                    }
                    let frame = envelope.frame;
                    let deliver_external = !frame.source.starts_with("StressTest");
                    handle_midi_frame(
                        &snapshot,
                        osc_client.as_ref().filter(|_| !reset_pending),
                        &mut no_midi_out,
                        &logger,
                        frame,
                        &audio,
                        &osc_counter,
                        &mut sustain,
                        &midi_event_tx,
                        false,
                        false,
                        deliver_external,
                        &mut active_notes,
                        Some(rx.recovery()),
                    );
                    for _ in 1..PROCESSING_BATCH_LIMIT {
                        if stop.load(Ordering::Relaxed)
                            || midi_reset_generation() != cached_generation
                            || rx.recovery().generation() != route_generation
                        {
                            break;
                        }
                        let Ok(envelope) = rx.try_recv() else {
                            break;
                        };
                        match generation_action(
                            (envelope.generation, envelope.route_generation),
                            (cached_generation, route_generation),
                            (midi_reset_generation(), rx.recovery().generation()),
                        ) {
                            GenerationAction::Discard => continue,
                            GenerationAction::Defer => {
                                pending = Some(envelope);
                                break;
                            }
                            GenerationAction::Ready => {}
                        }
                        let frame = envelope.frame;
                        let deliver_external = !frame.source.starts_with("StressTest");
                        handle_midi_frame(
                            &snapshot,
                            osc_client.as_ref().filter(|_| !reset_pending),
                            &mut no_midi_out,
                            &logger,
                            frame,
                            &audio,
                            &osc_counter,
                            &mut sustain,
                            &midi_event_tx,
                            false,
                            false,
                            deliver_external,
                            &mut active_notes,
                            Some(rx.recovery()),
                        );
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(client) = osc_client.as_ref() {
            let _ = client.send_reset_all();
        }
    })
}

enum OscClientUpdate {
    Connected,
    Failed(String),
    Suspended,
}

fn update_osc_client(
    snapshot: &ConfigSnapshot,
    osc_client: &mut Option<OscClient>,
    current_target: &mut (String, u16),
    retry: &mut RetrySchedule,
) -> Option<OscClientUpdate> {
    let target_changed = current_target.1 != snapshot.osc_target_port
        || current_target.0.as_str() != snapshot.osc_target_ip;

    if target_changed {
        current_target.0.clone_from(&snapshot.osc_target_ip);
        current_target.1 = snapshot.osc_target_port;
        retry.reset();
    }

    if snapshot.osc_enabled {
        if target_changed || (osc_client.is_none() && retry.ready()) {
            match OscClient::new(&snapshot.osc_target_ip, snapshot.osc_target_port) {
                Ok(new_osc) => {
                    *osc_client = Some(new_osc);
                    retry.reset();
                    return Some(OscClientUpdate::Connected);
                }
                Err(err) => {
                    *osc_client = None;
                    retry.failed();
                    return Some(OscClientUpdate::Failed(err));
                }
            }
        }
    } else {
        let suspended = osc_client.take().is_some();
        retry.reset();
        if suspended {
            return Some(OscClientUpdate::Suspended);
        }
    }
    None
}

struct RetrySchedule {
    next: std::time::Instant,
    delay: Duration,
}

impl RetrySchedule {
    fn new() -> Self {
        Self {
            next: std::time::Instant::now(),
            delay: Duration::from_millis(500),
        }
    }

    fn ready(&self) -> bool {
        std::time::Instant::now() >= self.next
    }

    fn reset(&mut self) {
        *self = Self::new();
    }

    fn failed(&mut self) {
        self.next = std::time::Instant::now() + self.delay;
        self.delay = (self.delay * 2).min(Duration::from_secs(10));
    }
}

pub(super) fn spawn_midi_event_emitter(
    stop: Arc<AtomicBool>,
    window: Window,
    rx: Receiver<MidiNoteEvent>,
) -> Result<thread::JoinHandle<()>, String> {
    spawn_named("midi-ui-events", move || {
        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => {
                    let _ = window.emit(MIDI_NOTE_EVENT, event);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    })
}

impl crate::midi_queue::Priority for FanoutFrame {
    fn critical(&self) -> bool {
        crate::midi::is_critical_release_message(self.frame.data.as_slice())
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::bridge::pipeline::{try_enqueue_midi_frame, EnqueueOutcome};

    #[test]
    fn invalid_osc_target_backs_off_and_a_new_target_recovers_immediately() {
        let mut config = Config::default();
        config.osc.enabled = true;
        config.osc.target_ip = "invalid address".into();
        let mut snapshot = ConfigSnapshot::from(&config);
        let mut client = None;
        let mut target = (String::new(), 0);
        let mut retry = RetrySchedule::new();
        assert!(matches!(
            update_osc_client(&snapshot, &mut client, &mut target, &mut retry),
            Some(OscClientUpdate::Failed(_))
        ));
        for _ in 0..10_000 {
            assert!(update_osc_client(&snapshot, &mut client, &mut target, &mut retry).is_none());
        }
        assert!(client.is_none());
        snapshot.osc_target_ip = "127.0.0.1".into();
        assert!(matches!(
            update_osc_client(&snapshot, &mut client, &mut target, &mut retry),
            Some(OscClientUpdate::Connected)
        ));
        assert!(client.is_some());
        snapshot.osc_enabled = false;
        assert!(matches!(
            update_osc_client(&snapshot, &mut client, &mut target, &mut retry),
            Some(OscClientUpdate::Suspended)
        ));
        assert!(client.is_none());
        snapshot.osc_enabled = true;
        assert!(matches!(
            update_osc_client(&snapshot, &mut client, &mut target, &mut retry),
            Some(OscClientUpdate::Connected)
        ));
    }

    fn note(status: u8, channel: u8, pitch: u8) -> MidiFrame {
        MidiFrame {
            generation: MidiFrame::current_generation(),
            ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
            data: smallvec::smallvec![
                status | channel,
                pitch,
                if status == 0x90 { 100 } else { 0 }
            ],
            source: Arc::from("regression"),
        }
    }

    #[test]
    fn sound_and_logging_changes_preserve_auxiliary_notes() {
        let previous = Config::default();
        let mut next = previous.clone();
        next.audio.gain_db = previous.audio.gain_db + 1.0;
        next.audio.game_mode = !previous.audio.game_mode;
        next.audio.vst_eq_by_plugin.insert(
            "regression".into(),
            crate::config::VstEqSettings {
                enabled: true,
                ..Default::default()
            },
        );
        next.logging.verbose = !previous.logging.verbose;
        next.osc.log_messages = !previous.osc.log_messages;
        assert!(!midi_output_route_changed(&previous, &next));
        assert!(!osc_output_route_changed(&previous, &next));

        next.osc.target_port = previous.osc.target_port + 1;
        assert!(osc_output_route_changed(&previous, &next));
        assert!(!midi_output_route_changed(&previous, &next));
        next = previous.clone();
        next.midi.output_device = Some("Different destination".into());
        assert!(midi_output_route_changed(&previous, &next));
        assert!(!osc_output_route_changed(&previous, &next));
        next = previous.clone();
        next.midi.channel_filter = Some(2);
        assert!(osc_output_route_changed(&previous, &next));
        assert!(midi_output_route_changed(&previous, &next));
    }

    #[test]
    fn fanout_reserve_and_recovery_classify_prepared_sustain_release() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = bounded(8);
        for _ in 0..7 {
            send_fanout(&tx, note(0x90, 0, 60), 0, true);
        }
        let mut release = note(0xB0, 0, 64);
        release.data[2] = 0;
        send_fanout(&tx, release, 0, true);
        assert_eq!(rx.len(), 8);
        let mut release = note(0xB0, 0, 64);
        release.data[2] = 0;
        send_fanout(&tx, release, 0, true);
        assert_eq!(tx.recovery().generation(), 1);
    }

    #[test]
    fn ten_thousand_polyphonic_notes_cross_bounded_queues_and_all_release() {
        let (input, receiver) = bounded(256);
        let (output, sink) = bounded(256);
        let mut active = crate::midi::ActiveNotes::default();
        let mut on_count = 0;
        let mut off_count = 0;
        for batch in 0..100 {
            for status in [0x90, 0x80] {
                for n in 0..100 {
                    assert_eq!(
                        try_enqueue_midi_frame(&input, note(status, (batch % 16) as u8, n))
                            .unwrap(),
                        EnqueueOutcome::Enqueued
                    );
                }
                for frame in receiver.try_iter() {
                    send_fanout(&output, frame, 0, true);
                }
                for envelope in sink.try_iter() {
                    if envelope.frame.data[0] & 0xF0 == 0x90 {
                        on_count += 1;
                    } else {
                        off_count += 1;
                    }
                    active.observe(&envelope.frame.data);
                }
            }
        }
        assert_eq!((on_count, off_count), (10_000, 10_000));
        active.release_all(|_| panic!("Unmatched active note after burst"));
    }

    #[test]
    fn ui_only_overflow_does_not_reset_notes_or_sustain() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, _rx) = bounded(1);
        let generation = midi_reset_generation();
        send_fanout(&tx, note(0x90, 0, 60), generation, false);
        send_fanout(&tx, note(0x80, 0, 60), generation, false);
        send_fanout(
            &tx,
            MidiFrame {
                generation: MidiFrame::current_generation(),
                ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
                data: smallvec::smallvec![0xB0, 64, 0],
                source: Arc::from("regression"),
            },
            generation,
            false,
        );
        assert_eq!(midi_reset_generation(), generation);
    }

    #[test]
    fn full_input_burst_preserves_sustain_and_release_order() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = bounded(FANOUT_QUEUE_CAPACITY);
        let generation = midi_reset_generation();
        for i in 0..super::super::lifecycle::BRIDGE_MIDI_QUEUE_CAPACITY {
            let data = match i % 4 {
                0 => smallvec::smallvec![0xB0, 64, 127],
                1 => smallvec::smallvec![0x90, 60, 100],
                2 => smallvec::smallvec![0x80, 60, 0],
                _ => smallvec::smallvec![0xB0, 64, 0],
            };
            send_fanout(
                &tx,
                MidiFrame {
                    generation: MidiFrame::current_generation(),
                    ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
                    data,
                    source: Arc::from("regression"),
                },
                generation,
                true,
            );
        }
        assert_eq!(midi_reset_generation(), generation);
        assert_eq!(
            rx.len(),
            super::super::lifecycle::BRIDGE_MIDI_QUEUE_CAPACITY
        );
        for (i, event) in rx.try_iter().enumerate() {
            let expected: &[u8] = match i % 4 {
                0 => &[0xB0, 64, 127],
                1 => &[0x90, 60, 100],
                2 => &[0x80, 60, 0],
                _ => &[0xB0, 64, 0],
            };
            assert_eq!(event.frame.data.as_slice(), expected);
        }
    }

    #[test]
    fn release_overflow_invalidates_queued_note_on_without_waiting() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = bounded(1);
        let generation = midi_reset_generation();
        send_fanout(&tx, note(0x90, 0, 60), generation, true);
        send_fanout(&tx, note(0x80, 0, 60), generation, true);
        let old = rx.recv().unwrap();
        assert_eq!(old.generation, midi_reset_generation());
        assert!(old.route_generation < rx.recovery().generation());
    }
}
