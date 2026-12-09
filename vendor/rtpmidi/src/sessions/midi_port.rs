use super::rtp_midi_session::{InvitationStage, RtpMidiSession, current_timestamp};
use super::rtp_port::RtpPort;
use crate::packets::control_packets::clock_sync_packet::ClockSyncPacket;
use crate::packets::control_packets::control_packet::ControlPacket;
use crate::packets::control_packets::session_initiation_packet::SessionInitiationPacketBody;
use crate::packets::midi_packets::midi_event::MidiEvent;
use crate::packets::midi_packets::midi_packet::MidiPacket;
use crate::packets::midi_packets::rtp_midi_message::RtpMidiMessage;
use crate::packets::packet::RtpMidiPacket;
use crate::participant::Participant;
use crate::sessions::events::event_handling::EventListeners;
use crate::sessions::rtp_midi_session::current_timestamp_u32;
use arc_swap::ArcSwap;
use bytes::BytesMut;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::iter;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tracing::{Level, event, instrument};
use zerocopy::network_endian::{U16, U32, U64};

pub const MAX_MIDI_PACKET_SIZE: usize = 32768;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SequenceDisposition {
    InOrder,
    Gap(u16),
    DuplicateOrOutOfOrder,
}

fn classify_sequence(expected: u16, received: u16) -> SequenceDisposition {
    let distance = received.wrapping_sub(expected);
    match distance {
        0 => SequenceDisposition::InOrder,
        1..=0x7fff => SequenceDisposition::Gap(distance),
        _ => SequenceDisposition::DuplicateOrOutOfOrder,
    }
}

impl RtpPort for MidiPort {
    fn session_name(&self) -> &CStr {
        &self.name
    }

    fn ssrc(&self) -> U32 {
        self.ssrc
    }

    fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    fn participant_addr(participant: &Participant) -> SocketAddr {
        participant.midi_port_addr()
    }
}

pub(super) struct MidiPort {
    name: CString,
    ssrc: U32,
    start_time: Instant,
    send_state: Mutex<SendState>,
    socket: Arc<UdpSocket>,
    rejected_packets: AtomicU64,
    recv_errors: AtomicU64,
    pending_clock_syncs: Mutex<HashMap<(U32, u8), (Instant, u64)>>,
    control_tx: std::sync::mpsc::SyncSender<ControlDatagram>,
    control_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<ControlDatagram>>>,
    control_ready: tokio::sync::Notify,
}

pub(super) struct ControlDatagram {
    bytes: [u8; super::control_port::MAX_CONTROL_PACKET_SIZE],
    len: usize,
    source: SocketAddr,
}

struct SendState {
    sequence: u16,
    packet: BytesMut,
}

