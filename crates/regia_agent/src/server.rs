// SPDX-License-Identifier: MPL-2.0
//! The protocol server: a loopback WebSocket listener on its own thread (ADR-014). Each connection gets
//! a thread that authenticates the bearer token during the handshake, parses JSON-RPC requests and
//! forwards them to the main world through a channel; the world answers through a per-request channel.

use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use regia_ecs::prelude::{Resource, bevy_ecs};
use serde_json::Value;
use tungstenite::handshake::server::{ErrorResponse, Request as HttpRequest, Response as HttpResponse};
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::protocol::{CloseFrame, WebSocketConfig, frame::coding::CloseCode};
use tungstenite::{Message, accept_hdr_with_config};

use crate::frame_watch::{FrameClock, FrameWatch, Look, Stall};
use crate::json_depth;
use crate::protocol::{self, Request, Response, RpcError};
use crate::render_out::{BOARD_ANSWER_AFTER, RenderOutBoard};
use crate::scope::{ScopedInbound, ToolScope, ToolTokens};
use crate::transport::{
    Expired, FAREWELL_TIMEOUT, LimitedStream, ListenerRules, ListenerStats, TOO_MANY_CONNECTIONS,
    TransportLimits, deadline_after,
};

/// How long a connection waits for the engine to answer, unless the request asks for more
/// (`params.timeout_ms`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Most simultaneous connections (handshaking or connected); more are dropped before a thread starts.
pub const MAX_CONNECTIONS: usize = 16;

/// Most requests waiting for the world; a full inbox blocks the sending connection (backpressure).
pub const INBOX_CAPACITY: usize = 1024;

/// Most notifications (requests without an `id`) one connection may have queued for the world
/// at once. A notification gets no answer, so the connection used to read the next frame at
/// once: one client could fill the whole inbox with 1024 parsed messages of up to 32 MiB each.
/// Past this many, the connection waits for the oldest to be handled before it reads on
/// (audit-agent-sec Medium).
pub const MAX_QUEUED_NOTIFICATIONS: usize = 8;

/// How long a connection may take to complete the WebSocket handshake. A slot is taken before
/// the handshake, so without a deadline sixteen local sockets that never send the HTTP upgrade
/// held every slot and locked out the token holder (audit-agent-sec Medium).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

/// The most bytes either side reads before a WebSocket handshake is over (ADR-16903).
pub(crate) const MAX_HANDSHAKE_READ: usize = 1024 * 1024;

/// Largest WebSocket message and frame accepted. `MAX_FRAME_BYTES` is also the local
/// transport's per-frame cap (`crate::local`).
pub(crate) const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Most memory one request may take once parsed (128 MiB, four times the largest message), counted
/// as the parse builds it: 32 bytes per JSON value, the bytes of every string and key, and 32 more per
/// object entry. A message under the 32 MiB cap could still parse into about sixteen times its size
/// (`[0,0,0,...]` is two bytes of text per 32-byte value, audit review M2), so the parse stops at this
/// budget and answers `request_too_large` (ADR-2306). The largest call a contract allows (one million
/// numbers) takes about 32 MiB.
pub const MAX_PARSED_REQUEST_BYTES: usize = 4 * MAX_MESSAGE_BYTES;

/// The `data.code` of a request whose parse passed [`MAX_PARSED_REQUEST_BYTES`].
pub const REQUEST_TOO_LARGE: &str = "request_too_large";

/// Most abandoned requests remembered at once (see `abandon`); past it the oldest is forgotten
/// (and would run late, as every request did before).
const MAX_ABANDONED: usize = 4096;

/// Whether an unanswered fast quit may still end the process from a connection thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FastQuitClaim {
    /// Queued in the inbox; the app thread has not taken it yet.
    Pending,
    /// The app thread passed [`take_gone`] and owns handling the request (including its flush and
    /// hard deadline); a late connection timeout must not cut that flush short.
    Claimed,
}

/// Request abandonment and fast-quit claim state, guarded by one mutex so claiming in
/// `dispatch::skip_abandoned` and abandoning on timeout are mutually exclusive.
struct RequestTrackState {
    abandoned: Vec<(Sender<Response>, Gone)>,
    fast_quits: Vec<(Sender<Response>, FastQuitClaim)>,
}

impl RequestTrackState {
    const fn new() -> Self {
        Self {
            abandoned: Vec::new(),
            fast_quits: Vec::new(),
        }
    }

    fn push_abandoned(&mut self, reply: Sender<Response>, why: Gone) {
        if self.abandoned.len() >= MAX_ABANDONED {
            self.abandoned.remove(0);
        }
        self.abandoned.push((reply, why));
    }

    fn remove_fast_quit(&mut self, reply: &Sender<Response>) -> Option<FastQuitClaim> {
        let at = self
            .fast_quits
            .iter()
            .position(|(kept, _)| kept.same_channel(reply))?;
        Some(self.fast_quits.swap_remove(at).1)
    }
}

/// Reply channels of queued requests whose caller already got its answer from the connection
/// (F0006, no answer in time) or whose connection closed: the world must not run them when it
/// drains them later (the caller may have retried; a late `scene.spawn` would spawn twice,
/// audit-concurrency-1103 agent H1). Matched by channel identity (`Sender::same_channel`).
static REQUEST_STATE: std::sync::Mutex<RequestTrackState> = std::sync::Mutex::new(RequestTrackState::new());

/// Why a queued request's caller no longer waits for the world's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The connection answered `F0006` (no answer in time) or closed.
    TimedOut,
    /// The connection answered a `render.out_progress` from the progress board while the app
    /// thread was inside a render-out step (ADR-2582).
    AnsweredFromBoard,
    /// The connection answered `no_frame`: the app drew no frame (ADR-16903).
    NoFrame,
}

/// Marks the request answering on `reply` as given up by its caller.
pub(crate) fn abandon(reply: Sender<Response>) {
    give_up(reply, Gone::TimedOut);
}

/// Test-only: marks the request answering on `reply` as one the connection answered from the
/// progress board (ADR-2582), so a test can queue the skips a stalled render-out step leaves.
#[cfg(test)]
pub(crate) fn abandon_board_for_test(reply: Sender<Response>) {
    give_up(reply, Gone::AnsweredFromBoard);
}

fn give_up(reply: Sender<Response>, why: Gone) {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.remove_fast_quit(&reply);
    state.push_abandoned(reply, why);
}

/// Withdraws the request answering on `reply` because no frame comes, unless the app moved since
/// `stall` (ADR-16903). The clock is read under the lock [`take_gone`] takes, and dispatch marks the
/// clock before it calls that: either this sees the app moving, or dispatch sees the withdrawal.
fn withdraw_stalled(reply: &Sender<Response>, watch: &FrameWatch, stall: Stall) -> bool {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !watch.still_stalled(stall) {
        return false;
    }
    state.push_abandoned(reply.clone(), Gone::NoFrame);
    true
}

/// Records a queued fast-quit request before forwarding it so [`take_gone`] and
/// [`abandon_fast_quit_timeout`] coordinate atomically (ADR-14627).
pub(crate) fn track_fast_quit(reply: &Sender<Response>) {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if state.fast_quits.len() >= MAX_ABANDONED {
        state.fast_quits.remove(0);
    }
    state.fast_quits.push((reply.clone(), FastQuitClaim::Pending));
}

/// Removes fast-quit tracking once the request was answered or never queued.
pub(crate) fn clear_fast_quit(reply: &Sender<Response>) {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.remove_fast_quit(reply);
}

/// Pure decision for whether a timed-out fast quit may arm the exit watchdog: only when the app
/// thread never claimed it and no deliberate/fast exit flush has already begun (ADR-14627).
pub(crate) fn should_end_unanswered_fast_quit(claimed_by_app: bool, deliberate_exit_begun: bool) -> bool {
    !claimed_by_app && !deliberate_exit_begun
}

/// Atomically handles a connection timeout on a tracked fast-quit request. Returns `true` only
/// when the app thread never claimed it (and is now prevented from running it via `abandoned`)
/// and no deliberate exit is already finishing, so arming the 250 ms watchdog cannot cut a flush
/// short (ADR-14627).
pub(crate) fn abandon_fast_quit_timeout(reply: Sender<Response>) -> bool {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let claim = state.remove_fast_quit(&reply);
    let claimed_by_app = matches!(claim, Some(FastQuitClaim::Claimed));
    if !claimed_by_app {
        state.push_abandoned(reply, Gone::TimedOut);
    }
    matches!(claim, Some(FastQuitClaim::Pending))
        && should_end_unanswered_fast_quit(false, regia_platform::deliberate_exit_code().is_some())
}

/// Whether the request answering on `reply` was given up by its caller (a request the
/// connection already answered with F0006). Forgets it either way: each request is drained once.
pub(crate) fn take_abandoned(reply: &Sender<Response>) -> bool {
    take_gone(reply).is_some()
}

/// [`take_abandoned`] with the reason. If the request is a tracked fast quit that was not
/// abandoned, marks it claimed by the app thread under the same lock so a later connection
/// timeout cannot arm the 250 ms exit watchdog over its flush (ADR-14627).
pub(crate) fn take_gone(reply: &Sender<Response>) -> Option<Gone> {
    let mut state = REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(at) = state
        .abandoned
        .iter()
        .position(|(kept, _)| kept.same_channel(reply))
    {
        state.remove_fast_quit(reply);
        return Some(state.abandoned.swap_remove(at).1);
    }
    if let Some((_, claim)) = state
        .fast_quits
        .iter_mut()
        .find(|(kept, _)| kept.same_channel(reply))
    {
        *claim = FastQuitClaim::Claimed;
    }
    None
}

/// Whether the request answering on `reply` was given up by its caller, without forgetting it
/// or claiming it (the presenter's held queue asks before showing a call; the call is then
/// drained, audited and forgotten through [`take_gone`]).
pub(crate) fn is_gone(reply: &Sender<Response>) -> bool {
    REQUEST_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .abandoned
        .iter()
        .any(|(kept, _)| kept.same_channel(reply))
}

/// Counts a live connection; releases its slot on drop.
pub(crate) struct ConnectionSlot(Arc<AtomicUsize>);

impl ConnectionSlot {
    /// Takes a slot, or `None` when `MAX_CONNECTIONS` are in use.
    #[cfg(test)]
    pub(crate) fn take(live: &Arc<AtomicUsize>) -> Option<Self> {
        Self::take_up_to(live, MAX_CONNECTIONS)
    }

    /// Takes a slot, or `None` when `max` are in use.
    pub(crate) fn take_up_to(live: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        if live.fetch_add(1, Ordering::AcqRel) >= max {
            live.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self(Arc::clone(live)))
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A request on its way to the world, with the channel its answer goes back on.
pub struct Inbound {
    /// The request.
    pub request: Request,
    /// Where to send the response (dropped for notifications).
    pub reply: Sender<Response>,
}

struct ListenerState {
    listener: Option<TcpListener>,
    addr: SocketAddr,
    only_peer: Option<IpAddr>,
    sockets: Vec<std::sync::Weak<TcpStream>>,
    stopped: bool,
}

/// The live binding of a project listener, retained across application stages.
#[derive(Resource, Clone)]
pub struct ListenerBinding(Arc<std::sync::Mutex<ListenerState>>);

impl ListenerBinding {
    /// Most recently bound address, including a later loopback rebind.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .addr
    }

    /// Replaces a LAN listener with a loopback listener and closes its existing connections.
    /// A failed bind leaves the LAN listener closed.
    pub(crate) fn restrict_to_loopback(&self) -> std::io::Result<SocketAddr> {
        let mut state = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stopped {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "agent listener closed after a failed rebind",
            ));
        }
        if state.only_peer.is_none() && state.addr.ip().is_loopback() {
            return Ok(state.addr);
        }
        state.stopped = true;
        state.listener.take();
        for socket in state.sockets.drain(..).filter_map(|socket| socket.upgrade()) {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        let listener =
            TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, state.addr.port())).or_else(|err| {
                if err.kind() == std::io::ErrorKind::AddrInUse {
                    TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                } else {
                    Err(err)
                }
            })?;
        listener.set_nonblocking(true)?;
        state.addr = listener.local_addr()?;
        state.only_peer = None;
        state.listener = Some(listener);
        state.stopped = false;
        Ok(state.addr)
    }
}

/// A running server.
pub struct Server {
    /// Live listener control; insert into the world to apply project seat transitions.
    pub binding: ListenerBinding,
    /// Initial bound address (`127.0.0.1:<random port>`; a LAN address for [`start_lan`]).
    /// Use [`ListenerBinding::address`] after a project seat transition.
    pub addr: SocketAddr,
    /// Requests from all connections.
    pub inbox: Receiver<Inbound>,
    /// The render-out progress board the connections answer polls from while the app thread is
    /// inside a render-out step (ADR-2582); insert it into the world as a resource.
    pub progress: RenderOutBoard,
    /// The listener's live connection counters.
    pub stats: ListenerStats,
}

/// Binds `127.0.0.1:0` and starts accepting connections that present `token`.
pub fn start(token: String) -> std::io::Result<Server> {
    start_at(token, 0)
}

/// Binds `127.0.0.1:<port>` (`0`: a random port) and starts accepting connections that present
/// `token`. A device dev launch names its port so the editor can forward to it (ADR-8472).
pub fn start_at(token: String, port: u16) -> std::io::Result<Server> {
    start_at_with_rules(token, port, ListenerRules::new(TransportLimits::default(), true))
}

/// [`start_at`] with `limits` in place of the default [`TransportLimits`] (ADR-16022).
///
/// # Errors
///
/// The port cannot be bound, or the accept thread cannot start.
pub fn start_with_limits(token: String, port: u16, limits: TransportLimits) -> std::io::Result<Server> {
    start_at_with_rules(token, port, ListenerRules::new(limits, true))
}

/// [`start_at`] under `rules`: the limits and the project's fast-quit policy.
pub(crate) fn start_at_with_rules(token: String, port: u16, rules: ListenerRules) -> std::io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    serve_listener(listener, token, None, rules, None)
}

/// Starts the loopback listener with an assistant credential in `assistant_dir/assistant-token`.
/// The file is read at authentication, so setup connect may mint it while the app runs.
pub fn start_project(
    token: String,
    port: u16,
    allow_fast_quit: bool,
    assistant_dir: std::path::PathBuf,
) -> std::io::Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    serve_listener(
        listener,
        token,
        None,
        ListenerRules::new(TransportLimits::default(), allow_fast_quit),
        Some((
            assistant_dir.clone(),
            crate::automation::AutomationTokens::new(assistant_dir),
        )),
    )
}

pub(crate) fn start_project_grants(
    token: String,
    port: u16,
    host: Option<IpAddr>,
    rules: ListenerRules,
    dir: std::path::PathBuf,
    grants: crate::automation::AutomationTokens,
) -> std::io::Result<Server> {
    let address = match host {
        Some(host) => local_address_toward(host)?,
        None => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
    };
    let listener = TcpListener::bind((address, port))?;
    serve_listener(listener, token, host, rules, Some((dir, grants)))
}

/// The log code of a LAN connection from any peer but the dev host (spec 140 § 6.5).
pub const AGENT_PEER_REFUSED: &str = "agent_peer_refused";

/// The log code when a LAN listener saw no connection within [`LAN_FIRST_CONNECTION_WINDOW`]:
/// on iOS that is how a refused local network permission shows (spec 140 § 6.5).
pub const AGENT_LOCAL_NETWORK_DENIED: &str = "agent_local_network_denied";

/// How long a LAN listener waits for its first connection before it logs
/// [`AGENT_LOCAL_NETWORK_DENIED`].
pub const LAN_FIRST_CONNECTION_WINDOW: Duration = Duration::from_secs(30);

/// The log code when the agent listener was closed and bound again after a run of failed
/// accepts (ADR-10786): iOS invalidates a backgrounded app's listening socket, and every later
/// `accept` fails at once (`EBADF`, then `ECONNABORTED`).
pub const AGENT_LISTENER_REBOUND: &str = "agent_listener_rebound";

/// Failed accepts in a row after which an iOS listener is closed and bound again (ADR-10786). A
/// single aborted connection (`ECONNABORTED` for a peer that reset before `accept`) is normal and
/// stays far below this.
pub const ACCEPT_FAILURES_BEFORE_REBIND: u32 = 8;

/// The longest pause between failed accepts (ADR-10786).
pub const MAX_ACCEPT_PAUSE: Duration = Duration::from_secs(1);

/// The first pause after a failed accept; it doubles per failure up to [`MAX_ACCEPT_PAUSE`].
const FIRST_ACCEPT_PAUSE: Duration = Duration::from_millis(10);

/// What the accept loop does after a failed `accept`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcceptStep {
    /// Sleep `pause`, then accept again; `log` is set on the 1st, 2nd, 4th, 8th... failure so a
    /// dead socket cannot flood the log (it wrote 3.6 million lines in 30 s on an iPhone).
    Pause { pause: Duration, log: bool },
    /// Close the listener and bind its address again.
    Rebind,
}

/// The run of failed accepts (ADR-10786): exponential pauses, with rebinding on iOS only.
#[derive(Debug, Default)]
struct AcceptErrors {
    /// Failed accepts since the last success or rebind.
    streak: u32,
}

impl AcceptErrors {
    /// A connection was accepted, or the listener was bound again.
    fn on_ok(&mut self) {
        self.streak = 0;
    }

    /// An `accept` failed: the step to take.
    fn on_error(&mut self) -> AcceptStep {
        self.after_error(cfg!(target_os = "ios"))
    }

