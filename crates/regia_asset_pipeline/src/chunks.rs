// SPDX-License-Identifier: MPL-2.0
//! Chunk rules, assignment and chunk paks (`docs/specs/40-content-chunks-dlc-asset-packs.md`
//! § 2.2-2.4).
//!
//! [`ChunkRules`] come from `Regia.toml` (`[cook.chunks.*]`, `[cook.chunk_options]`, and the old
//! `chunks = { base = ["**"] }` shorthand). [`assign`] maps every registry asset to a chunk with a
//! [`Reason`]; it is a pure function of the registry, the rules and the startup ids (ordered maps,
//! ids sorted, ties by smaller id). [`check_references`] lists references a chunk may not make.
//! [`write_chunks`] writes one deterministic pak per chunk, `content-manifest.ron` and
//! `chunk-map.bin`, keeping a chunk's pak untouched when its inputs did not change. [`write_dlc`]
//! cooks one chunk against a frozen base.
//!
//! With `[cook.chunk_options] content = "closure"` ([`ContentMode::Closure`], ADR-8092) the cook
//! ships only the dependency closure of the declared entry points (each rule's `entry` list and the
//! startup ids); `include` and `tags` then only place shipped assets, and everything else is in
//! [`Assignment::unshipped`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use regia_asset::content::{
    BASE_CHUNK, CONTENT_MANIFEST_FORMAT_VERSION, ChunkEntry, ChunkMap, ChunkWhy, ContentManifest, Delivery,
    RESUME_BLOCK, WhyReason, WhyRecord, block_hashes, hash_file, mount_order, pack_name, validate_chunk_name,
};
use regia_asset::opaque_blob::COOK_CHUNK_TAG;
use regia_asset::registry::{AssetRegistry, TagFilter, path_glob_match, source_path};
use regia_asset::{AssetId, AssetManifest};
use regia_core::id::TypePathHash;
use serde::{Deserialize, Serialize};

use crate::closure_roots::{
    RootDecl, RootError, RootEvidence, RootInputs, RootKind, raw_universe, resolve_roots,
};
use crate::pak_writer::{
    PakWriteError, PakWriteOptions, encode_pak_with, pak_redirects, push_redirects_entry, read_cooked_from,
    read_with_redirects, write_pak_registry_sibling, write_pak_with,
};

/// Highest rule priority.
pub const MAX_PRIORITY: u32 = 1000;
/// Default number of Android asset packs before the cook errors (`[content] android_pack_limit`).
pub const DEFAULT_ANDROID_PACK_LIMIT: usize = 50;
/// Number of Android asset packs above which the cook warns.
pub const ANDROID_PACK_WARN: usize = 40;
/// Default largest fast-follow or on-demand pack in bytes (`[content] android_pack_max_size`). A
/// placeholder like [`DEFAULT_ANDROID_PACK_LIMIT`] (ADR-1585 b, ADR-7236): verify it against the
/// store's current published limits.
pub const DEFAULT_ANDROID_PACK_MAX_BYTES: u64 = 512 << 20;
/// Default largest sum of every chunk the store delivers (install, fast-follow and on-demand) in
/// bytes (`[content] android_total_max_size`). A placeholder (ADR-7236).
pub const DEFAULT_ANDROID_TOTAL_MAX_BYTES: u64 = 4 << 30;
/// Authored registry tag (`config/asset_tags.ron`) marking an asset's references optional: its
/// value is a comma-separated list of path globs (under `assets/`, as in chunk rules); a dependency
/// whose path matches one is an optional reference, and a `base` reference through it is a warning
/// instead of `chunk_base_reference` error (spec 40 § 2.2, ADR-7236). A `field:<ident>(.<ident>)*`
/// token marks the path-less dependencies that [`REFERENCE_FIELDS_TAG`] places under that field
/// (ADR-14194).
pub const OPTIONAL_REFERENCE_TAG: &str = "optional_references";
/// Authored registry tag naming the field that holds each path-less dependency of an asset: its
/// value is a comma-separated list of `<field.path>=<asset id>` entries. Cooked dependency lists
/// carry no field names (ADR-7236), so a `field:` token in [`OPTIONAL_REFERENCE_TAG`] matches
/// against this tag (ADR-14194).
pub const REFERENCE_FIELDS_TAG: &str = "reference_fields";
/// File next to the paks recording each chunk's input hash (incremental chunk writes).
pub const CHUNK_INPUTS_FILE: &str = ".chunk-inputs.ron";
/// Suffix of a DLC's single-chunk manifest entry file (`<chunk>.chunk.ron`).
pub const CHUNK_ENTRY_SUFFIX: &str = regia_asset::content::CHUNK_ENTRY_SUFFIX;

/// Where a dependency claimed with equal priority by several chunks goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SharedPolicy {
    /// Into `base`.
    #[default]
    Base,
    /// Copied into every claiming chunk.
    Duplicate,
}

/// What the cook ships (`[cook.chunk_options] content`, ADR-8092).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentMode {
    /// `"all"`: every registry asset ships; an asset no rule or walk claims is in `base`.
    #[default]
    All,
    /// `"closure"`: only the dependency closure of the entry points (every rule's `entry` and the
    /// startup ids) ships. `include` and `tags` place shipped assets; an asset reached from no
    /// entry point is in no chunk ([`Assignment::unshipped`]).
    Closure,
}

impl ContentMode {
    /// The `Regia.toml` spelling: `all` or `closure`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Closure => "closure",
        }
    }

    /// Parses the `Regia.toml` spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "all" => Some(Self::All),
            "closure" => Some(Self::Closure),
            _ => None,
        }
    }
}

/// One `[cook.chunks.<name>]` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRule {
    /// Chunk name.
    pub name: String,
    /// Path globs under `assets/` (`*`, `?`, `**`).
    pub include: Vec<String>,
    /// Entry points: path globs under `assets/` that select assets as `include` does and are the
    /// roots of the shipped closure in [`ContentMode::Closure`]. Each must match at least one asset
    /// (`chunk_entry_missing`).
    pub entry: Vec<String>,
    /// Asset tags (`key` or `key=value`) that also select assets.
    pub tags: Vec<String>,
    /// 1..=1000, default 1.
    pub priority: u32,
    /// Delivery, default `install`.
    pub delivery: Delivery,
    /// Other chunks this chunk may reference (`base` implicit).
    pub requires: Vec<String>,
    /// Take dependencies along (default true).
    pub follow: bool,
    /// May replace ids of earlier chunks (patches).
    pub overrides: bool,
    /// Members and their dependencies never leave `base` (meaningful on `base`).
    pub pin: bool,
    /// lz4-compress this chunk's pak when the cook compresses (default true). `false` stores every
    /// entry raw, so the runtime reads it as a view of the mapping (ADR-7971).
    pub compress: bool,
}

impl ChunkRule {
    /// A rule with every key at its default.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            include: Vec::new(),
            entry: Vec::new(),
            tags: Vec::new(),
            priority: 1,
            delivery: Delivery::Install,
            requires: Vec::new(),
            follow: true,
            overrides: false,
            pin: false,
            compress: true,
        }
    }
}

/// The chunk rules of a project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkRules {
    /// Rules by chunk name.
    pub rules: BTreeMap<String, ChunkRule>,
    /// `[cook.chunk_options] shared`.
    pub shared: SharedPolicy,
    /// `[cook.chunk_options] content`: every asset, or the closure of the entry points.
    pub content: ContentMode,
    /// `[content] android_pack_limit`.
    pub android_pack_limit: usize,
    /// `[content] android_pack_max_size` in bytes (0 = [`DEFAULT_ANDROID_PACK_MAX_BYTES`]).
    pub android_pack_max_bytes: u64,
    /// `[content] android_total_max_size` in bytes (0 = [`DEFAULT_ANDROID_TOTAL_MAX_BYTES`]).
    pub android_total_max_bytes: u64,
    /// `[content] base_url`: the static host of `external` chunks (`content-host.ron`).
    pub base_url: Option<String>,
    /// Unknown keys and other non-fatal notes from parsing.
    pub warnings: Vec<String>,
}

/// Why an asset is in its chunk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    /// Selected by the chunk's rule: `rule_index` counts its `include` globs, then its `tags`, then
    /// its `entry` globs.
    Rule {
        /// Chunk.
        chunk: String,
        /// Selector index.
        rule_index: usize,
    },
    /// Reached from a direct asset; `via` is the first referrer on the shortest path.
    Follows {
        /// The referrer.
        via: AssetId,
    },
    /// Claimed with equal priority by several chunks.
    Shared,
    /// Reachable from a pinned chunk or the startup level.
    Pinned,
    /// Selected by no rule.
    Default,
}

impl Reason {
    /// `rule`, `follows`, `shared`, `pinned`, `default`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Rule { .. } => "rule",
            Self::Follows { .. } => "follows",
            Self::Shared => "shared",
            Self::Pinned => "pinned",
            Self::Default => "default",
        }
    }
}

/// The result of [`assign`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Assignment {
    /// Each asset's chunk (with `shared = "duplicate"`, the first claiming chunk by name).
    pub chunk_of: BTreeMap<AssetId, String>,
    /// Why each asset is where it is.
    pub reason: BTreeMap<AssetId, Reason>,
    /// Assets copied into several chunks (`shared = "duplicate"`): every chunk holding a copy.
    pub duplicates: BTreeMap<AssetId, Vec<String>>,
    /// Registry assets that ship in no chunk: with [`ContentMode::Closure`], the ones no entry point
    /// reaches (empty in [`ContentMode::All`]).
    pub unshipped: BTreeSet<AssetId>,
}

impl Assignment {
    /// Every chunk name, `base` first, then by name.
    #[must_use]
    pub fn chunk_names(&self) -> Vec<String> {
        let mut names: BTreeSet<String> = self.chunk_of.values().cloned().collect();
        names.extend(self.duplicates.values().flatten().cloned());
        names.remove(BASE_CHUNK);
        std::iter::once(BASE_CHUNK.to_owned()).chain(names).collect()
    }

    /// Ids stored in the pak of `chunk` (duplicates included), sorted.
    #[must_use]
    pub fn members(&self, chunk: &str) -> Vec<AssetId> {
        let mut ids: BTreeSet<AssetId> = self
            .chunk_of
            .iter()
            .filter(|(_, c)| c.as_str() == chunk)
            .map(|(id, _)| *id)
            .collect();
        ids.extend(
            self.duplicates
                .iter()
                .filter(|(_, cs)| cs.iter().any(|c| c == chunk))
                .map(|(id, _)| *id),
        );
        ids.into_iter().collect()
    }

    /// Whether `chunk` holds `id` (as its home or a duplicate).
    #[must_use]
    pub fn holds(&self, chunk: &str, id: AssetId) -> bool {
        self.chunk_of.get(&id).is_some_and(|c| c == chunk)
            || self
                .duplicates
                .get(&id)
                .is_some_and(|cs| cs.iter().any(|c| c == chunk))
    }

    /// The referrer chain from `id` back to a direct asset (`id` first), following `Follows`.
    #[must_use]
    pub fn via_chain(&self, id: AssetId) -> Vec<AssetId> {
        let mut chain = vec![id];
        let mut seen = BTreeSet::from([id]);
        let mut at = id;
        while let Some(Reason::Follows { via }) = self.reason.get(&at) {
            if !seen.insert(*via) {
                break;
            }
            chain.push(*via);
            at = *via;
        }
        chain
    }
}

/// The runtime reason table (`chunk-why.bin`, ADR-1876) of an assignment: every assigned asset
/// with its registry path, chunk, reason and duplicate chunks, plus each rule's selectors in
/// `rule_index` order (its `include` globs, then `tag:<tag>`, then `entry:<glob>`). Unshipped
/// assets have no record. Deterministic: records sorted by id, chunks by name.
#[must_use]
pub fn why_table(registry: &AssetRegistry, a: &Assignment, rules: &ChunkRules) -> ChunkWhy {
    let chunks: Vec<String> = a
        .chunk_of
        .values()
        .chain(a.duplicates.values().flatten())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let index = |name: &str| {
        chunks
            .binary_search_by(|c| c.as_str().cmp(name))
            .ok()
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(0)
    };
    // A rule that placed assets through a declared chunk lists that selector last, so every
    // record's `rule_index` names a selector.
    let declared: BTreeSet<&str> = a
        .reason
        .values()
        .filter_map(|r| match r {
            Reason::Rule { chunk, rule_index } => rules
                .rules
                .get(chunk)
                .filter(|rule| declared_selector_index(rule) == *rule_index)
                .map(|_| chunk.as_str()),
            _ => None,
        })
        .collect();
    let selectors = rules
        .rules
        .iter()
        .map(|(name, rule)| {
            let list = rule
                .include
                .iter()
                .cloned()
                .chain(rule.tags.iter().map(|t| format!("tag:{t}")))
                .chain(rule.entry.iter().map(|g| format!("entry:{g}")))
                .chain(
                    declared
                        .contains(name.as_str())
                        .then(|| format!("tag:{COOK_CHUNK_TAG}={name}")),
                )
                .collect();
            (name.clone(), list)
        })
        .collect();
    let records = a
        .chunk_of
        .iter()
        .map(|(id, chunk)| WhyRecord {
            id: *id,
            path: registry
                .by_id(*id)
                .map_or_else(|| id.to_string(), |e| e.path.clone()),
            chunk: index(chunk.as_str()),
            reason: match a.reason.get(id) {
                Some(Reason::Rule { rule_index, .. }) => {
                    WhyReason::Rule(u32::try_from(*rule_index).unwrap_or(u32::MAX))
                }
                Some(Reason::Follows { via }) => WhyReason::Follows(*via),
                Some(Reason::Shared) => WhyReason::Shared,
                Some(Reason::Pinned) => WhyReason::Pinned,
                Some(Reason::Default) | None => WhyReason::Default,
            },
            duplicated_in: a
                .duplicates
                .get(id)
                .map(|cs| cs.iter().map(|c| index(c.as_str())).collect())
                .unwrap_or_default(),
        })
        .collect();
    ChunkWhy {
        chunks,
        selectors,
        records,
    }
}

