// SPDX-License-Identifier: MPL-2.0
//! Reference graph query, reference tree, size map and audit CSV over an [`AssetSet`]
//! (spec 32 § 5, ADR-1668).
//!
//! Everything is a pure function of the set and the query: ordered maps and sorted output only, no clock,
//! no disk. Breadth-first search with a visited set walks the columns, so cycles are safe; the size
//! map's exclusive bytes are the greatest fixed point of "every referrer is a root or exclusive".
//! The treemap that draws a [`SizeMap`] (squarified layout) belongs to the editor.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::asset_graph::{AssetEntry, AssetKind, AssetSet, DependencyGraph};
use crate::lod_classes::glob_match;

/// Most explicit roots of a [`GraphQuery`].
pub const MAX_GRAPH_ROOTS: usize = 64;
/// Most roots when the caller expanded a folder.
pub const MAX_FOLDER_ROOTS: usize = 5_000;
/// Deepest allowed hop count.
pub const MAX_GRAPH_DEPTH: u32 = 8;
/// Largest allowed column width.
pub const MAX_COLUMN_WIDTH: u32 = 500;

/// Errors of the audit queries; each has a stable lowercase code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuditError {
    /// A root is not an asset path or id of the set.
    #[error("`{0}` is not an asset of the set")]
    UnknownAsset(String),
    /// Depth above 8 or width outside 1..=500.
    #[error("{0}")]
    BadDepth(String),
    /// More roots than allowed (or none).
    #[error("{0}")]
    TooManyRoots(String),
    /// A size-map grouping that does not parse.
    #[error("`{0}` is not a size-map grouping; use asset, kind, folder:N or tag:KEY")]
    BadGroup(String),
}

impl AuditError {
    /// Stable lowercase code for the agent protocol and the CLI.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownAsset(_) => "unknown_asset",
            Self::BadDepth(_) => "graph_bad_depth",
            Self::TooManyRoots(_) => "graph_too_many_roots",
            Self::BadGroup(_) => "size_map_bad_group",
        }
    }
}

/// Which side of the roots a column lies on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// Assets that use the roots.
    Referrers,
    /// Assets the roots use.
    Dependencies,
}

impl Side {
    /// Lowercase label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Referrers => "referrers",
            Self::Dependencies => "dependencies",
        }
    }
}

/// The kind of a reference edge; one today.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum EdgeKind {
    /// A hard reference (the asset needs the target to load).
    #[serde(rename = "dep")]
    Hard,
}

impl EdgeKind {
    /// The tag printed in trees and JSON.
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::Hard => "dep",
        }
    }
}

/// How several roots combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Combine {
    /// Expand every root.
    #[default]
    Union,
    /// Keep only what is reachable from every root on that side.
    Intersect,
}

/// A reference graph query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphQuery {
    /// Asset paths or ids (1..=64; up to 5,000 when `folder_expanded`).
    pub roots: Vec<String>,
    /// Union or intersection of several roots.
    pub combine: Combine,
    /// Hops of referrers (0..=8).
    pub referrer_depth: u32,
    /// Hops of dependencies (0..=8).
    pub dependency_depth: u32,
    /// Most nodes listed per column (1..=500).
    pub max_per_column: u32,
    /// Only these kinds (empty: all). Roots are never filtered.
    pub kinds: Vec<AssetKind>,
    /// Only paths matching this glob.
    pub path_glob: Option<String>,
    /// Tag filters, `(key, None)` = key present, `(key, Some(v))` = key equals `v`; all must hold.
    pub tag_filters: Vec<(String, Option<String>)>,
    /// Chunk index per `(side, hop)` column, `(side, hop, page)`; default page 0.
    pub pages: Vec<(Side, u32, u32)>,
    /// The caller expanded a folder, which raises the root cap to 5,000.
    pub folder_expanded: bool,
}

impl Default for GraphQuery {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            combine: Combine::Union,
            referrer_depth: 1,
            dependency_depth: 1,
            max_per_column: 50,
            kinds: Vec::new(),
            path_glob: None,
            tag_filters: Vec::new(),
            pages: Vec::new(),
            folder_expanded: false,
        }
    }
}

/// One column of a [`GraphResult`]: the nodes first reached at one hop on one side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    /// Which side.
    pub side: Side,
    /// Hop distance from the roots (1 = direct).
    pub hop: u32,
    /// The listed nodes (one chunk of the sorted column).
    pub nodes: Vec<String>,
    /// Nodes of this column not listed (the "more" entry).
    pub hidden: usize,
    /// All nodes of the column that passed the filters.
    pub total: usize,
    /// The chunk shown (0-based).
    pub page: u32,
    /// How many chunks the column has.
    pub pages: u32,
}

/// A reference edge `from` uses `to`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edge {
    /// The using asset.
    pub from: String,
    /// The used asset.
    pub to: String,
    /// The kind.
    pub kind: EdgeKind,
}

/// The answer to a [`GraphQuery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphResult {
    /// The resolved root paths, sorted.
    pub roots: Vec<String>,
    /// Columns ordered referrers (far to near) are not reordered: dependencies and referrers, hop ascending.
    pub columns: Vec<Column>,
    /// Edges between the roots and listed nodes, sorted.
    pub edges: Vec<Edge>,
    /// Every kind present in the unfiltered graph, sorted.
    pub types_present: Vec<AssetKind>,
    /// Whether any column hides nodes.
    pub truncated: bool,
    /// Unresolved references of the roots and listed nodes, sorted.
    pub missing: Vec<String>,
}

/// Deterministic work counters for an indexed audit query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditLookupStats {
    /// Index builds triggered by the query (0 when reusing an existing revision index).
    pub index_builds: u64,
    /// Indexed `path` or `id` table probes performed (O(1) each).
    pub asset_lookups: u64,
    /// Graph nodes visited across traversals and exclusive-closure propagation.
    pub node_visits: u64,
    /// Graph edges inspected across traversals and exclusive-closure propagation.
    pub edge_visits: u64,
}

#[derive(Debug, Clone, Copy)]
struct ExpandSpec {
    side: Side,
    depth: u32,
    width: usize,
}

#[derive(Debug, Clone)]
struct IndexedAsset {
    kind: AssetKind,
    /// Cooked bytes [`DependencyGraph::build`] stores: the last duplicate path wins.
    /// Closure sums and size-map bytes use this, matching [`DependencyGraph::own_bytes`].
    own_bytes: u64,
    /// Cooked bytes [`AssetSet::get`] returns: the first duplicate path wins.
    /// The audit CSV `size` column uses this, matching [`audit_csv`].
    listed_bytes: u64,
    tags: BTreeMap<String, String>,
}

