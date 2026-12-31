// SPDX-License-Identifier: MPL-2.0
//! The limits of the agent protocol's listeners (ADR-16022): how long a client may take to send
//! one request or to take one reply, how long it may idle, and how many clients may be connected.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use regia_ecs::prelude::{Resource, World, bevy_ecs};
use serde_json::{Value, json};

use crate::protocol::RpcError;
use crate::server::{self, ConnectionSlot, DeadlineStream};

/// The environment variable that names the WebSocket listener's port (ADR-16022): `0` takes any
/// free port. Naming a port prints the [`LISTENING_PREFIX`] line.
pub const AGENT_PORT_ENV: &str = "REGIA_AGENT_PORT";

/// What the one line an app with a named port prints on stdout starts with; one JSON object
/// follows: `url`, `port`, `pid` and `endpoint_file`.
pub const LISTENING_PREFIX: &str = "regia-agent-listening ";

/// The code a client over [`TransportLimits::max_connections`] is refused with.
pub const TOO_MANY_CONNECTIONS: &str = "too_many_connections";

/// The close reason of a connection that started a request and did not finish it in
/// [`TransportLimits::request_read`].
pub const REQUEST_READ_TIMEOUT: &str = "request_read_timeout";

/// The close reason of a connection that was silent for [`TransportLimits::idle`].
pub const IDLE_TIMEOUT: &str = "idle_timeout";

/// The log code of a connection whose client did not take a reply in
/// [`TransportLimits::reply_write`]; the client itself cannot be told.
pub const REPLY_WRITE_TIMEOUT: &str = "reply_write_timeout";

/// How long a last word to a client may take: the reason a connection closes, or the refusal of a
/// client over the cap.
pub(crate) const FAREWELL_TIMEOUT: Duration = Duration::from_secs(2);

/// Clients over the cap that are told why at once; more are closed without a word, so a flood
/// of connections cannot grow the thread count.
const MAX_REFUSALS_AT_ONCE: usize = 4;

/// The longest deadline that is armed. `Duration::MAX` and everything over ten years means "no
/// deadline", and adding it to an [`Instant`] must not overflow.
const NO_DEADLINE: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// The limits every connection of a listener runs under. The defaults suit a desktop and a
/// device reached through a port forward; a host that needs others passes them to
/// [`crate::server::start_with_limits`] or inserts an [`AgentTransport`] before
/// [`crate::AgentPlugin`] finishes.
///
/// `Duration::MAX` switches one deadline off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportLimits {
    /// The whole handshake, however its bytes arrive.
    pub handshake: Duration,
    /// One request, from its first byte to its last. The time the app takes to answer does not
    /// count.
    pub request_read: Duration,
    /// One reply, from the first byte written to the last. A client that stops reading is
    /// disconnected once the socket buffers are full and this has passed.
    pub reply_write: Duration,
    /// The time without a request or a WebSocket ping after which a connection is closed.
    pub idle: Duration,
    /// Connections open at once on one listener, counting those still in the handshake; at least 1.
    pub max_connections: usize,
}

impl Default for TransportLimits {
    fn default() -> Self {
        Self {
            handshake: server::HANDSHAKE_TIMEOUT,
            request_read: Duration::from_secs(60),
            reply_write: Duration::from_secs(60),
            idle: Duration::from_secs(30 * 60),
            max_connections: server::MAX_CONNECTIONS,
        }
    }
}

impl TransportLimits {
    /// The limits as `agent.transport` reports them: whole milliseconds, `null` for a deadline
    /// that is switched off.
    fn to_json(self) -> Value {
        let ms = |limit: Duration| (limit < NO_DEADLINE).then_some(limit.as_millis() as u64);
        json!({
            "handshake_ms": ms(self.handshake),
            "request_read_ms": ms(self.request_read),
            "reply_write_ms": ms(self.reply_write),
            "idle_ms": ms(self.idle),
            "max_connections": self.max_connections.max(1),
        })
    }
}

