// SPDX-License-Identifier: MPL-2.0
//! Bundle receiver. Chunks resume from a `.regia-part` file and a `.regia-bits` bitmap.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crate::bits::Bits;
use crate::crypto::{self, TAG_LEN, decode_key, sha256_exact};
use crate::error::{HandoffError, lock};
use crate::http::{self, HttpResponse};
use crate::limit::Limit;
use crate::manifest::BundleManifest;
use crate::mdns;
use crate::payload::PairingPayload;
use crate::platform::{self, BackgroundCoordinator};

const MAX_EVENTS: usize = 1024;
const MANIFEST_CAP: usize = 64 * 1024;
const RETRY_BASE: Duration = Duration::from_millis(250);
const RETRY_CAP: Duration = Duration::from_secs(2);

/// Default mid-transfer reconnect window after a Wi-Fi drop or transient socket failure.
///
/// Applies only after at least one request has succeeded on the current transfer, so an
/// unreachable initial pairing address still fails promptly.
pub const DEFAULT_RECONNECT_WINDOW: Duration = Duration::from_secs(60);

/// Where to write the bundle, and an optional cap on new chunks for a resume test.
pub struct ReceiveRequest {
    /// Directory the game treats as its private inbox.
    pub dest_dir: PathBuf,
    /// Stop after this many newly downloaded chunks and emit [`ReceiveEvent::Failed`] with
    /// reason `paused`. `None` runs until the file is verified.
    pub stop_after_new_chunks: Option<u32>,
}

/// What happened since the last [`ReceiveHandle::poll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveEvent {
    /// A TCP connect to this address is starting.
    Connecting {
        /// Address text from the pairing payload or from discovery.
        address: String,
    },
    /// Unique plaintext bytes committed to the partial file.
    Progress {
        /// Plaintext bytes committed.
        received: u64,
        /// Plaintext bytes in the manifest.
        total: u64,
    },
    /// The partial file matched the manifest and was renamed into the inbox.
    Verified {
        /// Final path. The `.regia-part` suffix is gone.
        path: PathBuf,
        /// Manifest the sender served. Boxed so a queue of events stays small.
        manifest: Box<BundleManifest>,
    },
    /// The transfer stopped. `reason` is a stable token: `expired`, `refused`, `tampered`,
    /// `hash_mismatch`, `cancelled`, `paused`, `io`, `protocol`, `manifest_unproven` (the sender
    /// does not prove its manifest, as builds before exchange version 2 do not), or `no_address`.
    Failed {
        /// Stable reason token.
        reason: String,
    },
}

/// A running receive. Drop cancels it and joins the thread.
pub struct ReceiveHandle {
    shared: Arc<Shared>,
    bg: Option<Arc<BackgroundCoordinator>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

/// Pulls a bundle described by a pairing payload.
pub struct BundleReceiver;

pub(crate) struct Shared {
    pub(crate) cancel: AtomicBool,
    pub(crate) events: Mutex<Vec<ReceiveEvent>>,
    wake: Condvar,
    wake_mu: Mutex<()>,
}

impl Shared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            cancel: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
            wake: Condvar::new(),
            wake_mu: Mutex::new(()),
        })
    }

    pub(crate) fn push(&self, event: ReceiveEvent) {
        push(self, event);
    }

    fn sleep_cancelable(&self, dur: Duration) {
        let guard = lock(&self.wake_mu);
        if !self.cancel.load(Ordering::Acquire) {
            let _ = self.wake.wait_timeout(guard, dur);
        }
    }
}

struct Link {
    addrs: Vec<String>,
    port: u16,
    token: String,
    browsed: bool,
    /// Address that last returned HTTP 200. Later requests try it before the others.
    preferred: Option<String>,
}

enum Halt {
    Paused,
    Failed(HandoffError),
}

impl BundleReceiver {
    /// Pull `payload` into `dest_dir` until the file verifies or the transfer fails.
    ///
    /// Once connected, transient mid-file drops (such as a Wi-Fi toggle on mobile) retry for up
    /// to [`DEFAULT_RECONNECT_WINDOW`] before stopping; committed chunks stay on disk in
    /// `.regia-part` / `.regia-bits` for resume.
    pub fn start(payload: PairingPayload, dest_dir: &Path) -> Result<ReceiveHandle, HandoffError> {
        Self::start_resilient(payload, dest_dir, DEFAULT_RECONNECT_WINDOW)
    }