/// One chunk's sizes and shape for `regia assets chunks` and the editor's Content Chunks panel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ChunkSummary {
    /// Chunk name.
    pub name: String,
    /// Delivery (`base` is always `install`).
    pub delivery: Delivery,
    /// Assets stored in the chunk's pak (duplicates included).
    pub assets: usize,
    /// Pak file bytes (0 before the chunk paks are written).
    pub disk_bytes: u64,
    /// Decompressed cooked bytes of the members ([`cooked_bytes`] of each, duplicates included),
    /// saturated at `u64::MAX`: a chunk at `u64::MAX` overflowed, and the budget reports
    /// `content_size_overflow` for it (ADR-8699).
    pub memory_bytes: u64,
    /// Chunks it may reference besides `base`.
    pub requires: Vec<String>,
    /// Mount position.
    pub mount_order: u32,
    /// Memory bytes by asset type (the type path's last segment), saturated at `u64::MAX`.
    pub by_type: BTreeMap<String, u64>,
}

/// The cooked bytes of one asset, as the chunk packer writes them: the length of its cooked file
/// in `cache_dir` (the bytes [`write_chunks`] stores), or the registry's recorded size when that
/// file is not there (no cook in this cache yet). A registry size that disagrees with the file
/// never wins (ADR-8699). The chunk summaries, the budget's size map and the editor's size map all
/// read sizes through this one function.
#[must_use]
pub fn cooked_bytes(entry: &regia_asset::registry::RegistryEntry, cache_dir: &Path) -> u64 {
    std::fs::metadata(cache_dir.join(regia_asset::cooked_file_name(entry.id)))
        .ok()
        .filter(std::fs::Metadata::is_file)
        .map_or(entry.size, |m| m.len())
}

/// Summaries of every chunk of `a`, in mount order (ties by name). Memory sizes are each member's
/// [`cooked_bytes`] (its cooked file in `cache_dir`, else the registry size), summed with
/// saturation; disk sizes come from the paks in `pak_dir`.
///
/// # Errors
/// A requirement cycle among the rules.
pub fn summarize_chunks(
    registry: &AssetRegistry,
    a: &Assignment,
    rules: &ChunkRules,
    cache_dir: &Path,
    pak_dir: &Path,
) -> Result<Vec<ChunkSummary>, ChunkError> {
    let order = rules.mount_order()?;
    let mut names = a.chunk_names();
    names.sort_by_key(|n| (order.get(n).copied().unwrap_or(u32::MAX), n.clone()));
    Ok(names
        .into_iter()
        .map(|name| {
            let members = a.members(&name);
            let rule = rules.rule(&name);
            let mut by_type: BTreeMap<String, u64> = BTreeMap::new();
            let mut memory = 0u64;
            for id in &members {
                if let Some(e) = registry.by_id(*id) {
                    let size = cooked_bytes(e, cache_dir);
                    // Saturating: a sum past 2^64 must reach the budget as an overflow, never panic
                    // a debug build or wrap to a small value in release (ADR-8699).
                    memory = memory.saturating_add(size);
                    let ty = e.type_path.rsplit("::").next().unwrap_or(&e.type_path).to_owned();
                    let by = by_type.entry(ty).or_default();
                    *by = by.saturating_add(size);
                }
            }
            ChunkSummary {
                disk_bytes: std::fs::metadata(pak_dir.join(format!("{name}.fpak"))).map_or(0, |m| m.len()),
                delivery: if name == BASE_CHUNK {
                    Delivery::Install
                } else {
                    rule.delivery
                },
                assets: members.len(),
                memory_bytes: memory,
                requires: rule.requires.clone(),
                mount_order: order.get(&name).copied().unwrap_or(0),
                by_type,
                name,
            }
        })
        .collect())
}

/// Severity of a [`ChunkProblem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The cook continues.
    Warning,
    /// The cook fails.
    Error,
}

/// A reference a chunk may not make, or a rule problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkProblem {
    /// Agent reason code (`chunk_base_reference`, `chunk_unlisted_reference`, `chunk_cycle`,
    /// `chunk_not_found`, `content_dependency_missing`).
    pub reason: &'static str,
    /// Error or warning.
    pub severity: Severity,
    /// The referring chunk.
    pub chunk: String,
    /// The referring asset (nil for rule problems).
    pub asset: AssetId,
    /// The referenced asset (nil for rule problems).
    pub target: AssetId,
    /// Human-readable text.
    pub message: String,
    /// Dependency-integrity detail (`unknown_registry_id`, `excluded_required_target`, or
    /// `missing_cooked_file`); `None` for chunk placement problems.
    pub detail: Option<&'static str>,
    /// Root-to-target registry paths (an unknown target is its ID); empty for placement problems.
    pub root_path: Vec<String>,
}

/// Completeness diagnostics from a bounded dependency walk, independent of advisory validation.
#[derive(Clone, Debug, Default)]
pub struct DependencyIntegrity {
    /// Missing required targets or cooked files, in deterministic traversal order.
    pub problems: Vec<ChunkProblem>,
    /// Number of registry assets expanded. Each shipped asset is expanded at most once.
    pub visited_assets: usize,
    /// Number of dependency edges inspected, including optional edges and cycle back edges.
    pub examined_edges: usize,
    /// Peak number of queued assets (each asset is enqueued once).
    pub peak_queue: usize,
    /// Number of predecessor records retained by the walk.
    pub tracked_assets: usize,
}

/// Checks the required edges of `shipped`, starting at `roots`, then covering any remaining
/// shipped components. Optional edges may leave `shipped` only when the existing registry tag
/// contract identifies the target. A path glob, including `*`, does not hide an id that is absent
/// from the registry. A `field:` token does: when [`optional_references`] recorded the edge
/// because `reference_fields` names that id under a matching field, a missing id is not
/// `unknown_registry_id`. An unknown root is still `unknown_registry_id`.
/// `available`, when supplied, contains IDs with a cooked file that the package can write.
///
/// This does not change assignment or the permissive graph walk. The queue and predecessor map
/// hold at most one entry per supplied root or shipped asset; cycles are legal. Diagnostic paths
/// are reconstructed only for failures. Callers must reject nonempty `problems` before publishing
/// content.
#[must_use]
pub fn check_dependency_integrity(
    registry: &AssetRegistry,
    roots: &[AssetId],
    shipped: &BTreeSet<AssetId>,
    optional: &BTreeSet<(AssetId, AssetId)>,
    available: Option<&BTreeSet<AssetId>>,
) -> DependencyIntegrity {
    let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_dependency_integrity").entered();
    let index: Index<'_> = registry.entries().map(|e| (e.id, e)).collect();
    let mut report = DependencyIntegrity::default();
    let mut parents = std::collections::HashMap::<AssetId, Option<AssetId>>::new();
    let mut queue = std::collections::VecDeque::new();
    let path = |id: AssetId| index.get(&id).map_or_else(|| id.to_string(), |e| e.path.clone());
    // Seed one component at a time: a dependency that is also selected by a rule retains the
    // path from the entry point instead of becoming a second, shorter diagnostic root.
    for root in roots.iter().chain(shipped) {
        let std::collections::hash_map::Entry::Vacant(slot) = parents.entry(*root) else {
            continue;
        };
        slot.insert(None);
        queue.push_back(*root);
        report.peak_queue = report.peak_queue.max(queue.len());
        while let Some(id) = queue.pop_front() {
            let mut problem = |target: AssetId, detail: &'static str| {
                let mut chain = vec![id];
                let mut at = id;
                while let Some(Some(parent)) = parents.get(&at) {
                    chain.push(*parent);
                    at = *parent;
                }
                chain.reverse();
                if target != id {
                    chain.push(target);
                }
                let root_path: Vec<String> = chain.into_iter().map(&path).collect();
                report.problems.push(ChunkProblem {
                    reason: "content_dependency_missing",
                    severity: Severity::Error,
                    chunk: String::new(),
                    asset: id,
                    target,
                    message: format!(
                        "{detail}: {}{}",
                        root_path.join(" -> "),
                        if detail == "missing_cooked_file" {
                            format!(" (chunk_asset_unwritten: {target})")
                        } else {
                            String::new()
                        }
                    ),
                    detail: Some(detail),
                    root_path,
                });
            };
            let Some(entry) = index.get(&id) else {
                problem(id, "unknown_registry_id");
                continue;
            };
            if !shipped.contains(&id) {
                problem(id, "excluded_required_target");
                continue;
            }
            if available.is_some_and(|set| !set.contains(&id)) {
                problem(id, "missing_cooked_file");
            }
            report.visited_assets += 1;
            for dep in &entry.dependencies {
                report.examined_edges += 1;
                if !index.contains_key(dep) && !optional.contains(&(id, *dep)) {
                    problem(*dep, "unknown_registry_id");
                } else if index.contains_key(dep) && !shipped.contains(dep) && !optional.contains(&(id, *dep))
                {
                    problem(
                        *dep,
                        if available.is_some_and(|set| !set.contains(dep)) {
                            "missing_cooked_file"
                        } else {
                            "excluded_required_target"
                        },
                    );
                }
            }
            for dep in &entry.dependencies {
                if shipped.contains(dep)
                    && index.contains_key(dep)
                    && let std::collections::hash_map::Entry::Vacant(slot) = parents.entry(*dep)
                {
                    slot.insert(Some(id));
                    queue.push_back(*dep);
                    report.peak_queue = report.peak_queue.max(queue.len());
                }
            }
        }
    }
    report.tracked_assets = parents.len();
    report
}

/// Completeness of a chunk assignment, retaining entry-point paths in closure mode and covering
/// every selected component in all-content mode. `available` has the same meaning as in
/// [`check_dependency_integrity`]. This is separate from permissive [`assign`].
#[must_use]
pub fn check_assignment_integrity(
    registry: &AssetRegistry,
    a: &Assignment,
    rules: &ChunkRules,
    optional: &BTreeSet<(AssetId, AssetId)>,
    available: Option<&BTreeSet<AssetId>>,
) -> DependencyIntegrity {
    let selectors: Vec<Selector<'_>> = rules.rules.values().map(Selector::new).collect();
    let mut roots = entry_points(registry, &selectors, None).unwrap_or_default();
    let shipped: BTreeSet<AssetId> = a.chunk_of.keys().copied().collect();
    let incoming: BTreeSet<AssetId> = registry
        .entries()
        .filter(|e| shipped.contains(&e.id))
        .flat_map(|e| e.dependencies.iter().copied())
        .collect();
    roots.extend(shipped.difference(&incoming));
    let mut report = check_dependency_integrity(
        registry,
        &roots.into_iter().collect::<Vec<_>>(),
        &shipped,
        optional,
        available,
    );
    for p in &mut report.problems {
        p.chunk = a.chunk_of.get(&p.asset).cloned().unwrap_or_default();
    }
    report
}

/// Errors of chunk rules, assignment and chunk writing.
#[derive(Debug, thiserror::Error)]
pub enum ChunkError {
    /// Two rules of equal priority select one asset.
    #[error("chunk rules {first:?} and {second:?} (priority {priority}) both select {asset}")]
    RuleConflict {
        /// The asset path.
        asset: String,
        /// First chunk.
        first: String,
        /// Second chunk.
        second: String,
        /// Their priority.
        priority: u32,
    },
    /// A rule or option is invalid.
    #[error("chunk rules: {0}")]
    BadRule(String),
    /// A requires cycle.
    #[error("chunk requirement cycle among {0:?}")]
    Cycle(Vec<String>),
    /// An `entry` glob of a rule matches no registry asset.
    #[error("chunk {chunk:?} entry {entry:?} matches no asset (a misspelled entry would ship nothing)")]
    EntryMissing {
        /// Chunk.
        chunk: String,
        /// The entry glob.
        entry: String,
    },
    /// `content = "closure"` without any entry point (no rule `entry`, no startup level).
    #[error(
        "[cook.chunk_options] content = \"closure\" ships the closure of the entry points, but no rule has an \
         entry and there is no startup level"
    )]
    NoEntry,
    /// An asset declares a chunk (the `cook_chunk` tag a `.blob.ron` `chunk` sets) that has no
    /// `[cook.chunks.<name>]` rule.
    #[error(
        "{asset} declares chunk {chunk:?}, which has no [cook.chunks.{chunk}] rule (chunk_declared_missing)"
    )]
    DeclaredChunkMissing {
        /// The asset path.
        asset: String,
        /// The declared chunk.
        chunk: String,
    },
    /// A requirement names no chunk.
    #[error("chunk {chunk:?} requires unknown chunk {missing:?}")]
    NotFound {
        /// Chunk.
        chunk: String,
        /// The unknown name.
        missing: String,
    },
    /// A DLC asset id exists in the base and the DLC does not set `overrides`.
    #[error(
        "DLC chunk {chunk:?}: asset {asset} already exists in the base build (set overrides = true for a patch)"
    )]
    DlcIdCollision {
        /// Chunk.
        chunk: String,
        /// The colliding asset path.
        asset: String,
    },
    /// Two chunk names map to one Android pack name.
    #[error("chunks {0:?} and {1:?} map to the same Android asset pack name")]
    PackNameCollision(String, String),
    /// Too many Android asset packs.
    #[error("{count} Android asset packs exceed the limit {limit}: {chunks:?}")]
    PackLimit {
        /// Packs.
        count: usize,
        /// Limit.
        limit: usize,
        /// Offending chunks.
        chunks: Vec<String>,
    },
    /// Android store chunks over a size cap (`pack_limit`).
    #[error("Android {scope} size {bytes} bytes exceeds the limit {limit} bytes: {chunks:?}")]
    PackSize {
        /// `pack` (one fast-follow or on-demand pack) or `total` (every chunk the store delivers).
        scope: &'static str,
        /// The offending size in bytes.
        bytes: u64,
        /// The cap in bytes.
        limit: u64,
        /// Offending chunks (the pack, or every chunk counted in the total), sorted.
        chunks: Vec<String>,
    },
    /// Reference problems with severity error.
    #[error("{} chunk reference error(s); first: {}", .0.len(), .0.first().map_or("", |p| p.message.as_str()))]
    References(Vec<ChunkProblem>),
    /// Pak writing failed.
    #[error(transparent)]
    Pak(#[from] PakWriteError),
    /// Manifest or chunk-map writing failed.
    #[error("content: {0}")]
    Content(String),
    /// IO error.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl ChunkError {
    /// The agent `data.reason` code.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::RuleConflict { .. } => "chunk_rule_conflict",
            Self::BadRule(_) => "bad_params",
            Self::Cycle(_) => "chunk_cycle",
            Self::EntryMissing { .. } => "chunk_entry_missing",
            Self::DeclaredChunkMissing { .. } => "chunk_declared_missing",
            Self::NoEntry => "chunk_no_entry",
            Self::NotFound { .. } => "chunk_not_found",
            Self::DlcIdCollision { .. } => "dlc_id_collision",
            Self::PackNameCollision(..) => "pack_name_collision",
            Self::PackLimit { .. } | Self::PackSize { .. } => "pack_limit",
            Self::References(problems) => problems.first().map_or("chunk_base_reference", |p| p.reason),
            Self::Pak(_) | Self::Content(_) | Self::Io(_) => "io",
        }
    }
}

