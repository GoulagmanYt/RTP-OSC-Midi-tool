use super::pipeline::try_enqueue_midi_frame;
use crate::midi_queue::Sender;
use crate::{
    config::{Config, RTP_VIRTUAL_INPUT, VST_INTERNAL_OUTPUT, VST_INTERNAL_OUTPUT_LEGACY},
    logger::FrontendLogger,
    midi::MidiFrame,
};
use midir::{
    Ignore, MidiInput, MidiInputConnection, MidiInputPort, MidiOutput, MidiOutputConnection,
    MidiOutputPort,
};
use parking_lot::Mutex;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const MIDI_WATCH_TICK: Duration = Duration::from_millis(200);
const CONNECTED_PORT_CHECK_INTERVAL: Duration = Duration::from_millis(1_000);

pub(super) fn watch_midi_input(
    shared_config: Arc<Mutex<Config>>,
    config_rev: Arc<AtomicU64>,
    midi_tx: Sender<MidiFrame>,
    stop: Arc<AtomicBool>,
    logger: FrontendLogger,
    actual_midi_in: Arc<Mutex<Option<String>>>,
) {
    let mut seen_rev = config_rev.load(Ordering::Relaxed);
    let mut cached_cfg = shared_config.lock().clone();
    let mut current_conn: Option<MidiInputConnection<Sender<MidiFrame>>> = None;
    let mut last_connect_error: Option<String> = None;
    let mut wait_for_config_change_only = false;
    let mut probe_input: Option<MidiInput> = None;
    let mut last_presence_check: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let rev_now = config_rev.load(Ordering::Relaxed);
        if rev_now != seen_rev {
            let new_cfg = shared_config.lock().clone();
            let midi_changed = new_cfg.midi.input_device != cached_cfg.midi.input_device
                || new_cfg.midi.hotplug != cached_cfg.midi.hotplug;
            cached_cfg = new_cfg;
            seen_rev = rev_now;
            wait_for_config_change_only = false;
            if midi_changed && current_conn.is_some() {
                logger.info("Reconnexion MIDI IN (changement de peripherique)");
                super::pipeline::request_critical_midi_reset();
                current_conn = None;
                last_presence_check = None;
            }
        }

        if cached_cfg
            .midi
            .input_device
            .as_ref()
            .map(|s| s == RTP_VIRTUAL_INPUT)
            .unwrap_or(false)
        {
            current_conn = None;
            last_presence_check = None;
            *actual_midi_in.lock() = Some(RTP_VIRTUAL_INPUT.to_string());
            last_connect_error = None;
            thread::sleep(MIDI_WATCH_TICK);
            continue;
        }

        // Keep disconnect detection active even when `hotplug == false` so a
        // physically unplugged controller still triggers a stuck-note reset,
        // while throttling port enumeration to ~1s and reusing one probe handle.
        if current_conn.is_some()
            && last_presence_check
                .is_none_or(|checked| checked.elapsed() >= CONNECTED_PORT_CHECK_INTERVAL)
        {
            last_presence_check = Some(Instant::now());
            if !is_configured_input_present(&mut probe_input, cached_cfg.midi.input_device.as_ref())
            {
                current_conn = None;
                last_presence_check = None;
                wait_for_config_change_only = !cached_cfg.midi.hotplug;
                *actual_midi_in.lock() = None;
                super::pipeline::request_critical_midi_reset();
            }
        }
        if current_conn.is_none() && !wait_for_config_change_only {
            match open_input(&cached_cfg, midi_tx.clone(), &logger) {
                Ok((conn, name)) => {
                    current_conn = Some(conn);
                    last_presence_check = Some(Instant::now());
                    *actual_midi_in.lock() = Some(name);
                    last_connect_error = None;
                }
                Err(err) => {
                    *actual_midi_in.lock() = None;
                    if last_connect_error.as_ref() != Some(&err) {
                        logger.warn(format!("Entree MIDI indisponible: {err}"));
                        last_connect_error = Some(err.clone());
                    }
                    if !cached_cfg.midi.hotplug {
                        wait_for_config_change_only = true;
                    }
                }
            }
        }
        thread::sleep(MIDI_WATCH_TICK);
    }
}