/// What a host asks of the agent server; insert it before [`crate::AgentPlugin`] finishes.
/// Without it the server takes a random port under the default [`TransportLimits`].
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AgentTransport {
    /// The WebSocket listener's loopback port; `Some(0)` takes any free one. A named port is
    /// printed on stdout once the server listens ([`LISTENING_PREFIX`]), and a port in use
    /// starts no server. `None` reads [`AGENT_PORT_ENV`], then takes a random port silently.
    /// A device dev launch names its own port and wins over both.
    pub port: Option<u16>,
    /// The limits of the WebSocket listener and of the local transport, each on its own.
    pub limits: TransportLimits,
}

impl AgentTransport {
    /// The port the host named here or, read through `var`, in [`AGENT_PORT_ENV`].
    ///
    /// # Errors
    ///
    /// The variable's text when it is not a port number.
    pub(crate) fn named_port(self, var: impl FnOnce(&str) -> Option<String>) -> Result<Option<u16>, String> {
        if self.port.is_some() {
            return Ok(self.port);
        }
        match var(AGENT_PORT_ENV) {
            Some(text) if !text.trim().is_empty() => text.trim().parse().map(Some).map_err(|_| text),
            _ => Ok(None),
        }
    }
}

/// The line an app with a named port prints: [`LISTENING_PREFIX`] and one JSON object, no newline
/// inside. `endpoint_file` is `None` when the discovery file could not be written.
pub(crate) fn listening_line(
    url: &str,
    port: u16,
    pid: u32,
    endpoint_file: Option<&std::path::Path>,
) -> String {
    let fields = json!({
        "url": url,
        "port": port,
        "pid": pid,
        "endpoint_file": endpoint_file.map(|path| path.display().to_string()),
    });
    format!("{LISTENING_PREFIX}{fields}")
}

/// The running listeners' limits and counters, for `agent.transport`.
#[derive(Resource, Clone, Debug)]
pub(crate) struct TransportStatus {
    pub(crate) limits: TransportLimits,
    pub(crate) url: String,
    pub(crate) port: u16,
    /// Whether the host or the environment named the port.
    pub(crate) port_named: bool,
    pub(crate) websocket: ListenerStats,
    /// The local transport's address and counters, where one runs.
    pub(crate) local: Option<(String, ListenerStats)>,
}

impl TransportStatus {
    /// The result of `agent.transport`.
    pub(crate) fn to_json(&self) -> Value {
        let mut websocket = self.websocket.counts().to_json();
        websocket["url"] = json!(self.url);
        websocket["port"] = json!(self.port);
        websocket["port_named"] = json!(self.port_named);
        let local = self.local.as_ref().map(|(address, stats)| {
            let mut local = stats.counts().to_json();
            local["address"] = json!(address);
            local
        });
        json!({ "limits": self.limits.to_json(), "websocket": websocket, "local": local })
    }
}

/// `agent.transport`: the limits and counters of the listeners an agent client connects to.
/// `serving: false` in an app whose agent server did not start.
pub(crate) fn get(world: &World) -> Result<Value, RpcError> {
    let Some(status) = world.get_resource::<TransportStatus>() else {
        return Ok(json!({ "serving": false }));
    };
    let mut result = status.to_json();
    result["serving"] = json!(true);
    Ok(result)
}

/// What one listener has done since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenerCounts {
    /// Connections open now, counting those still in the handshake.
    pub open: usize,
    /// Connections that got a slot.
    pub accepted: u64,
    /// Connections refused because every slot was taken.
    pub refused: u64,
    /// Connections closed at the idle limit.
    pub idle_closed: u64,
    /// Connections closed for half a request.
    pub request_read_closed: u64,
    /// Connections closed because the client did not take a reply.
    pub reply_write_closed: u64,
}

impl ListenerCounts {
    fn to_json(self) -> Value {
        json!({
            "open": self.open,
            "accepted": self.accepted,
            "refused": self.refused,
            "idle_closed": self.idle_closed,
            "request_read_closed": self.request_read_closed,
            "reply_write_closed": self.reply_write_closed,
        })
    }
}

/// A listener's live counters; clones read the same ones.
#[derive(Clone, Debug, Default)]
pub struct ListenerStats(Arc<Counters>);

#[derive(Debug, Default)]
struct Counters {
    open: Arc<AtomicUsize>,
    accepted: AtomicU64,
    refused: AtomicU64,
    idle_closed: AtomicU64,
    request_read_closed: AtomicU64,
    reply_write_closed: AtomicU64,
}