impl ChunkRules {
    /// Rules from a whole `Regia.toml` text: `[cook] chunks`, `[cook.chunk_options]`, `[content]`.
    /// A manifest without chunk keys gives empty rules (everything in `base`).
    ///
    /// # Errors
    /// The TOML does not parse, or a rule is invalid ([`ChunkError::BadRule`]).
    pub fn from_manifest_toml(text: &str) -> Result<Self, ChunkError> {
        let value: toml::Table = text
            .parse()
            .map_err(|e| ChunkError::BadRule(format!("Regia.toml: {e}")))?;
        Self::from_table(&value)
    }

    /// Rules from the parsed `Regia.toml` root table.
    ///
    /// # Errors
    /// A rule is invalid.
    pub fn from_table(root: &toml::Table) -> Result<Self, ChunkError> {
        let mut rules = Self {
            android_pack_limit: DEFAULT_ANDROID_PACK_LIMIT,
            ..Self::default()
        };
        let cook = root.get("cook").and_then(toml::Value::as_table);
        if let Some(chunks) = cook.and_then(|c| c.get("chunks")) {
            let Some(chunks) = chunks.as_table() else {
                return Err(ChunkError::BadRule("[cook] chunks must be a table".into()));
            };
            for (name, value) in chunks {
                validate_chunk_name(name)
                    .map_err(|why| ChunkError::BadRule(format!("chunk name {name:?} {why}")))?;
                let rule = match value {
                    toml::Value::Array(globs) => {
                        let mut rule = ChunkRule::new(name);
                        rule.include = strings(globs, name, "include")?;
                        rule
                    }
                    toml::Value::Table(table) => parse_rule(name, table, &mut rules.warnings)?,
                    _ => {
                        return Err(ChunkError::BadRule(format!(
                            "[cook.chunks.{name}] must be a table or an array of globs"
                        )));
                    }
                };
                rules.rules.insert(name.clone(), rule);
            }
        }
        if let Some(options) = cook
            .and_then(|c| c.get("chunk_options"))
            .and_then(toml::Value::as_table)
        {
            for (key, value) in options {
                match (key.as_str(), value.as_str()) {
                    ("shared", Some("base")) => rules.shared = SharedPolicy::Base,
                    ("shared", Some("duplicate")) => rules.shared = SharedPolicy::Duplicate,
                    ("shared", _) => {
                        return Err(ChunkError::BadRule(
                            "[cook.chunk_options] shared must be \"base\" or \"duplicate\"".into(),
                        ));
                    }
                    ("content", text) => {
                        rules.content = text.and_then(ContentMode::parse).ok_or_else(|| {
                            ChunkError::BadRule(
                                "[cook.chunk_options] content must be \"all\" or \"closure\"".into(),
                            )
                        })?;
                    }
                    _ => rules
                        .warnings
                        .push(format!("unknown key [cook.chunk_options] {key}")),
                }
            }
        }
        if let Some(limit) = root
            .get("content")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("android_pack_limit"))
        {
            rules.android_pack_limit = limit
                .as_integer()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| ChunkError::BadRule("[content] android_pack_limit must be a count".into()))?;
        }
        let content = root.get("content").and_then(toml::Value::as_table);
        if let Some(value) = content.and_then(|c| c.get("android_pack_max_size")) {
            rules.android_pack_max_bytes = content_size(value, "android_pack_max_size")?;
        }
        if let Some(value) = content.and_then(|c| c.get("android_total_max_size")) {
            rules.android_total_max_bytes = content_size(value, "android_total_max_size")?;
        }
        if let Some(url) = root
            .get("content")
            .and_then(toml::Value::as_table)
            .and_then(|c| c.get("base_url"))
        {
            let url = url
                .as_str()
                .ok_or_else(|| ChunkError::BadRule("[content] base_url must be a string".into()))?;
            regia_asset::content::HttpUrl::parse(url)
                .map_err(|why| ChunkError::BadRule(format!("[content] base_url: {why}")))?;
            rules.base_url = Some(url.to_owned());
        }
        for rule in rules.rules.values() {
            for req in &rule.requires {
                if req != BASE_CHUNK && !rules.rules.contains_key(req) {
                    return Err(ChunkError::NotFound {
                        chunk: rule.name.clone(),
                        missing: req.clone(),
                    });
                }
            }
        }
        rules.mount_order()?;
        Ok(rules)
    }

    /// Whether no rule is written (the whole project is `base`).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The rule of `chunk`, or the defaults.
    #[must_use]
    pub fn rule(&self, chunk: &str) -> ChunkRule {
        self.rules
            .get(chunk)
            .cloned()
            .unwrap_or_else(|| ChunkRule::new(chunk))
    }

    /// Mount positions of every rule's chunk plus `base`.
    ///
    /// # Errors
    /// [`ChunkError::Cycle`].
    pub fn mount_order(&self) -> Result<BTreeMap<String, u32>, ChunkError> {
        let mut graph: BTreeMap<String, Vec<String>> = self
            .rules
            .iter()
            .map(|(n, r)| (n.clone(), r.requires.clone()))
            .collect();
        graph.entry(BASE_CHUNK.to_owned()).or_default();
        mount_order(&graph).map_err(|e| match e {
            regia_asset::content::ContentError::ChunkCycle(names) => ChunkError::Cycle(names),
            other => ChunkError::BadRule(other.to_string()),
        })
    }

    /// Chunks a chunk may reference: itself, `base`, and its requirements, transitively.
    #[must_use]
    pub fn allowed_targets(&self, chunk: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::from([chunk.to_owned(), BASE_CHUNK.to_owned()]);
        let mut todo = vec![chunk.to_owned()];
        while let Some(at) = todo.pop() {
            for req in self
                .rules
                .get(&at)
                .map(|r| r.requires.clone())
                .unwrap_or_default()
            {
                if out.insert(req.clone()) {
                    todo.push(req);
                }
            }
        }
        out
    }
}

fn strings(values: &[toml::Value], chunk: &str, key: &str) -> Result<Vec<String>, ChunkError> {
    values
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| ChunkError::BadRule(format!("[cook.chunks.{chunk}] {key} must hold strings")))
        })
        .collect()
}

fn parse_rule(name: &str, table: &toml::Table, warnings: &mut Vec<String>) -> Result<ChunkRule, ChunkError> {
    let mut rule = ChunkRule::new(name);
    let bad = |what: &str| ChunkError::BadRule(format!("[cook.chunks.{name}] {what}"));
    for (key, value) in table {
        match key.as_str() {
            "include" | "entry" | "tags" | "requires" => {
                let list = value
                    .as_array()
                    .ok_or_else(|| bad(&format!("{key} must be an array")))?;
                let list = strings(list, name, key)?;
                match key.as_str() {
                    "include" => rule.include = list,
                    "entry" => rule.entry = list,
                    "tags" => {
                        for tag in &list {
                            TagFilter::parse(tag).map_err(|e| bad(&format!("tag {tag:?}: {e}")))?;
                        }
                        rule.tags = list;
                    }
                    _ => rule.requires = list,
                }
            }
            "priority" => {
                rule.priority = value
                    .as_integer()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| (1..=MAX_PRIORITY).contains(n))
                    .ok_or_else(|| bad("priority must be 1..=1000"))?;
            }
            "delivery" => {
                rule.delivery = value
                    .as_str()
                    .and_then(Delivery::parse)
                    .ok_or_else(|| bad("delivery must be install, fast_follow, on_demand or external"))?;
            }
            "follow" | "overrides" | "pin" | "compress" => {
                let flag = value
                    .as_bool()
                    .ok_or_else(|| bad(&format!("{key} must be true or false")))?;
                match key.as_str() {
                    "follow" => rule.follow = flag,
                    "overrides" => rule.overrides = flag,
                    "compress" => rule.compress = flag,
                    _ => rule.pin = flag,
                }
            }
            other => warnings.push(format!("unknown key [cook.chunks.{name}] {other}")),
        }
    }
    if rule.pin && name != BASE_CHUNK {
        warnings.push(format!(
            "[cook.chunks.{name}] pin: its members and their dependencies are kept in base"
        ));
    }
    Ok(rule)
}

/// The path a chunk glob sees: the registry path without `assets/`.
fn rule_path(path: &str) -> &str {
    path.strip_prefix("assets/").unwrap_or(path)
}

/// Whether `glob` can match `path` at all: the path must start with the glob's literal prefix (the
/// text before its first wildcard), or be the directory a trailing `/**` names. A cheap filter in
/// front of [`path_glob_match`], which is exact but costs a dynamic program per call.
fn glob_may_match(glob: &str, path: &str) -> bool {
    let literal = glob.find(['*', '?']).map_or(glob, |i| &glob[..i]);
    path.starts_with(literal) || glob.strip_suffix("/**") == Some(path)
}

/// A rule with its tag filters parsed once.
struct Selector<'a> {
    rule: &'a ChunkRule,
    tags: Vec<TagFilter>,
}

impl<'a> Selector<'a> {
    fn new(rule: &'a ChunkRule) -> Self {
        Self {
            rule,
            tags: rule
                .tags
                .iter()
                .filter_map(|t| TagFilter::parse(t).ok())
                .collect(),
        }
    }

    /// The selector index that picks `entry`, if any: an `entry` glob first (an entry point is
    /// the more specific reason), then the include globs, then the tags. Indices count include
    /// globs, then tags, then entry globs.
    fn pick(&self, entry: &regia_asset::registry::RegistryEntry) -> Option<usize> {
        let path = rule_path(&entry.path);
        let source = rule_path(source_path(&entry.path));
        if let Some(i) = self.entry_index(path, source) {
            return Some(self.rule.include.len() + self.rule.tags.len() + i);
        }
        if let Some(i) = self.rule.include.iter().position(|g| glob_hits(g, path, source)) {
            return Some(i);
        }
        self.tags
            .iter()
            .position(|f| match f {
                TagFilter::Has(k) => entry.tags.contains_key(k),
                TagFilter::Equals(k, v) => entry.tags.get(k) == Some(v),
            })
            .map(|i| self.rule.include.len() + i)
    }

    /// The first `entry` glob matching `path` (or its `source`), if any.
    fn entry_index(&self, path: &str, source: &str) -> Option<usize> {
        self.rule.entry.iter().position(|g| glob_hits(g, path, source))
    }
}

/// The `rule_index` of assets placed in `rule`'s chunk by a declared chunk (the `cook_chunk` tag):
/// one past the rule's `include` globs, `tags` and `entry` globs.
#[must_use]
pub fn declared_selector_index(rule: &ChunkRule) -> usize {
    rule.include.len() + rule.tags.len() + rule.entry.len()
}

/// Whether `glob` matches a rule path or its source path.
fn glob_hits(glob: &str, path: &str, source: &str) -> bool {
    (glob_may_match(glob, path) && path_glob_match(glob, path))
        || (source != path && glob_may_match(glob, source) && path_glob_match(glob, source))
}

/// The entry points of `rules` in `registry` (every asset an `entry` glob matches).
///
/// # Errors
/// [`ChunkError::EntryMissing`] for the first glob (by chunk name, then list order) that matches
/// nothing.
fn entry_points(
    registry: &AssetRegistry,
    selectors: &[Selector<'_>],
    matched: Option<&BTreeSet<String>>,
) -> Result<BTreeSet<AssetId>, ChunkError> {
    let mut out = BTreeSet::new();
    for selector in selectors.iter().filter(|s| !s.rule.entry.is_empty()) {
        let mut hit = vec![false; selector.rule.entry.len()];
        for entry in registry.entries() {
            let path = rule_path(&entry.path);
            let source = rule_path(source_path(&entry.path));
            for (i, glob) in selector.rule.entry.iter().enumerate() {
                if glob_hits(glob, path, source) {
                    hit[i] = true;
                    out.insert(entry.id);
                }
            }
        }
        // `None`: report every match, never fail (the integrity pass). A glob the root resolver
        // matched against raw files only (`matched`) is satisfied.
        let raw_hit = |i: usize| {
            matched.is_none_or(|m| m.contains(&format!("[cook.chunks.{}] entry[{i}]", selector.rule.name)))
        };
        if let Some(i) = hit.iter().enumerate().position(|(i, h)| !h && !raw_hit(i)) {
            return Err(ChunkError::EntryMissing {
                chunk: selector.rule.name.clone(),
                entry: selector.rule.entry[i].clone(),
            });
        }
    }
    Ok(out)
}

/// Registry records by id.
type Index<'a> = std::collections::HashMap<AssetId, &'a regia_asset::registry::RegistryEntry>;

/// Deterministic work of the dependency walks of one [`assign`] call (CT-32, ADR-8684). Each walk
/// expands an asset at most once, so `expanded` never exceeds `walks` times the registry size and
/// `edges` is the dependency count of the expanded assets: a regression to an unmarked walk (an
/// asset revisited through every path that reaches it) shows up here before it shows up in time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClosureWork {
    /// Dependency walks started (the closure-mode shipped set, each following chunk, the pinned set).
    pub walks: u64,
    /// Assets expanded (their dependency list read), summed over every walk.
    pub expanded: u64,
    /// Dependency edges examined, summed over every walk.
    pub edges: u64,
}