    /// Pull `payload` into `dest_dir` with a caller-chosen mid-transfer reconnect window.
    pub fn start_resilient(
        payload: PairingPayload,
        dest_dir: &Path,
        reconnect_window: Duration,
    ) -> Result<ReceiveHandle, HandoffError> {
        start_inner(
            payload,
            ReceiveRequest {
                dest_dir: dest_dir.to_path_buf(),
                stop_after_new_chunks: None,
            },
            reconnect_window,
            None,
        )
    }

    /// Pull like [`Self::start`], stopping early when [`ReceiveRequest::stop_after_new_chunks`] is set.
    pub fn start_request(
        payload: PairingPayload,
        request: ReceiveRequest,
    ) -> Result<ReceiveHandle, HandoffError> {
        start_inner(payload, request, DEFAULT_RECONNECT_WINDOW, None)
    }

    /// Pull like [`Self::start_request`] using an explicit [`BackgroundCoordinator`], so tests
    /// can exercise background pause and foreground resume in isolation.
    pub fn start_request_with_coordinator(
        payload: PairingPayload,
        request: ReceiveRequest,
        bg: Arc<BackgroundCoordinator>,
    ) -> Result<ReceiveHandle, HandoffError> {
        start_inner(payload, request, DEFAULT_RECONNECT_WINDOW, Some(bg))
    }

    /// Pull a bundle when a person types the 64-hex key.
    ///
    /// Discovery supplies the address, port, game id, and manifest path. The key is not on the
    /// discovery record. When several listeners are visible, the first resolved one is used.
    pub fn start_typed(key_hex: &str, dest_dir: &Path) -> Result<ReceiveHandle, HandoffError> {
        let key = decode_key(key_hex)?;
        let found = mdns::browse_any().ok_or(HandoffError::NoAddress)?;
        let payload = PairingPayload {
            version: 1,
            game_id: found.game_id,
            package_id: "typed".to_string(),
            addresses: found.addresses,
            port: found.port,
            key,
            expiry_unix: found.expiry_unix,
            manifest_path: found.manifest_path,
        };
        Self::start(payload, dest_dir)
    }

    /// Pull a bundle by typed 64-hex key, accepting only mDNS listeners matching `game_id`.
    pub fn start_typed_for_game(
        key_hex: &str,
        game_id: &str,
        dest_dir: &Path,
    ) -> Result<ReceiveHandle, HandoffError> {
        Self::start_typed_resilient(key_hex, game_id, dest_dir, DEFAULT_RECONNECT_WINDOW)
    }

    /// [`Self::start_typed_for_game`] with the caller's own mid-transfer reconnect window.
    pub(crate) fn start_typed_resilient(
        key_hex: &str,
        game_id: &str,
        dest_dir: &Path,
        reconnect_window: Duration,
    ) -> Result<ReceiveHandle, HandoffError> {
        let key = decode_key(key_hex)?;
        let found = mdns::browse_game(game_id).ok_or(HandoffError::NoAddress)?;
        let payload = PairingPayload {
            version: 1,
            game_id: found.game_id,
            package_id: "typed".to_string(),
            addresses: found.addresses,
            port: found.port,
            key,
            expiry_unix: found.expiry_unix,
            manifest_path: found.manifest_path,
        };
        Self::start_resilient(payload, dest_dir, reconnect_window)
    }
}

fn start_inner(
    payload: PairingPayload,
    request: ReceiveRequest,
    reconnect_window: Duration,
    bg: Option<Arc<BackgroundCoordinator>>,
) -> Result<ReceiveHandle, HandoffError> {
    let _ = payload.to_uri()?;
    if !request.dest_dir.is_dir() {
        return Err(HandoffError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "destination",
        )));
    }
    let shared = Shared::new();
    let thread_shared = Arc::clone(&shared);
    let thread_bg = bg.clone();
    let join = std::thread::Builder::new()
        .name("regia-handoff-recv".to_string())
        .spawn(move || recv_loop(payload, request, reconnect_window, thread_shared, thread_bg))
        .map_err(HandoffError::Io)?;
    Ok(ReceiveHandle {
        shared,
        bg,
        join: Mutex::new(Some(join)),
    })
}