/// Computes a deterministic BLAKE3 fingerprint of an [`AssetSet`] so revision caches can detect
/// set mutations even when a caller does not track an explicit revision counter.
#[must_use]
pub fn asset_set_fingerprint(set: &AssetSet) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    let hash_str = |h: &mut blake3::Hasher, s: &str| {
        h.update(&(s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    hasher.update(&(set.assets.len() as u64).to_le_bytes());
    for asset in &set.assets {
        hash_str(&mut hasher, &asset.path);
        hash_str(&mut hasher, asset.kind.label());
        match &asset.id {
            Some(id) => {
                hasher.update(&[1]);
                hash_str(&mut hasher, id);
            }
            None => {
                hasher.update(&[0]);
            }
        }
        hasher.update(&asset.cooked_bytes.to_le_bytes());
        hasher.update(&(asset.references.len() as u64).to_le_bytes());
        for reference in &asset.references {
            hash_str(&mut hasher, reference);
        }
        hasher.update(&(asset.tags.len() as u64).to_le_bytes());
        for (k, v) in &asset.tags {
            hash_str(&mut hasher, k);
            hash_str(&mut hasher, v);
        }
    }
    *hasher.finalize().as_bytes()
}

/// Per-revision indexed view of an [`AssetSet`] and its dependency graph.
///
/// Nodes are assigned dense indices in sorted path order, with O(1) `path` and `id` lookup tables
/// and sorted dense adjacency lists. Reusing one `AuditIndex` across repeated graph queries, size
/// maps, reference trees and CSV exports for the same revision avoids rebuilding the graph and
/// eliminates linear asset scans.
#[derive(Debug, Clone)]
pub struct AuditIndex {
    revision: u64,
    fingerprint: [u8; 32],
    paths: Vec<String>,
    meta: Vec<IndexedAsset>,
    by_path: HashMap<String, usize>,
    by_id: HashMap<String, usize>,
    forward: Vec<Vec<usize>>,
    reverse: Vec<Vec<usize>>,
    missing: Vec<Vec<String>>,
    types_present: Vec<AssetKind>,
}

impl AuditIndex {
    /// Builds an indexed audit view of `set` tagged with `revision`.
    #[must_use]
    pub fn build(set: &AssetSet, revision: u64) -> Self {
        let _span =
            tracing::debug_span!("asset_audit_index_build", assets = set.assets.len(), revision).entered();
        let fingerprint = asset_set_fingerprint(set);

        // Node identity, kind and tags follow the first entry, matching `AssetSet::get`.
        // Cooked sizes are stored separately: the graph keeps the last duplicate.
        let mut first_by_path: BTreeMap<&str, usize> = BTreeMap::new();
        let mut types_present: BTreeSet<AssetKind> = BTreeSet::new();
        for (idx, asset) in set.assets.iter().enumerate() {
            first_by_path.entry(asset.path.as_str()).or_insert(idx);
            types_present.insert(asset.kind);
        }

        let n = first_by_path.len();
        let mut paths = Vec::with_capacity(n);
        let mut meta = Vec::with_capacity(n);
        let mut by_path = HashMap::with_capacity(n);
        // `DependencyGraph::build` stores `own_bytes` from the last entry on duplicate paths.
        // `AssetSet::get` (and the CSV `size` column) keeps the first entry. Record both.
        let mut first_cooked: HashMap<&str, u64> = HashMap::with_capacity(n);
        let mut last_cooked: HashMap<&str, u64> = HashMap::with_capacity(n);
        for asset in &set.assets {
            first_cooked
                .entry(asset.path.as_str())
                .or_insert(asset.cooked_bytes);
            last_cooked.insert(asset.path.as_str(), asset.cooked_bytes);
        }

        for (node_id, (path, first_idx)) in first_by_path.into_iter().enumerate() {
            let entry = &set.assets[first_idx];
            paths.push(path.to_owned());
            meta.push(IndexedAsset {
                kind: entry.kind,
                own_bytes: last_cooked.get(path).copied().unwrap_or(entry.cooked_bytes),
                listed_bytes: first_cooked.get(path).copied().unwrap_or(entry.cooked_bytes),
                tags: entry.tags.clone(),
            });
            by_path.insert(path.to_owned(), node_id);
        }

        let mut by_id = HashMap::new();
        for asset in &set.assets {
            if let Some(id) = asset.id.as_deref()
                && let Some(&node_id) = by_path.get(asset.path.as_str())
            {
                by_id.entry(id.to_owned()).or_insert(node_id);
            }
        }

        let mut forward: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut reverse: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut missing: Vec<Vec<String>> = vec![Vec::new(); n];
        for asset in &set.assets {
            let Some(&from_id) = by_path.get(asset.path.as_str()) else {
                continue;
            };
            for target in &asset.references {
                if target == &asset.path {
                    continue;
                }
                if let Some(&to_id) = by_path.get(target.as_str()) {
                    forward[from_id].push(to_id);
                    reverse[to_id].push(from_id);
                } else {
                    missing[from_id].push(target.clone());
                }
            }
        }
        for adj in &mut forward {
            adj.sort_unstable();
            adj.dedup();
        }
        for adj in &mut reverse {
            adj.sort_unstable();
            adj.dedup();
        }
        for miss in &mut missing {
            miss.sort();
            miss.dedup();
        }

        Self {
            revision,
            fingerprint,
            paths,
            meta,
            by_path,
            by_id,
            forward,
            reverse,
            missing,
            types_present: types_present.into_iter().collect(),
        }
    }

    /// Revision tag this index was built for.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Deterministic BLAKE3 fingerprint of the indexed set.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    /// Whether `set` has the exact same fingerprint as this index.
    #[must_use]
    pub fn matches_set(&self, set: &AssetSet) -> bool {
        asset_set_fingerprint(set) == self.fingerprint
    }

    /// Number of unique assets indexed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Whether the index has no assets.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Whether `path` is an asset path in this index (O(1)).
    #[must_use]
    pub fn contains_path(&self, path: &str) -> bool {
        self.by_path.contains_key(path)
    }

    /// Resolves a path or asset id to the indexed path in O(1).
    #[must_use]
    pub fn resolve(&self, name: &str) -> Option<&str> {
        let node = self.resolve_id(name)?;
        Some(self.paths[node].as_str())
    }

    fn resolve_id(&self, name: &str) -> Option<usize> {
        self.by_path
            .get(name)
            .copied()
            .or_else(|| self.by_id.get(name).copied())
    }

    fn resolve_id_counted(&self, name: &str, stats: &mut AuditLookupStats) -> Option<usize> {
        stats.asset_lookups += 1;
        self.resolve_id(name)
    }

    fn filter_accepts_id(&self, query: &GraphQuery, node: usize, stats: &mut AuditLookupStats) -> bool {
        stats.asset_lookups += 1;
        let asset = &self.meta[node];
        if !query.kinds.is_empty() && !query.kinds.contains(&asset.kind) {
            return false;
        }
        if let Some(g) = &query.path_glob
            && !glob_match(g, &self.paths[node])
        {
            return false;
        }
        query
            .tag_filters
            .iter()
            .all(|(k, v)| match (asset.tags.get(k), v) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(have), Some(want)) => have == want,
            })
    }

    /// Whether `path` passes `query`'s type, path and tag filters using O(1) indexed lookup.
    #[must_use]
    pub fn filter_accepts(&self, query: &GraphQuery, path: &str) -> bool {
        let Some(&node) = self.by_path.get(path) else {
            return false;
        };
        let mut stats = AuditLookupStats::default();
        self.filter_accepts_id(query, node, &mut stats)
    }

    fn expand_ids(
        &self,
        roots: &[usize],
        spec: ExpandSpec,
        allow: &mut dyn FnMut(usize, &mut AuditLookupStats) -> bool,
        page_of: &dyn Fn(u32) -> u32,
        stats: &mut AuditLookupStats,
    ) -> (Vec<Column>, BTreeSet<(usize, usize)>) {
        let ExpandSpec { side, depth, width } = spec;
        let n = self.paths.len();
        let mut is_root = vec![false; n];
        let mut seen = vec![false; n];
        for &r in roots {
            is_root[r] = true;
            seen[r] = true;
        }
        let mut frontier: Vec<usize> = roots.to_vec();
        let mut columns = Vec::new();
        let mut edges: BTreeSet<(usize, usize)> = BTreeSet::new();
        let mut in_candidates = vec![false; n];
        let mut in_shown = vec![false; n];

        for hop in 1..=depth {
            let mut candidates: Vec<usize> = Vec::new();
            let mut pending: Vec<(usize, usize)> = Vec::new();
            for &node in &frontier {
                stats.node_visits += 1;
                let adj = match side {
                    Side::Dependencies => &self.forward[node],
                    Side::Referrers => &self.reverse[node],
                };
                for &nbr in adj {
                    stats.edge_visits += 1;
                    if is_root[nbr] {
                        pending.push((node, nbr));
                    } else if allow(nbr, stats) {
                        pending.push((node, nbr));
                        if !seen[nbr] && !in_candidates[nbr] {
                            in_candidates[nbr] = true;
                            candidates.push(nbr);
                        }
                    }
                }
            }
            for &c in &candidates {
                in_candidates[c] = false;
            }
            candidates.sort_unstable();
            let total = candidates.len();
            let pages = if total == 0 {
                0
            } else {
                total.div_ceil(width) as u32
            };
            let page = page_of(hop).min(pages.saturating_sub(1));
            let start = (page as usize).saturating_mul(width);
            let end = start.saturating_add(width).min(total);
            let shown_ids: Vec<usize> = if start < total {
                candidates[start..end].to_vec()
            } else {
                Vec::new()
            };
            for &s in &shown_ids {
                in_shown[s] = true;
            }
            for (from, to) in pending {
                if in_shown[to] || is_root[to] || seen[to] {
                    let pair = match side {
                        Side::Dependencies => (from, to),
                        Side::Referrers => (to, from),
                    };
                    edges.insert(pair);
                }
            }
            for &s in &shown_ids {
                in_shown[s] = false;
                seen[s] = true;
            }
            if total > 0 {
                let shown_paths: Vec<String> = shown_ids.iter().map(|&id| self.paths[id].clone()).collect();
                columns.push(Column {
                    side,
                    hop,
                    hidden: total - shown_ids.len(),
                    nodes: shown_paths,
                    total,
                    page,
                    pages,
                });
            }
            frontier = shown_ids;
            if frontier.is_empty() {
                break;
            }
        }
        (columns, edges)
    }

    /// Runs a reference graph query against this revision index (spec 32 § 5.1).
    ///
    /// # Errors
    ///
    /// [`AuditError`] for an unknown root, a depth above 8, a width outside 1..=500 or too many roots.
    pub fn graph_query(&self, query: &GraphQuery) -> Result<GraphResult, AuditError> {
        self.graph_query_counted(query).map(|(r, _)| r)
    }

    /// Runs [`Self::graph_query`] and returns deterministic lookup/traversal counters.
    ///
    /// # Errors
    ///
    /// Same as [`Self::graph_query`].
    pub fn graph_query_counted(
        &self,
        query: &GraphQuery,
    ) -> Result<(GraphResult, AuditLookupStats), AuditError> {
        let _span = tracing::debug_span!("asset_graph_query", roots = query.roots.len()).entered();
        let mut stats = AuditLookupStats::default();
        validate_graph_query(query)?;

        let mut root_ids: Vec<usize> = Vec::with_capacity(query.roots.len());
        let mut seen_roots = HashSet::with_capacity(query.roots.len());
        for r in &query.roots {
            let node = self
                .resolve_id_counted(r, &mut stats)
                .ok_or_else(|| AuditError::UnknownAsset(r.clone()))?;
            if seen_roots.insert(node) {
                root_ids.push(node);
            }
        }
        root_ids.sort_unstable();

        let width = query.max_per_column as usize;
        let mut columns = Vec::new();
        let mut edge_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
        let n = self.paths.len();

        for (side, depth) in [
            (Side::Dependencies, query.dependency_depth),
            (Side::Referrers, query.referrer_depth),
        ] {
            let page_of = |hop: u32| {
                query
                    .pages
                    .iter()
                    .find(|(s, h, _)| *s == side && *h == hop)
                    .map_or(0, |(_, _, p)| *p)
            };
            let intersect = query.combine == Combine::Intersect && root_ids.len() > 1;
            let common: Option<Vec<bool>> = if intersect {
                let mut counts = vec![0usize; n];
                for &r in &root_ids {
                    let mut reached = self.reachable_filtered_ids(r, side, depth, query, &mut stats);
                    for id in reached.drain(..) {
                        counts[id] += 1;
                    }
                }
                let needed = root_ids.len();
                Some(counts.into_iter().map(|c| c == needed).collect())
            } else {
                None
            };
            let mut allow = |node: usize, st: &mut AuditLookupStats| {
                self.filter_accepts_id(query, node, st) && common.as_ref().is_none_or(|c| c[node])
            };
            let (cols, es) = self.expand_ids(
                &root_ids,
                ExpandSpec { side, depth, width },
                &mut allow,
                &page_of,
                &mut stats,
            );
            columns.extend(cols);
            edge_pairs.extend(es);
        }

        let mut listed = vec![false; n];
        for &r in &root_ids {
            listed[r] = true;
        }
        for col in &columns {
            for p in &col.nodes {
                if let Some(&id) = self.by_path.get(p.as_str()) {
                    listed[id] = true;
                }
            }
        }

        let edges: Vec<Edge> = edge_pairs
            .into_iter()
            .filter(|(from, to)| listed[*from] && listed[*to])
            .map(|(from, to)| Edge {
                from: self.paths[from].clone(),
                to: self.paths[to].clone(),
                kind: EdgeKind::Hard,
            })
            .collect();

        let mut missing: BTreeSet<String> = BTreeSet::new();
        for (id, &is_listed) in listed.iter().enumerate() {
            if is_listed {
                for m in &self.missing[id] {
                    missing.insert(m.clone());
                }
            }
        }

        let truncated = columns.iter().any(|c| c.hidden > 0);
        let roots = root_ids.into_iter().map(|id| self.paths[id].clone()).collect();
        Ok((
            GraphResult {
                roots,
                columns,
                edges,
                types_present: self.types_present.clone(),
                truncated,
                missing: missing.into_iter().collect(),
            },
            stats,
        ))
    }

    fn reachable_filtered_ids(
        &self,
        root: usize,
        side: Side,
        depth: u32,
        query: &GraphQuery,
        stats: &mut AuditLookupStats,
    ) -> Vec<usize> {
        let n = self.paths.len();
        let mut seen = vec![false; n];
        seen[root] = true;
        let mut frontier = vec![root];
        let mut out = Vec::new();
        for _ in 1..=depth {
            let mut next = Vec::new();
            for &node in &frontier {
                stats.node_visits += 1;
                let adj = match side {
                    Side::Dependencies => &self.forward[node],
                    Side::Referrers => &self.reverse[node],
                };
                for &nbr in adj {
                    stats.edge_visits += 1;
                    if !seen[nbr] && self.filter_accepts_id(query, nbr, stats) {
                        seen[nbr] = true;
                        next.push(nbr);
                        out.push(nbr);
                    }
                }
            }
            frontier = next;
            if frontier.is_empty() {
                break;
            }
        }
        out
    }

    fn closure_ids(
        &self,
        root_ids: &[usize],
        stats: &mut AuditLookupStats,
    ) -> (Vec<usize>, Vec<bool>, Vec<bool>) {
        let n = self.paths.len();
        let mut in_members = vec![false; n];
        let mut is_root = vec![false; n];
        let mut members = Vec::new();
        let mut queue = VecDeque::new();
        for &r in root_ids {
            is_root[r] = true;
            if !in_members[r] {
                in_members[r] = true;
                members.push(r);
                queue.push_back(r);
            }
        }
        while let Some(u) = queue.pop_front() {
            stats.node_visits += 1;
            for &v in &self.forward[u] {
                stats.edge_visits += 1;
                if !in_members[v] {
                    in_members[v] = true;
                    members.push(v);
                    queue.push_back(v);
                }
            }
        }

        // Greatest fixed point of "every referrer is a root or exclusive" in O(|M| + |E_M|):
        // seed with every non-root member that has a referrer outside `members`, then propagate
        // non-exclusivity forward along dependency edges.
        let mut is_exclusive = vec![false; n];
        let mut non_exclusive_queue = VecDeque::new();
        for &m in &members {
            if is_root[m] {
                continue;
            }
            stats.node_visits += 1;
            let mut has_outside = false;
            for &r in &self.reverse[m] {
                stats.edge_visits += 1;
                if !in_members[r] {
                    has_outside = true;
                    break;
                }
            }
            if has_outside {
                non_exclusive_queue.push_back(m);
            } else {
                is_exclusive[m] = true;
            }
        }
        while let Some(u) = non_exclusive_queue.pop_front() {
            stats.node_visits += 1;
            for &v in &self.forward[u] {
                stats.edge_visits += 1;
                if is_exclusive[v] {
                    is_exclusive[v] = false;
                    non_exclusive_queue.push_back(v);
                }
            }
        }

        (members, is_exclusive, is_root)
    }

    fn group_name_id(&self, node: usize, by: &GroupBy, stats: &mut AuditLookupStats) -> String {
        stats.asset_lookups += 1;
        let path = self.paths[node].as_str();
        let asset = &self.meta[node];
        match by {
            GroupBy::Asset => path.to_owned(),
            GroupBy::Kind => asset.kind.label().to_owned(),
            GroupBy::Folder(n) => folder_group(path, *n),
            GroupBy::Tag(k) => asset.tags.get(k).cloned().unwrap_or_else(|| "(none)".to_owned()),
        }
    }

    /// Builds the size map of the closure of `query.roots` using this revision index.
    ///
    /// # Errors
    ///
    /// [`AuditError::UnknownAsset`] for a root not in the index, [`AuditError::TooManyRoots`] for none.
    pub fn size_map(&self, query: &SizeMapQuery) -> Result<SizeMap, AuditError> {
        self.size_map_counted(query).map(|(m, _)| m)
    }

    /// Runs [`Self::size_map`] and returns deterministic lookup/traversal counters.
    ///
    /// # Errors
    ///
    /// Same as [`Self::size_map`].
    pub fn size_map_counted(&self, query: &SizeMapQuery) -> Result<(SizeMap, AuditLookupStats), AuditError> {
        let _span = tracing::debug_span!("asset_size_map", roots = query.roots.len()).entered();
        let mut stats = AuditLookupStats::default();
        if query.roots.is_empty() {
            return Err(AuditError::TooManyRoots("at least one root is required".into()));
        }
        let mut root_ids = Vec::with_capacity(query.roots.len());
        let mut seen_roots = HashSet::with_capacity(query.roots.len());
        for r in &query.roots {
            let node = self
                .resolve_id_counted(r, &mut stats)
                .ok_or_else(|| AuditError::UnknownAsset(r.clone()))?;
            if seen_roots.insert(node) {
                root_ids.push(node);
            }
        }
        let (members, is_exclusive, is_root) = self.closure_ids(&root_ids, &mut stats);
        let mut rows: BTreeMap<String, SizeRow> = BTreeMap::new();
        let mut total = 0u64;
        let mut roots_bytes = 0u64;
        let mut shared = 0u64;
        let mut exclusive_total = 0u64;
        let mut missing: BTreeSet<String> = BTreeSet::new();
        for &m in &members {
            let b = self.meta[m].own_bytes;
            total = total.saturating_add(b);
            for miss in &self.missing[m] {
                missing.insert(miss.clone());
            }
            let row = rows
                .entry(self.group_name_id(m, &query.group_by, &mut stats))
                .or_insert_with_key(|k| SizeRow {
                    name: k.clone(),
                    assets: 0,
                    bytes: 0,
                    exclusive_bytes: 0,
                    shared_bytes: 0,
                });
            row.assets += 1;
            row.bytes = row.bytes.saturating_add(b);
            if is_root[m] {
                roots_bytes = roots_bytes.saturating_add(b);
            } else if is_exclusive[m] {
                row.exclusive_bytes = row.exclusive_bytes.saturating_add(b);
                exclusive_total = exclusive_total.saturating_add(b);
            } else {
                row.shared_bytes = row.shared_bytes.saturating_add(b);
                shared = shared.saturating_add(b);
            }
        }
        let rows = finalize_size_rows(rows, &query.group_by, query.top);
        Ok((
            SizeMap {
                closure_assets: members.len() as u64,
                total_bytes: total,
                roots_bytes,
                shared_bytes: shared,
                exclusive_bytes: exclusive_total,
                rows,
                missing: missing.into_iter().collect(),
            },
            stats,
        ))
    }

    /// Prints the indented reference tree of `root` on `side` using this revision index.
    ///
    /// # Errors
    ///
    /// [`AuditError::UnknownAsset`] when `root` is not in the index, [`AuditError::BadDepth`] for a depth over 64.
    pub fn reference_tree(
        &self,
        root: &str,
        side: Side,
        max_depth: u32,
        max_nodes: usize,
        include_sub_assets: bool,
    ) -> Result<TreeResult, AuditError> {
        let root_id = self
            .resolve_id(root)
            .ok_or_else(|| AuditError::UnknownAsset(root.to_owned()))?;
        if max_depth > 64 {
            return Err(AuditError::BadDepth("max_depth is at most 64".into()));
        }
        struct Walk<'a> {
            index: &'a AuditIndex,
            side: Side,
            max_depth: u32,
            max_nodes: usize,
            sub: bool,
            out: String,
            nodes: usize,
            truncated: bool,
            on_chain: Vec<bool>,
        }
        impl Walk<'_> {
            fn visit(&mut self, node: usize, depth: u32) {
                if depth >= self.max_depth {
                    return;
                }
                let children = match self.side {
                    Side::Dependencies => &self.index.forward[node],
                    Side::Referrers => &self.index.reverse[node],
                };
                for &child in children {
                    let path = self.index.paths[child].as_str();
                    if !self.sub && path.contains('#') {
                        continue;
                    }
                    if self.nodes >= self.max_nodes {
                        self.truncated = true;
                        return;
                    }
                    self.nodes += 1;
                    let indent = "  ".repeat(depth as usize + 1);
                    let cycle = self.on_chain[child];
                    self.out.push_str(&format!(
                        "{indent}{} {path}{}\n",
                        EdgeKind::Hard.tag(),
                        if cycle { " (cycle)" } else { "" }
                    ));
                    if !cycle {
                        self.on_chain[child] = true;
                        self.visit(child, depth + 1);
                        self.on_chain[child] = false;
                        if self.truncated {
                            return;
                        }
                    }
                }
            }
        }
        let mut on_chain = vec![false; self.paths.len()];
        on_chain[root_id] = true;
        let mut walk = Walk {
            index: self,
            side,
            max_depth,
            max_nodes,
            sub: include_sub_assets,
            out: format!("{}\n", self.paths[root_id]),
            nodes: 0,
            truncated: false,
            on_chain,
        };
        walk.visit(root_id, 0);
        if walk.truncated {
            walk.out.push_str("(truncated)\n");
        }
        Ok(TreeResult {
            text: walk.out,
            nodes: walk.nodes,
            truncated: walk.truncated,
        })
    }

    /// Exports the RFC 4180 audit CSV for `selection` (empty: every asset), sorted by path.
    #[must_use]
    pub fn audit_csv(&self, selection: &[String]) -> String {
        self.audit_csv_counted(selection).0
    }

    /// Runs [`Self::audit_csv`] and returns deterministic lookup/traversal counters.
    #[must_use]
    pub fn audit_csv_counted(&self, selection: &[String]) -> (String, AuditLookupStats) {
        let mut stats = AuditLookupStats::default();
        let mut selected_ids: Vec<usize> = if selection.is_empty() {
            (0..self.paths.len()).collect()
        } else {
            let mut ids: Vec<usize> = selection
                .iter()
                .filter_map(|s| self.resolve_id_counted(s, &mut stats))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        selected_ids.sort_unstable();
        let mut records: Vec<Vec<String>> = vec![AUDIT_CSV_HEADER.iter().map(|s| (*s).to_owned()).collect()];
        for node in selected_ids {
            stats.asset_lookups += 1;
            let asset = &self.meta[node];
            let (members, is_exclusive, _) = self.closure_ids(&[node], &mut stats);
            let mut closure_bytes = 0u64;
            let mut exclusive_bytes = 0u64;
            for &m in &members {
                let b = self.meta[m].own_bytes;
                closure_bytes = closure_bytes.saturating_add(b);
                if is_exclusive[m] {
                    exclusive_bytes = exclusive_bytes.saturating_add(b);
                }
            }
            let tags = asset
                .tags
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(";");
            records.push(vec![
                self.paths[node].clone(),
                asset.kind.label().to_owned(),
                asset.listed_bytes.to_string(),
                self.forward[node].len().to_string(),
                self.reverse[node].len().to_string(),
                members.len().to_string(),
                closure_bytes.to_string(),
                exclusive_bytes.to_string(),
                tags,
            ]);
        }
        (regia_asset::csv::to_string(&records), stats)
    }
}