/// The registry as a dense graph for the dependency walks of one [`assign`] call. Positions follow
/// id order, so sorting positions sorts ids (the walks break ties by id). Each asset's in-registry
/// dependencies are resolved to positions once, sorted, so a walk does array reads instead of a
/// hash lookup and an ordered-set insert per edge.
struct Graph<'a> {
    /// Asset ids, ascending.
    ids: Vec<AssetId>,
    /// The record at each position.
    entries: Vec<&'a regia_asset::registry::RegistryEntry>,
    /// Position of each id.
    pos: std::collections::HashMap<AssetId, u32>,
    /// The dependencies of position `i` are `edges[starts[i]..starts[i + 1]]`.
    starts: Vec<u32>,
    /// In-registry dependency positions, sorted per asset (duplicates kept).
    edges: Vec<u32>,
}

impl<'a> Graph<'a> {
    fn new(registry: &'a AssetRegistry) -> Self {
        let mut entries: Vec<&regia_asset::registry::RegistryEntry> = registry.entries().collect();
        entries.sort_unstable_by_key(|e| e.id);
        let ids: Vec<AssetId> = entries.iter().map(|e| e.id).collect();
        let pos: std::collections::HashMap<AssetId, u32> =
            ids.iter().enumerate().map(|(i, id)| (*id, i as u32)).collect();
        let mut starts = Vec::with_capacity(entries.len() + 1);
        let mut edges = Vec::with_capacity(entries.iter().map(|e| e.dependencies.len()).sum());
        starts.push(0);
        for entry in &entries {
            let from = edges.len();
            edges.extend(entry.dependencies.iter().filter_map(|dep| pos.get(dep).copied()));
            edges[from..].sort_unstable();
            starts.push(edges.len() as u32);
        }
        Self {
            ids,
            entries,
            pos,
            starts,
            edges,
        }
    }

    /// The in-registry dependency positions of position `at`, sorted.
    fn deps(&self, at: u32) -> &[u32] {
        &self.edges[self.starts[at as usize] as usize..self.starts[at as usize + 1] as usize]
    }

    /// Positions of the ids of `ids` that are in the registry.
    fn positions<'i>(
        &'i self,
        ids: impl IntoIterator<Item = &'i AssetId> + 'i,
    ) -> impl Iterator<Item = u32> + 'i {
        ids.into_iter().filter_map(|id| self.pos.get(id).copied())
    }
}

/// Breadth-first closure of `start` over the registry's dependency lists, not entering a position
/// `stop` marks. Returns each reached position (not the start) with the first referrer on its
/// shortest path (ties by smaller id), in discovery order.
fn closure(
    graph: &Graph<'_>,
    start: impl IntoIterator<Item = u32>,
    stop: Option<&[bool]>,
    work: &mut ClosureWork,
) -> Vec<(u32, u32)> {
    work.walks += 1;
    let mut seen = vec![false; graph.ids.len()];
    let mut frontier: Vec<u32> = Vec::new();
    for at in start {
        if !std::mem::replace(&mut seen[at as usize], true) {
            frontier.push(at);
        }
    }
    let mut reached = Vec::new();
    let mut next = Vec::new();
    while !frontier.is_empty() {
        frontier.sort_unstable();
        for &at in &frontier {
            work.expanded += 1;
            work.edges += graph.entries[at as usize].dependencies.len() as u64;
            for &dep in graph.deps(at) {
                if stop.is_some_and(|stop| stop[dep as usize])
                    || std::mem::replace(&mut seen[dep as usize], true)
                {
                    continue;
                }
                reached.push((dep, at));
                next.push(dep);
            }
        }
        frontier.clear();
        std::mem::swap(&mut frontier, &mut next);
    }
    reached
}

/// The `[project] startup_level` of a project's `Regia.toml`, if it names one.
fn startup_level(project: &Path) -> Option<String> {
    regia_core::brand::project_manifest(project)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| startup_level_in(&text))
}

/// `[project] startup_level` from a manifest's text. An empty value names no level: the editor writes
/// `""` for "none" and several samples ship it, so it must not become a declared root.
fn startup_level_in(text: &str) -> Option<String> {
    let table = text.parse::<toml::Table>().ok()?;
    let level = table.get("project")?.get("startup_level")?.as_str()?;
    (!level.trim().is_empty()).then(|| level.to_owned())
}

/// The root declarations of a chunk cook: `[project] startup_level` and every rule's `entry` glob
/// (`[cook.chunks.<name>] entry[<i>]`), the names [`RootEvidence`] reports and
/// [`assign_with_roots`] matches.
#[must_use]
pub fn chunk_root_decls(startup_level: Option<&str>, rules: &ChunkRules) -> Vec<RootDecl> {
    let mut decls: Vec<RootDecl> = startup_level
        .map(|level| RootDecl::new(RootKind::StartupLevel, "[project] startup_level", level))
        .into_iter()
        .collect();
    for (name, rule) in &rules.rules {
        for (i, glob) in rule.entry.iter().enumerate() {
            decls.push(RootDecl::new(
                RootKind::Declared,
                format!("[cook.chunks.{name}] entry[{i}]"),
                glob.clone(),
            ));
        }
    }
    decls
}

/// The root evidence of a chunk cook (CT-25, ADR-8477): the shared resolver
/// ([`crate::closure_roots::resolve_roots`], which named build profiles call too) over the
/// project's `startup_level`, the startup UI layouts, the levels' bakes and every `entry` glob.
/// [`RootEvidence::boot_ids`] are the startup ids [`assign`] pins in base; with
/// [`ContentMode::Closure`] every root is an entry point ([`assign_with_roots`]).
///
/// # Errors
/// [`RootError`] for a startup level that does not exist, an unreadable raw file, or a malformed
/// level or UI layout.
pub fn startup_roots(
    project: &Path,
    registry: &AssetRegistry,
    rules: &ChunkRules,
) -> Result<RootEvidence, RootError> {
    let raw = raw_universe(project)?;
    let cooked: Vec<(AssetId, String)> = registry.entries().map(|e| (e.id, e.path.clone())).collect();
    let inputs = RootInputs {
        assets_dir: project.join("assets"),
        raw: &raw,
        cooked: &cooked,
        exclude: &|_| false,
    };
    let mut decls = chunk_root_decls(startup_level(project).as_deref(), rules);
    decls.extend(crate::closure_roots::project_loading_screen_decl(project));
    resolve_roots(&inputs, &decls, true)
}

/// The cooked assets the project boots with (spec 40 § 2.2 step 4): the startup ids [`assign`]
/// pins in base, [`startup_roots`]' boot roots (the startup level, the files and bakes it needs,
/// the startup UI layouts and their pictures; levels it names are travel targets, not boot needs).
/// An analysis helper: a resolution error is logged and yields no ids. `regia cook` and
/// `regia package` call [`startup_roots`], which fails instead.
#[must_use]
pub fn startup_assets(project: &Path, registry: &AssetRegistry) -> Vec<AssetId> {
    match startup_roots(project, registry, &ChunkRules::default()) {
        Ok(evidence) => evidence.boot_ids(),
        Err(error) => {
            tracing::warn!(target: "regia_asset_pipeline", %error, "startup roots unresolved");
            Vec::new()
        }
    }
}

/// Assigns every registry asset to a chunk (spec 40 § 2.2 steps 1-5). With
/// [`ContentMode::Closure`] only the closure of the entry points (every rule's `entry` matches and
/// the startup ids) is assigned; the rest is [`Assignment::unshipped`]. This analysis API remains
/// permissive about dangling edges; use [`check_assignment_integrity`] before shipping.
///
/// # Errors
/// [`ChunkError::RuleConflict`] when two rules of equal priority select one asset,
/// [`ChunkError::EntryMissing`] when an `entry` glob matches no asset, [`ChunkError::NoEntry`] in
/// closure mode without any entry point.
pub fn assign(
    registry: &AssetRegistry,
    rules: &ChunkRules,
    startup: &[AssetId],
) -> Result<Assignment, ChunkError> {
    assign_inner(
        registry,
        rules,
        startup,
        &[],
        &BTreeSet::new(),
        &mut ClosureWork::default(),
    )
}

/// [`assign`] that also returns the [`ClosureWork`] of its dependency walks (CT-32, ADR-8684).
/// The assignment is identical to [`assign`]'s; only the counters are extra.
///
/// # Errors
/// As [`assign`].
pub fn assign_counted(
    registry: &AssetRegistry,
    rules: &ChunkRules,
    startup: &[AssetId],
) -> Result<(Assignment, ClosureWork), ChunkError> {
    let mut work = ClosureWork::default();
    let out = assign_inner(registry, rules, startup, &[], &BTreeSet::new(), &mut work)?;
    Ok((out, work))
}

/// [`assign`] with the shared root evidence of [`startup_roots`] (CT-25, ADR-8477): its boot
/// roots are the startup ids, and with [`ContentMode::Closure`] every root (travel-target levels'
/// content and the raw files an `entry` glob declares) is an entry point too. An `entry` glob that
/// matched only raw files (a level loaded by name) is not `chunk_entry_missing`.
///
/// # Errors
/// As [`assign`].
pub fn assign_with_roots(
    registry: &AssetRegistry,
    rules: &ChunkRules,
    roots: &RootEvidence,
) -> Result<Assignment, ChunkError> {
    assign_inner(
        registry,
        rules,
        &roots.boot_ids(),
        &roots.cooked_ids(),
        &roots.matched,
        &mut ClosureWork::default(),
    )
}

