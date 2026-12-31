// SPDX-License-Identifier: MPL-2.0
//! Bundle server. Nothing listens until [`BundleServer::start`].

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::addrs::advertise_addrs;
use crate::bits::Bits;
use crate::crypto::{manifest_proof, random_key, seal};
use crate::error::{HandoffError, lock};
use crate::http::{self, HttpReply};
use crate::limit::Limit;
use crate::manifest::BundleManifest;
use crate::mdns::{self, shutdown};
use crate::payload::{DEFAULT_MANIFEST_PATH, PairingPayload};
use crate::qr::{QrImage, QrModules};

const MAX_EVENTS: usize = 1024;
const PARK: Duration = Duration::from_millis(10);

/// Where the plaintext bundle is, and how to publish it.
pub struct BundleOffer {
    /// Path of the plaintext file. It is opened only after a request proves the pairing key.
    pub path: PathBuf,
    /// Manifest describing `path`. `size` is authoritative; the file is not measured at start.
    pub manifest: BundleManifest,
    /// Must match [`BundleManifest::game_id`].
    pub game_id: String,
    /// Package id of the app that should receive the bundle.
    pub package_id: String,
    /// TCP port to bind.
    pub port: PortChoice,
    /// Quiet time after the last successful response before the server stops.
    /// [`Duration::ZERO`] stops on the first poll of the server thread.
    pub idle_timeout: Duration,
}

/// Port the operating system picks, or a fixed port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortChoice {
    /// Bind port 0.
    Ephemeral,
    /// Bind this port. Zero is treated as [`PortChoice::Ephemeral`].
    Fixed(u16),
}

/// What happened since the last [`ServeHandle::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeEvent {
    /// A peer proved the pairing key.
    PeerConnected {
        /// Peer socket address.
        address: String,
    },
    /// Unique plaintext bytes sent so far.
    Progress {
        /// Plaintext bytes sent.
        sent: u64,
        /// Plaintext bytes in the manifest.
        total: u64,
    },
    /// Every chunk index has been sent at least once, the manifest was fetched, and the peer took
    /// the last of these replies whole.
    Completed,
    /// [`ServeHandle::cancel`] stopped the server.
    Cancelled,
    /// The key's expiry or the idle timeout was reached.
    TimedOut,
    /// The listener failed. Chunk reads that miss the file are responses, not this event.
    Error {
        /// What failed, without the bundle path.
        message: String,
    },
}

/// A running server. Drop cancels it and joins the thread.
pub struct ServeHandle {
    payload: PairingPayload,
    shared: Arc<Shared>,
    join: Mutex<Option<JoinHandle<()>>>,
}

/// Binds a listener and serves until completion, cancel, or timeout.
pub struct BundleServer;

struct Shared {
    cancel: AtomicBool,
    events: Mutex<Vec<ServeEvent>>,
    chunk_requests: AtomicU64,
    wake: Condvar,
    wake_mu: Mutex<()>,
}

struct Ctx {
    path: PathBuf,
    manifest_json: Vec<u8>,
    secret: [u8; 32],
    game_id: String,
    manifest_path: String,
    chunk_size: u32,
    size: u64,
    chunk_count: u32,
    corrupt: bool,
    idle: Duration,
    expiry: SystemTime,
    expiry_unix: u64,
    port: u16,
}

struct Progress {
    bits: Bits,
    manifest_sent: bool,
    sent_bytes: u64,
    saw_peer: bool,
    last_ok: Instant,
}

enum Step {
    Continue {
        reset_idle: bool,
    },
    /// The reply that would complete the serve is in the socket buffer.
    LastReply(LastReply),
}

/// A written reply that completes the serve once the peer has it.
///
/// A write only fills the local socket buffer. The peer closes after it has read the whole body,
/// so a clean close stands for the delivery and a reset does not. The accept loop looks at the
/// socket between connections, because a peer that lost its network comes back on a new one.
struct LastReply {
    stream: TcpStream,
    /// Chunk index and plaintext length. `None` for the manifest of an empty bundle.
    chunk: Option<(u32, u64)>,
}

impl LastReply {
    /// `Some(true)` when the peer closed cleanly, `Some(false)` when the connection broke.
    fn delivered(&mut self) -> Option<bool> {
        match self.stream.read(&mut [0u8; 64]) {
            Ok(0) => Some(true),
            Ok(_) => None,
            Err(err) if would_block(&err) => None,
            Err(_) => Some(false),
        }
    }
}

