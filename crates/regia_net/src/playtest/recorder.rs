// SPDX-License-Identifier: MPL-2.0
//! The three recorders: [`ServerRecorder`], [`RelayRecorder`] and [`ClientRecorder`].
//!
//! Each one is fed by its host: per tick or per frame a timing (a push into a small buffer), once
//! a second the per-peer or per-session counters, and events as they happen. A recorder only
//! reads what it is given, so turning it on changes no simulation state and no wire byte. The
//! host keeps it in an `Option`; `None` costs nothing.

use std::net::SocketAddr;

use super::format::{
    ClientRow, ClientSecond, EventKind, EventRecord, Record, RelaySecond, RelaySessionRow, Role, ServerSecond,
};
use super::ring::{RingConfig, RingWriter};

/// Length of one row, milliseconds.
pub const ROW_MS: u64 = 1000;
/// Most per-session rows a relay second keeps (the busiest by bytes).
pub const MAX_RELAY_SESSION_ROWS: usize = 32;
/// Most bytes of a [`EventKind::Mark`] text or a reason code; longer text is cut at a char boundary.
pub const MAX_NOTE_BYTES: usize = 256;
/// Most timings one row keeps (a 1 kHz tick or frame rate fits); older ones are dropped.
const MAX_TIMINGS: usize = 1024;

/// Hashes addresses and session ids with a secret per-process key, so files never hold an address
/// in clear and a hash cannot be reversed by trying every IPv4 address: the key is never written.
/// Two recorders built from the same [`AddrHasher`] (or the same explicit key) give the same hash
/// for the same address, so a server's and a relay's files can be joined.
#[derive(Clone)]
pub struct AddrHasher {
    key: [u8; 32],
}

impl std::fmt::Debug for AddrHasher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AddrHasher(..)")
    }
}

impl AddrHasher {
    /// A hasher with a fresh random key from the operating system (falling back to a key derived
    /// from the time and process id when the OS source fails).
    pub fn random() -> Self {
        let key = crate::crypto::os_random::<32>().unwrap_or_else(|| {
            let mut h = blake3::Hasher::new_derive_key("regia_net playtest fallback key v1");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            h.update(&now.to_le_bytes());
            h.update(&std::process::id().to_le_bytes());
            *h.finalize().as_bytes()
        });
        Self { key }
    }

    /// A hasher with an operator-chosen secret, so several processes hash alike. The secret is
    /// stretched through a keyed derivation and never written to a file.
    pub fn with_secret(secret: &[u8]) -> Self {
        let mut h = blake3::Hasher::new_derive_key("regia_net playtest addr key v1");
        h.update(secret);
        Self {
            key: *h.finalize().as_bytes(),
        }
    }

    /// The hash of arbitrary bytes; never `0` (which means "unknown" in a row).
    pub fn hash_bytes(&self, bytes: &[u8]) -> u64 {
        let out = blake3::keyed_hash(&self.key, bytes);
        let mut b = [0u8; 8];
        b.copy_from_slice(&out.as_bytes()[..8]);
        u64::from_le_bytes(b).max(1)
    }

    /// The hash of an address (IP and port).
    pub fn hash_addr(&self, addr: SocketAddr) -> u64 {
        self.hash_bytes(addr.to_string().as_bytes())
    }

    /// The hash of an address written as text; `0` for an empty or `redacted` string.
    pub fn hash_addr_text(&self, addr: &str) -> u64 {
        if addr.is_empty() || addr == "redacted" {
            0
        } else {
            self.hash_bytes(addr.as_bytes())
        }
    }
}