impl ListenerStats {
    /// The counters now.
    #[must_use]
    pub fn counts(&self) -> ListenerCounts {
        let counters = &self.0;
        ListenerCounts {
            open: counters.open.load(Ordering::Acquire),
            accepted: counters.accepted.load(Ordering::Relaxed),
            refused: counters.refused.load(Ordering::Relaxed),
            idle_closed: counters.idle_closed.load(Ordering::Relaxed),
            request_read_closed: counters.request_read_closed.load(Ordering::Relaxed),
            reply_write_closed: counters.reply_write_closed.load(Ordering::Relaxed),
        }
    }

    /// Counts and logs a connection that ran out of time.
    pub(crate) fn expired(&self, expired: Expired, peer: &str) {
        let counter = match expired {
            Expired::Idle => &self.0.idle_closed,
            Expired::Request => &self.0.request_read_closed,
            Expired::Reply => &self.0.reply_write_closed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        let code = expired.code();
        // An idle client is ordinary; the other two are a client that stopped mid-message.
        if expired == Expired::Idle {
            tracing::info!(target: "regia_agent", code, "agent client closed ({peer}): {}", expired.why());
        } else {
            tracing::warn!(target: "regia_agent", code, "agent client closed ({peer}): {}", expired.why());
        }
    }
}

/// The deadline that ended a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expired {
    /// Nothing arrived for [`TransportLimits::idle`].
    Idle,
    /// A request was not whole within [`TransportLimits::request_read`].
    Request,
    /// The client did not take a reply within [`TransportLimits::reply_write`].
    Reply,
}

impl Expired {
    /// The stable code: the WebSocket close reason, and the log's `code`.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Idle => IDLE_TIMEOUT,
            Self::Request => REQUEST_READ_TIMEOUT,
            Self::Reply => REPLY_WRITE_TIMEOUT,
        }
    }

    /// The sentence beside the code.
    pub(crate) fn why(self) -> &'static str {
        match self {
            Self::Idle => "no request arrived within the idle limit",
            Self::Request => "a request was started and not finished within the read deadline",
            Self::Reply => "the client did not take a reply within the write deadline",
        }
    }
}

/// What one listener's connections share: the limits, the project's fast-quit policy and the
/// counters.
#[derive(Clone, Debug)]
pub(crate) struct ListenerRules {
    pub(crate) limits: TransportLimits,
    /// `false` when `.regia/agent.toml` is read-only or omits `play` (ADR-14627).
    pub(crate) allow_fast_quit: bool,
    /// Whether local clients are the project's assistant and take its seat.
    pub(crate) assistant: bool,
    pub(crate) stats: ListenerStats,
    refusing: Arc<AtomicUsize>,
}

impl ListenerRules {
    pub(crate) fn new(limits: TransportLimits, allow_fast_quit: bool) -> Self {
        Self {
            limits,
            allow_fast_quit,
            assistant: false,
            stats: ListenerStats::default(),
            refusing: Arc::default(),
        }
    }

    /// The rules of a listener whose clients take the project's assistant seat; no fast quit.
    pub(crate) fn for_assistant(limits: TransportLimits) -> Self {
        let mut rules = Self::new(limits, false);
        rules.assistant = true;
        rules
    }

    /// Takes a connection slot, or counts and logs a refusal of the `what` connection.
    pub(crate) fn admit(&self, what: &str) -> Option<ConnectionSlot> {
        let max = self.limits.max_connections.max(1);
        let slot = ConnectionSlot::take_up_to(&self.stats.0.open, max);
        let counter = if slot.is_some() {
            &self.stats.0.accepted
        } else {
            tracing::warn!(target: "regia_agent", code = TOO_MANY_CONNECTIONS, "{what} connection refused: {max} already open");
            &self.stats.0.refused
        };
        counter.fetch_add(1, Ordering::Relaxed);
        slot
    }

