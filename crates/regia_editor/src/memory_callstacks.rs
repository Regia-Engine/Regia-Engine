// SPDX-License-Identifier: MPL-2.0
//! Allocation queries over memory snapshots: leaks between two marks, growth, grouping by
//! callstack, owner or subsystem (PRF-11, ADR-13385).
//!
//! While the allocation trace is on (`regia_core::memory::arm_trace`) and the process runs the
//! tagging allocator, every snapshot of an in-process source (`memory_browser::take`) carries an
//! [`AllocationTable`]: the live traced allocations with their size, subsystem, owner and
//! callstack (the allocating thread's memory scopes and call frames, outermost first), plus the
//! trace's mark when it was taken. A process source carries none (the protocol does not report
//! allocations).
//!
//! Two queries compare snapshots `a` and `b`:
//! - [`QueryKind::Live`]: the allocations live in `b` that were made after `a` was taken (still
//!   live across the second mark: the leak view).
//! - [`QueryKind::Growth`]: per group, the live bytes and count in `a` and in `b` and their
//!   change.
//!
//! Both group by [`GroupBy::Callstack`], [`GroupBy::Owner`] or [`GroupBy::Subsystem`] and sort the
//! largest first. The Memory tab's **Allocation queries** view ([`allocations_ui`],
//! [`AllocationQueryView`]) caches results by snapshot identity, runs large queries on a worker
//! thread with progress, virtualizes the result list and expands raw call-path frames keyed by
//! escaped [`AllocationGroup::key`] (ADR-13705). The agent twin is
//! `editor.memory_allocations { action: trace | status | query | view }`
//! (`book/agents/profiler.md`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::memory::{self, AllocationTrace, MAX_TRACE_CAPACITY, TraceConfig};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::memory_browser::{
    MemoryBrowser, MemoryView, NamedSnapshot, bytes_text, delta_text, diff_sides, find, take,
};
use crate::viewport_agent::Handler;

/// Group key of an allocation made outside every scope ([`GroupBy::Callstack`]).
pub const NO_CALLSTACK: &str = "unscoped";

/// Group key of an allocation with no owner ([`GroupBy::Owner`]).
pub const NO_OWNER: &str = "unowned";

/// Separator between a callstack's escaped frames in its group key.
pub const FRAME_SEPARATOR: &str = " > ";

/// Default number of groups a query returns.
pub const DEFAULT_TOP: usize = 50;

/// Most groups a query returns.
pub const MAX_TOP: usize = 1000;

/// Height of the virtualized allocation query result list, points.
pub const QUERY_LIST_HEIGHT: f32 = 240.0;

/// Combined record count above which [`AllocationQueryView`] runs queries on a background worker.
pub const WORKER_RECORD_THRESHOLD: usize = 4_096;

/// Records scanned between worker progress updates and cancellation checks.
const WORKER_PROGRESS_STEP: usize = 512;

/// One distinct callstack of a table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Callstack {
    /// Frame names, outermost first: subsystem, owner and call-frame names.
    pub frames: Vec<String>,
    /// Whether the allocating thread's path was deeper than the trace keeps (innermost frames
    /// missing).
    pub truncated: bool,
}

impl Callstack {
    /// The callstack's group key: escaped frames joined by [`FRAME_SEPARATOR`].
    ///
    /// A backslash escapes literal backslashes, `>` and `…` in frame names. A real single
    /// frame named `unscoped` receives a leading backslash; an empty path uses [`NO_CALLSTACK`].
    /// Truncation appends an unescaped ` > …` marker.
    #[must_use]
    pub fn key(&self) -> String {
        let capacity = self.frames.iter().map(String::len).sum::<usize>()
            + FRAME_SEPARATOR.len() * self.frames.len().saturating_sub(1);
        let mut key = String::with_capacity(capacity);
        for (index, frame) in self.frames.iter().enumerate() {
            if index != 0 {
                key.push_str(FRAME_SEPARATOR);
            }
            for character in frame.chars() {
                if matches!(character, '\\' | '>' | '…') {
                    key.push('\\');
                }
                key.push(character);
            }
        }
        if self.frames.is_empty() {
            key.push_str(NO_CALLSTACK);
        } else if key == NO_CALLSTACK {
            key.insert(0, '\\');
        }
        if self.truncated {
            key.push_str(FRAME_SEPARATOR);
            key.push('…');
        }
        key
    }
}

/// One live traced allocation of a snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationRecord {
    /// Allocation order, process-wide (larger: later).
    pub seq: u64,
    /// Live bytes.
    pub bytes: u64,
    /// The subsystem it counts against.
    pub subsystem: String,
    /// The owner it counts against.
    pub owner: Option<String>,
    /// Index into [`AllocationTable::callstacks`].
    pub callstack: u32,
}

/// The traced allocations live when a snapshot was taken.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocationTable {
    /// The trace's mark: every record later snapshots hold with a larger `seq` was allocated after
    /// this one was taken.
    pub mark: u64,
    /// Sampled allocations the trace table had no room for (0: the table is complete).
    pub dropped: u64,
    /// One in how many allocations of at least `min_bytes` was sampled (1: all).
    pub sample_every: u64,
    /// Allocations below this size were not sampled.
    pub min_bytes: u64,
    /// The distinct callstacks.
    pub callstacks: Vec<Callstack>,
    /// The records, in allocation order.
    pub records: Vec<AllocationRecord>,
}

impl AllocationTable {
    /// The table of `trace` (records interned by callstack); `config` is the sampling in force.
    #[must_use]
    pub fn from_trace(trace: &AllocationTrace, config: TraceConfig) -> Self {
        let mut index: HashMap<memory::CallPath, u32> = HashMap::new();
        let mut callstacks: Vec<Callstack> = Vec::new();
        let records = trace
            .records
            .iter()
            .map(|r| {
                let callstack = *index.entry(r.path).or_insert_with(|| {
                    callstacks.push(Callstack {
                        frames: r.path.names().map(str::to_owned).collect(),
                        truncated: r.path.truncated(),
                    });
                    u32::try_from(callstacks.len() - 1).unwrap_or(u32::MAX)
                });
                AllocationRecord {
                    seq: r.seq,
                    bytes: r.bytes,
                    subsystem: r.subsystem.name().to_owned(),
                    owner: r.owner.map(str::to_owned),
                    callstack,
                }
            })
            .collect();
        Self {
            mark: trace.mark,
            dropped: trace.dropped,
            sample_every: config.sample_every,
            min_bytes: config.min_bytes,
            callstacks,
            records,
        }
    }

    /// The table of the running trace; `None` when it is off.
    #[must_use]
    pub fn capture() -> Option<Self> {
        let _span = tracing::info_span!("memory_allocations_capture").entered();
        let status = memory::trace_status();
        if !status.armed {
            return None;
        }
        Some(Self::from_trace(&memory::trace_snapshot(), status.config))
    }

    /// Live traced bytes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.records.iter().map(|r| r.bytes).sum()
    }

    fn key(&self, record: &AllocationRecord, group_by: GroupBy) -> (String, Option<&Callstack>) {
        match group_by {
            GroupBy::Callstack => {
                let stack = self.callstacks.get(record.callstack as usize);
                (
                    stack.map_or_else(|| NO_CALLSTACK.to_owned(), Callstack::key),
                    stack,
                )
            }
            GroupBy::Owner => (
                match record.owner.as_deref() {
                    Some(owner) if owner == NO_OWNER || owner.starts_with('\\') => {
                        format!("\\{owner}")
                    }
                    Some(owner) => owner.to_owned(),
                    None => NO_OWNER.to_owned(),
                },
                None,
            ),
            GroupBy::Subsystem => (record.subsystem.clone(), None),
        }
    }
}

/// What a query compares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QueryKind {
    /// Allocations live in `b` made after `a` was taken.
    #[default]
    Live,
    /// Live bytes and counts per group in `a` and `b`, and their change.
    Growth,
}

impl QueryKind {
    /// Every kind.
    pub const ALL: [Self; 2] = [Self::Live, Self::Growth];

    /// The agent protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Growth => "growth",
        }
    }

    /// The kind named `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// How a query groups allocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GroupBy {
    /// By the full callstack.
    #[default]
    Callstack,
    /// By owner ([`NO_OWNER`] for none).
    Owner,
    /// By subsystem.
    Subsystem,
}

impl GroupBy {
    /// Every grouping.
    pub const ALL: [Self; 3] = [Self::Callstack, Self::Owner, Self::Subsystem];

    /// The agent protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Callstack => "callstack",
            Self::Owner => "owner",
            Self::Subsystem => "subsystem",
        }
    }

    /// The grouping named `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.name() == name)
    }
}

/// One group of a query's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AllocationGroup {
    /// The group key: a callstack ([`Callstack::key`]), an owner or a subsystem name.
    pub key: String,
    /// The callstack's frames, outermost first ([`GroupBy::Callstack`] only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<Vec<String>>,
    /// Live bytes in `a` (0 for [`QueryKind::Live`]).
    pub a_bytes: u64,
    /// Live allocations in `a` (0 for [`QueryKind::Live`]).
    pub a_count: u64,
    /// Live bytes in `b` (for [`QueryKind::Live`]: only those made after `a`).
    pub b_bytes: u64,
    /// Live allocations in `b` (as `b_bytes`).
    pub b_count: u64,
    /// `b_bytes - a_bytes`.
    pub delta_bytes: i64,
    /// `b_count - a_count`.
    pub delta_count: i64,
}

impl AllocationGroup {
    /// Whether this callstack group was truncated past the trace's maximum path depth.
    ///
    /// Literal ellipsis characters in frame names are escaped as `\…` in [`Self::key`], so an
    /// unescaped trailing ` > …` uniquely marks truncation.
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.frames.is_some()
            && self
                .key
                .strip_suffix('…')
                .is_some_and(|rest| rest.ends_with(FRAME_SEPARATOR))
    }

    /// The human-readable label for display: raw unescaped frame or owner names rather than the
    /// escaped identity [`Self::key`].
    #[must_use]
    pub fn display_label(&self, group_by: GroupBy) -> String {
        match group_by {
            GroupBy::Callstack => match &self.frames {
                Some(frames) => {
                    let base = if frames.is_empty() {
                        tr!("ed-memory-callstacks-unscoped", "unscoped")
                    } else {
                        frames.join(FRAME_SEPARATOR)
                    };
                    if self.is_truncated() {
                        format!("{base}{FRAME_SEPARATOR}…")
                    } else {
                        base
                    }
                }
                None => self.key.clone(),
            },
            GroupBy::Owner => {
                if self.key == NO_OWNER {
                    tr!("ed-memory-callstacks-unowned", "unowned")
                } else if let Some(raw) = self.key.strip_prefix('\\') {
                    raw.to_owned()
                } else {
                    self.key.clone()
                }
            }
            GroupBy::Subsystem => self.key.clone(),
        }
    }
}

/// A query's answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AllocationQuery {
    /// The earlier snapshot.
    pub a: String,
    /// The later snapshot.
    pub b: String,
    /// [`QueryKind::name`].
    pub kind: String,
    /// [`GroupBy::name`].
    pub group_by: String,
    /// Groups before the `top` cut.
    pub group_count: usize,
    /// Sum of `delta_bytes` over every group.
    pub delta_bytes: i64,
    /// Sum of `delta_count` over every group.
    pub delta_count: i64,
    /// Whether either table dropped records (the answer undercounts).
    pub incomplete: bool,
    /// The largest groups (most bytes for [`QueryKind::Live`], most growth for
    /// [`QueryKind::Growth`]; ties by key), at most `top`.
    pub groups: Vec<AllocationGroup>,
}