fn assign_inner(
    registry: &AssetRegistry,
    rules: &ChunkRules,
    startup: &[AssetId],
    reachable: &[AssetId],
    matched: &BTreeSet<String>,
    work: &mut ClosureWork,
) -> Result<Assignment, ChunkError> {
    let _span =
        tracing::info_span!(target: "regia_asset_pipeline", "content_assign", assets = registry.len())
            .entered();
    let mut out = Assignment::default();
    let mut direct: BTreeMap<AssetId, (String, u32)> = BTreeMap::new();
    let selectors: Vec<Selector<'_>> = rules.rules.values().map(Selector::new).collect();
    let entries = entry_points(registry, &selectors, Some(matched))?;
    let graph = Graph::new(registry);
    // 0. Closure mode: the shipped set is the entry points, the startup ids and everything they
    // reach (ADR-8092); nothing outside it is selected, walked or defaulted into base.
    let shipped: Option<Vec<bool>> = match rules.content {
        ContentMode::All => None,
        ContentMode::Closure => {
            let mut roots = entries;
            // An asset that declares its chunk ships whatever reaches it.
            roots.extend(
                registry
                    .entries()
                    .filter(|e| e.tags.contains_key(COOK_CHUNK_TAG))
                    .map(|e| e.id),
            );
            roots.extend(startup.iter().copied());
            roots.extend(reachable.iter().copied());
            let roots: Vec<u32> = graph.positions(&roots).collect();
            if roots.is_empty() {
                return Err(ChunkError::NoEntry);
            }
            let mut ships = vec![false; graph.ids.len()];
            for &at in &roots {
                ships[at as usize] = true;
            }
            for (at, _) in closure(&graph, roots, None, work) {
                ships[at as usize] = true;
            }
            Some(ships)
        }
    };
    let ships = |id: AssetId| {
        shipped
            .as_ref()
            .is_none_or(|s| graph.pos.get(&id).is_some_and(|&at| s[at as usize]))
    };
    // 1. Direct assets: the highest-priority rule that selects each.
    for entry in registry.entries() {
        if !ships(entry.id) {
            out.unshipped.insert(entry.id);
            continue;
        }
        // A declared chunk (`.blob.ron` `chunk`, the `cook_chunk` tag) places the asset before any
        // rule; its selector index is one past the rule's own selectors.
        if let Some(chunk) = entry.tags.get(COOK_CHUNK_TAG) {
            let Some(rule) = rules.rules.get(chunk) else {
                // `base` exists without a rule: the asset is held there as a default placement.
                if chunk == BASE_CHUNK {
                    direct.insert(
                        entry.id,
                        (BASE_CHUNK.to_string(), rules.rule(BASE_CHUNK).priority),
                    );
                    out.chunk_of.insert(entry.id, BASE_CHUNK.to_string());
                    out.reason.insert(entry.id, Reason::Default);
                    continue;
                }
                return Err(ChunkError::DeclaredChunkMissing {
                    asset: entry.path.clone(),
                    chunk: chunk.clone(),
                });
            };
            direct.insert(entry.id, (rule.name.clone(), rule.priority));
            out.chunk_of.insert(entry.id, rule.name.clone());
            out.reason.insert(
                entry.id,
                Reason::Rule {
                    chunk: rule.name.clone(),
                    rule_index: declared_selector_index(rule),
                },
            );
            continue;
        }
        let mut best: Option<(u32, &ChunkRule, usize)> = None;
        for selector in &selectors {
            let rule = selector.rule;
            let Some(index) = selector.pick(entry) else {
                continue;
            };
            match best {
                Some((p, other, _)) if p == rule.priority && other.name != rule.name => {
                    return Err(ChunkError::RuleConflict {
                        asset: entry.path.clone(),
                        first: other.name.clone(),
                        second: rule.name.clone(),
                        priority: p,
                    });
                }
                Some((p, ..)) if p >= rule.priority => {}
                _ => best = Some((rule.priority, rule, index)),
            }
        }
        if let Some((priority, rule, index)) = best {
            direct.insert(entry.id, (rule.name.clone(), priority));
            out.chunk_of.insert(entry.id, rule.name.clone());
            out.reason.insert(
                entry.id,
                Reason::Rule {
                    chunk: rule.name.clone(),
                    rule_index: index,
                },
            );
        }
    }
    // 3. Dependencies: every following chunk walks from its direct assets (not entering other
    // direct assets); the highest-priority claim wins, equal top claims are shared.
    let mut by_chunk: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    let mut is_direct = vec![false; graph.ids.len()];
    for (id, (chunk, _)) in &direct {
        if let Some(&at) = graph.pos.get(id) {
            by_chunk.entry(chunk.as_str()).or_default().push(at);
            is_direct[at as usize] = true;
        }
    }
    // Claims as (asset, chunk ordinal, priority, via) with chunk ordinals in name order, so one
    // sort groups each asset's claims by chunk name and then by referrer id.
    let chunk_names: Vec<&str> = by_chunk.keys().copied().collect();
    let mut claims: Vec<(u32, u32, u32, u32)> = Vec::new();
    for (ordinal, (chunk, members)) in by_chunk.iter().enumerate() {
        let rule = rules.rule(chunk);
        if !rule.follow {
            continue;
        }
        let reached = closure(&graph, members.iter().copied(), Some(&is_direct), work);
        claims.extend(
            reached
                .into_iter()
                .map(|(at, via)| (at, ordinal as u32, rule.priority, via)),
        );
    }
    claims.sort_unstable_by_key(|&(at, ordinal, _, via)| (at, ordinal, via));
    for list in claims.chunk_by(|a, b| a.0 == b.0) {
        let id = graph.ids[list[0].0 as usize];
        let top = list.iter().map(|c| c.2).max().unwrap_or(1);
        let mut top_claims = list.iter().filter(|c| c.2 == top);
        let Some(&(_, first, _, via)) = top_claims.next() else {
            continue;
        };
        if top_claims.clone().all(|c| c.1 == first) {
            out.chunk_of.insert(id, chunk_names[first as usize].to_owned());
            out.reason.insert(
                id,
                Reason::Follows {
                    via: graph.ids[via as usize],
                },
            );
        } else {
            out.reason.insert(id, Reason::Shared);
            match rules.shared {
                SharedPolicy::Base => {
                    out.chunk_of.insert(id, BASE_CHUNK.to_owned());
                }
                SharedPolicy::Duplicate => {
                    // Top claims are sorted by chunk ordinal: the distinct ones in order are the
                    // chunk names ascending.
                    let mut ordinals = vec![first];
                    for c in top_claims {
                        if ordinals.last() != Some(&c.1) {
                            ordinals.push(c.1);
                        }
                    }
                    let names: Vec<String> = ordinals
                        .iter()
                        .map(|&o| chunk_names[o as usize].to_owned())
                        .collect();
                    out.chunk_of.insert(id, names[0].clone());
                    out.duplicates.insert(id, names);
                }
            }
        }
    }
    // 2. Assets selected by no rule and claimed by no walk are base members (in closure mode, the
    // shipped ones only).
    for entry in registry.entries() {
        if out.unshipped.contains(&entry.id) {
            continue;
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = out.chunk_of.entry(entry.id) {
            slot.insert(BASE_CHUNK.to_owned());
            out.reason.insert(entry.id, Reason::Default);
        }
    }
    // 4. Everything reachable from a pinned chunk, and the startup ids with their closure, is in
    // base whatever claimed it (a base rule keeps its own reason).
    let mut pinned: BTreeSet<AssetId> = startup
        .iter()
        .copied()
        .filter(|id| registry.by_id(*id).is_some())
        .collect();
    for (chunk, members) in &by_chunk {
        if rules.rule(chunk).pin {
            pinned.extend(members.iter().map(|&at| graph.ids[at as usize]));
        }
    }
    let reach = closure(&graph, graph.positions(&pinned), None, work);
    let reach = reach.into_iter().map(|(at, _)| graph.ids[at as usize]);
    for id in pinned.iter().copied().chain(reach) {
        if matches!(out.reason.get(&id), Some(Reason::Rule { chunk, .. }) if chunk == BASE_CHUNK) {
            continue;
        }
        out.chunk_of.insert(id, BASE_CHUNK.to_owned());
        out.duplicates.remove(&id);
        out.reason.insert(id, Reason::Pinned);
    }
    Ok(out)
}

/// References a chunk may not make (spec 40 § 2.2 "Reference checks"), sorted by chunk, asset and
/// target. A chunk may reference itself, `base`, and its requirements transitively. Every `base`
/// reference into another chunk is an error here; [`check_references_with`] takes the optional
/// references that are warnings instead.
#[must_use]
pub fn check_references(registry: &AssetRegistry, a: &Assignment, rules: &ChunkRules) -> Vec<ChunkProblem> {
    check_references_with(registry, a, rules, &BTreeSet::new())
}

/// One token of an [`OPTIONAL_REFERENCE_TAG`] value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionalReferenceToken {
    /// A path glob (`levels/arena/**`).
    Path(String),
    /// A field path (`mesh`, `material.albedo`) from a `field:` token.
    Field(String),
}

/// Parses an [`OPTIONAL_REFERENCE_TAG`] value. Tokens are comma-separated. A token
/// `field:<ident>(.<ident>)*` is a field path; any other token is a path glob.
///
/// A field token marks a dependency optional only when the asset's [`REFERENCE_FIELDS_TAG`] places
/// that dependency under the field ([`optional_references`]). Path globs match registry paths.
///
/// # Errors
/// `optional_reference_syntax` naming the first `field:` token that is not an identifier path.
pub fn parse_optional_reference_syntax(value: &str) -> Result<Vec<OptionalReferenceToken>, String> {
    let (tokens, bad) = parse_optional_tokens(value);
    match bad.first() {
        Some(token) => Err(format!("optional_reference_syntax: {token}")),
        None => Ok(tokens),
    }
}

/// Every well-formed token of an [`OPTIONAL_REFERENCE_TAG`] value, and every malformed one. A bad
/// token does not drop the others: the problem is reported and the valid globs still apply.
fn parse_optional_tokens(value: &str) -> (Vec<OptionalReferenceToken>, Vec<String>) {
    let mut tokens = Vec::new();
    let mut bad = Vec::new();
    for raw in value.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(rest) = token.strip_prefix("field:") {
            if is_field_path(rest) {
                tokens.push(OptionalReferenceToken::Field(rest.to_owned()));
            } else {
                bad.push(token.to_owned());
            }
        } else {
            tokens.push(OptionalReferenceToken::Path(token.to_owned()));
        }
    }
    (tokens, bad)
}

/// The `(field path, dependency)` entries of a [`REFERENCE_FIELDS_TAG`] value, and every entry that
/// is not `<field.path>=<asset id>`.
fn parse_reference_fields(value: &str) -> (Vec<(String, AssetId)>, Vec<String>) {
    let mut fields = Vec::new();
    let mut bad = Vec::new();
    for raw in value.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let parsed = token.split_once('=').and_then(|(field, id)| {
            let field = field.trim();
            let id = id.trim().parse::<AssetId>().ok()?;
            is_field_path(field).then(|| (field.to_owned(), id))
        });
        match parsed {
            Some(entry) => fields.push(entry),
            None => bad.push(token.to_owned()),
        }
    }
    (fields, bad)
}

