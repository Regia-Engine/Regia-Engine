// SPDX-License-Identifier: MPL-2.0
//! Fast iterate for assets (P-300 part 1, ADR-10223, `book/agents/fast-iterate.md`): one keypress or
//! one agent call cooks the changed sources, pushes only the cooked files whose content changed into
//! the launched game, and the game swaps them in through its asset hot-reload path.
//!
//! The pieces, from the bottom up:
//!
//! - [`scan_cooked`] lists a cooked cache (`<id>.fckd` files) as a [`CookedManifest`]: per asset its
//!   size, file identity and BLAKE3 content hash. A file whose identity equals the previous
//!   manifest's entry keeps that entry's hash without being read again.
//! - [`changed_ids`] is the content-hash diff: the ids whose hash differs from what the game has
//!   (or that the game does not have).
//! - [`push_delta`] scans, diffs and sends each changed file through a [`CookedSink`], and updates
//!   the manifest of what the game has as each send succeeds. [`AgentSink`] sends over the game's
//!   agent connection (`assets.push`, ADR-7836; an Android device's through its adb forward, ADR-8472,
//!   an iOS device's over the LAN), so the game writes the file into its data dir and hot-reloads it in
//!   the same call; [`DirSink`] writes into a directory (a device data dir reachable as files, and the
//!   tests' fake device).
//! - The [`FastIterate`] resource keeps, per launch, the manifest of what the launched game has. When
//!   a launch reaches *running* ([`observe`], called every editor frame by
//!   `asset_watch::pump_asset_watch`), a worker hashes the launch platform's cooked cache as the
//!   baseline (what the game was built or packaged from). [`start`] runs one fast-iterate push on a
//!   worker: the launch's cook (`launch::Launcher::push_cooker`, default an incremental cook for the
//!   launch's platform), then [`push_delta`] to the launch's agent directory. The
//!   [`FastIterateReport`] carries the timing breakdown: cook, hash, transfer and reload.
//!
//! Agent: `editor.fast_iterate_push { wait_ms? }` and `editor.fast_iterate_status`; palette command
//! `launch.fast_iterate_push` (Ctrl+Alt+U).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use regia_agent::protocol::{RpcError, UNSUPPORTED};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::{AssetId, cook_set};
use regia_core::file_stamp::FileIdentity;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::launch::{LaunchTarget, Launcher, PushConnector, PushCooker, PushTransport};
use crate::viewport_agent::Handler;

/// The Output Log target of fast-iterate lines.
pub const LOG_TARGET: &str = "regia_editor::fast_iterate";

/// The palette command (and agent-parity action) id of a fast-iterate push.
pub const COMMAND_ID: &str = "launch.fast_iterate_push";

/// The default shortcut of [`COMMAND_ID`].
pub const SHORTCUT: &str = "Ctrl+Alt+U";

/// The longest `editor.fast_iterate_push` holds the editor frame waiting for its push (the handler
/// runs on the editor thread); a push still running then answers `pending: true`.
pub const WAIT_BOUND_MS: u64 = crate::launch::WAIT_BOUND_MS;

/// The methods' error codes (lowercase ascii, listed on `book/agents/fast-iterate.md`).
pub mod codes {
    /// No project is open.
    pub const NO_PROJECT: &str = "fast_iterate_no_project";
    /// No launch is running (start one with `editor.launch`).
    pub const NO_LAUNCH: &str = "fast_iterate_no_launch";
    /// The running Android or iOS launch has no open agent transport (the adb forward did not open,
    /// or the iOS app has not said where it listens).
    pub const NO_TRANSPORT: &str = "fast_iterate_no_transport";
    /// A fast-iterate push is already running.
    pub const BUSY: &str = "fast_iterate_busy";
    /// The worker thread could not start.
    pub const SPAWN_FAILED: &str = "fast_iterate_spawn_failed";

    /// Every code, for the book page and its test.
    pub const ALL: &[&str] = &[NO_PROJECT, NO_LAUNCH, NO_TRANSPORT, BUSY, SPAWN_FAILED];
}

// ---------------------------------------------------------------------------
// The cooked-cache manifest and the content-hash diff
// ---------------------------------------------------------------------------

/// A BLAKE3 hash of a cooked file's bytes.
pub type ContentHash = [u8; 32];

/// One cooked file of a cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedEntry {
    /// The file's size in bytes.
    pub len: u64,
    /// Which version of the file was hashed (`None`: unknown, so the next scan reads it again).
    pub identity: Option<FileIdentity>,
    /// The BLAKE3 hash of the file's bytes.
    pub hash: ContentHash,
}

impl CookedEntry {
    /// The entry of `bytes`, read from the file version `identity`.
    #[must_use]
    pub fn of_bytes(bytes: &[u8], identity: Option<FileIdentity>) -> Self {
        Self {
            len: bytes.len() as u64,
            identity,
            hash: *blake3::hash(bytes).as_bytes(),
        }
    }

    /// Whether `identity` says the file is the one this entry hashed.
    fn same_file(&self, identity: FileIdentity) -> bool {
        self.len == identity.len() && identity.modified().is_some() && self.identity == Some(identity)
    }
}

/// The cooked files of a cache (or what a launched game has), by asset id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CookedManifest {
    entries: BTreeMap<AssetId, CookedEntry>,
}