/// Revision-keyed cache holding one [`AuditIndex`] at a time so repeated queries on an unchanged
/// asset set reuse the indexed graph without rebuilding.
#[derive(Debug, Clone, Default)]
pub struct AuditIndexCache {
    cached: Option<Arc<AuditIndex>>,
    next_auto_revision: u64,
    builds: u64,
}

impl AuditIndexCache {
    /// Returns the cached [`AuditIndex`] when its revision equals `revision`, else builds and
    /// caches a new index for `set` at `revision`.
    pub fn get_or_build(&mut self, set: &AssetSet, revision: u64) -> Arc<AuditIndex> {
        if let Some(existing) = &self.cached
            && existing.revision() == revision
        {
            return Arc::clone(existing);
        }
        let built = Arc::new(AuditIndex::build(set, revision));
        self.builds += 1;
        self.cached = Some(Arc::clone(&built));
        built
    }

    /// Returns the cached [`AuditIndex`] when `set` matches its deterministic content fingerprint,
    /// else advances an internal revision and rebuilds.
    pub fn get_or_build_for_set(&mut self, set: &AssetSet) -> Arc<AuditIndex> {
        let fp = asset_set_fingerprint(set);
        if let Some(existing) = &self.cached
            && existing.fingerprint() == fp
        {
            return Arc::clone(existing);
        }
        self.next_auto_revision = self.next_auto_revision.wrapping_add(1);
        let built = Arc::new(AuditIndex::build(set, self.next_auto_revision));
        self.builds += 1;
        self.cached = Some(Arc::clone(&built));
        built
    }

    /// How many times this cache built an [`AuditIndex`].
    #[must_use]
    pub fn builds(&self) -> u64 {
        self.builds
    }
}

/// O(1) borrowed lookup tables over an [`AssetSet`], preserving first-entry-wins semantics.
struct SetLookup<'a> {
    by_path: HashMap<&'a str, &'a AssetEntry>,
    by_id: HashMap<&'a str, &'a AssetEntry>,
}