/// `true` when `path` is `field` or a path below it (`material` matches `material.albedo`, not
/// `materials.0`).
fn field_matches(field: &str, path: &str) -> bool {
    path.strip_prefix(field)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

fn is_field_path(text: &str) -> bool {
    !text.is_empty() && text.split('.').all(is_field_ident)
}

fn is_field_ident(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The optional references of a registry: `(referrer, dependency)` pairs where the referrer's
/// [`OPTIONAL_REFERENCE_TAG`] lists a path glob matching the dependency's path (or its source path),
/// or a `field:` token matching a field that the referrer's [`REFERENCE_FIELDS_TAG`] gives the
/// dependency, when the dependency has no registry path (ADR-7236, ADR-14077, ADR-14194). Malformed
/// tokens are skipped here; [`optional_reference_problems`] reports them.
#[must_use]
pub fn optional_references(registry: &AssetRegistry) -> BTreeSet<(AssetId, AssetId)> {
    let mut out = BTreeSet::new();
    for entry in registry.entries() {
        let Some(value) = entry.tags.get(OPTIONAL_REFERENCE_TAG) else {
            continue;
        };
        let (tokens, _) = parse_optional_tokens(value);
        let fields: Vec<&str> = tokens
            .iter()
            .filter_map(|token| match token {
                OptionalReferenceToken::Field(field) => Some(field.as_str()),
                OptionalReferenceToken::Path(_) => None,
            })
            .collect();
        let named = if fields.is_empty() {
            Vec::new()
        } else {
            entry
                .tags
                .get(REFERENCE_FIELDS_TAG)
                .map(|v| parse_reference_fields(v).0)
                .unwrap_or_default()
        };
        for dep in &entry.dependencies {
            let Some(target) = registry.by_id(*dep) else {
                let matched = named
                    .iter()
                    .any(|(path, id)| id == dep && fields.iter().any(|field| field_matches(field, path)));
                if matched {
                    out.insert((entry.id, *dep));
                }
                continue;
            };
            let path = rule_path(&target.path);
            let source = rule_path(source_path(&target.path));
            if tokens.iter().any(|token| {
                let OptionalReferenceToken::Path(glob) = token else {
                    return false;
                };
                path_glob_match(glob, path) || (source != path && path_glob_match(glob, source))
            }) {
                out.insert((entry.id, *dep));
            }
        }
    }
    out
}

/// `optional_reference_syntax` errors, one per malformed `field:` token in an
/// [`OPTIONAL_REFERENCE_TAG`] value and per malformed [`REFERENCE_FIELDS_TAG`] entry, in registry
/// order. The problem's chunk is the referrer's chunk (`base` when unassigned) and its message
/// names the referrer's path and the token.
#[must_use]
pub fn optional_reference_problems(registry: &AssetRegistry, a: &Assignment) -> Vec<ChunkProblem> {
    let mut problems = Vec::new();
    for entry in registry.entries() {
        let mut bad = Vec::new();
        if let Some(value) = entry.tags.get(OPTIONAL_REFERENCE_TAG) {
            bad.extend(
                parse_optional_tokens(value)
                    .1
                    .into_iter()
                    .map(|token| (OPTIONAL_REFERENCE_TAG, token, "field:<ident>(.<ident>)*")),
            );
        }
        if let Some(value) = entry.tags.get(REFERENCE_FIELDS_TAG) {
            bad.extend(
                parse_reference_fields(value)
                    .1
                    .into_iter()
                    .map(|token| (REFERENCE_FIELDS_TAG, token, "<field.path>=<asset id>")),
            );
        }
        let chunk = a
            .chunk_of
            .get(&entry.id)
            .cloned()
            .unwrap_or_else(|| BASE_CHUNK.to_owned());
        for (tag, token, expected) in bad {
            problems.push(ChunkProblem {
                reason: "optional_reference_syntax",
                severity: Severity::Error,
                chunk: chunk.clone(),
                asset: entry.id,
                target: AssetId::NIL,
                message: format!(
                    "{} tag {tag:?} has a malformed token {token:?}; expected {expected}",
                    entry.path
                ),
                detail: None,
                root_path: Vec::new(),
            });
        }
    }
    problems
}

/// [`check_references`] where a `base` reference listed in `optional` (`(referrer, dependency)`,
/// from [`optional_references`]) is a [`Severity::Warning`] (`chunk_base_reference`): the runtime
/// treats the missing target as unavailable (spec 40 § 2.2, § 2.5). Chunk-to-unlisted-chunk
/// references stay errors. Malformed optional-reference tags are reported as well
/// ([`optional_reference_problems`]).
#[must_use]
pub fn check_references_with(
    registry: &AssetRegistry,
    a: &Assignment,
    rules: &ChunkRules,
    optional: &BTreeSet<(AssetId, AssetId)>,
) -> Vec<ChunkProblem> {
    let mut problems = check_assignment_integrity(registry, a, rules, optional, None).problems;
    problems.extend(optional_reference_problems(registry, a));
    if let Err(ChunkError::Cycle(names)) = rules.mount_order() {
        problems.push(ChunkProblem {
            reason: "chunk_cycle",
            severity: Severity::Error,
            chunk: names.first().cloned().unwrap_or_default(),
            asset: AssetId::NIL,
            target: AssetId::NIL,
            message: format!("chunk requirement cycle among {names:?}"),
            detail: None,
            root_path: Vec::new(),
        });
        return problems;
    }
    let path = |id: AssetId| {
        registry
            .by_id(id)
            .map_or_else(|| id.to_string(), |e| e.path.clone())
    };
    for (id, chunk) in &a.chunk_of {
        let Some(entry) = registry.by_id(*id) else {
            continue;
        };
        let holders: Vec<&String> = a
            .duplicates
            .get(id)
            .map_or_else(|| vec![chunk], |cs| cs.iter().collect());
        for holder in holders {
            let allowed = rules.allowed_targets(holder);
            for dep in &entry.dependencies {
                let Some(target) = a.chunk_of.get(dep) else {
                    continue;
                };
                if a.holds(holder, *dep) || allowed.contains(target) {
                    continue;
                }
                let optional_ref = holder == BASE_CHUNK && optional.contains(&(*id, *dep));
                let (reason, message) = if optional_ref {
                    (
                        "chunk_base_reference",
                        format!(
                            "base asset {} references {} in chunk {target:?} through an optional reference; \
                             it reads as unavailable until {target:?} is mounted",
                            entry.path,
                            path(*dep)
                        ),
                    )
                } else if holder == BASE_CHUNK {
                    (
                        "chunk_base_reference",
                        format!(
                            "base asset {} references {} in chunk {target:?}; the base game would break without it",
                            entry.path,
                            path(*dep)
                        ),
                    )
                } else {
                    (
                        "chunk_unlisted_reference",
                        format!(
                            "{} in chunk {holder:?} references {} in chunk {target:?}, which {holder:?} does not list in requires",
                            entry.path,
                            path(*dep)
                        ),
                    )
                };
                problems.push(ChunkProblem {
                    reason,
                    severity: if optional_ref {
                        Severity::Warning
                    } else {
                        Severity::Error
                    },
                    chunk: holder.clone(),
                    asset: *id,
                    target: *dep,
                    message,
                    detail: None,
                    root_path: Vec::new(),
                });
            }
        }
    }
    problems.sort_by(|x, y| (&x.chunk, x.asset, x.target).cmp(&(&y.chunk, y.asset, y.target)));
    problems
}

/// Options of [`write_chunks`].
#[derive(Clone, Debug, Default)]
pub struct ChunkWriteOptions {
    /// lz4-compress pak entries (a chunk whose rule says `compress = false` is written raw).
    pub compress: bool,
    /// `PakWriteOptions::min_ratio` of every compressed chunk: an entry lz4 saves less than this
    /// fraction of is stored raw (`0.0`: any saving keeps lz4; `regia cook --ship` uses
    /// `pak_writer::SHIP_MIN_RATIO`).
    pub min_ratio: f32,
    /// Store desktop meshes GPU-ready (`pak_writer::gpu_meshes_for`).
    pub gpu_meshes: bool,
    /// Build id recorded in the manifest.
    pub build_id: String,
    /// Platform recorded in the manifest.
    pub platform: String,
    /// Other base builds this build accepts.
    pub compatible_with: Vec<String>,
}

/// What [`write_chunks`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkWriteReport {
    /// Chunks whose pak was (re)written.
    pub written: Vec<String>,
    /// Chunks whose pak was kept byte for byte (inputs unchanged).
    pub kept: Vec<String>,
    /// The pak files, in manifest order.
    pub paks: Vec<PathBuf>,
    /// Assets the assignment puts in a chunk that have no cooked file: in no pak, and left out of
    /// `chunk-map.bin`. The CLI prints them as a warning.
    pub unwritten: Vec<AssetId>,
    /// Chunks the previous write made that the assignment no longer has: their pak, registry and
    /// entry files were removed from the output folder.
    pub removed: Vec<String>,
}

/// A chunk name read back from `chunk-inputs` that is a plain file stem (so a tampered file cannot
/// make the cleanup leave the output folder).
fn safe_chunk_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !name.starts_with('.')
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ChunkInputs {
    format_version: u32,
    /// chunk -> (input hash, pak hash)
    chunks: BTreeMap<String, (String, String)>,
}

/// Identity of the code that writes the paks: the pipeline's version and the pak format version.
const PAK_WRITER_STAMP: &str = concat!("regia_asset_pipeline:", env!("CARGO_PKG_VERSION"), ":fpak1");

/// Hash of what a chunk's pak is made from: member ids, their cooked bytes, the TOC manifest and
/// the write options (`compress` is the chunk's effective choice: the cook's and its rule's).
fn input_hash(
    cache: &Path,
    ids: &[AssetId],
    toc: &AssetManifest,
    (opts, compress): (&ChunkWriteOptions, bool),
    deps: &[String],
    redirects: Option<&[u8]>,
) -> Result<String, ChunkError> {
    let mut hasher = blake3::Hasher::new();
    // The writer: a pipeline or pak format change (the container, the compact-to-GPU mesh
    // conversion) must not keep a pak an older writer made.
    hasher.update(PAK_WRITER_STAMP.as_bytes());
    hasher.update(&[u8::from(compress), u8::from(opts.gpu_meshes)]);
    // The ratio only changes a compressed pak, and a zero ratio hashes as before (ADR-7971).
    if compress && opts.min_ratio != 0.0 {
        hasher.update(b"min_ratio");
        hasher.update(&opts.min_ratio.to_le_bytes());
    }
    for id in ids {
        hasher.update(id.to_string().as_bytes());
        let file = cache.join(regia_asset::cooked_file_name(*id));
        match std::fs::read(&file) {
            Ok(bytes) => {
                hasher.update(blake3::hash(&bytes).as_bytes());
            }
            Err(e) => {
                return Err(ChunkError::Pak(PakWriteError::MissingCooked {
                    id: *id,
                    path: file,
                    source: e,
                }));
            }
        }
    }
    hasher.update(&postcard::to_allocvec(&toc.entries).map_err(|e| ChunkError::Content(e.to_string()))?);
    hasher.update(deps.join("\n").as_bytes());
    // The redirect table entry (ADR-14445); a chunk without one hashes as before.
    if let Some(redirects) = redirects {
        hasher.update(b"redirects");
        hasher.update(blake3::hash(redirects).as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// The rows of `cooked` whose cooked file is in `cache`. A pak's table of contents names only what
/// the pak can hold: a row without its file would resolve by path and then fail to load.
pub(crate) fn held_rows(cache: &Path, cooked: &AssetManifest) -> AssetManifest {
    AssetManifest {
        entries: cooked
            .entries
            .iter()
            .filter(|e| cache.join(regia_asset::cooked_file_name(e.id)).is_file())
            .cloned()
            .collect(),
    }
}

/// Select precisely the members and TOC shared by size preflight and publication.
fn chunk_payload_inputs(
    cache: &Path,
    assignment: &Assignment,
    cooked: &AssetManifest,
    name: &str,
    only_base: bool,
    available: &BTreeMap<AssetId, &regia_asset::ManifestEntry>,
) -> (Vec<AssetId>, AssetManifest) {
    let ids: Vec<_> = assignment
        .members(name)
        .into_iter()
        .filter(|id| available.contains_key(id) && cache.join(regia_asset::cooked_file_name(*id)).is_file())
        .collect();
    let toc = if only_base {
        held_rows(cache, cooked)
    } else {
        AssetManifest {
            entries: cooked
                .entries
                .iter()
                .filter(|e| ids.binary_search(&e.id).is_ok())
                .cloned()
                .collect(),
        }
    };
    (ids, toc)
}

/// Measure the exact encoded size one chunk at a time before publishing any Android pak.
/// Encoding shares the writer's compression, alignment, mesh conversion and TOC serialization.
/// A second encoding at publication avoids retaining every pack in memory at once.
/// When `dlc_base` is `Some((dlc, base_manifest))`, that manifest's chunks (the frozen base plus
/// any `<chunk>.chunk.ron` packs the caller already folded in) are included alongside the encoded
/// `dlc` chunk. A prior entry named `dlc` is dropped, so a replacement is measured once, and the
/// dummy empty staging `base` is not added. Count, collision, per-pack and total store caps then
/// see the real Android bundle.
fn preflight_android_sizes(
    cache: &Path,
    assignment: &Assignment,
    rules: &ChunkRules,
    opts: &ChunkWriteOptions,
    cooked: &AssetManifest,
    dlc_base: Option<(&str, &ContentManifest)>,
) -> Result<(), ChunkError> {
    let _span = tracing::info_span!("content_android_pack_preflight").entered();
    let limits = rules.android_limits();
    let chunk_names = assignment.chunk_names();
    let only_base = chunk_names.len() == 1 && assignment.unshipped.is_empty();
    let type_of: BTreeMap<_, _> = cooked.entries.iter().map(|e| (e.id, e)).collect();
    let mut measured = ContentManifest::new(&opts.build_id, "android");
    let to_measure: Vec<String> = match dlc_base {
        Some((dlc, base_manifest)) => {
            measured
                .chunks
                .extend(base_manifest.chunks.iter().filter(|c| c.name != dlc).cloned());
            chunk_names.into_iter().filter(|name| name == dlc).collect()
        }
        None => chunk_names,
    };
    let measure_start = measured.chunks.len();
    for name in to_measure {
        let rule = rules.rule(&name);
        measured.chunks.push(ChunkEntry {
            file: format!("{name}.fpak"),
            delivery: if name == BASE_CHUNK {
                Delivery::Install
            } else {
                rule.delivery
            },
            name,
            size: 0,
            hash: String::new(),
            requires: rule.requires.clone(),
            overrides: rule.overrides,
            mount_order: 0,
            assets: 0,
            blocks: Vec::new(),
        });
    }
    check_android_packs_count(&measured, limits.max_packs)?;
    for chunk in &mut measured.chunks[measure_start..] {
        let (ids, toc) = chunk_payload_inputs(cache, assignment, cooked, &chunk.name, only_base, &type_of);
        let mut entries: Vec<_> = ids
            .iter()
            .filter_map(|id| {
                type_of
                    .get(id)
                    .map(|entry| (*id, TypePathHash::of(&entry.type_path)))
            })
            .collect();
        let assets = entries.len() as u32;
        let redirects = pak_redirects(cache, &entries)?;
        push_redirects_entry(&mut entries, redirects.as_deref());
        let rule = rules.rule(&chunk.name);
        let options = PakWriteOptions {
            compress: opts.compress && rule.compress,
            chunk_name: chunk.name.clone(),
            dependencies: rule
                .requires
                .iter()
                .filter(|r| r.as_str() != BASE_CHUNK)
                .map(|r| format!("{r}.fpak"))
                .collect(),
            min_ratio: opts.min_ratio,
        };
        chunk.size = encode_pak_with(
            &entries,
            &toc,
            &options,
            opts.gpu_meshes,
            read_with_redirects(redirects.as_deref(), read_cooked_from(cache)),
        )?
        .len() as u64;
        chunk.assets = assets;
    }
    check_android_pack_limits(&measured, &limits)?;
    Ok(())
}

/// Writes one pak per chunk (`<chunk>.fpak`, entries in id order), `content-manifest.ron` and
/// `chunk-map.bin` into `out`. A chunk whose inputs hash and pak hash match the previous write is
/// kept untouched. With only `base` (no rules), `base.fpak` is byte-identical to
/// [`crate::pack_cooked_directory`]'s output. This low-level writer also supports partial/DLC
/// assignments; project publishers must run [`check_assignment_integrity`] before calling it.
///
/// Android sizes are measured with the exact encoder before creating or changing output files.
///
/// # Errors
/// Android store caps are exceeded (`pack_limit`), a cooked file is missing, a pak or the manifest
/// cannot be written, or the rules have a cycle.
pub fn write_chunks(
    cache: &Path,
    out: &Path,
    a: &Assignment,
    rules: &ChunkRules,
    opts: &ChunkWriteOptions,
) -> Result<(ContentManifest, ChunkWriteReport), ChunkError> {
    write_chunks_inner(cache, out, a, rules, opts, None)
}

fn write_chunks_inner(
    cache: &Path,
    out: &Path,
    a: &Assignment,
    rules: &ChunkRules,
    opts: &ChunkWriteOptions,
    dlc_base: Option<(&str, &ContentManifest)>,
) -> Result<(ContentManifest, ChunkWriteReport), ChunkError> {
    let cache_manifest = AssetManifest::read_from_cache(cache)
        .map_err(|e| ChunkError::Content(e.to_string()))?
        .unwrap_or_default();
    let type_of: BTreeMap<AssetId, &regia_asset::ManifestEntry> =
        cache_manifest.entries.iter().map(|e| (e.id, e)).collect();
    let order = rules.mount_order()?;
    if opts.platform == "android" {
        preflight_android_sizes(cache, a, rules, opts, &cache_manifest, dlc_base)?;
    }
    std::fs::create_dir_all(out)?;
    let inputs_path = out.join(CHUNK_INPUTS_FILE);
    let previous: ChunkInputs = std::fs::read_to_string(&inputs_path)
        .ok()
        .and_then(|t| ron::from_str(&t).ok())
        .unwrap_or_default();
    let mut inputs = ChunkInputs {
        format_version: 1,
        chunks: BTreeMap::new(),
    };
    // One base chunk holding every cooked asset writes today's single pak (its manifest is the whole
    // cache's). With unshipped assets (closure content, ADR-8092) the pak lists its members only.
    let only_base = a.chunk_names().len() == 1 && a.unshipped.is_empty();
    let mut manifest = ContentManifest {
        format_version: CONTENT_MANIFEST_FORMAT_VERSION,
        build_id: opts.build_id.clone(),
        platform: opts.platform.clone(),
        compatible_with: opts.compatible_with.clone(),
        sequence: 0,
        chunks: Vec::new(),
    };
    let mut report = ChunkWriteReport::default();
    let mut names = a.chunk_names();
    names.sort_by_key(|n| (order.get(n).copied().unwrap_or(u32::MAX), n.clone()));
    for name in names {
        let _span = tracing::info_span!(target: "regia_asset_pipeline", "content_write_chunk", chunk = %name)
            .entered();
        let rule = rules.rule(&name);
        // Members whose cooked file exists (as `pack_cooked_directory` does).
        let (ids, toc) = chunk_payload_inputs(cache, a, &cache_manifest, &name, only_base, &type_of);
        let deps: Vec<String> = rule
            .requires
            .iter()
            .filter(|r| r.as_str() != BASE_CHUNK)
            .map(|r| format!("{r}.fpak"))
            .collect();
        let file = format!("{name}.fpak");
        let pak = out.join(&file);
        // `[cook.chunks.<name>] compress = false` stores this chunk raw (ADR-7971).
        let compress = opts.compress && rule.compress;
        let mut entries: Vec<(AssetId, TypePathHash)> = ids
            .iter()
            .filter_map(|id| type_of.get(id).map(|e| (*id, TypePathHash::of(&e.type_path))))
            .collect();
        let redirects = pak_redirects(cache, &entries)?;
        push_redirects_entry(&mut entries, redirects.as_deref());
        let input = input_hash(cache, &ids, &toc, (opts, compress), &deps, redirects.as_deref())?;
        let kept = previous
            .chunks
            .get(&name)
            .is_some_and(|(inp, pak_hash)| *inp == input && hash_file(&pak).is_ok_and(|h| h == *pak_hash));
        if kept {
            // Same bytes, new modification time: tools that order the paks against the cook's
            // database (`regia package`'s freshness check) see a pak written by this cook.
            std::fs::File::options()
                .write(true)
                .open(&pak)
                .and_then(|f| f.set_modified(std::time::SystemTime::now()))?;
            // The registry beside the pak also holds tags and row metadata, which are no part of the
            // pak's inputs.
            write_pak_registry_sibling(cache, &pak, &toc);
            report.kept.push(name.clone());
        } else {
            write_pak_with(
                &pak,
                &entries,
                &toc,
                &PakWriteOptions {
                    compress,
                    chunk_name: name.clone(),
                    dependencies: deps,
                    min_ratio: opts.min_ratio,
                },
                opts.gpu_meshes,
                read_with_redirects(redirects.as_deref(), read_cooked_from(cache)),
            )?;
            write_pak_registry_sibling(cache, &pak, &toc);
            report.written.push(name.clone());
        }
        let size = std::fs::metadata(&pak)?.len();
        let hash = hash_file(&pak)?;
        inputs.chunks.insert(name.clone(), (input, hash.clone()));
        let delivery = if name == BASE_CHUNK {
            Delivery::Install
        } else {
            rule.delivery
        };
        // A transfer resumes from the last block that still matches (spec 40 § 2.6); install chunks
        // and a pak of one block never resume.
        let blocks = if delivery != Delivery::Install && size > RESUME_BLOCK {
            block_hashes(&mut std::io::BufReader::new(std::fs::File::open(&pak)?))?
        } else {
            Vec::new()
        };
        manifest.chunks.push(ChunkEntry {
            name: name.clone(),
            file,
            size,
            hash,
            delivery,
            requires: rule
                .requires
                .iter()
                .filter(|r| r.as_str() != BASE_CHUNK)
                .cloned()
                .collect(),
            overrides: rule.overrides,
            mount_order: order.get(&name).copied().unwrap_or(0),
            assets: u32::try_from(ids.len()).unwrap_or(u32::MAX),
            blocks,
        });
        report.paks.push(pak);
    }
    // Chunks the previous write made and this assignment no longer has: their files would stay in
    // `out` and the runtime mounts every pak in the folder.
    for gone in previous.chunks.keys().filter(|n| !inputs.chunks.contains_key(*n)) {
        if !safe_chunk_name(gone) {
            continue;
        }
        let pak = out.join(format!("{gone}.fpak"));
        for file in [
            pak.clone(),
            regia_asset::registry::pak_registry_path(&pak),
            out.join(format!("{gone}{CHUNK_ENTRY_SUFFIX}")),
        ] {
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(target: "regia_asset_pipeline", file = %file.display(), "stale chunk file not removed: {e}")
                }
            }
        }
        report.removed.push(gone.clone());
    }
    manifest
        .write_to_dir(out)
        .map_err(|e| ChunkError::Content(e.to_string()))?;
    // Only ids a pak holds: an id the registry assigns but the cook never wrote (a failed or stale
    // cook) would read as "in a mounted chunk" and fall through to a missing cache file. The
    // filter is the members' filter above, so `shared = "duplicate"` homes stay.
    let written =
        |id: &AssetId| type_of.contains_key(id) && cache.join(regia_asset::cooked_file_name(*id)).is_file();
    let (mapped, unwritten): (BTreeMap<AssetId, String>, BTreeMap<AssetId, String>) = a
        .chunk_of
        .iter()
        .map(|(id, c)| (*id, c.clone()))
        .partition(|(id, _)| written(id));
    if !unwritten.is_empty() {
        tracing::warn!(
            target: "regia_asset_pipeline",
            count = unwritten.len(),
            first = %unwritten.keys().next().map(ToString::to_string).unwrap_or_default(),
            "assets assigned to chunks have no cooked file; they are in no pak and no chunk"
        );
    }
    report.unwritten = unwritten.into_keys().collect();
    ChunkMap::from_assignment(&mapped)
        .write_to_dir(out)
        .map_err(|e| ChunkError::Content(e.to_string()))?;
    let text = ron::ser::to_string_pretty(&inputs, regia_core::ron_pretty())
        .map_err(|e| ChunkError::Content(e.to_string()))?;
    std::fs::write(&inputs_path, text)?;
    Ok((manifest, report))
}

/// A `[content]` size key: a positive byte count, or a size with a binary unit (`512M`, `4GiB`).
fn content_size(value: &toml::Value, key: &str) -> Result<u64, ChunkError> {
    let bytes = match value {
        toml::Value::Integer(n) => u64::try_from(*n).ok(),
        toml::Value::String(s) => crate::cook_cache::parse_size(s).ok(),
        _ => None,
    };
    bytes.filter(|b| *b > 0).ok_or_else(|| {
        ChunkError::BadRule(format!(
            "[content] {key} must be a positive size in bytes or with a unit (e.g. \"512M\")"
        ))
    })
}

/// Android store limits checked before packaging (spec 40 § 2.6). The defaults are placeholders:
/// the store changes its published limits, so the check always warns to verify them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AndroidPackLimits {
    /// Most fast-follow and on-demand packs (`[content] android_pack_limit`).
    pub max_packs: usize,
    /// Largest single fast-follow or on-demand pack in bytes (`[content] android_pack_max_size`).
    pub max_pack_bytes: u64,
    /// Largest sum of every chunk the store delivers (install, fast-follow, on-demand) in bytes
    /// (`[content] android_total_max_size`); `external` chunks do not count.
    pub max_total_bytes: u64,
}

impl Default for AndroidPackLimits {
    fn default() -> Self {
        Self {
            max_packs: DEFAULT_ANDROID_PACK_LIMIT,
            max_pack_bytes: DEFAULT_ANDROID_PACK_MAX_BYTES,
            max_total_bytes: DEFAULT_ANDROID_TOTAL_MAX_BYTES,
        }
    }
}

impl ChunkRules {
    /// The Android store limits of these rules (a size cap of 0 means its default).
    #[must_use]
    pub fn android_limits(&self) -> AndroidPackLimits {
        let or = |v: u64, d: u64| if v == 0 { d } else { v };
        AndroidPackLimits {
            max_packs: self.android_pack_limit,
            max_pack_bytes: or(self.android_pack_max_bytes, DEFAULT_ANDROID_PACK_MAX_BYTES),
            max_total_bytes: or(self.android_total_max_bytes, DEFAULT_ANDROID_TOTAL_MAX_BYTES),
        }
    }
}

/// [`check_android_packs`] plus the per-pack and total size caps of `limits` (spec 40 § 2.6). A
/// fast-follow or on-demand pack larger than `max_pack_bytes`, or a sum of every store-delivered
/// chunk (install, fast-follow, on-demand; not `external`) larger than `max_total_bytes`, fails with
/// [`ChunkError::PackSize`] (`pack_limit`) naming the chunks. Returns warnings.
///
/// # Errors
/// [`ChunkError::PackNameCollision`], [`ChunkError::PackLimit`] or [`ChunkError::PackSize`].
pub fn check_android_pack_limits(
    manifest: &ContentManifest,
    limits: &AndroidPackLimits,
) -> Result<Vec<String>, ChunkError> {
    let warnings = check_android_packs_count(manifest, limits.max_packs)?;
    let mut over: Vec<&ChunkEntry> = manifest
        .chunks
        .iter()
        .filter(|c| matches!(c.delivery, Delivery::FastFollow | Delivery::OnDemand))
        .filter(|c| c.size > limits.max_pack_bytes)
        .collect();
    over.sort_by(|a, b| a.name.cmp(&b.name));
    if let Some(first) = over.first() {
        return Err(ChunkError::PackSize {
            scope: "pack",
            bytes: first.size,
            limit: limits.max_pack_bytes,
            chunks: over.iter().map(|c| c.name.clone()).collect(),
        });
    }
    let store: Vec<&ChunkEntry> = manifest
        .chunks
        .iter()
        .filter(|c| c.delivery != Delivery::External)
        .collect();
    let total = store.iter().fold(0u64, |sum, c| sum.saturating_add(c.size));
    if total > limits.max_total_bytes {
        let mut chunks: Vec<String> = store.iter().map(|c| c.name.clone()).collect();
        chunks.sort();
        return Err(ChunkError::PackSize {
            scope: "total",
            bytes: total,
            limit: limits.max_total_bytes,
            chunks,
        });
    }
    Ok(warnings)
}

/// Android store checks before packaging (spec 40 § 2.6): pack names (chunk names with `-` → `_`)
/// must not collide, at most one fast-follow pack (the base bundle is the install-time pack), the
/// pack count stays within `limit`, and the default size caps of [`AndroidPackLimits`] hold
/// ([`check_android_pack_limits`] takes other caps). Returns warnings (count above 40).
///
/// # Errors
/// [`ChunkError::PackNameCollision`], [`ChunkError::PackLimit`] or [`ChunkError::PackSize`].
pub fn check_android_packs(manifest: &ContentManifest, limit: usize) -> Result<Vec<String>, ChunkError> {
    check_android_pack_limits(
        manifest,
        &AndroidPackLimits {
            max_packs: limit,
            ..AndroidPackLimits::default()
        },
    )
}

/// The name, fast-follow and count checks of [`check_android_packs`].
fn check_android_packs_count(manifest: &ContentManifest, limit: usize) -> Result<Vec<String>, ChunkError> {
    let packs: Vec<&ChunkEntry> = manifest
        .chunks
        .iter()
        .filter(|c| matches!(c.delivery, Delivery::FastFollow | Delivery::OnDemand))
        .collect();
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for chunk in &packs {
        if let Some(other) = seen.insert(pack_name(&chunk.name), &chunk.name) {
            return Err(ChunkError::PackNameCollision(
                other.to_owned(),
                chunk.name.clone(),
            ));
        }
    }
    let fast_follow: Vec<String> = packs
        .iter()
        .filter(|c| c.delivery == Delivery::FastFollow)
        .map(|c| c.name.clone())
        .collect();
    if fast_follow.len() > 1 {
        return Err(ChunkError::PackLimit {
            count: fast_follow.len(),
            limit: 1,
            chunks: fast_follow,
        });
    }
    if packs.len() > limit {
        return Err(ChunkError::PackLimit {
            count: packs.len(),
            limit,
            chunks: packs.iter().map(|c| c.name.clone()).collect(),
        });
    }
    let mut warnings = vec![
        "Android asset-pack limits change: verify the pack count and sizes against the store's current published limits"
            .to_owned(),
    ];
    if packs.len() > ANDROID_PACK_WARN {
        warnings.push(format!(
            "{} asset packs (warning above {ANDROID_PACK_WARN})",
            packs.len()
        ));
    }
    Ok(warnings)
}

/// Folds every `<chunk>.chunk.ron` in `dir` onto `manifest` for Android cap measurement.
///
/// The result is for measuring store caps only; do not mount or write it. A chunk the manifest
/// does not list is added as its entry. A chunk the manifest already lists keeps its row, and that
/// row takes the larger of the two sizes and the stricter of the two deliveries (`fast_follow`,
/// then `on_demand`, then `install`, then `external`): the store bundles the published pak, so the
/// cap must not measure a smaller or laxer copy of it. Only `size` and `delivery` change, so
/// `requires` and `mount_order` still mark a frozen base row as frozen. Folding the same
/// directory twice, or two directories in either order, gives the same rows. The chunk being
/// published is dropped later by name, so its replacement is measured once, from the new pak.
///
/// A file that does not parse, names another chunk, records no `base@<build id>`, or (for a new
/// chunk) fails the manifest checks is not a pack the store would mount; the reason is logged and
/// the file is left out of the cap.
pub fn fold_published_dlc_entries(manifest: &mut ContentManifest, dir: &Path) {
    let listed: BTreeSet<String> = manifest.chunks.iter().map(|c| c.name.clone()).collect();
    for warning in manifest.add_dlc_entries(dir) {
        if warning.contains("already listed") {
            continue;
        }
        tracing::warn!(
            target: "regia_asset_pipeline",
            dir = %dir.display(),
            "published DLC entry left out of the Android pack cap: {warning}"
        );
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(String, PathBuf)> = read
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            let stem = name.strip_suffix(CHUNK_ENTRY_SUFFIX)?;
            listed.contains(stem).then(|| (stem.to_owned(), e.path()))
        })
        .collect();
    files.sort();
    for (stem, path) in files {
        // `add_dlc_entries` already logged a file that does not parse or names another chunk.
        let Some(published) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| ron::from_str::<ChunkEntry>(&text).ok())
            .filter(|entry| entry.name == stem)
        else {
            continue;
        };
        if published.base_build().is_none() {
            tracing::warn!(
                target: "regia_asset_pipeline",
                dir = %dir.display(),
                "published DLC entry left out of the Android pack cap: \
                 {stem}{CHUNK_ENTRY_SUFFIX}: records no `{BASE_CHUNK}@<build id>`"
            );
            continue;
        }
        if let Some(row) = manifest.chunks.iter_mut().find(|c| c.name == stem) {
            row.size = row.size.max(published.size);
            if store_cap_weight(published.delivery) > store_cap_weight(row.delivery) {
                row.delivery = published.delivery;
            }
        }
    }
}