impl ReceiveHandle {
    pub(crate) fn from_worker(shared: Arc<Shared>, join: JoinHandle<()>) -> Self {
        Self {
            shared,
            bg: None,
            join: Mutex::new(Some(join)),
        }
    }

    /// Drain events since the previous call. A frame calls this; the span is the per-frame cost.
    pub fn poll(&self) -> Vec<ReceiveEvent> {
        let span = tracing::debug_span!("handoff.recv_poll");
        let _enter = span.enter();
        let mut queue = lock(&self.shared.events);
        std::mem::take(&mut *queue)
    }

    /// Ask the receive thread to stop. It emits [`ReceiveEvent::Failed`] with reason `cancelled`.
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::Release);
        match &self.bg {
            Some(bg) => bg.wake_all(),
            None => platform::background_coordinator().wake_all(),
        }
        // Same gap as in `BackgroundCoordinator::wake_all`, for the pause between retries.
        let _guard = lock(&self.shared.wake_mu);
        self.shared.wake.notify_all();
    }
}

impl Drop for ReceiveHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(handle) = lock(&self.join).take() {
            let _ = handle.join();
        }
    }
}

struct ActiveGuard<'a>(&'a BackgroundCoordinator);

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.unregister_receiver();
    }
}

fn recv_loop(
    payload: PairingPayload,
    request: ReceiveRequest,
    reconnect_window: Duration,
    shared: Arc<Shared>,
    bg: Option<Arc<BackgroundCoordinator>>,
) {
    let coord: &BackgroundCoordinator = match bg.as_deref() {
        Some(custom) => custom,
        None => platform::background_coordinator(),
    };
    coord.register_receiver();
    let _active = ActiveGuard(coord);
    match recv_inner(&payload, &request, reconnect_window, &shared, coord) {
        Ok(()) => {}
        Err(Halt::Paused) => push(
            &shared,
            ReceiveEvent::Failed {
                reason: "paused".to_string(),
            },
        ),
        Err(Halt::Failed(err)) => push(
            &shared,
            ReceiveEvent::Failed {
                reason: reason_token(&err).to_string(),
            },
        ),
    }
}

fn recv_inner(
    payload: &PairingPayload,
    request: &ReceiveRequest,
    reconnect_window: Duration,
    shared: &Shared,
    bg: &BackgroundCoordinator,
) -> Result<(), Halt> {
    if payload.expired(SystemTime::now()) {
        return Err(Halt::Failed(HandoffError::Expired));
    }
    if request.stop_after_new_chunks == Some(0) {
        return Err(Halt::Paused);
    }
    let mut link = Link {
        addrs: payload.addresses.clone(),
        port: payload.port,
        token: payload.token(),
        browsed: false,
        preferred: None,
    };
    let manifest = fetch_manifest(shared, payload, &mut link, reconnect_window)?;
    if manifest.game_id != payload.game_id {
        return Err(Halt::Failed(HandoffError::Protocol("game_id".to_string())));
    }
    let count = manifest.chunk_count_checked().map_err(Halt::Failed)?;
    let (part, bits_path, final_path) = inbox_paths(&request.dest_dir, &manifest.name);
    manifest.refuse_empty_over(&final_path).map_err(Halt::Failed)?;
    let (mut file, mut bits) = open_resume(&part, &bits_path, count)?;
    let mut received = received_bytes(&manifest, &bits);
    let mut fresh = 0u32;
    let mut index = 0u32;
    while index < count {
        if shared.cancel.load(Ordering::Acquire) {
            return Err(Halt::Failed(HandoffError::Cancelled));
        }
        if !bits.get(index) {
            if bg.pause_if_background(&shared.cancel) {
                return Err(Halt::Failed(HandoffError::Cancelled));
            }
            let plain = download_chunk(shared, payload, &mut link, &manifest, index, reconnect_window)?;
            commit_chunk(&mut file, &mut bits, &bits_path, index, &manifest, &plain)?;
            received = received.saturating_add(manifest.plain_len(index).unwrap_or(0));
            fresh = fresh.saturating_add(1);
            push(
                shared,
                ReceiveEvent::Progress {
                    received,
                    total: manifest.size,
                },
            );
            if request.stop_after_new_chunks == Some(fresh) {
                return Err(Halt::Paused);
            }
            if bg.pause_if_background(&shared.cancel) {
                return Err(Halt::Failed(HandoffError::Cancelled));
            }
        }
        index += 1;
    }
    finish(file, &part, &final_path, &bits_path, &manifest)?;
    push(
        shared,
        ReceiveEvent::Verified {
            path: final_path,
            manifest: Box::new(manifest),
        },
    );
    Ok(())
}