impl<'a> SetLookup<'a> {
    fn build(set: &'a AssetSet) -> Self {
        let mut by_path = HashMap::with_capacity(set.assets.len());
        let mut by_id = HashMap::new();
        for asset in &set.assets {
            by_path.entry(asset.path.as_str()).or_insert(asset);
            if let Some(id) = asset.id.as_deref() {
                by_id.entry(id).or_insert(asset);
            }
        }
        Self { by_path, by_id }
    }

    fn get(&self, path: &str) -> Option<&'a AssetEntry> {
        self.by_path.get(path).copied()
    }

    fn resolve(&self, name: &str) -> Option<&'a str> {
        self.by_path
            .get(name)
            .or_else(|| self.by_id.get(name))
            .map(|a| a.path.as_str())
    }
}

fn validate_graph_query(query: &GraphQuery) -> Result<(), AuditError> {
    let cap = if query.folder_expanded {
        MAX_FOLDER_ROOTS
    } else {
        MAX_GRAPH_ROOTS
    };
    if query.roots.is_empty() {
        return Err(AuditError::TooManyRoots("at least one root is required".into()));
    }
    if query.roots.len() > cap {
        return Err(AuditError::TooManyRoots(format!(
            "{} roots given; the limit is {cap}",
            query.roots.len()
        )));
    }
    if query.referrer_depth > MAX_GRAPH_DEPTH || query.dependency_depth > MAX_GRAPH_DEPTH {
        return Err(AuditError::BadDepth(format!(
            "depth is at most {MAX_GRAPH_DEPTH}"
        )));
    }
    if query.max_per_column == 0 || query.max_per_column > MAX_COLUMN_WIDTH {
        return Err(AuditError::BadDepth(format!(
            "max_per_column must be 1..={MAX_COLUMN_WIDTH}"
        )));
    }
    Ok(())
}

fn asset_passes_filter(asset: &AssetEntry, query: &GraphQuery) -> bool {
    if !query.kinds.is_empty() && !query.kinds.contains(&asset.kind) {
        return false;
    }
    if let Some(g) = &query.path_glob
        && !glob_match(g, &asset.path)
    {
        return false;
    }
    query
        .tag_filters
        .iter()
        .all(|(k, v)| match (asset.tags.get(k), v) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(have), Some(want)) => have == want,
        })
}

struct Filter<'a> {
    lookup: &'a SetLookup<'a>,
    query: &'a GraphQuery,
}

impl Filter<'_> {
    fn accepts(&self, path: &str) -> bool {
        let Some(asset) = self.lookup.get(path) else {
            return false;
        };
        asset_passes_filter(asset, self.query)
    }
}

/// Whether `path` passes `query`'s type, path and tag filters (the filters [`graph_query`]
/// applies to every non-root node). An asset not in `set` never passes.
#[must_use]
pub fn graph_filter_accepts(set: &AssetSet, query: &GraphQuery, path: &str) -> bool {
    let Some(asset) = set.get(path) else {
        return false;
    };
    asset_passes_filter(asset, query)
}

/// Hop-by-hop expansion on one side. `allow` limits which non-root nodes may appear; `page_of`
/// picks the chunk of each column; only listed nodes are expanded further.
fn expand(
    graph: &DependencyGraph,
    roots: &[String],
    side: Side,
    depth: u32,
    width: usize,
    allow: &dyn Fn(&str) -> bool,
    page_of: &dyn Fn(u32) -> u32,
) -> (Vec<Column>, BTreeSet<Edge>) {
    let neighbors = |p: &str| match side {
        Side::Dependencies => graph.dependencies_set(p),
        Side::Referrers => graph.referrers_set(p),
    };
    let root_set: HashSet<&str> = roots.iter().map(String::as_str).collect();
    let mut seen: HashSet<String> = roots.iter().cloned().collect();
    let mut frontier: Vec<String> = roots.to_vec();
    let mut columns = Vec::new();
    let mut edges = BTreeSet::new();
    for hop in 1..=depth {
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        let mut pending: Vec<(String, String)> = Vec::new();
        for node in &frontier {
            let Some(nbrs) = neighbors(node) else {
                continue;
            };
            for n in nbrs {
                if root_set.contains(n.as_str()) {
                    // An edge back to a root is real; the root is already listed.
                    pending.push((node.clone(), n.clone()));
                } else if allow(n) {
                    pending.push((node.clone(), n.clone()));
                    if !seen.contains(n.as_str()) {
                        candidates.insert(n.clone());
                    }
                }
            }
        }
        let all: Vec<String> = candidates.into_iter().collect();
        let total = all.len();
        let pages = if total == 0 {
            0
        } else {
            total.div_ceil(width) as u32
        };
        let page = page_of(hop).min(pages.saturating_sub(1));
        let start = (page as usize).saturating_mul(width);
        let shown: Vec<String> = all.iter().skip(start).take(width).cloned().collect();
        let shown_set: HashSet<&str> = shown.iter().map(String::as_str).collect();
        for (from, to) in pending {
            if shown_set.contains(to.as_str()) || root_set.contains(to.as_str()) || seen.contains(to.as_str())
            {
                edges.insert(edge(side, &from, &to));
            }
        }
        for s in &shown {
            seen.insert(s.clone());
        }
        if total > 0 {
            columns.push(Column {
                side,
                hop,
                hidden: total - shown.len(),
                nodes: shown.clone(),
                total,
                page,
                pages,
            });
        }
        frontier = shown;
        if frontier.is_empty() {
            break;
        }
    }
    (columns, edges)
}

fn edge(side: Side, node: &str, neighbor: &str) -> Edge {
    match side {
        Side::Dependencies => Edge {
            from: node.to_owned(),
            to: neighbor.to_owned(),
            kind: EdgeKind::Hard,
        },
        Side::Referrers => Edge {
            from: neighbor.to_owned(),
            to: node.to_owned(),
            kind: EdgeKind::Hard,
        },
    }
}

/// Run a reference graph query (spec 32 § 5.1).
///
/// # Errors
///
/// [`AuditError`] for an unknown root, a depth above 8, a width outside 1..=500 or too many roots.
pub fn graph_query(
    set: &AssetSet,
    graph: &DependencyGraph,
    query: &GraphQuery,
) -> Result<GraphResult, AuditError> {
    let _span = tracing::debug_span!("asset_graph_query", roots = query.roots.len()).entered();
    validate_graph_query(query)?;
    let lookup = SetLookup::build(set);
    let mut roots: Vec<String> = Vec::with_capacity(query.roots.len());
    let mut seen_roots: HashSet<&str> = HashSet::with_capacity(query.roots.len());
    for r in &query.roots {
        let path = lookup
            .resolve(r)
            .ok_or_else(|| AuditError::UnknownAsset(r.clone()))?;
        if seen_roots.insert(path) {
            roots.push(path.to_owned());
        }
    }
    roots.sort();
    let filter = Filter {
        lookup: &lookup,
        query,
    };
    let width = query.max_per_column as usize;
    let mut columns = Vec::new();
    let mut edges: BTreeSet<Edge> = BTreeSet::new();
    for (side, depth) in [
        (Side::Dependencies, query.dependency_depth),
        (Side::Referrers, query.referrer_depth),
    ] {
        let page_of = |hop: u32| {
            query
                .pages
                .iter()
                .find(|(s, h, _)| *s == side && *h == hop)
                .map_or(0, |(_, _, p)| *p)
        };
        let intersect = query.combine == Combine::Intersect && roots.len() > 1;
        let common: Option<HashSet<String>> = if intersect {
            // Per root, everything it reaches on this side; keep what all roots reach.
            let mut sets = roots.iter().map(|r| {
                let (cols, _) = expand(
                    graph,
                    std::slice::from_ref(r),
                    side,
                    depth,
                    usize::MAX / 2,
                    &|p| filter.accepts(p),
                    &|_| 0,
                );
                cols.into_iter()
                    .flat_map(|c| c.nodes)
                    .collect::<HashSet<String>>()
            });
            let first = sets.next().unwrap_or_default();
            Some(sets.fold(first, |acc, s| acc.intersection(&s).cloned().collect()))
        } else {
            None
        };
        let allow = |p: &str| filter.accepts(p) && common.as_ref().is_none_or(|c| c.contains(p));
        let (cols, es) = expand(graph, &roots, side, depth, width, &allow, &page_of);
        columns.extend(cols);
        edges.extend(es);
    }
    let listed: HashSet<&str> = roots
        .iter()
        .map(String::as_str)
        .chain(columns.iter().flat_map(|c| c.nodes.iter().map(String::as_str)))
        .collect();
    let edges: Vec<Edge> = edges
        .into_iter()
        .filter(|e| listed.contains(e.from.as_str()) && listed.contains(e.to.as_str()))
        .collect();
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for p in &listed {
        if let Some(miss) = graph.missing_set(p) {
            missing.extend(miss.iter().cloned());
        }
    }
    let mut types_present: Vec<AssetKind> = set.assets.iter().map(|a| a.kind).collect();
    types_present.sort();
    types_present.dedup();
    let truncated = columns.iter().any(|c| c.hidden > 0);
    Ok(GraphResult {
        roots,
        columns,
        edges,
        types_present,
        truncated,
        missing: missing.into_iter().collect(),
    })
}

/// The reference tree text of one asset (spec 32 § 5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeResult {
    /// One asset per line, indented two spaces per level, `dep <path>` below the root.
    pub text: String,
    /// Lines printed below the root.
    pub nodes: usize,
    /// Whether `max_nodes` cut the output.
    pub truncated: bool,
}

/// Print the indented reference tree of `root` on `side`. A node already on the current chain is
/// printed with a `(cycle)` suffix and not expanded; output ends with `(truncated)` at `max_nodes`.
///
/// # Errors
///
/// [`AuditError::UnknownAsset`] when `root` is not in the set, [`AuditError::BadDepth`] for a depth over 64.
pub fn reference_tree(
    set: &AssetSet,
    graph: &DependencyGraph,
    root: &str,
    side: Side,
    max_depth: u32,
    max_nodes: usize,
    include_sub_assets: bool,
) -> Result<TreeResult, AuditError> {
    let lookup = SetLookup::build(set);
    let root = lookup
        .resolve(root)
        .ok_or_else(|| AuditError::UnknownAsset(root.to_owned()))?
        .to_owned();
    if max_depth > 64 {
        return Err(AuditError::BadDepth("max_depth is at most 64".into()));
    }
    struct Walk<'a> {
        graph: &'a DependencyGraph,
        side: Side,
        max_depth: u32,
        max_nodes: usize,
        sub: bool,
        out: String,
        nodes: usize,
        truncated: bool,
        chain: HashSet<String>,
    }
    impl Walk<'_> {
        fn visit(&mut self, node: &str, depth: u32) {
            if depth >= self.max_depth {
                return;
            }
            let Some(children) = (match self.side {
                Side::Dependencies => self.graph.dependencies_set(node),
                Side::Referrers => self.graph.referrers_set(node),
            }) else {
                return;
            };
            for child in children {
                if !self.sub && child.contains('#') {
                    continue;
                }
                if self.nodes >= self.max_nodes {
                    self.truncated = true;
                    return;
                }
                self.nodes += 1;
                let indent = "  ".repeat(depth as usize + 1);
                let cycle = self.chain.contains(child.as_str());
                self.out.push_str(&format!(
                    "{indent}{} {child}{}\n",
                    EdgeKind::Hard.tag(),
                    if cycle { " (cycle)" } else { "" }
                ));
                if !cycle {
                    self.chain.insert(child.clone());
                    self.visit(child, depth + 1);
                    self.chain.remove(child.as_str());
                    if self.truncated {
                        return;
                    }
                }
            }
        }
    }
    let mut chain = HashSet::new();
    chain.insert(root.clone());
    let mut walk = Walk {
        graph,
        side,
        max_depth,
        max_nodes,
        sub: include_sub_assets,
        out: format!("{root}\n"),
        nodes: 0,
        truncated: false,
        chain,
    };
    walk.visit(&root, 0);
    if walk.truncated {
        walk.out.push_str("(truncated)\n");
    }
    Ok(TreeResult {
        text: walk.out,
        nodes: walk.nodes,
        truncated: walk.truncated,
    })
}