/// Orders deliveries by how much of the Android store caps they consume: `fast_follow` counts
/// toward the one-pack fast-follow limit, the pack count, the per-pack size and the total;
/// `on_demand` toward all but the first; `install` toward the total only; `external` toward none.
fn store_cap_weight(delivery: Delivery) -> u8 {
    match delivery {
        Delivery::External => 0,
        Delivery::Install => 1,
        Delivery::OnDemand => 2,
        Delivery::FastFollow => 3,
    }
}

/// Removes a temporary staging or rollback directory on drop so error paths never leak it.
struct StagingDirGuard(PathBuf);

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Publishes staged files from `staging` into `out` transactionally, rolling back any moved
/// targets if a later step fails. `previous` is cleaned up by the caller's [`StagingDirGuard`].
fn publish_staged_dlc_files(out: &Path, previous: &Path, plan: &[(PathBuf, String)]) -> std::io::Result<()> {
    let mut committed: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(plan.len());
    let mut publish_err: Option<std::io::Error> = None;

    for (src, live_name) in plan {
        let dst = out.join(live_name);
        let backed_up = match std::fs::symlink_metadata(&dst) {
            Ok(meta) if meta.is_dir() => {
                publish_err = Some(std::io::Error::other(format!(
                    "{}: target path is a directory",
                    dst.display()
                )));
                break;
            }
            Ok(_) => {
                if let Err(err) = std::fs::create_dir_all(previous) {
                    publish_err = Some(err);
                    break;
                }
                let bak = previous.join(live_name);
                if let Err(err) = std::fs::rename(&dst, &bak) {
                    publish_err = Some(err);
                    break;
                }
                Some(bak)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                publish_err = Some(err);
                break;
            }
        };
        if let Err(err) = std::fs::rename(src, &dst) {
            if let Some(bak) = backed_up {
                let _ = std::fs::rename(&bak, &dst);
            }
            publish_err = Some(err);
            break;
        }
        committed.push((dst, backed_up));
    }

    if let Some(err) = publish_err {
        for (dst, backed_up) in committed.into_iter().rev() {
            let _ = std::fs::remove_file(&dst);
            if let Some(bak) = backed_up {
                let _ = std::fs::rename(&bak, &dst);
            }
        }
        return Err(err);
    }
    Ok(())
}

