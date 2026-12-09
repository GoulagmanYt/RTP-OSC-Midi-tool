use super::invite_responder::InviteResponder;
use super::rtp_midi_session::RtpMidiSession;
use super::rtp_port::RtpPort;
use crate::packets::control_packets::control_packet::ControlPacket;
use crate::packets::control_packets::session_initiation_packet::SessionInitiationPacketBody;
use crate::participant::Participant;
use crate::sessions::rtp_midi_session::{InvitationStage, PendingInvitation};
use std::ffi::CStr;
use std::ffi::CString;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::UdpSocket;
use tracing::Level;
use tracing::event;
use tracing::instrument;
use zerocopy::network_endian::U32;

pub const MAX_CONTROL_PACKET_SIZE: usize = 1024;

pub(super) struct ControlPort {
    ssrc: U32,
    session_name: CString,
    socket: Arc<UdpSocket>,
    recv_errors: AtomicU64,
}

impl RtpPort for ControlPort {
    fn session_name(&self) -> &CStr {
        &self.session_name
    }

    fn ssrc(&self) -> U32 {
        self.ssrc
    }

    fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }

    fn participant_addr(participant: &Participant) -> SocketAddr {
        participant.addr()
    }
}

impl ControlPort {
    pub async fn bind(port: u16, name: CString, ssrc: U32) -> std::io::Result<Self> {
        let raw = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port))?;
        raw.set_nonblocking(true)?;
        super::rtp_port::disable_udp_connreset(&raw);
        let options = socket2::SockRef::from(&raw);
        options.set_recv_buffer_size(1024 * 1024)?;
        let effective = options.recv_buffer_size()?;
        crate::diagnostics::CONTROL_RECEIVE_BUFFER
            .store(effective, std::sync::atomic::Ordering::Relaxed);
        tracing::info!(
            receive_buffer_bytes = effective,
            "RTP UDP receive buffer configured"
        );
        let socket = Arc::new(UdpSocket::from_std(raw)?);

        Ok(ControlPort {
            session_name: name,
            ssrc,
            socket,
            recv_errors: AtomicU64::new(0),
        })
    }

    #[instrument(skip_all, fields(name = %ctx.name(), addr = %addr))]
    pub async fn invite_participant(&self, ctx: &RtpMidiSession, addr: SocketAddr) {
        let mut pending = ctx.pending_invitations.lock().await;
        if ctx.is_stopped() || addr.port() == u16::MAX || pending.len() >= 256 {
            return;
        }
        let mut initiator_token = U32::new(rand::random::<u32>());
        while pending.contains_key(&initiator_token) {
            initiator_token = U32::new(rand::random::<u32>());
        }
        pending.insert(
            initiator_token,
            PendingInvitation {
                addr,
                token: initiator_token,
                name: CString::default(),
                created: std::time::Instant::now(),
                ssrc: U32::ZERO,
                stage: InvitationStage::Control,
            },
        );
        drop(pending);
        let invitation =
            ControlPacket::new_invitation_as_bytes(initiator_token, self.ssrc, &self.session_name);
        let result = self.socket.send_to(&invitation, addr).await;
        if let Err(e) = result {
            event!(Level::ERROR, "Failed to send session invitation: {}", e);
            return;
        }
        event!(Level::INFO, "Sent session invitation");
    }

    #[instrument(skip_all, name = "CTRL", fields(name = %self.session_name.to_string_lossy(), src))]
    pub async fn start(
        &self,
        ctx: &RtpMidiSession,
        invite_handler: &InviteResponder,
        buf: &mut [u8],
    ) {
        let recv = self.socket.recv_from(buf).await;

        if let Err(e) = recv {
            let errors = self.recv_errors.fetch_add(1, Ordering::Relaxed) + 1;
            event!(
                Level::ERROR,
                recv_errors = errors,
                "Failed to receive data on control port: {}",
                e
            );
            tokio::time::sleep(std::time::Duration::from_millis((errors * 2).min(50))).await;
            return;
        }
        self.recv_errors.store(0, Ordering::Relaxed);

        let (amt, src) = recv.unwrap();
        if amt > MAX_CONTROL_PACKET_SIZE {
            event!(
                Level::WARN,
                "Dropping oversized control packet ({} bytes)",
                amt
            );
            return;
        }
        tracing::Span::current().record("src", tracing::field::display(src));
        event!(Level::TRACE, "Received {} bytes", amt);

        let maybe_ctrl_packet = ControlPacket::try_from_bytes(&buf[..amt]);
        if let Err(e) = maybe_ctrl_packet {
            event!(Level::WARN, "Failed to parse control packet: {}", e);
            return;
        }

        let packet = maybe_ctrl_packet.unwrap();
        event!(
            Level::TRACE,
            packet = std::format!("{:?}", packet),
            "Parsed packet"
        );

        match packet {
            ControlPacket::Invitation { body, name } => {
                if body.sender_ssrc == U32::ZERO {
                    return;
                }
                self.handle_invitation(body, name, invite_handler, ctx, src)
                    .await;
            }
            ControlPacket::Acceptance { body, name } => {
                if body.sender_ssrc == U32::ZERO {
                    return;
                }
                self.handle_acceptance(body, name, ctx, src).await;
            }
            ControlPacket::Rejection(body) => {
                self.handle_rejection(body, ctx, src).await;
            }
            ControlPacket::Termination(body) => {
                ctx.handle_termination(body.sender_ssrc, body.initiator_token, src, false)
                    .await;
            }
            _ => {
                event!(
                    Level::WARN,
                    packet = std::format!("{:?}", packet),
                    "Control: Unhandled control packet"
                );
            }
        }
    }

    fn prune_and_check_incoming_capacity(
        incoming: &mut std::collections::HashMap<(SocketAddr, U32), PendingInvitation>,
        key: &(SocketAddr, U32),
        src: SocketAddr,
    ) -> bool {
        if incoming.contains_key(key) {
            return true;
        }
        let mut per_ip_count = incoming
            .keys()
            .filter(|(addr, _)| addr.ip() == src.ip())
            .count();
        if incoming.len() >= 256 || per_ip_count >= 8 {
            incoming.retain(|_, inv| inv.created.elapsed() < std::time::Duration::from_secs(30));
            per_ip_count = incoming
                .keys()
                .filter(|(addr, _)| addr.ip() == src.ip())
                .count();
            if incoming.len() >= 256 || per_ip_count >= 8 {
                return false;
            }
        }
        true
    }

    #[instrument(skip_all)]
    async fn handle_invitation(
        &self,
        invitation: &SessionInitiationPacketBody,
        inviter_name: &CStr,
        invite_handler: &InviteResponder,
        ctx: &RtpMidiSession,
        src: SocketAddr,
    ) {
        event!(
            Level::INFO,
            token = invitation.initiator_token.get(),
            "Received session invitation"
        );
        if src.port() == u16::MAX || ctx.invitation_is_retired(src, invitation.initiator_token) {
            return;
        }
        let key = (src, invitation.initiator_token);
        {
            let mut incoming = ctx.incoming_invitations.lock().await;
            if !Self::prune_and_check_incoming_capacity(&mut incoming, &key, src) {
                return;
            }
        }
        let accept = invite_handler.handle(invitation, inviter_name, &src);
        if accept {
            {
                let mut incoming = ctx.incoming_invitations.lock().await;
                if ctx.is_stopped() || ctx.invitation_is_retired(src, invitation.initiator_token) {
                    return;
                }
                if !Self::prune_and_check_incoming_capacity(&mut incoming, &key, src) {
                    return;
                }
                incoming.insert(
                    key,
                    PendingInvitation {
                        addr: src,
                        token: invitation.initiator_token,
                        name: inviter_name.to_owned(),
                        created: std::time::Instant::now(),
                        ssrc: invitation.sender_ssrc,
                        stage: InvitationStage::Control,
                    },
                );
            }
            event!(Level::INFO, "Accepted session invitation");
            self.send_invitation_acceptance(invitation.initiator_token, src)
                .await;
        } else {
            event!(Level::INFO, "Rejected session initiation");
            let rejection_packet =
                ControlPacket::new_rejection_as_bytes(invitation.initiator_token, self.ssrc);
            let result = self.socket.send_to(&rejection_packet, src).await;
            if let Err(e) = result {
                event!(Level::ERROR, "Failed to send session rejection: {}", e);
            } else {
                event!(Level::DEBUG, "Sent session rejection");
            }
        }
    }

    #[instrument(skip_all, fields(token = rejection.initiator_token.get()))]
    async fn handle_rejection(
        &self,
        rejection: &SessionInitiationPacketBody,
        ctx: &RtpMidiSession,
        src: SocketAddr,
    ) {
        event!(Level::INFO, "Received session rejection");
        let _ = self.remove_invitation(rejection, ctx, src).await;
    }

    #[instrument(skip_all)]
    async fn remove_invitation(
        &self,
        invitation_response: &SessionInitiationPacketBody,
        ctx: &RtpMidiSession,
        src: SocketAddr,
    ) -> Option<PendingInvitation> {
        event!(
            Level::DEBUG,
            "Removing invitation for SSRC {} at {}",
            invitation_response.sender_ssrc,
            src
        );
        let mut locked_pending_invitations = ctx.pending_invitations.lock().await;
        let key = invitation_response.initiator_token;
        let matches = locked_pending_invitations.get(&key).is_some_and(|inv| {
            inv.stage == InvitationStage::Control
                && inv.ssrc == U32::ZERO
                && inv.addr == src
                && inv.created.elapsed() < std::time::Duration::from_secs(30)
        });
        if matches {
            locked_pending_invitations.remove(&key)
        } else {
            None
        }
    }

    #[instrument(skip_all, fields(ssrc = ack_body.sender_ssrc.get(), src = %src))]
    async fn handle_acceptance(
        &self,
        ack_body: &SessionInitiationPacketBody,
        name: &CStr,
        ctx: &RtpMidiSession,
        src: SocketAddr,
    ) {
        event!(Level::INFO, "Received session acknowledgment");
        if ack_body.sender_ssrc == U32::ZERO {
            return;
        }
        let inv = self.remove_invitation(ack_body, ctx, src).await;
        if inv.is_none() {
            event!(
                Level::WARN,
                "Received Acknowledgment but no matching invitation found"
            );
            return;
        }

        let inv = inv.unwrap();
        if inv.token != ack_body.initiator_token.get() {
            event!(
                Level::WARN,
                "Received Acknowledgment from {} with mismatched token. Expected {}, got {}.",
                inv.addr,
                inv.token,
                ack_body.initiator_token.get()
            );
            return;
        }

        event!(
            Level::DEBUG,
            "Matched Acknowledgment from {} invitation. Sending MIDI port invitation.",
            inv.addr
        );

        let Some(port) = inv.addr.port().checked_add(1) else {
            return;
        };
        let midi_addr = SocketAddr::new(inv.addr.ip(), port);

        let midi_token = inv.token;

        let mut lock = ctx.pending_invitations.lock().await;
        if ctx.is_stopped() {
            return;
        }
        lock.insert(
            midi_token,
            PendingInvitation {
                addr: midi_addr,
                token: midi_token,
                name: name.to_owned(),
                created: std::time::Instant::now(),
                ssrc: ack_body.sender_ssrc,
                stage: InvitationStage::Midi,
            },
        );

        drop(lock);
        let response_packet = ControlPacket::new_invitation_as_bytes(
            midi_token,
            self.ssrc,
            self.session_name.as_ref(),
        );
        ctx.midi_port
            .send_invitation(&response_packet, midi_addr)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn handle_invitation_prunes_expired_entries_at_capacity() {
        let ctx = RtpMidiSession::start(0, "Invite prune", 7, InviteResponder::Accept)
            .await
            .unwrap();
        let control = ControlPort::bind(0, c"Invite prune".to_owned(), U32::new(7))
            .await
            .unwrap();
        let expired = Instant::now()
            .checked_sub(Duration::from_secs(31))
            .expect("system uptime > 31s");

        // Fill per-IP capacity (8) with expired entries from 127.0.0.1.
        {
            let mut incoming = ctx.incoming_invitations.lock().await;
            for i in 0..8u32 {
                let addr: SocketAddr = format!("127.0.0.1:{}", 6000 + i).parse().unwrap();
                let token = U32::new(100 + i);
                incoming.insert(
                    (addr, token),
                    PendingInvitation {
                        addr,
                        token,
                        name: c"Expired".to_owned(),
                        created: expired,
                        ssrc: U32::new(200 + i),
                        stage: InvitationStage::Control,
                    },
                );
            }
        }

        let fresh_src: SocketAddr = "127.0.0.1:6100".parse().unwrap();
        let fresh_token = U32::new(999);
        let fresh_inv = SessionInitiationPacketBody::new(fresh_token, U32::new(777));
        control
            .handle_invitation(
                &fresh_inv,
                c"LegitPeer",
                &InviteResponder::Accept,
                &ctx,
                fresh_src,
            )
            .await;

        {
            let incoming = ctx.incoming_invitations.lock().await;
            assert_eq!(incoming.len(), 1, "expired entries should be pruned");
            assert!(
                incoming.contains_key(&(fresh_src, fresh_token)),
                "new legitimate invitation should be accepted after pruning"
            );
        }

        // Fill global capacity (256) with expired entries across distinct IPs.
        {
            let mut incoming = ctx.incoming_invitations.lock().await;
            incoming.clear();
            for i in 0..256u32 {
                let ip_b = ((i / 250) + 1) as u8;
                let ip_c = ((i % 250) + 1) as u8;
                let addr: SocketAddr = format!("10.{ip_b}.{ip_c}.1:5004").parse().unwrap();
                let token = U32::new(1000 + i);
                incoming.insert(
                    (addr, token),
                    PendingInvitation {
                        addr,
                        token,
                        name: c"ExpiredGlobal".to_owned(),
                        created: expired,
                        ssrc: U32::new(2000 + i),
                        stage: InvitationStage::Control,
                    },
                );
            }
        }

        let global_src: SocketAddr = "127.0.0.1:6200".parse().unwrap();
        let global_token = U32::new(1999);
        let global_inv = SessionInitiationPacketBody::new(global_token, U32::new(888));
        control
            .handle_invitation(
                &global_inv,
                c"LegitGlobalPeer",
                &InviteResponder::Accept,
                &ctx,
                global_src,
            )
            .await;

        {
            let incoming = ctx.incoming_invitations.lock().await;
            assert_eq!(incoming.len(), 1, "expired global entries should be pruned");
            assert!(
                incoming.contains_key(&(global_src, global_token)),
                "new legitimate invitation should succeed after global prune"
            );
        }

        ctx.stop_gracefully().await;
    }

    #[tokio::test]
    async fn stage_two_acceptance_and_rejection_on_control_port_are_rejected() {
        let ctx = RtpMidiSession::start(0, "Stage2 guard", 7, InviteResponder::Accept)
            .await
            .unwrap();
        let control = ControlPort::bind(0, c"Stage2 guard".to_owned(), U32::new(7))
            .await
            .unwrap();
        let ctrl_addr: SocketAddr = "127.0.0.1:5004".parse().unwrap();
        let midi_addr: SocketAddr = "127.0.0.1:5005".parse().unwrap();

        control.invite_participant(&ctx, ctrl_addr).await;
        let token = {
            let pending = ctx.pending_invitations.lock().await;
            assert_eq!(pending.len(), 1);
            let (&token, inv) = pending.iter().next().unwrap();
            assert_eq!(inv.stage, InvitationStage::Control);
            assert_eq!(inv.ssrc, U32::ZERO);
            assert_eq!(inv.addr, ctrl_addr);
            token
        };

        // Stage-1 acceptance on Control port advances the entry to Stage-2 (MIDI port).
        let peer_ssrc = U32::new(42);
        let stage1_ok = SessionInitiationPacketBody::new(token, peer_ssrc);
        control
            .handle_acceptance(&stage1_ok, c"Peer", &ctx, ctrl_addr)
            .await;

        {
            let pending = ctx.pending_invitations.lock().await;
            let inv = pending.get(&token).expect("stage-2 entry must exist");
            assert_eq!(inv.stage, InvitationStage::Midi);
            assert_eq!(inv.addr, midi_addr);
            assert_eq!(inv.ssrc, peer_ssrc);
        }

        // Replaying Stage-2 OK to Control port must NOT walk ports or replace the entry.
        control
            .handle_acceptance(&stage1_ok, c"Peer", &ctx, midi_addr)
            .await;
        {
            let pending = ctx.pending_invitations.lock().await;
            let inv = pending.get(&token).expect("stage-2 entry must stay intact");
            assert_eq!(inv.stage, InvitationStage::Midi);
            assert_eq!(inv.addr, midi_addr);
            assert_eq!(inv.ssrc, peer_ssrc);
        }

        // Control-port rejection must NOT remove a Stage-2 invitation either.
        control.handle_rejection(&stage1_ok, &ctx, midi_addr).await;
        {
            let pending = ctx.pending_invitations.lock().await;
            assert!(
                pending.contains_key(&token),
                "control-port rejection must not remove stage-2 invitation"
            );
        }

        ctx.stop_gracefully().await;
    }
}
