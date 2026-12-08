use crate::midi_queue::Sender;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::{
    io::{ErrorKind, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, LazyLock,
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    bridge::pipeline::{enqueue_prepared_midi_frame, try_enqueue_midi_frame},
    midi::MidiFrame,
};

const PROTOCOL_VERSION: u8 = 1;
pub const DEFAULT_RELIABLE_PLAYBACK_ADDR: &str = "0.0.0.0:5056";
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_POST_PREPARE_FRAME_BYTES: usize = 4096;
const MAX_READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_SESSION_ID_BYTES: usize = 256;
const MAX_SONG_BYTES: usize = 512;
const MAX_EVENT_BYTES: usize = 1024;
const MAX_CONNECTIONS: usize = 8;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const POST_PREPARE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const FRAME_BODY_READ_DEADLINE: Duration = Duration::from_secs(10);

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);
static MESSAGES_IN: AtomicU64 = AtomicU64::new(0);
static MESSAGES_OUT: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static MAX_LATE_US: AtomicU64 = AtomicU64::new(0);
static LAST_LIMIT_WARN_MS: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SESSION: LazyLock<Mutex<Option<(u64, String)>>> = LazyLock::new(|| Mutex::new(None));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReliablePlaybackMetricsSnapshot {
    pub messages_in: u64,
    pub messages_out: u64,
    pub dropped: u64,
    pub max_late_us: u64,
    pub active_session: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReliablePlaybackEvent {
    pub seq: u64,
    pub due_us: u64,
    pub data: SmallVec<[u8; 3]>,
}

#[derive(Debug, Deserialize)]
struct TokenPeek {
    #[serde(default)]
    token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ClientFrame {
    Prepare {
        version: u8,
        #[serde(rename = "sessionId")]
        session_id: String,
        song: String,
        #[serde(default)]
        token: Option<String>,
        total: usize,
        events: Vec<ReliablePlaybackEvent>,
    },
    Start {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "startDelayMs")]
        start_delay_ms: u64,
    },
    Stop {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ServerFrame<'a> {
    Prepared {
        #[serde(rename = "sessionId")]
        session_id: &'a str,
        received: usize,
    },
    Completed {
        #[serde(rename = "sessionId")]
        session_id: &'a str,
        // Protocol v1 name: successful input-queue admissions, not worker delivery.
        processed: u64,
        #[serde(rename = "maxLateUs")]
        max_late_us: u64,
        dropped: u64,
    },
    Stopped {
        #[serde(rename = "sessionId")]
        session_id: &'a str,
    },
    Error {
        #[serde(rename = "sessionId")]
        session_id: Option<&'a str>,
        message: String,
    },
}

#[derive(Clone)]
struct PreparedSession {
    session_id: String,
    song: String,
    events: Vec<ReliablePlaybackEvent>,
}

pub struct ReliablePlaybackServer {
    local_addr: SocketAddr,
    tx: Sender<MidiFrame>,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<thread::JoinHandle<()>>>,
    workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

struct ConnectionPermit {
    active: Arc<AtomicUsize>,
    per_ip: Arc<Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    ip: std::net::IpAddr,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
        let mut counts = self.per_ip.lock();
        if let Some(count) = counts.get_mut(&self.ip) {
            if *count <= 1 {
                counts.remove(&self.ip);
            } else {
                *count -= 1;
            }
        }
    }
}

impl ReliablePlaybackServer {
    pub fn start<A: ToSocketAddrs>(addr: A, tx: Sender<MidiFrame>) -> Result<Self, String> {
        let listener = TcpListener::bind(addr)
            .map_err(|err| format!("Reliable playback bind failed: {err}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("Reliable playback nonblocking failed: {err}"))?;
        let local_addr = listener
            .local_addr()
            .map_err(|err| format!("Reliable playback local addr failed: {err}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let workers = Arc::new(Mutex::new(Vec::new()));
        let workers_for_thread = Arc::clone(&workers);
        let tx_for_server = tx.clone();
        let handle =
            thread::spawn(move || accept_loop(listener, tx, stop_for_thread, workers_for_thread));

        Ok(Self {
            local_addr,
            tx: tx_for_server,
            stop,
            handle: Mutex::new(Some(handle)),
            workers,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if self.stop.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut wake_addr = self.local_addr;
        if wake_addr.ip().is_unspecified() {
            wake_addr.set_ip(if wake_addr.is_ipv6() {
                std::net::Ipv6Addr::LOCALHOST.into()
            } else {
                std::net::Ipv4Addr::LOCALHOST.into()
            });
        }
        let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(100));
        if let Some(handle) = self.handle.lock().take() {
            let _ = handle.join();
        }
        loop {
            let handles = std::mem::take(&mut *self.workers.lock());
            if handles.is_empty() {
                break;
            }
            for handle in handles {
                let _ = handle.join();
            }
        }
        inject_all_notes_off(&self.tx, "ReliablePLV:server-stop");
        *ACTIVE_SESSION.lock() = None;
    }
}

impl Drop for ReliablePlaybackServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub fn reliable_playback_metrics_snapshot() -> ReliablePlaybackMetricsSnapshot {
    ReliablePlaybackMetricsSnapshot {
        messages_in: MESSAGES_IN.load(Ordering::Relaxed),
        messages_out: MESSAGES_OUT.load(Ordering::Relaxed),
        dropped: DROPPED.load(Ordering::Relaxed),
        max_late_us: MAX_LATE_US.load(Ordering::Relaxed),
        active_session: ACTIVE_SESSION.lock().as_ref().map(|(_, name)| name.clone()),
    }
}

pub fn reset_reliable_playback_metrics() {
    MESSAGES_IN.store(0, Ordering::Relaxed);
    MESSAGES_OUT.store(0, Ordering::Relaxed);
    DROPPED.store(0, Ordering::Relaxed);
    MAX_LATE_US.store(0, Ordering::Relaxed);
    *ACTIVE_SESSION.lock() = None;
}

fn is_allowed_peer_ip(ip: std::net::IpAddr) -> bool {
    if std::env::var("OSCMIDI_RELIABLE_PLAYBACK_ALLOW_WAN").as_deref() == Ok("1") {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return mapped.is_loopback() || mapped.is_private() || mapped.is_link_local();
            }
            let segments = v6.segments();
            v6.is_loopback() || (segments[0] & 0xfe00) == 0xfc00 || (segments[0] & 0xffc0) == 0xfe80
        }
    }
}

fn should_log_connection_limit_warn() -> bool {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let previous = LAST_LIMIT_WARN_MS.load(Ordering::Relaxed);
    now_ms.saturating_sub(previous) >= 5_000
        && LAST_LIMIT_WARN_MS
            .compare_exchange(previous, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

fn accept_loop(
    listener: TcpListener,
    tx: Sender<MidiFrame>,
    stop: Arc<AtomicBool>,
    workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
) {
    let active_connections = Arc::new(AtomicUsize::new(0));
    let per_ip_connections = Arc::new(Mutex::new(std::collections::HashMap::<
        std::net::IpAddr,
        usize,
    >::new()));
    while !stop.load(Ordering::Relaxed) {
        reap_finished_workers(&workers);
        match listener.accept() {
            Ok((stream, addr)) => {
                if !is_allowed_peer_ip(addr.ip()) {
                    log::warn!(
                        "Rejected non-LAN reliable playback connection from {}",
                        addr.ip()
                    );
                    continue;
                }
                let max_for_ip = if addr.ip().is_loopback() {
                    MAX_CONNECTIONS
                } else {
                    4
                };
                {
                    let mut counts = per_ip_connections.lock();
                    let entry = counts.entry(addr.ip()).or_insert(0);
                    if *entry >= max_for_ip {
                        if should_log_connection_limit_warn() {
                            log::warn!(
                                "Reliable playback per-IP connection limit reached for {}",
                                addr.ip()
                            );
                        }
                        continue;
                    }
                    *entry += 1;
                }
                let acquired = active_connections
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                        (active < MAX_CONNECTIONS).then_some(active + 1)
                    })
                    .is_ok();
                if !acquired {
                    let mut counts = per_ip_connections.lock();
                    if let Some(count) = counts.get_mut(&addr.ip()) {
                        if *count <= 1 {
                            counts.remove(&addr.ip());
                        } else {
                            *count -= 1;
                        }
                    }
                    if should_log_connection_limit_warn() {
                        log::warn!("Reliable playback connection limit reached");
                    }
                    continue;
                }
                let tx = tx.clone();
                let stop = Arc::clone(&stop);
                let permit = ConnectionPermit {
                    active: Arc::clone(&active_connections),
                    per_ip: Arc::clone(&per_ip_connections),
                    ip: addr.ip(),
                };
                match thread::Builder::new()
                    .name("reliable-plv-conn".into())
                    .spawn(move || {
                        let _permit = permit;
                        handle_connection(stream, tx, stop);
                    }) {
                    Ok(handle) => workers.lock().push(handle),
                    Err(error) => {
                        log::warn!("Reliable playback connection thread spawn failed: {error}");
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                log::warn!("Reliable playback accept failed: {err}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn reap_finished_workers(workers: &Mutex<Vec<thread::JoinHandle<()>>>) {
    let mut finished = Vec::new();
    {
        let mut guard = workers.lock();
        let mut index = 0;
        while index < guard.len() {
            if guard[index].is_finished() {
                finished.push(guard.swap_remove(index));
            } else {
                index += 1;
            }
        }
    }
    for handle in finished {
        let _ = handle.join();
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn configured_playback_token() -> Option<String> {
    std::env::var("OSCMIDI_RELIABLE_PLAYBACK_TOKEN")
        .ok()
        .filter(|expected| !expected.is_empty())
}

fn verify_optional_token(provided: Option<&str>) -> bool {
    let Some(expected) = configured_playback_token() else {
        return true;
    };
    provided.is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), expected.as_bytes()))
}

fn handle_connection(mut stream: TcpStream, tx: Sender<MidiFrame>, server_stop: Arc<AtomicBool>) {
    let _ = stream.set_nonblocking(false);
    if let Err(err) = stream.set_read_timeout(Some(Duration::from_millis(250))) {
        log::warn!("Reliable playback read timeout setup failed: {err}");
        return;
    }
    if let Err(err) = stream.set_write_timeout(Some(Duration::from_millis(250))) {
        log::warn!("Reliable playback write timeout setup failed: {err}");
        return;
    }
    let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
    let writer = match stream.try_clone() {
        Ok(writer) => Arc::new(Mutex::new(writer)),
        Err(err) => {
            log::warn!("Reliable playback stream clone failed: {err}");
            return;
        }
    };

    let handshake_deadline = Some(Instant::now() + HANDSHAKE_TIMEOUT);
    let raw_prepare = match read_frame_bytes(
        &mut stream,
        &server_stop,
        None,
        false,
        handshake_deadline,
        MAX_FRAME_BYTES,
    ) {
        Ok(data) => data,
        Err(err) => {
            let _ = send_server_frame(
                &writer,
                &ServerFrame::Error {
                    session_id: None,
                    message: format!("read prepare failed: {err}"),
                },
            );
            log::debug!("Reliable playback read prepare failed: {err}");
            return;
        }
    };
    if let Some(expected_token) = configured_playback_token() {
        let peek = match serde_json::from_slice::<TokenPeek>(&raw_prepare) {
            Ok(peek) => peek,
            Err(err) => {
                let _ = send_server_frame(
                    &writer,
                    &ServerFrame::Error {
                        session_id: None,
                        message: format!("read prepare failed: {err}"),
                    },
                );
                log::debug!("Reliable playback read prepare failed: {err}");
                return;
            }
        };
        let authorized = peek.token.as_deref().is_some_and(|candidate| {
            constant_time_eq(candidate.as_bytes(), expected_token.as_bytes())
        });
        if !authorized {
            let _ = send_server_frame(
                &writer,
                &ServerFrame::Error {
                    session_id: None,
                    message: "unauthorized reliable playback token".to_string(),
                },
            );
            return;
        }
    }
    let prepared = Arc::new(
        match serde_json::from_slice::<ClientFrame>(&raw_prepare)
            .map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))
        {
            Ok(ClientFrame::Prepare {
                version,
                session_id,
                song,
                token,
                total,
                events,
            }) => {
                if !verify_optional_token(token.as_deref()) {
                    let _ = send_server_frame(
                        &writer,
                        &ServerFrame::Error {
                            session_id: None,
                            message: "unauthorized reliable playback token".to_string(),
                        },
                    );
                    return;
                }
                match validate_prepare(version, session_id, song, total, events) {
                    Ok(prepared) => {
                        MESSAGES_IN.fetch_add(prepared.events.len() as u64, Ordering::Relaxed);
                        if send_server_frame(
                            &writer,
                            &ServerFrame::Prepared {
                                session_id: &prepared.session_id,
                                received: prepared.events.len(),
                            },
                        )
                        .is_err()
                        {
                            return;
                        }
                        prepared
                    }
                    Err((session_id, message)) => {
                        let _ = send_server_frame(
                            &writer,
                            &ServerFrame::Error {
                                session_id: session_id.as_deref(),
                                message,
                            },
                        );
                        return;
                    }
                }
            }
            Ok(_) => {
                let _ = send_server_frame(
                    &writer,
                    &ServerFrame::Error {
                        session_id: None,
                        message: "first frame must be prepare".to_string(),
                    },
                );
                return;
            }
            Err(err) => {
                let _ = send_server_frame(
                    &writer,
                    &ServerFrame::Error {
                        session_id: None,
                        message: format!("read prepare failed: {err}"),
                    },
                );
                log::debug!("Reliable playback read prepare failed: {err}");
                return;
            }
        },
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicBool::new(false));
    let mut started = false;
    let mut ever_started = false;
    let mut scheduler = None;
    let mut stop_requested = false;
    let mut connection_failed = false;
    let idle_deadline = Instant::now() + POST_PREPARE_IDLE_TIMEOUT;

    while !server_stop.load(Ordering::Relaxed) && !done.load(Ordering::Acquire) {
        let loop_deadline = (!started).then_some(idle_deadline);
        match read_client_frame(
            &mut stream,
            &server_stop,
            Some(&done),
            true,
            loop_deadline,
            MAX_POST_PREPARE_FRAME_BYTES,
        ) {
            Ok(ClientFrame::Start {
                session_id,
                start_delay_ms,
            }) if session_id == prepared.session_id && !started => {
                {
                    let mut active = ACTIVE_SESSION.lock();
                    if active.as_ref().is_some_and(|(id, _)| *id != connection_id) {
                        drop(active);
                        let _ = send_server_frame(
                            &writer,
                            &ServerFrame::Error {
                                session_id: Some(&prepared.session_id),
                                message: "another reliable playback session is active".to_string(),
                            },
                        );
                        connection_failed = true;
                        break;
                    }
                    *active = Some((connection_id, session_id.clone()));
                }
                started = true;
                ever_started = true;
                let tx = tx.clone();
                let cancel = Arc::clone(&cancel);
                let done = Arc::clone(&done);
                let session = Arc::clone(&prepared);
                let server_stop = Arc::clone(&server_stop);
                match thread::Builder::new()
                    .name("midi-playback".into())
                    .spawn(move || {
                        let _priority = crate::audio::windows_tuning::prioritize_midi_thread();
                        let completion =
                            run_schedule(session, start_delay_ms, tx, cancel, server_stop);
                        done.store(true, Ordering::Release);
                        completion
                    }) {
                    Ok(handle) => scheduler = Some(handle),
                    Err(err) => {
                        let mut active = ACTIVE_SESSION.lock();
                        if active.as_ref().is_some_and(|(id, _)| *id == connection_id) {
                            *active = None;
                        }
                        drop(active);
                        let _ = send_server_frame(
                            &writer,
                            &ServerFrame::Error {
                                session_id: Some(&prepared.session_id),
                                message: format!("failed to start playback scheduler: {err}"),
                            },
                        );
                        started = false;
                        connection_failed = true;
                        break;
                    }
                }
            }
            Ok(ClientFrame::Stop { session_id }) if session_id == prepared.session_id => {
                stop_requested = true;
                break;
            }
            Ok(_) => {
                let _ = send_server_frame(
                    &writer,
                    &ServerFrame::Error {
                        session_id: Some(&prepared.session_id),
                        message: "unexpected reliable playback frame".to_string(),
                    },
                );
                connection_failed = true;
                break;
            }
            Err(err)
                if (err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut)
                    && loop_deadline.is_none_or(|d| Instant::now() < d) => {}
            Err(_) => {
                connection_failed = true;
                break;
            }
        }
    }

    if stop_requested || connection_failed || server_stop.load(Ordering::Relaxed) {
        cancel.store(true, Ordering::Relaxed);
    }
    // The connection owns the scheduler and every terminal reply. Wait until
    // admission has stopped before releasing notes or acknowledging Stop/EOF.
    // Even an admission racing with the cancel check therefore precedes reset.
    let completion = scheduler.and_then(|handle| handle.join().ok()).flatten();
    let owned_active = if started || stop_requested {
        let mut guard = ACTIVE_SESSION.lock();
        if guard.as_ref().map(|(id, _)| *id) == Some(connection_id) {
            *guard = None;
            true
        } else {
            started
        }
    } else {
        false
    };
    if server_stop.load(Ordering::Relaxed) {
        return; // The server injects its reset after joining all connections.
    }
    if stop_requested || connection_failed {
        let can_reset =
            owned_active || (stop_requested && ever_started && ACTIVE_SESSION.lock().is_none());
        if can_reset {
            inject_all_notes_off(&tx, &format!("ReliablePLV:{}", prepared.song));
        }
        if stop_requested {
            let _ = send_server_frame(
                &writer,
                &ServerFrame::Stopped {
                    session_id: &prepared.session_id,
                },
            );
        }
    } else if let Some(completion) = completion {
        let _ = send_server_frame(
            &writer,
            &ServerFrame::Completed {
                session_id: &prepared.session_id,
                processed: completion.processed,
                max_late_us: completion.max_late_us,
                dropped: completion.dropped,
            },
        );
    }
}

fn validate_prepare(
    version: u8,
    session_id: String,
    song: String,
    total: usize,
    mut events: Vec<ReliablePlaybackEvent>,
) -> Result<PreparedSession, (Option<String>, String)> {
    if session_id.len() > MAX_SESSION_ID_BYTES {
        return Err((
            None,
            format!("sessionId exceeds {MAX_SESSION_ID_BYTES} bytes"),
        ));
    }
    if song.len() > MAX_SONG_BYTES {
        return Err((
            Some(session_id),
            format!("song exceeds {MAX_SONG_BYTES} bytes"),
        ));
    }
    if version != PROTOCOL_VERSION {
        return Err((
            Some(session_id),
            format!("unsupported reliable playback version {version}"),
        ));
    }
    if total != events.len() {
        return Err((
            Some(session_id),
            format!("total {total} does not match event count {}", events.len()),
        ));
    }
    let mut previous_due = 0u64;
    for (idx, event) in events.iter_mut().enumerate() {
        if event.seq != idx as u64 {
            return Err((
                Some(session_id),
                format!("invalid seq {} at index {idx}", event.seq),
            ));
        }
        if event.due_us < previous_due {
            return Err((
                Some(session_id),
                "events must be sorted by dueUs".to_string(),
            ));
        }
        if event.due_us > 86_400_000_000 {
            return Err((
                Some(session_id),
                format!(
                    "dueUs {} exceeds maximum allowed duration (24h)",
                    event.due_us
                ),
            ));
        }
        if event.data.is_empty() {
            return Err((
                Some(session_id),
                format!("empty MIDI data at seq {}", event.seq),
            ));
        }
        if event.data.len() > MAX_EVENT_BYTES {
            return Err((
                Some(session_id),
                format!("MIDI data too large at seq {}", event.seq),
            ));
        }
        if !crate::midi::normalize_message(&mut event.data) {
            return Err((
                Some(session_id),
                format!("invalid MIDI message at seq {}", event.seq),
            ));
        }
        if event.data.as_slice() == [0xFF] {
            return Err((
                Some(session_id),
                format!(
                    "MIDI System Reset (0xFF) is not permitted at seq {}",
                    event.seq
                ),
            ));
        }
        previous_due = event.due_us;
    }
    Ok(PreparedSession {
        session_id,
        song,
        events,
    })
}

struct PlaybackCompletion {
    processed: u64,
    dropped: u64,
    max_late_us: u64,
}

fn run_schedule(
    session: Arc<PreparedSession>,
    start_delay_ms: u64,
    tx: Sender<MidiFrame>,
    cancel: Arc<AtomicBool>,
    server_stop: Arc<AtomicBool>,
) -> Option<PlaybackCompletion> {
    let source: Arc<str> = Arc::from(format!("ReliablePLV:{}", session.song));
    let start = Instant::now()
        .checked_add(Duration::from_millis(start_delay_ms.min(60_000)))
        .unwrap_or_else(Instant::now);
    let mut processed = 0u64;
    let mut dropped = 0u64;
    let mut max_late_us = 0u64;
    let mut index = 0usize;

    while index < session.events.len() {
        if cancel.load(Ordering::Relaxed) || server_stop.load(Ordering::Relaxed) {
            return None;
        }
        let due_us = session.events[index].due_us;
        let target = start
            .checked_add(Duration::from_micros(due_us))
            .unwrap_or(start);
        wait_until(target, &cancel, &server_stop);
        if cancel.load(Ordering::Relaxed) || server_stop.load(Ordering::Relaxed) {
            return None;
        }
        let late_us = Instant::now().saturating_duration_since(target).as_micros() as u64;
        max_late_us = max_late_us.max(late_us);
        record_max_late(max_late_us);
        // Retain source time through routing/worker queues so the audio clock
        // can replay late intervals. Equal deadlines share exactly one stamp.
        let scheduled_qpc = crate::vst_worker::protocol::qpc_at(target);

        while index < session.events.len() && session.events[index].due_us == due_us {
            if cancel.load(Ordering::Relaxed) || server_stop.load(Ordering::Relaxed) {
                return None;
            }
            let event = &session.events[index];
            let frame = MidiFrame {
                generation: MidiFrame::current_generation(),
                ingress_qpc: scheduled_qpc,
                data: SmallVec::from_slice(&event.data),
                source: Arc::clone(&source),
            };
            match try_enqueue_midi_frame(&tx, frame) {
                Ok(crate::bridge::pipeline::EnqueueOutcome::Enqueued) => {
                    processed += 1;
                    MESSAGES_OUT.fetch_add(1, Ordering::Relaxed);
                }
                Ok(crate::bridge::pipeline::EnqueueOutcome::Filtered) => {}
                Err(crate::bridge::pipeline::EnqueueError::Disconnected) => {
                    return None;
                }
                Ok(crate::bridge::pipeline::EnqueueOutcome::DroppedNonCritical) | Err(_) => {
                    dropped += 1;
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            }
            index += 1;
        }
    }

    Some(PlaybackCompletion {
        processed,
        max_late_us,
        dropped,
    })
}

fn wait_until(target: Instant, cancel: &AtomicBool, server_stop: &AtomicBool) {
    loop {
        if cancel.load(Ordering::Relaxed) || server_stop.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        if now >= target {
            return;
        }
        let remaining = target - now;
        if remaining > Duration::from_millis(2) {
            // Recheck cancellation even during a long silence or start delay.
            thread::sleep((remaining - Duration::from_millis(1)).min(Duration::from_millis(5)));
        } else {
            thread::yield_now();
        }
    }
}

fn inject_all_notes_off(tx: &Sender<MidiFrame>, source: &str) {
    let source: Arc<str> = Arc::from(source.to_string());
    for channel in 0u8..16 {
        for controller in [64, 66, 69, 123] {
            let _ = enqueue_prepared_midi_frame(
                tx,
                MidiFrame {
                    generation: MidiFrame::current_generation(),
                    ingress_qpc: crate::vst_worker::protocol::monotonic_qpc(),
                    data: smallvec::smallvec![0xB0 | channel, controller, 0],
                    source: Arc::clone(&source),
                },
            );
        }
    }
}

fn record_max_late(late_us: u64) {
    let mut current = MAX_LATE_US.load(Ordering::Relaxed);
    while late_us > current {
        match MAX_LATE_US.compare_exchange(current, late_us, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(observed) => current = observed,
        }
    }
}

fn read_client_frame(
    stream: &mut TcpStream,
    stop: &AtomicBool,
    done: Option<&AtomicBool>,
    return_on_idle_timeout: bool,
    deadline: Option<Instant>,
    max_bytes: usize,
) -> std::io::Result<ClientFrame> {
    let data = read_frame_bytes(
        stream,
        stop,
        done,
        return_on_idle_timeout,
        deadline,
        max_bytes,
    )?;
    serde_json::from_slice(&data).map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))
}

fn read_frame_bytes(
    stream: &mut TcpStream,
    stop: &AtomicBool,
    done: Option<&AtomicBool>,
    return_on_idle_timeout: bool,
    deadline: Option<Instant>,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    read_exact_preserving_progress(
        stream,
        &mut header,
        stop,
        done,
        return_on_idle_timeout,
        deadline,
    )?;
    let size = u32::from_be_bytes(header) as usize;
    if size > max_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let body_deadline = Some(
        deadline
            .unwrap_or_else(|| Instant::now() + FRAME_BODY_READ_DEADLINE)
            .min(Instant::now() + FRAME_BODY_READ_DEADLINE),
    );
    let mut data = Vec::with_capacity(size.min(MAX_READ_CHUNK_BYTES));
    let mut scratch = [0u8; 8192];
    let mut remaining = size;
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        read_exact_preserving_progress(
            stream,
            &mut scratch[..to_read],
            stop,
            done,
            false,
            body_deadline,
        )?;
        data.extend_from_slice(&scratch[..to_read]);
        remaining -= to_read;
    }
    Ok(data)
}

fn read_exact_preserving_progress(
    stream: &mut TcpStream,
    buffer: &mut [u8],
    stop: &AtomicBool,
    done: Option<&AtomicBool>,
    return_on_idle_timeout: bool,
    deadline: Option<Instant>,
) -> std::io::Result<()> {
    let mut offset = 0usize;
    while offset < buffer.len() {
        if stop.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "server stopping",
            ));
        }
        if done.map(|d| d.load(Ordering::Acquire)).unwrap_or(false) {
            return Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "playback completed",
            ));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(std::io::Error::new(
                ErrorKind::BrokenPipe,
                "read deadline exceeded",
            ));
        }
        match stream.read(&mut buffer[offset..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "connection closed",
                ))
            }
            Ok(read) => offset += read,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut =>
            {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(std::io::Error::new(
                        ErrorKind::BrokenPipe,
                        "read deadline exceeded",
                    ));
                }
                if (offset == 0 && return_on_idle_timeout)
                    || done.map(|d| d.load(Ordering::Acquire)).unwrap_or(false)
                {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn send_server_frame(
    writer: &Arc<Mutex<TcpStream>>,
    frame: &ServerFrame<'_>,
) -> std::io::Result<()> {
    let data = serde_json::to_vec(frame)
        .map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))?;
    let mut guard = writer.lock();
    guard.write_all(&(data.len() as u32).to_be_bytes())?;
    guard.write_all(&data)?;
    guard.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn late_admission_preserves_the_scheduled_midi_timeline() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = crate::midi_queue::bounded(128);
        tx.set_preparation(|frame: &mut MidiFrame| {
            if frame.data[1] == 60 {
                // Delay the real admission until both subsequent deadlines pass.
                thread::sleep(Duration::from_millis(60));
            }
            true
        });
        let session = Arc::new(PreparedSession {
            session_id: "late".into(),
            song: "late.mid".into(),
            events: (60..63)
                .enumerate()
                .map(|(index, note)| ReliablePlaybackEvent {
                    seq: index as u64,
                    due_us: index as u64 * 10_000,
                    data: smallvec::smallvec![0x90, note, 100],
                })
                .collect(),
        });
        let result = run_schedule(
            session,
            0,
            tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(result.processed, 3);
        let frames: Vec<_> = rx.try_iter().collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(
            frames.iter().map(|frame| frame.data[1]).collect::<Vec<_>>(),
            [60, 61, 62]
        );
        let spacing = crate::vst_worker::protocol::qpc_elapsed_us(
            frames[1].ingress_qpc,
            frames[2].ingress_qpc,
        );
        assert!(
            (5_000..15_000).contains(&spacing),
            "10 ms source interval collapsed to {spacing} us"
        );
    }

    #[test]
    fn connection_shutdown_is_bounded_under_tcp_backpressure() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (stream, _) = listener.accept().unwrap();
        socket2::SockRef::from(&stream)
            .set_send_buffer_size(0)
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, _rx) = crate::midi_queue::bounded(128);
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
        let connection = thread::spawn({
            let stop = stop.clone();
            move || {
                handle_connection(stream, tx, stop);
                finished_tx.send(()).unwrap();
            }
        });
        let data = serde_json::to_vec(&json!({
            "type": "prepare", "version": 1, "sessionId": "blocked",
            "song": "blocked.mid", "total": 0, "events": []
        }))
        .unwrap();
        peer.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        peer.write_all(&data).unwrap();
        peer.read_exact(&mut [0; 4]).unwrap();
        stop.store(true, Ordering::Relaxed);
        let result = finished_rx.recv_timeout(Duration::from_secs(2));
        peer.shutdown(std::net::Shutdown::Both).unwrap();
        connection.join().unwrap();
        assert!(
            result.is_ok(),
            "connection blocked on a non-reading TCP client"
        );
    }

    #[test]
    fn send_server_frame_is_bounded_by_write_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_write_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        socket2::SockRef::from(&stream)
            .set_send_buffer_size(1024)
            .unwrap();
        let writer = Arc::new(Mutex::new(stream));
        let start = Instant::now();
        let payload = "s".repeat(4096);
        let mut timed_out = false;
        for _ in 0..1024 {
            if send_server_frame(
                &writer,
                &ServerFrame::Prepared {
                    session_id: &payload,
                    received: 0,
                },
            )
            .is_err()
            {
                timed_out = true;
                break;
            }
        }
        drop(peer);
        assert!(timed_out);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn filtered_events_are_not_reported_as_queued() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = crate::midi_queue::bounded(64);
        tx.set_preparation(|_| false);
        let session = Arc::new(PreparedSession {
            session_id: "filtered".into(),
            song: "filtered.mid".into(),
            events: vec![ReliablePlaybackEvent {
                seq: 0,
                due_us: 0,
                data: smallvec::smallvec![0x90, 60, 100],
            }],
        });
        let before = reliable_playback_metrics_snapshot().messages_out;
        let completion = run_schedule(
            session,
            0,
            tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert!(rx.try_recv().is_err());
        assert_eq!(completion.processed, 0);
        assert_eq!(completion.dropped, 0);
        assert_eq!(reliable_playback_metrics_snapshot().messages_out, before);
    }

    #[test]
    fn cancellation_reset_releases_all_hold_pedals() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = crate::midi_queue::bounded(128);
        let mut held = crate::midi::SourceMidiState::default();
        for channel in 0..16 {
            for controller in [64, 66, 69] {
                held.observe(
                    &MidiFrame::copy_realtime(
                        &[0xB0 | channel, controller, 127],
                        Arc::from("ReliablePLV:pedals.mid"),
                    )
                    .unwrap(),
                );
            }
        }
        inject_all_notes_off(&tx, "ReliablePLV:pedals.mid");
        for frame in rx.try_iter() {
            held.observe(&frame);
        }
        assert!(held.release_source("ReliablePLV:pedals.mid").is_empty());
    }

    #[test]
    fn cancellation_reset_is_not_remapped_by_the_input_profile() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        let (tx, rx) = crate::midi_queue::bounded(128);
        tx.set_preparation(|frame: &mut MidiFrame| {
            if frame.data[0] & 0xF0 == 0xB0 {
                frame.data[1] = match frame.data[1] {
                    64 => 7,
                    123 => 8,
                    other => other,
                };
            }
            true
        });
        let mut held = crate::midi::SourceMidiState::default();
        for data in [[0x90, 60, 100], [0xB0, 64, 127]] {
            held.observe(
                &MidiFrame::copy_realtime(&data, Arc::from("ReliablePLV:mapped.mid")).unwrap(),
            );
        }
        inject_all_notes_off(&tx, "ReliablePLV:mapped.mid");
        for frame in rx.try_iter() {
            held.observe(&frame);
        }
        assert!(held.release_source("ReliablePLV:mapped.mid").is_empty());
    }

    #[test]
    fn cancellation_during_equal_deadline_batch_stops_before_reset() {
        let _guard = crate::bridge::pipeline::TEST_PIPELINE_LOCK.lock().unwrap();
        // Pause a real admission after its cancellation check. Joining the
        // scheduler must allow that one admission to finish before reset, and
        // cancellation must prevent the remaining event in the same batch.
        for server_shutdown in [false, true] {
            let (tx, rx) = crate::midi_queue::bounded(128);
            let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
            let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
            let resume_rx = Mutex::new(resume_rx);
            tx.set_preparation(move |frame: &mut MidiFrame| {
                if frame.data.as_slice() == [0x90, 61, 100] {
                    entered_tx.send(()).unwrap();
                    resume_rx.lock().recv().unwrap();
                }
                true
            });
            let session = Arc::new(PreparedSession {
                session_id: "cancel-batch".into(),
                song: "batch.mid".into(),
                events: (60..63)
                    .enumerate()
                    .map(|(seq, note)| ReliablePlaybackEvent {
                        seq: seq as u64,
                        due_us: 0,
                        data: smallvec::smallvec![0x90, note, 100],
                    })
                    .collect(),
            });
            let cancel = Arc::new(AtomicBool::new(false));
            let server_stop = Arc::new(AtomicBool::new(false));
            let scheduler = thread::spawn({
                let tx = tx.clone();
                let cancel = cancel.clone();
                let server_stop = server_stop.clone();
                move || run_schedule(session, 0, tx, cancel, server_stop)
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            if server_shutdown {
                server_stop.store(true, Ordering::Relaxed);
            } else {
                cancel.store(true, Ordering::Relaxed);
            }
            resume_tx.send(()).unwrap();
            assert!(scheduler.join().unwrap().is_none());
            inject_all_notes_off(&tx, "ReliablePLV:batch.mid");
            let frames: Vec<_> = rx.try_iter().collect();
            assert_eq!(frames.len(), 66);
            assert_eq!(frames[0].data.as_slice(), &[0x90, 60, 100]);
            assert_eq!(frames[1].data.as_slice(), &[0x90, 61, 100]);
            assert!(frames[2..].iter().all(|frame| frame.data[0] & 0xF0 == 0xB0));
            assert_eq!(frames.last().unwrap().data.as_slice(), &[0xBF, 123, 0]);
        }
    }

    #[test]
    fn client_frame_deserializes_prepare_protocol_shape() {
        let frame: ClientFrame = serde_json::from_value(json!({
            "type": "prepare",
            "version": 1,
            "sessionId": "session-1",
            "song": "dup.mid",
            "total": 1,
            "events": [
                {"seq": 0, "dueUs": 0, "data": [0x90, 60, 100]}
            ]
        }))
        .expect("prepare frame should deserialize");

        match frame {
            ClientFrame::Prepare {
                version,
                session_id,
                song,
                total,
                events,
                token: _,
            } => {
                assert_eq!(version, 1);
                assert_eq!(session_id, "session-1");
                assert_eq!(song, "dup.mid");
                assert_eq!(total, 1);
                assert_eq!(events[0].due_us, 0);
                assert_eq!(events[0].data.as_slice(), &[0x90, 60, 100]);
            }
            _ => panic!("expected prepare frame"),
        }
    }

    #[test]
    fn server_frame_serializes_protocol_type_names() {
        let frame = serde_json::to_value(ServerFrame::Prepared {
            session_id: "session-1",
            received: 1,
        })
        .expect("prepared frame should serialize");

        assert_eq!(frame["type"], "prepared");
        assert_eq!(frame["sessionId"], "session-1");
        assert_eq!(frame["received"], 1);
    }

    #[test]
    fn validate_prepare_rejects_system_reset_message() {
        let result = validate_prepare(
            PROTOCOL_VERSION,
            "reset-test".into(),
            "song.mid".into(),
            1,
            vec![ReliablePlaybackEvent {
                seq: 0,
                due_us: 0,
                data: smallvec::smallvec![0xFF],
            }],
        );
        let (session_id, message) = result.err().expect("0xFF must be rejected");
        assert_eq!(session_id.as_deref(), Some("reset-test"));
        assert!(message.contains("0xFF"));
    }

    #[test]
    fn token_peek_extracts_token_without_deserializing_events() {
        let payload = br#"{"type":"prepare","version":1,"sessionId":"s","song":"x","token":"secret","total":1,"events":[{"seq":"not-a-number"}]}"#;
        let peek: TokenPeek = serde_json::from_slice(payload).expect("token peek should parse");
        assert_eq!(peek.token.as_deref(), Some("secret"));
    }
}
