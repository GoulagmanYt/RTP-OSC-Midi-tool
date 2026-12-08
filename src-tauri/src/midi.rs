use serde::{Deserialize, Serialize};

pub const NOTE_MIN: u8 = 21;
pub const NOTE_MAX: u8 = 108;

/// Ownership at the prepared input boundary, used for peer-scoped recovery.
#[derive(Default)]
pub(crate) struct SourceMidiState {
    sources: std::collections::HashMap<std::sync::Arc<str>, SourceNotes>,
}

#[derive(Default)]
struct SourceNotes {
    notes: [u128; 16],
    hold_pedals: [[bool; 3]; 16],
}

const HOLD_PEDALS: [u8; 3] = [64, 66, 69];
const MAX_TRACKED_MIDI_SOURCES: usize = 256;

impl SourceNotes {
    fn is_empty(&self) -> bool {
        self.notes.iter().all(|notes| *notes == 0)
            && !self.hold_pedals.iter().flatten().any(|held| *held)
    }
}

impl SourceMidiState {
    pub(crate) fn observe(&mut self, frame: &MidiFrame) {
        let bytes = frame.data.as_slice();
        if bytes == [0xFF] {
            self.sources.clear();
            return;
        }
        if bytes.len() != 3
            || !(0x80..0xF0).contains(&bytes[0])
            || bytes[1..].iter().any(|b| *b > 127)
        {
            return;
        }
        let is_activation = match bytes[0] & 0xF0 {
            0x90 => bytes[2] > 0,
            0xB0 => matches!(bytes[1], 64 | 66 | 69) && bytes[2] >= 64,
            _ => false,
        };
        if !self.sources.contains_key(&frame.source)
            && (!is_activation || self.sources.len() >= MAX_TRACKED_MIDI_SOURCES)
        {
            return;
        }
        let state = self.sources.entry(frame.source.clone()).or_default();
        let channel = usize::from(bytes[0] & 15);
        match bytes[0] & 0xF0 {
            0x90 if bytes[2] > 0 => state.notes[channel] |= 1u128 << bytes[1],
            0x80 | 0x90 => state.notes[channel] &= !(1u128 << bytes[1]),
            0xB0 => match bytes[1] {
                64 | 66 | 69 => {
                    let pedal = HOLD_PEDALS.iter().position(|cc| *cc == bytes[1]).unwrap();
                    state.hold_pedals[channel][pedal] = bytes[2] >= 64;
                }
                120 | 123..=127 => state.notes[channel] = 0,
                121 => state.hold_pedals[channel].fill(false),
                _ => {}
            },
            _ => {}
        }
        if state.is_empty() {
            self.sources.remove(&frame.source);
        }
    }

    pub(crate) fn release_source(&mut self, source: &str) -> Vec<[u8; 3]> {
        let Some(removed) = self.sources.remove(source) else {
            return Vec::new();
        };
        let mut releases = Vec::new();
        for channel in 0..16 {
            let other_notes = self
                .sources
                .values()
                .fold(0, |notes, state| notes | state.notes[channel]);
            let mut exclusive = removed.notes[channel] & !other_notes;
            while exclusive != 0 {
                let note = exclusive.trailing_zeros() as u8;
                exclusive &= exclusive - 1;
                releases.push([0x80 | channel as u8, note, 0]);
            }
            for (pedal, controller) in HOLD_PEDALS.iter().enumerate() {
                if removed.hold_pedals[channel][pedal]
                    && !self
                        .sources
                        .values()
                        .any(|state| state.hold_pedals[channel][pedal])
                {
                    releases.push([0xB0 | channel as u8, *controller, 0]);
                }
            }
        }
        releases
    }
}

#[cfg(test)]
mod source_recovery_tests {
    use super::*;