/// Why a query or trace call failed; [`Self::code`] is the agent protocol's reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    /// No snapshot of that name, or no two snapshots to compare.
    Unknown(String),
    /// A snapshot was taken with the trace off (or from a process source).
    NoAllocations(String),
    /// `live` with `a` taken after `b`.
    BadOrder(String),
    /// An unknown `kind`.
    BadKind(String),
    /// An unknown `group_by`.
    BadGroup(String),
    /// `top` outside 1 to [`MAX_TOP`].
    BadTop(String),
    /// A trace setting out of range, or `on` missing.
    BadTrace(String),
    /// A query-view parameter with the wrong JSON type.
    BadView(String),
    /// An unknown action.
    BadAction(String),
}

impl QueryError {
    /// The stable lowercase reason (`book/agents/profiler.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unknown(_) => "memory_unknown_snapshot",
            Self::NoAllocations(_) => "memory_no_allocations",
            Self::BadOrder(_) => "memory_bad_order",
            Self::BadKind(_) => "memory_bad_kind",
            Self::BadGroup(_) => "memory_bad_group",
            Self::BadTop(_) => "memory_bad_top",
            Self::BadTrace(_) => "memory_bad_trace",
            Self::BadView(_) => "memory_bad_view",
            Self::BadAction(_) => "memory_bad_action",
        }
    }

    /// The human-readable reason.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::Unknown(m)
            | Self::NoAllocations(m)
            | Self::BadOrder(m)
            | Self::BadKind(m)
            | Self::BadGroup(m)
            | Self::BadTop(m)
            | Self::BadTrace(m)
            | Self::BadView(m)
            | Self::BadAction(m) => m,
        }
    }
}

/// Serde for [`NamedSnapshot::allocations`]: the shared table reads and writes as the plain table.
pub(crate) mod shared_table {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::AllocationTable;

    /// Writes the table behind the `Arc` (the field skips `None`).
    pub(crate) fn serialize<S: Serializer>(
        table: &Option<Arc<AllocationTable>>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        table.as_deref().serialize(out)
    }

    /// Reads a plain table into a shared one.
    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<Option<Arc<AllocationTable>>, D::Error> {
        Ok(Option::<AllocationTable>::deserialize(input)?.map(Arc::new))
    }
}

fn table_opt<'a>(
    name: &str,
    allocations: Option<&'a AllocationTable>,
) -> Result<&'a AllocationTable, QueryError> {
    allocations.ok_or_else(|| {
        QueryError::NoAllocations(format!(
            "snapshot `{name}` has no allocation table: turn the allocation trace on before taking it (in-process sources only)"
        ))
    })
}

fn signed(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Optional progress counter and cancellation flag for a query scan.
struct ScanProgress<'a> {
    scanned: usize,
    done: Option<&'a AtomicUsize>,
    cancel: Option<&'a AtomicBool>,
}

impl ScanProgress<'_> {
    fn step(&mut self) -> bool {
        self.scanned += 1;
        if self.scanned.is_multiple_of(WORKER_PROGRESS_STEP) {
            if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return false;
            }
            if let Some(d) = self.done {
                d.store(self.scanned, Ordering::Relaxed);
            }
        }
        true
    }

    fn flush(&self) {
        if let Some(d) = self.done {
            d.store(self.scanned, Ordering::Relaxed);
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|c| c.load(Ordering::Relaxed))
    }
}

/// Inputs to a cancellable query over two shared allocation tables.
struct TableQuery<'a> {
    a_name: &'a str,
    a_table: Option<&'a AllocationTable>,
    b_name: &'a str,
    b_table: Option<&'a AllocationTable>,
    kind: QueryKind,
    group_by: GroupBy,
    top: usize,
}

/// Adds `records` of `t` to the `b` (or `a`) side of `groups`, updating progress and stopping
/// early when cancelled. Returns `false` when cancelled.
fn tally_cancellable<'t>(
    groups: &mut BTreeMap<String, AllocationGroup>,
    t: &'t AllocationTable,
    records: impl Iterator<Item = &'t AllocationRecord>,
    min_seq: Option<u64>,
    group_by: GroupBy,
    side_b: bool,
    progress: &mut ScanProgress<'_>,
) -> bool {
    for r in records {
        if !progress.step() {
            return false;
        }
        if min_seq.is_some_and(|mark| r.seq <= mark) {
            continue;
        }
        let (key, stack) = t.key(r, group_by);
        let g = groups.entry(key).or_insert_with_key(|key| AllocationGroup {
            key: key.clone(),
            frames: stack.map(|s| s.frames.clone()),
            ..AllocationGroup::default()
        });
        if side_b {
            g.b_bytes += r.bytes;
            g.b_count += 1;
        } else {
            g.a_bytes += r.bytes;
            g.a_count += 1;
        }
    }
    progress.flush();
    true
}

/// Runs `spec` with optional progress and cancellation. Returns `Ok(None)` when cancelled.
fn query_tables_cancellable(
    spec: &TableQuery<'_>,
    progress: &mut ScanProgress<'_>,
) -> Result<Option<AllocationQuery>, QueryError> {
    let _span = tracing::info_span!("memory_allocations_query").entered();
    let (ta, tb) = (
        table_opt(spec.a_name, spec.a_table)?,
        table_opt(spec.b_name, spec.b_table)?,
    );
    let mut groups: BTreeMap<String, AllocationGroup> = BTreeMap::new();
    match spec.kind {
        QueryKind::Live => {
            if ta.mark > tb.mark {
                return Err(QueryError::BadOrder(format!(
                    "`{}` was taken after `{}`: pass the earlier snapshot as a",
                    spec.a_name, spec.b_name
                )));
            }
            if !tally_cancellable(
                &mut groups,
                tb,
                tb.records.iter(),
                Some(ta.mark),
                spec.group_by,
                true,
                progress,
            ) {
                return Ok(None);
            }
        }
        QueryKind::Growth => {
            if !tally_cancellable(
                &mut groups,
                ta,
                ta.records.iter(),
                None,
                spec.group_by,
                false,
                progress,
            ) {
                return Ok(None);
            }
            if !tally_cancellable(
                &mut groups,
                tb,
                tb.records.iter(),
                None,
                spec.group_by,
                true,
                progress,
            ) {
                return Ok(None);
            }
        }
    }
    if progress.is_cancelled() {
        return Ok(None);
    }
    let mut rows: Vec<AllocationGroup> = groups
        .into_values()
        .map(|mut g| {
            g.delta_bytes = signed(g.b_bytes).saturating_sub(signed(g.a_bytes));
            g.delta_count = signed(g.b_count).saturating_sub(signed(g.a_count));
            g
        })
        .filter(|g| g.delta_bytes != 0 || g.delta_count != 0)
        .collect();
    // Most growth first, then by key (the map already ordered keys; the sort is stable).
    rows.sort_by_key(|g| std::cmp::Reverse(g.delta_bytes));
    let group_count = rows.len();
    let delta_bytes = rows.iter().fold(0i64, |s, g| s.saturating_add(g.delta_bytes));
    let delta_count = rows.iter().fold(0i64, |s, g| s.saturating_add(g.delta_count));
    rows.truncate(spec.top);
    Ok(Some(AllocationQuery {
        a: spec.a_name.to_owned(),
        b: spec.b_name.to_owned(),
        kind: spec.kind.name().to_owned(),
        group_by: spec.group_by.name().to_owned(),
        group_count,
        delta_bytes,
        delta_count,
        incomplete: ta.dropped > 0 || tb.dropped > 0,
        groups: rows,
    }))
}

/// Runs a `kind` query grouped by `group_by` over snapshots `a` and `b`, keeping the `top`
/// largest groups.
///
/// Frame keys follow [`Callstack::key`]. Owner keys prefix a backslash when a real name
/// equals [`NO_OWNER`] or starts with a backslash.
///
/// # Errors
///
/// A snapshot without an allocation table, or a live query with `a` taken after `b`.
pub fn query(
    a: &NamedSnapshot,
    b: &NamedSnapshot,
    kind: QueryKind,
    group_by: GroupBy,
    top: usize,
) -> Result<AllocationQuery, QueryError> {
    let spec = TableQuery {
        a_name: &a.name,
        a_table: a.allocations.as_deref(),
        b_name: &b.name,
        b_table: b.allocations.as_deref(),
        kind,
        group_by,
        top,
    };
    let mut progress = ScanProgress {
        scanned: 0,
        done: None,
        cancel: None,
    };
    let answer = query_tables_cancellable(&spec, &mut progress)?;
    // `cancel` is `None`, so cancellation never occurs.
    Ok(answer.unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Query view state, identity cache, worker with progress, and Memory tab UI (ADR-13705)

/// Progress of an in-flight background allocation query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryProgress {
    /// Records scanned so far.
    pub done: usize,
    /// Total records to scan.
    pub total: usize,
}

impl QueryProgress {
    /// Progress fraction in `0.0..=1.0`.
    #[must_use]
    pub fn fraction(self) -> f32 {
        if self.total == 0 {
            1.0
        } else {
            (self.done.min(self.total) as f32 / self.total as f32).clamp(0.0, 1.0)
        }
    }
}

/// Stable snapshot identity keeping a shared handle to its allocation table (ABA-safe `Arc::ptr_eq`).
#[derive(Clone, Debug)]
struct SnapshotIdentity {
    name: String,
    index: u64,
    table: Option<Arc<AllocationTable>>,
}

impl SnapshotIdentity {
    fn from_snapshot(s: &NamedSnapshot) -> Self {
        Self {
            name: s.name.clone(),
            index: s.index,
            table: s.allocations.clone(),
        }
    }

    fn record_count(&self) -> usize {
        self.table.as_ref().map_or(0, |t| t.records.len())
    }
}

impl PartialEq for SnapshotIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.index == other.index
            && match (&self.table, &other.table) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

impl Eq for SnapshotIdentity {}

/// Identity of a cached or running query: snapshot pair + query parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
struct QueryIdentity {
    a: SnapshotIdentity,
    b: SnapshotIdentity,
    kind: QueryKind,
    group_by: GroupBy,
    top: usize,
}

impl QueryIdentity {
    fn total_records(&self) -> usize {
        match self.kind {
            QueryKind::Live => self.b.record_count(),
            QueryKind::Growth => self.a.record_count().saturating_add(self.b.record_count()),
        }
    }
}

/// Shared outcome of an allocation query.
type QueryResult = Result<Arc<AllocationQuery>, QueryError>;

/// Synchronized slot through which a background worker hands back its query outcome.
type WorkerOutcome = Arc<Mutex<Option<QueryResult>>>;

/// Cached query answer stored with its identity and shared `Arc` so drawing never copies groups.
#[derive(Clone, Debug)]
struct CachedQuery {
    identity: QueryIdentity,
    result: QueryResult,
}

/// An in-flight worker query for large snapshot tables.
#[derive(Debug)]
struct PendingQuery {
    identity: QueryIdentity,
    done: Arc<AtomicUsize>,
    total: usize,
    cancel: Arc<AtomicBool>,
    outcome: WorkerOutcome,
}

/// One row of the flattened, virtualized query result list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DisplayRow {
    /// A grouped result row (escaped `key` for identity; `group_index` into the cached query).
    Group {
        group_index: usize,
        key: String,
        expanded: bool,
        has_frames: bool,
    },
    /// One raw call-path frame under an expanded callstack group.
    Frame {
        key: String,
        depth: usize,
        frame: String,
    },
    /// Truncation notice under an expanded truncated callstack group.
    Truncated { key: String, depth: usize },
}

impl DisplayRow {
    fn key(&self) -> &str {
        match self {
            Self::Group { key, .. } | Self::Frame { key, .. } | Self::Truncated { key, .. } => key,
        }
    }
}