impl CookedManifest {
    /// The number of assets.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether it lists no asset.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry of `id`.
    #[must_use]
    pub fn get(&self, id: AssetId) -> Option<&CookedEntry> {
        self.entries.get(&id)
    }

    /// Sets the entry of `id`.
    pub fn insert(&mut self, id: AssetId, entry: CookedEntry) {
        self.entries.insert(id, entry);
    }

    /// The entries in id order.
    pub fn iter(&self) -> impl Iterator<Item = (&AssetId, &CookedEntry)> {
        self.entries.iter()
    }
}

/// What a [`scan_cooked`] read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Cooked files listed.
    pub files: usize,
    /// Files read and hashed (the others kept the previous manifest's hash).
    pub hashed: usize,
    /// Bytes read and hashed.
    pub hashed_bytes: u64,
}

/// The asset id of a cooked file name (`<id>.fckd`).
fn cooked_id(name: &std::ffi::OsStr) -> Option<AssetId> {
    name.to_str()?.strip_suffix(".fckd")?.parse().ok()
}

/// Lists the cooked files of `cache` (`<id>.fckd`; other files are skipped). A file whose
/// identity equals its entry in `previous` keeps that hash without being read; every other file
/// is read and hashed. A missing `cache` is an empty manifest; a file that vanishes mid-scan is
/// skipped.
///
/// # Errors
///
/// Listing the directory, or reading a listed file, failed for a reason other than it not existing.
pub fn scan_cooked(cache: &Path, previous: &CookedManifest) -> io::Result<(CookedManifest, ScanStats)> {
    let _span = tracing::info_span!(target: LOG_TARGET, "fast_iterate_scan").entered();
    let mut out = CookedManifest::default();
    let mut stats = ScanStats::default();
    let names = match cook_set::names(cache) {
        Ok(names) => names,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((out, stats)),
        Err(e) => return Err(e),
    };
    for name in names {
        let Some(id) = cooked_id(&name) else {
            continue;
        };
        let file = cache.join(&name);
        let meta = match cook_set::with_resolved(&file, |path| std::fs::metadata(path)) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if !meta.is_file() {
            continue;
        }
        stats.files += 1;
        let identity = FileIdentity::of_metadata(&meta);
        if let Some(known) = previous.get(id)
            && known.same_file(identity)
        {
            out.insert(id, known.clone());
            continue;
        }
        let bytes = match cook_set::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                stats.files -= 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        stats.hashed += 1;
        stats.hashed_bytes += bytes.len() as u64;
        out.insert(id, CookedEntry::of_bytes(&bytes, Some(identity)));
    }
    Ok((out, stats))
}

/// The content-hash diff: the ids of `current` whose hash differs from `known`'s entry, or that
/// `known` lacks, in id order. Ids only `known` lists (a deleted cooked file) are not in it: the game
/// keeps its copy until it restarts.
#[must_use]
pub fn changed_ids(current: &CookedManifest, known: &CookedManifest) -> Vec<AssetId> {
    current
        .iter()
        .filter(|(id, entry)| known.get(**id).is_none_or(|k| k.hash != entry.hash))
        .map(|(id, _)| *id)
        .collect()
}

// ---------------------------------------------------------------------------
// Where changed files go
// ---------------------------------------------------------------------------

/// What a sink reported about one sent file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SinkAnswer {
    /// How long the game took to reload it (`reload_us` of the `assets.push` answer), when it says.
    pub reload: Option<Duration>,
}

/// Where [`push_delta`] sends the changed cooked files.
pub trait CookedSink {
    /// Sends the cooked bytes of `id`; the error is the reason as text.
    ///
    /// # Errors
    ///
    /// The file did not reach the game.
    fn send(&mut self, id: AssetId, bytes: &[u8]) -> Result<SinkAnswer, String>;
}

/// A [`CookedSink`] writing `<dir>/<id>.fckd` (atomically: a sibling temporary file, then a rename):
/// a device data dir reachable as files, or a test's fake device.
#[derive(Debug, Clone)]
pub struct DirSink {
    /// The directory the files go to (created on the first send).
    pub dir: PathBuf,
}

impl CookedSink for DirSink {
    fn send(&mut self, id: AssetId, bytes: &[u8]) -> Result<SinkAnswer, String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let path = self.dir.join(regia_asset::cooked_file_name(id));
        let tmp = self.dir.join(format!(
            ".{}.push-{}",
            regia_asset::cooked_file_name(id),
            std::process::id()
        ));
        regia_agent::confined_fs::write(&tmp, bytes)
            .map_err(|e| format!("cannot write {}: {e}", tmp.display()))?;
        regia_agent::confined_fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot replace {}: {e}", path.display())
        })?;
        Ok(SinkAnswer::default())
    }
}

/// A [`CookedSink`] over a launched game's agent connection: `assets.push { asset, data }`. The game
/// writes the file into its cooked cache and hot-reloads the asset before it answers.
pub struct AgentSink {
    transport: Box<dyn PushTransport>,
}

impl AgentSink {
    /// The sink over `transport`.
    #[must_use]
    pub fn new(transport: Box<dyn PushTransport>) -> Self {
        Self { transport }
    }
}

impl CookedSink for AgentSink {
    fn send(&mut self, id: AssetId, bytes: &[u8]) -> Result<SinkAnswer, String> {
        let answer = self.transport.call(
            "assets.push",
            json!({ "asset": id.to_string(), "data": regia_agent::base64_encode(bytes) }),
        )?;
        Ok(SinkAnswer {
            reload: answer
                .get("reload_us")
                .and_then(Value::as_u64)
                .map(Duration::from_micros),
        })
    }
}