/// Cuts `text` to [`MAX_NOTE_BYTES`] at a char boundary.
pub fn clip_note(text: &str) -> String {
    if text.len() <= MAX_NOTE_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_NOTE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// p50, p95 and max of `v` (sorted in place); zeros when empty.
fn spread(v: &mut [f32]) -> (f32, f32, f32) {
    if v.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    v.sort_unstable_by(f32::total_cmp);
    let at = |p: usize| v[(v.len() - 1) * p / 100];
    (at(50), at(95), v[v.len() - 1])
}

fn push_capped(v: &mut Vec<f32>, x: f32) {
    if v.len() < MAX_TIMINGS {
        v.push(x);
    }
}

fn clip_event(kind: EventKind) -> EventKind {
    match kind {
        EventKind::Disconnect { peer, reason } => EventKind::Disconnect {
            peer,
            reason: clip_note(&reason),
        },
        EventKind::Kick { peer, reason } => EventKind::Kick {
            peer,
            reason: clip_note(&reason),
        },
        EventKind::Migration { reason } => EventKind::Migration {
            reason: clip_note(&reason),
        },
        EventKind::RelayClose { session_hash, reason } => EventKind::RelayClose {
            session_hash,
            reason: clip_note(&reason),
        },
        EventKind::Mark { text } => EventKind::Mark {
            text: clip_note(&text),
        },
        EventKind::Refused { reason } => EventKind::Refused {
            reason: clip_note(&reason),
        },
        other => other,
    }
}

/// The parts every recorder shares: the ring, the clock origin and the row schedule.
#[derive(Debug)]
struct Core {
    ring: RingWriter,
    origin_ms: Option<u64>,
    next_row_ms: Option<u64>,
    events: u64,
}

impl Core {
    fn new(config: RingConfig, role: Role) -> Self {
        let run_id = config.run_id.unwrap_or_else(|| {
            crate::crypto::os_random::<8>().map_or_else(
                || {
                    let nanos = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_nanos());
                    (nanos as u64) ^ (u64::from(std::process::id()) << 32)
                },
                u64::from_le_bytes,
            )
        });
        let start = config.start_unix_ms.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        });
        Self {
            ring: RingWriter::new(config, role, run_id, start),
            origin_ms: None,
            next_row_ms: None,
            events: 0,
        }
    }

    fn t(&mut self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(*self.origin_ms.get_or_insert(now_ms))
    }

    fn due(&self, now_ms: u64) -> bool {
        self.next_row_ms.is_none_or(|t| now_ms >= t)
    }

    /// Starts the schedule on the first call; `true` when a row is due now.
    fn take_due(&mut self, now_ms: u64) -> bool {
        let _ = self.t(now_ms);
        match self.next_row_ms {
            None => {
                self.next_row_ms = Some(now_ms + ROW_MS);
                false
            }
            Some(t) if now_ms >= t => {
                // Catch up without writing empty rows for a stalled host: the next row is one
                // period from now.
                self.next_row_ms = Some(now_ms + ROW_MS);
                true
            }
            Some(_) => false,
        }
    }

    fn event(&mut self, now_ms: u64, kind: EventKind) {
        let t_ms = self.t(now_ms);
        self.ring.write(&Record::Event(EventRecord {
            t_ms,
            kind: clip_event(kind),
        }));
        self.events += 1;
    }
}

/// What a [`ServerRecorder`] reports about itself (agent `net.telemetry_status`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RecorderStatus {
    /// `server`, `relay` or `client`.
    pub role: String,
    /// The run id, hex.
    pub run_id: String,
    /// The folder.
    pub dir: String,
    /// Records written.
    pub records: u64,
    /// Events written.
    pub events: u64,
    /// Bytes written, headers included.
    pub bytes: u64,
    /// The files the run still keeps.
    pub files: Vec<String>,
    /// The IO error that stopped the writer, if any.
    pub error: Option<String>,
}

fn status_of(core: &Core, role: Role) -> RecorderStatus {
    RecorderStatus {
        role: role.name().to_owned(),
        run_id: format!("{:016x}", core.ring.run_id()),
        dir: core.ring.dir().display().to_string(),
        records: core.ring.records(),
        events: core.events,
        bytes: core.ring.bytes_total(),
        files: core
            .ring
            .files()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect(),
        error: core.ring.error().map(str::to_owned),
    }
}