/// Cooks chunk `dlc` against a frozen base (spec 40 § 2.4): its members are the assets the rules
/// put in `dlc`, minus dependencies the base already has. A direct asset whose id is in the base
/// is [`ChunkError::DlcIdCollision`] unless the rule sets `overrides`. Writes `<dlc>.fpak`,
/// `<dlc>.chunk.ron` (its manifest entry, `requires: ["base@<base build>"]`) and
/// `<dlc>.chunk-map.bin` (its own ids, so the runtime answers `unavailable:<dlc>` for them) into
/// `out`. The runtime reads both files next to the base manifest
/// (`regia_asset::content::ContentManifest::read_from_dir_with_dlc`).
///
/// On Android, store caps count the frozen base manifest's store chunks, every chunk the caller
/// already added to that manifest (published packs from `--against`), and every
/// `<chunk>.chunk.ron` already in `out` ([`fold_published_dlc_entries`]: an entry whose chunk is
/// already listed counts with the larger size and the stricter delivery). The chunk being
/// published is dropped first, so a replacement is measured from the new pak, once.
/// `mount_order` on the written entry is the max among manifest chunks that do not record
/// `base@<build id>` (the frozen base, not a published DLC) plus one. `base@<build id>` on the
/// written entry is the manifest's build id.
///
/// # Errors
/// Collision, unknown chunk, Android store caps exceeded (`pack_limit` / `pack_name_collision`),
/// or a write failure.
pub fn write_dlc(
    cache: &Path,
    out: &Path,
    registry: &AssetRegistry,
    rules: &ChunkRules,
    dlc: &str,
    base: (&ContentManifest, &AssetRegistry),
    opts: &ChunkWriteOptions,
) -> Result<ChunkEntry, ChunkError> {
    let (base_manifest, base_registry) = base;
    let rule = rules
        .rules
        .get(dlc)
        .cloned()
        .ok_or_else(|| ChunkError::NotFound {
            chunk: dlc.to_owned(),
            missing: dlc.to_owned(),
        })?;
    let full = assign(registry, rules, &[])?;
    let mut members: BTreeMap<AssetId, String> = BTreeMap::new();
    for id in full.members(dlc) {
        let in_base = base_registry.by_id(id).is_some();
        let is_direct = matches!(full.reason.get(&id), Some(Reason::Rule { .. }));
        if in_base && is_direct && !rule.overrides {
            return Err(ChunkError::DlcIdCollision {
                chunk: dlc.to_owned(),
                asset: registry
                    .by_id(id)
                    .map_or_else(|| id.to_string(), |e| e.path.clone()),
            });
        }
        if in_base && !is_direct {
            continue; // resolves through the base
        }
        members.insert(id, dlc.to_owned());
    }
    let measured_base = if opts.platform == "android" {
        let mut measured = base_manifest.clone();
        fold_published_dlc_entries(&mut measured, out);
        Some(measured)
    } else {
        None
    };
    let preflight_base = measured_base.as_ref().unwrap_or(base_manifest);
    let only = Assignment {
        chunk_of: members,
        ..Assignment::default()
    };
    let mut dlc_rules = ChunkRules {
        android_pack_limit: rules.android_pack_limit,
        android_pack_max_bytes: rules.android_pack_max_bytes,
        android_total_max_bytes: rules.android_total_max_bytes,
        ..ChunkRules::default()
    };
    let mut dlc_rule = rule.clone();
    dlc_rule.requires.clear();
    dlc_rules.rules.insert(dlc.to_owned(), dlc_rule);
    // A per-call staging directory (pid + counter): two packaging jobs for one DLC must not delete
    // each other's staged files. Both staging and rollback directories are removed on drop.
    static NEXT_STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT_STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let staging = out.join(format!(".{dlc}.{pid}-{n}.staging"));
    let _staging_guard = StagingDirGuard(staging.clone());
    let previous = out.join(format!(".{dlc}.{pid}-{n}.previous"));
    let _previous_guard = StagingDirGuard(previous.clone());

    let (manifest, _) = write_chunks_inner(
        cache,
        &staging,
        &only,
        &dlc_rules,
        opts,
        Some((dlc, preflight_base)),
    )?;
    let mut entry = manifest
        .chunk(dlc)
        .cloned()
        .ok_or_else(|| ChunkError::Content(format!("chunk {dlc} was not written")))?;
    entry.requires = std::iter::once(format!("{BASE_CHUNK}@{}", base_manifest.build_id))
        .chain(rule.requires.iter().filter(|r| r.as_str() != BASE_CHUNK).cloned())
        .collect();
    // Published DLC entries record `base@<build id>`. They must not move this entry's
    // mount position off the frozen base (a caller folds those entries in for the Android cap).
    entry.mount_order = base_manifest
        .chunks
        .iter()
        .filter(|c| c.base_build().is_none())
        .map(|c| c.mount_order)
        .max()
        .unwrap_or(0)
        + 1;
    let text = ron::ser::to_string_pretty(&entry, regia_core::ron_pretty())
        .map_err(|e| ChunkError::Content(e.to_string()))?;
    let entry_name = format!("{dlc}{CHUNK_ENTRY_SUFFIX}");
    // Stage the entry file before publishing so every rename is rolled back together on failure.
    crate::cook_ledger::write_atomic(&staging.join(&entry_name), text.as_bytes())?;

    std::fs::create_dir_all(out)?;
    let mut plan: Vec<(PathBuf, String)> = Vec::with_capacity(4);
    plan.push((staging.join(&entry.file), entry.file.clone()));
    let registry_name = format!("{dlc}{}", regia_asset::registry::PAK_REGISTRY_SUFFIX);
    if staging.join(&registry_name).is_file() {
        plan.push((staging.join(&registry_name), registry_name));
    }
    // The staged map lists only this chunk's members (without it a DLC id has no chunk at
    // runtime).
    let staged_map = staging.join(regia_asset::content::CHUNK_MAP_FILE);
    if staged_map.is_file() {
        plan.push((
            staged_map,
            format!("{dlc}{}", regia_asset::content::DLC_CHUNK_MAP_SUFFIX),
        ));
    }
    // The entry file is published last so a scanner never sees it before its pak and chunk map.
    plan.push((staging.join(&entry_name), entry_name));
    publish_staged_dlc_files(out, &previous, &plan)?;
    Ok(entry)
}

#[cfg(test)]
mod integrity_benchmark {
    use super::*;
    use regia_asset::registry::RegistryEntry;
    use regia_core::id::Guid;

    /// Run separately on reference hardware in release mode; timing is evidence, never a test
    /// synchronization primitive or a timing assertion. The counters are deterministic gates.
    #[test]
    #[ignore = "release benchmark on the N150 and Deck; see the CT-24 report"]
    fn required_edges_100k_500k() {
        const ASSETS: usize = 100_000;
        const EDGES: usize = 5;
        let id = |n: usize| AssetId(Guid::from_u128(n as u128 + 1));
        let registry = AssetRegistry::from_entries((0..ASSETS).map(|n| RegistryEntry {
            id: id(n),
            path: format!("assets/{n:06}.bin"),
            type_path: "regia_asset::CookedData".into(),
            dependencies: (1..=EDGES).map(|d| id((n + d) % ASSETS)).collect(),
            tags: Default::default(),
            size: 0,
        }));
        let shipped = registry.entries().map(|e| e.id).collect();
        let start = std::time::Instant::now();
        let report = check_dependency_integrity(&registry, &[id(0)], &shipped, &BTreeSet::new(), None);
        let micros = start.elapsed().as_micros();
        assert!(report.problems.is_empty());
        assert_eq!(report.visited_assets, ASSETS);
        assert_eq!(report.examined_edges, ASSETS * EDGES);
        assert_eq!(report.tracked_assets, ASSETS);
        assert!(report.peak_queue <= ASSETS);
        eprintln!(
            "content_dependency_integrity: {ASSETS} assets, {} edges, {micros} us, {} parent records, peak queue {}",
            ASSETS * EDGES,
            report.tracked_assets,
            report.peak_queue
        );
    }
}

#[cfg(test)]
mod startup_level_tests {
    use super::startup_level_in;

    #[test]
    fn an_empty_startup_level_names_no_root() {
        assert_eq!(startup_level_in("[project]\nstartup_level = \"\"\n"), None);
        assert_eq!(startup_level_in("[project]\nstartup_level = \"  \"\n"), None);
        assert_eq!(startup_level_in("[project]\nname = \"x\"\n"), None);
        assert_eq!(
            startup_level_in("[project]\nstartup_level = \"levels/a.level.ron\"\n").as_deref(),
            Some("levels/a.level.ron")
        );
    }
}

#[cfg(test)]
mod kib_asset_typed_integrity_tests {
    use super::{
        OPTIONAL_REFERENCE_TAG, REFERENCE_FIELDS_TAG, check_dependency_integrity, optional_references,
    };
    use regia_asset::AssetId;
    use regia_asset::registry::{AssetRegistry, RegistryEntry};
    use regia_core::id::Guid;
    use std::collections::BTreeSet;

    fn id(n: u128) -> AssetId {
        AssetId(Guid::from_u128(n))
    }

    /// KIF-1646: a `field:` token plus a matching `reference_fields` entry makes a missing
    /// registry id optional. A path glob, including `*`, does not. An unmarked missing id and an
    /// unknown root stay `unknown_registry_id`.
    #[test]
    fn kib_asset_typed_integrity_optional_field_hides_only_a_matched_missing_id() {
        let albedo = id(7);
        let unmarked = id(8);
        let materials = id(9);
        let wildcard_dep = id(11);
        let fields = format!("material.albedo={albedo}, mesh={unmarked}, materials.0={materials}");
        let reg = AssetRegistry::from_entries([
            RegistryEntry {
                id: id(1),
                path: "assets/levels/room.level.ron".into(),
                type_path: "regia_asset::CpuMesh".into(),
                dependencies: vec![albedo, unmarked, materials],
                tags: [
                    (OPTIONAL_REFERENCE_TAG.to_owned(), "field:material".into()),
                    (REFERENCE_FIELDS_TAG.to_owned(), fields),
                ]
                .into(),
                size: 0,
            },
            RegistryEntry {
                id: id(2),
                path: "assets/levels/wild.level.ron".into(),
                type_path: "regia_asset::CpuMesh".into(),
                dependencies: vec![wildcard_dep],
                tags: [(OPTIONAL_REFERENCE_TAG.to_owned(), "*".into())].into(),
                size: 0,
            },
        ]);
        let optional = optional_references(&reg);
        assert!(optional.contains(&(id(1), albedo)), "{optional:?}");
        assert!(!optional.contains(&(id(1), unmarked)), "{optional:?}");
        assert!(!optional.contains(&(id(1), materials)), "{optional:?}");
        assert!(!optional.contains(&(id(2), wildcard_dep)), "{optional:?}");

        let shipped = BTreeSet::from([id(1), id(2)]);
        let report = check_dependency_integrity(&reg, &[id(1), id(2), id(99)], &shipped, &optional, None);
        let unknown: BTreeSet<AssetId> = report
            .problems
            .iter()
            .filter(|problem| problem.detail == Some("unknown_registry_id"))
            .map(|problem| problem.target)
            .collect();
        assert!(
            !unknown.contains(&albedo),
            "a field-matched missing id is not unknown_registry_id: {unknown:?}"
        );
        assert!(
            unknown.contains(&unmarked),
            "no reference_fields match stays unknown: {unknown:?}"
        );
        assert!(
            unknown.contains(&materials),
            "materials.0 does not match field:material: {unknown:?}"
        );
        assert!(
            unknown.contains(&wildcard_dep),
            "a path glob cannot hide an unknown id: {unknown:?}"
        );
        assert!(
            unknown.contains(&id(99)),
            "an unknown root stays unknown: {unknown:?}"
        );
        assert_eq!(report.examined_edges, 4, "optional edges are still examined");
    }
}