fn is_configured_input_present(
    probe_input: &mut Option<MidiInput>,
    preferred: Option<&String>,
) -> bool {
    if probe_input.is_none() {
        *probe_input = MidiInput::new("OSCMidi hotplug").ok();
    }
    let Some(input) = probe_input.as_ref() else {
        // Cannot inspect ports right now; avoid false disconnects on transient init errors.
        return true;
    };
    let ports = input.ports();
    let mut saw_port_error = false;
    let selected = select_named_port(&ports, preferred, |port| match input.port_name(port) {
        Ok(name) => Ok(name),
        Err(err) => {
            saw_port_error = true;
            Err(err)
        }
    });
    if selected.is_some() {
        return true;
    }
    if saw_port_error {
        // Recreate the persistent probe once if port enumeration reported an error.
        *probe_input = MidiInput::new("OSCMidi hotplug").ok();
        let Some(fresh_input) = probe_input.as_ref() else {
            return true;
        };
        let fresh_ports = fresh_input.ports();
        return select_input_port(fresh_input, &fresh_ports, preferred).is_some();
    }
    false
}

pub(super) fn open_input(
    config: &Config,
    midi_tx: Sender<MidiFrame>,
    logger: &FrontendLogger,
) -> Result<(MidiInputConnection<Sender<MidiFrame>>, String), String> {
    let mut input = MidiInput::new("OSCMidi").map_err(|e| e.to_string())?;
    input.ignore(Ignore::None);

    let ports = input.ports();
    let port = select_input_port(&input, &ports, config.midi.input_device.as_ref())
        .ok_or_else(|| "Aucune entree MIDI trouvee ou correspondante".to_string())?;

    let name = input
        .port_name(&port)
        .unwrap_or_else(|_| "MIDI IN".to_string());
    logger.info(format!("Entree MIDI connectee: {name}"));
    let source: Arc<str> = Arc::from(name.as_str());
    crate::midi::initialize_midi_buffers();
    let tx = midi_tx.clone();
    input
        .connect(
            &port,
            "osc-midi-in",
            move |_timestamp, message, _| {
                #[cfg(target_os = "windows")]
                {
                    thread_local! {
                        static MIDI_IN_TUNING: std::cell::RefCell<Option<crate::audio::windows_tuning::MmcssRegistration>> = const { std::cell::RefCell::new(None) };
                        static INITIALIZED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
                    }
                    INITIALIZED.with(|init| {
                        if !init.get() {
                            let reg = crate::audio::windows_tuning::prioritize_midi_thread();
                            MIDI_IN_TUNING.with(|slot| *slot.borrow_mut() = reg);
                            init.set(true);
                        }
                    });
                }
                let Some(frame) = MidiFrame::copy_realtime(message, Arc::clone(&source)) else {
                    super::pipeline::record_fanout_drop();
                    if crate::midi::is_critical_release_message(message) {
                        super::pipeline::request_critical_midi_reset();
                    }
                    return;
                };
                let _ = try_enqueue_midi_frame(&tx, frame);
            },
            midi_tx,
        )
        .map(|conn| (conn, name))
        .map_err(|e| e.to_string())
}

pub(super) fn open_output(
    config: &Config,
    logger: &FrontendLogger,
) -> (Option<MidiOutputConnection>, Option<String>) {
    if let Some(name) = config.midi.output_device.as_ref() {
        if name == VST_INTERNAL_OUTPUT || name == VST_INTERNAL_OUTPUT_LEGACY {
            return (None, Some(VST_INTERNAL_OUTPUT.to_string()));
        }
    } else {
        return (None, None);
    }
    let output = match MidiOutput::new("OSCMidi") {
        Ok(output) => output,
        Err(err) => {
            logger.warn(format!("Sortie MIDI indisponible: {err}"));
            return (None, None);
        }
    };
    let ports = output.ports();
    let Some(port) = select_output_port(&output, &ports, config.midi.output_device.as_ref()) else {
        if let Some(requested) = config.midi.output_device.as_ref() {
            logger.warn(format!("Sortie MIDI introuvable: {requested}"));
        }
        return (None, None);
    };

    let name = output
        .port_name(&port)
        .unwrap_or_else(|_| "MIDI OUT".to_string());
    logger.info(format!("Sortie MIDI connectee: {name}"));
    match output.connect(&port, "osc-midi-out") {
        Ok(conn) => (Some(conn), Some(name)),
        Err(err) => {
            logger.warn(format!("Sortie MIDI indisponible: {err}"));
            (None, None)
        }
    }
}

/// Resolve full names first; a legacy partial name must identify one port.
pub(crate) fn match_named_port_index<S: AsRef<str>>(
    labels: &[S],
    preferred: Option<&str>,
) -> Option<usize> {
    let name = preferred.filter(|name| !name.trim().is_empty())?;
    if let Some((index, _)) = labels
        .iter()
        .enumerate()
        .find(|(_, label)| label.as_ref() == name)
    {
        return Some(index);
    }
    let mut matches = labels
        .iter()
        .enumerate()
        .filter(|(_, label)| label.as_ref().contains(name));
    let (index, _) = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(index)
}