/// What one [`push_delta`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaPush {
    /// Cooked files in the cache.
    pub scanned: usize,
    /// Files read and hashed by the scan.
    pub hashed: usize,
    /// The ids sent, in id order.
    pub sent: Vec<AssetId>,
    /// Bytes sent.
    pub bytes_sent: u64,
    /// Files whose content the game already has.
    pub unchanged: usize,
    /// The ids that did not reach the game, with the reason (sent again next time).
    pub failed: Vec<(AssetId, String)>,
    /// Time spent listing and hashing the cache.
    pub hash_time: Duration,
    /// Time spent sending, less the game's reload time.
    pub transfer_time: Duration,
    /// The game's reload time, as its answers report it.
    pub reload_time: Duration,
}

/// Scans `cache`, sends each cooked file whose content differs from `known` (what the game has)
/// through `sink`, and records each file that arrived in `known`. Files over the push limit
/// (`regia_asset::push::PUSH_MAX_BYTES`) fail with the reason and are not sent.
///
/// # Errors
///
/// The scan failed ([`scan_cooked`]); nothing was sent.
pub fn push_delta(
    cache: &Path,
    known: &mut CookedManifest,
    sink: &mut dyn CookedSink,
) -> io::Result<DeltaPush> {
    let _span = tracing::info_span!(target: LOG_TARGET, "fast_iterate_push_delta").entered();
    let started = Instant::now();
    let (current, stats) = scan_cooked(cache, known)?;
    let mut out = DeltaPush {
        scanned: stats.files,
        hashed: stats.hashed,
        hash_time: started.elapsed(),
        ..DeltaPush::default()
    };
    let changed = changed_ids(&current, known);
    // Unchanged content with a new stat (a recook that wrote the same bytes): keep the new stat so
    // the next scan does not read it again.
    for (id, entry) in current.iter() {
        if !changed.contains(id) {
            known.insert(*id, entry.clone());
        }
    }
    out.unchanged = current.len() - changed.len();
    for id in changed {
        let path = cache.join(regia_asset::cooked_file_name(id));
        let bytes = match cook_set::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                out.failed
                    .push((id, format!("cannot read {}: {e}", path.display())));
                continue;
            }
        };
        if bytes.len() > regia_asset::push::PUSH_MAX_BYTES {
            out.failed.push((
                id,
                format!(
                    "{} is {} bytes, over the push limit of {} (relaunch to see it)",
                    path.display(),
                    bytes.len(),
                    regia_asset::push::PUSH_MAX_BYTES
                ),
            ));
            continue;
        }
        let identity = current.get(id).and_then(|e| e.identity);
        let send_started = Instant::now();
        match sink.send(id, &bytes) {
            Ok(answer) => {
                let spent = send_started.elapsed();
                let reload = answer.reload.unwrap_or_default().min(spent);
                out.reload_time += reload;
                out.transfer_time += spent - reload;
                out.bytes_sent += bytes.len() as u64;
                out.sent.push(id);
                // The bytes sent, which may be newer than the scan's: the next scan compares to them.
                known.insert(id, CookedEntry::of_bytes(&bytes, identity));
            }
            Err(e) => out.failed.push((id, e)),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// One fast-iterate push of a launch
// ---------------------------------------------------------------------------

/// What one fast-iterate push did, with its timing breakdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastIterateReport {
    /// The push's number in this editor session (from 1).
    pub run: u64,
    /// The launch it pushed into.
    pub launch: u32,
    /// Where the launch runs.
    pub target: LaunchTarget,
    /// The cooked-cache platform pushed from.
    pub platform: String,
    /// Time spent cooking.
    pub cook_time: Duration,
    /// Why the cook failed (the delta of what it did cook is pushed anyway).
    pub cook_error: Option<String>,
    /// Why no connection to the game opened (nothing was sent).
    pub connect_error: Option<String>,
    /// The scan, diff and sends.
    pub delta: DeltaPush,
    /// Wall time from the start of the cook to the last answer.
    pub total_time: Duration,
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1_000_000.0).round() / 1000.0
}

impl FastIterateReport {
    /// Whether every changed file reached the game and the cook succeeded.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.cook_error.is_none() && self.connect_error.is_none() && self.delta.failed.is_empty()
    }

    /// The report as `editor.fast_iterate_push` answers it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "run": self.run,
            "launch": self.launch,
            "target": self.target.as_str(),
            "platform": self.platform,
            "ok": self.ok(),
            "pushed": self.delta.sent.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "pushed_count": self.delta.sent.len(),
            "bytes": self.delta.bytes_sent,
            "unchanged": self.delta.unchanged,
            "scanned": self.delta.scanned,
            "hashed": self.delta.hashed,
            "failed": self.delta.failed.iter().map(|(id, e)| json!({ "asset": id.to_string(), "error": e })).collect::<Vec<_>>(),
            "cook_error": self.cook_error,
            "connect_error": self.connect_error,
            "timing_ms": {
                "cook": ms(self.cook_time),
                "hash": ms(self.delta.hash_time),
                "transfer": ms(self.delta.transfer_time),
                "reload": ms(self.delta.reload_time),
                "total": ms(self.total_time),
            },
        })
    }

    /// One Output Log line.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "fast iterate #{}: pushed {} of {} cooked files ({} bytes) in {:.0} ms (cook {:.0}, hash {:.0}, transfer {:.0}, reload {:.0}){}",
            self.run,
            self.delta.sent.len(),
            self.delta.scanned,
            self.delta.bytes_sent,
            ms(self.total_time),
            ms(self.cook_time),
            ms(self.delta.hash_time),
            ms(self.delta.transfer_time),
            ms(self.delta.reload_time),
            if self.ok() {
                String::new()
            } else {
                format!("; {} failed", self.delta.failed.len())
            }
        )
    }
}