impl BundleServer {
    /// Serve `offer` until it finishes, is cancelled, or sits idle for [`BundleOffer::idle_timeout`].
    /// The pairing key expires at start plus that idle time.
    pub fn start(offer: BundleOffer) -> Result<ServeHandle, HandoffError> {
        let expiry = SystemTime::now()
            .checked_add(offer.idle_timeout)
            .ok_or_else(|| HandoffError::Protocol("expiry".to_string()))?;
        Self::start_expiring(offer, expiry)
    }

    /// Serve `offer` with an explicit key expiry. Tests pass [`UNIX_EPOCH`](SystemTime::UNIX_EPOCH)
    /// to refuse the key without waiting.
    pub fn start_expiring(offer: BundleOffer, expiry: SystemTime) -> Result<ServeHandle, HandoffError> {
        start_with(offer, expiry, false)
    }
}

/// Like [`BundleServer::start_expiring`], but the sealed chunk's last byte is flipped when `corrupt` is set.
pub(crate) fn start_with(
    offer: BundleOffer,
    expiry: SystemTime,
    corrupt: bool,
) -> Result<ServeHandle, HandoffError> {
    if offer.game_id != offer.manifest.game_id {
        return Err(HandoffError::BadManifest("game_id".to_string()));
    }
    if offer.package_id.is_empty() || offer.package_id.len() > 200 {
        return Err(HandoffError::BadPayload("package".to_string()));
    }
    let json = offer.manifest.to_json()?;
    let chunk_count = offer.manifest.chunk_count_checked()?;
    let port = bind_port(offer.port);
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?.port();
    let secret = random_key()?;
    let expiry_unix = unix_secs(expiry)?;
    let payload = PairingPayload {
        version: 1,
        game_id: offer.game_id.clone(),
        package_id: offer.package_id,
        addresses: advertise_addrs(),
        port: bound,
        key: secret,
        expiry_unix,
        manifest_path: DEFAULT_MANIFEST_PATH.to_string(),
    };
    payload.to_uri()?;
    let ctx = Ctx {
        path: offer.path,
        manifest_json: json.into_bytes(),
        secret,
        game_id: offer.game_id,
        manifest_path: DEFAULT_MANIFEST_PATH.to_string(),
        chunk_size: offer.manifest.chunk_size,
        size: offer.manifest.size,
        chunk_count,
        corrupt,
        idle: offer.idle_timeout,
        expiry,
        expiry_unix,
        port: bound,
    };
    let shared = Arc::new(Shared {
        cancel: AtomicBool::new(false),
        events: Mutex::new(Vec::new()),
        chunk_requests: AtomicU64::new(0),
        wake: Condvar::new(),
        wake_mu: Mutex::new(()),
    });
    let thread_shared = Arc::clone(&shared);
    let join = std::thread::Builder::new()
        .name("regia-handoff-serve".to_string())
        .spawn(move || serve_loop(listener, ctx, thread_shared))
        .map_err(HandoffError::Io)?;
    Ok(ServeHandle {
        payload,
        shared,
        join: Mutex::new(Some(join)),
    })
}

impl ServeHandle {
    /// Pairing payload a QR code or a typed key is built from.
    pub fn payload(&self) -> &PairingPayload {
        &self.payload
    }

    /// Bound TCP port.
    pub fn port(&self) -> u16 {
        self.payload.port
    }

    /// QR modules for [`Self::payload`]'s URI.
    pub fn qr_modules(&self) -> Result<QrModules, HandoffError> {
        QrModules::encode(&self.payload.to_uri()?)
    }

    /// RGBA image of [`Self::qr_modules`]. `scale` is pixels per module.
    pub fn qr_rgba(&self, scale: u32, quiet_zone: u32) -> Result<QrImage, HandoffError> {
        self.qr_modules()?.to_rgba(scale, quiet_zone)
    }

    /// Drain events since the previous call. A frame calls this; the span is the per-frame cost.
    pub fn poll(&self) -> Vec<ServeEvent> {
        let span = tracing::debug_span!("handoff.serve_poll");
        let _enter = span.enter();
        let mut queue = lock(&self.shared.events);
        std::mem::take(&mut *queue)
    }

    /// Ask the server thread to stop. The thread emits [`ServeEvent::Cancelled`].
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Release);
        self.shared.wake.notify_one();
    }

    /// How many chunk responses have been written. A resumed receiver does not increase this for
    /// chunks it already has.
    pub fn chunk_requests(&self) -> u64 {
        self.shared.chunk_requests.load(Ordering::Relaxed)
    }
}