    /// Keep the platform policy explicit so the iOS recovery path is tested on every host.
    fn after_error(&mut self, ios: bool) -> AcceptStep {
        self.streak = self.streak.saturating_add(1);
        // Desktop/Android errors can be transient resource exhaustion on a healthy socket.
        // Retain that listener and its queued clients (ADR-10911).
        if ios && self.streak.is_multiple_of(ACCEPT_FAILURES_BEFORE_REBIND) {
            return AcceptStep::Rebind;
        }
        let doublings = (self.streak - 1).min(16);
        let pause = FIRST_ACCEPT_PAUSE
            .saturating_mul(1 << doublings)
            .min(MAX_ACCEPT_PAUSE);
        AcceptStep::Pause {
            pause,
            log: self.streak.is_power_of_two(),
        }
    }
}

/// The device dev listener (spec 140 § 6.5; iOS has no port forward): binds the local address
/// whose route reaches `host` on `port`, and accepts connections only from `host`, which must still
/// present `token`. Any other peer is closed before the handshake and logged as
/// [`AGENT_PEER_REFUSED`]. Only a dev launch that names its host starts one (dev builds only).
///
/// # Errors
///
/// No route to `host` (no local address found) or the bind failed.
pub fn start_lan(token: String, port: u16, host: IpAddr) -> std::io::Result<Server> {
    let rules = ListenerRules::new(TransportLimits::default(), true);
    start_lan_with_rules(token, port, host, rules)
}

/// [`start_lan`] under `rules`: the limits and the project's fast-quit policy.
pub(crate) fn start_lan_with_rules(
    token: String,
    port: u16,
    host: IpAddr,
    rules: ListenerRules,
) -> std::io::Result<Server> {
    let local = local_address_toward(host)?;
    let listener = TcpListener::bind((local, port))?;
    serve_listener(listener, token, Some(host), rules, None)
}

/// The local address the OS would send from to reach `host`: a connected UDP socket picks the
/// route without sending anything.
pub fn local_address_toward(host: IpAddr) -> std::io::Result<IpAddr> {
    let any: IpAddr = match host {
        IpAddr::V4(_) => std::net::Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => std::net::Ipv6Addr::UNSPECIFIED.into(),
    };
    let probe = UdpSocket::bind((any, 0))?;
    probe.connect((host, 9))?;
    Ok(probe.local_addr()?.ip())
}

/// Runs the master listener's accept loop on `listener`; with `only_peer`, a connection from
/// any other address is closed at once (the device dev listener, [`start_lan`]).
fn serve_listener(
    listener: TcpListener,
    token: String,
    only_peer: Option<IpAddr>,
    rules: ListenerRules,
    assistant_dir: Option<(std::path::PathBuf, crate::automation::AutomationTokens)>,
) -> std::io::Result<Server> {
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let binding = ListenerBinding(Arc::new(std::sync::Mutex::new(ListenerState {
        listener: Some(listener),
        addr,
        only_peer,
        sockets: Vec::new(),
        stopped: false,
    })));
    let serving_binding = binding.clone();
    let (tx, rx) = bounded(INBOX_CAPACITY);
    let stats = rules.stats.clone();
    let board = RenderOutBoard::default();
    let progress = board.clone();
    let seen = Arc::new(AtomicBool::new(false));
    if only_peer.is_some() {
        let seen = Arc::clone(&seen);
        // A hint only: the thread sleeps once and logs if nothing ever connected.
        let _ = std::thread::Builder::new()
            .name("regia-agent-lan-watch".into())
            .spawn(move || {
                std::thread::sleep(LAN_FIRST_CONNECTION_WINDOW);
                if !seen.load(Ordering::Acquire) {
                    tracing::warn!(
                        target: "regia_agent",
                        code = AGENT_LOCAL_NETWORK_DENIED,
                        "no connection reached the LAN agent listener on {addr} in {} s: if this is iOS, allow Local Network for the app (Settings > Privacy & Security > Local Network)",
                        LAN_FIRST_CONNECTION_WINDOW.as_secs()
                    );
                }
            });
    }
    std::thread::Builder::new()
        .name("regia-agent-accept".into())
        .spawn(move || {
            let mut errors = AcceptErrors::default();
            let mut bind_failures = 0u32;
            loop {
                let mut state = serving_binding.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.listener.is_none() {
                    if state.stopped { break; }
                    match TcpListener::bind(state.addr).and_then(|listener| { listener.set_nonblocking(true)?; Ok(listener) }) {
                        Ok(listener) => {
                            state.listener = Some(listener);
                            errors.on_ok();
                            bind_failures = 0;
                        }
                        Err(err) => {
                            bind_failures += 1;
                            if bind_failures.is_power_of_two() {
                                tracing::warn!(target: "regia_agent", "binding the agent listener again failed ({bind_failures} tries): {err}");
                            }
                            drop(state);
                            std::thread::sleep(MAX_ACCEPT_PAUSE);
                            continue;
                        }
                    }
                }
                let Some(listener) = state.listener.as_ref() else { break; };
                let accepted = listener.accept();
                let only_peer = state.only_peer;
                let stream = match accepted {
                    Ok((stream, _)) => {
                        if stream.set_nonblocking(false).is_err() { continue; }
                        errors.on_ok();
                        if let Ok(socket) = stream.try_clone() {
                            let socket = Arc::new(socket);
                            state.sockets.retain(|socket| socket.strong_count() != 0);
                            state.sockets.push(Arc::downgrade(&socket));
                            (stream, socket)
                        } else { continue; }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        drop(state);
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => {
                        let step = errors.on_error();
                        match step {
                            AcceptStep::Pause { pause, log } => {
                                if log { tracing::warn!(target: "regia_agent", "accept failed ({} in a row): {err}", errors.streak); }
                                drop(state);
                                std::thread::sleep(pause);
                            }
                            AcceptStep::Rebind => {
                                let addr = state.addr;
                                state.listener.take();
                                match TcpListener::bind(addr).and_then(|listener| { listener.set_nonblocking(true)?; Ok(listener) }) {
                                    Ok(listener) => {
                                        state.listener = Some(listener);
                                        errors.on_ok();
                                        bind_failures = 0;
                                        tracing::warn!(target: "regia_agent", code = AGENT_LISTENER_REBOUND, "agent listener on {addr} bound again");
                                    }
                                    Err(err) => {
                                        bind_failures += 1;
                                        tracing::warn!(target: "regia_agent", "binding the agent listener on {addr} again failed ({bind_failures} tries): {err}");
                                    }
                                }
                                drop(state);
                                std::thread::sleep(MAX_ACCEPT_PAUSE);
                            }
                        }
                        continue;
                    }
                };
                drop(state);
                let (stream, shutdown) = stream;
                if let Some(host) = only_peer {
                    let peer = stream.peer_addr().map(|a| a.ip());
                    if !peer.as_ref().is_ok_and(|ip| peer_matches(*ip, host)) {
                        tracing::warn!(
                            target: "regia_agent",
                            code = AGENT_PEER_REFUSED,
                            "LAN agent connection from {peer:?} refused: only {host} may connect"
                        );
                        continue; // dropping the socket closes it
                    }
                    seen.store(true, Ordering::Release);
                }
                let Some(slot) = rules.admit("agent") else {
                    rules.refuse(move |why| refuse_over_cap(stream, why));
                    continue;
                };
                let (tx, token, board) = (tx.clone(), token.clone(), board.clone());
                let rules = rules.clone();
                let assistant_dir = assistant_dir.clone();
                let spawned = std::thread::Builder::new().name("regia-agent-conn".into()).spawn(move || {
                    let _slot = slot;
                    let _shutdown = shutdown;
                    if let Some((path, grants)) = assistant_dir {
                        serve_with_rules(stream, &rules, Some(&board), Some(board.frames()), |req| {
                            if authorised(req, &token) { return Some((None, None)); }
                            if let Some(grant) = bearer(req).and_then(|token| grants.lookup(token)) {
                                return Some((None, Some(grant)));
                            }
                            crate::endpoint::read_assistant_token(&path).ok().filter(|t| !t.trim().is_empty() && authorised(req, t.trim())).map(|t| (Some(t.trim().to_owned()), None))
                        }, |_| false, |(_, grant)| if grant.is_some() { Admission::Dispatched } else { Admission::Project },
                        |(credential, grant), request, reply| {
                            if let Some(credential) = credential
                                && crate::endpoint::read_assistant_token(&path).ok().is_none_or(|t| t.trim() != credential) {
                                take_connection(&reply);
                                let _ = reply.send(Response::err(request.id.unwrap_or(Value::Null), crate::seat::error("seat_disconnected", "The assistant credential was removed or replaced")));
                                return Forwarded::Sent;
                            }
                            if let Some(grant) = grant { attach_grant(&reply, grant.clone()); }
                            queue_within(&tx, Inbound { request, reply }, grant.is_none().then_some(&board))
                        });
                    } else {
                        serve_connection_with_rules(stream, &token, &tx, Some(&board), &rules);
                    }
                });
                if let Err(err) = spawned {
                    tracing::warn!(target: "regia_agent", "cannot start connection thread: {err}");
                }
            }
        })?;
    Ok(Server {
        binding,
        addr,
        inbox: rx,
        progress,
        stats,
    })
}

/// Whether a connection from `peer` is the dev host `host` (an IPv4 host may arrive as an
/// IPv4-mapped IPv6 address on a dual-stack socket).
fn peer_matches(peer: IpAddr, host: IpAddr) -> bool {
    peer.to_canonical() == host.to_canonical()
}

/// A running scoped listener (ADR-1523): connections present a token from a
/// [`ToolTokens`] table instead of the master token.
pub struct ScopedServer {
    /// Bound address (`127.0.0.1:<random port>`).
    pub addr: SocketAddr,
    /// Requests from every scoped connection, each with its caller's scope.
    pub inbox: Receiver<ScopedInbound>,
}

/// Called after a scoped request is queued, so a host whose event loop sleeps can wake up.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;

/// The app host's wake hook for the master listener and the local transport (ADR-7393).
static APP_WAKE: std::sync::RwLock<Option<WakeHook>> = std::sync::RwLock::new(None);

/// Sets (or, with `None`, clears) the hook that runs after each request the master listener or
/// the local transport queues for the world (ADR-7393). A host whose event loop sleeps between
/// frames sets it: with the viewport's realtime off the editor idles at a 1 Hz keep-alive, so
/// without a wake every agent call waited up to a second for the next frame to read the inbox. One hook per
/// process; a later call replaces it. The scoped listener has its own hook ([`start_scoped`]).
pub fn set_app_wake(hook: Option<WakeHook>) {
    *APP_WAKE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
}

/// Runs the app wake hook, if a host set one.
pub(crate) fn wake_app() {
    let hook = APP_WAKE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(hook) = hook {
        hook();
    }
}

/// Binds `127.0.0.1:0` and accepts connections that present a live token of `tokens`
/// (ADR-1523). Each request is checked against the table again before it is queued: a revoked
/// token answers `tool_token_revoked` and the connection closes. `wake` runs after each queued
/// request. The default [`TransportLimits`] hold except the idle limit: a launched tool keeps one
/// connection for as long as it runs, and its token is revoked when it ends.
pub fn start_scoped(tokens: ToolTokens, wake: Option<WakeHook>) -> std::io::Result<ScopedServer> {
    start_scoped_with_admission(tokens, wake, false)
}

/// Starts a hosted assistant listener whose calls always wait for the host's seat/profile checks.
/// Feed its requests through `process_hosted_request`; transport shortcuts cannot apply edits or quit.
pub fn start_hosted(tokens: ToolTokens, wake: Option<WakeHook>) -> std::io::Result<ScopedServer> {
    start_scoped_with_admission(tokens, wake, true)
}

fn start_scoped_with_admission(
    tokens: ToolTokens,
    wake: Option<WakeHook>,
    assistant: bool,
) -> std::io::Result<ScopedServer> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = listener.local_addr()?;
    let (tx, rx) = bounded(INBOX_CAPACITY);
    let limits = TransportLimits {
        idle: Duration::MAX,
        ..TransportLimits::default()
    };
    // Each caller's scope decides its fast quit, below.
    let rules = ListenerRules::new(limits, true);
    std::thread::Builder::new()
        .name("regia-agent-scoped-accept".into())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let Some(slot) = rules.admit("scoped") else {
                            rules.refuse(move |why| refuse_over_cap(stream, why));
                            continue;
                        };
                        let (tx, tokens, wake) = (tx.clone(), tokens.clone(), wake.clone());
                        let rules = rules.clone();
                        let spawned = std::thread::Builder::new()
                            .name("regia-agent-scoped-conn".into())
                            .spawn(move || {
                                let _slot = slot;
                                let lookup = tokens.clone();
                                let fast_quit_tokens = tokens.clone();
                                serve_with_rules(
                                    stream,
                                    &rules,
                                    None,
                                    Some(tokens.frames()),
                                    move |req| scoped_caller(req, &lookup),
                                    move |scope: &Arc<ToolScope>| {
                                        !assistant && fast_quit_tokens.may_fast_quit(scope)
                                    },
                                    move |_| {
                                        if assistant {
                                            Admission::Dispatched
                                        } else {
                                            Admission::Direct
                                        }
                                    },
                                    |scope: &Arc<ToolScope>, request, reply| {
                                        if !tokens.is_live(scope.id) {
                                            return Forwarded::Refused(crate::scope::revoked_error(&scope.tool));
                                        }
                                        let timeout = timeout_for(&request);
                                        let watch = FrameWatch::new(
                                            Some(tokens.frames()),
                                            &request.method,
                                            &request.params,
                                            false,
                                            Instant::now(),
                                        );
                                        let method = watch.as_ref().map(|_| request.method.clone());
                                        let inbound = ScopedInbound {
                                            request,
                                            reply,
                                            scope: Arc::clone(scope),
                                        };
                                        // Within the request's own timeout, as `queue_within`.
                                        match send_watched(&tx, inbound, timeout, watch.as_ref()) {
                                            Ok(()) => {}
                                            Err(NotQueued::NoFrame(stall)) => {
                                                return Forwarded::Busy(
                                                    stall.error(method.as_deref().unwrap_or_default()),
                                                );
                                            }
                                            Err(NotQueued::TimedOut) => {
                                                return Forwarded::Busy(RpcError::new(
                                                    protocol::TIMEOUT,
                                                    "F0006",
                                                    format!(
                                                        "the app did not take the request within {} ms",
                                                        timeout.as_millis()
                                                    ),
                                                    "the app may be paused by the OS or blocked; pass params.timeout_ms for long operations",
                                                ));
                                            }
                                            Err(NotQueued::Closed) => {
                                                return Forwarded::Closed;
                                            }
                                        }
                                        if let Some(wake) = &wake {
                                            wake();
                                        }
                                        Forwarded::Sent
                                    },
                                );
                            });
                        if let Err(err) = spawned {
                            tracing::warn!(target: "regia_agent", "cannot start scoped connection thread: {err}");
                        }
                    }
                    Err(err) => tracing::warn!(target: "regia_agent", "scoped accept failed: {err}"),
                }
            }
        })?;
    Ok(ScopedServer { addr, inbox: rx })
}

/// The bearer token of a handshake, when it has no `Origin` header (browsers send one; a page
/// must never drive the engine even if it learnt the port).
fn bearer(req: &HttpRequest) -> Option<&str> {
    if req.headers().get("origin").is_some() {
        return None;
    }
    req.headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// The scope of a scoped handshake's token, when it is live.
fn scoped_caller(req: &HttpRequest, tokens: &ToolTokens) -> Option<Arc<ToolScope>> {
    tokens.lookup(bearer(req)?)
}

fn authorised(req: &HttpRequest, token: &str) -> bool {
    let expected = format!("Bearer {token}");
    let header_ok = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.as_bytes(), expected.as_bytes()));
    // Browsers send Origin; a page must never drive the engine even if it learnt the port.
    header_ok && req.headers().get("origin").is_none()
}

/// Byte equality whose time does not depend on where the inputs differ.
#[doc(hidden)]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn reject(status: StatusCode, why: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(why.to_string()));
    *response.status_mut() = status;
    response
}

/// Answers the upgrade request of a client over the cap with `503` and the reason in the body
/// ([`TOO_MANY_CONNECTIONS`] first), whatever token it presents, then closes.
// tungstenite fixes the handshake callback's error type (an HTTP response), hence the large Err.
#[allow(clippy::result_large_err)]
fn refuse_over_cap(stream: TcpStream, why: &str) {
    let limits = TransportLimits {
        handshake: FAREWELL_TIMEOUT,
        ..TransportLimits::default()
    };
    let body = format!("{TOO_MANY_CONNECTIONS}: {why}");
    let callback = |_: &HttpRequest, _: HttpResponse| {
        let mut response = reject(StatusCode::SERVICE_UNAVAILABLE, &body);
        let headers = response.headers_mut();
        headers.insert("content-length", body.len().into());
        headers.insert("connection", HeaderValue::from_static("close"));
        Err(response)
    };
    // The handshake always ends in an error: the refusal, or a client that did not ask in time.
    let _ = accept_hdr_with_config(LimitedStream::new(stream, &limits), callback, None);
}

/// Extra time the connection waits beyond a request's own `params.timeout_ms`.
///
/// A handler that honours `timeout_ms` itself (`play.wait_until` answers
/// `{ satisfied: false, last_error, detail }` at that deadline) polls in `Last`, so its own
/// answer lands up to a frame after the deadline. Without the grace the connection's identical
/// deadline would win that race and the caller would get F0006 "no answer … the app may be
/// blocked" instead of the handler's diagnosis (a missing rig would read as a blocked app).
pub const HANDLER_DEADLINE_GRACE: Duration = Duration::from_secs(5);

/// The longest `timeout_ms` a request may ask for (24 hours): a client's own deadline, but one
/// connection slot of [`MAX_CONNECTIONS`] must not be parked for ever (audit v0.2.12).
pub const MAX_REQUEST_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Methods whose schema documents a 60 s answer deadline when `timeout_ms` is absent.
const LONG_DEFAULT_METHODS: [&str; 3] = ["seeing.capture_sequence", "seeing.contact_sheet", "agent.steps"];