/// Everything one fast-iterate push needs, taken from the editor world on its thread.
pub struct FastIterateJob {
    /// The push's number.
    pub run: u64,
    /// The launch.
    pub launch: u32,
    /// Where it runs.
    pub target: LaunchTarget,
    /// The project.
    pub project: PathBuf,
    /// The cooked-cache platform (`android` for a device, the host's otherwise).
    pub platform: String,
    /// The launch's agent directory (its endpoint and token).
    pub agent_dir: PathBuf,
    /// Cooks the project for the platform first (`None`: no cook).
    pub cooker: Option<PushCooker>,
    /// Opens the connection to the game.
    pub connector: PushConnector,
}

impl FastIterateJob {
    /// Cooks, then pushes the delta against `known` (updated with what arrived).
    pub fn run(self, known: &mut CookedManifest) -> FastIterateReport {
        let _span = tracing::info_span!(target: LOG_TARGET, "fast_iterate", run = self.run).entered();
        let started = Instant::now();
        let cook_error = self.cooker.as_ref().and_then(|cook| {
            let _cook = tracing::info_span!(target: LOG_TARGET, "fast_iterate_cook").entered();
            (**cook)(&self.project, &self.platform).err()
        });
        let cook_time = started.elapsed();
        let cache = regia_asset::cooked_cache_dir(&self.project, &self.platform);
        let mut report = FastIterateReport {
            run: self.run,
            launch: self.launch,
            target: self.target,
            platform: self.platform.clone(),
            cook_time,
            cook_error,
            connect_error: None,
            delta: DeltaPush::default(),
            total_time: Duration::ZERO,
        };
        // Connect lazily: a push with nothing changed needs no connection.
        let mut sink = LazyAgentSink {
            connector: self.connector,
            agent_dir: self.agent_dir,
            sink: None,
            connect_error: None,
        };
        match push_delta(&cache, known, &mut sink) {
            Ok(delta) => report.delta = delta,
            Err(e) => {
                report
                    .delta
                    .failed
                    .push((AssetId::NIL, format!("cannot scan {}: {e}", cache.display())));
            }
        }
        report.connect_error = sink.connect_error;
        report.total_time = started.elapsed();
        report
    }
}

/// The connector a launch's pusher uses by default: the endpoint and token the game wrote in its
/// agent directory, over the agent WebSocket (`regia_agent::client`).
#[must_use]
pub fn agent_connector() -> PushConnector {
    crate::launch::default_push_connector()
}

/// An [`AgentSink`] that connects on its first send; a failed connect fails every send after it.
struct LazyAgentSink {
    connector: PushConnector,
    agent_dir: PathBuf,
    sink: Option<AgentSink>,
    connect_error: Option<String>,
}

impl CookedSink for LazyAgentSink {
    fn send(&mut self, id: AssetId, bytes: &[u8]) -> Result<SinkAnswer, String> {
        if let Some(e) = &self.connect_error {
            return Err(e.clone());
        }
        if self.sink.is_none() {
            match (*self.connector)(&self.agent_dir) {
                Ok(transport) => self.sink = Some(AgentSink::new(transport)),
                Err(e) => {
                    self.connect_error = Some(e.clone());
                    return Err(e);
                }
            }
        }
        let Some(sink) = self.sink.as_mut() else {
            return Err("no connection to the game".to_owned());
        };
        let result = sink.send(id, bytes);
        if result.is_err() {
            // The game may have restarted: the next send reconnects.
            self.sink = None;
        }
        result
    }
}

// ---------------------------------------------------------------------------
// The editor resource, the per-frame observer and the agent methods
// ---------------------------------------------------------------------------

/// What the game of the tracked launch has.
#[derive(Default)]
enum Known {
    /// No launch tracked yet.
    #[default]
    None,
    /// The baseline scan runs.
    Scanning(JoinHandle<CookedManifest>),
    /// Known.
    Ready(CookedManifest),
    /// A push owns it (it comes back with the report).
    InJob,
}

/// A running push.
struct Job {
    run: u64,
    /// In a mutex only so the resource is `Sync`; one thread reads it.
    rx: Mutex<Receiver<(FastIterateReport, CookedManifest)>>,
}

/// The editor's fast-iterate state: the tracked launch, what its game has, the running push and the
/// last report. A world resource ([`observe`] inserts it).
#[derive(Resource, Default)]
pub struct FastIterate {
    launch: Option<u32>,
    known: Known,
    job: Option<Job>,
    runs: u64,
    last: Option<FastIterateReport>,
}

impl FastIterate {
    /// The newest finished push.
    #[must_use]
    pub fn last(&self) -> Option<&FastIterateReport> {
        self.last.as_ref()
    }