/// Resolve full names first; a legacy partial name must identify one port.
fn select_named_port<P: Clone>(
    ports: &[P],
    preferred: Option<&String>,
    mut port_name: impl FnMut(&P) -> Result<String, midir::PortInfoError>,
) -> Option<P> {
    let named: Vec<_> = ports
        .iter()
        .filter_map(|port| port_name(port).ok().map(|label| (port, label)))
        .collect();
    let labels: Vec<&str> = named.iter().map(|(_, label)| label.as_str()).collect();
    let index = match_named_port_index(&labels, preferred.map(String::as_str))?;
    Some((*named[index].0).clone())
}

fn select_input_port(
    input: &MidiInput,
    ports: &[MidiInputPort],
    preferred: Option<&String>,
) -> Option<MidiInputPort> {
    select_named_port(ports, preferred, |port| input.port_name(port))
}

fn select_output_port(
    output: &MidiOutput,
    ports: &[MidiOutputPort],
    preferred: Option<&String>,
) -> Option<MidiOutputPort> {
    select_named_port(ports, preferred, |port| output.port_name(port))
}

pub(super) fn initial_connected_input(config: &Config) -> Option<String> {
    config
        .midi
        .input_device
        .as_ref()
        .filter(|name| name.as_str() == RTP_VIRTUAL_INPUT)
        .cloned()
}

pub(super) fn initial_connected_output(config: &Config) -> Option<String> {
    config.midi.output_device.as_ref().and_then(|name| {
        if name == VST_INTERNAL_OUTPUT || name == VST_INTERNAL_OUTPUT_LEGACY {
            Some(VST_INTERNAL_OUTPUT.to_string())
        } else {
            None
        }
    })
}

pub(super) fn reset_midi_output(out: &mut MidiOutputConnection, logger: &FrontendLogger) {
    for ch in 0u8..16 {
        let _ = out.send(&[0xB0 | ch, 64, 0]);
        let _ = out.send(&[0xB0 | ch, 120, 0]);
        let _ = out.send(&[0xB0 | ch, 121, 0]);
        let _ = out.send(&[0xB0 | ch, 123, 0]);
        let _ = out.send(&[0xE0 | ch, 0x00, 0x40]);
    }
    logger.debug("MIDI OUT: sustain/all-sound/controllers/all-notes reset + pitch bend");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_names_never_select_a_port() {
        for name in ["", " ", "\t"] {
            assert!(
                select_named_port(&["Keyboard"], Some(&name.to_string()), |port| Ok(
                    (*port).into()
                ))
                .is_none()
            );
        }
    }

    #[test]
    fn selects_exact_port_before_earlier_partial_match() {
        let ports = ["Keyboard 2", "Keyboard"];
        let name = "Keyboard".to_string();
        assert_eq!(
            select_named_port(&ports, Some(&name), |port| Ok((*port).to_string())),
            Some("Keyboard")
        );
    }

    #[test]
    fn partial_port_names_require_a_unique_match() {
        let name = "Keyboard".to_string();
        assert_eq!(
            select_named_port(&["Keyboard 1", "Keyboard 2"], Some(&name), |port| Ok(
                (*port).to_string()
            )),
            None
        );
        assert_eq!(
            select_named_port(&["Keyboard 1", "Other"], Some(&name), |port| Ok(
                (*port).to_string()
            )),
            Some("Keyboard 1")
        );
    }

    #[test]
    fn initial_connected_input_detects_rtp_virtual_port() {
        let mut config = Config::default();
        config.midi.input_device = Some(RTP_VIRTUAL_INPUT.to_string());
        assert_eq!(
            initial_connected_input(&config),
            Some(RTP_VIRTUAL_INPUT.to_string())
        );
    }

    #[test]
    fn initial_connected_output_detects_internal_vst_port() {
        let mut config = Config::default();
        config.midi.output_device = Some(VST_INTERNAL_OUTPUT_LEGACY.to_string());
        assert_eq!(
            initial_connected_output(&config),
            Some(VST_INTERNAL_OUTPUT.to_string())
        );
    }

    #[test]
    fn midi_input_callback_uses_bounded_enqueue_path() {
        let source = include_str!("midi_io.rs");

        let required = ["try_enqueue_midi_frame", "(&tx, frame)"].concat();
        let forbidden = ["tx", ".send(frame)"].concat();
        assert!(source.contains(&required));
        assert!(!source.contains(&forbidden));
    }
}