    /// Runs `tell`, which answers a refused client, on a short-lived thread so the accept loop
    /// never waits for that client. At most [`MAX_REFUSALS_AT_ONCE`] run at once; over that
    /// `tell` is dropped, and the connection it owns closes.
    pub(crate) fn refuse(&self, tell: impl FnOnce(&str) + Send + 'static) {
        let Some(slot) = ConnectionSlot::take_up_to(&self.refusing, MAX_REFUSALS_AT_ONCE) else {
            return;
        };
        let why = over_cap_message(self.limits.max_connections.max(1));
        let spawned = std::thread::Builder::new()
            .name("regia-agent-refuse".into())
            .spawn(move || {
                let _slot = slot;
                tell(&why);
            });
        if let Err(err) = spawned {
            tracing::warn!(target: "regia_agent", "cannot start a refusal thread: {err}");
        }
    }
}

/// What a client over the cap is told beside [`TOO_MANY_CONNECTIONS`].
pub(crate) fn over_cap_message(max: usize) -> String {
    format!("{max} connections are open, the limit of this listener; close one and connect again")
}

/// `limit` after `now`.
pub(crate) fn deadline_after(now: Instant, limit: Duration) -> Instant {
    now + limit.min(NO_DEADLINE)
}

/// The time left until `deadline`, or [`io::ErrorKind::TimedOut`] once it has passed.
pub(crate) fn time_left(deadline: Instant, now: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(now);
    if left.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(left)
}