impl MidiPort {
    pub async fn bind(port: u16, name: CString, ssrc: U32) -> std::io::Result<Self> {
        let raw = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port))?;
        raw.set_nonblocking(true)?;
        super::rtp_port::disable_udp_connreset(&raw);
        let options = socket2::SockRef::from(&raw);
        options.set_recv_buffer_size(1024 * 1024)?;
        let effective = options.recv_buffer_size()?;
        crate::diagnostics::MIDI_RECEIVE_BUFFER
            .store(effective, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            receive_buffer_bytes = effective,
            "RTP UDP receive buffer configured"
        );
        let socket = Arc::new(UdpSocket::from_std(raw)?);

        let (control_tx, control_rx) = std::sync::mpsc::sync_channel(64);
        Ok(MidiPort {
            ssrc,
            start_time: Instant::now(),
            name,
            send_state: Mutex::new(SendState {
                sequence: 0,
                packet: BytesMut::with_capacity(MidiPacket::MAX_ENCODED_SIZE),
            }),
            socket,
            rejected_packets: AtomicU64::new(0),
            recv_errors: AtomicU64::new(0),
            pending_clock_syncs: Mutex::new(HashMap::new()),
            control_tx,
            control_rx: std::sync::Mutex::new(Some(control_rx)),
            control_ready: tokio::sync::Notify::new(),
        })
    }

    fn sampled_rejection_count(&self) -> Option<u64> {
        let count = self
            .rejected_packets
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        count.is_power_of_two().then_some(count)
    }

    pub async fn start(
        &self,
        ctx: &RtpMidiSession,
        listeners: Arc<ArcSwap<EventListeners>>,
        buf: &mut [u8],
        receive_states: &mut super::receive_state::ReceiveStates,
    ) {
        let recv = self.socket.recv_from(buf).await;
        if recv.is_err() {
            crate::diagnostics::SOCKET_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Windows can reject an oversized UDP datagram without returning
            // its source. A lost final release must still trigger recovery.
            listeners.load().notify_stream_fault(0);
            let errors = self.recv_errors.fetch_add(1, Ordering::Relaxed) + 1;
            event!(
                Level::ERROR,
                recv_errors = errors,
                "Failed to receive data on MIDI port: {recv:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis((errors * 2).min(50))).await;
            return;
        }
        self.recv_errors.store(0, Ordering::Relaxed);

        let (amt, src) = recv.unwrap();
        let arrived = Instant::now();
        if amt > MAX_MIDI_PACKET_SIZE {
            crate::diagnostics::INVALID_DATAGRAMS
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(rejected_packets) = self.sampled_rejection_count() {
                event!(
                    Level::WARN,
                    rejected_packets,
                    "Dropping oversized RTP MIDI datagram ({} bytes)",
                    amt
                );
            }
            let peers = ctx.participants.snapshot();
            if let Some(peer) = peers.iter().find(|peer| peer.midi_port_addr() == src) {
                let (state, _) = receive_states.parts(
                    peer,
                    &peers,
                    ctx.recovery_generation.load(Ordering::Acquire),
                );
                state.sysex.clear();
                state.active_notes.fill(0);
                state.channels = Default::default();
                listeners.load().notify_stream_fault(peer.ssrc().get());
            }
            return;
        }

        let packet = RtpMidiPacket::parse(&buf[..amt]);
        if packet.is_err() {
            crate::diagnostics::INVALID_DATAGRAMS
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(rejected_packets) = self.sampled_rejection_count() {
                event!(
                    Level::ERROR,
                    rejected_packets,
                    "Failed to parse RTP MIDI packet: {packet:?}"
                );
            }
            let peers = ctx.participants.snapshot();
            if let Some(peer) = peers.iter().find(|peer| peer.midi_port_addr() == src) {
                let (state, _) = receive_states.parts(
                    peer,
                    &peers,
                    ctx.recovery_generation.load(Ordering::Acquire),
                );
                state.sysex.clear();
                state.active_notes.fill(0);
                state.channels = Default::default();
                listeners.load().notify_stream_fault(peer.ssrc().get());
            }
            return;
        }

        let packet = packet.unwrap();
        match packet {
            RtpMidiPacket::Control(_) => {
                if amt <= super::control_port::MAX_CONTROL_PACKET_SIZE {
                    let mut datagram = ControlDatagram {
                        bytes: [0; super::control_port::MAX_CONTROL_PACKET_SIZE],
                        len: amt,
                        source: src,
                    };
                    datagram.bytes[..amt].copy_from_slice(&buf[..amt]);
                    if self.control_tx.try_send(datagram).is_ok() {
                        self.control_ready.notify_one();
                    } else if let Some(rejected_packets) = self.sampled_rejection_count() {
                        event!(
                            Level::WARN,
                            rejected_packets,
                            "MIDI-port control queue full"
                        );
                    }
                }
            }
            RtpMidiPacket::Midi(midi_packet) => {
                let ssrc = midi_packet.ssrc().get();
                if ssrc == 0 {
                    return;
                }
                let peers = ctx.participants.snapshot();
                let Some(peer) = peers
                    .iter()
                    .find(|peer| peer.ssrc() == midi_packet.ssrc())
                    .filter(|p| p.midi_port_addr() == src)
                else {
                    return;
                };
                let (state, repair_workspace) = receive_states.parts(
                    peer,
                    &peers,
                    ctx.recovery_generation.load(Ordering::Acquire),
                );
                let packet_deadline = peer
                    .deadline(u32::from(midi_packet.timestamp()))
                    .unwrap_or(arrived);
                let received = midi_packet.sequence_number().get();
                let mut loss = if let Some(expected) = state.expected_sequence {
                    match classify_sequence(expected, received) {
                        SequenceDisposition::InOrder => None,
                        SequenceDisposition::Gap(distance) => {
                            Some(crate::sessions::events::event_handling::PacketLoss {
                                ssrc,
                                expected_sequence: expected,
                                received_sequence: received,
                                lost_packets: distance,
                                recovered: false,
                            })
                        }
                        SequenceDisposition::DuplicateOrOutOfOrder => {
                            if let Some(rejected_packets) = self.sampled_rejection_count() {
                                event!(
                                    Level::WARN,
                                    rejected_packets,
                                    ssrc,
                                    expected,
                                    received,
                                    "Discarded duplicate or out-of-order MIDI packet"
                                );
                            }
                            return;
                        }
                    }
                } else {
                    None
                };
                let initial_journal =
                    state.expected_sequence.is_none() && midi_packet.journal_bytes().is_some();
                let repairs = if loss.is_some() || initial_journal {
                    (|| {
                        let journal =
                            crate::packets::midi_packets::recovery_journal::Journal::parse(
                                midi_packet.journal_bytes()?,
                            )
                            .ok()?;
                        let expected = loss.as_ref().map(|loss| loss.expected_sequence);
                        repair_workspace.rebuild(
                            journal,
                            expected,
                            &mut state.active_notes,
                            &mut state.channels,
                            state.sysex.prefix(arrived),
                        )?;
                        Some(())
                    })()
                } else {
                    None
                };
                let repairs = repairs.map(|()| &*repair_workspace);
                if let Some(loss) = loss.as_mut() {
                    loss.recovered = repairs.is_some();
                }
                let initial_recovery_failed = initial_journal && repairs.is_none();
                if loss.is_some() {
                    state.sysex.clear();
                    if repairs.is_none() {
                        state.active_notes.fill(0);
                        state.channels = Default::default();
                    }
                }
                state.expected_sequence = Some(received.wrapping_add(1));

                // Snapshot sequence state before invoking user callbacks. One
                // listener guard covers the whole packet, not each MIDI command.
                let listeners = listeners.load();
                if initial_recovery_failed {
                    listeners.notify_stream_fault(ssrc);
                }
                if let Some(loss) = loss {
                    listeners.notify_packet_loss(loss);
                }
                if let Some(repairs) = repairs {
                    if let Some(payload) = repairs.pending_sysex()
                        && state.sysex.segment(0xF0, payload, 0xF0, arrived).is_err()
                    {
                        state.active_notes.fill(0);
                        state.channels = Default::default();
                        listeners.notify_stream_fault(ssrc);
                    }
                    for event in repairs.events() {
                        match event {
                            super::note_recovery::RepairEvent::Midi(message) => listeners
                                .notify_midi_message(
                                    message,
                                    midi_packet.timestamp().get(),
                                    ssrc,
                                    packet_deadline,
                                    arrived,
                                ),
                            super::note_recovery::RepairEvent::SysEx(payload) => listeners
                                .notify_sysex_packet(
                                    payload,
                                    midi_packet.timestamp().get(),
                                    ssrc,
                                    packet_deadline,
                                    arrived,
                                ),
                        }
                    }
                }
                let packet_timestamp = midi_packet.timestamp().get();
                let mut cumulative_delta: u64 = 0;
                for (command_index, command) in midi_packet.commands().enumerate() {
                    if command_index > 0 && command_index % 256 == 0 {
                        tokio::task::yield_now().await;
                    }
                    cumulative_delta =
                        cumulative_delta.saturating_add(u64::from(command.delta_time()));
                    let timestamp = packet_timestamp
                        .wrapping_add((cumulative_delta & u64::from(u32::MAX)) as u32);
                    let deadline = packet_deadline
                        + std::time::Duration::from_micros(cumulative_delta.saturating_mul(100));
                    match command.command() {
                        RtpMidiMessage::MidiMessage(message) => {
                            super::note_recovery::observe_received(
                                &mut state.active_notes,
                                &mut state.channels,
                                *message,
                            );
                            if command.command().status() < 0xF8
                                || matches!(message, midi_types::MidiMessage::Reset)
                            {
                                state.sysex.clear();
                            }
                            listeners
                                .notify_midi_message(*message, timestamp, ssrc, deadline, arrived);
                        }
                        RtpMidiMessage::SysExSegment { head, data, tail } => {
                            if *head == 0xF0 {
                                state.channels.1.sysex_count = state
                                    .channels
                                    .1
                                    .sysex_count
                                    .map(|count| count.wrapping_add(1));
                            }
                            match state.sysex.segment(*head, data, *tail, arrived) {
                                Ok(Some(payload)) => {
                                    if state.channels.observe_sysex(payload) {
                                        state.active_notes.fill(0);
                                    }
                                    listeners.notify_sysex_packet(
                                        payload, timestamp, ssrc, deadline, arrived,
                                    );
                                }
                                Ok(None) => {}
                                Err(()) => {
                                    state.active_notes.fill(0);
                                    state.channels = Default::default();
                                    listeners.notify_stream_fault(ssrc);
                                }
                            }
                        }
                        RtpMidiMessage::SysEx(sysex) => {
                            state.channels.1.sysex_count = state
                                .channels
                                .1
                                .sysex_count
                                .map(|count| count.wrapping_add(1));
                            state.sysex.clear();
                            if state.channels.observe_sysex(sysex) {
                                state.active_notes.fill(0);
                            }
                            listeners
                                .notify_sysex_packet(sysex, timestamp, ssrc, deadline, arrived);
                        }
                    }
                }
                drop(listeners);
            }
        }
    }

    pub(super) fn take_control_receiver(&self) -> std::sync::mpsc::Receiver<ControlDatagram> {
        self.control_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("one control consumer")
    }

    pub(super) async fn run_control(
        &self,
        ctx: &RtpMidiSession,
        receiver: std::sync::mpsc::Receiver<ControlDatagram>,
        listeners: Arc<ArcSwap<EventListeners>>,
    ) {
        loop {
            let ready = self.control_ready.notified();
            let datagram = match receiver.try_recv() {
                Ok(datagram) => datagram,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ready.await;
                    continue;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            };
            let src = datagram.source;
            let Ok(RtpMidiPacket::Control(control_packet)) =
                RtpMidiPacket::parse(&datagram.bytes[..datagram.len])
            else {
                continue;
            };
            match control_packet {
                ControlPacket::Invitation { body, name } => {
                    if body.sender_ssrc == U32::ZERO {
                        continue;
                    }
                    event!(
                        Level::INFO,
                        name = name.to_str().unwrap_or("Unknown"),
                        "Received session invitation"
                    );
                    self.handle_invitation(body, name, src, ctx).await;
                }
                ControlPacket::Acceptance { body, name } => {
                    if body.sender_ssrc == U32::ZERO {
                        continue;
                    }
                    event!(
                        Level::INFO,
                        name = name.to_str().unwrap_or("Unknown"),
                        "Received session acceptance"
                    );
                    if let Ok(participant) = self.handle_acceptance(body, src, ctx).await {
                        event!(
                            Level::INFO,
                            "Accepted MIDI port invitation from {participant}"
                        );
                        listeners.load().notify_participant_joined(&participant);
                    }
                }
                ControlPacket::ClockSync(clock_sync_packet) => {
                    event!(Level::DEBUG, "Received clock sync from {}", src);
                    self.handle_clock_sync(clock_sync_packet, src, ctx).await;
                }
                ControlPacket::Rejection(body) => {
                    if body.sender_ssrc == U32::ZERO {
                        continue;
                    }
                    let mut pending = ctx.pending_invitations.lock().await;
                    let matches = pending.get(&body.initiator_token).is_some_and(|inv| {
                        inv.stage == InvitationStage::Midi
                            && inv.ssrc != U32::ZERO
                            && inv.ssrc == body.sender_ssrc
                            && inv.addr == src
                            && inv.created.elapsed() < std::time::Duration::from_secs(30)
                    });
                    if matches {
                        pending.remove(&body.initiator_token);
                    }
                }
                ControlPacket::Termination(body) => {
                    if body.sender_ssrc == U32::ZERO {
                        continue;
                    }
                    event!(Level::INFO, "Received session termination from {}", src);
                    ctx.handle_termination(body.sender_ssrc, body.initiator_token, src, true)
                        .await;
                }
            }
        }
    }

    #[instrument(skip_all, fields(sender = %sender_name.to_str().unwrap_or("Unknown"), token = %body.initiator_token, src = %src))]
    async fn handle_invitation(
        &self,
        body: &SessionInitiationPacketBody,
        sender_name: &CStr,
        src: SocketAddr,
        ctx: &RtpMidiSession,
    ) {
        let Some(ctrl_port) = src.port().checked_sub(1) else {
            return;
        };
        let ctrl_addr = SocketAddr::new(src.ip(), ctrl_port);
        let existing = ctx
            .participants
            .lock()
            .await
            .get(&body.sender_ssrc)
            .cloned();
        if let Some(peer) = existing {
            if peer.addr() == ctrl_addr && peer.initiator_token() == Some(body.initiator_token) {
                self.send_invitation_acceptance(body.initiator_token, src)
                    .await;
                return;
            }
            // A fresh two-port handshake from the same endpoint may replace
            // a peer that restarted without BY. A colliding SSRC elsewhere may not.
            if peer.addr() != ctrl_addr {
                return;
            }
        }
        let key = (ctrl_addr, body.initiator_token);
        let mut pending = ctx.incoming_invitations.lock().await;
        let valid = pending.get(&key).is_some_and(|inv| {
            inv.ssrc == body.sender_ssrc
                && inv.created.elapsed() < std::time::Duration::from_secs(30)
        });
        if !valid {
            return;
        }
        pending.remove(&key);
        drop(pending);
        let participant = Participant::new(
            ctrl_addr,
            false,
            Some(body.initiator_token),
            sender_name,
            body.sender_ssrc,
        );
        if ctx.register_participant(&participant).await.is_err() {
            return;
        }
        self.send_invitation_acceptance(body.initiator_token, src)
            .await;
        ctx.notify_joined(&participant).await;
    }

    #[instrument(skip_all, fields(token = %ack_body.initiator_token))]
    async fn handle_acceptance(
        &self,
        ack_body: &SessionInitiationPacketBody,
        src: SocketAddr,
        ctx: &RtpMidiSession,
    ) -> Result<Participant, &str> {
        if ack_body.sender_ssrc == U32::ZERO {
            return Err("Invalid zero SSRC");
        }
        let mut locked_pending_invitations = ctx.pending_invitations.lock().await;

        let inv = locked_pending_invitations
            .get(&ack_body.initiator_token)
            .cloned();
        if inv.is_none() {
            event!(
                Level::WARN,
                ssrc = ack_body.sender_ssrc.get(),
                "Received Acceptance but no pending invitation found for this SSRC."
            );
            return Err("No pending invitation found");
        }

        let inv = inv.unwrap();
        if inv.stage != InvitationStage::Midi
            || inv.ssrc == U32::ZERO
            || inv.token != ack_body.initiator_token
            || inv.addr != src
            || inv.ssrc != ack_body.sender_ssrc
            || inv.created.elapsed() >= std::time::Duration::from_secs(30)
        {
            event!(
                Level::WARN,
                expected = inv.token.get(),
                "Received Acceptance with mismatched token",
            );
            return Err("Token mismatch in acceptance");
        }

        locked_pending_invitations.remove(&ack_body.initiator_token);
        drop(locked_pending_invitations);
        event!(
            Level::DEBUG,
            "Matched Acceptance for MIDI port invitation. Sending Clock Sync."
        );
        let ctrl_addr = SocketAddr::new(
            inv.addr.ip(),
            inv.addr.port().checked_sub(1).ok_or("Invalid MIDI port")?,
        );
        let participant = Participant::new(
            ctrl_addr,
            true,
            Some(inv.token),
            &inv.name,
            ack_body.sender_ssrc,
        );
        ctx.register_participant(&participant).await?;
        let timestamps = [U64::new(0); 3];
        self.send_clock_sync(std::iter::once(&participant), timestamps, 0)
            .await;
        Ok(participant)
    }

    #[instrument(skip_all, fields(count = count))]
    pub(super) async fn send_clock_sync<'a, I>(
        &self,
        participants: I,
        mut timestamps: [U64; 3],
        count: u8,
    ) where
        I: IntoIterator<Item = &'a Participant>,
    {
        if count > 2 {
            event!(Level::ERROR, "Invalid count for clock sync");
            return;
        }
        timestamps[count as usize] = current_timestamp(self.start_time);

        let participants: Vec<&Participant> = participants.into_iter().collect();
        if count < 2 {
            let now = Instant::now();
            let sent_tick = timestamps[count as usize].get();
            let expected_reply_count = count + 1;
            let mut pending = self.pending_clock_syncs.lock().await;
            if pending.len() >= 512 {
                pending.retain(|_, (created, _)| {
                    created.elapsed() <= std::time::Duration::from_secs(10)
                });
            }
            for participant in &participants {
                pending.insert((participant.ssrc(), expected_reply_count), (now, sent_tick));
            }
        }

        let packet = ControlPacket::new_clock_sync_as_bytes(count, timestamps, self.ssrc);
        for participant in participants {
            if let Err(e) = self
                .socket
                .send_to(&packet, participant.midi_port_addr())
                .await
            {
                event!(
                    Level::WARN,
                    name = participant.name().to_str().unwrap_or("Unknown"),
                    addr = %participant.midi_port_addr(),
                    "Failed to send clock sync: {e}"
                );
            } else {
                event!(
                    Level::DEBUG,
                    name = participant.name().to_str().unwrap_or("Unknown"),
                    "Sent clock sync"
                );
            }
        }
    }

    #[instrument(skip_all, fields(count = packet.count, ssrc = packet.sender_ssrc.get(), src_name))]
    async fn handle_clock_sync(
        &self,
        packet: &ClockSyncPacket,
        src: SocketAddr,
        ctx: &RtpMidiSession,
    ) {
        {
            let part_lock = ctx.participants.lock().await;
            let Some(participant) = part_lock.get(&packet.sender_ssrc) else {
                event!(
                    Level::WARN,
                    "Received clock sync but no matching participant found"
                );
                return;
            };
            tracing::Span::current()
                .record("src_name", participant.name().to_str().unwrap_or("Unknown"));
            if participant.midi_port_addr() != src || packet.count > 2 {
                return;
            }
        }
        let now = Instant::now();
        // Use one coherent clock sample. A second Instant::now() after a CPU
        // preemption would corrupt the reconstructed phase by that whole gap.
        let local_ticks =
            (now.duration_since(self.start_time).as_micros() / 100).min(u64::MAX as u128) as u64;
        let [t0, t1, t2] = packet.timestamps.map(|value| value.get());
        if matches!(packet.count, 1 | 2) {
            let echoed = if packet.count == 1 { t0 } else { t1 };
            let entry = self
                .pending_clock_syncs
                .lock()
                .await
                .remove(&(packet.sender_ssrc, packet.count));
            let valid = entry.is_some_and(|(sent_at, expected_tick)| {
                sent_at.elapsed() <= std::time::Duration::from_secs(10) && echoed == expected_tick
            });
            if !valid {
                return;
            }
        }
        let sync_update = match packet.count {
            1 if local_ticks >= t0 && local_ticks - t0 <= 100_000 => {
                let midpoint = now - std::time::Duration::from_micros((local_ticks - t0) * 50);
                Some((
                    t1,
                    midpoint,
                    std::time::Duration::from_micros((local_ticks - t0) * 100),
                ))
            }
            2 if t2 >= t0
                && t2 - t0 <= 100_000
                && local_ticks >= t1
                && local_ticks - t1 <= 100_000 =>
            {
                let local = now - std::time::Duration::from_micros((local_ticks - t1) * 100);
                Some((
                    t0 + (t2 - t0) / 2,
                    local,
                    std::time::Duration::from_micros((t2 - t0) * 100),
                ))
            }
            0 => None,
            _ => return,
        };
        let mut part_lock = ctx.participants.lock().await;
        if part_lock
            .get(&packet.sender_ssrc)
            .is_none_or(|participant| participant.midi_port_addr() != src)
        {
            return;
        }
        let participant = part_lock
            .get_mut(&packet.sender_ssrc)
            .expect("participant verified under lock");
        if let Some((remote_tick, local_time, rtt)) = sync_update {
            participant.synchronize(remote_tick, local_time, rtt);
        }
        participant.received_clock_sync();
        event!(Level::DEBUG, "Updated clock sync for existing participant");
        let participant = participant.clone();
        drop(part_lock);

        match packet.count {
            0 | 1 => {
                self.send_clock_sync(
                    iter::once(&participant),
                    packet.timestamps,
                    packet.count + 1,
                )
                .await;
            }
            2 => {
                let latency_estimate = packet.timestamps[2]
                    .get()
                    .saturating_sub(packet.timestamps[0].get())
                    as f64
                    / 10.0;
                event!(
                    Level::INFO,
                    latency_estimate = std::format!("{latency_estimate}ms"),
                    "Clock sync finalized"
                );
            }
            _ => {
                event!(Level::ERROR, "Unexpected clock sync count");
            }
        }
    }

    pub async fn send_midi_batch<'a>(
        &self,
        ctx: &RtpMidiSession,
        commands: &'a [MidiEvent<'a>],
    ) -> std::io::Result<()> {
        let snapshot = ctx.participants.snapshot();
        let mut destinations = [None; 128];
        for (slot, participant) in destinations.iter_mut().zip(snapshot.iter()) {
            *slot = Some(participant.midi_port_addr());
        }
        drop(snapshot);
        let mut state = self.send_state.lock().await;
        let sequence = state.sequence;
        MidiPacket::write_into(
            &mut state.packet,
            U16::new(sequence),
            current_timestamp_u32(self.start_time),
            self.ssrc,
            commands,
            false,
        )?;
        state.sequence = sequence.wrapping_add(1);
        let mut first_error = None;
        let mut succeeded = 0usize;
        for destination in destinations.into_iter().flatten() {
            match self.socket.send_to(&state.packet, destination).await {
                Ok(_) => succeeded += 1,
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        if succeeded == 0 {
            if let Some(err) = first_error {
                return Err(err);
            }
        } else if let Some(err) = first_error {
            event!(
                Level::WARN,
                "RTP-MIDI send failed for at least one peer while {} succeeded: {err}",
                succeeded
            );
        }
        Ok(())
    }

    pub async fn send_midi<'a>(
        &self,
        ctx: &RtpMidiSession,
        command: &'a RtpMidiMessage<'a>,
    ) -> std::io::Result<()> {
        let batch: [MidiEvent; 1] = [MidiEvent::new(None, command.to_owned())];
        self.send_midi_batch(ctx, &batch).await
    }

    #[instrument(skip_all, fields(addr = %addr))]
    pub(super) async fn send_invitation(&self, invitation: &[u8], addr: SocketAddr) {
        event!(Level::DEBUG, "Sending session invitation");
        let result = self.socket.send_to(invitation, addr).await;
        if let Err(e) = result {
            event!(Level::WARN, "Failed to send session invitation: {e}");
        } else {
            event!(Level::INFO, "Sent session invitation");
        }
    }
}