/// How a [`SizeMap`] groups the closure.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    /// One row per asset, the smallest folded into `(other)` past `top`.
    #[default]
    Asset,
    /// One row per asset kind.
    Kind,
    /// One row per folder of the first `n` path segments.
    Folder(u32),
    /// One row per value of a tag key (`(none)` when absent).
    Tag(String),
}

impl GroupBy {
    /// Parse `asset`, `kind`, `folder:N` or `tag:KEY`.
    ///
    /// # Errors
    ///
    /// [`AuditError::BadGroup`] for anything else.
    pub fn parse(text: &str) -> Result<Self, AuditError> {
        let bad = || AuditError::BadGroup(text.to_owned());
        match text {
            "asset" => Ok(Self::Asset),
            "kind" => Ok(Self::Kind),
            _ => {
                if let Some(n) = text.strip_prefix("folder:") {
                    let n: u32 = n.parse().map_err(|_| bad())?;
                    if n == 0 {
                        return Err(bad());
                    }
                    Ok(Self::Folder(n))
                } else if let Some(k) = text.strip_prefix("tag:") {
                    if k.is_empty() {
                        return Err(bad());
                    }
                    Ok(Self::Tag(k.to_owned()))
                } else {
                    Err(bad())
                }
            }
        }
    }
}

/// A size map query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SizeMapQuery {
    /// Asset paths or ids.
    pub roots: Vec<String>,
    /// How rows group.
    pub group_by: GroupBy,
    /// Rows kept in `Asset` grouping before folding into `(other)`.
    pub top: u32,
}

impl Default for SizeMapQuery {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            group_by: GroupBy::Asset,
            top: 200,
        }
    }
}

/// One row of a [`SizeMap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeRow {
    /// Asset path, kind label, folder prefix or tag value.
    pub name: String,
    /// Assets in the row.
    pub assets: u64,
    /// Cooked bytes of the row's assets.
    pub bytes: u64,
    /// Bytes that would become unreferenced if all roots were removed.
    pub exclusive_bytes: u64,
    /// Bytes of non-root members something outside the roots' exclusive set still uses.
    pub shared_bytes: u64,
}

/// The footprint of a closure (spec 32 § 5.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeMap {
    /// Assets in the closure (roots included).
    pub closure_assets: u64,
    /// Cooked bytes of the closure, each asset once.
    pub total_bytes: u64,
    /// Bytes of the roots themselves.
    pub roots_bytes: u64,
    /// Bytes of non-root members that are not exclusive.
    pub shared_bytes: u64,
    /// Bytes of non-root members that are exclusive.
    pub exclusive_bytes: u64,
    /// The rows, bytes descending then name.
    pub rows: Vec<SizeRow>,
    /// Unresolved dependency ids (0 bytes), sorted.
    pub missing: Vec<String>,
}

struct Closure {
    members: BTreeSet<String>,
    exclusive: HashSet<String>,
    roots: HashSet<String>,
}

fn closure(graph: &DependencyGraph, roots: &[String]) -> Closure {
    let members = graph.reachable_from(roots.iter().map(String::as_str));
    let root_set: HashSet<String> = roots.iter().cloned().collect();
    // Greatest fixed point of "every referrer is a root or exclusive" in O(|M| + |E_M|):
    // seed with every non-root member that has a referrer outside `members`, then propagate
    // non-exclusivity forward along dependency edges.
    let mut exclusive: HashSet<String> = HashSet::with_capacity(members.len());
    let mut queue: VecDeque<String> = VecDeque::new();
    for m in &members {
        if root_set.contains(m.as_str()) {
            continue;
        }
        let has_outside = graph
            .referrers_set(m)
            .is_some_and(|refs| refs.iter().any(|r| !members.contains(r.as_str())));
        if has_outside {
            queue.push_back(m.clone());
        } else {
            exclusive.insert(m.clone());
        }
    }
    while let Some(u) = queue.pop_front() {
        if let Some(deps) = graph.dependencies_set(&u) {
            for v in deps {
                if exclusive.remove(v.as_str()) {
                    queue.push_back(v.clone());
                }
            }
        }
    }
    Closure {
        members,
        exclusive,
        roots: root_set,
    }
}

fn folder_group(path: &str, n: u32) -> String {
    let dirs: Vec<&str> = path.split('/').collect();
    let dirs = &dirs[..dirs.len() - 1];
    if dirs.is_empty() {
        "(root)".to_owned()
    } else {
        dirs[..dirs.len().min(n as usize)].join("/")
    }
}

/// Group name of `path` under `by` using O(1) indexed lookup.
fn group_name(lookup: &SetLookup<'_>, path: &str, by: &GroupBy) -> String {
    let Some(asset) = lookup.get(path) else {
        return path.to_owned();
    };
    match by {
        GroupBy::Asset => path.to_owned(),
        GroupBy::Kind => asset.kind.label().to_owned(),
        GroupBy::Folder(n) => folder_group(path, *n),
        GroupBy::Tag(k) => asset.tags.get(k).cloned().unwrap_or_else(|| "(none)".to_owned()),
    }
}

fn finalize_size_rows(rows: BTreeMap<String, SizeRow>, group_by: &GroupBy, top: u32) -> Vec<SizeRow> {
    let mut rows: Vec<SizeRow> = rows.into_values().collect();
    rows.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    if *group_by == GroupBy::Asset && rows.len() > top as usize {
        let rest = rows.split_off(top as usize);
        let mut other = SizeRow {
            name: "(other)".to_owned(),
            assets: 0,
            bytes: 0,
            exclusive_bytes: 0,
            shared_bytes: 0,
        };
        for r in rest {
            other.assets += r.assets;
            other.bytes = other.bytes.saturating_add(r.bytes);
            other.exclusive_bytes = other.exclusive_bytes.saturating_add(r.exclusive_bytes);
            other.shared_bytes = other.shared_bytes.saturating_add(r.shared_bytes);
        }
        rows.push(other);
    }
    rows
}

/// Build the size map of the closure of `query.roots`.
///
/// # Errors
///
/// [`AuditError::UnknownAsset`] for a root that is not in the set, [`AuditError::TooManyRoots`] for none.
pub fn size_map(
    set: &AssetSet,
    graph: &DependencyGraph,
    query: &SizeMapQuery,
) -> Result<SizeMap, AuditError> {
    let _span = tracing::debug_span!("asset_size_map", roots = query.roots.len()).entered();
    if query.roots.is_empty() {
        return Err(AuditError::TooManyRoots("at least one root is required".into()));
    }
    let lookup = SetLookup::build(set);
    let mut roots = Vec::with_capacity(query.roots.len());
    let mut seen_roots: HashSet<&str> = HashSet::with_capacity(query.roots.len());
    for r in &query.roots {
        let p = lookup
            .resolve(r)
            .ok_or_else(|| AuditError::UnknownAsset(r.clone()))?;
        if seen_roots.insert(p) {
            roots.push(p.to_owned());
        }
    }
    let c = closure(graph, &roots);
    let bytes_of = |p: &str| graph.own_bytes(p).unwrap_or(0);
    let mut rows: BTreeMap<String, SizeRow> = BTreeMap::new();
    let mut total = 0u64;
    let mut roots_bytes = 0u64;
    let mut shared = 0u64;
    let mut exclusive_total = 0u64;
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for m in &c.members {
        let b = bytes_of(m);
        total = total.saturating_add(b);
        if let Some(miss) = graph.missing_set(m) {
            missing.extend(miss.iter().cloned());
        }
        let row = rows
            .entry(group_name(&lookup, m, &query.group_by))
            .or_insert_with_key(|k| SizeRow {
                name: k.clone(),
                assets: 0,
                bytes: 0,
                exclusive_bytes: 0,
                shared_bytes: 0,
            });
        row.assets += 1;
        row.bytes = row.bytes.saturating_add(b);
        if c.roots.contains(m.as_str()) {
            roots_bytes = roots_bytes.saturating_add(b);
        } else if c.exclusive.contains(m.as_str()) {
            row.exclusive_bytes = row.exclusive_bytes.saturating_add(b);
            exclusive_total = exclusive_total.saturating_add(b);
        } else {
            row.shared_bytes = row.shared_bytes.saturating_add(b);
            shared = shared.saturating_add(b);
        }
    }
    let rows = finalize_size_rows(rows, &query.group_by, query.top);
    Ok(SizeMap {
        closure_assets: c.members.len() as u64,
        total_bytes: total,
        roots_bytes,
        shared_bytes: shared,
        exclusive_bytes: exclusive_total,
        rows,
        missing: missing.into_iter().collect(),
    })
}

/// The header of [`audit_csv`].
pub const AUDIT_CSV_HEADER: [&str; 9] = [
    "path",
    "kind",
    "size",
    "dependency_count",
    "referrer_count",
    "closure_assets",
    "closure_bytes",
    "exclusive_bytes",
    "tags",
];