fn fetch_manifest(
    shared: &Shared,
    payload: &PairingPayload,
    link: &mut Link,
    reconnect_window: Duration,
) -> Result<BundleManifest, Halt> {
    let resp = pull(
        shared,
        payload,
        link,
        &payload.manifest_path,
        MANIFEST_CAP,
        reconnect_window,
    )?;
    // Nothing in the inbox may change before this check: the manifest names the files.
    crypto::check_manifest_proof(
        &payload.key,
        &payload.game_id,
        &payload.manifest_path,
        &resp.body,
        resp.manifest_proof.as_deref(),
    )
    .map_err(Halt::Failed)?;
    let text = std::str::from_utf8(&resp.body)
        .map_err(|_| Halt::Failed(HandoffError::Protocol("manifest".to_string())))?;
    BundleManifest::from_json(text).map_err(Halt::Failed)
}

fn download_chunk(
    shared: &Shared,
    payload: &PairingPayload,
    link: &mut Link,
    manifest: &BundleManifest,
    index: u32,
    reconnect_window: Duration,
) -> Result<Vec<u8>, Halt> {
    let cap = usize::try_from(manifest.chunk_size)
        .map_err(|_| Halt::Failed(HandoffError::Protocol("chunk".to_string())))?
        .saturating_add(TAG_LEN);
    let path = format!("/chunk/{index}");
    let resp = pull(shared, payload, link, &path, cap, reconnect_window)?;
    unseal(&payload.key, index, manifest, resp.body).map_err(Halt::Failed)
}

fn pull(
    shared: &Shared,
    payload: &PairingPayload,
    link: &mut Link,
    path: &str,
    max_body: usize,
    reconnect_window: Duration,
) -> Result<HttpResponse, Halt> {
    if let Some(resp) = try_all(shared, link, path, max_body)? {
        return Ok(resp);
    }
    if !link.browsed {
        link.browsed = true;
        if let Some(hit) = mdns::browse_match(&payload.game_id, &payload.manifest_path, &shared.cancel) {
            link.addrs = hit.addresses;
            link.port = hit.port;
            if let Some(resp) = try_all(shared, link, path, max_body)? {
                return Ok(resp);
            }
        }
    }
    if link.preferred.is_none() || reconnect_window.is_zero() {
        return Err(Halt::Failed(HandoffError::NoAddress));
    }
    // Mid-transfer transient disconnect (e.g., Wi-Fi toggle): retry until the reconnect window
    // expires, the pairing key expires, or the caller cancels.
    let started = Instant::now();
    let mut backoff = RETRY_BASE;
    let mut attempts = 0u32;
    while started.elapsed() < reconnect_window {
        if shared.cancel.load(Ordering::Acquire) {
            return Err(Halt::Failed(HandoffError::Cancelled));
        }
        if payload.expired(SystemTime::now()) {
            return Err(Halt::Failed(HandoffError::Expired));
        }
        let remaining = reconnect_window.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        shared.sleep_cancelable(backoff.min(remaining));
        if shared.cancel.load(Ordering::Acquire) {
            return Err(Halt::Failed(HandoffError::Cancelled));
        }
        if payload.expired(SystemTime::now()) {
            return Err(Halt::Failed(HandoffError::Expired));
        }
        if let Some(resp) = try_all(shared, link, path, max_body)? {
            link.browsed = false;
            return Ok(resp);
        }
        attempts = attempts.saturating_add(1);
        if attempts.is_multiple_of(3)
            && let Some(hit) = mdns::browse_match(&payload.game_id, &payload.manifest_path, &shared.cancel)
        {
            link.addrs = hit.addresses;
            link.port = hit.port;
            if let Some(resp) = try_all(shared, link, path, max_body)? {
                link.browsed = false;
                return Ok(resp);
            }
        }
        backoff = backoff.saturating_mul(2).min(RETRY_CAP);
    }
    Err(Halt::Failed(HandoffError::NoAddress))
}