    #[test]
    fn peer_reset_releases_each_hold_pedal_without_releasing_another_source() {
        for controller in [64, 66, 69] {
            let mut state = SourceMidiState::default();
            for source in ["RTP:A", "Keyboard"] {
                state.observe(
                    &MidiFrame::copy_realtime(
                        &[0xB2, controller, 127],
                        std::sync::Arc::from(source),
                    )
                    .unwrap(),
                );
            }
            assert!(state.release_source("RTP:A").is_empty());
            assert_eq!(state.release_source("Keyboard"), [[0xB2, controller, 0]]);
            assert!(state.release_source("Keyboard").is_empty());
        }
    }

    #[test]
    fn reset_controllers_forgets_every_hold_pedal_but_preserves_held_keys() {
        let mut state = SourceMidiState::default();
        for bytes in [
            [0x91, 60, 100],
            [0xB1, 64, 127],
            [0xB1, 66, 127],
            [0xB1, 69, 127],
            [0xB1, 121, 0],
        ] {
            state
                .observe(&MidiFrame::copy_realtime(&bytes, std::sync::Arc::from("RTP:A")).unwrap());
        }
        assert_eq!(state.release_source("RTP:A"), [[0x81, 60, 0]]);
    }

    #[test]
    fn all_sound_off_does_not_forget_latched_pedals() {
        let mut state = SourceMidiState::default();
        for bytes in [[0x90, 60, 100], [0xB0, 64, 127], [0xB0, 120, 0]] {
            state
                .observe(&MidiFrame::copy_realtime(&bytes, std::sync::Arc::from("RTP:A")).unwrap());
        }
        assert_eq!(state.release_source("RTP:A"), [[0xB0, 64, 0]]);
    }

    #[test]
    fn channel_modes_forget_released_keys_but_preserve_hold_pedals() {
        for controller in 123..=127 {
            let mut state = SourceMidiState::default();
            for bytes in [[0x91, 60, 100], [0xB1, 64, 127], [0xB1, controller, 0]] {
                state.observe(
                    &MidiFrame::copy_realtime(&bytes, std::sync::Arc::from("RTP:A")).unwrap(),
                );
            }
            assert_eq!(state.release_source("RTP:A"), [[0xB1, 64, 0]]);
        }
    }

    #[test]
    fn peer_reset_releases_only_exclusive_notes_and_preserves_shared_sustain() {
        let mut state = SourceMidiState::default();
        for (source, bytes) in [
            ("Keyboard", [0x90, 60, 100]),
            ("Keyboard", [0xB0, 64, 127]),
            ("RTP:A", [0x90, 60, 100]),
            ("RTP:A", [0x90, 62, 100]),
            ("RTP:A", [0xB0, 64, 127]),
            ("RTP:B", [0x90, 64, 100]),
        ] {
            state.observe(&MidiFrame::copy_realtime(&bytes, std::sync::Arc::from(source)).unwrap());
        }
        assert_eq!(state.release_source("RTP:A"), [[0x80, 62, 0]]);
        assert!(state.release_source("RTP:A").is_empty());
        assert_eq!(state.release_source("RTP:B"), [[0x80, 64, 0]]);
        assert_eq!(
            state.release_source("Keyboard"),
            [[0x80, 60, 0], [0xB0, 64, 0]]
        );
    }