#[cfg(test)]
mod sequence_tests {
    use super::*;

    #[tokio::test]
    async fn outgoing_acceptance_replaces_the_old_endpoint_without_a_duplicate_destination() {
        let ctx = RtpMidiSession::start(
            0,
            "Outgoing reconnect",
            7,
            super::super::invite_responder::InviteResponder::Accept,
        )
        .await
        .unwrap();
        let original = Participant::new(
            "127.0.0.1:5004".parse().unwrap(),
            true,
            Some(U32::new(9)),
            c"Old peer",
            U32::new(42),
        );
        ctx.participants
            .lock()
            .await
            .insert(original.ssrc(), original);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        ctx.add_listener(
            super::super::events::event_handling::ParticipantLeftEvent,
            move |p| {
                tx.try_send(p.ssrc().get()).unwrap();
            },
        )
        .await;
        let source = "127.0.0.1:5005".parse().unwrap();
        ctx.pending_invitations.lock().await.insert(
            U32::new(10),
            super::super::rtp_midi_session::PendingInvitation {
                addr: source,
                token: U32::new(10),
                name: c"New peer".to_owned(),
                created: Instant::now(),
                ssrc: U32::new(43),
                stage: InvitationStage::Midi,
            },
        );
        let body = SessionInitiationPacketBody::new(U32::new(10), U32::new(43));
        ctx.midi_port
            .handle_acceptance(&body, source, &ctx)
            .await
            .unwrap();
        let peers = ctx.participants().await;
        assert_eq!(
            peers.len(),
            1,
            "one endpoint must have one outgoing destination"
        );
        assert_eq!(peers[0].ssrc().get(), 43);
        assert_eq!(
            rx.try_recv().unwrap(),
            42,
            "old router source must be released"
        );
        ctx.stop_gracefully().await;
    }