/// One client's counters for a server second, as the host gathers them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientSample {
    /// The session's peer id.
    pub peer: u32,
    /// The address as text (hashed before it is written; `redacted` or empty when unknown).
    pub addr: String,
    /// Link quality.
    pub quality: crate::quality::PeerQuality,
    /// Receive rate from the client, bytes per second.
    pub recv_bps: u32,
    /// Age of the newest world update the client acknowledged, milliseconds (`None` when unknown).
    pub update_age_ms: Option<u32>,
    /// Send-queue depth (`None` when unknown).
    pub send_queue: Option<u32>,
}

impl From<&crate::stats::PeerSample> for ClientSample {
    fn from(p: &crate::stats::PeerSample) -> Self {
        Self {
            peer: p.peer,
            addr: p.addr.clone(),
            quality: p.quality,
            recv_bps: p.recv_bps,
            update_age_ms: None,
            send_queue: None,
        }
    }
}

/// Records a game server. See the module docs.
#[derive(Debug)]
pub struct ServerRecorder {
    core: Core,
    hasher: AddrHasher,
    tick_ms: Vec<f32>,
    overruns: u32,
    row: ServerSecond,
}

impl ServerRecorder {
    /// A recorder writing into `config` with a random address key.
    pub fn new(config: RingConfig) -> Self {
        Self::with_hasher(config, AddrHasher::random())
    }

    /// A recorder with a chosen address hasher.
    pub fn with_hasher(config: RingConfig, hasher: AddrHasher) -> Self {
        Self {
            core: Core::new(config, Role::Server),
            hasher,
            tick_ms: Vec::with_capacity(256),
            overruns: 0,
            row: ServerSecond::default(),
        }
    }

    /// The address hasher.
    pub fn hasher(&self) -> &AddrHasher {
        &self.hasher
    }

    /// Records one tick's step time; `overrun` when it took longer than the tick period.
    pub fn record_tick(&mut self, step_ms: f32, overrun: bool) {
        push_capped(&mut self.tick_ms, step_ms);
        self.overruns += u32::from(overrun);
    }

    /// Whether [`Self::record_second`] would write a row at `now_ms`, so the host gathers its
    /// client samples only then.
    pub fn due(&self, now_ms: u64) -> bool {
        self.core.due(now_ms)
    }

    /// Writes the row for the second ending at `now_ms` when one is due (the first call starts
    /// the schedule); `true` when a row was written.
    pub fn record_second(&mut self, now_ms: u64, clients: &[ClientSample]) -> bool {
        if !self.core.take_due(now_ms) {
            return false;
        }
        let ticks = u32::try_from(self.tick_ms.len()).unwrap_or(u32::MAX);
        let (p50, p95, max) = spread(&mut self.tick_ms);
        self.tick_ms.clear();
        let row = &mut self.row;
        row.t_ms = self.core.t(now_ms);
        row.ticks = ticks;
        row.tick_ms_p50 = p50;
        row.tick_ms_p95 = p95;
        row.tick_ms_max = max;
        row.overruns = std::mem::take(&mut self.overruns);
        row.clients.clear();
        row.clients.extend(clients.iter().map(|c| ClientRow {
            peer: c.peer,
            addr_hash: self.hasher.hash_addr_text(&c.addr),
            rtt_ms: c.quality.rtt_ms,
            rtt_p95_ms: c.quality.rtt_p95_ms,
            jitter_ms: c.quality.jitter_ms,
            loss_out: c.quality.loss_out,
            loss_in: c.quality.loss_recv,
            bytes_in: c.recv_bps,
            bytes_out: c.quality.sent_bps,
            update_age_ms: c.update_age_ms.unwrap_or(u32::MAX),
            queue_delay_ms: c.quality.queue_delay_ms,
            send_queue: c.send_queue.unwrap_or(0),
            inputs_late: c.quality.inputs_late,
        }));
        let record = Record::Server(std::mem::take(&mut self.row));
        self.core.ring.write(&record);
        if let Record::Server(row) = record {
            self.row = row;
        }
        self.core.ring.flush();
        true
    }