    /// Whether a push runs.
    #[must_use]
    pub fn running(&self) -> bool {
        self.job.is_some()
    }

    /// Makes a finished baseline scan the known state, so `baseline` reads `ready` before any push
    /// (a push joins the scan itself; without this, status said `scanning` until the first push).
    fn settle_baseline(&mut self) {
        if matches!(&self.known, Known::Scanning(handle) if handle.is_finished())
            && let Known::Scanning(handle) = std::mem::take(&mut self.known)
        {
            self.known = Known::Ready(handle.join().unwrap_or_default());
        }
    }

    /// Takes a finished push's result, waiting at most `wait` for it (and a finished baseline scan).
    fn collect(&mut self, wait: Duration) {
        self.settle_baseline();
        let Some(job) = &self.job else {
            return;
        };
        let run = job.run;
        let got = {
            let rx = job.rx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if wait.is_zero() {
                rx.try_recv().map_err(|e| match e {
                    std::sync::mpsc::TryRecvError::Empty => RecvTimeoutError::Timeout,
                    std::sync::mpsc::TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                })
            } else {
                rx.recv_timeout(wait)
            }
        };
        match got {
            Ok((report, known)) => {
                tracing::info!(target: LOG_TARGET, "[launch {}] {}", report.launch, report.summary());
                if Some(report.launch) == self.launch {
                    self.known = Known::Ready(known);
                }
                self.last = Some(report);
                self.job = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                tracing::warn!(target: LOG_TARGET, "fast iterate #{run}: the worker ended without a report");
                if matches!(self.known, Known::InJob) {
                    // What the game has is unknown now: rescan from the cache.
                    self.known = Known::None;
                    self.launch = None;
                }
                self.job = None;
            }
        }
    }
}

/// The running launch's id, target and cooked-cache platform.
fn running_launch(world: &World) -> Option<(u32, LaunchTarget, String)> {
    let (id, target) = world.get_resource::<Launcher>()?.running()?;
    let platform = match target {
        LaunchTarget::Android => "android".to_owned(),
        LaunchTarget::Standalone | LaunchTarget::External => regia_asset::current_platform(),
        LaunchTarget::IosSimulator | LaunchTarget::IosDevice => "ios".to_owned(),
    };
    Some((id, target, platform))
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

/// Starts the baseline scan of a newly running launch (what its game was built from).
fn track(state: &mut FastIterate, id: u32, cache: PathBuf) {
    state.launch = Some(id);
    let spawned = std::thread::Builder::new()
        .name(format!("launch-{id}-fast-iterate-baseline"))
        .spawn(move || match scan_cooked(&cache, &CookedManifest::default()) {
            Ok((manifest, _)) => manifest,
            Err(e) => {
                tracing::warn!(target: LOG_TARGET, "fast iterate: cannot hash {}: {e}", cache.display());
                CookedManifest::default()
            }
        });
    state.known = match spawned {
        Ok(handle) => Known::Scanning(handle),
        Err(e) => {
            tracing::warn!(target: LOG_TARGET, "fast iterate: no baseline worker ({e})");
            Known::Ready(CookedManifest::default())
        }
    };
}

/// Called every editor frame (`asset_watch::pump_asset_watch`): when a launch reaches *running*,
/// hashes its platform's cooked cache as the baseline of what its game has; collects a finished push.
pub fn observe(world: &mut World) {
    let launch = running_launch(world);
    let project = project_root(world);
    let mut state = world.get_resource_or_insert_with(FastIterate::default);
    state.collect(Duration::ZERO);
    if let (Some((id, _, platform)), Some(project)) = (launch, project)
        && state.launch != Some(id)
        && state.job.is_none()
    {
        track(&mut state, id, regia_asset::cooked_cache_dir(&project, &platform));
    }
}

/// Blocks until the running push answers or `timeout` passes (a hang guard for tests and scripts),
/// and returns the newest finished report (the earlier one when no push ran).
pub fn wait_report(world: &mut World, timeout: Duration) -> Option<FastIterateReport> {
    let mut state = world.get_resource_mut::<FastIterate>()?;
    if state.job.is_some() {
        state.collect(timeout);
    }
    state.last.clone()
}

fn refuse(code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    RpcError::new(UNSUPPORTED, code, message, hint)
}

/// Starts one fast-iterate push into the running launch on a worker; returns its run number.
///
/// # Errors
///
/// [`codes::NO_PROJECT`], [`codes::NO_LAUNCH`], [`codes::NO_TRANSPORT`] (an Android launch without
/// its forward, or an iOS launch whose agent address is not known), [`codes::BUSY`] or
/// [`codes::SPAWN_FAILED`].
pub fn start(world: &mut World) -> Result<u64, RpcError> {
    observe(world);
    let Some(project) = project_root(world) else {
        return Err(refuse(
            codes::NO_PROJECT,
            "no project is open",
            "open a project first (editor.open_project)",
        ));
    };
    let Some((id, target, platform)) = running_launch(world) else {
        return Err(refuse(
            codes::NO_LAUNCH,
            "no launch is running",
            "launch the game first (editor.launch), then push",
        ));
    };
    let agent_dir = match target {
        LaunchTarget::Standalone | LaunchTarget::External => {
            crate::launch::launch_agent_dir(world).map(|(_, dir)| dir)
        }
        LaunchTarget::Android => crate::launch::device_agent_dir(world).map(|(_, _, dir)| dir),
        LaunchTarget::IosSimulator | LaunchTarget::IosDevice => {
            crate::launch::ios_agent_dir(world).map(|(_, dir)| dir)
        }
    };
    let Some(agent_dir) = agent_dir else {
        return Err(refuse(
            codes::NO_TRANSPORT,
            "the launched game's agent transport is not open",
            "wait until editor.launch_status shows the game's agent address, or launch a dev build again",
        ));
    };
    let (connector, cooker) = {
        let launcher = world.resource::<Launcher>();
        (
            launcher.push_connector.clone().unwrap_or_else(agent_connector),
            launcher
                .push_cooker
                .clone()
                .unwrap_or_else(crate::launch::default_push_cooker),
        )
    };
    let mut state = world.resource_mut::<FastIterate>();
    if state.job.is_some() {
        return Err(refuse(
            codes::BUSY,
            "a fast-iterate push is running",
            "wait for it (editor.fast_iterate_status), then push again",
        ));
    }
    let known = std::mem::replace(&mut state.known, Known::InJob);
    state.runs += 1;
    let run = state.runs;
    let job = FastIterateJob {
        run,
        launch: id,
        target,
        project,
        platform,
        agent_dir,
        cooker: Some(cooker),
        connector,
    };
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new()
        .name(format!("launch-{id}-fast-iterate"))
        .spawn(move || {
            let mut known = match known {
                Known::Scanning(handle) => handle.join().unwrap_or_default(),
                Known::Ready(known) => known,
                Known::None | Known::InJob => CookedManifest::default(),
            };
            let report = job.run(&mut known);
            let _ = tx.send((report, known));
        });
    match spawned {
        Ok(_) => {
            state.job = Some(Job {
                run,
                rx: Mutex::new(rx),
            });
            Ok(run)
        }
        Err(e) => {
            // The baseline went with the closure: rescan on the next frame.
            state.known = Known::None;
            state.launch = None;
            Err(refuse(
                codes::SPAWN_FAILED,
                format!("cannot start the fast-iterate worker: {e}"),
                "retry; the editor may be out of threads",
            ))
        }
    }
}

fn status_json(state: &FastIterate) -> Value {
    json!({
        "running": state.job.as_ref().map(|j| j.run),
        "runs": state.runs,
        "launch": state.launch,
        "baseline": match &state.known {
            Known::None => "none",
            Known::Scanning(_) => "scanning",
            Known::Ready(_) => "ready",
            Known::InJob => "in_push",
        },
        "last": state.last.as_ref().map(FastIterateReport::to_json),
    })
}

/// `editor.fast_iterate_push { wait_ms? }`.
fn editor_fast_iterate_push(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let wait_ms = match params.get("wait_ms") {
        None | Some(Value::Null) => WAIT_BOUND_MS,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| RpcError::wrong_type("wait_ms", "a whole number of milliseconds"))?
            .min(WAIT_BOUND_MS),
    };
    let run = start(world)?;
    let mut state = world.resource_mut::<FastIterate>();
    state.collect(Duration::from_millis(wait_ms));
    let done = state
        .last
        .as_ref()
        .filter(|r| r.run == run)
        .map(FastIterateReport::to_json);
    Ok(match done {
        Some(report) => json!({ "run": run, "pending": false, "report": report }),
        None => json!({ "run": run, "pending": true, "report": Value::Null }),
    })
}