    #[tokio::test]
    async fn outgoing_acceptance_cannot_overwrite_another_endpoints_ssrc() {
        let ctx = RtpMidiSession::start(
            0,
            "SSRC collision",
            7,
            super::super::invite_responder::InviteResponder::Accept,
        )
        .await
        .unwrap();
        let original = Participant::new(
            "127.0.0.1:5004".parse().unwrap(),
            true,
            Some(U32::new(9)),
            c"Original",
            U32::new(42),
        );
        ctx.participants
            .lock()
            .await
            .insert(original.ssrc(), original.clone());
        let source = "127.0.0.1:5011".parse().unwrap();
        ctx.pending_invitations.lock().await.insert(
            U32::new(10),
            super::super::rtp_midi_session::PendingInvitation {
                addr: source,
                token: U32::new(10),
                name: c"Collision".to_owned(),
                created: Instant::now(),
                ssrc: U32::new(42),
                stage: InvitationStage::Midi,
            },
        );
        let body = SessionInitiationPacketBody::new(U32::new(10), U32::new(42));
        assert!(
            ctx.midi_port
                .handle_acceptance(&body, source, &ctx)
                .await
                .is_err(),
            "SSRC collision must not silently redirect an active stream"
        );
        assert_eq!(ctx.participants().await, [original]);
        ctx.stop_gracefully().await;
    }