fn try_all(
    shared: &Shared,
    link: &mut Link,
    path: &str,
    max_body: usize,
) -> Result<Option<HttpResponse>, Halt> {
    for addr in prefer_address(&link.addrs, link.preferred.as_deref()) {
        if shared.cancel.load(Ordering::Acquire) {
            return Err(Halt::Failed(HandoffError::Cancelled));
        }
        push(
            shared,
            ReceiveEvent::Connecting {
                address: addr.to_owned(),
            },
        );
        let mut limit = Limit::for_response(&shared.cancel);
        match http::get(addr, link.port, path, &link.token, max_body, &mut limit) {
            Ok(resp) if resp.status == 200 => {
                link.preferred = Some(addr.to_owned());
                return Ok(Some(resp));
            }
            Ok(resp) if resp.status == 403 => return Err(Halt::Failed(HandoffError::Refused)),
            Ok(resp) if resp.status == 404 => {
                return Err(Halt::Failed(HandoffError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing",
                ))));
            }
            Ok(_) => return Err(Halt::Failed(HandoffError::Protocol("status".to_string()))),
            Err(HandoffError::Cancelled) => return Err(Halt::Failed(HandoffError::Cancelled)),
            Err(_) => {}
        }
    }
    Ok(None)
}

/// Puts `preferred` first when it is one of `addrs`. The other addresses keep their order.
pub(crate) fn prefer_address<'a>(addrs: &'a [String], preferred: Option<&str>) -> Vec<&'a str> {
    let mut out = Vec::with_capacity(addrs.len());
    if let Some(name) = preferred
        && let Some(addr) = addrs.iter().find(|addr| addr.as_str() == name)
    {
        out.push(addr.as_str());
    }
    for addr in addrs {
        if out.first().copied() == Some(addr.as_str()) {
            continue;
        }
        out.push(addr.as_str());
    }
    out
}

fn unseal(
    secret: &[u8; 32],
    index: u32,
    manifest: &BundleManifest,
    mut body: Vec<u8>,
) -> Result<Vec<u8>, HandoffError> {
    let plain_len = manifest
        .plain_len(index)
        .ok_or_else(|| HandoffError::Protocol("chunk".to_string()))?;
    let expect = usize::try_from(plain_len)
        .map_err(|_| HandoffError::Protocol("chunk".to_string()))?
        .checked_add(TAG_LEN)
        .ok_or_else(|| HandoffError::Protocol("chunk".to_string()))?;
    if body.len() != expect {
        return Err(HandoffError::Protocol("length".to_string()));
    }
    let plain = crypto::open(secret, u64::from(index), &mut body)?;
    Ok(plain.to_vec())
}

fn commit_chunk(
    file: &mut File,
    bits: &mut Bits,
    bits_path: &Path,
    index: u32,
    manifest: &BundleManifest,
    plain: &[u8],
) -> Result<(), Halt> {
    let offset = u64::from(index) * u64::from(manifest.chunk_size);
    file.seek(SeekFrom::Start(offset))
        .map_err(|err| Halt::Failed(err.into()))?;
    file.write_all(plain).map_err(|err| Halt::Failed(err.into()))?;
    file.sync_data().map_err(|err| Halt::Failed(err.into()))?;
    bits.set(index);
    atomic_write(bits_path, &bits.encode()).map_err(Halt::Failed)
}