/// `editor.fast_iterate_status`.
fn editor_fast_iterate_status(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    observe(world);
    Ok(status_json(world.resource::<FastIterate>()))
}

/// Runs the palette command (Ctrl+Alt+U): a status line for the palette.
pub fn run_command(world: &mut World) -> String {
    match start(world) {
        Ok(run) => format!("Fast iterate #{run}: cooking and pushing the changed assets"),
        Err(e) => e.message,
    }
}

/// The agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.fast_iterate_push",
                tool: "fast_iterate_push",
                description: "Fast iterate (P-300): cook the changed sources for the running launch's platform \
                    (android for a device launch), hash the cooked cache, and push only the cooked files whose \
                    content differs from what the launched game has into it over its agent connection \
                    (assets.push; Android through its adb forward, an iOS device over the LAN), where each is hot-reloaded. The baseline is \
                    the cooked cache when the launch started running. The report has pushed ids, unchanged and \
                    failed counts and timing_ms { cook, hash, transfer, reload, total }. Waits at most 1 s \
                    (wait_ms); a longer push answers pending: true (poll editor.fast_iterate_status). Refusals: \
                    fast_iterate_no_project, fast_iterate_no_launch, fast_iterate_no_transport, fast_iterate_busy, \
                    fast_iterate_spawn_failed.",
                params: &[ParamSchema {
                    name: "wait_ms",
                    kind: "integer",
                    required: false,
                    description: "How long to wait for the report (0..=1000, default 1000).",
                }],
                result: "{ run, pending, report: null | { run, launch, target, platform, ok, pushed, pushed_count, bytes, unchanged, scanned, hashed, failed, cook_error, connect_error, timing_ms { cook, hash, transfer, reload, total } } }",
                mutating: true,
                permission: Permission::Assets,
            },
            editor_fast_iterate_push as Handler,
        ),
        (
            MethodSchema {
                name: "editor.fast_iterate_status",
                tool: "fast_iterate_status",
                description: "Fast iterate state: the running push's run number (or null), how many ran, the tracked \
                    launch, the baseline state (none, scanning, ready, in_push) and the last report (as \
                    editor.fast_iterate_push answers it).",
                params: &[],
                result: "{ running, runs, launch, baseline, last }",
                mutating: false,
                permission: Permission::Read,
            },
            editor_fast_iterate_status as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cooked(dir: &Path, id: AssetId, bytes: &[u8]) {
        std::fs::create_dir_all(dir).expect("cache dir");
        let path = dir.join(regia_asset::cooked_file_name(id));
        let tmp = dir.join(".tmp-write");
        std::fs::write(&tmp, bytes).expect("write");
        std::fs::rename(&tmp, &path).expect("rename");
    }

    /// A sink that counts what it was sent and writes into a fake device dir.
    struct FakeDevice {
        dir: DirSink,
        sent: Vec<AssetId>,
    }

    impl CookedSink for FakeDevice {
        fn send(&mut self, id: AssetId, bytes: &[u8]) -> Result<SinkAnswer, String> {
            self.sent.push(id);
            self.dir.send(id, bytes)?;
            Ok(SinkAnswer {
                reload: Some(Duration::ZERO),
            })
        }
    }

    fn device_files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(dir)
            .map(|listing| {
                listing
                    .filter_map(Result::ok)
                    .map(|e| {
                        (
                            e.file_name().to_string_lossy().into_owned(),
                            std::fs::read(e.path()).unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The acceptance unit test: against a fake device dir, the first push after the baseline sends
    /// only the cooked files whose content changed (an edited one and a new one), not one rewritten
    /// with the same bytes nor an untouched one; a second push sends nothing; a failed send is sent
    /// again next time.
    #[test]
    fn delta_push_sends_only_changed_cooked_files() {
        let root = regia_test_utils::unique_temp_dir("fast-iterate-delta");
        let cache = root.join("cache");
        let device = root.join("device");
        let (a, b, c, d) = (
            AssetId::new_random(),
            AssetId::new_random(),
            AssetId::new_random(),
            AssetId::new_random(),
        );
        cooked(&cache, a, b"texture a, first cook");
        cooked(&cache, b, b"material b, first cook");
        cooked(&cache, c, b"mesh c, first cook");
        std::fs::write(cache.join("not-a-cooked-file.txt"), b"ignored").expect("other file");
        // What the game was built from.
        let (mut known, stats) = scan_cooked(&cache, &CookedManifest::default()).expect("baseline");
        assert_eq!((known.len(), stats.files, stats.hashed), (3, 3, 3));

        // The cook after an edit: `a` changed, `b` was rewritten with the same bytes, `c` untouched,
        // `d` is new.
        cooked(&cache, a, b"texture a, second cook (edited)");
        cooked(&cache, b, b"material b, first cook");
        cooked(&cache, d, b"new asset d");
        let mut sink = FakeDevice {
            dir: DirSink { dir: device.clone() },
            sent: Vec::new(),
        };
        let delta = push_delta(&cache, &mut known, &mut sink).expect("push");
        let mut want = vec![a, d];
        want.sort();
        assert_eq!(
            delta.sent, want,
            "only the changed and the new cooked files are sent"
        );
        assert_eq!(sink.sent, want);
        assert_eq!(delta.unchanged, 2, "{delta:?}");
        assert_eq!(delta.scanned, 4);
        assert!(delta.failed.is_empty(), "{delta:?}");
        assert_eq!(
            delta.bytes_sent,
            (b"texture a, second cook (edited)".len() + b"new asset d".len()) as u64
        );
        let files = device_files(&device);
        assert_eq!(
            files.len(),
            2,
            "the fake device holds exactly the two sent files: {files:?}"
        );
        assert_eq!(
            files[&regia_asset::cooked_file_name(a)],
            b"texture a, second cook (edited)".to_vec()
        );
        assert_eq!(files[&regia_asset::cooked_file_name(d)], b"new asset d".to_vec());

        // Nothing changed since: nothing is sent, and nothing is read again (stats match).
        sink.sent.clear();
        let again = push_delta(&cache, &mut known, &mut sink).expect("second push");
        assert!(again.sent.is_empty() && sink.sent.is_empty(), "{again:?}");
        assert_eq!(again.unchanged, 4);
        assert_eq!(again.hashed, 0, "unchanged stats keep their hash without a read");

        // A send that fails is not recorded as on the device: the next push sends it again.
        cooked(&cache, c, b"mesh c, second cook");
        struct Refuse;
        impl CookedSink for Refuse {
            fn send(&mut self, _: AssetId, _: &[u8]) -> Result<SinkAnswer, String> {
                Err("the device went away".into())
            }
        }
        let failed = push_delta(&cache, &mut known, &mut Refuse).expect("failed push");
        assert_eq!(failed.failed.len(), 1);
        assert_eq!(failed.failed[0].0, c);
        let retried = push_delta(&cache, &mut known, &mut sink).expect("retry");
        assert_eq!(retried.sent, vec![c]);
        assert_eq!(
            device_files(&device)[&regia_asset::cooked_file_name(c)],
            b"mesh c, second cook".to_vec()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The content hash decides, not the stat: a file rewritten with other bytes of the same size
    /// and a forced-equal modified time is still found when the stat differs from the known one,
    /// and a missing cache is an empty manifest.
    #[test]
    fn scan_hashes_changed_stats_and_reads_a_missing_cache_as_empty() {
        let root = regia_test_utils::unique_temp_dir("fast-iterate-scan");
        let (empty, stats) = scan_cooked(&root.join("missing"), &CookedManifest::default()).expect("missing");
        assert!(empty.is_empty());
        assert_eq!(stats, ScanStats::default());
        let cache = root.join("cache");
        let id = AssetId::new_random();
        cooked(&cache, id, b"AAAA");
        let (first, _) = scan_cooked(&cache, &CookedManifest::default()).expect("scan");
        cooked(&cache, id, b"BBBB");
        // A previous manifest whose identity is unknown forces the read.
        let mut stale = first.clone();
        if let Some(entry) = stale.entries.get_mut(&id) {
            entry.identity = None;
        }
        let (second, stats) = scan_cooked(&cache, &stale).expect("rescan");
        assert_eq!(stats.hashed, 1);
        assert_eq!(changed_ids(&second, &first), vec![id]);
        assert!(changed_ids(&second, &second).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The report's JSON carries the timing breakdown (each named step) and each code is lowercase.
    #[test]
    fn the_report_has_the_timing_breakdown_and_the_codes_are_protocol_codes() {
        let report = FastIterateReport {
            run: 1,
            launch: 7,
            target: LaunchTarget::Android,
            platform: "android".into(),
            cook_time: Duration::from_millis(1500),
            cook_error: None,
            connect_error: None,
            delta: DeltaPush {
                sent: vec![AssetId::NIL],
                scanned: 3,
                unchanged: 2,
                bytes_sent: 10,
                transfer_time: Duration::from_micros(2500),
                reload_time: Duration::from_micros(500),
                ..DeltaPush::default()
            },
            total_time: Duration::from_millis(1510),
        };
        let json = report.to_json();
        assert_eq!(json["timing_ms"]["cook"], 1500.0);
        assert_eq!(json["timing_ms"]["transfer"], 2.5);
        assert_eq!(json["timing_ms"]["reload"], 0.5);
        assert_eq!(json["pushed_count"], 1);
        assert_eq!(json["ok"], true);
        assert!(report.summary().contains("pushed 1 of 3"), "{}", report.summary());
        let page = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../book/agents/fast-iterate.md"),
        )
        .expect("book/agents/fast-iterate.md");
        for code in codes::ALL {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
            assert!(
                page.contains(&format!("`{code}`")),
                "{code} is listed on the book page"
            );
        }
        assert!(page.contains(SHORTCUT) && page.contains(COMMAND_ID));
    }

    /// Without a launch the push refuses with its code, and the status answers.
    #[test]
    fn a_push_without_a_launch_answers_no_launch() {
        let root = regia_test_utils::unique_temp_dir("fast-iterate-nolaunch");
        let mut world = World::new();
        let none = start(&mut world).expect_err("no project");
        assert_eq!(
            none.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(codes::NO_PROJECT)
        );
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(Launcher::default());
        let none = start(&mut world).expect_err("no launch");
        assert_eq!(
            none.data.as_ref().and_then(|d| d["code"].as_str()),
            Some(codes::NO_LAUNCH)
        );
        let status = editor_fast_iterate_status(&mut world, &json!({})).expect("status");
        assert_eq!(status["runs"], 0);
        assert_eq!(status["running"], Value::Null);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The status reads `scanning` while the baseline scan runs and `ready` once it has finished,
    /// with no push (on the Pixel round, `baseline` stayed `scanning` for 120 s until a push joined
    /// the scan). The scan is the real `scan_cooked` over a one-file cache; it starts only when the
    /// test releases the gate, so the `scanning` read is deterministic.
    #[test]
    fn a_finished_baseline_scan_reads_ready_without_a_push() {
        let root = regia_test_utils::unique_temp_dir("fast-iterate-baseline");
        let cache = root.join("cache");
        cooked(&cache, AssetId::new_random(), b"one cooked file");
        let mut world = World::new();
        let (gate, wait) = channel::<()>();
        let scan = std::thread::spawn(move || {
            let _ = wait.recv();
            scan_cooked(&cache, &CookedManifest::default())
                .map_or_else(|_| CookedManifest::default(), |(m, _)| m)
        });
        world.insert_resource(FastIterate {
            launch: Some(3),
            known: Known::Scanning(scan),
            ..FastIterate::default()
        });
        let status = editor_fast_iterate_status(&mut world, &json!({})).expect("status");
        assert_eq!(status["baseline"], "scanning", "{status}");
        gate.send(()).expect("release the scan");
        // Hang guard only: the scan of one file ends long before it; the read below decides.
        let guard = Instant::now() + Duration::from_secs(120);
        let status = loop {
            let status = editor_fast_iterate_status(&mut world, &json!({})).expect("status");
            if status["baseline"] != "scanning" || Instant::now() > guard {
                break status;
            }
            std::thread::yield_now();
        };
        assert_eq!(
            status["baseline"], "ready",
            "a finished scan is the baseline before any push: {status}"
        );
        assert_eq!(
            (status["runs"].clone(), status["running"].clone()),
            (json!(0), Value::Null)
        );
        match &world.resource::<FastIterate>().known {
            Known::Ready(manifest) => assert_eq!(manifest.len(), 1, "the scan's manifest is kept"),
            _ => panic!("the baseline is ready"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