/// View state of the Profiler's **Memory ▸ Allocation queries** tab (view-only, never pushed to
/// the editor's undo stack; ADR-13705).
#[derive(Resource, Debug)]
pub struct AllocationQueryView {
    /// Whether the query shows live leaks after Mark A or net growth between Mark A and Mark B.
    pub kind: QueryKind,
    /// How allocations are grouped.
    pub group_by: GroupBy,
    /// Maximum groups returned (1 to [`MAX_TOP`]).
    pub top: usize,
    /// Sampling configuration used when starting a trace from this view.
    pub trace_config: TraceConfig,
    /// Selected group, identified by its escaped [`AllocationGroup::key`].
    pub selected_key: Option<String>,
    /// Expanded callstack groups, identified by their escaped [`AllocationGroup::key`].
    pub expanded_keys: BTreeSet<String>,
    /// Virtualized, keyboard-navigable result list state.
    pub keys: crate::canvas_keys::ListKeys,
    /// Last status line from trace or snapshot actions in this view.
    pub status: String,
    /// Combined record count above which queries run on a worker thread (default
    /// [`WORKER_RECORD_THRESHOLD`]).
    pub worker_threshold: usize,
    /// Last completed query result for a snapshot identity.
    cache: Option<CachedQuery>,
    /// Currently running background query, if any.
    pending: Option<PendingQuery>,
    /// Deferred expand-all (`Some(true)`) or collapse-all (`Some(false)`) applied when a
    /// background query finishes storing its result.
    expand_when_ready: Option<bool>,
    /// Cached flattened rows for the virtualized list.
    rows: Vec<DisplayRow>,
    /// Revision `rows` was built at.
    rows_revision: u64,
    /// Incremented whenever `cache` or `expanded_keys` changes.
    state_revision: u64,
    /// Number of queries started (cache misses).
    pub cache_builds: u64,
    /// Number of syncs served directly from the cache.
    pub cache_hits: u64,
    /// Number of queries dispatched to a background worker thread.
    pub worker_runs: u64,
}

impl Default for AllocationQueryView {
    fn default() -> Self {
        Self {
            kind: QueryKind::Live,
            group_by: GroupBy::Callstack,
            top: DEFAULT_TOP,
            trace_config: TraceConfig::default(),
            selected_key: None,
            expanded_keys: BTreeSet::new(),
            keys: crate::canvas_keys::ListKeys::default(),
            status: String::new(),
            worker_threshold: WORKER_RECORD_THRESHOLD,
            cache: None,
            pending: None,
            expand_when_ready: None,
            rows: Vec::new(),
            rows_revision: 0,
            state_revision: 1,
            cache_builds: 0,
            cache_hits: 0,
            worker_runs: 0,
        }
    }
}

impl AllocationQueryView {
    /// Progress of an in-flight worker query, or `None` when idle.
    #[must_use]
    pub fn progress(&self) -> Option<QueryProgress> {
        self.pending.as_ref().map(|p| QueryProgress {
            done: p.done.load(Ordering::Relaxed),
            total: p.total,
        })
    }