fn finish(
    file: File,
    part: &Path,
    final_path: &Path,
    bits_path: &Path,
    manifest: &BundleManifest,
) -> Result<(), Halt> {
    file.sync_all().map_err(|err| Halt::Failed(err.into()))?;
    drop(file);
    let digest = sha256_exact(part, manifest.size).and_then(|got| {
        if got.eq_ignore_ascii_case(&manifest.sha256) {
            Ok(())
        } else {
            Err(HandoffError::HashMismatch)
        }
    });
    if let Err(err) = digest {
        if matches!(err, HandoffError::HashMismatch) {
            // The bitmap calls bytes good that are not. Without it the next try starts over.
            let _ = fs::remove_file(bits_path);
        }
        return Err(Halt::Failed(err));
    }
    fs::rename(part, final_path).map_err(|err| Halt::Failed(err.into()))?;
    let _ = fs::remove_file(bits_path);
    let _ = platform::exclude_from_backup(final_path);
    Ok(())
}

fn open_resume(part: &Path, bits_path: &Path, count: u32) -> Result<(File, Bits), Halt> {
    // Bytes count as committed only through the bitmap. A partial without a usable one is emptied:
    // its tail may be longer than the bundle.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(part)
        .map_err(|err| Halt::Failed(err.into()))?;
    let bits = match read_at_most(bits_path, Bits::encoded_len(count)) {
        Ok(data) => match data.and_then(|data| Bits::decode(&data, count)) {
            Some(bits) => bits,
            None => reset_partial(&mut file, bits_path, count)?,
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => reset_partial(&mut file, bits_path, count)?,
        Err(err) => return Err(Halt::Failed(err.into())),
    };
    Ok((file, bits))
}

/// The whole file, or `None` when it is longer than `cap`.
fn read_at_most(path: &Path, cap: usize) -> std::io::Result<Option<Vec<u8>>> {
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let mut data = Vec::new();
    File::open(path)?.take(limit).read_to_end(&mut data)?;
    Ok((data.len() <= cap).then_some(data))
}

fn reset_partial(file: &mut File, bits_path: &Path, count: u32) -> Result<Bits, Halt> {
    file.set_len(0).map_err(|err| Halt::Failed(err.into()))?;
    let bits = Bits::new(count).map_err(Halt::Failed)?;
    atomic_write(bits_path, &bits.encode()).map_err(Halt::Failed)?;
    Ok(bits)
}

fn inbox_paths(dest: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf) {
    (
        dest.join(format!("{name}.regia-part")),
        dest.join(format!("{name}.regia-bits")),
        dest.join(name),
    )
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), HandoffError> {
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_data()?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn received_bytes(manifest: &BundleManifest, bits: &Bits) -> u64 {
    let mut total = 0u64;
    let mut index = 0u32;
    while index < bits.count() {
        if bits.get(index) {
            total = total.saturating_add(manifest.plain_len(index).unwrap_or(0));
        }
        index += 1;
    }
    total
}

fn push(shared: &Shared, event: ReceiveEvent) {
    let mut queue = lock(&shared.events);
    if queue.len() >= MAX_EVENTS {
        let drop_at = queue.iter().position(|ev| {
            matches!(
                ev,
                ReceiveEvent::Progress { .. } | ReceiveEvent::Connecting { .. }
            )
        });
        if let Some(index) = drop_at {
            queue.remove(index);
        } else if !queue.is_empty() {
            queue.remove(0);
        }
    }
    queue.push(event);
}

fn reason_token(err: &HandoffError) -> &'static str {
    match err {
        HandoffError::Expired => "expired",
        HandoffError::Refused => "refused",
        HandoffError::Tampered => "tampered",
        HandoffError::HashMismatch => "hash_mismatch",
        HandoffError::Cancelled => "cancelled",
        HandoffError::NoAddress => "no_address",
        HandoffError::Io(_) => "io",
        HandoffError::Protocol(detail) if detail == crypto::MANIFEST_UNPROVEN => crypto::MANIFEST_UNPROVEN,
        HandoffError::BadManifest(_)
        | HandoffError::BadPayload(_)
        | HandoffError::Protocol(_)
        | HandoffError::Qr(_)
        | HandoffError::Busy
        | HandoffError::NotRunning => "protocol",
    }
}