/// Whether `err` is a socket timeout: `WouldBlock` on Unix, `TimedOut` on Windows.
pub(crate) fn is_timeout(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

/// Follows the frame boundaries of a WebSocket byte stream (RFC 6455 § 5.2) so the socket knows
/// whether a silent client is between requests or inside one. It validates nothing: tungstenite
/// reads the same bytes and refuses a malformed frame.
#[derive(Debug, Default)]
struct FrameTracker {
    header: [u8; 14],
    /// Header bytes of the current frame so far; 0 between frames.
    have: usize,
    /// Payload bytes still to come once the header is whole.
    payload_left: Option<u64>,
    /// A fragmented message has started and its final frame has not ended.
    in_message: bool,
}

impl FrameTracker {
    /// Takes the next bytes of the stream. `true` when a whole message ended in them, or a
    /// control frame that was not inside a fragmented message: a ping must not extend the time a
    /// half-sent message has.
    fn feed(&mut self, mut bytes: &[u8]) -> bool {
        let mut ended = false;
        while let Some((&first, rest)) = bytes.split_first() {
            let left = match self.payload_left {
                Some(left) => {
                    let taken = left.min(bytes.len() as u64);
                    bytes = &bytes[taken as usize..];
                    left - taken
                }
                None => {
                    self.header[self.have] = first;
                    self.have += 1;
                    bytes = rest;
                    if self.have < header_len(&self.header[..self.have]) {
                        continue;
                    }
                    payload_len(&self.header)
                }
            };
            self.payload_left = Some(left);
            if left == 0 {
                ended |= self.end_frame();
            }
        }
        ended
    }

    /// Ends the current frame; whether a unit ended with it.
    fn end_frame(&mut self) -> bool {
        let (fin, control) = (self.header[0] & 0x80 != 0, self.header[0] & 0x08 != 0);
        if !control {
            self.in_message = !fin;
        }
        self.have = 0;
        self.payload_left = None;
        !self.in_message
    }

    /// Whether the stream is inside a frame or a fragmented message.
    fn inside(&self) -> bool {
        self.have > 0 || self.in_message
    }
}

/// The length of the frame header that starts with `head`; 2 until both fixed bytes are there.
fn header_len(head: &[u8]) -> usize {
    let Some(second) = head.get(1) else {
        return 2;
    };
    let extended = match second & 0x7f {
        126 => 2,
        127 => 8,
        _ => 0,
    };
    2 + extended + if second & 0x80 != 0 { 4 } else { 0 }
}

/// The payload length a whole frame `header` announces.
fn payload_len(header: &[u8; 14]) -> u64 {
    let [_, second, a, b, c, d, e, f, g, h, ..] = *header;
    match second & 0x7f {
        126 => u64::from(u16::from_be_bytes([a, b])),
        127 => u64::from_be_bytes([a, b, c, d, e, f, g, h]),
        short => u64::from(short),
    }
}

/// Which deadline the reads of an authenticated connection run under, and when it passes. It
/// starts at a read, not when the last one ended, so the time the app takes to answer counts
/// toward neither the idle limit nor the request's deadline.
#[derive(Debug)]
struct ReadClock {
    limits: TransportLimits,
    frames: FrameTracker,
    armed: Option<(Expired, Instant)>,
}

impl ReadClock {
    /// The deadline of a read at `now`.
    fn deadline(&mut self, now: Instant) -> (Expired, Instant) {
        let (phase, limit) = if self.frames.inside() {
            (Expired::Request, self.limits.request_read)
        } else {
            (Expired::Idle, self.limits.idle)
        };
        match self.armed {
            Some(armed) if armed.0 == phase => armed,
            _ => *self.armed.insert((phase, deadline_after(now, limit))),
        }
    }

    /// Takes what a read returned.
    fn took(&mut self, bytes: &[u8]) {
        if self.frames.feed(bytes) {
            self.armed = None;
        }
    }
}

/// A WebSocket connection's socket under the [`TransportLimits`]: the handshake's deadline first,
/// then, once [`Self::authenticated`], the idle limit, the request read deadline and the reply
/// write deadline, each over the whole of what it covers and not per system call.
pub(crate) struct LimitedStream {
    handshake: DeadlineStream,
    clock: ReadClock,
    /// When the reply being written must be gone; `None` until its first byte.
    reply_deadline: Option<Instant>,
    reply_limit: Duration,
    expired: Option<Expired>,
}

impl LimitedStream {
    pub(crate) fn new(stream: TcpStream, limits: &TransportLimits) -> Self {
        Self {
            handshake: DeadlineStream::new(stream, limits.handshake),
            clock: ReadClock {
                limits: *limits,
                frames: FrameTracker::default(),
                armed: None,
            },
            reply_deadline: None,
            reply_limit: limits.reply_write,
            expired: None,
        }
    }

    /// Ends the handshake: reads and writes run under the connection's limits from here on.
    pub(crate) fn authenticated(&mut self) -> io::Result<()> {
        self.handshake.end_handshake()
    }

    /// The socket itself, for a handle that can close it.
    pub(crate) fn socket(&self) -> &TcpStream {
        self.handshake.socket()
    }

    /// Starts a new reply: the write deadline counts from its first byte.
    pub(crate) fn start_reply(&mut self) {
        self.reply_deadline = None;
    }

    /// The deadline that ended the connection, if one did; from here on a write gets
    /// [`FAREWELL_TIMEOUT`].
    pub(crate) fn take_expired(&mut self) -> Option<Expired> {
        self.reply_limit = FAREWELL_TIMEOUT;
        self.reply_deadline = None;
        self.expired.take()
    }

    /// Notes `phase` as what ended the connection. The error is `TimedOut` on every platform:
    /// tungstenite takes `WouldBlock` from a flush as "try again" and would write on.
    fn expire(&mut self, phase: Expired) -> io::Error {
        self.expired = Some(phase);
        io::ErrorKind::TimedOut.into()
    }
}

impl Read for LimitedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.handshake.deadline().is_some() {
            return self.handshake.read(buf);
        }
        self.reply_deadline = None;
        let now = Instant::now();
        let (phase, deadline) = self.clock.deadline(now);
        let Ok(left) = time_left(deadline, now) else {
            return Err(self.expire(phase));
        };
        self.handshake.socket().set_read_timeout(Some(left))?;
        match self.handshake.socket_mut().read(buf) {
            Ok(n) => {
                self.clock.took(&buf[..n]);
                Ok(n)
            }
            Err(err) if is_timeout(&err) => Err(self.expire(phase)),
            Err(err) => Err(err),
        }
    }
}