pub(crate) fn timeout_for(request: &Request) -> Duration {
    let default = if LONG_DEFAULT_METHODS.contains(&request.method.as_str()) {
        Duration::from_secs(60)
    } else {
        DEFAULT_TIMEOUT
    };
    request
        .params
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .map_or(default, |ms| {
            Duration::from_millis(ms)
                .min(MAX_REQUEST_TIMEOUT)
                .saturating_add(HANDLER_DEADLINE_GRACE)
        })
}

#[cfg(test)]
fn serve_connection(stream: TcpStream, token: &str, inbox: &Sender<Inbound>, board: Option<&RenderOutBoard>) {
    let rules = ListenerRules::new(TransportLimits::default(), true);
    serve_connection_with_rules(stream, token, inbox, board, &rules);
}

fn serve_connection_with_rules(
    stream: TcpStream,
    token: &str,
    inbox: &Sender<Inbound>,
    board: Option<&RenderOutBoard>,
    rules: &ListenerRules,
) {
    serve_with_rules(
        stream,
        rules,
        board,
        board.map(RenderOutBoard::frames),
        |req| authorised(req, token).then_some(()),
        |_: &()| rules.allow_fast_quit,
        |_| Admission::Direct,
        |_: &(), request, reply| queue_within(inbox, Inbound { request, reply }, board),
    );
}

/// Queues `inbound` for the world within the request's own timeout: a world that has not
/// polled the inbox for that long (a paused app with a full inbox) answers `F0006` instead of
/// parking the connection past the deadline its client asked for (audit-v035-conc M5).
///
/// On a full inbox (ADR-2728) a request that may cancel a render-out wakes an app thread waiting on
/// a stalled output before it waits for a place, since that thread is what would make the place;
/// and a progress poll the board can answer waits only [`BOARD_ANSWER_AFTER`], then the connection
/// answers it from the board.
pub(crate) fn queue_within(
    inbox: &Sender<Inbound>,
    inbound: Inbound,
    board: Option<&RenderOutBoard>,
) -> Forwarded {
    let timeout = timeout_for(&inbound.request);
    let inbound = match inbox.try_send(inbound) {
        Ok(()) => {
            wake_app();
            return Forwarded::Sent;
        }
        Err(crossbeam_channel::TrySendError::Disconnected(_)) => return Forwarded::Closed,
        Err(crossbeam_channel::TrySendError::Full(inbound)) => inbound,
    };
    let requires_dispatch = REQUEST_CONNECTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|(reply, connection)| reply.same_channel(&inbound.reply) && connection.dispatched);
    if !requires_dispatch && may_cancel(&inbound.request.method) {
        crate::render_out::note_cancel_request();
    }
    let on_the_board = inbound.request.method == "render.out_progress"
        && board.is_some_and(|board| board.answer(&inbound.request.params).is_some());
    let wait = if on_the_board {
        BOARD_ANSWER_AFTER.min(timeout)
    } else {
        timeout
    };
    let watch = FrameWatch::new(
        board.map(RenderOutBoard::frames),
        &inbound.request.method,
        &inbound.request.params,
        false,
        Instant::now(),
    );
    let method = watch.as_ref().map(|_| inbound.request.method.clone());
    match send_watched(inbox, inbound, wait, watch.as_ref()) {
        Ok(()) => {
            wake_app();
            Forwarded::Sent
        }
        Err(NotQueued::NoFrame(stall)) => Forwarded::Busy(stall.error(method.as_deref().unwrap_or_default())),
        Err(NotQueued::TimedOut) => Forwarded::Busy(RpcError::new(
            protocol::TIMEOUT,
            "F0006",
            format!("the app did not take the request within {} ms", wait.as_millis()),
            "the app may be paused by the OS or blocked; pass params.timeout_ms for long operations",
        )),
        Err(NotQueued::Closed) => Forwarded::Closed,
    }
}

/// Why [`send_watched`] did not queue a request.
enum NotQueued {
    TimedOut,
    NoFrame(Stall),
    Closed,
}

/// Queues `item` within `timeout`; a frame-bound request gives up earlier when no frame comes that
/// could drain the full inbox.
fn send_watched<T>(
    inbox: &Sender<T>,
    mut item: T,
    timeout: Duration,
    watch: Option<&FrameWatch>,
) -> Result<(), NotQueued> {
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        let left = deadline.saturating_duration_since(now);
        let slice = match watch.map(|watch| watch.look(now)) {
            Some(Look::Stalled(stall)) => return Err(NotQueued::NoFrame(stall)),
            Some(Look::Wait(next)) => next.min(left),
            None => left,
        };
        match inbox.send_timeout(item, slice) {
            Ok(()) => return Ok(()),
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return Err(NotQueued::Closed),
            Err(crossbeam_channel::SendTimeoutError::Timeout(back)) => item = back,
        }
        if slice >= left {
            return Err(NotQueued::TimedOut);
        }
    }
}

/// Whether a request may cancel a render-out, so it also wakes an app thread waiting on a stalled
/// render-out output (ADR-2396; dispatch still decides).
pub(crate) fn may_cancel(method: &str) -> bool {
    matches!(method, "render.out_cancel" | "agent.job_cancel")
}

/// A connection's socket with one deadline over the whole handshake. A socket read timeout alone
/// restarts on every read, so a peer sending one byte every few seconds held its slot for as long as
/// the 64 KiB header limit lasted, and sixteen such peers locked out the token holder without ever
/// presenting a token (ADR-3206). The bytes read are capped too ([`MAX_HANDSHAKE_READ`]). The client
/// uses the same stream, so a silent or endless listener cannot hold it either (ADR-16903).
pub(crate) struct DeadlineStream {
    stream: TcpStream,
    /// The limits of the handshake; `None` once it is over.
    handshake: Option<HandshakeLimit>,
}

struct HandshakeLimit {
    /// Reads past this instant fail.
    deadline: std::time::Instant,
    /// Bytes that may still be read.
    bytes_left: usize,
}

impl DeadlineStream {
    /// `stream` with `timeout` and [`MAX_HANDSHAKE_READ`] over all reads until
    /// [`DeadlineStream::end_handshake`].
    #[doc(hidden)]
    pub fn new(stream: TcpStream, timeout: Duration) -> Self {
        Self {
            stream,
            handshake: Some(HandshakeLimit {
                deadline: deadline_after(Instant::now(), timeout),
                bytes_left: MAX_HANDSHAKE_READ,
            }),
        }
    }

    /// `stream` with `deadline` over all reads and no cap on their bytes, for a caller that bounds
    /// each part of what it reads itself.
    #[doc(hidden)]
    pub fn uncapped(stream: TcpStream, deadline: Instant) -> Self {
        Self {
            stream,
            handshake: Some(HandshakeLimit {
                deadline,
                bytes_left: usize::MAX,
            }),
        }
    }

    /// Moves the deadline of the reads to come; nothing once the handshake is over.
    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        if let Some(limit) = &mut self.handshake {
            limit.deadline = deadline;
        }
    }

    /// The deadline in force; `None` once the handshake is over.
    #[doc(hidden)]
    pub fn deadline(&self) -> Option<Instant> {
        self.handshake.as_ref().map(|limit| limit.deadline)
    }

    /// The handshake is over: reads wait and carry any length again.
    pub(crate) fn end_handshake(&mut self) -> std::io::Result<()> {
        self.handshake = None;
        self.stream.set_read_timeout(None)
    }

    /// The socket itself, for its timeouts.
    #[doc(hidden)]
    pub fn socket(&self) -> &TcpStream {
        &self.stream
    }

    /// The socket itself, to write to it under another deadline.
    pub(crate) fn socket_mut(&mut self) -> &mut TcpStream {
        &mut self.stream
    }

    /// The socket, once the deadline is no longer needed.
    pub(crate) fn into_socket(self) -> TcpStream {
        self.stream
    }
}

impl std::io::Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(limit) = &mut self.handshake else {
            return std::io::Read::read(&mut self.stream, buf);
        };
        let left = limit
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        if limit.bytes_left == 0 && !buf.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("the handshake is longer than {MAX_HANDSHAKE_READ} bytes"),
            ));
        }
        self.stream.set_read_timeout(Some(left))?;
        let room = limit.bytes_left.min(buf.len());
        let read = std::io::Read::read(&mut self.stream, &mut buf[..room])?;
        limit.bytes_left -= read;
        Ok(read)
    }
}

impl std::io::Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut self.stream, buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.stream)
    }
}

/// How a connection's caller was authenticated, which decides the transport shortcuts it gets.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Not an assistant: every shortcut the listener offers.
    Direct,
    /// An assistant with the project's own credential. Its reads need no more than the permission
    /// and the seat the progress board already checked, so the board answers it, and its cancel
    /// wakes an app thread stalled in a render-out step. That thread cannot dispatch meanwhile, so
    /// waiting for dispatch would leave both unanswered until the step ends.
    Project,
    /// An assistant whose scope only dispatch can check (a hosted session, a run grant): no shortcut.
    Dispatched,
}

/// What became of a request handed to a connection's `forward`.
pub(crate) enum Forwarded {
    /// Queued for the world; the answer comes back on the reply channel.
    Sent,
    /// Refused before queueing: answer with this error and close the connection.
    Refused(RpcError),
    /// Not queued in time: answer with this error and read the next request.
    Busy(RpcError),
    /// The app is shutting down: close the connection.
    Closed,
}

/// [`serve_with_rules`] with the default fast-quit allowance (used by tests with a short
/// handshake deadline).
#[cfg(test)]
#[allow(clippy::result_large_err)]
fn serve_with_deadline<C>(
    stream: TcpStream,
    handshake_timeout: Duration,
    board: Option<&RenderOutBoard>,
    authorise: impl FnOnce(&HttpRequest) -> Option<C>,
    forward: impl FnMut(&C, Request, Sender<Response>) -> Forwarded,
) {
    let limits = TransportLimits {
        handshake: handshake_timeout,
        ..TransportLimits::default()
    };
    let rules = ListenerRules::new(limits, true);
    let frames = board.map(RenderOutBoard::frames);
    serve_with_rules(
        stream,
        &rules,
        board,
        frames,
        authorise,
        |_| true,
        |_| Admission::Direct,
        forward,
    );
}

/// One connection: the handshake (`authorise` turns the HTTP request into the caller, or refuses
/// it), then JSON-RPC requests in order, each handed to `forward` and answered from its reply
/// channel within the request's timeout. `allow_fast_quit` gates whether an unanswered
/// `quit.request { mode: "fast" }` may end the process (ADR-14627). `frames` ends the wait of a
/// frame-bound request when the app draws nothing (ADR-16903). A client that idles past the
/// rules' limit, stops inside a request or stops taking a reply is disconnected (ADR-16022).
// tungstenite fixes the handshake callback's error type (an HTTP response), hence the large Err.
// Each argument is one independent policy of the connection; its callers pass closures.
#[allow(clippy::result_large_err, clippy::too_many_arguments)]
fn serve_with_rules<C>(
    stream: TcpStream,
    rules: &ListenerRules,
    board: Option<&RenderOutBoard>,
    frames: Option<&FrameClock>,
    authorise: impl FnOnce(&HttpRequest) -> Option<C>,
    allow_fast_quit: impl Fn(&C) -> bool,
    admission: impl Fn(&C) -> Admission,
    mut forward: impl FnMut(&C, Request, Sender<Response>) -> Forwarded,
) {
    let peer = stream.peer_addr().ok();
    let _ = stream.set_nodelay(true);
    let stream = LimitedStream::new(stream, &rules.limits);
    let mut caller: Option<C> = None;
    let callback = |req: &HttpRequest, response: HttpResponse| match authorise(req) {
        Some(found) => {
            caller = Some(found);
            Ok(response)
        }
        None => {
            tracing::warn!(target: "regia_agent", "rejected unauthorized connection from {peer:?}");
            Err(reject(StatusCode::UNAUTHORIZED, "missing or wrong bearer token"))
        }
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_FRAME_BYTES));
    let mut socket = match accept_hdr_with_config(stream, callback, Some(config)) {
        Ok(socket) => socket,
        Err(err) => {
            tracing::debug!(target: "regia_agent", "handshake failed: {err}");
            return;
        }
    };
    let Some(caller) = caller else {
        return;
    };
    let admission = admission(&caller);
    let board = board.filter(|_| admission != Admission::Dispatched);
    if socket.get_mut().authenticated().is_err() {
        return;
    }
    tracing::info!(target: "regia_agent", "agent client connected from {peer:?}");
    let mut connection = ConnectionGuard::new();
    connection.lease.assistant = admission != Admission::Direct;
    connection.lease.dispatched = admission == Admission::Dispatched;
    connection.lease.socket = socket.get_ref().socket().try_clone().ok().map(Arc::new);
    if connection.lease.assistant {
        let (reply, _answer) = bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: None,
            method: "project.seat".into(),
            params: serde_json::json!({}),
        };
        if connection.track(&reply, &request.method) {
            let tracked_reply = reply.clone();
            if !matches!(forward(&caller, request, reply), Forwarded::Sent) {
                take_connection(&tracked_reply);
                return;
            }
        }
    }
    // Reply channels of the notifications still queued: the world drops the sender once it has
    // handled one, which disconnects the receiver.
    let mut queued_notes: std::collections::VecDeque<Receiver<Response>> = std::collections::VecDeque::new();
    loop {
        if !connection.next_request() {
            break;
        }
        let text = match socket.read() {
            Ok(Message::Text(text)) => text.as_str().to_string(),
            Ok(Message::Binary(_)) => {
                let resp = Response::err(
                    Value::Null,
                    RpcError::new(
                        protocol::INVALID_REQUEST,
                        "F0004",
                        "binary messages are not supported",
                        "send JSON-RPC as text",
                    ),
                );
                if send(&mut socket, &resp).is_err() {
                    break;
                }
                continue;
            }
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue, // ping/pong handled by tungstenite
        };
        let request = match parse_request(&text) {
            Ok(r) => r,
            Err(resp) => {
                if send(&mut socket, &resp).is_err() {
                    break;
                }
                continue;
            }
        };
        if request.method == crate::steps::METHOD && request.id.is_some() {
            // A list of calls runs on this thread, one step at a time, so a step that waits for
            // later frames blocks this connection and not the app (ADR-16282).
            match crate::steps::serve(&caller, request, &mut connection, frames, &mut forward) {
                crate::steps::Served::Answer(response) => {
                    if send(&mut socket, &response).is_err() {
                        break;
                    }
                    continue;
                }
                crate::steps::Served::Close(last) => {
                    if let Some(response) = last {
                        let _ = send(&mut socket, &response);
                    }
                    break;
                }
            }
        }
        let id = request.id.clone();
        let timeout = timeout_for(&request);
        let fast_quit = allow_fast_quit(&caller) && is_fast_quit(&request);
        // A request that may cancel a render-out also wakes an app thread waiting on a stalled
        // render-out output, once it is queued (ADR-2396; dispatch still decides).
        let wakes = !connection.lease.dispatched && may_cancel(&request.method);
        // A progress poll may be answered from the board while the app thread is inside a long
        // render-out step (ADR-2582); only a well-formed request with an id.
        let board_params = board
            .filter(|_| request.method == "render.out_progress" && request.jsonrpc == "2.0")
            .filter(|_| matches!(request.id, Some(Value::String(_) | Value::Number(_))))
            .map(|board| (board, request.params.clone()));
        let watch = FrameWatch::new(frames, &request.method, &request.params, false, Instant::now());
        let method = watch.as_ref().map(|_| request.method.clone());
        let (reply_tx, reply_rx) = bounded(1);
        // A request (with an id) keeps a handle on its channel: if no answer comes in time it is
        // marked abandoned so the world does not run it later. A notification keeps none (its
        // receiver must disconnect once the world drops the sender).
        let kept = id.as_ref().map(|_| reply_tx.clone());
        if fast_quit {
            track_fast_quit(&reply_tx);
        }
        let tracked = connection.track(&reply_tx, &request.method);
        let tracked_reply = reply_tx.clone();
        let forwarded = if tracked {
            forward(&caller, request, reply_tx)
        } else {
            Forwarded::Busy(connection_capacity_error())
        };
        if !matches!(forwarded, Forwarded::Sent) {
            take_connection(&tracked_reply);
            if fast_quit {
                clear_fast_quit(&tracked_reply);
            }
        }
        drop(tracked_reply);
        match forwarded {
            Forwarded::Sent => {
                if wakes {
                    crate::render_out::note_cancel_request();
                }
            }
            Forwarded::Refused(error) => {
                let _ = send(&mut socket, &Response::err(id.unwrap_or(Value::Null), error));
                break;
            }
            Forwarded::Busy(error) => {
                // A notification gets no answer; a request gets the error, or a poll the board's
                // answer: the inbox is full of what a long step has not drained yet (ADR-2728).
                if let Some(id) = id {
                    let board_answer = board_params
                        .as_ref()
                        .and_then(|(board, params)| board.answer(params));
                    let response = match board_answer {
                        Some(answer) => Response::ok(id, answer),
                        None => Response::err(id, error),
                    };
                    if send(&mut socket, &response).is_err() {
                        break;
                    }
                }
                continue;
            }
            Forwarded::Closed => break,
        }
        let Some(id) = id else {
            // Notification: no response, but no more than `MAX_QUEUED_NOTIFICATIONS` in flight.
            queued_notes.push_back(reply_rx);
            queued_notes
                .retain(|rx| !matches!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Disconnected)));
            while queued_notes.len() > MAX_QUEUED_NOTIFICATIONS {
                if let Some(oldest) = queued_notes.pop_front() {
                    // Handled (sender dropped), answered, or the world is stuck: move on either way.
                    let _ = oldest.recv_timeout(timeout);
                }
            }
            continue;
        };
        let answered = match &board_params {
            Some((board, params)) => {
                await_progress(&reply_rx, board, params, timeout, kept.as_ref()).ok_or(NoAnswer::TimedOut)
            }
            None => await_answer(&reply_rx, timeout, kept.as_ref(), watch.as_ref()).map(ProgressAnswer::App),
        };
        if let Some(kept) = &kept {
            take_connection(kept);
        }
        // A fast quit the app thread never claimed still ends the process (ADR-14183, ADR-14627).
        let mut ends_process = false;
        let response = match answered {
            Ok(answer) => {
                if fast_quit && let Some(kept) = &kept {
                    clear_fast_quit(kept);
                }
                answer.with_id(&id)
            }
            Err(NoAnswer::NoFrame(stall)) => {
                Response::err(id.clone(), stall.error(method.as_deref().unwrap_or_default()))
            }
            Err(NoAnswer::TimedOut) => {
                // Marked before the caller hears F0006, so a retry can never race the original.
                // Asked again: the token or the project's permission may have gone during the wait.
                ends_process = if fast_quit && allow_fast_quit(&caller) {
                    kept.is_some_and(abandon_fast_quit_timeout)
                } else {
                    if let Some(kept) = kept {
                        abandon(kept);
                    }
                    false
                };
                let error = if ends_process {
                    unanswered_fast_quit_error(timeout)
                } else {
                    RpcError::new(
                        protocol::TIMEOUT,
                        "F0006",
                        format!("no answer within {} ms", timeout.as_millis()),
                        "the app may be paused by the OS or blocked; pass params.timeout_ms for long operations",
                    )
                };
                Response::err(id.clone(), error)
            }
        };
        let sent = send(&mut socket, &response);
        recycle_reply(response);
        if ends_process {
            end_unanswered_fast_quit(timeout);
        }
        if sent.is_err() {
            break;
        }
    }
    if let Some(expired) = socket.get_mut().take_expired() {
        rules.stats.expired(expired, &format!("{peer:?}"));
        // A client that stopped taking a reply cannot take a close frame either. Best effort for
        // the others: the peer may be gone.
        let code = match expired {
            Expired::Idle => Some(CloseCode::Away),
            Expired::Request => Some(CloseCode::Policy),
            Expired::Reply => None,
        };
        if let Some(code) = code {
            let reason = expired.code().into();
            let _ = socket.close(Some(CloseFrame { code, reason }));
        }
    }
    tracing::info!(target: "regia_agent", "agent client disconnected ({peer:?})");
}