    /// Records an event at `now_ms`. Reason and mark text longer than [`MAX_NOTE_BYTES`] is cut.
    pub fn record_event(&mut self, now_ms: u64, kind: EventKind) {
        self.core.event(now_ms, kind);
    }

    /// A connect event, hashing `addr`.
    pub fn record_connect(&mut self, now_ms: u64, peer: u32, addr: &str) {
        let addr_hash = self.hasher.hash_addr_text(addr);
        self.core.event(now_ms, EventKind::Connect { peer, addr_hash });
    }

    /// Pushes buffered bytes to the operating system.
    pub fn flush(&mut self) {
        self.core.ring.flush();
    }

    /// The recorder's status.
    pub fn status(&self) -> RecorderStatus {
        status_of(&self.core, Role::Server)
    }
}

/// One relay session's counters for a relay second.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RelaySessionSample {
    /// The session's id or address pair as bytes (hashed before it is written).
    pub key: Vec<u8>,
    /// Bytes forwarded since the last row.
    pub bytes: u64,
    /// Datagrams forwarded since the last row.
    pub packets: u32,
    /// Datagrams dropped since the last row.
    pub drops: u32,
}

/// Records a relay. See the module docs.
#[derive(Debug)]
pub struct RelayRecorder {
    core: Core,
    hasher: AddrHasher,
}

impl RelayRecorder {
    /// A recorder writing into `config` with a random key.
    pub fn new(config: RingConfig) -> Self {
        Self::with_hasher(config, AddrHasher::random())
    }

    /// A recorder with a chosen hasher.
    pub fn with_hasher(config: RingConfig, hasher: AddrHasher) -> Self {
        Self {
            core: Core::new(config, Role::Relay),
            hasher,
        }
    }

    /// The hasher.
    pub fn hasher(&self) -> &AddrHasher {
        &self.hasher
    }

    /// Whether a row is due at `now_ms`.
    pub fn due(&self, now_ms: u64) -> bool {
        self.core.due(now_ms)
    }

    /// Writes the row for the second ending at `now_ms` when one is due. `drops_unattributed`
    /// counts drops that belong to no session (unknown session, rate limit before lookup).
    pub fn record_second(
        &mut self,
        now_ms: u64,
        open_sessions: u32,
        sessions: &[RelaySessionSample],
        drops_unattributed: u32,
    ) -> bool {
        if !self.core.take_due(now_ms) {
            return false;
        }
        let mut row = RelaySecond {
            t_ms: self.core.t(now_ms),
            sessions: open_sessions,
            bytes_forwarded: sessions.iter().map(|s| s.bytes).sum(),
            packets_forwarded: sessions.iter().map(|s| u64::from(s.packets)).sum(),
            drops: sessions
                .iter()
                .fold(drops_unattributed, |a, s| a.saturating_add(s.drops)),
            top_sessions: Vec::new(),
        };
        let mut order: Vec<&RelaySessionSample> = sessions.iter().collect();
        order.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(b.drops.cmp(&a.drops)));
        row.top_sessions = order
            .into_iter()
            .take(MAX_RELAY_SESSION_ROWS)
            .map(|s| RelaySessionRow {
                session_hash: self.hasher.hash_bytes(&s.key),
                bytes: s.bytes,
                packets: s.packets,
                drops: s.drops,
            })
            .collect();
        self.core.ring.write(&Record::Relay(row));
        self.core.ring.flush();
        true
    }

    /// Records an event.
    pub fn record_event(&mut self, now_ms: u64, kind: EventKind) {
        self.core.event(now_ms, kind);
    }

    /// Records a session opening, hashing `key`.
    pub fn record_open(&mut self, now_ms: u64, key: &[u8]) {
        let session_hash = self.hasher.hash_bytes(key);
        self.core.event(now_ms, EventKind::RelayOpen { session_hash });
    }

    /// Records a session closing, hashing `key`.
    pub fn record_close(&mut self, now_ms: u64, key: &[u8], reason: &str) {
        let session_hash = self.hasher.hash_bytes(key);
        self.core.event(
            now_ms,
            EventKind::RelayClose {
                session_hash,
                reason: reason.to_owned(),
            },
        );
    }

    /// Pushes buffered bytes to the operating system.
    pub fn flush(&mut self) {
        self.core.ring.flush();
    }

    /// The recorder's status.
    pub fn status(&self) -> RecorderStatus {
        status_of(&self.core, Role::Relay)
    }
}