    #[tokio::test]
    async fn stage_one_zero_ssrc_acceptance_on_midi_port_is_rejected() {
        let ctx = RtpMidiSession::start(
            0,
            "Stage1 MIDI guard",
            7,
            super::super::invite_responder::InviteResponder::Accept,
        )
        .await
        .unwrap();
        let target: SocketAddr = "127.0.0.1:5004".parse().unwrap();
        ctx.invite_participant(target).await;
        let token = {
            let pending = ctx.pending_invitations.lock().await;
            let (&token, inv) = pending.iter().next().expect("stage-1 invitation pending");
            assert_eq!(inv.stage, InvitationStage::Control);
            assert_eq!(inv.ssrc, U32::ZERO);
            token
        };

        let zero_ok = SessionInitiationPacketBody::new(token, U32::ZERO);
        assert!(
            ctx.midi_port
                .handle_acceptance(&zero_ok, target, &ctx)
                .await
                .is_err(),
            "MIDI port must reject Stage-1 OK(ssrc=0)"
        );

        let nonzero_ok = SessionInitiationPacketBody::new(token, U32::new(42));
        assert!(
            ctx.midi_port
                .handle_acceptance(&nonzero_ok, target, &ctx)
                .await
                .is_err(),
            "MIDI port must reject Stage-1 OK even with non-zero SSRC"
        );

        assert!(ctx.participants().await.is_empty());
        assert!(
            ctx.pending_invitations.lock().await.contains_key(&token),
            "rejected MIDI-port acceptance must not remove Stage-1 invitation"
        );
        ctx.stop_gracefully().await;
    }