impl Write for LimitedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let now = Instant::now();
        let deadline = match self.handshake.deadline() {
            Some(deadline) => deadline,
            None => *self
                .reply_deadline
                .get_or_insert_with(|| deadline_after(now, self.reply_limit)),
        };
        let Ok(left) = time_left(deadline, now) else {
            return Err(self.expire(Expired::Reply));
        };
        self.handshake.socket().set_write_timeout(Some(left))?;
        match self.handshake.socket_mut().write(buf) {
            Err(err) if is_timeout(&err) => Err(self.expire(Expired::Reply)),
            other => other,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.handshake.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One client frame: the mask key is zero, so the payload is on the wire as given.
    fn frame(first: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![first];
        match payload.len() {
            n @ 0..=125 => out.push(0x80 | n as u8),
            n @ 126..=0xffff => {
                out.push(0x80 | 126);
                out.extend((n as u16).to_be_bytes());
            }
            n => {
                out.push(0x80 | 127);
                out.extend((n as u64).to_be_bytes());
            }
        }
        out.extend([0; 4]);
        out.extend(payload);
        out
    }

    const TEXT: u8 = 0x81;
    const TEXT_PART: u8 = 0x01;
    const LAST_PART: u8 = 0x80;
    const PING: u8 = 0x89;

    /// Every length form, cut at every byte: the tracker is inside from the first byte to the
    /// last, and a message ends exactly once.
    #[test]
    fn the_tracker_finds_the_end_of_a_frame_however_it_is_cut() {
        for len in [0, 1, 125, 126, 70_000] {
            let bytes = frame(TEXT, &vec![b'x'; len]);
            for cut in (1..bytes.len()).filter(|cut| *cut < 20 || *cut == bytes.len() - 1) {
                let mut tracker = FrameTracker::default();
                assert!(!tracker.feed(&bytes[..cut]), "{len} bytes cut at {cut}");
                assert!(tracker.inside(), "{len} bytes cut at {cut}");
                assert!(tracker.feed(&bytes[cut..]), "{len} bytes cut at {cut}");
                assert!(!tracker.inside(), "{len} bytes cut at {cut}");
            }
        }
    }

    /// A whole message and the start of the next one in a single read: one ended, and the
    /// stream is inside the next.
    #[test]
    fn a_read_can_end_one_message_and_start_the_next() {
        let mut bytes = frame(TEXT, b"{}");
        bytes.extend(&frame(TEXT, b"{}")[..3]);
        let mut tracker = FrameTracker::default();
        assert!(tracker.feed(&bytes));
        assert!(tracker.inside());
    }

    fn clock(idle: u64, request_read: u64) -> ReadClock {
        ReadClock {
            limits: TransportLimits {
                idle: Duration::from_secs(idle),
                request_read: Duration::from_secs(request_read),
                ..TransportLimits::default()
            },
            frames: FrameTracker::default(),
            armed: None,
        }
    }

    /// A client that sends one byte per second never moves its request's deadline.
    #[test]
    fn a_trickled_request_keeps_its_first_deadline() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = clock(100, 10);
        assert_eq!(clock.deadline(at(0)), (Expired::Idle, at(100)));
        for (second, byte) in frame(TEXT, b"{\"jsonrpc\"").iter().enumerate().take(9) {
            clock.took(&[*byte]);
            assert_eq!(clock.deadline(at(1 + second as u64)), (Expired::Request, at(11)));
        }
    }

    /// A fragmented message has one deadline over all its frames, and a ping between them does
    /// not extend it.
    #[test]
    fn a_ping_inside_a_fragmented_message_does_not_extend_its_deadline() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = clock(100, 10);
        clock.took(&frame(TEXT_PART, b"{"));
        assert_eq!(clock.deadline(at(0)), (Expired::Request, at(10)));
        clock.took(&frame(PING, b""));
        assert_eq!(clock.deadline(at(5)), (Expired::Request, at(10)));
        clock.took(&frame(LAST_PART, b"}"));
        assert_eq!(clock.deadline(at(6)), (Expired::Idle, at(106)));
    }

    /// A ping between requests is a sign of life: the idle time starts again.
    #[test]
    fn a_ping_between_requests_restarts_the_idle_time() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = clock(100, 10);
        assert_eq!(clock.deadline(at(0)).1, at(100));
        clock.took(&frame(PING, b"hi"));
        assert_eq!(clock.deadline(at(40)), (Expired::Idle, at(140)));
    }

    /// The idle time counts from the first read after an answer, however long that answer took.
    #[test]
    fn the_time_an_answer_takes_is_not_idle_time() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = clock(100, 10);
        clock.deadline(at(0));
        clock.took(&frame(TEXT, b"{}"));
        assert_eq!(clock.deadline(at(5000)), (Expired::Idle, at(5100)));
    }

    /// `Duration::MAX` arms no reachable deadline, does not overflow, and is reported as `null`.
    #[test]
    fn a_deadline_can_be_switched_off() {
        let now = Instant::now();
        assert!(deadline_after(now, Duration::MAX) >= now + NO_DEADLINE);
        let limits = TransportLimits {
            idle: Duration::MAX,
            ..TransportLimits::default()
        };
        assert_eq!(limits.to_json()["idle_ms"], Value::Null);
        assert_eq!(limits.to_json()["handshake_ms"], json!(2_000));
    }

    #[test]
    fn the_host_names_the_port_before_the_environment() {
        let host = |port| AgentTransport {
            port,
            ..AgentTransport::default()
        };
        let var = |text: &'static str| move |_: &str| Some(text.to_owned());
        assert_eq!(host(Some(7000)).named_port(var("8000")), Ok(Some(7000)));
        assert_eq!(host(None).named_port(var("8000")), Ok(Some(8000)));
        assert_eq!(host(None).named_port(var("0")), Ok(Some(0)));
        assert_eq!(host(None).named_port(var("")), Ok(None));
        assert_eq!(host(None).named_port(|_| None), Ok(None));
        for bad in ["65536", "-1", "any"] {
            assert_eq!(host(None).named_port(var(bad)), Err(bad.to_owned()));
        }
    }

    /// One line whatever the path holds, and the JSON reads back.
    #[test]
    fn the_listening_line_is_one_line_of_json() {
        let path = std::path::Path::new("/a b/new\nline/endpoint.json");
        let line = listening_line("ws://127.0.0.1:7", 7, 42, Some(path));
        assert_eq!(line.lines().count(), 1, "{line}");
        let fields: Value =
            serde_json::from_str(line.strip_prefix(LISTENING_PREFIX).expect("prefix")).expect("JSON");
        assert_eq!(fields["endpoint_file"], json!("/a b/new\nline/endpoint.json"));
        assert_eq!((&fields["port"], &fields["pid"]), (&json!(7), &json!(42)));
        assert!(listening_line("u", 1, 1, None).contains(r#""endpoint_file":null"#));
    }

    /// `agent.transport` reads the live counters, and says so when no server runs.
    #[test]
    fn the_method_reports_the_live_counters() {
        let mut world = World::new();
        assert_eq!(get(&world).expect("no server"), json!({ "serving": false }));

        let limits = TransportLimits {
            max_connections: 1,
            ..TransportLimits::default()
        };
        let rules = ListenerRules::new(limits, true);
        world.insert_resource(TransportStatus {
            limits,
            url: "ws://127.0.0.1:7".into(),
            port: 7,
            port_named: true,
            websocket: rules.stats.clone(),
            local: None,
        });
        let slot = rules.admit("test").expect("the first client");
        assert!(rules.admit("test").is_none(), "over the cap");
        rules.stats.expired(Expired::Idle, "test");
        let status = get(&world).expect("a server");
        assert_eq!(status["serving"], json!(true));
        assert_eq!(status["limits"]["max_connections"], json!(1));
        assert_eq!(status["local"], Value::Null);
        assert_eq!(
            status["websocket"],
            json!({
                "open": 1, "accepted": 1, "refused": 1, "idle_closed": 1,
                "request_read_closed": 0, "reply_write_closed": 0,
                "url": "ws://127.0.0.1:7", "port": 7, "port_named": true,
            })
        );
        drop(slot);
        assert_eq!(get(&world).expect("a server")["websocket"]["open"], json!(0));
    }

    /// Only a few refused clients are answered at once, and a finished answer frees its place.
    #[test]
    fn refusals_run_on_a_bounded_number_of_threads() {
        let rules = ListenerRules::new(TransportLimits::default(), true);
        let (told_tx, told) = crossbeam_channel::unbounded();
        let (go_tx, go) = crossbeam_channel::unbounded::<()>();
        for _ in 0..MAX_REFUSALS_AT_ONCE + 3 {
            let (told_tx, go) = (told_tx.clone(), go.clone());
            rules.refuse(move |why| {
                let _ = told_tx.send(why.to_owned());
                let _ = go.recv();
            });
        }
        drop(told_tx);
        drop(go_tx); // every answer running now may end
        let told: Vec<String> = told.iter().collect();
        assert_eq!(told.len(), MAX_REFUSALS_AT_ONCE);
        assert!(told[0].starts_with("16 connections are open"), "{}", told[0]);
    }
}