impl Drop for ServeHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(handle) = lock(&self.join).take() {
            let _ = handle.join();
        }
    }
}

fn serve_loop(listener: TcpListener, ctx: Ctx, shared: Arc<Shared>) {
    let daemon = mdns::announce(&ctx.game_id, &ctx.manifest_path, ctx.port, ctx.expiry_unix);
    let mut progress = match Progress::new(ctx.chunk_count) {
        Ok(progress) => progress,
        Err(err) => {
            push_event(
                &shared,
                ServeEvent::Error {
                    message: err.to_string(),
                },
            );
            if let Some(daemon) = daemon {
                shutdown(daemon);
            }
            return;
        }
    };
    let mut last_reply: Option<LastReply> = None;
    loop {
        match last_reply.as_mut().map(|last| (last.delivered(), last.chunk)) {
            Some((Some(true), chunk)) => {
                match chunk {
                    Some((index, len)) => mark_sent(&ctx, &shared, &mut progress, index, len),
                    None => progress.manifest_sent = true,
                }
                push_event(&shared, ServeEvent::Completed);
                break;
            }
            Some((Some(false), _)) => last_reply = None,
            Some((None, _)) | None => {}
        }
        if shared.cancel.load(Ordering::Acquire) {
            push_event(&shared, ServeEvent::Cancelled);
            break;
        }
        if SystemTime::now() >= ctx.expiry || idle_elapsed(&ctx, &progress) {
            push_event(&shared, ServeEvent::TimedOut);
            break;
        }
        match listener.accept() {
            Ok((stream, peer)) => match handle_conn(&ctx, &shared, &mut progress, stream, &peer) {
                Ok(Step::Continue { reset_idle }) => {
                    if reset_idle {
                        progress.last_ok = Instant::now();
                    }
                }
                Ok(Step::LastReply(last)) => {
                    progress.last_ok = Instant::now();
                    last_reply = Some(last);
                }
                Err(_) => {}
            },
            Err(err) if would_block(&err) => park(&shared),
            Err(err) => {
                push_event(
                    &shared,
                    ServeEvent::Error {
                        message: err.kind().to_string(),
                    },
                );
                break;
            }
        }
    }
    if let Some(daemon) = daemon {
        shutdown(daemon);
    }
}

fn handle_conn(
    ctx: &Ctx,
    shared: &Shared,
    progress: &mut Progress,
    mut stream: TcpStream,
    peer: &SocketAddr,
) -> Result<Step, HandoffError> {
    let request = http::read_request(&mut stream, &mut Limit::for_request(&shared.cancel))?;
    if !http::authorized(
        request.authorization.as_deref(),
        &ctx.secret,
        &ctx.game_id,
        &ctx.manifest_path,
    ) {
        // Still a stranger: the same short limit as for its request.
        let mut limit = Limit::for_request(&shared.cancel);
        http::write_response(&mut stream, &empty_reply(403, "Forbidden"), &mut limit)?;
        return Ok(Step::Continue { reset_idle: false });
    }
    let mut limit = Limit::for_response(&shared.cancel);
    if !progress.saw_peer {
        progress.saw_peer = true;
        push_event(
            shared,
            ServeEvent::PeerConnected {
                address: peer.to_string(),
            },
        );
    }
    if request.path == ctx.manifest_path {
        return send_manifest(ctx, progress, stream, &mut limit);
    }
    if let Some(index) = chunk_index(&request.path) {
        return send_chunk(ctx, shared, progress, stream, &mut limit, index);
    }
    http::write_response(&mut stream, &empty_reply(404, "Not Found"), &mut limit)?;
    Ok(Step::Continue { reset_idle: false })
}

fn send_manifest(
    ctx: &Ctx,
    progress: &mut Progress,
    mut stream: TcpStream,
    limit: &mut Limit<'_>,
) -> Result<Step, HandoffError> {
    let proof = manifest_proof(&ctx.secret, &ctx.game_id, &ctx.manifest_path, &ctx.manifest_json);
    http::write_response(
        &mut stream,
        &HttpReply {
            status: 200,
            reason: "OK",
            content_type: "application/json",
            body: &ctx.manifest_json,
            manifest_proof: Some(&proof),
        },
        limit,
    )?;
    if progress.bits.all_set() {
        return last_reply(stream, None);
    }
    progress.manifest_sent = true;
    Ok(Step::Continue { reset_idle: true })
}