    #[tokio::test]
    async fn rejected_clock_sync_does_not_republish_registry_or_mutate_participant() {
        let ctx = RtpMidiSession::start(
            0,
            "Clock sync rejection",
            7,
            super::super::invite_responder::InviteResponder::Accept,
        )
        .await
        .unwrap();
        let ctrl_addr: SocketAddr = "127.0.0.1:5004".parse().unwrap();
        let midi_addr: SocketAddr = "127.0.0.1:5005".parse().unwrap();
        let wrong_addr: SocketAddr = "127.0.0.1:5099".parse().unwrap();
        let original = Participant::new(ctrl_addr, true, Some(U32::new(9)), c"Peer", U32::new(42));
        ctx.participants
            .lock()
            .await
            .insert(original.ssrc(), original.clone());

        let snapshot_before = std::sync::Arc::clone(&ctx.participants.snapshot());
        let zeros = [U64::new(0); 3];

        // 1. Unknown SSRC
        let unknown_ssrc = ClockSyncPacket::new(0, zeros, U32::new(999));
        ctx.midi_port
            .handle_clock_sync(&unknown_ssrc, midi_addr, &ctx)
            .await;

        // 2. Mismatched source address
        let mismatched_addr = ClockSyncPacket::new(0, zeros, U32::new(42));
        ctx.midi_port
            .handle_clock_sync(&mismatched_addr, wrong_addr, &ctx)
            .await;

        // 3. Invalid count (> 2)
        let invalid_count = ClockSyncPacket::new(3, zeros, U32::new(42));
        ctx.midi_port
            .handle_clock_sync(&invalid_count, midi_addr, &ctx)
            .await;

        // 4. Unmatched pending sync (count 1 and count 2 without pending entry)
        let unmatched_ck1 = ClockSyncPacket::new(1, zeros, U32::new(42));
        ctx.midi_port
            .handle_clock_sync(&unmatched_ck1, midi_addr, &ctx)
            .await;
        let unmatched_ck2 = ClockSyncPacket::new(2, zeros, U32::new(42));
        ctx.midi_port
            .handle_clock_sync(&unmatched_ck2, midi_addr, &ctx)
            .await;

        let snapshot_after = std::sync::Arc::clone(&ctx.participants.snapshot());
        assert!(
            std::sync::Arc::ptr_eq(&snapshot_before, &snapshot_after),
            "rejected clock sync packets must not dirty or republish PeerRegistry"
        );
        assert_eq!(
            ctx.participants().await,
            [original],
            "rejected clock sync packets must not mutate participant state"
        );
        ctx.stop_gracefully().await;
    }

    #[test]
    fn sequence_classification_handles_gap_duplicate_and_wrap() {
        assert_eq!(classify_sequence(10, 10), SequenceDisposition::InOrder);
        assert_eq!(classify_sequence(10, 13), SequenceDisposition::Gap(3));
        assert_eq!(
            classify_sequence(10, 9),
            SequenceDisposition::DuplicateOrOutOfOrder
        );
        assert_eq!(classify_sequence(u16::MAX, 0), SequenceDisposition::Gap(1));
        assert_eq!(
            classify_sequence(0, u16::MAX),
            SequenceDisposition::DuplicateOrOutOfOrder
        );
    }
}