/// Whether `request` is a well-formed `quit.request { mode: "fast" }` request: the host's decision
/// to end the process now (ADR-8833), which holds even when the app thread never takes it
/// (ADR-14183, ADR-14627). Matches `dispatch` envelope rules (`jsonrpc == "2.0"`, string or number
/// id) and `runloop::quit_request`'s `ExitMode::from_name` parser.
pub(crate) fn is_fast_quit(request: &Request) -> bool {
    request.jsonrpc == "2.0"
        && matches!(request.id, Some(Value::String(_) | Value::Number(_)))
        && request.method == "quit.request"
        && request
            .params
            .get("mode")
            .and_then(Value::as_str)
            .and_then(regia_platform::ExitMode::from_name)
            == Some(regia_platform::ExitMode::Fast)
}

/// The time between the `F0006` answer to an unanswered fast quit and the end of the process,
/// so the answer leaves the socket first.
pub(crate) const UNANSWERED_FAST_QUIT_GRACE: Duration = Duration::from_millis(250);

/// The `F0006` answer to a fast quit the app thread did not answer in time: the process ends
/// [`UNANSWERED_FAST_QUIT_GRACE`] later with [`regia_platform::FAST_EXIT_DEADLINE_CODE`].
pub(crate) fn unanswered_fast_quit_error(waited: Duration) -> RpcError {
    RpcError::new(
        protocol::TIMEOUT,
        "F0006",
        format!(
            "no answer within {} ms; the process ends now with exit code {}",
            waited.as_millis(),
            regia_platform::FAST_EXIT_DEADLINE_CODE
        ),
        "the app thread is blocked: no fast-exit flush ran; read the log for the stall",
    )
}

/// Ends the process after an unanswered fast quit. The app thread is blocked (a stalled driver
/// call, a deadlock), so its own fast exit and the hard deadline that exit arms never start; the
/// exit watchdog ends the process from this connection thread instead.
pub(crate) fn end_unanswered_fast_quit(waited: Duration) {
    tracing::error!(
        target: "regia_agent",
        "quit.request (fast) had no answer from the app thread within {} ms; ending the process (code {})",
        waited.as_millis(),
        regia_platform::FAST_EXIT_DEADLINE_CODE
    );
    let _ = regia_platform::arm_exit_watchdog(
        UNANSWERED_FAST_QUIT_GRACE,
        regia_platform::FAST_EXIT_DEADLINE_CODE,
    );
}

/// A request's answer: the app's, or the progress board's (ADR-2582).
pub(crate) enum ProgressAnswer {
    App(Response),
    Board(Value),
}

impl ProgressAnswer {
    pub(crate) fn with_id(self, id: &Value) -> Response {
        match self {
            Self::App(response) => response,
            Self::Board(value) => Response::ok(id.clone(), value),
        }
    }
}

/// Why [`await_answer`] has no answer.
pub(crate) enum NoAnswer {
    /// The request's own timeout passed (or the world dropped the reply channel).
    TimedOut,
    /// No frame came; the request is withdrawn already ([`Gone::NoFrame`]).
    NoFrame(Stall),
}

/// Waits for the app's answer for `timeout`, or, for a frame-bound request (`watch`), until the app
/// has drawn no frame for [`crate::frame_watch::NO_FRAME_AFTER`]. In that case the request is
/// withdrawn first, so frames that come back later do not run it (ADR-16903).
pub(crate) fn await_answer(
    reply_rx: &Receiver<Response>,
    timeout: Duration,
    kept: Option<&Sender<Response>>,
    watch: Option<&FrameWatch>,
) -> Result<Response, NoAnswer> {
    let Some((kept, watch)) = kept.zip(watch) else {
        return reply_rx.recv_timeout(timeout).map_err(|_| NoAnswer::TimedOut);
    };
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        let left = deadline.saturating_duration_since(now);
        let slice = match watch.look(now) {
            Look::Wait(next) => next.min(left),
            Look::Stalled(stall) => {
                if !withdraw_stalled(kept, watch, stall) {
                    continue;
                }
                // The app may have answered between the wait and the withdrawal: its answer wins.
                if let Ok(response) = reply_rx.try_recv() {
                    take_abandoned(kept);
                    return Ok(response);
                }
                return Err(NoAnswer::NoFrame(stall));
            }
        };
        match reply_rx.recv_timeout(slice) {
            Ok(response) => return Ok(response),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Err(NoAnswer::TimedOut),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) if slice >= left => {
                return Err(NoAnswer::TimedOut);
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Waits for the app's answer to a `render.out_progress`; whenever none came for
/// [`BOARD_ANSWER_AFTER`] and the board can answer (the app thread is inside a step of the job asked
/// about), answers from the board and marks the queued request as answered so the app skips it. The
/// board is read again after each wait: a long step may begin after the poll was queued (ADR-2728).
pub(crate) fn await_progress(
    reply_rx: &Receiver<Response>,
    board: &RenderOutBoard,
    params: &Value,
    timeout: Duration,
    kept: Option<&Sender<Response>>,
) -> Option<ProgressAnswer> {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match reply_rx.recv_timeout(BOARD_ANSWER_AFTER.min(left)) {
            Ok(response) => return Some(ProgressAnswer::App(response)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return None,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
        if let Some(answer) = board.answer(params) {
            // The app may have answered between the wait and the board read: its answer wins.
            if let Ok(response) = reply_rx.try_recv() {
                return Some(ProgressAnswer::App(response));
            }
            if let Some(kept) = kept {
                give_up(kept.clone(), Gone::AnsweredFromBoard);
            }
            return Some(ProgressAnswer::Board(answer));
        }
        if left <= BOARD_ANSWER_AFTER {
            return None;
        }
    }
}

/// Parses one text frame into a request, or the answer (null id) to send back: `F0005` for text
/// that is not a JSON-RPC request, `request_too_large` when the parse passes
/// [`MAX_PARSED_REQUEST_BYTES`]. Text nested past [`crate::json_depth::MAX_JSON_DEPTH`] is refused
/// before the parse (`F0005`, `error_code` `json_too_deep`). The error answer is boxed: a `Response` is large and the parse
/// succeeds on every well-formed frame.
#[doc(hidden)]
pub fn parse_request(text: &str) -> Result<Request, Box<Response>> {
    parse_request_within(text, MAX_PARSED_REQUEST_BYTES)
}

/// [`parse_request`] with a parse budget of `max_parsed` bytes.
fn parse_request_within(text: &str, max_parsed: usize) -> Result<Request, Box<Response>> {
    let invalid = |err: &dyn std::fmt::Display| {
        Box::new(Response::err(
            Value::Null,
            RpcError::new(
                protocol::PARSE_ERROR,
                "F0005",
                format!("invalid JSON-RPC: {err}"),
                "send {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":...,\"params\":{...}}",
            ),
        ))
    };
    if json_depth::nested_past(text, json_depth::MAX_JSON_DEPTH) {
        return Err(Box::new(Response::err(
            Value::Null,
            crate::error_codes::with_code(
                RpcError::new(
                    protocol::PARSE_ERROR,
                    "F0005",
                    format!(
                        "the request nests more than {} arrays and objects",
                        json_depth::MAX_JSON_DEPTH
                    ),
                    "send a flatter value, or split it into calls that each send one part",
                ),
                json_depth::JSON_TOO_DEEP,
            ),
        )));
    }
    let budget = bounded_json::Budget::new(max_parsed);
    let value = match bounded_json::parse(text, &budget) {
        Ok(value) => value,
        Err(_) if budget.exhausted() => {
            return Err(Box::new(Response::err(
                Value::Null,
                RpcError::new(
                    protocol::INVALID_REQUEST,
                    REQUEST_TOO_LARGE,
                    format!(
                        "the request would take more than {} MiB once parsed",
                        max_parsed / (1024 * 1024)
                    ),
                    "split it into smaller calls; an array of numbers costs about 32 bytes per item parsed",
                ),
            )));
        }
        Err(err) => return Err(invalid(&err)),
    };
    // `params` is moved into the request as parsed (no second copy of the large part); the small
    // envelope goes through the derived shape check.
    let Value::Object(mut fields) = value else {
        return serde_json::from_value(value).map_err(|err| invalid(&err));
    };
    let params = fields.remove("params");
    let mut request: Request = serde_json::from_value(Value::Object(fields)).map_err(|err| invalid(&err))?;
    if let Some(params) = params {
        request.params = params;
    }
    Ok(request)
}

/// A JSON parse into [`Value`] that counts what it builds and stops at a budget (ADR-2306).
mod bounded_json {
    use std::cell::Cell;
    use std::fmt;

    use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
    use serde_json::{Map, Number, Value};

    /// Bytes charged per JSON value (the size of a [`Value`]).
    const NODE: usize = std::mem::size_of::<Value>();
    /// Bytes charged per object entry on top of its key and value (the map's own bookkeeping).
    const ENTRY: usize = 32;

    /// What one parse may still build.
    pub(super) struct Budget {
        left: Cell<usize>,
        exhausted: Cell<bool>,
    }

    impl Budget {
        pub(super) fn new(bytes: usize) -> Self {
            Self {
                left: Cell::new(bytes),
                exhausted: Cell::new(false),
            }
        }

        /// Whether a parse ran out of budget (its error is then this, not bad JSON).
        pub(super) fn exhausted(&self) -> bool {
            self.exhausted.get()
        }

        fn charge<E: de::Error>(&self, bytes: usize) -> Result<(), E> {
            match self.left.get().checked_sub(bytes) {
                Some(left) => {
                    self.left.set(left);
                    Ok(())
                }
                None => {
                    self.exhausted.set(true);
                    Err(E::custom("the parse budget is spent"))
                }
            }
        }
    }

    /// Parses `text` (one JSON value, nothing after it) within `budget`.
    pub(super) fn parse(text: &str, budget: &Budget) -> Result<Value, serde_json::Error> {
        let mut de = serde_json::Deserializer::from_str(text);
        let value = Bounded { budget, top: true }.deserialize(&mut de)?;
        de.end()?;
        Ok(value)
    }

    /// The request envelope's fields: repeated at the top level, the derived `Request` shape refuses
    /// them (other repeated keys keep the last value, as a plain parse does).
    const ENVELOPE: [&str; 4] = ["jsonrpc", "id", "method", "params"];

    /// The seed and visitor: `top` is the request envelope (see `ENVELOPE`).
    #[derive(Clone, Copy)]
    struct Bounded<'b> {
        budget: &'b Budget,
        top: bool,
    }

    impl Bounded<'_> {
        fn inner(self) -> Self {
            Self { top: false, ..self }
        }
    }

    impl<'de> DeserializeSeed<'de> for Bounded<'_> {
        type Value = Value;

        fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
            deserializer.deserialize_any(self)
        }
    }

    impl<'de> Visitor<'de> for Bounded<'_> {
        type Value = Value;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("any JSON value")
        }

        fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
            self.budget.charge::<E>(NODE)?;
            Ok(Value::Bool(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
            self.budget.charge::<E>(NODE)?;
            Ok(Value::Number(v.into()))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
            self.budget.charge::<E>(NODE)?;
            Ok(Value::Number(v.into()))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
            self.budget.charge::<E>(NODE)?;
            Ok(Number::from_f64(v).map_or(Value::Null, Value::Number))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
            self.budget.charge::<E>(NODE.saturating_add(v.len()))?;
            Ok(Value::String(v.to_owned()))
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
            self.budget.charge::<E>(NODE.saturating_add(v.len()))?;
            Ok(Value::String(v))
        }

        fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
            self.budget.charge::<E>(NODE)?;
            Ok(Value::Null)
        }

        fn visit_none<E: de::Error>(self) -> Result<Value, E> {
            self.visit_unit()
        }

        fn visit_some<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
            self.deserialize(deserializer)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
            self.budget.charge::<A::Error>(NODE)?;
            let mut items = Vec::new();
            while let Some(item) = seq.next_element_seed(self.inner())? {
                items.push(item);
            }
            Ok(Value::Array(items))
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            self.budget.charge::<A::Error>(NODE)?;
            let mut fields = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                self.budget.charge::<A::Error>(ENTRY.saturating_add(key.len()))?;
                if self.top && ENVELOPE.contains(&key.as_str()) && fields.contains_key(&key) {
                    return Err(de::Error::custom(format_args!("duplicate field `{key}`")));
                }
                let value = map.next_value_seed(self.inner())?;
                fields.insert(key, value);
            }
            Ok(Value::Object(fields))
        }
    }
}

/// Replies whose top-level strings add up to at least this many bytes (a screenshot's base64)
/// are serialized into a [`regia_render::screenshot::REPLY_BUFFERS`] buffer and sent as
/// [`REPLY_FRAGMENT`]-byte frames of one text message (ADR-8848).
const POOLED_REPLY_MIN: usize = 64 * 1024;

/// The payload of each frame of a pooled reply: tungstenite copies a frame into its write
/// buffer, so a one-frame reply cost a reply-sized copy per call.
const REPLY_FRAGMENT: usize = 64 * 1024;

fn send(socket: &mut tungstenite::WebSocket<LimitedStream>, response: &Response) -> Result<(), ()> {
    socket.get_mut().start_reply();
    let hint = reply_size_hint(response);
    if hint < POOLED_REPLY_MIN {
        let text = serde_json::to_string(response).map_err(|_| ())?;
        return socket.send(Message::Text(text.into())).map_err(|_| ());
    }
    let _span = tracing::debug_span!("agent_send_pooled", bytes = hint).entered();
    let mut buffer = regia_render::screenshot::REPLY_BUFFERS.take(hint);
    if serde_json::to_writer(&mut buffer, response).is_err() {
        regia_render::screenshot::REPLY_BUFFERS.give(buffer);
        return Err(());
    }
    // The buffer goes back to the pool when the last frame drops its slice.
    let payload = tungstenite::Bytes::from_owner(PooledReply(buffer));
    send_text_fragments(socket, &payload, REPLY_FRAGMENT)
}

/// Sends `payload` (UTF-8 JSON) as one text message in frames of at most `fragment` bytes
/// (RFC 6455 § 5.4: a text frame, continuation frames, the last one final).
fn send_text_fragments<S: std::io::Read + std::io::Write>(
    socket: &mut tungstenite::WebSocket<S>,
    payload: &tungstenite::Bytes,
    fragment: usize,
) -> Result<(), ()> {
    use tungstenite::protocol::frame::Frame;
    use tungstenite::protocol::frame::coding::{Data, OpCode};
    let fragment = fragment.max(1);
    let mut start: usize = 0;
    loop {
        let end = start.saturating_add(fragment).min(payload.len());
        let opcode = if start == 0 {
            OpCode::Data(Data::Text)
        } else {
            OpCode::Data(Data::Continue)
        };
        let last = end == payload.len();
        let frame = Frame::message(payload.slice(start..end), opcode, last);
        socket.write(Message::Frame(frame)).map_err(|_| ())?;
        if last {
            break;
        }
        start = end;
    }
    socket.flush().map_err(|_| ())
}

/// A pooled reply buffer that returns to [`regia_render::screenshot::REPLY_BUFFERS`] on drop.
struct PooledReply(Vec<u8>);