fn send_chunk(
    ctx: &Ctx,
    shared: &Shared,
    progress: &mut Progress,
    mut stream: TcpStream,
    limit: &mut Limit<'_>,
    index: u32,
) -> Result<Step, HandoffError> {
    let Some(plain_len) = plain_len(ctx.size, ctx.chunk_size, index) else {
        http::write_response(&mut stream, &empty_reply(404, "Not Found"), limit)?;
        return Ok(Step::Continue { reset_idle: false });
    };
    let len = usize::try_from(plain_len).map_err(|_| HandoffError::Protocol("chunk".to_string()))?;
    let offset = u64::from(index) * u64::from(ctx.chunk_size);
    let plain = match read_plain(&ctx.path, offset, len) {
        Ok(plain) => plain,
        Err(_) => {
            http::write_response(&mut stream, &empty_reply(404, "Not Found"), limit)?;
            return Ok(Step::Continue { reset_idle: false });
        }
    };
    let mut sealed = seal(&ctx.secret, u64::from(index), &plain)?;
    if ctx.corrupt && !sealed.is_empty() {
        let last = sealed.len() - 1;
        sealed[last] ^= 0xff;
    }
    let reply = HttpReply {
        status: 200,
        reason: "OK",
        content_type: "application/octet-stream",
        body: &sealed,
        manifest_proof: None,
    };
    http::write_response(&mut stream, &reply, limit)?;
    shared.chunk_requests.fetch_add(1, Ordering::Relaxed);
    if progress.manifest_sent && progress.bits.only_missing(index) {
        return last_reply(stream, Some((index, plain_len)));
    }
    mark_sent(ctx, shared, progress, index, plain_len);
    Ok(Step::Continue { reset_idle: true })
}

fn last_reply(stream: TcpStream, chunk: Option<(u32, u64)>) -> Result<Step, HandoffError> {
    // A peer that reads to the end of the stream has to see that end before it closes.
    stream.shutdown(std::net::Shutdown::Write)?;
    Ok(Step::LastReply(LastReply { stream, chunk }))
}

fn mark_sent(ctx: &Ctx, shared: &Shared, progress: &mut Progress, index: u32, plain_len: u64) {
    if progress.bits.set(index) {
        progress.sent_bytes = progress.sent_bytes.saturating_add(plain_len);
        push_event(
            shared,
            ServeEvent::Progress {
                sent: progress.sent_bytes,
                total: ctx.size,
            },
        );
    }
}

fn empty_reply(status: u16, reason: &str) -> HttpReply<'_> {
    HttpReply {
        status,
        reason,
        content_type: "text/plain",
        body: b"",
        manifest_proof: None,
    }
}

fn read_plain(path: &std::path::Path, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn plain_len(size: u64, chunk_size: u32, index: u32) -> Option<u64> {
    let start = u64::from(index).checked_mul(u64::from(chunk_size))?;
    if start >= size {
        return None;
    }
    Some((size - start).min(u64::from(chunk_size)))
}

fn chunk_index(path: &str) -> Option<u32> {
    let rest = path.strip_prefix("/chunk/")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn idle_elapsed(ctx: &Ctx, progress: &Progress) -> bool {
    ctx.idle.is_zero() || progress.last_ok.elapsed() >= ctx.idle
}

fn would_block(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

fn park(shared: &Shared) {
    let guard = lock(&shared.wake_mu);
    let _ = shared.wake.wait_timeout(guard, PARK);
}

fn push_event(shared: &Shared, event: ServeEvent) {
    let mut queue = lock(&shared.events);
    if queue.len() >= MAX_EVENTS {
        let drop_at = queue
            .iter()
            .position(|ev| matches!(ev, ServeEvent::Progress { .. } | ServeEvent::PeerConnected { .. }));
        if let Some(index) = drop_at {
            queue.remove(index);
        } else if !queue.is_empty() {
            queue.remove(0);
        }
    }
    queue.push(event);
}

fn bind_port(choice: PortChoice) -> u16 {
    match choice {
        PortChoice::Ephemeral | PortChoice::Fixed(0) => 0,
        PortChoice::Fixed(port) => port,
    }
}

fn unix_secs(time: SystemTime) -> Result<u64, HandoffError> {
    time.duration_since(UNIX_EPOCH)
        .map(|dur| dur.as_secs())
        .map_err(|_| HandoffError::Protocol("clock".to_string()))
}

impl Progress {
    fn new(count: u32) -> Result<Self, HandoffError> {
        Ok(Self {
            bits: Bits::new(count)?,
            manifest_sent: false,
            sent_bytes: 0,
            saw_peer: false,
            last_ok: Instant::now(),
        })
    }
}