    /// Whether a background worker query is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.pending.is_some()
    }

    /// The cached query result (`Ok` or `Err`), if one matches the last synchronized snapshots.
    #[must_use]
    pub fn cached_result(&self) -> Option<Result<&AllocationQuery, &QueryError>> {
        self.cache.as_ref().map(|c| match &c.result {
            Ok(q) => Ok(q.as_ref()),
            Err(e) => Err(e),
        })
    }

    /// Shared handle to the cached query answer, when ready and `Ok`.
    #[must_use]
    pub fn cached_query(&self) -> Option<Arc<AllocationQuery>> {
        self.cache.as_ref().and_then(|c| c.result.as_ref().ok().cloned())
    }

    /// Number of flattened rows currently in the virtualized result list.
    #[must_use]
    pub fn display_row_count(&self) -> usize {
        self.rows.len()
    }

    /// Cancels any in-flight worker query.
    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Polls an in-flight worker query without blocking. Returns `true` when a result landed.
    pub fn poll_worker(&mut self) -> bool {
        let finished = self.pending.as_ref().and_then(|pending| {
            pending
                .outcome
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        });
        let Some(result) = finished else {
            return false;
        };
        if let Some(pending) = self.pending.take() {
            self.cache = Some(CachedQuery {
                identity: pending.identity,
                result,
            });
            self.apply_pending_expand();
            self.state_revision = self.state_revision.wrapping_add(1);
            return true;
        }
        false
    }

    fn apply_pending_expand(&mut self) {
        if let Some(all) = self.expand_when_ready.take() {
            if all {
                self.expand_all();
            } else {
                self.collapse_all();
            }
        }
    }

    /// Synchronizes the cache and worker against `browser`'s active snapshot pair (`diff_sides`).
    ///
    /// Runs inside [`memory::untraced`] so browsing queries does not pollute an active trace.
    pub fn sync_query(&mut self, browser: &MemoryBrowser) {
        memory::untraced(|| self.sync_query_untraced(browser));
    }

    fn sync_query_untraced(&mut self, browser: &MemoryBrowser) {
        let _ = self.poll_worker();
        let Some((a_name, b_name)) = diff_sides(browser) else {
            self.cancel_pending();
            if self.cache.take().is_some() {
                self.state_revision = self.state_revision.wrapping_add(1);
            }
            return;
        };
        let (Ok(sa), Ok(sb)) = (find(browser, &a_name), find(browser, &b_name)) else {
            self.cancel_pending();
            if self.cache.take().is_some() {
                self.state_revision = self.state_revision.wrapping_add(1);
            }
            return;
        };
        let identity = QueryIdentity {
            a: SnapshotIdentity::from_snapshot(sa),
            b: SnapshotIdentity::from_snapshot(sb),
            kind: self.kind,
            group_by: self.group_by,
            top: self.top.clamp(1, MAX_TOP),
        };
        if self.cache.as_ref().is_some_and(|c| c.identity == identity) {
            self.cancel_pending();
            self.cache_hits = self.cache_hits.saturating_add(1);
            return;
        }
        if self.pending.as_ref().is_some_and(|p| p.identity == identity) {
            return;
        }
        self.cancel_pending();
        self.cache_builds = self.cache_builds.saturating_add(1);
        let total = identity.total_records();
        if total > self.worker_threshold && identity.a.table.is_some() && identity.b.table.is_some() {
            if self.cache.take().is_some() {
                self.state_revision = self.state_revision.wrapping_add(1);
            }
            self.spawn_worker(identity, total);
        } else {
            let result = run_identity_sync(&identity);
            self.cache = Some(CachedQuery { identity, result });
            self.apply_pending_expand();
            self.state_revision = self.state_revision.wrapping_add(1);
        }
    }

    fn spawn_worker(&mut self, identity: QueryIdentity, total: usize) {
        let done = Arc::new(AtomicUsize::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome: WorkerOutcome = Arc::new(Mutex::new(None));
        let worker_id = identity.clone();
        let worker_done = Arc::clone(&done);
        let worker_cancel = Arc::clone(&cancel);
        let worker_outcome = Arc::clone(&outcome);
        let spawned = std::thread::Builder::new()
            .name("regia-mem-query".to_owned())
            .spawn(move || {
                memory::untraced(|| {
                    let spec = TableQuery {
                        a_name: &worker_id.a.name,
                        a_table: worker_id.a.table.as_deref(),
                        b_name: &worker_id.b.name,
                        b_table: worker_id.b.table.as_deref(),
                        kind: worker_id.kind,
                        group_by: worker_id.group_by,
                        top: worker_id.top,
                    };
                    let mut progress = ScanProgress {
                        scanned: 0,
                        done: Some(&worker_done),
                        cancel: Some(&worker_cancel),
                    };
                    let res = match query_tables_cancellable(&spec, &mut progress) {
                        Ok(Some(q)) => Some(Ok(Arc::new(q))),
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    };
                    if let Some(res) = res {
                        let mut slot = worker_outcome.lock().unwrap_or_else(PoisonError::into_inner);
                        *slot = Some(res);
                    }
                });
            });
        match spawned {
            Ok(_) => {
                self.worker_runs = self.worker_runs.saturating_add(1);
                self.pending = Some(PendingQuery {
                    identity,
                    done,
                    total,
                    cancel,
                    outcome,
                });
            }
            Err(_) => {
                // Recoverable OS thread-spawn failure: fall back to inline execution.
                let result = run_identity_sync(&identity);
                self.cache = Some(CachedQuery { identity, result });
                self.state_revision = self.state_revision.wrapping_add(1);
            }
        }
    }

    /// Toggles expansion of callstack group `key` (escaped [`AllocationGroup::key`]).
    pub fn toggle_expanded(&mut self, key: &str) {
        if !self.expanded_keys.remove(key) {
            self.expanded_keys.insert(key.to_owned());
        }
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    /// Sets whether callstack group `key` (escaped [`AllocationGroup::key`]) is expanded.
    pub fn set_expanded(&mut self, key: &str, expanded: bool) {
        let changed = if expanded {
            self.expanded_keys.insert(key.to_owned())
        } else {
            self.expanded_keys.remove(key)
        };
        if changed {
            self.state_revision = self.state_revision.wrapping_add(1);
        }
    }

    /// Expands every callstack group currently in the cached query answer.
    pub fn expand_all(&mut self) {
        let Some(query) = self.cached_query() else {
            return;
        };
        let mut changed = false;
        for group in &query.groups {
            if group.frames.is_some() {
                changed |= self.expanded_keys.insert(group.key.clone());
            }
        }
        if changed {
            self.state_revision = self.state_revision.wrapping_add(1);
        }
    }

    /// Collapses every expanded callstack group.
    pub fn collapse_all(&mut self) {
        if !self.expanded_keys.is_empty() {
            self.expanded_keys.clear();
            self.state_revision = self.state_revision.wrapping_add(1);
        }
    }

    /// Rebuilds the flattened virtualized display rows only when cache or expansion changed.
    fn rebuild_rows_if_needed(&mut self) {
        if self.rows_revision == self.state_revision {
            return;
        }
        self.rows.clear();
        if let Some(query) = self.cached_query() {
            let callstack_mode = query.group_by == GroupBy::Callstack.name();
            for (group_index, group) in query.groups.iter().enumerate() {
                let has_frames = callstack_mode && group.frames.is_some();
                let expanded = has_frames && self.expanded_keys.contains(&group.key);
                self.rows.push(DisplayRow::Group {
                    group_index,
                    key: group.key.clone(),
                    expanded,
                    has_frames,
                });
                if expanded && let Some(frames) = &group.frames {
                    for (depth, frame) in frames.iter().enumerate() {
                        self.rows.push(DisplayRow::Frame {
                            key: group.key.clone(),
                            depth,
                            frame: frame.clone(),
                        });
                    }
                    if group.is_truncated() {
                        self.rows.push(DisplayRow::Truncated {
                            key: group.key.clone(),
                            depth: frames.len(),
                        });
                    }
                }
            }
        }
        self.rows_revision = self.state_revision;
    }
}

fn run_identity_sync(identity: &QueryIdentity) -> Result<Arc<AllocationQuery>, QueryError> {
    let spec = TableQuery {
        a_name: &identity.a.name,
        a_table: identity.a.table.as_deref(),
        b_name: &identity.b.name,
        b_table: identity.b.table.as_deref(),
        kind: identity.kind,
        group_by: identity.group_by,
        top: identity.top,
    };
    let mut progress = ScanProgress {
        scanned: 0,
        done: None,
        cancel: None,
    };
    query_tables_cancellable(&spec, &mut progress).map(|q| Arc::new(q.unwrap_or_default()))
}

fn kind_label(kind: QueryKind) -> String {
    match kind {
        QueryKind::Live => tr!("ed-memory-callstacks-kind-live", "Live (leaks)"),
        QueryKind::Growth => tr!("ed-memory-callstacks-kind-growth", "Growth"),
    }
}

fn group_by_label(group_by: GroupBy) -> String {
    match group_by {
        GroupBy::Callstack => tr!("ed-memory-callstacks-group-callstack", "Callstack"),
        GroupBy::Owner => tr!("ed-memory-callstacks-group-owner", "Owner"),
        GroupBy::Subsystem => tr!("ed-memory-callstacks-group-subsystem", "Subsystem"),
    }
}

fn display_row_text(row: &DisplayRow, query: &AllocationQuery, group_by: GroupBy) -> String {
    match row {
        DisplayRow::Group {
            group_index,
            expanded,
            has_frames,
            ..
        } => {
            let Some(group) = query.groups.get(*group_index) else {
                return String::new();
            };
            let label = group.display_label(group_by);
            let bytes = if query.kind == QueryKind::Live.name() {
                bytes_text(Some(group.b_bytes))
            } else {
                delta_text(group.delta_bytes)
            };
            let count = if query.kind == QueryKind::Live.name() {
                group.b_count.to_string()
            } else {
                format!("{:+}", group.delta_count)
            };
            if *has_frames {
                let frame_count = group.frames.as_ref().map_or(0, Vec::len);
                if *expanded {
                    tr!(
                        "ed-memory-callstacks-row-group-expanded",
                        "▾ { $label } · { $bytes } ({ $count } allocs, { $frames } frames, expanded)",
                        label = label,
                        bytes = bytes,
                        count = count,
                        frames = frame_count
                    )
                } else {
                    tr!(
                        "ed-memory-callstacks-row-group-collapsed",
                        "▸ { $label } · { $bytes } ({ $count } allocs, { $frames } frames, collapsed)",
                        label = label,
                        bytes = bytes,
                        count = count,
                        frames = frame_count
                    )
                }
            } else {
                tr!(
                    "ed-memory-callstacks-row-group",
                    "{ $label } · { $bytes } ({ $count } allocs)",
                    label = label,
                    bytes = bytes,
                    count = count
                )
            }
        }
        DisplayRow::Frame { depth, frame, .. } => {
            let indent = "  ".repeat((*depth).min(8) + 1);
            tr!(
                "ed-memory-callstacks-row-frame",
                "{ $indent }[{ $depth }] { $frame }",
                indent = indent,
                depth = depth + 1,
                frame = frame
            )
        }
        DisplayRow::Truncated { depth, .. } => {
            let indent = "  ".repeat((*depth).min(8) + 1);
            tr!(
                "ed-memory-callstacks-row-truncated",
                "{ $indent }… (callstack truncated past depth { $max })",
                indent = indent,
                max = memory::MAX_PATH_DEPTH
            )
        }
    }
}

/// Draws the Profiler's **Memory ▸ Allocation queries** view: trace controls and status, Mark A/B
/// pickers, Live vs Growth mode, Callstack/Owner/Subsystem grouping, worker progress, and the
/// virtualized, keyboard-accessible callstack result table (PRF-11, ADR-13705).
pub fn allocations_ui(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("memory_allocations_ui").entered();
    use crate::agent_parity::{
        PROFILER_MEMORY_COLLAPSE_ALL, PROFILER_MEMORY_EXPAND_ALL, PROFILER_MEMORY_EXPAND_FRAMES,
        PROFILER_MEMORY_GROUP_BY, PROFILER_MEMORY_MARK_A, PROFILER_MEMORY_MARK_B, PROFILER_MEMORY_QUERY_KIND,
        PROFILER_MEMORY_SWAP_MARKS, PROFILER_MEMORY_TAKE, PROFILER_MEMORY_TRACE, action_button,
        action_button_text, action_enabled, action_selectable,
    };

    let tokens = crate::theme::ui_tokens(ui.ctx());
    world.get_resource_or_insert_with(MemoryBrowser::default);
    world.get_resource_or_insert_with(AllocationQueryView::default);

    // 1. Trace bar and live status line.
    let status = memory::trace_status();
    let tracking = memory::tracking_installed();
    let mut take_requested = false;
    let mut trace_toggle: Option<bool> = None;

    ui.horizontal_wrapped(|ui| {
        let trace_label = if status.armed {
            tr!("ed-memory-callstacks-stop-trace", "Stop trace")
        } else {
            tr!("ed-memory-callstacks-start-trace", "Start trace")
        };
        if action_button_text(ui, &PROFILER_MEMORY_TRACE, &trace_label).clicked()
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-trace"))
        {
            trace_toggle = Some(!status.armed);
        }
        if action_button(ui, &PROFILER_MEMORY_TAKE).clicked()
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-take"))
        {
            take_requested = true;
        }
        if status.armed {
            ui.monospace(tr!(
                "ed-memory-callstacks-trace-on-status",
                "Trace on · { $records }/{ $capacity } live · { $dropped } dropped · mark { $mark }",
                records = status.records,
                capacity = status.config.capacity,
                dropped = status.dropped,
                mark = status.mark
            ));
        } else {
            ui.weak(tr!(
                "ed-memory-callstacks-trace-off-status",
                "Trace off · start tracing before taking snapshots to capture callstacks."
            ));
        }
    });

    if let Some(arm) = trace_toggle {
        let config = world.resource::<AllocationQueryView>().trace_config;
        if arm {
            memory::arm_trace(config);
            world.resource_mut::<AllocationQueryView>().status = tr!(
                "ed-memory-callstacks-status-trace-started",
                "Allocation trace started."
            );
        } else {
            memory::disarm_trace();
            world.resource_mut::<AllocationQueryView>().status = tr!(
                "ed-memory-callstacks-status-trace-stopped",
                "Allocation trace stopped."
            );
        }
    }
    if take_requested {
        let message = match take(world, None) {
            Ok(s) => tr!(
                "ed-memory-callstacks-status-took-snapshot",
                "Took snapshot { $name }.",
                name = s.name
            ),
            Err(e) => e.message(),
        };
        world.resource_mut::<AllocationQueryView>().status = message;
    }

    if !tracking {
        ui.colored_label(
            tokens.accents.unsaved,
            tr!(
                "ed-memory-callstacks-no-tagging-allocator",
                "Tagging allocator is not installed in this build; snapshots carry empty allocation tables."
            ),
        );
    }
    let last_status = world.resource::<AllocationQueryView>().status.clone();
    if !last_status.is_empty() {
        ui.weak(&last_status);
    }

    ui.separator();

    // 2. Mark A / Mark B pickers and mode / group-by selectors.
    let snapshot_names: Vec<(String, bool)> = world
        .resource::<MemoryBrowser>()
        .snapshots
        .iter()
        .map(|s| (s.name.clone(), s.allocations.is_some()))
        .collect();
    let active_sides = diff_sides(world.resource::<MemoryBrowser>());
    let mut new_a: Option<String> = None;
    let mut new_b: Option<String> = None;
    let mut swap_marks = false;

    let none_text = tr!("ed-memory-callstacks-none", "(none)");
    let shown_a = active_sides
        .as_ref()
        .map(|(a, _)| a.as_str())
        .or_else(|| world.resource::<MemoryBrowser>().diff_a.as_deref())
        .unwrap_or(&none_text)
        .to_owned();
    let shown_b = active_sides
        .as_ref()
        .map(|(_, b)| b.as_str())
        .or_else(|| world.resource::<MemoryBrowser>().diff_b.as_deref())
        .unwrap_or(&none_text)
        .to_owned();

    ui.horizontal_wrapped(|ui| {
        // Agent twin: `editor.memory_allocations { action: "view", a }`.
        egui::ComboBox::from_label(tr!("ed-memory-callstacks-mark-a", "Mark A"))
            .selected_text(&shown_a)
            .show_ui(ui, |ui| {
                for (name, has_table) in &snapshot_names {
                    let text = if *has_table {
                        name.clone()
                    } else {
                        tr!(
                            "ed-memory-callstacks-snapshot-no-trace",
                            "{ $name } (no trace)",
                            name = name
                        )
                    };
                    if action_selectable(ui, &PROFILER_MEMORY_MARK_A, &text, shown_a == *name).clicked() {
                        new_a = Some(name.clone());
                    }
                }
            });
        // Agent twin: `editor.memory_allocations { action: "view", b }`.
        egui::ComboBox::from_label(tr!("ed-memory-callstacks-mark-b", "Mark B"))
            .selected_text(&shown_b)
            .show_ui(ui, |ui| {
                for (name, has_table) in &snapshot_names {
                    let text = if *has_table {
                        name.clone()
                    } else {
                        tr!(
                            "ed-memory-callstacks-snapshot-no-trace",
                            "{ $name } (no trace)",
                            name = name
                        )
                    };
                    if action_selectable(ui, &PROFILER_MEMORY_MARK_B, &text, shown_b == *name).clicked() {
                        new_b = Some(name.clone());
                    }
                }
            });
        if action_enabled(ui, active_sides.is_some(), &PROFILER_MEMORY_SWAP_MARKS, None).clicked()
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-swap"))
        {
            swap_marks = true;
        }
    });

    if let Some(a) = new_a {
        world.resource_mut::<MemoryBrowser>().diff_a = Some(a);
    }
    if let Some(b) = new_b {
        world.resource_mut::<MemoryBrowser>().diff_b = Some(b);
    }
    if swap_marks && let Some((a, b)) = active_sides {
        let mut browser = world.resource_mut::<MemoryBrowser>();
        browser.diff_a = Some(b);
        browser.diff_b = Some(a);
    }

    let (current_kind, current_group_by) = {
        let view = world.resource::<AllocationQueryView>();
        (view.kind, view.group_by)
    };
    let mut next_kind = current_kind;
    let mut next_group_by = current_group_by;

    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-memory-callstacks-mode-label", "Mode:"));
        for k in QueryKind::ALL {
            let label = kind_label(k);
            if action_selectable(ui, &PROFILER_MEMORY_QUERY_KIND, &label, current_kind == k).clicked() {
                next_kind = k;
            }
        }
        ui.separator();
        ui.label(tr!("ed-memory-callstacks-group-by-label", "Group by:"));
        for g in GroupBy::ALL {
            let label = group_by_label(g);
            if action_selectable(ui, &PROFILER_MEMORY_GROUP_BY, &label, current_group_by == g).clicked() {
                next_group_by = g;
            }
        }
    });

    if next_kind != current_kind || next_group_by != current_group_by {
        let mut view = world.resource_mut::<AllocationQueryView>();
        view.kind = next_kind;
        view.group_by = next_group_by;
    }

    // 3. Synchronize cache / worker against the current snapshot pair.
    world.resource_scope(|world, mut view: Mut<AllocationQueryView>| {
        let browser = world.resource::<MemoryBrowser>();
        view.sync_query(browser);
        view.rebuild_rows_if_needed();
    });

    ui.separator();

    // 4. Worker progress or query status.
    let progress = world.resource::<AllocationQueryView>().progress();
    if let Some(progress) = progress {
        let text = tr!(
            "ed-memory-callstacks-querying-progress",
            "Querying allocations ({ $done } / { $total })…",
            done = progress.done,
            total = progress.total
        );
        ui.add(
            egui::ProgressBar::new(progress.fraction())
                .text(text)
                .show_percentage(),
        );
        ui.ctx().request_repaint();
        return;
    }

    let snapshot_count = world.resource::<MemoryBrowser>().snapshots.len();
    let cached = world
        .resource::<AllocationQueryView>()
        .cache
        .as_ref()
        .map(|c| c.result.clone());

    let Some(result) = cached else {
        if snapshot_count < 2 {
            ui.weak(tr!(
                "ed-memory-callstacks-need-two-snapshots",
                "Take two snapshots while the allocation trace is on to query leaks or growth."
            ));
        } else {
            ui.weak(tr!(
                "ed-memory-callstacks-pick-two-distinct",
                "Pick two distinct snapshots for Mark A and Mark B."
            ));
        }
        return;
    };

    let answer = match result {
        Ok(q) => q,
        Err(err) => {
            ui.colored_label(tokens.accents.alert, err.message());
            return;
        }
    };

    // 5. Query summary bar and expansion controls.
    let delta_tint = if answer.delta_bytes > 0 {
        tokens.accents.alert
    } else {
        tokens.accents.ok
    };
    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!(
            "ed-memory-callstacks-pair-heading",
            "{ $a } → { $b }",
            a = answer.a,
            b = answer.b
        ));
        ui.colored_label(delta_tint, delta_text(answer.delta_bytes));
        ui.monospace(tr!(
            "ed-memory-callstacks-summary-counts",
            "{ $delta_count } allocs · { $shown } of { $total } groups",
            delta_count = format!("{:+}", answer.delta_count),
            shown = answer.groups.len(),
            total = answer.group_count
        ));
    });
    if answer.incomplete {
        ui.colored_label(
            tokens.accents.unsaved,
            tr!(
                "ed-memory-callstacks-incomplete-warning",
                "Incomplete trace: table reached capacity and dropped records."
            ),
        );
    }

    if answer.groups.is_empty() {
        ui.weak(tr!(
            "ed-memory-callstacks-no-matching-allocations",
            "No matching allocations between these marks."
        ));
        return;
    }

    let group_by = GroupBy::from_name(&answer.group_by).unwrap_or(GroupBy::Callstack);

    if group_by == GroupBy::Callstack {
        let mut view = world.resource_mut::<AllocationQueryView>();
        let selected_expandable = view.selected_key.as_ref().and_then(|key| {
            answer
                .groups
                .iter()
                .find(|g| &g.key == key && g.frames.is_some())
                .map(|g| (g.key.clone(), view.expanded_keys.contains(&g.key)))
        });
        ui.horizontal_wrapped(|ui| {
            let toggle_text = match &selected_expandable {
                Some((_, true)) => tr!("ed-memory-callstacks-collapse-frames", "Collapse frames"),
                _ => tr!("ed-memory-callstacks-expand-frames", "Expand frames"),
            };
            if action_enabled(
                ui,
                selected_expandable.is_some(),
                &PROFILER_MEMORY_EXPAND_FRAMES,
                Some(toggle_text),
            )
            .clicked()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-expand-one"))
                && let Some((key, expanded)) = selected_expandable
            {
                view.set_expanded(&key, !expanded);
            }
            if action_button(ui, &PROFILER_MEMORY_EXPAND_ALL).clicked()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-expand-all"))
            {
                view.expand_all();
            }
            if action_button(ui, &PROFILER_MEMORY_COLLAPSE_ALL).clicked()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("memory-alloc-collapse-all"))
            {
                view.collapse_all();
            }
        });
        view.rebuild_rows_if_needed();
    }

    // 6. Virtualized, keyboard-navigable result list (O(visible rows) per frame).
    let mut view = world.resource_mut::<AllocationQueryView>();
    if let Some(selected_key) = view.selected_key.as_deref()
        && let Some(pos) = view
            .rows
            .iter()
            .position(|r| matches!(r, DisplayRow::Group { key, .. } if key == selected_key))
    {
        let current_matches = view
            .keys
            .current
            .and_then(|i| view.rows.get(i))
            .is_some_and(|r| r.key() == selected_key);
        if !current_matches {
            view.keys.retarget(Some(pos));
        }
    }

    let current_row = view.keys.current;
    let total_rows = view.rows.len();
    let list_height = ui
        .available_height()
        .clamp(120.0, QUERY_LIST_HEIGHT.max(ui.available_height() - 64.0));
    let mut keys = std::mem::take(&mut view.keys);
    let events = {
        let rows = &view.rows;
        let name = |i: usize| {
            rows.get(i)
                .map(|row| display_row_text(row, &answer, group_by))
                .unwrap_or_default()
        };
        crate::canvas_keys::list_rows(
            ui,
            "memory-allocation-query-rows",
            &mut keys,
            total_rows,
            list_height,
            current_row,
            &name,
        )
    };
    view.keys = keys;

    // Keep selected_key synchronized with keyboard Up/Down movement.
    if let Some(row) = view.keys.current.and_then(|i| view.rows.get(i))
        && view.selected_key.as_deref() != Some(row.key())
    {
        view.selected_key = Some(row.key().to_owned());
    }

    // Handle Activate (Enter/Space/click) and Left/Right arrow expand/collapse.
    for event in events {
        match event {
            crate::canvas_keys::RowKey::Activate(i) => {
                if let Some(row) = view.rows.get(i).cloned() {
                    view.selected_key = Some(row.key().to_owned());
                    if let DisplayRow::Group {
                        key,
                        has_frames: true,
                        ..
                    } = row
                        && crate::canvas_keys::first_in_this_frame(
                            ui,
                            egui::Id::new(("memory-alloc-toggle", i)),
                        )
                    {
                        view.toggle_expanded(&key);
                    }
                }
            }
            crate::canvas_keys::RowKey::Arrow {
                row: i,
                dx: 1,
                dy: 0,
                alt: false,
                ..
            } => {
                if let Some(DisplayRow::Group {
                    key,
                    has_frames: true,
                    expanded: false,
                    ..
                }) = view.rows.get(i).cloned()
                {
                    view.set_expanded(&key, true);
                }
            }
            crate::canvas_keys::RowKey::Arrow {
                row: i,
                dx: -1,
                dy: 0,
                alt: false,
                ..
            } => match view.rows.get(i).cloned() {
                Some(DisplayRow::Group {
                    key, expanded: true, ..
                }) => {
                    view.set_expanded(&key, false);
                }
                Some(DisplayRow::Frame { key, .. } | DisplayRow::Truncated { key, .. }) => {
                    if let Some(parent) = view
                        .rows
                        .iter()
                        .position(|r| matches!(r, DisplayRow::Group { key: k, .. } if k == &key))
                    {
                        view.keys.focus(parent);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    view.rebuild_rows_if_needed();

    // 7. Selected group detail footer.
    if let Some(selected_key) = view.selected_key.as_deref()
        && let Some(group) = answer.groups.iter().find(|g| g.key == selected_key)
    {
        ui.separator();
        let detail_tint = if group.delta_bytes > 0 {
            tokens.accents.alert
        } else {
            tokens.accents.ok
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(group.display_label(group_by));
            ui.colored_label(detail_tint, delta_text(group.delta_bytes));
            ui.monospace(tr!(
                "ed-memory-callstacks-detail-line",
                "A: { $a_bytes } ({ $a_count }) · B: { $b_bytes } ({ $b_count })",
                a_bytes = bytes_text(Some(group.a_bytes)),
                a_count = group.a_count,
                b_bytes = bytes_text(Some(group.b_bytes)),
                b_count = group.b_count
            ));
        });
    }
}

/// The trace's state for the agent protocol.
#[must_use]
pub fn trace_status_json() -> Value {
    let s = memory::trace_status();
    json!({
        "armed": s.armed,
        "tracking": memory::tracking_installed(),
        "capacity": s.config.capacity,
        "min_bytes": s.config.min_bytes,
        "sample_every": s.config.sample_every,
        "records": s.records,
        "dropped": s.dropped,
        "mark": s.mark,
    })
}

fn refused(e: &QueryError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        e.code(),
        e.message(),
        "see book/agents/profiler.md",
    )
}

/// An optional parameter of the JSON type `as_t` reads; a present value of another type refuses
/// with `bad`.
fn opt<'v, T>(
    params: &'v Map<String, Value>,
    key: &str,
    as_t: impl Fn(&'v Value) -> Option<T>,
    bad: impl Fn(String) -> QueryError,
    expected: &str,
) -> Result<Option<T>, QueryError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => as_t(v)
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` must be {expected}"))),
    }
}

/// The trace config `params` asks for, defaults for what it leaves out.
fn trace_config(params: &Map<String, Value>) -> Result<TraceConfig, QueryError> {
    let d = TraceConfig::default();
    let capacity = opt(
        params,
        "capacity",
        Value::as_u64,
        QueryError::BadTrace,
        "an integer",
    )?
    .unwrap_or(d.capacity as u64);
    if capacity == 0 || capacity > MAX_TRACE_CAPACITY as u64 {
        return Err(QueryError::BadTrace(format!(
            "`capacity` must be 1 to {MAX_TRACE_CAPACITY}"
        )));
    }
    let min_bytes = opt(
        params,
        "min_bytes",
        Value::as_u64,
        QueryError::BadTrace,
        "an integer",
    )?
    .unwrap_or(0);
    let sample_every = opt(
        params,
        "sample_every",
        Value::as_u64,
        QueryError::BadTrace,
        "an integer",
    )?
    .unwrap_or(1);
    if sample_every == 0 {
        return Err(QueryError::BadTrace(
            "`sample_every` must be at least 1".to_owned(),
        ));
    }
    Ok(TraceConfig {
        capacity: usize::try_from(capacity).unwrap_or(MAX_TRACE_CAPACITY),
        min_bytes,
        sample_every,
    })
}

/// `query`'s two snapshots: `a` and `b`, or both absent: the Memory tab's diff sides, else the two
/// newest.
fn query_sides<'b>(
    browser: &'b MemoryBrowser,
    params: &Map<String, Value>,
) -> Result<(&'b NamedSnapshot, &'b NamedSnapshot), QueryError> {
    let a = opt(params, "a", Value::as_str, QueryError::Unknown, "a snapshot name")?;
    let b = opt(params, "b", Value::as_str, QueryError::Unknown, "a snapshot name")?;
    let (a, b) = match (a, b) {
        (Some(a), Some(b)) => (a.to_owned(), b.to_owned()),
        (None, None) => diff_sides(browser).ok_or_else(|| {
            QueryError::Unknown("no two snapshots to compare: take two, or pass a and b".to_owned())
        })?,
        _ => return Err(QueryError::Unknown("pass both a and b, or neither".to_owned())),
    };
    let unknown = |e: crate::memory_browser::SnapshotError| QueryError::Unknown(e.message());
    let sa = find(browser, &a).map_err(unknown)?;
    let sb = find(browser, &b).map_err(unknown)?;
    Ok((sa, sb))
}

fn run(world: &mut World, params: &Map<String, Value>) -> Result<Value, QueryError> {
    let action = opt(params, "action", Value::as_str, QueryError::BadAction, "a string")?.unwrap_or_default();
    match action {
        "trace" => {
            let on = opt(
                params,
                "on",
                Value::as_bool,
                QueryError::BadTrace,
                "true or false",
            )?
            .ok_or_else(|| QueryError::BadTrace("trace needs `on` (true or false)".to_owned()))?;
            if on {
                let config = trace_config(params)?;
                memory::arm_trace(config);
            } else {
                memory::disarm_trace();
            }
            Ok(json!({ "trace": trace_status_json() }))
        }
        "status" => Ok(json!({ "trace": trace_status_json() })),
        "query" => {
            let kind = match opt(
                params,
                "kind",
                Value::as_str,
                QueryError::BadKind,
                "live or growth",
            )? {
                None => QueryKind::default(),
                Some(k) => QueryKind::from_name(k)
                    .ok_or_else(|| QueryError::BadKind("`kind` must be live or growth".to_owned()))?,
            };
            let group_by = match opt(
                params,
                "group_by",
                Value::as_str,
                QueryError::BadGroup,
                "callstack, owner or subsystem",
            )? {
                None => GroupBy::default(),
                Some(g) => GroupBy::from_name(g).ok_or_else(|| {
                    QueryError::BadGroup("`group_by` must be callstack, owner or subsystem".to_owned())
                })?,
            };
            let top = opt(params, "top", Value::as_u64, QueryError::BadTop, "an integer")?
                .unwrap_or(DEFAULT_TOP as u64);
            if top == 0 || top > MAX_TOP as u64 {
                return Err(QueryError::BadTop(format!("`top` must be 1 to {MAX_TOP}")));
            }
            // Borrowed, not cloned: a snapshot's table can hold a million records.
            let empty = MemoryBrowser::default();
            let browser = world.get_resource::<MemoryBrowser>().unwrap_or(&empty);
            let (a, b) = query_sides(browser, params)?;
            let answer = query(a, b, kind, group_by, usize::try_from(top).unwrap_or(MAX_TOP))?;
            Ok(json!({ "query": answer }))
        }
        "view" => run_view(world, params),
        _ => Err(QueryError::BadAction(
            "`action` must be trace, status, query or view".to_owned(),
        )),
    }
}

fn run_view(world: &mut World, params: &Map<String, Value>) -> Result<Value, QueryError> {
    let open = opt(
        params,
        "open",
        Value::as_bool,
        QueryError::BadView,
        "true or false",
    )?;
    let a = opt(params, "a", Value::as_str, QueryError::Unknown, "a snapshot name")?;
    let b = opt(params, "b", Value::as_str, QueryError::Unknown, "a snapshot name")?;
    let kind = match opt(
        params,
        "kind",
        Value::as_str,
        QueryError::BadKind,
        "live or growth",
    )? {
        None => None,
        Some(k) => Some(
            QueryKind::from_name(k)
                .ok_or_else(|| QueryError::BadKind("`kind` must be live or growth".to_owned()))?,
        ),
    };
    let group_by = match opt(
        params,
        "group_by",
        Value::as_str,
        QueryError::BadGroup,
        "callstack, owner or subsystem",
    )? {
        None => None,
        Some(g) => Some(GroupBy::from_name(g).ok_or_else(|| {
            QueryError::BadGroup("`group_by` must be callstack, owner or subsystem".to_owned())
        })?),
    };
    let top = match opt(params, "top", Value::as_u64, QueryError::BadTop, "an integer")? {
        None => None,
        Some(t) if t == 0 || t > MAX_TOP as u64 => {
            return Err(QueryError::BadTop(format!("`top` must be 1 to {MAX_TOP}")));
        }
        Some(t) => Some(usize::try_from(t).unwrap_or(MAX_TOP)),
    };
    let select = opt(
        params,
        "select",
        Value::as_str,
        QueryError::BadView,
        "a group key string",
    )?;
    let expand = opt(
        params,
        "expand",
        Value::as_str,
        QueryError::BadView,
        "a group key string",
    )?;
    let collapse = opt(
        params,
        "collapse",
        Value::as_str,
        QueryError::BadView,
        "a group key string",
    )?;
    let expand_all = opt(
        params,
        "expand_all",
        Value::as_bool,
        QueryError::BadView,
        "true or false",
    )?;

    // Validate snapshot names before mutating view state.
    let unknown = |e: crate::memory_browser::SnapshotError| QueryError::Unknown(e.message());
    {
        let empty = MemoryBrowser::default();
        let browser = world.get_resource::<MemoryBrowser>().unwrap_or(&empty);
        if let Some(a_name) = a {
            let _ = find(browser, a_name).map_err(unknown)?;
        }
        if let Some(b_name) = b {
            let _ = find(browser, b_name).map_err(unknown)?;
        }
    }

    world.get_resource_or_insert_with(MemoryBrowser::default);
    world.get_resource_or_insert_with(AllocationQueryView::default);

    {
        let mut browser = world.resource_mut::<MemoryBrowser>();
        if open == Some(true) {
            browser.view = MemoryView::Allocations;
        }
        if let Some(a_name) = a {
            browser.diff_a = Some(a_name.to_owned());
        }
        if let Some(b_name) = b {
            browser.diff_b = Some(b_name.to_owned());
        }
    }
    {
        let mut view = world.resource_mut::<AllocationQueryView>();
        if let Some(k) = kind {
            view.kind = k;
        }
        if let Some(g) = group_by {
            view.group_by = g;
        }
        if let Some(t) = top {
            view.top = t;
        }
    }

    world.resource_scope(|world, mut view: Mut<AllocationQueryView>| {
        let browser = world.resource::<MemoryBrowser>();
        view.sync_query(browser);
        if let Some(all) = expand_all {
            if view.is_running() {
                view.expand_when_ready = Some(all);
            } else if all {
                view.expand_when_ready = None;
                view.expand_all();
            } else {
                view.expand_when_ready = None;
                view.collapse_all();
            }
        }
        if let Some(key) = expand {
            view.set_expanded(key, true);
        }
        if let Some(key) = collapse {
            if key.is_empty() {
                view.expand_when_ready = view.is_running().then_some(false);
                view.collapse_all();
            } else {
                view.set_expanded(key, false);
            }
        }
        if let Some(key) = select {
            view.selected_key = (!key.is_empty()).then(|| key.to_owned());
        }
        view.rebuild_rows_if_needed();
    });

    let browser = world.resource::<MemoryBrowser>();
    let view = world.resource::<AllocationQueryView>();
    let sides = diff_sides(browser);
    let active_a = sides
        .as_ref()
        .map(|(a, _)| a.as_str())
        .or(browser.diff_a.as_deref());
    let active_b = sides
        .as_ref()
        .map(|(_, b)| b.as_str())
        .or(browser.diff_b.as_deref());
    let expanded: Vec<&str> = view.expanded_keys.iter().map(String::as_str).collect();
    let progress = view.progress().map(|p| {
        json!({
            "done": p.done,
            "total": p.total,
            "fraction": p.fraction(),
        })
    });
    let (query_val, error_val) = match view.cached_result() {
        Some(Ok(q)) => (json!(q), Value::Null),
        Some(Err(e)) => (Value::Null, json!({ "code": e.code(), "message": e.message() })),
        None => (Value::Null, Value::Null),
    };
    Ok(json!({
        "view": {
            "active": browser.view == MemoryView::Allocations,
            "a": active_a,
            "b": active_b,
            "kind": view.kind.name(),
            "group_by": view.group_by.name(),
            "top": view.top,
            "selected": view.selected_key,
            "expanded": expanded,
            "running": view.is_running(),
            "progress": progress,
            "cache": {
                "builds": view.cache_builds,
                "hits": view.cache_hits,
                "worker_runs": view.worker_runs,
            },
            "query": query_val,
            "error": error_val,
        }
    }))
}

/// `editor.memory_allocations { action, on?, capacity?, min_bytes?, sample_every?, a?, b?, kind?,
/// group_by?, top?, open?, select?, expand?, collapse?, expand_all? }`.
fn memory_allocations(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let empty = Map::new();
    let params = params.as_object().unwrap_or(&empty);
    run(world, params).map_err(|e| refused(&e))
}

/// The allocation query methods (ADR-13385, ADR-13705).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.memory_allocations",
            tool: "memory_allocations",
            description: "Allocation queries over the editor Profiler's memory snapshots: trace turns the allocation trace on (sampling settings) or off; while it is on, snapshots of the in-process sources carry the live traced allocations with their callstacks (the allocating thread's memory scopes and call frames). status reads the trace. query compares two snapshots: live lists the allocations made after a that are still live in b (leaks), growth the live bytes and count per group in a and b; both group by callstack, owner or subsystem, largest first. view reads or updates the Memory tab's Allocation queries view state (open, snapshot marks, mode, group_by, selected and expanded callstack groups by escaped group.key, worker progress and cache stats). Needs the tagging allocator in the process (status: tracking).",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: true,
                    description: "trace, status, query or view.",
                },
                ParamSchema {
                    name: "on",
                    kind: "boolean",
                    required: false,
                    description: "trace: true starts (or restarts, empty) the trace, false stops it.",
                },
                ParamSchema {
                    name: "capacity",
                    kind: "integer",
                    required: false,
                    description: "trace: live records the table holds, 1 to 1048576 (default 65536); more are counted as dropped.",
                },
                ParamSchema {
                    name: "min_bytes",
                    kind: "integer",
                    required: false,
                    description: "trace: smallest allocation sampled (default 0).",
                },
                ParamSchema {
                    name: "sample_every",
                    kind: "integer",
                    required: false,
                    description: "trace: sample one in this many allocations of at least min_bytes (default 1: all).",
                },
                ParamSchema {
                    name: "a",
                    kind: "string",
                    required: false,
                    description: "query / view: the earlier snapshot (query requires both or neither; absent uses the Memory tab's diff sides, else the two newest).",
                },
                ParamSchema {
                    name: "b",
                    kind: "string",
                    required: false,
                    description: "query / view: the later snapshot.",
                },
                ParamSchema {
                    name: "kind",
                    kind: "string",
                    required: false,
                    description: "query / view: live (default) or growth.",
                },
                ParamSchema {
                    name: "group_by",
                    kind: "string",
                    required: false,
                    description: "query / view: callstack (default), owner or subsystem.",
                },
                ParamSchema {
                    name: "top",
                    kind: "integer",
                    required: false,
                    description: "query / view: most groups returned, 1 to 1000 (default 50).",
                },
                ParamSchema {
                    name: "open",
                    kind: "boolean",
                    required: false,
                    description: "view: true switches the Memory tab to the Allocation queries view.",
                },
                ParamSchema {
                    name: "select",
                    kind: "string",
                    required: false,
                    description: "view: selects a group by its escaped group.key (empty clears selection).",
                },
                ParamSchema {
                    name: "expand",
                    kind: "string",
                    required: false,
                    description: "view: expands the raw call-path frames of the group with this escaped group.key.",
                },
                ParamSchema {
                    name: "collapse",
                    kind: "string",
                    required: false,
                    description: "view: collapses the call-path frames of this escaped group.key (empty collapses all).",
                },
                ParamSchema {
                    name: "expand_all",
                    kind: "boolean",
                    required: false,
                    description: "view: true expands every callstack group in the view, false collapses all.",
                },
            ],
            result: "trace, status: { trace: { armed, tracking, capacity, min_bytes, sample_every, records, dropped, mark } }; query: { query: { a, b, kind, group_by, group_count, delta_bytes, delta_count, incomplete, groups: [{ key, frames?, a_bytes, a_count, b_bytes, b_count, delta_bytes, delta_count }] } }; view: { view: { active, a, b, kind, group_by, top, selected, expanded, running, progress, cache: { builds, hits, worker_runs }, query, error } }",
            mutating: true,
            permission: Permission::EditScene,
        },
        memory_allocations as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        seq: u64,
        bytes: u64,
        subsystem: &str,
        owner: Option<&str>,
        callstack: u32,
    ) -> AllocationRecord {
        AllocationRecord {
            seq,
            bytes,
            subsystem: subsystem.to_owned(),
            owner: owner.map(str::to_owned),
            callstack,
        }
    }

    fn stacks() -> Vec<Callstack> {
        vec![
            Callstack {
                frames: vec![
                    "assets".to_owned(),
                    "assets.loader".to_owned(),
                    "decode".to_owned(),
                ],
                truncated: false,
            },
            Callstack {
                frames: vec!["render".to_owned()],
                truncated: false,
            },
            Callstack::default(),
        ]
    }

    fn snapshot(name: &str, index: u64, table: Option<AllocationTable>) -> NamedSnapshot {
        NamedSnapshot {
            kind: crate::memory_browser::SNAPSHOT_KIND.to_owned(),
            name: name.to_owned(),
            index,
            source: "edit".to_owned(),
            heap_tracked: true,
            heap_live_bytes: None,
            heap_peak_bytes: None,
            gpu_allocated_bytes: None,
            entities: 0,
            categories: Vec::new(),
            archetypes: None,
            components: None,
            assets: None,
            allocations: table.map(std::sync::Arc::new),
        }
    }

    /// `a` at mark 10 holds seq 3 (render) and 7 (decode); `b` at mark 30 still holds seq 7, and
    /// gained 12 and 25 (decode), 20 (unscoped) while 3 was freed.
    fn pair() -> (NamedSnapshot, NamedSnapshot) {
        let a = AllocationTable {
            mark: 10,
            sample_every: 1,
            callstacks: stacks(),
            records: vec![
                record(3, 400, "render", None, 1),
                record(7, 100, "assets", Some("assets.loader"), 0),
            ],
            ..AllocationTable::default()
        };
        let b = AllocationTable {
            mark: 30,
            sample_every: 1,
            callstacks: stacks(),
            records: vec![
                record(7, 100, "assets", Some("assets.loader"), 0),
                record(12, 1000, "assets", Some("assets.loader"), 0),
                record(20, 64, "unscoped", None, 2),
                record(25, 500, "assets", Some("assets.loader"), 0),
            ],
            ..AllocationTable::default()
        };
        (snapshot("a", 1, Some(a)), snapshot("b", 2, Some(b)))
    }

    /// PRF-11: the allocations made after `a` and still live at `b`, grouped by callstack, owner
    /// or subsystem, largest first; the block live at both marks and the one freed are not leaks.
    #[test]
    fn live_between_two_marks_lists_the_leaked_allocations_by_callstack() {
        let (a, b) = pair();
        let q = query(&a, &b, QueryKind::Live, GroupBy::Callstack, DEFAULT_TOP).expect("query");
        assert_eq!(
            (q.group_count, q.delta_bytes, q.delta_count),
            (2, 1564, 3),
            "{q:?}"
        );
        assert_eq!(q.groups[0].key, "assets > assets.loader > decode");
        assert_eq!(
            q.groups[0].frames.as_deref(),
            Some(
                &[
                    "assets".to_owned(),
                    "assets.loader".to_owned(),
                    "decode".to_owned()
                ][..]
            )
        );
        assert_eq!((q.groups[0].b_bytes, q.groups[0].b_count), (1500, 2));
        assert_eq!((q.groups[0].a_bytes, q.groups[0].a_count), (0, 0));
        assert_eq!(
            (q.groups[1].key.as_str(), q.groups[1].b_bytes),
            (NO_CALLSTACK, 64)
        );
        let by_owner = query(&a, &b, QueryKind::Live, GroupBy::Owner, DEFAULT_TOP).expect("query");
        let keys: Vec<(&str, u64)> = by_owner
            .groups
            .iter()
            .map(|g| (g.key.as_str(), g.b_bytes))
            .collect();
        assert_eq!(keys, [("assets.loader", 1500), (NO_OWNER, 64)]);
        assert!(by_owner.groups.iter().all(|g| g.frames.is_none()));
        let by_subsystem = query(&a, &b, QueryKind::Live, GroupBy::Subsystem, 1).expect("query");
        assert_eq!(by_subsystem.group_count, 2);
        assert_eq!(by_subsystem.groups.len(), 1, "top cuts the list");
        assert_eq!(by_subsystem.groups[0].key, "assets");
    }

    /// PRF-11: growth per group between two snapshots, most growth first, shrinking groups last,
    /// unchanged groups left out.
    #[test]
    fn growth_between_two_snapshots_groups_and_sorts_by_change() {
        let (a, b) = pair();
        let q = query(&a, &b, QueryKind::Growth, GroupBy::Subsystem, DEFAULT_TOP).expect("query");
        let rows: Vec<(&str, u64, u64, i64, i64)> = q
            .groups
            .iter()
            .map(|g| (g.key.as_str(), g.a_bytes, g.b_bytes, g.delta_bytes, g.delta_count))
            .collect();
        assert_eq!(
            rows,
            [
                ("assets", 100, 1600, 1500, 2),
                ("unscoped", 0, 64, 64, 1),
                ("render", 400, 0, -400, -1),
            ]
        );
        assert_eq!((q.delta_bytes, q.delta_count), (1164, 2));
        assert!(!q.incomplete);
        // Same snapshot on both sides: nothing changed.
        let same = query(&b, &b, QueryKind::Growth, GroupBy::Callstack, DEFAULT_TOP).expect("query");
        assert!(same.groups.is_empty());
    }

    #[test]
    fn a_cloned_snapshot_shares_its_table_and_writes_it_as_the_plain_table() {
        let (a, _) = pair();
        let copy = a.clone();
        let (Some(mine), Some(theirs)) = (&a.allocations, &copy.allocations) else {
            unreachable!("pair() gives both snapshots a table");
        };
        assert!(std::sync::Arc::ptr_eq(mine, theirs), "a clone shares the table");
        let json = serde_json::to_value(&a).expect("snapshot json");
        assert_eq!(
            json["allocations"],
            serde_json::to_value(&**mine).expect("table json")
        );
        let back: NamedSnapshot = serde_json::from_value(json).expect("read back");
        assert_eq!(back, a);
        let mut bare = a;
        bare.allocations = None;
        let json = serde_json::to_value(&bare).expect("snapshot json");
        assert!(json.get("allocations").is_none(), "no table, no key");
        let back: NamedSnapshot = serde_json::from_value(json).expect("read back");
        assert_eq!(back.allocations, None);
    }

    #[test]
    fn distinct_callstacks_do_not_alias_separators_fallbacks_or_truncation() {
        let callstacks = vec![
            Callstack {
                frames: vec!["a > b".into()],
                truncated: false,
            },
            Callstack {
                frames: vec!["a".into(), "b".into()],
                truncated: false,
            },
            Callstack::default(),
            Callstack {
                frames: vec![NO_CALLSTACK.into()],
                truncated: false,
            },
            Callstack {
                frames: vec!["a".into(), "…".into()],
                truncated: false,
            },
            Callstack {
                frames: vec!["a".into()],
                truncated: true,
            },
            Callstack {
                frames: vec![r"a \> b".into()],
                truncated: false,
            },
            Callstack {
                frames: Vec::new(),
                truncated: true,
            },
            Callstack {
                frames: vec![r"\unscoped".into()],
                truncated: false,
            },
        ];
        let a = snapshot("before", 1, Some(AllocationTable::default()));
        let b = snapshot(
            "after",
            2,
            Some(AllocationTable {
                mark: 9,
                records: (0..9)
                    .map(|i| record(u64::from(i) + 1, 1 << i, "assets", None, i))
                    .collect(),
                callstacks,
                ..AllocationTable::default()
            }),
        );
        for kind in QueryKind::ALL {
            let result = query(&a, &b, kind, GroupBy::Callstack, MAX_TOP).expect("query");
            assert_eq!(result.group_count, 9, "distinct paths remain distinct");
            assert_eq!(result.delta_bytes, 511);
            let keys: std::collections::BTreeSet<_> = result.groups.iter().map(|g| &g.key).collect();
            assert_eq!(keys.len(), 9, "query keys identify each path");
            assert!(result.groups.iter().all(|g| g.b_count == 1));
        }
    }

    #[test]
    fn real_owner_names_do_not_alias_the_fallback_group() {
        let a = snapshot("before", 1, Some(AllocationTable::default()));
        let b = snapshot(
            "after",
            2,
            Some(AllocationTable {
                mark: 3,
                records: vec![
                    record(1, 1, "assets", None, 0),
                    record(2, 2, "assets", Some(NO_OWNER), 0),
                    record(3, 4, "assets", Some(r"\unowned"), 0),
                ],
                ..AllocationTable::default()
            }),
        );
        for kind in QueryKind::ALL {
            let result = query(&a, &b, kind, GroupBy::Owner, MAX_TOP).expect("query");
            assert_eq!(result.group_count, 3);
            assert_eq!(result.delta_bytes, 7);
            let keys: std::collections::BTreeSet<_> = result.groups.iter().map(|g| &g.key).collect();
            assert_eq!(keys.len(), 3);
            assert!(result.groups.iter().all(|g| g.b_count == 1));
        }
    }

    #[test]
    fn queries_refuse_tables_missing_or_out_of_order() {
        let (a, mut b) = pair();
        let err = query(&b, &a, QueryKind::Live, GroupBy::Callstack, 5).expect_err("b after a");
        assert_eq!(err.code(), "memory_bad_order");
        // Growth is defined in either order.
        assert!(query(&b, &a, QueryKind::Growth, GroupBy::Callstack, 5).is_ok());
        if let Some(t) = b.allocations.as_mut() {
            std::sync::Arc::make_mut(t).dropped = 3;
        }
        assert!(
            query(&a, &b, QueryKind::Live, GroupBy::Callstack, 5)
                .expect("query")
                .incomplete
        );
        b.allocations = None;
        let err = query(&a, &b, QueryKind::Live, GroupBy::Callstack, 5).expect_err("no table");
        assert_eq!(err.code(), "memory_no_allocations");
    }

    #[test]
    fn a_truncated_callstack_says_so_in_its_key() {
        let stack = Callstack {
            frames: vec!["scene".to_owned(), "spawn".to_owned()],
            truncated: true,
        };
        assert_eq!(stack.key(), "scene > spawn > …");
        assert_eq!(Callstack::default().key(), NO_CALLSTACK);
    }

    /// The table of a trace interns each distinct path once and keeps allocation order.
    #[test]
    fn a_trace_becomes_a_table_with_interned_callstacks() {
        let path = memory::CallPath::default();
        let row = |seq, bytes| memory::TracedAllocation {
            seq,
            bytes,
            subsystem: memory::Subsystem::Ui,
            owner: None,
            path,
        };
        let trace = AllocationTrace {
            armed: true,
            mark: 9,
            dropped: 0,
            records: vec![row(4, 10), row(8, 20)],
        };
        let t = AllocationTable::from_trace(&trace, TraceConfig::default());
        assert_eq!(t.mark, 9);
        assert_eq!(t.callstacks.len(), 1);
        assert_eq!(t.callstacks[0].key(), NO_CALLSTACK);
        assert_eq!(t.records.iter().map(|r| r.seq).collect::<Vec<_>>(), [4, 8]);
        assert_eq!(t.records[1].subsystem, "ui");
        assert_eq!(t.bytes(), 30);
    }

    fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
        memory_allocations(world, &params)
    }

    fn reason(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    #[test]
    fn the_method_refuses_bad_parameters_with_documented_reasons() {
        let mut world = World::new();
        let cases = [
            (json!({ "action": "nope" }), "memory_bad_action"),
            (json!({}), "memory_bad_action"),
            (json!({ "action": 3 }), "memory_bad_action"),
            (json!({ "action": "trace" }), "memory_bad_trace"),
            (json!({ "action": "trace", "on": "yes" }), "memory_bad_trace"),
            (
                json!({ "action": "trace", "on": true, "capacity": 0 }),
                "memory_bad_trace",
            ),
            (
                json!({ "action": "trace", "on": true, "capacity": 2_000_000 }),
                "memory_bad_trace",
            ),
            (
                json!({ "action": "trace", "on": true, "sample_every": 0 }),
                "memory_bad_trace",
            ),
            (
                json!({ "action": "trace", "on": true, "min_bytes": -1 }),
                "memory_bad_trace",
            ),
            (json!({ "action": "query", "kind": "leaks" }), "memory_bad_kind"),
            (
                json!({ "action": "query", "group_by": "thread" }),
                "memory_bad_group",
            ),
            (json!({ "action": "query", "top": 0 }), "memory_bad_top"),
            (json!({ "action": "query", "top": "5" }), "memory_bad_top"),
            (json!({ "action": "query" }), "memory_unknown_snapshot"),
            (json!({ "action": "query", "a": "x" }), "memory_unknown_snapshot"),
            (
                json!({ "action": "query", "a": "x", "b": "y" }),
                "memory_unknown_snapshot",
            ),
        ];
        for (params, code) in cases {
            let err = call(&mut world, params.clone()).expect_err(&format!("{params} refused"));
            assert_eq!(reason(&err).as_deref(), Some(code), "{params}: {err:?}");
        }
        let status = call(&mut world, json!({ "action": "status" })).expect("status");
        for key in [
            "armed",
            "tracking",
            "capacity",
            "min_bytes",
            "sample_every",
            "records",
            "dropped",
            "mark",
        ] {
            assert!(status["trace"].get(key).is_some(), "status has {key}: {status}");
        }
    }

    /// The agent query answers over the browser's snapshots, by name or the diff sides.
    #[test]
    fn the_method_queries_the_browsers_snapshots() {
        let mut world = World::new();
        let (a, b) = pair();
        world.insert_resource(MemoryBrowser {
            snapshots: vec![a, b],
            ..MemoryBrowser::default()
        });
        let out = call(
            &mut world,
            json!({ "action": "query", "a": "a", "b": "b", "kind": "live", "group_by": "owner" }),
        )
        .expect("query");
        assert_eq!(out["query"]["groups"][0]["key"], "assets.loader");
        assert_eq!(out["query"]["groups"][0]["b_bytes"], 1500);
        assert!(out["query"]["groups"][0].get("frames").is_none());
        // Both absent: the two newest.
        let out = call(&mut world, json!({ "action": "query", "kind": "growth" })).expect("query");
        assert_eq!(
            (out["query"]["a"].as_str(), out["query"]["b"].as_str()),
            (Some("a"), Some("b"))
        );
        assert_eq!(out["query"]["groups"][0]["frames"][2], "decode");
    }

    #[test]
    fn display_label_and_truncation_preserve_raw_frames_and_owners() {
        let single_sep = Callstack {
            frames: vec!["a > b".to_owned()],
            truncated: false,
        };
        let two_frames = Callstack {
            frames: vec!["a".to_owned(), "b".to_owned()],
            truncated: false,
        };
        let literal_ellipsis = Callstack {
            frames: vec!["a".to_owned(), "…".to_owned()],
            truncated: false,
        };
        let truncated = Callstack {
            frames: vec!["a".to_owned()],
            truncated: true,
        };
        let empty_truncated = Callstack {
            frames: Vec::new(),
            truncated: true,
        };

        let make = |c: &Callstack| AllocationGroup {
            key: c.key(),
            frames: Some(c.frames.clone()),
            ..AllocationGroup::default()
        };
        assert!(!make(&single_sep).is_truncated());
        assert_eq!(make(&single_sep).key, r"a \> b");
        assert_eq!(make(&single_sep).display_label(GroupBy::Callstack), "a > b");

        assert!(!make(&two_frames).is_truncated());
        assert_eq!(make(&two_frames).key, "a > b");
        assert_eq!(make(&two_frames).display_label(GroupBy::Callstack), "a > b");

        assert!(!make(&literal_ellipsis).is_truncated());
        assert_eq!(make(&literal_ellipsis).display_label(GroupBy::Callstack), "a > …");

        assert!(make(&truncated).is_truncated());
        assert_eq!(make(&truncated).display_label(GroupBy::Callstack), "a > …");

        assert!(make(&empty_truncated).is_truncated());
        assert_eq!(
            make(&empty_truncated).display_label(GroupBy::Callstack),
            "unscoped > …"
        );

        let unowned = AllocationGroup {
            key: NO_OWNER.to_owned(),
            ..AllocationGroup::default()
        };
        let literal_unowned = AllocationGroup {
            key: format!("\\{NO_OWNER}"),
            ..AllocationGroup::default()
        };
        let literal_backslash = AllocationGroup {
            key: r"\\unowned".to_owned(),
            ..AllocationGroup::default()
        };
        assert_eq!(unowned.display_label(GroupBy::Owner), "unowned");
        assert_eq!(literal_unowned.display_label(GroupBy::Owner), "unowned");
        assert_eq!(literal_backslash.display_label(GroupBy::Owner), r"\unowned");
    }

    #[test]
    fn query_view_caches_by_snapshot_identity_and_runs_large_queries_on_worker() {
        let (a, b) = pair();
        let mut browser = MemoryBrowser {
            snapshots: vec![a.clone(), b.clone()],
            taken: 2,
            ..MemoryBrowser::default()
        };
        let mut view = AllocationQueryView::default();
        view.sync_query(&browser);
        assert_eq!((view.cache_builds, view.cache_hits, view.worker_runs), (1, 0, 0));
        let first_ptr = Arc::as_ptr(&view.cached_query().expect("cached"));

        for _ in 0..4 {
            view.sync_query(&browser);
        }
        assert_eq!((view.cache_builds, view.cache_hits), (1, 4));
        assert_eq!(
            Arc::as_ptr(&view.cached_query().expect("cached")),
            first_ptr,
            "cache hits share the same Arc<AllocationQuery>"
        );

        // Replacing snapshot B with a new Arc table invalidates the cache.
        let mut b_table = AllocationTable::clone(b.allocations.as_ref().expect("table"));
        b_table.records.push(record(26, 200, "render", None, 1));
        browser.snapshots[1].allocations = Some(Arc::new(b_table));
        view.sync_query(&browser);
        assert_eq!(view.cache_builds, 2, "new Arc table invalidates cache");

        // Large table exceeding WORKER_RECORD_THRESHOLD runs on background worker.
        let large_count = WORKER_RECORD_THRESHOLD + 512;
        let large_a = snapshot(
            "large_a",
            10,
            Some(AllocationTable {
                mark: 1,
                sample_every: 1,
                callstacks: stacks(),
                records: vec![record(1, 64, "assets", Some("assets.loader"), 0)],
                ..AllocationTable::default()
            }),
        );
        let large_b = snapshot(
            "large_b",
            11,
            Some(AllocationTable {
                mark: (large_count as u64) + 10,
                sample_every: 1,
                callstacks: stacks(),
                records: (0..large_count)
                    .map(|i| {
                        record(
                            (i as u64) + 2,
                            32,
                            "assets",
                            Some("assets.loader"),
                            (i % 3) as u32,
                        )
                    })
                    .collect(),
                ..AllocationTable::default()
            }),
        );
        let expected = query(
            &large_a,
            &large_b,
            QueryKind::Live,
            GroupBy::Callstack,
            DEFAULT_TOP,
        )
        .expect("sync query");
        let large_browser = MemoryBrowser {
            snapshots: vec![large_a, large_b],
            taken: 11,
            ..MemoryBrowser::default()
        };
        view.sync_query(&large_browser);
        assert_eq!(view.worker_runs, 1, "large query dispatches to worker");
        while view.is_running() {
            let _ = view.poll_worker();
            std::thread::yield_now();
        }
        let got = view.cached_query().expect("worker produced result");
        assert_eq!(*got, expected, "worker result matches synchronous query");
    }

    #[test]
    fn view_action_validates_params_and_drives_selection_and_expansion_without_undo() {
        let mut world = World::new();
        world.insert_resource(crate::command::UndoStack::default());
        let (a, b) = pair();
        world.insert_resource(MemoryBrowser {
            snapshots: vec![a, b],
            taken: 2,
            ..MemoryBrowser::default()
        });
        for (params, code) in [
            (json!({ "action": "view", "open": "yes" }), "memory_bad_view"),
            (json!({ "action": "view", "select": 42 }), "memory_bad_view"),
            (json!({ "action": "view", "expand": true }), "memory_bad_view"),
            (json!({ "action": "view", "collapse": 0 }), "memory_bad_view"),
            (json!({ "action": "view", "expand_all": "no" }), "memory_bad_view"),
            (
                json!({ "action": "view", "a": "missing" }),
                "memory_unknown_snapshot",
            ),
            (json!({ "action": "view", "kind": "bad" }), "memory_bad_kind"),
            (json!({ "action": "view", "group_by": "bad" }), "memory_bad_group"),
            (json!({ "action": "view", "top": 0 }), "memory_bad_top"),
        ] {
            let err = call(&mut world, params.clone()).expect_err("invalid view params refused");
            assert_eq!(reason(&err).as_deref(), Some(code), "{params}: {err:?}");
        }

        let key = "assets > assets.loader > decode";
        let out = call(
            &mut world,
            json!({
                "action": "view",
                "open": true,
                "kind": "live",
                "group_by": "callstack",
                "select": key,
                "expand": key
            }),
        )
        .expect("view action");
        assert_eq!(out["view"]["active"], true);
        assert_eq!(out["view"]["selected"], key);
        assert_eq!(out["view"]["expanded"], json!([key]));
        assert_eq!(out["view"]["query"]["group_count"], 2);
        assert_eq!(world.resource::<MemoryBrowser>().view, MemoryView::Allocations);

        let collapsed = call(&mut world, json!({ "action": "view", "collapse": "" })).expect("collapse all");
        assert_eq!(collapsed["view"]["expanded"], json!([]));
        assert_eq!(
            world.resource::<crate::command::UndoStack>().revision(),
            0,
            "query view actions never touch the undo stack"
        );
    }

    #[test]
    fn allocations_ui_keyboard_virtualization_a11y_and_ui_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};

        for scale in [1.0, 1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = World::new();
            world.insert_resource(crate::command::UndoStack::default());
            let (a, b) = pair();
            world.insert_resource(MemoryBrowser {
                snapshots: vec![a, b],
                taken: 2,
                view: MemoryView::Allocations,
                ..MemoryBrowser::default()
            });
            let size = [900.0, 760.0];
            let draw = |ui: &mut egui::Ui, world: &mut World| {
                egui::CentralPanel::default()
                    .show(ui, |ui| crate::memory_browser::memory_tab(ui, world, None));
            };
            let update = frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
            assert_eq!(
                crate::a11y_audit::unnamed_widgets(&update),
                Vec::<String>::new(),
                "no unnamed widgets at scale {scale}"
            );

            // Switch to Growth via keyboard.
            tab_to(&ctx, size, "Growth", false, 30, |ui| draw(ui, &mut world));
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                |ui| draw(ui, &mut world),
            );
            frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
            assert_eq!(
                world.resource::<AllocationQueryView>().kind,
                QueryKind::Growth,
                "keyboard Enter activates Growth at scale {scale}"
            );
            assert_eq!(
                world.resource::<crate::command::UndoStack>().revision(),
                0,
                "view interactions stay off undo stack at scale {scale}"
            );
        }

        // Virtualization check: 300 distinct callstack groups expanded -> >900 rows, only visible laid out.
        let ctx = egui::Context::default();
        let mut world = World::new();
        let callstacks: Vec<Callstack> = (0..300)
            .map(|i| Callstack {
                frames: vec![format!("sub_{i}"), format!("frame_{i}")],
                truncated: false,
            })
            .collect();
        let records: Vec<AllocationRecord> = (0..300)
            .map(|i| record((i as u64) + 10, 128 + (i as u64), "assets", None, i as u32))
            .collect();
        let a = snapshot(
            "v_a",
            1,
            Some(AllocationTable {
                mark: 1,
                sample_every: 1,
                callstacks: callstacks.clone(),
                records: Vec::new(),
                ..AllocationTable::default()
            }),
        );
        let b = snapshot(
            "v_b",
            2,
            Some(AllocationTable {
                mark: 1000,
                sample_every: 1,
                callstacks,
                records,
                ..AllocationTable::default()
            }),
        );
        let mut view = AllocationQueryView {
            top: 300,
            ..AllocationQueryView::default()
        };
        let browser = MemoryBrowser {
            snapshots: vec![a, b],
            taken: 2,
            view: MemoryView::Allocations,
            ..MemoryBrowser::default()
        };
        view.sync_query(&browser);
        view.expand_all();
        world.insert_resource(browser);
        world.insert_resource(view);
        frame(&ctx, [900.0, 600.0], vec![], |ui| {
            egui::CentralPanel::default()
                .show(ui, |ui| crate::memory_browser::memory_tab(ui, &mut world, None));
        });
        let view = world.resource::<AllocationQueryView>();
        assert_eq!(view.keys.total, 900, "300 groups + 600 raw frame rows");
        assert!(
            view.keys.drawn > 0 && view.keys.drawn < view.keys.total,
            "result list is virtualized: drawn={} total={}",
            view.keys.drawn,
            view.keys.total
        );
    }
}