impl AsRef<[u8]> for PooledReply {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for PooledReply {
    fn drop(&mut self) {
        regia_render::screenshot::REPLY_BUFFERS.give(std::mem::take(&mut self.0));
    }
}

/// The serialized size of `response` from its result's top-level strings, plus the envelope.
fn reply_size_hint(response: &Response) -> usize {
    let strings = match &response.result {
        Some(Value::String(text)) => text.len(),
        Some(Value::Object(fields)) => fields
            .values()
            .map(|value| value.as_str().map_or(0, str::len))
            .sum(),
        _ => 0,
    };
    strings.saturating_add(1024)
}

/// Gives the large strings of a sent reply (a screenshot's base64) back to
/// [`regia_render::screenshot::REPLY_BUFFERS`] (ADR-8848).
fn recycle_reply(response: Response) {
    if let Some(Value::Object(fields)) = response.result {
        for (_, value) in fields {
            if let Value::String(text) = value
                && text.capacity() >= POOLED_REPLY_MIN
            {
                regia_render::screenshot::REPLY_BUFFERS.give(text.into_bytes());
            }
        }
    }
}

/// Identity and liveness of the transport connection currently being dispatched.
/// Hosts may keep a clone to finish abandoned work after the connection closes.
#[derive(Resource, Clone)]
pub struct ConnectionLease {
    open: Arc<std::sync::atomic::AtomicBool>,
    /// Set when this side ended the connection; a client that leaves by itself does not set it.
    revoked: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the world has produced, or is producing, an answer the transport has not written yet.
    answering: Arc<std::sync::Mutex<bool>>,
    id: u64,
    assistant: bool,
    /// Whether every request waits for dispatch, with no transport shortcut (`Admission::Dispatched`).
    dispatched: bool,
    socket: Option<Arc<TcpStream>>,
    local_disconnect: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) automation: Option<crate::automation::AutomationContext>,
}

impl ConnectionLease {
    /// The transport-assigned id, independent of request parameters.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }
    /// Whether authentication used the assistant credential.
    #[must_use]
    pub fn is_assistant(&self) -> bool {
        self.assistant
    }
    /// Closes this connection's OS transport and revokes admission to subsequent requests.
    ///
    /// The request being dispatched on this connection still gets its answer: a call that ends its
    /// own session (opening another project) closes the transport once that answer is written.
    pub fn disconnect(&self) {
        let answering = self.lock_answering();
        self.revoked.store(true, Ordering::Release);
        self.open.store(false, Ordering::Release);
        if *answering {
            return;
        }
        drop(answering);
        self.close_transport();
    }

    fn lock_answering(&self) -> std::sync::MutexGuard<'_, bool> {
        self.answering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The dispatcher starts running a request of this connection that expects an answer.
    pub(crate) fn begin_answer(&self) {
        *self.lock_answering() = true;
    }

    /// The dispatched request answers in a later frame: a disconnect no longer waits for it.
    pub(crate) fn defer_answer(&self) {
        let mut answering = self.lock_answering();
        *answering = false;
        drop(answering);
        if !self.is_open() {
            self.close_transport();
        }
    }

    fn close_transport(&self) {
        if let Some(disconnect) = &self.local_disconnect {
            disconnect();
        }
        if let Some(socket) = &self.socket {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Whether the authenticated transport connection is still open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }
    /// Whether [`Self::disconnect`] ended this connection. Requests still queued then are refused.
    /// Requests a client queued before it closed its own side still run.
    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
    /// Whether this connection still has requests waiting for dispatcher admission.
    #[must_use]
    pub fn has_pending_requests(&self) -> bool {
        REQUEST_CONNECTIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|(_, connection)| connection.same_connection(self))
    }
    /// Whether two leases name the same transport connection.
    #[must_use]
    pub fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.open, &other.open)
    }
}

static REQUEST_CONNECTIONS: std::sync::Mutex<Vec<(Sender<Response>, ConnectionLease)>> =
    std::sync::Mutex::new(Vec::new());

/// Owns the transport liveness bit until the connection loop exits.
pub(crate) struct ConnectionGuard {
    lease: ConnectionLease,
    retain_pending: bool,
}
impl ConnectionGuard {
    /// Starts a live transport identity.
    #[doc(hidden)]
    pub fn new() -> Self {
        Self {
            lease: ConnectionLease {
                open: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                revoked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                answering: Arc::new(std::sync::Mutex::new(false)),
                id: {
                    // Separate transport sessions from tool ids while preserving exact JSON numbers.
                    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 52);
                    NEXT.fetch_add(1, Ordering::Relaxed)
                },
                assistant: false,
                dispatched: false,
                socket: None,
                local_disconnect: None,
                automation: None,
            },
            retain_pending: false,
        }
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    pub(crate) fn local_stream(&mut self, stream: &crate::platform::LocalStream) -> std::io::Result<()> {
        self.lease.local_disconnect = Some(stream.disconnect_handle()?);
        Ok(())
    }
    /// Marks an ordinary local token as an assistant credential.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[doc(hidden)]
    pub fn assistant(&mut self) {
        self.lease.assistant = true;
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[doc(hidden)]
    pub fn is_open(&self) -> bool {
        self.lease.is_open()
    }
    /// The answer to the last request is written. Returns whether the transport may read another.
    pub(crate) fn next_request(&self) -> bool {
        let mut answering = self.lease.lock_answering();
        *answering = false;
        self.lease.is_open()
    }
    /// Associates a queued response channel with this connection, bounded like abandonment records.
    #[doc(hidden)]
    pub fn track(&mut self, reply: &Sender<Response>, method: &str) -> bool {
        // Ordinary hosts may consume the inbox without the dispatcher. Do not keep their
        // notification senders alive: dropping one must still release transport backpressure.
        self.retain_pending |= self.lease.assistant || method == "editor.transaction_begin";
        if !self.retain_pending {
            return true;
        }
        let mut requests = REQUEST_CONNECTIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if requests.len() >= MAX_ABANDONED {
            return false;
        }
        // This protocol boundary is declared in the host contract table. Its queued notifications
        // need identity even if the transport closes before the host runs the begin request.
        requests.push((reply.clone(), self.lease.clone()));
        true
    }
}
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        // A disconnect that waited for the answer closes here, after the answer is written. A lease
        // clone may outlive this thread and hold the socket open. Disconnecting a Windows pipe
        // discards what the client has not read yet, so there the stream's own drop closes it.
        if !self.lease.open.swap(false, Ordering::AcqRel) && !cfg!(windows) {
            self.lease.close_transport();
        }
        if !self.retain_pending {
            REQUEST_CONNECTIONS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(_, connection)| !connection.same_connection(&self.lease));
        }
        wake_app();
    }
}

/// The ordinary busy refusal when request identity bookkeeping is full.
pub(crate) fn connection_capacity_error() -> RpcError {
    RpcError::new(
        protocol::TIMEOUT,
        "F0006",
        "the host has too many pending requests",
        "wait for the host to drain its request queues",
    )
}

fn attach_grant(reply: &Sender<Response>, grant: crate::automation::AutomationContext) {
    let mut pending = REQUEST_CONNECTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, connection)) = pending.iter_mut().find(|(found, _)| found.same_channel(reply)) {
        connection.automation = Some(grant);
    }
}

/// Removes and returns the transport identity of one queued request.
pub(crate) fn take_connection(reply: &Sender<Response>) -> Option<ConnectionLease> {
    let mut pending = REQUEST_CONNECTIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let index = pending.iter().position(|(found, _)| found.same_channel(reply))?;
    Some(pending.swap_remove(index).1)
}

/// Optional host transaction lifecycle. No editor code is linked into the runtime.
#[derive(Resource, Clone, Copy)]
pub struct RequestLifecycle {
    /// Called at dispatcher drain boundaries, including frames with no requests.
    pub idle: fn(&mut regia_ecs::prelude::World),
    /// Called after permissions and before a handler, with its parameters and mutating classification.
    /// The world's `ConnectionLease`, when present, identifies this request's transport.
    pub before: fn(&mut regia_ecs::prelude::World, &str, &Value, bool) -> Result<(), RpcError>,
    /// Runs the handler: called with the method, its mutating classification and the call itself,
    /// which it must run once and which reports whether the handler succeeded. The host catches a
    /// panic here and rolls back the edits of a call that failed; its error answers the request.
    pub around: RequestAround,
}