/// Records a game client. See the module docs.
#[derive(Debug)]
pub struct ClientRecorder {
    core: Core,
    frame_ms: Vec<f32>,
    corrections: u32,
    snaps: u32,
    rubber_bands: u32,
}

impl ClientRecorder {
    /// A recorder writing into `config`.
    pub fn new(config: RingConfig) -> Self {
        Self {
            core: Core::new(config, Role::Client),
            frame_ms: Vec::with_capacity(256),
            corrections: 0,
            snaps: 0,
            rubber_bands: 0,
        }
    }

    /// Records one frame's time.
    pub fn record_frame(&mut self, frame_ms: f32) {
        push_capped(&mut self.frame_ms, frame_ms);
    }

    /// Adds prediction counters since the last call: corrections, of which snaps (applied at
    /// once) and rubber-bands (smoothed over frames).
    pub fn record_corrections(&mut self, corrections: u32, snaps: u32, rubber_bands: u32) {
        self.corrections = self.corrections.saturating_add(corrections);
        self.snaps = self.snaps.saturating_add(snaps);
        self.rubber_bands = self.rubber_bands.saturating_add(rubber_bands);
    }

    /// Whether a row is due at `now_ms`.
    pub fn due(&self, now_ms: u64) -> bool {
        self.core.due(now_ms)
    }

    /// Writes the row for the second ending at `now_ms` when one is due; `link` is the link
    /// quality to the server (`None` before the client connects).
    pub fn record_second(&mut self, now_ms: u64, link: Option<&crate::quality::PeerQuality>) -> bool {
        if !self.core.take_due(now_ms) {
            return false;
        }
        let frames = u32::try_from(self.frame_ms.len()).unwrap_or(u32::MAX);
        let (p50, p95, max) = spread(&mut self.frame_ms);
        self.frame_ms.clear();
        let q = link.copied().unwrap_or_default();
        let row = ClientSecond {
            t_ms: self.core.t(now_ms),
            rtt_ms: q.rtt_ms,
            jitter_ms: q.jitter_ms,
            loss_out: q.loss_out,
            loss_in: q.loss_recv,
            corrections: std::mem::take(&mut self.corrections),
            snaps: std::mem::take(&mut self.snaps),
            rubber_bands: std::mem::take(&mut self.rubber_bands),
            frames,
            frame_ms_p50: p50,
            frame_ms_p95: p95,
            frame_ms_max: max,
        };
        self.core.ring.write(&Record::Client(row));
        self.core.ring.flush();
        true
    }

    /// Records an event.
    pub fn record_event(&mut self, now_ms: u64, kind: EventKind) {
        self.core.event(now_ms, kind);
    }

    /// Pushes buffered bytes to the operating system.
    pub fn flush(&mut self) {
        self.core.ring.flush();
    }

    /// The recorder's status.
    pub fn status(&self) -> RecorderStatus {
        status_of(&self.core, Role::Client)
    }
}