    #[test]
    fn source_midi_state_purges_idle_sources_and_caps_tracked_entries() {
        let mut state = SourceMidiState::default();
        for idx in 0..(MAX_TRACKED_MIDI_SOURCES + 32) {
            let src: std::sync::Arc<str> = std::sync::Arc::from(format!("RTP:Peer{idx}"));
            state.observe(&MidiFrame::copy_realtime(&[0x90, 60, 100], src).unwrap());
        }
        assert_eq!(state.sources.len(), MAX_TRACKED_MIDI_SOURCES);
        let first: std::sync::Arc<str> = std::sync::Arc::from("RTP:Peer0");
        state.observe(&MidiFrame::copy_realtime(&[0x80, 60, 0], first).unwrap());
        assert_eq!(state.sources.len(), MAX_TRACKED_MIDI_SOURCES - 1);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MidiFrame {
    #[serde(default = "MidiFrame::current_generation")]
    pub generation: u64,
    #[serde(default)]
    pub ingress_qpc: u64,
    pub data: smallvec::SmallVec<[u8; 32]>,
    pub source: std::sync::Arc<str>,
}

type MidiBytes = smallvec::SmallVec<[u8; 32]>;
const MAX_BUFFERED_MIDI_BYTES: usize = 65_538;
const MIDI_BUFFER_COUNT: usize = 128;
struct MidiBufferPool {
    free_tx: crossbeam_channel::Sender<MidiBytes>,
    free_rx: crossbeam_channel::Receiver<MidiBytes>,
}
static MIDI_BUFFERS: std::sync::OnceLock<MidiBufferPool> = std::sync::OnceLock::new();

/// Call on the setup path before enabling MIDI callbacks or RTP reception.
pub(crate) fn initialize_midi_buffers() {
    MIDI_BUFFERS.get_or_init(|| {
        let (free_tx, free_rx) = crossbeam_channel::bounded(MIDI_BUFFER_COUNT);
        for _ in 0..MIDI_BUFFER_COUNT {
            free_tx
                .try_send(MidiBytes::with_capacity(MAX_BUFFERED_MIDI_BYTES))
                .unwrap();
        }
        MidiBufferPool { free_tx, free_rx }
    });
}

impl MidiFrame {
    #[doc(hidden)]
    pub fn current_generation() -> u64 {
        crate::bridge::pipeline::midi_reset_generation()
    }
    /// Bounded, fallible copy for processing paths. Ordinary messages stay inline.
    /// Large messages borrow reserved storage and fail explicitly on exhaustion.
    pub(crate) fn copy_realtime(bytes: &[u8], source: std::sync::Arc<str>) -> Option<Self> {
        let mut data = if bytes.len() <= 32 {
            MidiBytes::new()
        } else if bytes.len() <= MAX_BUFFERED_MIDI_BYTES {
            MIDI_BUFFERS.get()?.free_rx.try_recv().ok()?
        } else {
            return None;
        };
        data.extend_from_slice(bytes);
        Some(Self {
            generation: Self::current_generation(),
            data,
            source,
            ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
        })
    }

    pub(crate) fn clone_realtime(&self) -> Option<Self> {
        let mut copy = Self::copy_realtime(&self.data, self.source.clone())?;
        copy.ingress_qpc = self.ingress_qpc;
        copy.generation = self.generation;
        Some(copy)
    }

    pub(crate) fn sysex_realtime(payload: &[u8], source: std::sync::Arc<str>) -> Option<Self> {
        let len = payload.len().checked_add(2)?;
        let mut frame = Self::copy_realtime(payload, source)?;
        if len > 32 && !frame.data.spilled() {
            let mut reserved = MIDI_BUFFERS.get()?.free_rx.try_recv().ok()?;
            reserved.extend_from_slice(&frame.data);
            frame.data = reserved;
        }
        if len > MAX_BUFFERED_MIDI_BYTES {
            return None;
        }
        frame.data.insert(0, 0xF0);
        frame.data.push(0xF7);
        Some(frame)
    }
}

impl Drop for MidiFrame {
    fn drop(&mut self) {
        if self.data.spilled() && self.data.capacity() >= MAX_BUFFERED_MIDI_BYTES {
            if let Some(pool) = MIDI_BUFFERS.get() {
                let mut data = std::mem::take(&mut self.data);
                data.clear();
                let _ = pool.free_tx.try_send(data);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MidiKind {
    NoteOn,
    NoteOff,
}

#[derive(Debug, Clone)]
pub struct MidiNote {
    pub note: u8,
    pub channel: u8,
    /// Index de la note (pour le tri)
    pub index: Option<u8>,
    pub kind: MidiKind,
}

#[derive(Debug, Clone, Copy)]
pub struct MidiSustain {
    pub channel: u8,
    pub pressed: bool,
}

pub fn parse_note(data: &[u8]) -> Option<MidiNote> {
    if data.len() != 3 || data[1..].iter().any(|byte| *byte >= 0x80) {
        return None;
    }
    let status = data[0];
    let message_type = status & 0xF0;
    let channel = (status & 0x0F) + 1; // human readable
    let note = data[1];
    let velocity = if data.len() > 2 { data[2] } else { 0 };

    match message_type {
        0x90 => Some(MidiNote {
            note,
            channel,
            kind: if velocity == 0 {
                MidiKind::NoteOff
            } else {
                MidiKind::NoteOn
            },
            index: adjust_note(note),
        }),
        0x80 => Some(MidiNote {
            note,
            channel,
            kind: MidiKind::NoteOff,
            index: adjust_note(note),
        }),
        _ => None,
    }
}

/// Parse un message MIDI de sustain
pub fn parse_sustain(data: &[u8]) -> Option<MidiSustain> {
    if data.len() != 3 || data[1] >= 0x80 || data[2] >= 0x80 {
        return None;
    }
    let status = data[0];
    if (status & 0xF0) != 0xB0 || data[1] != 64 {
        return None;
    }
    let channel = (status & 0x0F) + 1; // human readable
    let pressed = data[2] >= 64;
    Some(MidiSustain { channel, pressed })
}

pub fn is_critical_release_message(data: &[u8]) -> bool {
    if data == [0xFF] {
        return true;
    }
    if data.len() != 3 || data[1] >= 0x80 || data[2] >= 0x80 {
        return false;
    }
    let status = data[0] & 0xF0;
    matches!(status, 0x80)
        || (status == 0x90 && data[2] == 0)
        || (status == 0xB0
            && ((matches!(data[1], 64 | 66 | 69) && data[2] < 64)
                || matches!(data[1], 120 | 121 | 123..=127)))
}

/// Validate complete driver/bridge messages before indexing or dispatching them.
pub fn normalize_message(data: &mut [u8]) -> bool {
    let Some(&status) = data.first() else {
        return false;
    };
    let len = match status {
        0x80..=0xBF | 0xE0..=0xEF | 0xF2 => 3,
        0xC0..=0xDF | 0xF1 | 0xF3 => 2,
        0xF6 | 0xF8 | 0xFA..=0xFC | 0xFE..=0xFF => 1,
        0xF0 => {
            return data.len() >= 2
                && data.last() == Some(&0xF7)
                && data[1..data.len() - 1].iter().all(|b| *b < 0x80)
        }
        _ => return false,
    };
    if data.len() != len || data[1..].iter().any(|byte| *byte >= 0x80) {
        return false;
    }
    if status & 0xF0 == 0x90 && data[2] == 0 {
        data[0] = 0x80 | (status & 0x0F);
    }
    true
}

/// Owned by the MIDI destination thread; no shared mutation or heap allocation.
#[derive(Default)]
pub(crate) struct ActiveNotes {
    notes: [u128; 16],
}

impl ActiveNotes {
    pub(crate) fn observe(&mut self, data: &[u8]) {
        if let Some(note) = parse_note(data) {
            let channel = usize::from(note.channel - 1);
            let mask = 1u128 << note.note;
            if note.kind == MidiKind::NoteOn {
                self.notes[channel] |= mask;
            } else {
                self.notes[channel] &= !mask;
            }
        } else if data == [0xFF] {
            self.notes.fill(0);
        } else if data.len() == 3 && data[0] & 0xF0 == 0xB0 && matches!(data[1], 120 | 123..=127) {
            self.notes[usize::from(data[0] & 0x0F)] = 0;
        }
    }

    pub(crate) fn release_all(&mut self, mut send: impl FnMut([u8; 3])) {
        for (channel, notes) in self.notes.iter_mut().enumerate() {
            while *notes != 0 {
                let note = notes.trailing_zeros() as u8;
                send([0x80 | channel as u8, note, 0]);
                *notes &= !(1u128 << note);
            }
        }
    }
}

pub fn adjust_note(note: u8) -> Option<u8> {
    if (NOTE_MIN..=NOTE_MAX).contains(&note) {
        Some(note - NOTE_MIN + 1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pooled_sysex_and_fanout_copies_do_not_allocate() {
        super::initialize_midi_buffers();
        let payload = [1u8; 65_536];
        let source: std::sync::Arc<str> = std::sync::Arc::from("allocation test");
        let allocations = crate::test_alloc::count_allocations(|| {
            for _ in 0..10_000 {
                let frame = super::MidiFrame::sysex_realtime(&payload, source.clone()).unwrap();
                let copy = frame.clone_realtime().unwrap();
                assert_eq!(copy.data.len(), 65_538);
            }
        });
        assert_eq!(allocations, 0);
    }

    #[test]
    fn realtime_sysex_buffers_cover_inline_boundary_and_recycle_large_storage() {
        super::initialize_midi_buffers();
        let source: std::sync::Arc<str> = std::sync::Arc::from("pool test");
        for payload_size in [0, 30, 31, 32, 33, 65_536] {
            let payload = vec![1; payload_size];
            for _ in 0..256 {
                let frame = super::MidiFrame::sysex_realtime(&payload, source.clone()).unwrap();
                assert_eq!(frame.data.len(), payload_size + 2);
                assert_eq!(frame.data.first(), Some(&0xF0));
                assert_eq!(frame.data.last(), Some(&0xF7));
                assert_eq!(&frame.data[1..frame.data.len() - 1], payload);
                let copy = frame.clone_realtime().unwrap();
                assert_eq!(copy.data, frame.data);
                if frame.data.spilled() {
                    assert_eq!(frame.data.capacity(), super::MAX_BUFFERED_MIDI_BYTES);
                }
            }
        }
        assert!(super::MidiFrame::sysex_realtime(&vec![1; 65_537], source).is_none());
    }

    use super::*;
    use crossbeam_channel::unbounded;
    use std::{thread, time::Instant};

    #[test]
    fn adjust_note_maps_correctly() {
        assert_eq!(adjust_note(21), Some(1));
        assert_eq!(adjust_note(60), Some(40));
        assert_eq!(adjust_note(108), Some(88));
        assert_eq!(adjust_note(20), None);
        assert_eq!(adjust_note(109), None);
    }

    #[test]
    fn parse_sustain_maps_threshold() {
        let on = parse_sustain(&[0xB0, 64, 127]).expect("sustain on");
        assert_eq!(on.channel, 1);
        assert!(on.pressed);

        let off = parse_sustain(&[0xB3, 64, 63]).expect("sustain off");
        assert_eq!(off.channel, 4);
        assert!(!off.pressed);
    }

    #[test]
    fn parse_sustain_ignores_non_sustain_messages() {
        assert!(parse_sustain(&[0x90, 60, 100]).is_none());
        assert!(parse_sustain(&[0xB0, 1, 127]).is_none());
        assert!(parse_sustain(&[0xB0, 64]).is_none());
    }

    #[test]
    fn stress_midi_pipeline_no_loss() {
        const TOTAL: usize = 400_000;
        let (tx, rx) = unbounded::<MidiFrame>();

        let producer = thread::spawn(move || {
            for i in 0..TOTAL {
                let note = NOTE_MIN + (i % usize::from(NOTE_MAX - NOTE_MIN + 1)) as u8;
                let status = if i % 2 == 0 { 0x90 } else { 0x80 };
                let velocity = if status == 0x90 { 100 } else { 0 };
                tx.send(MidiFrame {
                    generation: MidiFrame::current_generation(),
                    ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
                    data: smallvec::SmallVec::from_slice(&[status, note, velocity]),
                    source: std::sync::Arc::from("stress"),
                })
                .expect("producer send");
            }
        });

        let start = Instant::now();
        let mut received = 0usize;
        while received < TOTAL {
            let frame = rx.recv().expect("consumer recv");
            let parsed = parse_note(frame.data.as_slice());
            assert!(parsed.is_some(), "frame not parsed at index {received}");
            received += 1;
        }
        let elapsed = start.elapsed();
        producer.join().expect("producer join");

        assert_eq!(received, TOTAL, "MIDI stress lost messages");
        eprintln!(
            "MIDI stress: {received} messages in {:?} ({:.0} msg/s)",
            elapsed,
            received as f64 / elapsed.as_secs_f64()
        );
    }
}