/// The type of [`RequestLifecycle::around`].
pub type RequestAround = fn(
    &mut regia_ecs::prelude::World,
    &str,
    bool,
    &mut dyn FnMut(&mut regia_ecs::prelude::World) -> bool,
) -> Result<(), RpcError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_connection_event_untracks_a_refused_queue() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener");
        let address = listener.local_addr().expect("address");
        let (seen, event) = bounded(1);
        let (finished, completion) = bounded(1);
        let served = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("connection");
            serve_with_rules(
                stream,
                &ListenerRules::new(TransportLimits::default(), true),
                None,
                None,
                |_| Some(()),
                |_| false,
                |_| Admission::Dispatched,
                |_: &(), request, reply| {
                    assert_eq!(request.method, "project.seat");
                    seen.send(reply).expect("event");
                    Forwarded::Closed
                },
            );
            finished.send(()).expect("completion");
        });
        let _client =
            crate::client::Client::connect(&format!("ws://{address}"), "fixture").expect("handshake");
        let reply = event
            .recv_timeout(Duration::from_secs(90))
            .expect("event hang guard");
        completion
            .recv_timeout(Duration::from_secs(90))
            .expect("completion hang guard");
        served.join().expect("server");
        assert!(
            take_connection(&reply).is_none(),
            "refused event must release its identity"
        );
    }

    #[test]
    fn ordinary_notifications_release_their_reply_without_a_dispatcher() {
        let mut connection = ConnectionGuard::new();
        let (reply, answer) = bounded(1);
        assert!(connection.track(&reply, "app.ping"));
        drop(reply);
        assert!(matches!(
            answer.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
    }

    /// ADR-14183: a fast quit the app thread never takes still ends the process, with the fast
    /// exit's deadline code, after the caller has its `F0006` answer. Before, the connection only
    /// answered `F0006` and a blocked app thread kept the process alive. A child process, since
    /// the exit ends it; the child returns (code 0) if nothing ends it within 30 s.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn an_unanswered_fast_quit_ends_the_process() {
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "server::tests::unanswered_fast_quit_child",
                "--ignored",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("REGIA_UNANSWERED_FAST_QUIT_CHILD", "1")
            .status()
            .expect("child");
        assert_eq!(
            status.code(),
            Some(regia_platform::FAST_EXIT_DEADLINE_CODE),
            "the blocked process must end with the fast-exit deadline code: {status}"
        );
    }

    /// The child of [`an_unanswered_fast_quit_ends_the_process`]: a server whose inbox nothing
    /// takes (the app thread is blocked) gets `quit.request { mode: "fast" }`.
    #[test]
    #[ignore = "run by its parent test, with its environment"]
    fn unanswered_fast_quit_child() {
        if std::env::var_os("REGIA_UNANSWERED_FAST_QUIT_CHILD").is_none() {
            return;
        }
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut client = crate::client::Client::connect(&url, "secret").expect("connects");
        let answer = client.call(
            "quit.request",
            serde_json::json!({ "mode": "fast", "timeout_ms": 50 }),
        );
        let text = match answer {
            Err(crate::client::ClientError::Rpc(error)) => error.message,
            other => panic!("expected an F0006 error, got {other:?}"),
        };
        assert!(text.contains("the process ends now"), "{text}");
        // Bounded: without the exit this child returns and its parent sees code 0.
        let (_keep, never) = bounded::<()>(1);
        let _ = never.recv_timeout(Duration::from_secs(30));
        drop(server);
    }

    /// A clean quit and other methods keep the plain `F0006`: only the fast quit is the host's
    /// decision to end the process without the app thread.
    #[test]
    fn only_a_fast_quit_request_is_a_fast_quit() {
        let request = |method: &str, params: Value| Request {
            jsonrpc: "2.0".into(),
            id: Some(Value::from(1)),
            method: method.into(),
            params,
        };
        assert!(is_fast_quit(&request(
            "quit.request",
            serde_json::json!({ "mode": "fast" })
        )));
        assert!(is_fast_quit(&request(
            "quit.request",
            serde_json::json!({ "mode": " FAST " })
        )));
        assert!(!is_fast_quit(&request("quit.request", serde_json::json!({}))));
        assert!(!is_fast_quit(&request(
            "quit.request",
            serde_json::json!({ "mode": "clean" })
        )));
        assert!(!is_fast_quit(&request(
            "agent.hello",
            serde_json::json!({ "mode": "fast" })
        )));
        assert!(!is_fast_quit(&Request {
            jsonrpc: "1.0".into(),
            id: Some(Value::from(1)),
            method: "quit.request".into(),
            params: serde_json::json!({ "mode": "fast" }),
        }));
        assert!(!is_fast_quit(&Request {
            jsonrpc: "2.0".into(),
            id: None,
            method: "quit.request".into(),
            params: serde_json::json!({ "mode": "fast" }),
        }));
        assert!(!is_fast_quit(&Request {
            jsonrpc: "2.0".into(),
            id: Some(Value::Null),
            method: "quit.request".into(),
            params: serde_json::json!({ "mode": "fast" }),
        }));
    }

    /// A scoped caller without `quit.request` and `play` permission must never end the process
    /// through an unanswered fast quit: the connection answers plain `F0006` and leaves the
    /// watchdog unarmed.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn an_unpermitted_scoped_fast_quit_does_not_end_the_process() {
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "server::tests::unpermitted_scoped_fast_quit_child",
                "--ignored",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("REGIA_UNPERMITTED_SCOPED_FAST_QUIT_CHILD", "1")
            .status()
            .expect("child");
        assert_eq!(
            status.code(),
            Some(0),
            "an unauthorized scoped caller must not end the process: {status}"
        );
    }

    /// The child of [`an_unpermitted_scoped_fast_quit_does_not_end_the_process`]: a scoped server
    /// with a read-only tool scope gets `quit.request { mode: "fast" }` while the inbox is unread.
    #[test]
    #[ignore = "run by its parent test, with its environment"]
    fn unpermitted_scoped_fast_quit_child() {
        if std::env::var_os("REGIA_UNPERMITTED_SCOPED_FAST_QUIT_CHILD").is_none() {
            return;
        }
        let tokens = ToolTokens::default();
        let (token, _) = tokens.issue(ToolScope::new(
            "reader",
            [crate::schema::Permission::Read],
            vec!["agent.hello".into()],
        ));
        let server = start_scoped(tokens, None).expect("scoped server starts");
        let url = format!("ws://{}", server.addr);
        let mut client = crate::client::Client::connect(&url, &token).expect("connects");
        let answer = client.call(
            "quit.request",
            serde_json::json!({ "mode": "fast", "timeout_ms": 50 }),
        );
        let text = match answer {
            Err(crate::client::ClientError::Rpc(error)) => error.message,
            other => panic!("expected an F0006 error, got {other:?}"),
        };
        // Wait past UNANSWERED_FAST_QUIT_GRACE + watchdog grace: if the watchdog was armed this
        // child dies with code 5 before returning.
        let (_keep, never) = bounded::<()>(1);
        let _ = never.recv_timeout(Duration::from_millis(1200));
        assert!(
            !text.contains("the process ends now"),
            "read-only scoped caller must get plain F0006, got: {text}"
        );
        drop(server);
    }

    /// A scoped caller ends a blocked app only while the project and its token still allow it: a
    /// project without `play`, or a token revoked during the wait, leaves the process alone.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_scoped_fast_quit_ends_the_process_only_while_it_is_allowed() {
        let children = ["allowed", "read_only", "revoked"].map(|case| {
            let child = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "server::tests::scoped_fast_quit_child",
                    "--ignored",
                    "--nocapture",
                    "--test-threads",
                    "1",
                ])
                .env("REGIA_SCOPED_FAST_QUIT_CHILD", case)
                .spawn()
                .expect("child");
            (case, child)
        });
        let codes = children.map(|(case, mut child)| (case, child.wait().expect("child ends").code()));
        assert_eq!(
            codes,
            [("allowed", Some(5)), ("read_only", Some(0)), ("revoked", Some(0))]
        );
    }

    /// The child of [`a_scoped_fast_quit_ends_the_process_only_while_it_is_allowed`]: the host polls
    /// its scoped inbox once, then stops, and a tool with `play` asks for the fast quit.
    #[test]
    #[ignore = "run by its parent test, with its environment"]
    fn scoped_fast_quit_child() {
        let Ok(case) = std::env::var("REGIA_SCOPED_FAST_QUIT_CHILD") else {
            return;
        };
        let tokens = ToolTokens::default();
        let (token, scope) = tokens.issue(ToolScope::new(
            "driver",
            [crate::schema::Permission::Read, crate::schema::Permission::Play],
            vec!["quit.request".into()],
        ));
        let server = start_scoped(tokens.clone(), None).expect("scoped server starts");
        let mut world = regia_ecs::prelude::World::new();
        world.insert_resource(crate::AgentPermissions {
            config: crate::AgentConfig {
                read_only: case == "read_only",
                ..crate::AgentConfig::default()
            },
            source: None,
        });
        world.insert_resource(crate::scope::ScopedInbox {
            inbox: server.inbox.clone(),
            tokens: tokens.clone(),
        });
        crate::dispatch::process_scoped_requests(&mut world);
        let url = format!("ws://{}", server.addr);
        let client = std::thread::spawn(move || {
            let mut client = crate::client::Client::connect(&url, &token).expect("connects");
            client.call(
                "quit.request",
                serde_json::json!({ "mode": "fast", "timeout_ms": 50 }),
            )
        });
        if case == "revoked" {
            while server.inbox.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(tokens.revoke(scope.id));
        }
        assert!(client.join().expect("client").is_err(), "nothing answers");
        // Longer than the exit watchdog's grace.
        std::thread::sleep(Duration::from_millis(1500));
    }

    /// Once the app thread has claimed `quit.request { mode: "fast" }` from the inbox (the same
    /// `take_gone` boundary `dispatch::skip_abandoned` uses), a connection timeout must not arm
    /// the 250 ms exit watchdog and cut the app's fast-exit flush short.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn a_claimed_fast_quit_does_not_end_the_process_early() {
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "server::tests::claimed_fast_quit_child",
                "--ignored",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("REGIA_CLAIMED_FAST_QUIT_CHILD", "1")
            .status()
            .expect("child");
        assert_eq!(
            status.code(),
            Some(0),
            "a fast quit already claimed by the app thread must not be cut short: {status}"
        );
    }

    /// The child of [`a_claimed_fast_quit_does_not_end_the_process_early`]: a simulated app thread
    /// claims the fast-quit request before the timeout and holds it while simulating a flush.
    #[test]
    #[ignore = "run by its parent test, with its environment"]
    fn claimed_fast_quit_child() {
        if std::env::var_os("REGIA_CLAIMED_FAST_QUIT_CHILD").is_none() {
            return;
        }
        let server = start("secret".into()).expect("server starts");
        let inbox = server.inbox.clone();
        let (timed_out_tx, timed_out_rx) = bounded::<()>(1);
        let app_thread = std::thread::spawn(move || {
            let inbound = inbox
                .recv_timeout(Duration::from_secs(10))
                .expect("request queued");
            assert_eq!(
                take_gone(&inbound.reply),
                None,
                "app thread claimed the request before timeout"
            );
            let _ = timed_out_rx.recv_timeout(Duration::from_secs(15));
            // Simulate a fast-exit flush outlasting UNANSWERED_FAST_QUIT_GRACE + watchdog grace.
            let (_keep, never) = bounded::<()>(1);
            let _ = never.recv_timeout(Duration::from_millis(1200));
            drop(inbound);
        });
        let url = format!("ws://{}", server.addr);
        let mut client = crate::client::Client::connect(&url, "secret").expect("connects");
        let answer = client.call(
            "quit.request",
            serde_json::json!({ "mode": "fast", "timeout_ms": 50 }),
        );
        let text = match answer {
            Err(crate::client::ClientError::Rpc(error)) => error.message,
            other => panic!("expected an F0006 error, got {other:?}"),
        };
        let _ = timed_out_tx.send(());
        app_thread.join().expect("app thread finished flush");
        assert!(
            !text.contains("the process ends now"),
            "claimed fast quit must not report forced code 5, got: {text}"
        );
        drop(server);
    }

    /// The local transport (Unix domain socket / Windows named pipe) is preferred by
    /// `Client::connect_project`: an unanswered fast quit over it must also answer `F0006` and
    /// end the process with exit code 5.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    fn an_unanswered_fast_quit_over_local_transport_ends_the_process() {
        let status = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "server::tests::unanswered_fast_quit_local_child",
                "--ignored",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("REGIA_UNANSWERED_FAST_QUIT_LOCAL_CHILD", "1")
            .status()
            .expect("child");
        assert_eq!(
            status.code(),
            Some(regia_platform::FAST_EXIT_DEADLINE_CODE),
            "the blocked process over local transport must end with exit code 5: {status}"
        );
    }

    /// The child of [`an_unanswered_fast_quit_over_local_transport_ends_the_process`]: a local
    /// transport server whose inbox nothing drains gets `quit.request { mode: "fast" }`.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows))]
    #[test]
    #[ignore = "run by its parent test, with its environment"]
    fn unanswered_fast_quit_local_child() {
        if std::env::var_os("REGIA_UNANSWERED_FAST_QUIT_LOCAL_CHILD").is_none() {
            return;
        }
        let dir = regia_test_utils::unique_temp_dir("unanswered-fast-quit-local");
        let server = crate::local::start("secret".into(), &dir, None)
            .expect("local server starts")
            .expect("local transport available on this platform");
        let mut client =
            crate::client::Client::connect_local(&server.address, "secret").expect("connects local");
        let answer = client.call(
            "quit.request",
            serde_json::json!({ "mode": "fast", "timeout_ms": 50 }),
        );
        let text = match answer {
            Err(crate::client::ClientError::Rpc(error)) => error.message,
            other => panic!("expected an F0006 error, got {other:?}"),
        };
        assert!(text.contains("the process ends now"), "{text}");
        let (_keep, never) = bounded::<()>(1);
        let _ = never.recv_timeout(Duration::from_secs(10));
        drop(server);
    }

    /// A deliberate exit already begun (such as a fast-exit flush or lost-device teardown) or a
    /// fast quit already claimed by the app thread must never be cut short by the 250 ms watchdog.
    #[test]
    fn fast_quit_watchdog_respects_app_claim_and_in_progress_exit() {
        assert!(should_end_unanswered_fast_quit(false, false));
        assert!(!should_end_unanswered_fast_quit(true, false));
        assert!(!should_end_unanswered_fast_quit(false, true));
        assert!(!should_end_unanswered_fast_quit(true, true));
    }

    /// ADR-10786: keep the complete iOS recovery policy covered on every test host.
    #[test]
    fn a_dead_listener_backs_off_then_rebinds() {
        // iPhone 17 Pro Max, 11-24: after the app came back from the background every accept failed
        // at once (EBADF, then ECONNABORTED) and the loop logged 3.6 million lines in 30 s.
        let mut errors = AcceptErrors::default();
        let mut pauses = Vec::new();
        let mut logged = Vec::new();
        for failure in 1..ACCEPT_FAILURES_BEFORE_REBIND {
            match errors.after_error(true) {
                AcceptStep::Pause { pause, log } => {
                    pauses.push(pause);
                    if log {
                        logged.push(failure);
                    }
                }
                AcceptStep::Rebind => panic!("rebind before {ACCEPT_FAILURES_BEFORE_REBIND} failures"),
            }
        }
        assert_eq!(pauses[0], FIRST_ACCEPT_PAUSE);
        assert!(
            pauses.windows(2).all(|w| w[1] >= w[0]),
            "pauses never shrink: {pauses:?}"
        );
        assert!(pauses.iter().all(|p| *p <= MAX_ACCEPT_PAUSE));
        assert_eq!(logged, [1, 2, 4], "only the 1st, 2nd and 4th failures are logged");
        assert_eq!(errors.after_error(true), AcceptStep::Rebind);
        // After the rebind a fresh run starts from the first pause again.
        errors.on_ok();
        assert_eq!(
            errors.after_error(true),
            AcceptStep::Pause {
                pause: FIRST_ACCEPT_PAUSE,
                log: true
            }
        );
        // A lone aborted connection between successes never escalates.
        for _ in 0..100 {
            errors.on_ok();
            assert!(matches!(errors.after_error(true), AcceptStep::Pause { .. }));
        }
        // A listener that never recovers keeps capped pauses and rebinds every run.
        let mut errors = AcceptErrors::default();
        let mut rebinds = 0;
        for _ in 0..10 * ACCEPT_FAILURES_BEFORE_REBIND {
            match errors.after_error(true) {
                AcceptStep::Pause { pause, .. } => assert!(pause <= MAX_ACCEPT_PAUSE),
                AcceptStep::Rebind => rebinds += 1,
            }
        }
        assert_eq!(rebinds, 10);
    }

    #[cfg(not(target_os = "ios"))]
    #[test]
    fn non_ios_accept_failures_do_not_discard_the_listener() {
        // The device-only fix must preserve desktop/Android behavior. A run of failed accepts
        // need not mean a dead socket: resource exhaustion can leave a healthy listener with
        // queued clients. Dropping that listener discards its backlog instead of retrying it.
        // `serve_listener` sends every error through this policy, including transient errors,
        // with no error-kind or platform check before its Rebind arm drops the socket.
        let mut errors = AcceptErrors::default();
        for failure in 1..=ACCEPT_FAILURES_BEFORE_REBIND {
            assert!(
                !matches!(errors.on_error(), AcceptStep::Rebind),
                "non-iOS accept failure {failure} must not discard the existing listener"
            );
        }
    }

    #[test]
    fn retained_listener_errors_stay_bounded_and_reset_after_success() {
        let mut errors = AcceptErrors::default();
        for failure in 1u32..=1024 {
            let AcceptStep::Pause { pause, log } = errors.after_error(false) else {
                panic!("retained listener must not rebind at failure {failure}");
            };
            assert!(pause <= MAX_ACCEPT_PAUSE);
            assert_eq!(log, failure.is_power_of_two());
            if failure >= 8 {
                assert_eq!(pause, MAX_ACCEPT_PAUSE);
            }
        }
        errors.streak = u32::MAX;
        assert_eq!(
            errors.after_error(false),
            AcceptStep::Pause {
                pause: MAX_ACCEPT_PAUSE,
                log: false
            }
        );
        errors.on_ok();
        assert_eq!(
            errors.after_error(false),
            AcceptStep::Pause {
                pause: FIRST_ACCEPT_PAUSE,
                log: true
            }
        );
    }

    #[test]
    fn lowering_a_lan_seat_rebinds_loopback_and_closes_existing_connections() {
        for (next, external) in [
            (crate::seat::Seat::Assist, false),
            (crate::seat::Seat::Off, false),
            (crate::seat::Seat::Assist, true),
            (crate::seat::Seat::Off, true),
        ] {
            let root = regia_test_utils::unique_temp_dir("seat-lan-rebind");
            std::fs::write(root.join("Regia.toml"), "[agent]\nseat='drive'\n").expect("manifest");
            let server = serve_listener(
                TcpListener::bind("0.0.0.0:0").expect("LAN binding"),
                "tok".into(),
                Some("127.0.0.1".parse().expect("host")),
                ListenerRules::new(TransportLimits::default(), false),
                None,
            )
            .expect("server");
            let mut client =
                crate::client::Client::connect(&format!("ws://127.0.0.1:{}", server.addr.port()), "tok")
                    .expect("old LAN connection");
            let mut world = regia_ecs::prelude::World::new();
            world.insert_resource(crate::AgentSettings {
                project_dir: Some(root.clone()),
            });
            world.insert_resource(server.binding.clone());
            let dir = crate::endpoint::agent_dir(&root);
            crate::endpoint::prepare_dir(&dir).expect("agent dir");
            let endpoint = crate::protocol::Endpoint {
                url: format!("ws://{}", server.addr),
                pid: std::process::id(),
                protocol: crate::protocol::PROTOCOL_VERSION.into(),
                token_file: dir.join("token").display().to_string(),
                app: "seat-test".into(),
            };
            crate::endpoint::write(&dir, &endpoint, "tok").expect("advertise");
            world.insert_resource(crate::AgentEndpoint {
                dir: dir.clone(),
                url: endpoint.url,
            });
            assert_eq!(crate::seat::current(&mut world), crate::seat::Seat::Drive);
            if external {
                crate::seat::write(&root, next).expect("external change");
                crate::seat::refresh_network(&mut world);
                assert_eq!(world.resource::<crate::seat::ProjectSeat>().seat, next);
            } else {
                crate::seat::set_owner(&mut world, next).expect("lower seat");
            }
            let address = server.binding.address();
            assert!(address.ip().is_loopback(), "{address}");
            let (advertised, token) = crate::endpoint::read(&dir).expect("updated endpoint");
            assert_eq!(advertised.url, format!("ws://{address}"));
            assert_eq!(advertised.pid, std::process::id());
            assert_eq!(advertised.app, "seat-test");
            assert_eq!(token, "tok", "rebind preserves the credential");
            assert_eq!(
                world.resource::<crate::AgentEndpoint>().url,
                format!("ws://{address}")
            );
            assert!(
                TcpStream::connect((std::net::Ipv4Addr::new(127, 0, 0, 2), server.addr.port())).is_err(),
                "the wildcard binding must be gone"
            );
            assert!(
                client.call("agent.hello", serde_json::json!({})).is_err(),
                "existing LAN clients must close"
            );
            let _loopback =
                crate::client::Client::connect(&format!("ws://{address}"), "tok").expect("loopback retained");
            std::fs::remove_dir_all(root).expect("cleanup");
        }
    }

    #[test]
    fn the_lan_listener_serves_only_its_dev_host() {
        use tungstenite::client::IntoClientRequest;
        // The dev host is this machine's loopback: the connection is served.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let server = serve_listener(
            listener,
            "secret".into(),
            Some("127.0.0.1".parse().expect("ip")),
            ListenerRules::new(TransportLimits::default(), true),
            None,
        )
        .expect("serves");
        let mut socket = raw_connect(&format!("ws://{}/", server.addr), "secret");
        socket
            .send(Message::Text(
                r#"{"jsonrpc":"2.0","id":1,"method":"app.ping","params":{}}"#.into(),
            ))
            .expect("send");
        let inbound = server
            .inbox
            .recv_timeout(Duration::from_secs(120))
            .expect("the dev host's request reaches the world");
        assert_eq!(inbound.request.method, "app.ping");
        drop(inbound);
        drop(socket);

        // Another dev host: this machine is a stranger, closed before the handshake.
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let server = serve_listener(
            listener,
            "secret".into(),
            Some("192.168.77.77".parse().expect("ip")),
            ListenerRules::new(TransportLimits::default(), true),
            None,
        )
        .expect("serves");
        let mut request = format!("ws://{}/", server.addr)
            .into_client_request()
            .expect("request");
        request
            .headers_mut()
            .insert("authorization", "Bearer secret".parse().expect("auth"));
        let stream = TcpStream::connect(server.addr).expect("tcp connects before the filter");
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .expect("read timeout");
        assert!(
            tungstenite::client(request, stream).is_err(),
            "a peer that is not the dev host got a handshake"
        );
        assert!(server.inbox.try_recv().is_err());
    }

    /// An IPv4 dev host matches its IPv4-mapped form on a dual-stack socket, nothing else.
    #[test]
    fn the_peer_check_takes_the_mapped_form() {
        let host: IpAddr = "192.168.1.20".parse().expect("ip");
        assert!(peer_matches(host, host));
        assert!(peer_matches("::ffff:192.168.1.20".parse().expect("ip"), host));
        assert!(!peer_matches("192.168.1.21".parse().expect("ip"), host));
        assert!(!peer_matches("fe80::1".parse().expect("ip"), host));
    }

    /// The route probe sends nothing and finds the loopback address for a loopback host.
    #[test]
    fn the_local_address_toward_loopback_is_loopback() {
        let local = local_address_toward("127.0.0.1".parse().expect("ip")).expect("route");
        assert!(local.is_loopback(), "{local}");
    }

    /// `docs/security/threat-model.md`: the listener is on loopback, on a port the OS picked. The
    /// other process-wide listener, the scoped one, keeps the same rule.
    #[test]
    fn the_server_binds_loopback_on_an_os_picked_port() {
        let server = start("t".into()).expect("binds");
        assert!(server.addr.ip().is_loopback(), "{}", server.addr);
        assert_ne!(server.addr.port(), 0);
        let scoped = start_scoped(ToolTokens::default(), None).expect("binds");
        assert!(scoped.addr.ip().is_loopback(), "{}", scoped.addr);
        assert_ne!(scoped.addr.port(), 0);
    }

    /// `docs/security/threat-model.md`: a frame over `MAX_FRAME_BYTES` ends that connection; the
    /// listener goes on serving the next one.
    #[test]
    fn a_frame_over_the_cap_closes_that_connection_only() {
        let (tx, rx) = bounded(4);
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (stream, _) = listener.accept().expect("accept");
                serve_connection(stream, "secret", &tx, None);
            }
        });
        let mut socket = raw_connect(&format!("ws://{addr}/"), "secret");
        // Bounds a hang only.
        socket
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(120)))
            .expect("read timeout");
        // A real request, so that without the cap it would reach the world.
        let huge = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"app.ping","params":{{"pad":"{}"}}}}"#,
            "x".repeat(MAX_FRAME_BYTES + 1)
        );
        let sent = socket.send(Message::Text(huge.into()));
        if sent.is_ok() {
            assert!(
                !matches!(socket.read(), Ok(Message::Text(_))),
                "an oversized frame got an answer"
            );
        }
        assert!(rx.try_recv().is_err(), "an oversized frame reached the world");
        drop(socket);
        let mut next = raw_connect(&format!("ws://{addr}/"), "secret");
        next.send(Message::Text(
            r#"{"jsonrpc":"2.0","id":1,"method":"app.ping","params":{}}"#.into(),
        ))
        .expect("send");
        let inbound = rx
            .recv_timeout(Duration::from_secs(120))
            .expect("the next connection works");
        assert_eq!(inbound.request.method, "app.ping");
        drop(inbound);
        drop(next);
        server.join().expect("server thread");
    }

    /// ADR-3206: the handshake read deadline must not restart on every read, or a peer trickling
    /// the handshake keeps its slot. Bytes are waiting here, and the read still fails: the
    /// deadline does not depend on how the bytes arrive, and no clock race is involved.
    #[test]
    fn a_read_past_the_handshake_deadline_fails_even_with_bytes_waiting() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        client.write_all(b"GET / HTTP/1.1\r\n").expect("bytes");
        let mut buf = [0_u8; 4];
        let mut stream = DeadlineStream::new(server.try_clone().expect("clone"), Duration::ZERO);
        assert_eq!(
            stream.read(&mut buf).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::TimedOut)
        );
        // Cleared after authentication: the same socket reads the same bytes.
        stream.end_handshake().expect("cleared");
        assert_eq!(stream.read(&mut buf).expect("reads"), 4);
    }

    /// The byte cap counts every read of the handshake, and ends with it.
    #[test]
    fn a_handshake_past_its_byte_cap_is_refused() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let mut client = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        let sender = std::thread::spawn(move || {
            // The reader stops at the cap, so the rest may be refused.
            let _ = client.write_all(&vec![b'a'; MAX_HANDSHAKE_READ + 4096]);
            client
        });
        let mut stream = DeadlineStream::new(server, Duration::from_secs(120));
        let mut buf = vec![0_u8; 64 * 1024];
        let mut read = 0;
        let error = loop {
            match stream.read(&mut buf) {
                Ok(0) => panic!("the stream ended after {read} bytes without a refusal"),
                Ok(n) => read += n,
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
        assert_eq!(read, MAX_HANDSHAKE_READ);
        stream.end_handshake().expect("cleared");
        assert!(stream.read(&mut buf).expect("reads on") > 0);
        drop(stream);
        let _ = sender.join();
    }

    use serde_json::json;

    #[test]
    fn handshake_with_an_origin_header_is_refused() {
        let build = |origin: Option<&str>| {
            let mut builder = HttpRequest::builder().header("authorization", "Bearer secret");
            if let Some(origin) = origin {
                builder = builder.header("origin", origin);
            }
            builder.body(()).expect("request")
        };
        assert!(authorised(&build(None), "secret"));
        assert!(!authorised(&build(Some("http://evil.test")), "secret"));
    }

    /// audit-agent-sec (Medium): a socket that never sends the HTTP upgrade used to block its
    /// connection thread (and its slot) forever. With the deadline the thread returns and the
    /// slot is released; an authenticated connection then has no read deadline.
    #[test]
    fn a_silent_handshake_gives_its_slot_back() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let live = Arc::new(AtomicUsize::new(0));
        let silent = TcpStream::connect(addr).expect("connect");
        let (stream, _) = listener.accept().expect("accept");
        let slot = ConnectionSlot::take(&live).expect("slot");
        assert_eq!(live.load(Ordering::Acquire), 1);
        let served = std::thread::spawn(move || {
            let _slot = slot;
            serve_with_deadline(
                stream,
                Duration::from_millis(50),
                None,
                |_| Some(()),
                |_: &(), _, _| Forwarded::Closed,
            );
        });
        // Joining proves the thread returned although the client never wrote a byte.
        served.join().expect("serve returned");
        assert_eq!(live.load(Ordering::Acquire), 0, "the slot is released");
        drop(silent);
    }

    /// The deadline is gone once the handshake succeeded: an authenticated client that is idle
    /// longer than the handshake deadline is still served.
    #[test]
    fn an_authenticated_idle_client_outlives_the_handshake_deadline() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (seen_tx, seen_rx) = bounded::<String>(1);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            serve_with_deadline(
                stream,
                Duration::from_millis(20),
                None,
                |_| Some(()),
                move |_: &(), request, _| {
                    let _ = seen_tx.send(request.method);
                    Forwarded::Closed
                },
            );
        });
        use tungstenite::client::IntoClientRequest as _;
        let request = format!("ws://{addr}/").into_client_request().expect("request");
        let (mut client, _) =
            tungstenite::client(request, TcpStream::connect(addr).expect("connect")).expect("handshake");
        // Idle past the handshake deadline: the server side must not time the read out. The
        // client waits on a timed-out probe socket read rather than a sleep.
        let probe = TcpListener::bind(("127.0.0.1", 0)).expect("probe");
        let idle = TcpStream::connect(probe.local_addr().expect("probe addr")).expect("probe connect");
        idle.set_read_timeout(Some(Duration::from_millis(100)))
            .expect("probe timeout");
        let _ = std::io::Read::read(&mut &idle, &mut [0u8; 1]);
        client
            .send(Message::Text(
                r#"{"jsonrpc":"2.0","id":1,"method":"agent.ping","params":{}}"#.into(),
            ))
            .expect("send after idling");
        assert_eq!(seen_rx.recv().expect("request reached forward"), "agent.ping");
        server.join().expect("server");
    }

    /// audit-agent-sec (Medium): notifications are not answered, so a connection read frame after
    /// frame and one client could queue the whole inbox. Now at most `MAX_QUEUED_NOTIFICATIONS`
    /// wait for the world; the next one is read once the oldest is handled.
    #[test]
    fn a_connection_queues_a_bounded_number_of_notifications() {
        use std::sync::Mutex;
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (seen_tx, seen_rx) = crossbeam_channel::unbounded::<String>();
        // The "world": holds every reply sender until the test lets them go.
        let held: Arc<Mutex<Vec<Sender<Response>>>> = Arc::default();
        let world = Arc::clone(&held);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            serve_with_deadline(
                stream,
                HANDSHAKE_TIMEOUT,
                None,
                |_| Some(()),
                move |_: &(), request, reply| {
                    world
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(reply);
                    let _ = seen_tx.send(request.method);
                    Forwarded::Sent
                },
            );
        });
        use tungstenite::client::IntoClientRequest as _;
        let request = format!("ws://{addr}/").into_client_request().expect("request");
        let (mut client, _) =
            tungstenite::client(request, TcpStream::connect(addr).expect("connect")).expect("handshake");
        let total = 3 * MAX_QUEUED_NOTIFICATIONS;
        for n in 0..total {
            client
                .send(Message::Text(
                    format!(r#"{{"jsonrpc":"2.0","method":"note.{n}","params":{{}}}}"#).into(),
                ))
                .expect("send");
        }
        let mut seen = Vec::new();
        while seen.len() < total {
            // A burst never exceeds the cap plus the one that waits on the oldest.
            let first = seen_rx.recv().expect("forwarded");
            seen.push(first);
            while let Ok(more) = seen_rx.try_recv() {
                seen.push(more);
            }
            let held_now = held
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len();
            assert!(held_now <= MAX_QUEUED_NOTIFICATIONS + 1, "{held_now} queued");
            // The world handles everything it holds.
            held.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        let expected: Vec<String> = (0..total).map(|n| format!("note.{n}")).collect();
        assert_eq!(seen, expected, "in order, none lost");
        drop(client);
        server.join().expect("server");
    }

    /// audit-v035-conc M5: forwarding used a blocking send, so while the world did not poll a
    /// full inbox a connection stayed parked past its request's own timeout. A request that is
    /// not taken within its `timeout_ms` (plus the grace) is answered `F0006`.
    #[test]
    fn a_request_the_world_does_not_take_in_time_is_answered() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        // A zero-capacity inbox nobody receives from: every send waits, as on a full inbox.
        let (inbox, _held) = bounded::<Inbound>(0);
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            serve_connection(stream, "secret", &inbox, None);
        });
        let mut socket = raw_connect(&format!("ws://{addr}/"), "secret");
        // Bounds a hang only: the answer comes after the request's 1 ms plus the grace.
        socket
            .get_mut()
            .set_read_timeout(Some(HANDLER_DEADLINE_GRACE * 12))
            .expect("read timeout");
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":7,"method":"app.ping","params":{"timeout_ms":1}}"#,
        );
        let error = response.error.expect("an error answer");
        assert_eq!(error.code, protocol::TIMEOUT, "{error:?}");
        drop(socket);
        server.join().expect("server thread");
    }

    fn request_with(params: Value) -> Request {
        Request {
            jsonrpc: "2.0".into(),
            id: Some(Value::from(1)),
            method: "play.wait_until".into(),
            params,
        }
    }

    /// A request's own deadline gets the grace, so a handler that answers at `timeout_ms`
    /// (`play.wait_until`'s `satisfied: false`) is heard instead of an F0006 timeout.
    #[test]
    fn a_request_deadline_gets_the_handler_grace() {
        assert_eq!(timeout_for(&request_with(json!({}))), DEFAULT_TIMEOUT);
        assert_eq!(
            timeout_for(&request_with(json!({ "timeout_ms": 20_000 }))),
            Duration::from_millis(20_000) + HANDLER_DEADLINE_GRACE
        );
        // Audit v0.2.12: a huge deadline parked a connection slot for ever; it is capped.
        assert_eq!(
            timeout_for(&request_with(json!({ "timeout_ms": u64::MAX }))),
            MAX_REQUEST_TIMEOUT + HANDLER_DEADLINE_GRACE
        );
    }

    /// `seeing.capture_sequence` / `seeing.contact_sheet` document a 60 s answer deadline when
    /// `timeout_ms` is absent; the connection must wait that long, not the 30 s default.
    #[test]
    fn long_default_methods_wait_sixty_seconds() {
        let mut req = request_with(json!({}));
        req.method = "seeing.capture_sequence".into();
        assert_eq!(timeout_for(&req), Duration::from_secs(60));
        req.method = "seeing.contact_sheet".into();
        assert_eq!(timeout_for(&req), Duration::from_secs(60));
    }

    /// Seeded fuzz of the frame parser: random bytes, truncations and mutations of a valid request,
    /// and deep nesting never panic (or overflow the stack); every refusal is `F0005` with a null
    /// id.
    #[test]
    fn frame_parsing_survives_hostile_text() {
        let valid = r#"{"jsonrpc":"2.0","id":7,"method":"agent.hello","params":{"client":"fuzz"}}"#;
        assert!(parse_request(valid).is_ok());
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        let alphabet: &[u8] = br#"{}[]":,0123456789.eE+-truefalsnul \u00e9\"jsonrpcidmethodparams"#;
        let mut cases: Vec<String> = vec![
            String::new(),
            "null".into(),
            "[]".into(),
            "[{}]".into(),
            r#"{"jsonrpc":"2.0"}"#.into(),
            r#"{"jsonrpc":"2.0","method":5}"#.into(),
            r#"{"jsonrpc":"2.0","method":"x","id":1e999}"#.into(),
            format!(
                r#"{{"jsonrpc":"2.0","method":"x","params":{}{}}}"#,
                "[".repeat(100_000),
                "]".repeat(100_000)
            ),
            format!(
                r#"{{"jsonrpc":"2.0","method":"x","params":{}1{}}}"#,
                "{\"a\":".repeat(10_000),
                "}".repeat(10_000)
            ),
            "\u{feff}{}".into(),
        ];
        for cut in 0..valid.len() {
            if valid.is_char_boundary(cut) {
                cases.push(valid[..cut].to_string());
            }
        }
        for _ in 0..2000 {
            let len = (next() % 64) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            cases.push(String::from_utf8_lossy(&bytes).into_owned());
            let mut mutated = valid.as_bytes().to_vec();
            let at = (next() % mutated.len() as u64) as usize;
            mutated[at] = alphabet[(next() % alphabet.len() as u64) as usize];
            cases.push(String::from_utf8_lossy(&mutated).into_owned());
        }
        for text in &cases {
            // The bounded parse answers exactly what a plain parse into the derived shape answers.
            let plain = serde_json::from_str::<Request>(text).ok();
            let bounded = parse_request(text).ok();
            assert_eq!(
                plain.and_then(|r| serde_json::to_string(&r).ok()),
                bounded.and_then(|r| serde_json::to_string(&r).ok()),
                "{text:?}"
            );
            match parse_request(text) {
                Ok(_) => {}
                Err(response) => {
                    let response = *response;
                    assert_eq!(response.id, Value::Null);
                    let error = response.error.expect("an error response");
                    assert_eq!(error.code, protocol::PARSE_ERROR);
                    assert_eq!(
                        error.data.as_ref().and_then(|d| d["code"].as_str()),
                        Some("F0005")
                    );
                }
            }
        }
    }

    /// A request nested past the budget is refused before the parse: with a parse budget of nothing
    /// the refusal is still about the nesting. One level less is parsed.
    #[test]
    fn a_request_nested_past_the_budget_is_refused_before_the_parse() {
        // The envelope is one level of its own.
        let request = |depth: usize| {
            format!(
                r#"{{"jsonrpc":"2.0","id":3,"method":"x","params":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        let deep = request(json_depth::MAX_JSON_DEPTH);
        let refused = *parse_request_within(&deep, 0).expect_err("too deep");
        assert_eq!(refused.id, Value::Null);
        let error = refused.error.expect("an error");
        assert_eq!(error.code, protocol::PARSE_ERROR);
        let data = error.data.expect("data");
        assert_eq!(data["error_code"], json_depth::JSON_TOO_DEEP);
        assert_eq!(data["code"], "F0005");
        assert!(parse_request(&request(json_depth::MAX_JSON_DEPTH - 1)).is_ok());
    }

    /// A request whose parse would pass the budget answers `request_too_large` (INVALID_REQUEST,
    /// null id) instead of being built (audit review M2, ADR-2306); one byte of budget more than it
    /// needs parses it.
    #[test]
    fn a_request_over_the_parse_budget_is_refused() {
        let items = 1000;
        let text = format!(
            r#"{{"jsonrpc":"2.0","id":3,"method":"play.step","params":{{"list":[{}0]}}}}"#,
            "0,".repeat(items - 1)
        );
        let refused = *parse_request_within(&text, 8 * 1024).expect_err("over 8 KiB parsed");
        assert_eq!(refused.id, Value::Null);
        let error = refused.error.expect("an error");
        assert_eq!(error.code, protocol::INVALID_REQUEST);
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(REQUEST_TOO_LARGE)
        );
        let request = parse_request_within(&text, 1024 * 1024).expect("within 1 MiB");
        assert_eq!(request.params["list"].as_array().map(Vec::len), Some(items));
        // Strings and keys count their bytes.
        let long = format!(
            r#"{{"jsonrpc":"2.0","method":"x","params":{{"s":"{}"}}}}"#,
            "a".repeat(20_000)
        );
        assert!(parse_request_within(&long, 16 * 1024).is_err());
        assert!(parse_request_within(&long, 64 * 1024).is_ok());
    }

    /// At the real budget: a message of 4.5 million zeros (9 MB of text, well under the 32 MiB
    /// message cap) would build about 144 MB of values and is refused; the largest array a contract
    /// allows (1,048,576 numbers) still parses.
    #[test]
    fn the_real_budget_refuses_amplification_and_keeps_the_largest_contract_call() {
        let zeros = |n: usize| {
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"x","params":{{"heights":[{}0]}}}}"#,
                "0,".repeat(n - 1)
            )
        };
        let refused = *parse_request(&zeros(4_500_000)).expect_err("amplified");
        assert_eq!(
            refused
                .error
                .and_then(|e| e.data)
                .and_then(|d| d["code"].as_str().map(str::to_owned)),
            Some(REQUEST_TOO_LARGE.to_owned())
        );
        let kept = parse_request(&zeros(1_048_576)).expect("the contract's largest array");
        assert_eq!(kept.params["heights"].as_array().map(Vec::len), Some(1_048_576));
    }

    /// A repeated envelope field is refused as before; a repeated key elsewhere keeps the last value.
    #[test]
    fn repeated_keys_behave_as_the_plain_parse() {
        assert!(parse_request(r#"{"jsonrpc":"2.0","method":"a","method":"b"}"#).is_err());
        assert!(serde_json::from_str::<Request>(r#"{"jsonrpc":"2.0","method":"a","method":"b"}"#).is_err());
        let request = parse_request(r#"{"jsonrpc":"2.0","method":"a","params":{"k":1,"k":2},"x":1,"x":2}"#)
            .expect("inner repeats are fine");
        assert_eq!(request.params["k"], 2);
    }

    use tungstenite::client::IntoClientRequest;

    /// Opens a raw WebSocket to the server with the bearer token (no JSON-RPC framing), so tests
    /// can send arbitrary malformed messages.
    fn raw_connect(url: &str, token: &str) -> tungstenite::WebSocket<TcpStream> {
        let mut req = url.into_client_request().expect("client request");
        let auth: tungstenite::http::HeaderValue = format!("Bearer {token}").parse().expect("auth");
        req.headers_mut().insert("authorization", auth);
        let host = req.uri().host().unwrap_or("127.0.0.1").to_string();
        let port = req.uri().port_u16().unwrap_or(80);
        let stream = TcpStream::connect((host.as_str(), port)).expect("tcp");
        let (socket, _) = tungstenite::client(req, stream).expect("handshake");
        socket
    }

    /// Sends `text` and reads the next text response.
    fn send_text(socket: &mut tungstenite::WebSocket<TcpStream>, text: &str) -> Response {
        socket.send(Message::Text(text.into())).expect("send");
        match socket.read() {
            Ok(Message::Text(t)) => serde_json::from_str(t.as_str()).expect("valid JSON-RPC response"),
            other => panic!("expected a text response, got {other:?}"),
        }
    }

    /// A progress poll on an inbox with one free place, over a real connection.
    fn serve_on_small_inbox(
        board: RenderOutBoard,
    ) -> (std::net::SocketAddr, Sender<Inbound>, Receiver<Inbound>) {
        let (inbox, drained) = bounded(1);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let conn_inbox = inbox.clone();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                serve_connection(stream, "secret", &conn_inbox, Some(&board));
            }
        });
        (addr, inbox, drained)
    }

    fn filler() -> Inbound {
        let (reply, _) = bounded(1);
        let request = parse_request(r#"{"jsonrpc":"2.0","id":1,"method":"agent.ping","params":{}}"#)
            .expect("well-formed");
        Inbound { request, reply }
    }

    /// ADR-2728: a poll finds a full inbox while the app thread is inside a long step (a stalled
    /// output, its inbox full of polls answered earlier): the board answers it, not `F0006`.
    #[test]
    fn a_full_inbox_does_not_keep_a_poll_from_the_board() {
        let board = RenderOutBoard::default();
        board.enter(
            4,
            serde_json::json!({ "job": 4, "status": "running", "frame": 3 }),
            &[],
            true,
        );
        let (addr, inbox, drained) = serve_on_small_inbox(board.clone());
        inbox.try_send(filler()).map_err(|_| ()).expect("fills the inbox");
        let mut socket = raw_connect(&format!("ws://{addr}/"), "secret");
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":9,"method":"render.out_progress","params":{"job":4}}"#,
        );
        let result = response.result.expect("answered from the board");
        assert_eq!(result["app_busy"], serde_json::json!(true), "{result}");
        assert_eq!(result["frame"], serde_json::json!(3), "{result}");
        assert_eq!(drained.len(), 1, "only the filler is queued");
        // Off the board, a full inbox is the app's to drain: the poll gets F0006 as any request.
        board.leave();
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":10,"method":"render.out_progress","params":{"timeout_ms":1}}"#,
        );
        let error = response.error.expect("no place");
        assert_eq!(error.data.expect("data")["code"], serde_json::json!("F0006"));
    }

    /// ADR-2728: a cancel on a full inbox wakes the app thread before it waits for a place: that
    /// thread, stalled on the output, is what would make the place. Other requests do not.
    #[test]
    fn a_cancel_on_a_full_inbox_wakes_the_stalled_app_thread() {
        let (inbox, _drained) = bounded(1);
        let request = |method: &str| Inbound {
            request: parse_request(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"timeout_ms":1}}}}"#
            ))
            .expect("well-formed"),
            reply: bounded(1).0,
        };
        inbox.try_send(filler()).map_err(|_| ()).expect("fills the inbox");
        let before = crate::render_out::cancel_notes();
        assert!(matches!(
            queue_within(&inbox, request("render.out_cancel"), None),
            Forwarded::Busy(_)
        ));
        assert!(
            crate::render_out::cancel_notes() > before,
            "woken with no place free"
        );
    }

    /// ADR-2728: the board is read again while a poll waits: a long step that begins after the poll
    /// was queued (the frame ran past the first wait with no step running) still answers it.
    #[test]
    fn a_waiting_poll_finds_a_step_that_began_after_its_first_look() {
        let board = RenderOutBoard::default();
        let (keep, reply_rx) = bounded(1);
        let waiting = std::thread::spawn({
            let board = board.clone();
            move || {
                let params = serde_json::json!({});
                await_progress(&reply_rx, &board, &params, Duration::from_secs(600), Some(&keep))
            }
        });
        // The first look found no step.
        while board.reads() == 0 {
            std::thread::yield_now();
        }
        board.enter(
            4,
            serde_json::json!({ "job": 4, "status": "running", "frame": 0 }),
            &[],
            true,
        );
        match waiting.join().expect("the wait ends") {
            Some(ProgressAnswer::Board(answer)) => {
                assert_eq!(answer["app_busy"], serde_json::json!(true), "{answer}");
            }
            Some(ProgressAnswer::App(_)) => panic!("the app never answered"),
            None => panic!("the poll timed out"),
        }
    }

    /// ADR-2582: while the board says the app thread is inside a render-out step, a progress poll
    /// the world has not taken is answered from the board, and the queued request is marked so the
    /// world skips it. Here the world never drains its inbox at all.
    #[test]
    fn a_progress_poll_is_answered_from_a_busy_board_and_marked_for_the_world() {
        let server = start("secret".into()).expect("server");
        server.progress.enter(
            4,
            serde_json::json!({ "job": 4, "status": "running", "phase": "warmup", "frame": 0, "warming": true }),
            &[],
            true,
        );
        let mut socket = raw_connect(&format!("ws://{}/", server.addr), "secret");
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":9,"method":"render.out_progress","params":{"job":4}}"#,
        );
        let result = response.result.expect("answered from the board");
        assert_eq!(result["app_busy"], serde_json::json!(true), "{result}");
        assert_eq!(result["warming"], serde_json::json!(true), "{result}");
        assert_eq!(response.id, serde_json::json!(9));
        let queued = server
            .inbox
            .try_recv()
            .expect("the poll was queued for the world");
        assert_eq!(take_gone(&queued.reply), Some(Gone::AnsweredFromBoard));
        // Off the board (no step running), a poll waits for the world, which answers it.
        server.progress.leave();
        let world = std::thread::spawn({
            let inbox = server.inbox.clone();
            move || {
                let inbound = inbox.recv().expect("queued");
                let _ = inbound.reply.send(Response::ok(
                    serde_json::json!(10),
                    serde_json::json!({ "from": "world" }),
                ));
            }
        });
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":10,"method":"render.out_progress","params":{}}"#,
        );
        assert_eq!(
            response.result.expect("the world's answer")["from"],
            serde_json::json!("world")
        );
        world.join().expect("world");
    }

    /// A project's own credential reads the board like any other caller: the app thread cannot
    /// dispatch the poll while it is inside the step. A run grant is scoped by dispatch, so its poll
    /// waits for the app.
    #[test]
    fn the_board_answers_the_project_credential_and_not_a_run_grant() {
        let project = regia_test_utils::unique_drive_project("board-project-credential");
        let grants = crate::automation::AutomationTokens::new(project.clone());
        grants.issue_device_launch("grant".into());
        let server = start_project_grants(
            "secret".into(),
            0,
            None,
            ListenerRules::new(TransportLimits::default(), false),
            project.join(".regia"),
            grants,
        )
        .expect("server");
        server.progress.enter(
            4,
            serde_json::json!({ "job": 4, "status": "running", "frame": 0 }),
            &[],
            true,
        );
        let url = format!("ws://{}/", server.addr);
        let mut socket = raw_connect(&url, "secret");
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":9,"method":"render.out_progress","params":{"job":4}}"#,
        );
        let result = response.result.expect("answered from the board");
        assert_eq!(result["app_busy"], serde_json::json!(true), "{result}");
        let before = crate::render_out::cancel_notes();
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":10,"method":"render.out_cancel","params":{"timeout_ms":1}}"#,
        );
        assert!(response.error.is_some(), "the app never dispatched the cancel");
        assert!(
            crate::render_out::cancel_notes() > before,
            "the stalled step is woken"
        );
        let mut socket = raw_connect(&url, "grant");
        let response = send_text(
            &mut socket,
            r#"{"jsonrpc":"2.0","id":11,"method":"render.out_progress","params":{"job":4,"timeout_ms":1}}"#,
        );
        let error = response.error.expect("not answered from the board");
        assert_eq!(error.data.expect("data")["code"], serde_json::json!("F0006"));
        std::fs::remove_dir_all(project).ok();
    }

    #[test]
    fn connection_slots_are_capped_and_released() {
        let live = Arc::new(AtomicUsize::new(0));
        let slots: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| ConnectionSlot::take(&live).expect("under the cap"))
            .collect();
        assert!(ConnectionSlot::take(&live).is_none(), "over the cap");
        assert_eq!(live.load(Ordering::Acquire), MAX_CONNECTIONS);
        drop(slots);
        assert!(ConnectionSlot::take(&live).is_some(), "slots free on drop");
    }

    #[test]
    fn token_comparison() {
        assert!(constant_time_eq(b"Bearer abc", b"Bearer abc"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer abd"));
        assert!(!constant_time_eq(b"Bearer abc", b"Bearer ab"));
    }

    #[test]
    fn rejects_bad_token_and_answers_good_one() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        // Wrong token: handshake fails.
        assert!(crate::client::Client::connect(&url, "wrong").is_err());
        // Right token: a request reaches the inbox and the reply comes back.
        let inbox = server.inbox.clone();
        let echo = std::thread::spawn(move || {
            if let Ok(inbound) = inbox.recv_timeout(Duration::from_secs(5)) {
                let id = inbound.request.id.clone().unwrap_or(Value::Null);
                let _ = inbound.reply.send(Response::ok(
                    id,
                    serde_json::json!({ "method": inbound.request.method }),
                ));
            }
        });
        let mut client = crate::client::Client::connect(&url, "secret").expect("connects");
        let result = client
            .call("agent.hello", serde_json::json!({}))
            .expect("answered");
        assert_eq!(result["method"], "agent.hello");
        let _ = echo.join();
    }

    /// ADR-2396: a queued `render.out_cancel` is noted before the caller waits for its answer, so
    /// an app thread waiting on a stalled render-out output stops waiting and handles it.
    #[test]
    fn a_queued_render_out_cancel_is_noted_for_a_waiting_app_thread() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let inbox = server.inbox.clone();
        let echo = std::thread::spawn(move || {
            if let Ok(inbound) = inbox.recv_timeout(Duration::from_secs(30)) {
                let id = inbound.request.id.clone().unwrap_or(Value::Null);
                let _ = inbound.reply.send(Response::ok(id, serde_json::json!({})));
            }
        });
        let before = crate::render_out::cancel_notes();
        let mut client = crate::client::Client::connect(&url, "secret").expect("connects");
        client
            .call("render.out_cancel", serde_json::json!({}))
            .expect("answered");
        assert!(crate::render_out::cancel_notes() > before);
        let _ = echo.join();
    }

    #[test]
    fn malformed_json_is_answered_with_a_parse_error() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut socket = raw_connect(&url, "secret");
        let response = send_text(&mut socket, "{ not json");
        let error = response.error.expect("an error response");
        assert_eq!(error.code, protocol::PARSE_ERROR);
    }

    #[test]
    fn non_object_json_is_a_parse_error() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut socket = raw_connect(&url, "secret");
        for junk in ["[1, 2, 3]", "\"a string\"", "42", "null"] {
            let response = send_text(&mut socket, junk);
            let error = response.error.expect("an error response");
            assert_eq!(error.code, protocol::PARSE_ERROR, "{junk}");
        }
    }

    #[test]
    fn missing_method_field_is_a_parse_error() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut socket = raw_connect(&url, "secret");
        let response = send_text(&mut socket, r#"{"jsonrpc":"2.0","id":1}"#);
        let error = response.error.expect("an error response");
        assert_eq!(error.code, protocol::PARSE_ERROR);
    }

    #[test]
    fn binary_message_is_rejected() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut socket = raw_connect(&url, "secret");
        socket.send(Message::Binary(vec![1, 2, 3].into())).expect("send");
        let response = match socket.read() {
            Ok(Message::Text(t)) => serde_json::from_str::<Response>(t.as_str()).expect("response"),
            other => panic!("expected a text response, got {other:?}"),
        };
        let error = response.error.expect("an error response");
        assert_eq!(error.code, protocol::INVALID_REQUEST);
    }

    fn tool_scope() -> ToolScope {
        ToolScope::new(
            "fixture",
            [crate::schema::Permission::Read],
            vec!["agent.*".to_string()],
        )
    }

    /// Answers one scoped request with the caller's tool name (or never, when `inbox` closes).
    fn echo_scoped(inbox: Receiver<ScopedInbound>) -> std::thread::JoinHandle<Option<String>> {
        std::thread::spawn(move || {
            let inbound = inbox.recv_timeout(Duration::from_secs(30)).ok()?;
            let id = inbound.request.id.clone().unwrap_or(Value::Null);
            let tool = inbound.scope.tool.clone();
            let _ = inbound.reply.send(Response::ok(
                id,
                serde_json::json!({ "tool": tool, "method": inbound.request.method }),
            ));
            Some(tool)
        })
    }

    /// A live scoped token connects and its requests reach the scoped inbox with the scope; the
    /// master token, a wrong token and no token are refused at the handshake; the wake hook runs
    /// once per queued request.
    #[test]
    fn scoped_tokens_connect_with_their_scope_and_wake_the_host() {
        let tokens = ToolTokens::new();
        let (token, scope) = tokens.issue(tool_scope());
        let woken = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&woken);
        let wake: WakeHook = Arc::new(move || {
            counter.fetch_add(1, Ordering::AcqRel);
        });
        let server = start_scoped(tokens.clone(), Some(wake)).expect("scoped server starts");
        let url = format!("ws://{}", server.addr);
        assert!(crate::client::Client::connect(&url, "wrong").is_err());
        assert!(crate::client::Client::connect(&url, "").is_err());
        let master = start("master".into()).expect("master server starts");
        assert!(
            crate::client::Client::connect(&url, "master").is_err(),
            "the master token does not open the scoped listener"
        );
        assert!(
            crate::client::Client::connect(&format!("ws://{}", master.addr), &token).is_err(),
            "a scoped token does not open the master listener"
        );

        let echo = echo_scoped(server.inbox.clone());
        let mut client = crate::client::Client::connect(&url, &token).expect("scoped token connects");
        let result = client
            .call("agent.hello", serde_json::json!({}))
            .expect("answered");
        assert_eq!(result["tool"], "fixture");
        assert_eq!(result["method"], "agent.hello");
        assert_eq!(echo.join().ok().flatten().as_deref(), Some("fixture"));
        assert_eq!(woken.load(Ordering::Acquire), 1, "one queued request, one wake");
        assert!(tokens.is_live(scope.id));
    }

    /// ADR-7393: a request the master listener queues runs the app wake hook, so a host whose
    /// event loop sleeps (the editor's 1 Hz idle keep-alive) reads it on the next frame. Other
    /// tests' servers may wake the hook while it is set, so the count is a lower bound.
    #[test]
    fn a_queued_master_request_wakes_the_app_host() {
        let woken = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&woken);
        set_app_wake(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::AcqRel);
        })));
        let server = start("app-wake".into()).expect("server starts");
        let inbox = server.inbox.clone();
        let answer = std::thread::spawn(move || {
            let inbound = inbox.recv_timeout(Duration::from_secs(30)).ok()?;
            let id = inbound.request.id.clone().unwrap_or(Value::Null);
            inbound.reply.send(Response::ok(id, serde_json::json!({}))).ok()
        });
        let mut client =
            crate::client::Client::connect(&format!("ws://{}", server.addr), "app-wake").expect("connects");
        client
            .call("agent.hello", serde_json::json!({}))
            .expect("answered");
        set_app_wake(None);
        assert!(answer.join().ok().flatten().is_some(), "the world answered");
        assert!(
            woken.load(Ordering::Acquire) >= 1,
            "the queued request woke the app host"
        );
    }

    /// Revoking a token refuses the connection's next request with `tool_token_revoked` before
    /// it reaches the world, and closes the connection; a new handshake with it is refused.
    #[test]
    fn a_revoked_token_is_refused_on_its_next_request() {
        let tokens = ToolTokens::new();
        let (token, scope) = tokens.issue(tool_scope());
        let server = start_scoped(tokens.clone(), None).expect("scoped server starts");
        let url = format!("ws://{}", server.addr);
        let mut client = crate::client::Client::connect(&url, &token).expect("connects");
        assert!(tokens.revoke(scope.id));
        let Err(crate::client::ClientError::Rpc(error)) = client.call("agent.hello", serde_json::json!({}))
        else {
            panic!("a revoked token must be refused");
        };
        assert_eq!(error.code, protocol::PERMISSION_DENIED);
        assert_eq!(
            error.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(crate::scope::TOOL_TOKEN_REVOKED)
        );
        assert!(server.inbox.try_recv().is_err(), "nothing reached the world");
        assert!(crate::client::Client::connect(&url, &token).is_err());
    }

    #[test]
    fn bearer_needs_the_prefix_and_no_origin() {
        let build = |auth: &str, origin: bool| {
            let mut builder = HttpRequest::builder().header("authorization", auth);
            if origin {
                builder = builder.header("origin", "http://page.test");
            }
            builder.body(()).expect("request")
        };
        assert_eq!(bearer(&build("Bearer abc", false)), Some("abc"));
        assert_eq!(bearer(&build("abc", false)), None);
        assert_eq!(bearer(&build("Bearer abc", true)), None);
    }

    #[test]
    fn a_fragmented_reply_reassembles_into_the_same_text() {
        // ADR-8848: a pooled reply goes out as one text message in fixed-size frames; a frame
        // boundary may split a multi-byte character (only the whole message must be UTF-8).
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        let text: String = (0..700).map(|i| format!("{i}:é∑;")).collect();
        let payload = tungstenite::Bytes::from(text.clone().into_bytes());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut socket = tungstenite::accept(stream).expect("handshake");
            send_text_fragments(&mut socket, &payload, 1000).expect("sent");
            send_text_fragments(&mut socket, &tungstenite::Bytes::from_static(b"{}"), 1000).expect("sent");
        });
        let stream = TcpStream::connect(addr).expect("tcp");
        let (mut socket, _) = tungstenite::client(format!("ws://{addr}/"), stream).expect("handshake");
        match socket.read() {
            Ok(Message::Text(got)) => assert!(got.as_str() == text, "the message reassembles unchanged"),
            other => panic!("expected the text message, got {other:?}"),
        }
        match socket.read() {
            Ok(Message::Text(got)) => assert_eq!(got.as_str(), "{}", "a one-frame message after it"),
            other => panic!("expected the second message, got {other:?}"),
        }
        server.join().expect("server thread");
    }

    #[test]
    fn only_replies_with_large_strings_take_the_pooled_path() {
        let small = Response::ok(json!(1), json!({ "ok": true }));
        assert!(reply_size_hint(&small) < POOLED_REPLY_MIN);
        let shot = Response::ok(
            json!(1),
            json!({ "width": 4, "mime": "image/png", "png_base64": "A".repeat(POOLED_REPLY_MIN) }),
        );
        assert!(reply_size_hint(&shot) > POOLED_REPLY_MIN + "image/png".len());
        let error = Response::err(json!(1), RpcError::internal("x".repeat(POOLED_REPLY_MIN)));
        assert!(
            reply_size_hint(&error) < POOLED_REPLY_MIN,
            "errors are small replies"
        );
    }

    #[test]
    fn a_large_payload_does_not_crash_the_server() {
        let server = start("secret".into()).expect("server starts");
        let url = format!("ws://{}", server.addr);
        let mut socket = raw_connect(&url, "secret");
        // A 1 MiB non-JSON payload must be answered with a parse error, not crash the listener.
        let blob = "a".repeat(1024 * 1024);
        let response = send_text(&mut socket, &blob);
        let error = response.error.expect("an error response");
        assert_eq!(error.code, protocol::PARSE_ERROR);
    }
}