/// The audit table (RFC 4180) for `selection` (empty: every asset), rows sorted by path. The closure
/// and exclusive columns use the size-map definitions with the row's asset as the only root.
#[must_use]
pub fn audit_csv(set: &AssetSet, graph: &DependencyGraph, selection: &[String]) -> String {
    let lookup = SetLookup::build(set);
    let mut paths: Vec<String> = if selection.is_empty() {
        set.assets.iter().map(|a| a.path.clone()).collect()
    } else {
        selection
            .iter()
            .filter_map(|s| lookup.resolve(s).map(str::to_owned))
            .collect()
    };
    paths.sort();
    paths.dedup();
    let mut records: Vec<Vec<String>> = vec![AUDIT_CSV_HEADER.iter().map(|s| (*s).to_owned()).collect()];
    for path in &paths {
        let Some(asset) = lookup.get(path) else {
            continue;
        };
        let c = closure(graph, std::slice::from_ref(path));
        let closure_bytes = c
            .members
            .iter()
            .fold(0u64, |acc, m| acc.saturating_add(graph.own_bytes(m).unwrap_or(0)));
        let exclusive_bytes = c
            .exclusive
            .iter()
            .fold(0u64, |acc, m| acc.saturating_add(graph.own_bytes(m).unwrap_or(0)));
        let tags = asset
            .tags
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";");
        records.push(vec![
            path.clone(),
            asset.kind.label().to_owned(),
            asset.cooked_bytes.to_string(),
            graph.dependency_count(path).to_string(),
            graph.referrer_count(path).to_string(),
            c.members.len().to_string(),
            closure_bytes.to_string(),
            exclusive_bytes.to_string(),
            tags,
        ]);
    }
    regia_asset::csv::to_string(&records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asset_graph::AssetEntry;

    fn build(set: &AssetSet) -> DependencyGraph {
        DependencyGraph::build(set)
    }

    fn chain_set() -> AssetSet {
        // a -> b -> c -> d, e -> c
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("a", AssetKind::Scene)
                .with_references(["b"])
                .with_cooked_bytes(1),
        );
        s.push(
            AssetEntry::new("b", AssetKind::Mesh)
                .with_references(["c"])
                .with_cooked_bytes(10),
        );
        s.push(
            AssetEntry::new("c", AssetKind::Material)
                .with_references(["d"])
                .with_cooked_bytes(100),
        );
        s.push(AssetEntry::new("d", AssetKind::Texture).with_cooked_bytes(1000));
        s.push(
            AssetEntry::new("e", AssetKind::Scene)
                .with_references(["c"])
                .with_cooked_bytes(2),
        );
        s
    }

    fn q(roots: &[&str]) -> GraphQuery {
        GraphQuery {
            roots: roots.iter().map(|s| (*s).to_owned()).collect(),
            ..GraphQuery::default()
        }
    }

    fn col(r: &GraphResult, side: Side, hop: u32) -> Option<&Column> {
        r.columns.iter().find(|c| c.side == side && c.hop == hop)
    }

    #[test]
    fn depth_two_shows_related_of_related() {
        let s = chain_set();
        let g = build(&s);
        let mut query = q(&["b"]);
        query.dependency_depth = 2;
        query.referrer_depth = 2;
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(
            col(&r, Side::Dependencies, 1).map(|c| c.nodes.clone()),
            Some(vec!["c".into()])
        );
        assert_eq!(
            col(&r, Side::Dependencies, 2).map(|c| c.nodes.clone()),
            Some(vec!["d".into()])
        );
        assert_eq!(
            col(&r, Side::Referrers, 1).map(|c| c.nodes.clone()),
            Some(vec!["a".into()])
        );
        assert!(col(&r, Side::Referrers, 2).is_none());
        assert_eq!(r.edges.len(), 3);
        let depth1 = graph_query(&s, &g, &q(&["b"])).expect("query");
        assert!(col(&depth1, Side::Dependencies, 2).is_none());
    }

    #[test]
    fn width_limit_hidden_and_pages() {
        let mut s = AssetSet::new();
        let refs: Vec<String> = (0..20).map(|i| format!("t{i:02}")).collect();
        s.push(AssetEntry::new("m", AssetKind::Mesh).with_references(refs.clone()));
        for r in &refs {
            s.push(AssetEntry::new(r.clone(), AssetKind::Texture));
        }
        let g = build(&s);
        let mut query = q(&["m"]);
        query.max_per_column = 10;
        let r = graph_query(&s, &g, &query).expect("query");
        let c = col(&r, Side::Dependencies, 1).expect("column");
        assert_eq!((c.nodes.len(), c.hidden, c.total, c.pages), (10, 10, 20, 2));
        assert_eq!(c.nodes[0], "t00");
        assert!(r.truncated);
        assert_eq!(r.edges.len(), 10);
        query.pages = vec![(Side::Dependencies, 1, 1)];
        let r = graph_query(&s, &g, &query).expect("query");
        let c = col(&r, Side::Dependencies, 1).expect("column");
        assert_eq!(
            (c.nodes[0].as_str(), c.nodes.len(), c.hidden, c.page),
            ("t10", 10, 10, 1)
        );
        query.max_per_column = 20;
        let r = graph_query(&s, &g, &query).expect("query");
        assert!(!r.truncated);
    }

    #[test]
    fn intersect_keeps_shared_nodes_only() {
        let mut s = AssetSet::new();
        s.push(AssetEntry::new("x", AssetKind::Mesh).with_references(["shared", "only_x"]));
        s.push(AssetEntry::new("y", AssetKind::Mesh).with_references(["shared", "only_y"]));
        for p in ["shared", "only_x", "only_y"] {
            s.push(AssetEntry::new(p, AssetKind::Texture));
        }
        let g = build(&s);
        let mut query = q(&["x", "y"]);
        query.combine = Combine::Intersect;
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(
            col(&r, Side::Dependencies, 1).map(|c| c.nodes.clone()),
            Some(vec!["shared".into()])
        );
        query.combine = Combine::Union;
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(col(&r, Side::Dependencies, 1).map(|c| c.nodes.len()), Some(3));
        // none in common
        let mut s2 = AssetSet::new();
        s2.push(AssetEntry::new("p", AssetKind::Mesh).with_references(["pp"]));
        s2.push(AssetEntry::new("q", AssetKind::Mesh).with_references(["qq"]));
        s2.push(AssetEntry::new("pp", AssetKind::Texture));
        s2.push(AssetEntry::new("qq", AssetKind::Texture));
        let g2 = build(&s2);
        let mut query = q(&["p", "q"]);
        query.combine = Combine::Intersect;
        let r = graph_query(&s2, &g2, &query).expect("query");
        assert!(r.columns.is_empty());
    }

    #[test]
    fn unreferenced_asset_has_empty_referrer_side_and_cycle_appears_once() {
        let mut s = AssetSet::new();
        s.push(AssetEntry::new("a", AssetKind::Other).with_references(["b"]));
        s.push(AssetEntry::new("b", AssetKind::Other).with_references(["c"]));
        s.push(AssetEntry::new("c", AssetKind::Other).with_references(["a"]));
        s.push(AssetEntry::new("lonely", AssetKind::Other));
        let g = build(&s);
        let r = graph_query(&s, &g, &q(&["lonely"])).expect("query");
        assert!(r.columns.is_empty() && r.edges.is_empty());
        let mut query = q(&["a"]);
        query.dependency_depth = 8;
        query.referrer_depth = 0;
        let r = graph_query(&s, &g, &query).expect("query");
        let listed: Vec<&String> = r.columns.iter().flat_map(|c| &c.nodes).collect();
        assert_eq!(listed, ["b", "c"]);
        assert!(r.edges.contains(&Edge {
            from: "c".into(),
            to: "a".into(),
            kind: EdgeKind::Hard
        }));
    }

    #[test]
    fn filters_hide_nodes_but_not_types_present_or_roots() {
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("m", AssetKind::Mesh)
                .with_references(["t.png", "mat", "a.wav"])
                .with_tag("team", "art"),
        );
        s.push(AssetEntry::new("t.png", AssetKind::Texture).with_tag("team", "art"));
        s.push(AssetEntry::new("mat", AssetKind::Material));
        s.push(AssetEntry::new("a.wav", AssetKind::Audio).with_tag("team", "sfx"));
        let g = build(&s);
        let mut query = q(&["m"]);
        query.kinds = vec![AssetKind::Texture];
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(
            col(&r, Side::Dependencies, 1).map(|c| c.nodes.clone()),
            Some(vec!["t.png".into()])
        );
        assert_eq!(r.types_present.len(), 4);
        assert_eq!(r.roots, ["m"]);
        let mut query = q(&["m"]);
        query.tag_filters = vec![("team".into(), Some("sfx".into()))];
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(
            col(&r, Side::Dependencies, 1).map(|c| c.nodes.clone()),
            Some(vec!["a.wav".into()])
        );
        let mut query = q(&["m"]);
        query.path_glob = Some("**.png".into());
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(
            col(&r, Side::Dependencies, 1).map(|c| c.nodes.clone()),
            Some(vec!["t.png".into()])
        );
        let mut query = q(&["m"]);
        query.tag_filters = vec![("team".into(), None)];
        let r = graph_query(&s, &g, &query).expect("query");
        assert_eq!(col(&r, Side::Dependencies, 1).map(|c| c.nodes.len()), Some(2));
    }

    #[test]
    fn query_errors_have_codes() {
        let s = chain_set();
        let g = build(&s);
        let mut query = q(&["a"]);
        query.dependency_depth = 9;
        assert_eq!(
            graph_query(&s, &g, &query).expect_err("depth").code(),
            "graph_bad_depth"
        );
        let mut query = q(&["a"]);
        query.max_per_column = 501;
        assert_eq!(
            graph_query(&s, &g, &query).expect_err("width").code(),
            "graph_bad_depth"
        );
        query.max_per_column = 0;
        assert_eq!(
            graph_query(&s, &g, &query).expect_err("width").code(),
            "graph_bad_depth"
        );
        assert_eq!(
            graph_query(&s, &g, &q(&["nope"])).expect_err("unknown").code(),
            "unknown_asset"
        );
        let many = GraphQuery {
            roots: (0..65).map(|i| format!("r{i}")).collect(),
            ..GraphQuery::default()
        };
        assert_eq!(
            graph_query(&s, &g, &many).expect_err("roots").code(),
            "graph_too_many_roots"
        );
        assert_eq!(
            graph_query(&s, &g, &q(&[])).expect_err("none").code(),
            "graph_too_many_roots"
        );
    }

    #[test]
    fn ids_resolve_to_paths() {
        let mut s = chain_set();
        s.assets[1].id = Some("id-b".into());
        let g = build(&s);
        let r = graph_query(&s, &g, &q(&["id-b"])).expect("query");
        assert_eq!(r.roots, ["b"]);
    }

    #[test]
    fn tree_indents_marks_cycles_and_truncates() {
        let mut s = AssetSet::new();
        s.push(AssetEntry::new("a", AssetKind::Other).with_references(["b", "c"]));
        s.push(AssetEntry::new("b", AssetKind::Other).with_references(["a"]));
        s.push(AssetEntry::new("c#sub", AssetKind::Other));
        s.push(AssetEntry::new("c", AssetKind::Other).with_references(["c#sub"]));
        let g = build(&s);
        let t = reference_tree(&s, &g, "a", Side::Dependencies, 8, 100, true).expect("tree");
        assert_eq!(t.text, "a\n  dep b\n    dep a (cycle)\n  dep c\n    dep c#sub\n");
        assert_eq!(t.nodes, 4);
        let t = reference_tree(&s, &g, "a", Side::Dependencies, 8, 100, false).expect("tree");
        assert!(!t.text.contains("c#sub"));
        let t = reference_tree(&s, &g, "a", Side::Dependencies, 8, 2, true).expect("tree");
        assert!(t.truncated);
        assert!(t.text.ends_with("(truncated)\n"));
        assert_eq!(t.nodes, 2);
        let t = reference_tree(&s, &g, "b", Side::Referrers, 1, 100, true).expect("tree");
        assert_eq!(t.text, "b\n  dep a\n");
        assert_eq!(
            reference_tree(&s, &g, "zz", Side::Dependencies, 8, 10, true)
                .expect_err("unknown")
                .code(),
            "unknown_asset"
        );
    }

    #[test]
    fn size_map_diamond_counts_the_leaf_once() {
        // root -> l, r; l -> leaf; r -> leaf
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("root", AssetKind::Scene)
                .with_references(["l", "r"])
                .with_cooked_bytes(1),
        );
        s.push(
            AssetEntry::new("l", AssetKind::Mesh)
                .with_references(["leaf"])
                .with_cooked_bytes(10),
        );
        s.push(
            AssetEntry::new("r", AssetKind::Mesh)
                .with_references(["leaf"])
                .with_cooked_bytes(20),
        );
        s.push(AssetEntry::new("leaf", AssetKind::Texture).with_cooked_bytes(100));
        let g = build(&s);
        let m = size_map(
            &s,
            &g,
            &SizeMapQuery {
                roots: vec!["root".into()],
                ..SizeMapQuery::default()
            },
        )
        .expect("map");
        assert_eq!(m.total_bytes, 131);
        assert_eq!(m.closure_assets, 4);
        assert_eq!(m.roots_bytes, 1);
        assert_eq!(m.exclusive_bytes, 130);
        assert_eq!(m.shared_bytes, 0);
        assert_eq!(m.rows.iter().map(|r| r.bytes).sum::<u64>(), m.total_bytes);
    }

    #[test]
    fn size_map_external_referrer_makes_members_shared_and_chains_follow() {
        // root -> a -> b -> c ; outsider -> b
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("root", AssetKind::Scene)
                .with_references(["a"])
                .with_cooked_bytes(1),
        );
        s.push(
            AssetEntry::new("a", AssetKind::Mesh)
                .with_references(["b"])
                .with_cooked_bytes(10),
        );
        s.push(
            AssetEntry::new("b", AssetKind::Mesh)
                .with_references(["c"])
                .with_cooked_bytes(100),
        );
        s.push(AssetEntry::new("c", AssetKind::Texture).with_cooked_bytes(1000));
        s.push(
            AssetEntry::new("outsider", AssetKind::Scene)
                .with_references(["b"])
                .with_cooked_bytes(5),
        );
        let g = build(&s);
        let m = size_map(
            &s,
            &g,
            &SizeMapQuery {
                roots: vec!["root".into()],
                ..SizeMapQuery::default()
            },
        )
        .expect("map");
        // a is exclusive; b has an outside referrer so it and c (only reached through b) are shared.
        assert_eq!(m.exclusive_bytes, 10);
        assert_eq!(m.shared_bytes, 1100);
        let row = |n: &str| m.rows.iter().find(|r| r.name == n).cloned().expect("row");
        assert_eq!(row("a").exclusive_bytes, 10);
        assert_eq!(row("b").shared_bytes, 100);
        assert_eq!(row("c").shared_bytes, 1000);
    }

    #[test]
    fn size_map_cycle_members_are_exclusive_and_missing_listed() {
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("root", AssetKind::Scene)
                .with_references(["a", "unresolved:ffff"])
                .with_cooked_bytes(1),
        );
        s.push(
            AssetEntry::new("a", AssetKind::Mesh)
                .with_references(["b"])
                .with_cooked_bytes(10),
        );
        s.push(
            AssetEntry::new("b", AssetKind::Mesh)
                .with_references(["a"])
                .with_cooked_bytes(20),
        );
        let g = build(&s);
        let m = size_map(
            &s,
            &g,
            &SizeMapQuery {
                roots: vec!["root".into()],
                ..SizeMapQuery::default()
            },
        )
        .expect("map");
        assert_eq!(m.exclusive_bytes, 30);
        assert_eq!(m.missing, ["unresolved:ffff"]);
    }

    #[test]
    fn size_map_groups_sum_to_total_including_other() {
        let mut s = AssetSet::new();
        s.push(
            AssetEntry::new("lvl/root", AssetKind::Scene)
                .with_references(["tex/a", "tex/b", "mesh/c"])
                .with_cooked_bytes(1),
        );
        s.push(
            AssetEntry::new("tex/a", AssetKind::Texture)
                .with_cooked_bytes(50)
                .with_tag("team", "art"),
        );
        s.push(AssetEntry::new("tex/b", AssetKind::Texture).with_cooked_bytes(40));
        s.push(AssetEntry::new("mesh/c", AssetKind::Mesh).with_cooked_bytes(30));
        let g = build(&s);
        let roots = vec!["lvl/root".to_owned()];
        for (by, expect_rows) in [
            (GroupBy::Asset, 4),
            (GroupBy::Kind, 3),
            (GroupBy::Folder(1), 3),
            (GroupBy::Tag("team".into()), 2),
        ] {
            let m = size_map(
                &s,
                &g,
                &SizeMapQuery {
                    roots: roots.clone(),
                    group_by: by.clone(),
                    top: 200,
                },
            )
            .expect("map");
            assert_eq!(m.rows.len(), expect_rows, "{by:?}");
            assert_eq!(
                m.rows.iter().map(|r| r.bytes).sum::<u64>(),
                m.total_bytes,
                "{by:?}"
            );
        }
        let m = size_map(
            &s,
            &g,
            &SizeMapQuery {
                roots,
                group_by: GroupBy::Asset,
                top: 2,
            },
        )
        .expect("map");
        assert_eq!(m.rows.len(), 3);
        assert_eq!(m.rows[2].name, "(other)");
        assert_eq!(m.rows[2].assets, 2);
        assert_eq!(m.rows.iter().map(|r| r.bytes).sum::<u64>(), 121);
        assert_eq!(m.rows[0].name, "tex/a");
    }

    #[test]
    fn group_by_parse() {
        assert_eq!(GroupBy::parse("folder:2").expect("parse"), GroupBy::Folder(2));
        assert_eq!(
            GroupBy::parse("tag:team").expect("parse"),
            GroupBy::Tag("team".into())
        );
        for bad in ["folder:0", "folder:x", "tag:", "nope"] {
            assert_eq!(
                GroupBy::parse(bad).expect_err("bad").code(),
                "size_map_bad_group",
                "{bad}"
            );
        }
    }

    #[test]
    fn audit_csv_header_order_quoting_and_sorting() {
        let mut s = AssetSet::new();
        s.push(AssetEntry::new("z.png", AssetKind::Texture).with_cooked_bytes(5));
        s.push(
            AssetEntry::new("dir/a,\"b\".mesh", AssetKind::Mesh)
                .with_references(["z.png"])
                .with_cooked_bytes(7)
                .with_tag("team", "art")
                .with_tag("lod", "0"),
        );
        let g = build(&s);
        let csv = audit_csv(&s, &g, &[]);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "path,kind,size,dependency_count,referrer_count,closure_assets,closure_bytes,exclusive_bytes,tags"
        );
        assert_eq!(
            lines[1],
            "\"dir/a,\"\"b\"\".mesh\",mesh,7,1,0,2,12,5,lod=0;team=art"
        );
        assert_eq!(lines[2], "z.png,texture,5,0,1,1,5,0,");
        let one = audit_csv(&s, &g, &["z.png".into()]);
        assert_eq!(one.lines().count(), 2);
        assert_eq!(audit_csv(&s, &g, &[]), csv);
    }

    /// Verifies that `graph_query`, `size_map`, and `audit_csv` avoid quadratic linear scans of
    /// `AssetSet::assets` per node on a large DAG + cycle project.
    #[test]
    fn kib_editor_asset_budget_kim021_graph_and_size_map_avoid_quadratic_asset_scans() {
        let mut set = AssetSet::new();
        let chain_len = 300usize;
        let cycle_len = 100usize;
        // Root -> fan-out into a chain (with diamonds) and a cycle; an outsider points mid-chain.
        let mut root_refs = vec!["chain/n000".to_owned(), "cycle/c000".to_owned()];
        for i in 1..25 {
            root_refs.push(format!("chain/n{i:03}"));
        }
        set.push(
            AssetEntry::new("scenes/root.scene", AssetKind::Scene)
                .with_id("root-id")
                .with_references(root_refs)
                .with_cooked_bytes(10)
                .with_tag("team", "env"),
        );
        for i in 0..chain_len {
            let mut refs = Vec::new();
            if i + 1 < chain_len {
                refs.push(format!("chain/n{:03}", i + 1));
            }
            if i + 2 < chain_len && i.is_multiple_of(5) {
                refs.push(format!("chain/n{:03}", i + 2));
            }
            set.push(
                AssetEntry::new(format!("chain/n{i:03}"), AssetKind::Mesh)
                    .with_references(refs)
                    .with_cooked_bytes((i as u64) + 1)
                    .with_tag("team", if i.is_multiple_of(2) { "env" } else { "props" }),
            );
        }
        for i in 0..cycle_len {
            let next = (i + 1) % cycle_len;
            set.push(
                AssetEntry::new(format!("cycle/c{i:03}"), AssetKind::Material)
                    .with_references([format!("cycle/c{next:03}")])
                    .with_cooked_bytes(5)
                    .with_tag("team", "env"),
            );
        }
        set.push(
            AssetEntry::new("scenes/outsider.scene", AssetKind::Scene)
                .with_references(["chain/n150"])
                .with_cooked_bytes(3),
        );
        let graph = DependencyGraph::build(&set);

        crate::asset_graph::reset_asset_set_get_scans();
        let mut gq = q(&["root-id"]);
        gq.dependency_depth = MAX_GRAPH_DEPTH;
        gq.referrer_depth = 2;
        gq.max_per_column = MAX_COLUMN_WIDTH;
        gq.tag_filters = vec![("team".into(), None)];
        let gres = graph_query(&set, &graph, &gq).expect("graph query");
        let graph_scans = crate::asset_graph::asset_set_get_scans();
        assert!(!gres.columns.is_empty());
        assert_eq!(
            graph_scans, 0,
            "graph_query scanned AssetSet::get {graph_scans} times (quadratic linear scan)"
        );

        crate::asset_graph::reset_asset_set_get_scans();
        let sm = size_map(
            &set,
            &graph,
            &SizeMapQuery {
                roots: vec!["scenes/root.scene".into()],
                group_by: GroupBy::Kind,
                top: 200,
            },
        )
        .expect("size map");
        let size_map_scans = crate::asset_graph::asset_set_get_scans();
        assert_eq!(sm.closure_assets, (1 + chain_len + cycle_len) as u64);
        assert_eq!(
            size_map_scans, 0,
            "size_map scanned AssetSet::get {size_map_scans} times (quadratic linear scan)"
        );

        crate::asset_graph::reset_asset_set_get_scans();
        let selection: Vec<String> = (0..50).map(|i| format!("chain/n{i:03}")).collect();
        let csv = audit_csv(&set, &graph, &selection);
        let csv_scans = crate::asset_graph::asset_set_get_scans();
        assert_eq!(csv.lines().count(), 51);
        assert_eq!(
            csv_scans, 0,
            "audit_csv scanned AssetSet::get {csv_scans} times (quadratic linear scan)"
        );
    }

    /// Duplicate paths: the CSV `size` column is the first entry (`AssetSet::get`), while closure
    /// and size-map bytes are the last entry (`DependencyGraph::own_bytes`).
    #[test]
    fn duplicate_path_csv_size_follows_first_entry_and_closure_follows_graph() {
        let mut set = AssetSet::new();
        set.push(
            AssetEntry::new("a", AssetKind::Mesh)
                .with_references(["b"])
                .with_cooked_bytes(10),
        );
        set.push(AssetEntry::new("b", AssetKind::Texture).with_cooked_bytes(1));
        set.push(
            AssetEntry::new("a", AssetKind::Mesh)
                .with_references(["b"])
                .with_cooked_bytes(99),
        );
        let graph = build(&set);
        let index = AuditIndex::build(&set, 1);
        let free_csv = audit_csv(&set, &graph, &[]);
        let indexed_csv = index.audit_csv(&[]);
        assert_eq!(
            indexed_csv, free_csv,
            "indexed CSV must match audit_csv when a path is listed twice with different sizes"
        );
        let size_of = |csv: &str, path: &str| {
            csv.lines()
                .find(|line| line.starts_with(&format!("{path},")))
                .and_then(|line| line.split(',').nth(2))
                .unwrap_or("")
                .to_owned()
        };
        assert_eq!(size_of(&free_csv, "a"), "10", "CSV size is the first entry");
        assert_eq!(size_of(&indexed_csv, "a"), "10");
        let query = SizeMapQuery {
            roots: vec!["a".to_owned()],
            ..SizeMapQuery::default()
        };
        assert_eq!(
            index.size_map(&query).expect("indexed size map"),
            size_map(&set, &graph, &query).expect("free size map"),
            "size map bytes follow DependencyGraph::own_bytes (the last duplicate)"
        );
    }

    /// Exhaustive reference oracle for exclusive closure (greatest fixed point by repeated full scans)
    /// used to verify `AuditIndex` and `size_map` produce bit-for-bit identical results on large
    /// DAGs and cycles.
    fn exhaustive_exclusive(
        graph: &DependencyGraph,
        roots: &[String],
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let members = graph.reachable_from(roots.iter().map(String::as_str));
        let root_set: BTreeSet<String> = roots.iter().cloned().collect();
        let mut exclusive: BTreeSet<String> = members.difference(&root_set).cloned().collect();
        loop {
            let drop: Vec<String> = exclusive
                .iter()
                .filter(|m| {
                    graph
                        .referrers(m)
                        .iter()
                        .any(|r| !root_set.contains(r) && !exclusive.contains(r))
                })
                .cloned()
                .collect();
            if drop.is_empty() {
                break;
            }
            for d in drop {
                exclusive.remove(&d);
            }
        }
        (members, exclusive)
    }

    /// KIM-021 acceptance test: per-revision `AuditIndexCache` builds once per revision, produces
    /// output identical to exhaustive reference traversal on a large DAG + multi-cycle graph, and
    /// keeps lookup and visit counts near-linear.
    #[test]
    fn kib_editor_asset_budget_kim021_large_dag_and_cycle_equals_exhaustive_with_near_linear_lookups() {
        let mut set = AssetSet::new();
        let dag_len = 600usize;
        let cycle_a_len = 150usize;
        let cycle_b_len = 150usize;

        // Primary root -> DAG head, exclusive cycle A, shared cycle B, plus a missing reference.
        set.push(
            AssetEntry::new("scenes/main.scene", AssetKind::Scene)
                .with_id("main-root-id")
                .with_references([
                    "dag/n000",
                    "cycle_excl/a000",
                    "cycle_shared/b000",
                    "missing/ghost.tex",
                ])
                .with_cooked_bytes(10)
                .with_tag("team", "world"),
        );
        // Second root shares the tail of the DAG and has its own exclusive leaf.
        set.push(
            AssetEntry::new("scenes/alt.scene", AssetKind::Scene)
                .with_references(["dag/n300", "alt/only.mesh"])
                .with_cooked_bytes(20)
                .with_tag("team", "world"),
        );
        set.push(
            AssetEntry::new("alt/only.mesh", AssetKind::Mesh)
                .with_cooked_bytes(77)
                .with_tag("team", "props"),
        );
        // Outsider points into cycle_shared and mid-DAG so both become shared for main.scene.
        set.push(
            AssetEntry::new("scenes/outsider.scene", AssetKind::Scene)
                .with_references(["dag/n200", "cycle_shared/b050"])
                .with_cooked_bytes(5),
        );
        // DAG with diamond skip edges and a self-reference to verify self-loop handling.
        for i in 0..dag_len {
            let mut refs = Vec::new();
            if i + 1 < dag_len {
                refs.push(format!("dag/n{:03}", i + 1));
            }
            if i + 3 < dag_len && i.is_multiple_of(4) {
                refs.push(format!("dag/n{:03}", i + 3));
            }
            if i == 10 {
                refs.push("dag/n010".into());
            }
            let kind = match i % 3 {
                0 => AssetKind::Mesh,
                1 => AssetKind::Material,
                _ => AssetKind::Texture,
            };
            set.push(
                AssetEntry::new(format!("dag/n{i:03}"), kind)
                    .with_references(refs)
                    .with_cooked_bytes((i as u64) + 1)
                    .with_tag("team", if i.is_multiple_of(2) { "world" } else { "props" }),
            );
        }
        // Exclusive cycle (no external referrer) with a back-edge to root.
        for i in 0..cycle_a_len {
            let next = (i + 1) % cycle_a_len;
            let mut refs = vec![format!("cycle_excl/a{next:03}")];
            if i == cycle_a_len - 1 {
                refs.push("scenes/main.scene".into());
            }
            set.push(
                AssetEntry::new(format!("cycle_excl/a{i:03}"), AssetKind::Material)
                    .with_references(refs)
                    .with_cooked_bytes(3)
                    .with_tag("team", "world"),
            );
        }
        // Shared cycle (outsider points to b050, making the entire cycle shared).
        for i in 0..cycle_b_len {
            let next = (i + 1) % cycle_b_len;
            set.push(
                AssetEntry::new(format!("cycle_shared/b{i:03}"), AssetKind::Texture)
                    .with_references([format!("cycle_shared/b{next:03}")])
                    .with_cooked_bytes(4)
                    .with_tag("team", "props"),
            );
        }

        let total_assets = set.assets.len() as u64;
        let total_edges: u64 = set.assets.iter().map(|a| a.references.len() as u64).sum();
        let graph = DependencyGraph::build(&set);

        let mut cache = AuditIndexCache::default();
        let index = cache.get_or_build(&set, 1);
        assert_eq!(cache.builds(), 1);
        assert_eq!(index.revision(), 1);
        assert!(index.matches_set(&set));
        // Second fetch at the same revision reuses the index without rebuilding.
        let index_again = cache.get_or_build(&set, 1);
        assert_eq!(cache.builds(), 1);
        assert!(Arc::ptr_eq(&index, &index_again));

        crate::asset_graph::reset_asset_set_get_scans();

        // 1. Graph query (union + filters + cycle back to root) equals free function and stays linear.
        let mut gq = q(&["main-root-id"]);
        gq.dependency_depth = MAX_GRAPH_DEPTH;
        gq.referrer_depth = 3;
        gq.max_per_column = MAX_COLUMN_WIDTH;
        gq.tag_filters = vec![("team".into(), Some("world".into()))];
        let (indexed_graph, gstats) = index.graph_query_counted(&gq).expect("indexed graph");
        let free_graph = graph_query(&set, &graph, &gq).expect("free graph");
        assert_eq!(indexed_graph, free_graph);
        assert_eq!(gstats.index_builds, 0);
        assert!(
            gstats.node_visits <= total_assets * 2,
            "node visits {} exceeded linear bound for {total_assets} assets",
            gstats.node_visits
        );
        assert!(
            gstats.edge_visits <= total_edges * 2,
            "edge visits {} exceeded linear bound for {total_edges} edges",
            gstats.edge_visits
        );

        // 2. Intersect query across two roots equals free function.
        let mut intersect_q = q(&["scenes/main.scene", "scenes/alt.scene"]);
        intersect_q.combine = Combine::Intersect;
        intersect_q.dependency_depth = MAX_GRAPH_DEPTH;
        intersect_q.max_per_column = MAX_COLUMN_WIDTH;
        assert_eq!(
            index.graph_query(&intersect_q).expect("indexed intersect"),
            graph_query(&set, &graph, &intersect_q).expect("free intersect")
        );

        // 3. Size maps across all GroupBy variants equal exhaustive oracle + free function with linear counts.
        let roots = vec!["scenes/main.scene".to_owned()];
        let (oracle_members, oracle_exclusive) = exhaustive_exclusive(&graph, &roots);
        let oracle_excl_bytes: u64 = oracle_exclusive
            .iter()
            .map(|p| graph.own_bytes(p).unwrap_or(0))
            .sum();
        let oracle_total_bytes: u64 = oracle_members
            .iter()
            .map(|p| graph.own_bytes(p).unwrap_or(0))
            .sum();
        let oracle_shared_bytes = oracle_total_bytes - 10 - oracle_excl_bytes;

        for group_by in [
            GroupBy::Asset,
            GroupBy::Kind,
            GroupBy::Folder(1),
            GroupBy::Tag("team".into()),
        ] {
            let smq = SizeMapQuery {
                roots: roots.clone(),
                group_by,
                top: 200,
            };
            let (indexed_map, sstats) = index.size_map_counted(&smq).expect("indexed size map");
            let free_map = size_map(&set, &graph, &smq).expect("free size map");
            assert_eq!(indexed_map, free_map);
            assert_eq!(indexed_map.closure_assets, oracle_members.len() as u64);
            assert_eq!(indexed_map.total_bytes, oracle_total_bytes);
            assert_eq!(indexed_map.exclusive_bytes, oracle_excl_bytes);
            assert_eq!(indexed_map.shared_bytes, oracle_shared_bytes);
            assert_eq!(indexed_map.missing, vec!["missing/ghost.tex"]);
            assert!(
                sstats.node_visits <= total_assets * 3,
                "size_map node_visits {} exceeded linear bound for {total_assets} assets",
                sstats.node_visits
            );
            assert!(
                sstats.edge_visits <= total_edges * 3,
                "size_map edge_visits {} exceeded linear bound for {total_edges} edges",
                sstats.edge_visits
            );
            assert!(
                sstats.asset_lookups <= total_assets + 4,
                "size_map asset_lookups {} exceeded linear bound for {total_assets} assets",
                sstats.asset_lookups
            );
        }

        // 4. Reference tree and audit CSV equal free functions with zero linear AssetSet::get scans.
        assert_eq!(
            index
                .reference_tree("main-root-id", Side::Dependencies, 8, 250, true)
                .expect("indexed tree"),
            reference_tree(&set, &graph, "main-root-id", Side::Dependencies, 8, 250, true)
                .expect("free tree")
        );
        let selection = vec![
            "scenes/main.scene".to_owned(),
            "cycle_excl/a000".to_owned(),
            "cycle_shared/b000".to_owned(),
            "dag/n199".to_owned(),
            "dag/n200".to_owned(),
        ];
        let (indexed_csv, cstats) = index.audit_csv_counted(&selection);
        let free_csv = audit_csv(&set, &graph, &selection);
        assert_eq!(indexed_csv, free_csv);
        assert!(cstats.asset_lookups <= (selection.len() as u64) * 2);
        assert_eq!(
            crate::asset_graph::asset_set_get_scans(),
            0,
            "indexed audit operations must never linearly scan AssetSet::get"
        );

        // 5. Advancing the revision rebuilds once and detects the mutation.
        set.push(AssetEntry::new("dag/extra.tex", AssetKind::Texture).with_cooked_bytes(99));
        assert!(!index.matches_set(&set));
        let rev2 = cache.get_or_build(&set, 2);
        assert_eq!(cache.builds(), 2);
        assert_eq!(rev2.revision(), 2);
        assert!(rev2.contains_path("dag/extra.tex"));
    }
}
