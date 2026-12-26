// SPDX-License-Identifier: MIT
// Ported from BorisTheBrave/DeBroglie @ 27b37fa7a54f7c532b52634622f36eddd2a3c7da (MIT),
// DeBroglie/Constraints/BorderConstraint.cs, DeBroglie/Constraints/CountConstraint.cs,
// DeBroglie/Constraints/Path/ConnectedConstraint.cs, DeBroglie/Constraints/Path/PathConstraintUtils.cs,
// DeBroglie/Constraints/Path/PathView.cs, DeBroglie/Constraints/Path/EdgedPathView.cs.
// Upstream: https://github.com/BorisTheBrave/DeBroglie
// Copyright (c) 2018 Adam Newgas
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Global constraints (border, count, path) and constrained Wave Function Collapse solving.
//!
//! Combines AC-4 support-count propagation with global constraint propagation (border filtering,
//! incremental tile-set count bounds, and Tarjan articulation-point path connectivity over cell
//! adjacency or directional tile exits), chronological backtracking, deterministic restarts, and
//! bounded sub-block repair.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::{BitAnd, BitOr};

use regia_core::math::Rng;

use crate::detmath;
use crate::wfc::{
    Boundary, CellConstraints, CompiledModel, Direction, GridSize, MAX_CELLS, MAX_SUPPORT_ENTRIES, TileId,
    WfcError, WfcGrid, WfcModel, WfcOptions, neighbor_index, solve_cancellable,
};
use crate::wfc_block_repair::{BlockModifyContext, repair_grid_with_blocks};
use crate::wfc_tileset::WfcTileSetFile;

/// Bitmask of grid boundary faces for [`BorderConstraint`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BorderSides(u8);

impl BorderSides {
    /// No faces.
    pub const NONE: Self = Self(0x00);
    /// West face (`x == 0`).
    pub const X_MIN: Self = Self(0x01);
    /// East face (`x == width - 1`).
    pub const X_MAX: Self = Self(0x02);
    /// North face (`y == 0`).
    pub const Y_MIN: Self = Self(0x04);
    /// South face (`y == height - 1`).
    pub const Y_MAX: Self = Self(0x08);
    /// Bottom face (`z == 0`).
    pub const Z_MIN: Self = Self(0x10);
    /// Top face (`z == depth - 1`).
    pub const Z_MAX: Self = Self(0x20);
    /// All four perimeter edges of a 2D grid (`X_MIN | X_MAX | Y_MIN | Y_MAX`).
    pub const ALL_2D: Self = Self(0x0F);
    /// All six outer faces of a 3D grid.
    pub const ALL_3D: Self = Self(0x3F);

    /// Whether every bit in `other` is set in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Combines two side masks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether no faces are selected.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Raw bit value (`0..=0x3F`).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Parses a single face name (`west`/`x_min`, `east`/`x_max`, `north`/`y_min`, `south`/`y_max`,
    /// `down`/`z_min`, `up`/`z_max`, `all_2d`, `all_3d`, `all`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "west" | "x_min" => Some(Self::X_MIN),
            "east" | "x_max" => Some(Self::X_MAX),
            "north" | "y_min" => Some(Self::Y_MIN),
            "south" | "y_max" => Some(Self::Y_MAX),
            "down" | "z_min" => Some(Self::Z_MIN),
            "up" | "z_max" => Some(Self::Z_MAX),
            "all_2d" => Some(Self::ALL_2D),
            "all_3d" | "all" => Some(Self::ALL_3D),
            _ => None,
        }
    }

    /// Resolves `None` to `ALL_2D` for a 2D grid (`depth <= 1`) or `ALL_3D` for a 3D grid.
    #[must_use]
    pub const fn for_grid(sides: Option<Self>, size: GridSize) -> Self {
        match sides {
            Some(s) => s,
            None => {
                if size.depth <= 1 {
                    Self::ALL_2D
                } else {
                    Self::ALL_3D
                }
            }
        }
    }
}

impl BitOr for BorderSides {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitAnd for BorderSides {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// Restricts boundary cells of the grid to (or away from) a tile subset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BorderConstraint {
    /// Tile ids allowed on (or banned from, when `ban` is true) matching cells.
    pub tiles: Vec<TileId>,
    /// Outer faces affected. `None` selects the 4 perimeter sides in 2D or all 6 faces in 3D.
    pub sides: Option<BorderSides>,
    /// Faces excluded from `sides`.
    pub exclude_sides: BorderSides,
    /// When true, applies to the complement of the selected border cells.
    pub invert_area: bool,
    /// When true, forbids `tiles` instead of restricting to them.
    pub ban: bool,
}

impl BorderConstraint {
    /// Restricts all outer boundary cells to `tiles`.
    #[must_use]
    pub fn allow(tiles: Vec<TileId>) -> Self {
        Self {
            tiles,
            sides: None,
            exclude_sides: BorderSides::NONE,
            invert_area: false,
            ban: false,
        }
    }

    /// Bans `tiles` from all outer boundary cells.
    #[must_use]
    pub fn ban(tiles: Vec<TileId>) -> Self {
        Self {
            tiles,
            sides: None,
            exclude_sides: BorderSides::NONE,
            invert_area: false,
            ban: true,
        }
    }

    /// Limits the constraint to explicit faces.
    #[must_use]
    pub fn with_sides(mut self, sides: BorderSides) -> Self {
        self.sides = Some(sides);
        self
    }

    /// Subtracts `sides` from the matched border area.
    #[must_use]
    pub fn with_exclude_sides(mut self, sides: BorderSides) -> Self {
        self.exclude_sides = sides;
        self
    }

    /// Inverts the selected area (interior instead of border).
    #[must_use]
    pub fn with_invert_area(mut self, invert: bool) -> Self {
        self.invert_area = invert;
        self
    }

    /// Whether cell `(x, y, z)` in a grid of `size` is affected by this constraint.
    #[must_use]
    pub fn matches_cell(&self, size: GridSize, x: usize, y: usize, z: usize) -> bool {
        let sides = BorderSides::for_grid(self.sides, size);
        let xmin = x == 0;
        let xmax = x + 1 == size.width;
        let ymin = y == 0;
        let ymax = y + 1 == size.height;
        let zmin = z == 0;
        let zmax = z + 1 == size.depth;
        let hit = |mask: BorderSides| {
            (xmin && mask.contains(BorderSides::X_MIN))
                || (xmax && mask.contains(BorderSides::X_MAX))
                || (ymin && mask.contains(BorderSides::Y_MIN))
                || (ymax && mask.contains(BorderSides::Y_MAX))
                || (zmin && mask.contains(BorderSides::Z_MIN))
                || (zmax && mask.contains(BorderSides::Z_MAX))
        };
        (hit(sides) && !hit(self.exclude_sides)) != self.invert_area
    }
}

/// Bounds the total number of cells holding any tile in `tiles` across the grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountConstraint {
    /// Tile ids counted together.
    pub tiles: Vec<TileId>,
    /// Inclusive minimum count (`None` = unconstrained below).
    pub min: Option<usize>,
    /// Inclusive maximum count (`None` = unconstrained above).
    pub max: Option<usize>,
    /// When true, eagerly places or bans matching cells at initialization.
    pub eager: bool,
}

impl CountConstraint {
    /// Enforces `min <= count <= max`.
    #[must_use]
    pub fn range(tiles: Vec<TileId>, min: usize, max: usize) -> Self {
        Self {
            tiles,
            min: Some(min),
            max: Some(max),
            eager: false,
        }
    }

    /// Enforces `count >= min`.
    #[must_use]
    pub fn at_least(tiles: Vec<TileId>, min: usize) -> Self {
        Self {
            tiles,
            min: Some(min),
            max: None,
            eager: false,
        }
    }

    /// Enforces `count <= max`.
    #[must_use]
    pub fn at_most(tiles: Vec<TileId>, max: usize) -> Self {
        Self {
            tiles,
            min: None,
            max: Some(max),
            eager: false,
        }
    }

    /// Enforces `count == count`.
    #[must_use]
    pub fn exact(tiles: Vec<TileId>, count: usize) -> Self {
        Self::range(tiles, count, count)
    }

    /// Enables or disables eager initialization.
    #[must_use]
    pub fn with_eager(mut self, eager: bool) -> Self {
        self.eager = eager;
        self
    }
}

/// How two adjacent path cells connect to one another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathConnectivity {
    /// Any two orthogonally adjacent path tiles are connected.
    AdjacentTiles,
    /// Two adjacent cells connect along direction `dir` only when the first cell's tile has an exit
    /// in `dir` and the neighbor's tile has an exit in `dir.opposite()`. Indexed by `TileId` and
    /// [`Direction::index`].
    TileExits(Vec<[bool; 6]>),
}

/// Requires path tiles to form a connected region linking given endpoints (or all path tiles).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathConstraint {
    /// Tile ids considered walkable path tiles.
    pub tiles: Vec<TileId>,
    /// Endpoint cells `(x, y, z)` that must all be linked through path tiles. When empty, all placed
    /// path tiles must form a single connected component.
    pub endpoints: Vec<[usize; 3]>,
    /// When true (or when `endpoints` is empty), every placed path tile in the grid must lie in the
    /// same connected component.
    pub single_component: bool,
    /// Cell-adjacency or directional-exit connectivity.
    pub connectivity: PathConnectivity,
    /// Guides collapse selection along the path frontier before unrelated cells.
    pub use_pick_heuristic: bool,
}

impl PathConstraint {
    /// Requires all `endpoints` to be path tiles linked through `tiles`.
    #[must_use]
    pub fn between(tiles: Vec<TileId>, endpoints: Vec<[usize; 3]>) -> Self {
        Self {
            tiles,
            endpoints,
            single_component: false,
            connectivity: PathConnectivity::AdjacentTiles,
            use_pick_heuristic: true,
        }
    }

    /// Requires every placed tile in `tiles` to form a single connected component.
    #[must_use]
    pub fn connected_region(tiles: Vec<TileId>) -> Self {
        Self {
            tiles,
            endpoints: Vec::new(),
            single_component: true,
            connectivity: PathConnectivity::AdjacentTiles,
            use_pick_heuristic: true,
        }
    }

    /// Switches to directional exit connectivity (one `[bool; 6]` mask per tile id).
    #[must_use]
    pub fn with_exits(mut self, exits: Vec<[bool; 6]>) -> Self {
        self.connectivity = PathConnectivity::TileExits(exits);
        self
    }

    /// Requires all placed path tiles to belong to one connected component.
    #[must_use]
    pub fn with_single_component(mut self, single_component: bool) -> Self {
        self.single_component = single_component;
        self
    }

    /// Enables or disables the follow-path collapse priority heuristic.
    #[must_use]
    pub fn with_pick_heuristic(mut self, enabled: bool) -> Self {
        self.use_pick_heuristic = enabled;
        self
    }
}

/// Global solve-request constraints (border, count, path) and bounded retry controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalConstraints {
    /// Boundary-cell restrictions.
    pub borders: Vec<BorderConstraint>,
    /// Global min/max tile-set count restrictions.
    pub counts: Vec<CountConstraint>,
    /// Path connectivity restrictions.
    pub paths: Vec<PathConstraint>,
    /// Maximum deterministic restarts after a backtrack-budget exhaustion (`0` = single attempt).
    pub max_restarts: usize,
    /// Maximum bounded sub-block repair attempts (`0` disables block repair).
    pub block_repair_attempts: usize,
}

impl Default for GlobalConstraints {
    fn default() -> Self {
        Self {
            borders: Vec::new(),
            counts: Vec::new(),
            paths: Vec::new(),
            max_restarts: 16,
            block_repair_attempts: 8,
        }
    }
}

impl GlobalConstraints {
    /// Empty global constraints with default restart and block-repair budgets.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no border, count or path constraint is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.borders.is_empty() && self.counts.is_empty() && self.paths.is_empty()
    }

    /// Appends a border constraint.
    #[must_use]
    pub fn with_border(mut self, border: BorderConstraint) -> Self {
        self.borders.push(border);
        self
    }

    /// Appends a count constraint.
    #[must_use]
    pub fn with_count(mut self, count: CountConstraint) -> Self {
        self.counts.push(count);
        self
    }

    /// Appends a path constraint.
    #[must_use]
    pub fn with_path(mut self, path: PathConstraint) -> Self {
        self.paths.push(path);
        self
    }

    /// Sets the maximum deterministic restart count.
    #[must_use]
    pub fn with_max_restarts(mut self, max_restarts: usize) -> Self {
        self.max_restarts = max_restarts;
        self
    }

    /// Sets the maximum sub-block repair attempts.
    #[must_use]
    pub fn with_block_repair_attempts(mut self, attempts: usize) -> Self {
        self.block_repair_attempts = attempts;
        self
    }
}

/// Tag-to-tile mapping passed alongside a solve request (without modifying `.wfctiles.ron`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileTagMap {
    tags: BTreeMap<String, Vec<TileId>>,
}

impl TileTagMap {
    /// An empty tag map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `tile` to `tag`.
    pub fn insert(&mut self, tag: impl Into<String>, tile: TileId) -> &mut Self {
        let entry = self.tags.entry(tag.into()).or_default();
        if !entry.contains(&tile) {
            entry.push(tile);
            entry.sort_unstable();
        }
        self
    }

    /// Adds every tile id in `tiles` to `tag`.
    pub fn insert_all(&mut self, tag: impl Into<String>, tiles: &[TileId]) -> &mut Self {
        let entry = self.tags.entry(tag.into()).or_default();
        entry.extend_from_slice(tiles);
        entry.sort_unstable();
        entry.dedup();
        self
    }

    /// Returns the tile ids carrying `tag`, or an empty slice when unknown.
    #[must_use]
    pub fn tiles(&self, tag: &str) -> &[TileId] {
        self.tags.get(tag).map_or(&[], Vec::as_slice)
    }

    /// Resolves the union of tile ids across all listed `tags`.
    #[must_use]
    pub fn resolve_tags(&self, tags: &[&str]) -> Vec<TileId> {
        let mut out = BTreeSet::new();
        for tag in tags {
            for &id in self.tiles(tag) {
                out.insert(id);
            }
        }
        out.into_iter().collect()
    }
}

/// Computes tile ids and directional exit masks from a [`WfcTileSetFile`] for any tile that carries
/// one of `socket_labels` on at least one side.
#[must_use]
pub fn tiles_and_exits_for_sockets(
    tileset: &WfcTileSetFile,
    socket_labels: &[&str],
) -> (Vec<TileId>, Vec<[bool; 6]>) {
    let mut tile_ids = Vec::new();
    let mut exits = vec![[false; 6]; tileset.tiles.len()];
    let dirs = if tileset.dimensions == 2 {
        &Direction::ALL_2D[..]
    } else {
        &Direction::ALL_3D[..]
    };
    for (id, tile) in tileset.tiles.iter().enumerate() {
        let mut any = false;
        for &dir in dirs {
            let label = match dir {
                Direction::East => tile.sockets.east.as_str(),
                Direction::West => tile.sockets.west.as_str(),
                Direction::South => tile.sockets.south.as_str(),
                Direction::North => tile.sockets.north.as_str(),
                Direction::Up => tile.sockets.up.as_str(),
                Direction::Down => tile.sockets.down.as_str(),
            };
            if socket_labels.contains(&label) {
                exits[id][dir.index()] = true;
                any = true;
            }
        }
        if any {
            tile_ids.push(id);
        }
    }
    (tile_ids, exits)
}

/// Computes tile ids and directional exit masks for a [`crate::wfc::TiledModel`] built from
/// [`crate::wfc::TileSpec`] records under `symmetry` (`[east, south, west, north]` plus optional
/// `[up, down]`).
#[must_use]
pub fn tiles_and_exits_for_tile_specs(
    model: &crate::wfc::TiledModel,
    specs: &[crate::wfc::TileSpec],
    socket_labels: &[&str],
) -> (Vec<TileId>, Vec<[bool; 6]>) {
    let mut tile_ids = Vec::new();
    let mut exits = vec![[false; 6]; model.tile_count()];
    for (id, exit_row) in exits.iter_mut().enumerate() {
        let Some(var) = model.variant(id) else {
            continue;
        };
        let Some(spec) = specs.get(var.base) else {
            continue;
        };
        let turned = crate::wfc::turn_sockets(&spec.sockets, var.rotation, var.mirrored);
        let mut any = false;
        // Turned horizontal sockets are ordered [east, south, west, north].
        let horiz = [
            (Direction::East, turned[0].as_str()),
            (Direction::South, turned[1].as_str()),
            (Direction::West, turned[2].as_str()),
            (Direction::North, turned[3].as_str()),
        ];
        for (dir, label) in horiz {
            if socket_labels.contains(&label) {
                exit_row[dir.index()] = true;
                any = true;
            }
        }
        if let Some([up, down]) = &spec.vertical {
            if socket_labels.contains(&up.as_str()) {
                exit_row[Direction::Up.index()] = true;
                any = true;
            }
            if socket_labels.contains(&down.as_str()) {
                exit_row[Direction::Down.index()] = true;
                any = true;
            }
        }
        if any {
            tile_ids.push(id);
        }
    }
    (tile_ids, exits)
}

/// Counters from a successful constrained solve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WfcConstrainedStats {
    /// Number of search attempts executed (`1` = solved on the first attempt).
    pub attempts: usize,
    /// Total chronological backtracks across all attempts.
    pub backtracks: usize,
    /// Number of sub-block repair passes applied.
    pub block_repairs: usize,
}

/// Why a constrained WFC solve failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WfcConstraintError {
    /// The model, grid size or constraint specification is malformed.
    #[error("invalid WFC model or constraint: {0}")]
    InvalidModel(String),
    /// No complete grid satisfies the model and constraints.
    #[error("WFC constraints are unsatisfiable: {0}")]
    Unsatisfiable(String),
    /// The bounded backtrack and restart budget ran out before finding a solution.
    #[error("WFC solver gave up after {attempts} attempt(s) and {backtracks} backtrack(s)")]
    GaveUp {
        /// Attempts executed.
        attempts: usize,
        /// Total backtracks used.
        backtracks: usize,
    },
    /// The cancel callback stopped the solve.
    #[error("WFC solve cancelled")]
    Cancelled,
}

impl WfcConstraintError {
    /// Agent protocol `data.reason` string for this error.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidModel(_) => "wfc_invalid_model",
            Self::Unsatisfiable(_) => "wfc_unsatisfiable",
            Self::GaveUp { .. } => "wfc_gave_up",
            Self::Cancelled => "cancelled",
        }
    }
}

impl From<WfcConstraintError> for WfcError {
    fn from(err: WfcConstraintError) -> Self {
        match err {
            WfcConstraintError::InvalidModel(msg) => Self::InvalidModel(msg),
            WfcConstraintError::Unsatisfiable(_) => Self::Contradiction,
            WfcConstraintError::GaveUp { .. } => Self::BacktrackLimit,
            WfcConstraintError::Cancelled => Self::Cancelled,
        }
    }
}

/// Verifies every border, count and path constraint independently against a solved grid.
#[must_use]
pub fn verify_global_constraints(grid: &WfcGrid, boundary: Boundary, global: &GlobalConstraints) -> bool {
    let size = grid.size();
    for border in &global.borders {
        for z in 0..size.depth {
            for y in 0..size.height {
                for x in 0..size.width {
                    if !border.matches_cell(size, x, y, z) {
                        continue;
                    }
                    let Some(tile) = grid.get(x, y, z) else {
                        return false;
                    };
                    let in_set = border.tiles.contains(&tile);
                    if border.ban && in_set {
                        return false;
                    }
                    if !border.ban && !in_set {
                        return false;
                    }
                }
            }
        }
    }
    for count in &global.counts {
        let total = grid.tiles().iter().filter(|t| count.tiles.contains(t)).count();
        if let Some(min) = count.min
            && total < min
        {
            return false;
        }
        if let Some(max) = count.max
            && total > max
        {
            return false;
        }
    }
    for path in &global.paths {
        if !verify_path_constraint(grid, boundary, path) {
            return false;
        }
    }
    true
}

/// Verifies a single [`PathConstraint`] on a solved grid via BFS.
#[must_use]
pub fn verify_path_constraint(grid: &WfcGrid, boundary: Boundary, path: &PathConstraint) -> bool {
    let size = grid.size();
    let is_path = |idx: usize| grid.tiles().get(idx).is_some_and(|t| path.tiles.contains(t));
    let mut targets: Vec<usize> = Vec::new();
    for &[x, y, z] in &path.endpoints {
        let Some(idx) = size.index(x, y, z) else {
            return false;
        };
        if !is_path(idx) {
            return false;
        }
        if !targets.contains(&idx) {
            targets.push(idx);
        }
    }
    if path.single_component || path.endpoints.is_empty() {
        for idx in 0..grid.len() {
            if is_path(idx) && !targets.contains(&idx) {
                targets.push(idx);
            }
        }
    }
    if targets.len() <= 1 {
        return true;
    }
    let dirs = if size.dimensions() == 2 {
        &Direction::ALL_2D[..]
    } else {
        &Direction::ALL_3D[..]
    };
    let mut visited = vec![false; grid.len()];
    let mut queue = VecDeque::new();
    visited[targets[0]] = true;
    queue.push_back(targets[0]);
    while let Some(u) = queue.pop_front() {
        let Some(coord) = size.coords(u) else {
            continue;
        };
        let tile_u = grid.tiles()[u];
        for &dir in dirs {
            if let PathConnectivity::TileExits(exits) = &path.connectivity
                && !exits.get(tile_u).is_some_and(|e| e[dir.index()])
            {
                continue;
            }
            let Some(v) = neighbor_index(size, coord, dir, boundary) else {
                continue;
            };
            if visited[v] || !is_path(v) {
                continue;
            }
            let tile_v = grid.tiles()[v];
            if let PathConnectivity::TileExits(exits) = &path.connectivity
                && !exits.get(tile_v).is_some_and(|e| e[dir.opposite().index()])
            {
                continue;
            }
            visited[v] = true;
            queue.push_back(v);
        }
    }
    targets.into_iter().all(|t| visited[t])
}

/// Output of Tarjan's articulation-point walk on the walkable subgraph.
#[derive(Clone, Debug)]
struct ArticulationInfo {
    is_articulation: Vec<bool>,
    component: Vec<Option<usize>>,
    component_count: usize,
    unreachable_relevant: bool,
}

#[derive(Clone, Copy, Debug)]
struct CutVertexFrame {
    u: usize,
    parent: Option<usize>,
    state: u8,
    neighbor_idx: usize,
    relevant_child_subtrees: usize,
}

/// Iterative Tarjan articulation-point search over the subgraph induced by `walkable`, keeping only
/// cut-vertices that separate two `relevant` vertices (DeBroglie `PathConstraintUtils.cs`).
fn get_articulation_points(
    neighbors: &[Vec<usize>],
    walkable: &[bool],
    relevant: Option<&[bool]>,
) -> ArticulationInfo {
    let n = walkable.len();
    let mut low = vec![0usize; n];
    let mut dfs_num = vec![0usize; n];
    let mut num = 1usize;
    let mut is_articulation = vec![false; n];
    let mut component = vec![None; n];
    let mut current_component = 0usize;

    if let Some(rel) = relevant {
        for i in 0..n {
            if rel[i] && !walkable[i] {
                return ArticulationInfo {
                    is_articulation,
                    component,
                    component_count: 0,
                    unreachable_relevant: true,
                };
            }
        }
    }

    let mut stack: Vec<CutVertexFrame> = Vec::new();
    for root in 0..n {
        if !walkable[root] {
            continue;
        }
        if relevant.is_some_and(|r| !r[root]) {
            continue;
        }
        if dfs_num[root] != 0 {
            continue;
        }
        stack.clear();
        stack.push(CutVertexFrame {
            u: root,
            parent: None,
            state: 0,
            neighbor_idx: 0,
            relevant_child_subtrees: 0,
        });
        let mut child_relevant_subtree = false;
        let root_relevant_children = loop {
            let frame_idx = stack.len() - 1;
            let mut frame = stack[frame_idx];
            let u = frame.u;
            match frame.state {
                0 => {
                    component[u] = Some(current_component);
                    low[u] = num;
                    dfs_num[u] = num;
                    num += 1;
                    frame.state = 1;
                    stack[frame_idx] = frame;
                }
                1 => {
                    let adj = &neighbors[u];
                    if frame.neighbor_idx >= adj.len() {
                        frame.state = 3;
                        stack[frame_idx] = frame;
                        continue;
                    }
                    let v = adj[frame.neighbor_idx];
                    if !walkable[v] || frame.parent == Some(v) {
                        frame.neighbor_idx += 1;
                        stack[frame_idx] = frame;
                        continue;
                    }
                    if dfs_num[v] == 0 {
                        frame.state = 2;
                        stack[frame_idx] = frame;
                        stack.push(CutVertexFrame {
                            u: v,
                            parent: Some(u),
                            state: 0,
                            neighbor_idx: 0,
                            relevant_child_subtrees: 0,
                        });
                    } else {
                        low[u] = low[u].min(dfs_num[v]);
                        frame.neighbor_idx += 1;
                        stack[frame_idx] = frame;
                    }
                }
                2 => {
                    let v = neighbors[u][frame.neighbor_idx];
                    if child_relevant_subtree {
                        frame.relevant_child_subtrees += 1;
                    }
                    if frame_idx > 0 && low[v] >= dfs_num[u] && child_relevant_subtree {
                        is_articulation[u] = true;
                    }
                    low[u] = low[u].min(low[v]);
                    frame.neighbor_idx += 1;
                    frame.state = 1;
                    stack[frame_idx] = frame;
                }
                _ => {
                    if frame_idx == 0 {
                        break frame.relevant_child_subtrees;
                    }
                    let self_rel = relevant.is_none_or(|r| r[u]);
                    child_relevant_subtree = frame.relevant_child_subtrees > 0 || self_rel;
                    stack.pop();
                }
            }
        };
        is_articulation[root] = root_relevant_children > 1;
        current_component += 1;
    }

    ArticulationInfo {
        is_articulation,
        component,
        component_count: current_component,
        unreachable_relevant: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quadstate {
    Contradiction,
    No,
    Maybe,
    Yes,
}

fn cell_quadstate(remaining: usize, in_set: usize) -> Quadstate {
    if remaining == 0 {
        Quadstate::Contradiction
    } else if in_set == 0 {
        Quadstate::No
    } else if in_set == remaining {
        Quadstate::Yes
    } else {
        Quadstate::Maybe
    }
}

/// Incremental tracker for one [`CountConstraint`] (DeBroglie `CountConstraint.cs`).
struct CountTracker {
    mask: Vec<bool>,
    in_set: Vec<usize>,
    yes_count: usize,
    maybe_count: usize,
    no_count: usize,
    min: Option<usize>,
    max: Option<usize>,
    eager: bool,
}

impl CountTracker {
    fn new(tile_count: usize, cells: usize, constraint: &CountConstraint) -> Self {
        let mut mask = vec![false; tile_count];
        for &t in &constraint.tiles {
            if t < tile_count {
                mask[t] = true;
            }
        }
        let matching = mask.iter().filter(|&&b| b).count();
        let initial_state = cell_quadstate(tile_count, matching);
        let (yes_count, maybe_count, no_count) = match initial_state {
            Quadstate::Yes => (cells, 0, 0),
            Quadstate::Maybe => (0, cells, 0),
            Quadstate::No => (0, 0, cells),
            Quadstate::Contradiction => (0, 0, 0),
        };
        Self {
            mask,
            in_set: vec![matching; cells],
            yes_count,
            maybe_count,
            no_count,
            min: constraint.min,
            max: constraint.max,
            eager: constraint.eager,
        }
    }

    fn adjust_counts(&mut self, before: Quadstate, after: Quadstate) {
        if before == after {
            return;
        }
        match before {
            Quadstate::Yes => self.yes_count -= 1,
            Quadstate::Maybe => self.maybe_count -= 1,
            Quadstate::No => self.no_count -= 1,
            Quadstate::Contradiction => {}
        }
        match after {
            Quadstate::Yes => self.yes_count += 1,
            Quadstate::Maybe => self.maybe_count += 1,
            Quadstate::No => self.no_count += 1,
            Quadstate::Contradiction => {}
        }
    }

    fn on_ban(&mut self, cell: usize, pattern: usize, rem_before: usize) {
        let in_before = self.in_set[cell];
        let before = cell_quadstate(rem_before, in_before);
        let in_after = if self.mask[pattern] {
            in_before - 1
        } else {
            in_before
        };
        self.in_set[cell] = in_after;
        let after = cell_quadstate(rem_before - 1, in_after);
        self.adjust_counts(before, after);
    }

    fn on_undo(&mut self, cell: usize, pattern: usize, rem_before: usize) {
        let in_before = self.in_set[cell];
        let before = cell_quadstate(rem_before, in_before);
        let in_after = if self.mask[pattern] {
            in_before + 1
        } else {
            in_before
        };
        self.in_set[cell] = in_after;
        let after = cell_quadstate(rem_before + 1, in_after);
        self.adjust_counts(before, after);
    }
}

/// Incremental tracker for one [`PathConstraint`] (`PathView` or `EdgedPathView`).
struct PathTracker {
    edged: bool,
    dirs_per_cell: usize,
    stride: usize,
    graph_neighbors: Vec<Vec<usize>>,
    path_mask: Vec<bool>,
    in_path: Vec<usize>,
    exit_masks: Vec<Vec<bool>>,
    exit_in: Vec<usize>,
    endpoints: Vec<usize>,
    single_component: bool,
    use_pick_heuristic: bool,
}

impl PathTracker {
    fn new(size: GridSize, tile_count: usize, grid_neighbors: &[i64], constraint: &PathConstraint) -> Self {
        let cells = size.width * size.height * size.depth;
        let dirs_per_cell = if size.dimensions() == 2 { 4 } else { 6 };
        let mut path_mask = vec![false; tile_count];
        for &t in &constraint.tiles {
            if t < tile_count {
                path_mask[t] = true;
            }
        }
        let matching_path = path_mask.iter().filter(|&&b| b).count();

        let endpoints: Vec<usize> = constraint
            .endpoints
            .iter()
            .filter_map(|&[x, y, z]| size.index(x, y, z))
            .collect();
        let single_component = constraint.single_component || endpoints.is_empty();

        match &constraint.connectivity {
            PathConnectivity::AdjacentTiles => {
                let mut graph_neighbors = vec![Vec::new(); cells];
                for cell in 0..cells {
                    let mut adj = Vec::with_capacity(dirs_per_cell);
                    for dir in 0..dirs_per_cell {
                        let nb = grid_neighbors[cell * 6 + dir];
                        if nb >= 0 {
                            adj.push(nb as usize);
                        }
                    }
                    graph_neighbors[cell] = adj;
                }
                Self {
                    edged: false,
                    dirs_per_cell,
                    stride: 1,
                    graph_neighbors,
                    path_mask,
                    in_path: vec![matching_path; cells],
                    exit_masks: Vec::new(),
                    exit_in: Vec::new(),
                    endpoints,
                    single_component,
                    use_pick_heuristic: constraint.use_pick_heuristic,
                }
            }
            PathConnectivity::TileExits(exits) => {
                let stride = 1 + dirs_per_cell;
                let node_count = cells * stride;
                let mut graph_neighbors = vec![Vec::new(); node_count];
                for cell in 0..cells {
                    let center = cell * stride;
                    let mut center_adj = Vec::with_capacity(dirs_per_cell);
                    for dir_idx in 0..dirs_per_cell {
                        let exit_node = center + 1 + dir_idx;
                        center_adj.push(exit_node);
                        let nb = grid_neighbors[cell * 6 + dir_idx];
                        if nb >= 0
                            && let Some(dir) = Direction::from_index(dir_idx)
                        {
                            let opp = dir.opposite().index();
                            let nb_exit = (nb as usize) * stride + 1 + opp;
                            graph_neighbors[exit_node] = vec![center, nb_exit];
                        } else {
                            graph_neighbors[exit_node] = vec![center];
                        }
                    }
                    graph_neighbors[center] = center_adj;
                }
                let mut exit_masks = vec![vec![false; tile_count]; dirs_per_cell];
                let mut exit_counts = vec![0usize; dirs_per_cell];
                for (tile_id, tile_exits) in exits.iter().enumerate().take(tile_count) {
                    if !path_mask[tile_id] {
                        continue;
                    }
                    for dir_idx in 0..dirs_per_cell {
                        if tile_exits[dir_idx] {
                            exit_masks[dir_idx][tile_id] = true;
                            exit_counts[dir_idx] += 1;
                        }
                    }
                }
                let mut exit_in = vec![0usize; cells * dirs_per_cell];
                for cell in 0..cells {
                    for dir_idx in 0..dirs_per_cell {
                        exit_in[cell * dirs_per_cell + dir_idx] = exit_counts[dir_idx];
                    }
                }
                Self {
                    edged: true,
                    dirs_per_cell,
                    stride,
                    graph_neighbors,
                    path_mask,
                    in_path: vec![matching_path; cells],
                    exit_masks,
                    exit_in,
                    endpoints,
                    single_component,
                    use_pick_heuristic: constraint.use_pick_heuristic,
                }
            }
        }
    }

    fn on_ban(&mut self, cell: usize, pattern: usize) {
        if self.path_mask[pattern] {
            self.in_path[cell] -= 1;
        }
        if self.edged {
            let base = cell * self.dirs_per_cell;
            for dir_idx in 0..self.dirs_per_cell {
                if self.exit_masks[dir_idx][pattern] {
                    self.exit_in[base + dir_idx] -= 1;
                }
            }
        }
    }

    fn on_undo(&mut self, cell: usize, pattern: usize) {
        if self.path_mask[pattern] {
            self.in_path[cell] += 1;
        }
        if self.edged {
            let base = cell * self.dirs_per_cell;
            for dir_idx in 0..self.dirs_per_cell {
                if self.exit_masks[dir_idx][pattern] {
                    self.exit_in[base + dir_idx] += 1;
                }
            }
        }
    }

    fn could_be_path(&self, cell: usize) -> bool {
        self.in_path[cell] > 0
    }

    fn must_be_path(&self, cell: usize, remaining: &[usize]) -> bool {
        remaining[cell] > 0 && self.in_path[cell] == remaining[cell]
    }

    fn could_be_exit(&self, cell: usize, dir_idx: usize) -> bool {
        self.exit_in[cell * self.dirs_per_cell + dir_idx] > 0
    }

    fn must_be_exit(&self, cell: usize, dir_idx: usize, remaining: &[usize]) -> bool {
        remaining[cell] > 0 && self.exit_in[cell * self.dirs_per_cell + dir_idx] == remaining[cell]
    }

    /// Whether all endpoints are already linked through committed (`MustBePath`) cells/exits.
    fn endpoints_committed(&self, remaining: &[usize]) -> bool {
        if self.endpoints.len() <= 1 {
            return true;
        }
        let nodes = self.graph_neighbors.len();
        let mut visited = vec![false; nodes];
        let mut queue = VecDeque::new();
        let start = self.endpoints[0] * self.stride;
        if !self.must_be_path(self.endpoints[0], remaining) {
            return false;
        }
        visited[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            for &v in &self.graph_neighbors[u] {
                if visited[v] {
                    continue;
                }
                let cell = v / self.stride;
                let slot = v % self.stride;
                let committed = if slot == 0 {
                    self.must_be_path(cell, remaining)
                } else {
                    self.must_be_exit(cell, slot - 1, remaining)
                };
                if committed {
                    visited[v] = true;
                    queue.push_back(v);
                }
            }
        }
        self.endpoints.iter().all(|&ep| visited[ep * self.stride])
    }
}

#[derive(Clone, Copy, Debug)]
enum TrailEntry {
    Removed { cell: usize, pattern: usize },
    SupportDecremented { cell: usize, dir: usize, pattern: usize },
}

#[derive(Clone, Copy, Debug)]
struct Decision {
    cell: usize,
    pattern: usize,
    trail_checkpoint: usize,
}

enum AttemptOutcome {
    Solved(Vec<TileId>, usize),
    Unsatisfiable(String),
    GaveUp(usize),
    Cancelled,
}

struct ConstrainedSolver<'a> {
    model: &'a CompiledModel,
    cells: usize,
    neighbors: Vec<i64>,
    possible: Vec<bool>,
    remaining: Vec<usize>,
    supports: Vec<i32>,
    weight_sum: Vec<f64>,
    weight_log_sum: Vec<f64>,
    noise: Vec<f64>,
    entropy_cache: Vec<f64>,
    entropy_dirty: Vec<bool>,
    trail: Vec<TrailEntry>,
    decisions: Vec<Decision>,
    counts: Vec<CountTracker>,
    paths: Vec<PathTracker>,
    backtracks_used: usize,
    made_random_choice: bool,
    last_reason: String,
    rng: Rng,
}

impl ConstrainedSolver<'_> {
    fn support_index(&self, cell: usize, dir: usize, pattern: usize) -> usize {
        (cell * 6 + dir) * self.model.count + pattern
    }

    fn neighbor(&self, cell: usize, dir: usize) -> Option<usize> {
        match self.neighbors.get(cell * 6 + dir) {
            Some(&v) if v >= 0 => Some(v as usize),
            _ => None,
        }
    }

    fn ban(&mut self, cell: usize, pattern: usize, stack: &mut Vec<(usize, usize)>) -> bool {
        let at = cell * self.model.count + pattern;
        match self.possible.get_mut(at) {
            Some(flag) if *flag => *flag = false,
            _ => return false,
        }
        let rem_before = self.remaining[cell];
        self.remaining[cell] = rem_before.saturating_sub(1);
        self.weight_sum[cell] -= self.model.weights[pattern];
        self.weight_log_sum[cell] -= self.model.weight_log_weight[pattern];
        self.entropy_dirty[cell] = true;
        for ct in &mut self.counts {
            ct.on_ban(cell, pattern, rem_before);
        }
        for pt in &mut self.paths {
            pt.on_ban(cell, pattern);
        }
        self.trail.push(TrailEntry::Removed { cell, pattern });
        stack.push((cell, pattern));
        true
    }

    /// Bans every still-possible pattern in `cell` where `keep[pattern]` is false.
    fn restrict_cell(&mut self, cell: usize, keep: &[bool], stack: &mut Vec<(usize, usize)>) -> bool {
        let count = self.model.count;
        for (pattern, &allowed) in keep.iter().enumerate().take(count) {
            if !allowed && self.possible[cell * count + pattern] {
                self.ban(cell, pattern, stack);
            }
        }
        self.remaining[cell] > 0
    }

    /// Bans every still-possible pattern in `cell` where `forbid[pattern]` is true.
    fn ban_mask(&mut self, cell: usize, forbid: &[bool], stack: &mut Vec<(usize, usize)>) -> bool {
        let count = self.model.count;
        for (pattern, &banned) in forbid.iter().enumerate().take(count) {
            if banned && self.possible[cell * count + pattern] {
                self.ban(cell, pattern, stack);
            }
        }
        self.remaining[cell] > 0
    }

    fn propagate_ac4(&mut self, stack: &mut Vec<(usize, usize)>) -> bool {
        let mut to_ban: Vec<usize> = Vec::new();
        while let Some((cell, removed)) = stack.pop() {
            for dir in 0..6 {
                let Some(direction) = Direction::from_index(dir) else {
                    continue;
                };
                let opposite = direction.opposite().index();
                let Some(other_cell) = self.neighbor(cell, opposite) else {
                    continue;
                };
                let model = self.model;
                let Some(supported) = model.reverse_list.get(dir * model.count + removed) else {
                    continue;
                };
                to_ban.clear();
                for &pattern in supported {
                    let at = self.support_index(other_cell, dir, pattern);
                    let support = &mut self.supports[at];
                    *support -= 1;
                    self.trail.push(TrailEntry::SupportDecremented {
                        cell: other_cell,
                        dir,
                        pattern,
                    });
                    if *support == 0 {
                        to_ban.push(pattern);
                    }
                }
                for &pattern in &to_ban {
                    if self.ban(other_cell, pattern, stack) && self.remaining[other_cell] == 0 {
                        self.last_reason = "adjacency support exhausted".to_string();
                        return false;
                    }
                }
            }
        }
        true
    }

    fn check_counts(&mut self, stack: &mut Vec<(usize, usize)>) -> bool {
        for ci in 0..self.counts.len() {
            let yes = self.counts[ci].yes_count;
            let maybe = self.counts[ci].maybe_count;
            let min = self.counts[ci].min;
            let max = self.counts[ci].max;

            if let Some(max_v) = max {
                if yes > max_v {
                    self.last_reason = format!("count constraint exceeded maximum ({yes} > {max_v})");
                    return false;
                }
                if yes == max_v && maybe > 0 {
                    let mask = self.counts[ci].mask.clone();
                    for cell in 0..self.cells {
                        if cell_quadstate(self.remaining[cell], self.counts[ci].in_set[cell])
                            == Quadstate::Maybe
                            && !self.ban_mask(cell, &mask, stack)
                        {
                            self.last_reason = "count maximum ban emptied a cell domain".to_string();
                            return false;
                        }
                    }
                }
            }
            if let Some(min_v) = min {
                if yes + maybe < min_v {
                    self.last_reason = format!(
                        "count constraint cannot reach minimum ({} < {min_v})",
                        yes + maybe
                    );
                    return false;
                }
                if yes + maybe == min_v && maybe > 0 {
                    let mask = self.counts[ci].mask.clone();
                    for cell in 0..self.cells {
                        if cell_quadstate(self.remaining[cell], self.counts[ci].in_set[cell])
                            == Quadstate::Maybe
                            && !self.restrict_cell(cell, &mask, stack)
                        {
                            self.last_reason = "count minimum selection emptied a cell domain".to_string();
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn check_paths(&mut self, stack: &mut Vec<(usize, usize)>) -> bool {
        for pi in 0..self.paths.len() {
            let stride = self.paths[pi].stride;
            let dirs = self.paths[pi].dirs_per_cell;
            let edged = self.paths[pi].edged;
            let single_component = self.paths[pi].single_component;
            let nodes = self.paths[pi].graph_neighbors.len();

            let mut could_be_path = vec![false; nodes];
            let mut must_be_path = vec![false; nodes];
            let mut must_be_relevant = vec![false; nodes];

            for cell in 0..self.cells {
                let center = cell * stride;
                let cp = self.paths[pi].could_be_path(cell);
                let mp = self.paths[pi].must_be_path(cell, &self.remaining);
                could_be_path[center] = cp;
                must_be_path[center] = mp;
                if single_component && mp {
                    must_be_relevant[center] = true;
                }
                if edged {
                    for d in 0..dirs {
                        could_be_path[center + 1 + d] = self.paths[pi].could_be_exit(cell, d);
                        must_be_path[center + 1 + d] = self.paths[pi].must_be_exit(cell, d, &self.remaining);
                    }
                }
            }
            for &ep in &self.paths[pi].endpoints {
                must_be_relevant[ep * stride] = true;
            }

            let info = get_articulation_points(
                &self.paths[pi].graph_neighbors,
                &could_be_path,
                Some(&must_be_relevant),
            );
            if info.unreachable_relevant {
                self.last_reason = "path endpoint cannot hold a path tile".to_string();
                return false;
            }
            if info.component_count > 1 {
                self.last_reason = format!(
                    "path constraint split into {} disconnected components",
                    info.component_count
                );
                return false;
            }

            // Force every articulation node onto the path (or matching directional exit).
            let mut select_centers = Vec::new();
            let mut select_exits = Vec::new();
            for (node, (&art, &must)) in info.is_articulation.iter().zip(must_be_path.iter()).enumerate() {
                if art && !must {
                    let cell = node / stride;
                    let slot = node % stride;
                    if slot == 0 {
                        select_centers.push(cell);
                    } else {
                        select_exits.push((cell, slot - 1));
                    }
                }
            }
            if !select_centers.is_empty() {
                let mask = self.paths[pi].path_mask.clone();
                for cell in select_centers {
                    if !self.restrict_cell(cell, &mask, stack) {
                        self.last_reason = "articulation point has no path tile".to_string();
                        return false;
                    }
                }
            }
            if !select_exits.is_empty() {
                let exit_masks = self.paths[pi].exit_masks.clone();
                for (cell, dir_idx) in select_exits {
                    if !self.restrict_cell(cell, &exit_masks[dir_idx], stack) {
                        self.last_reason = "articulation exit has no matching tile".to_string();
                        return false;
                    }
                }
            }

            // In single-component mode, any path cell outside the sole component cannot be a path.
            if single_component && info.component_count == 1 {
                let mut ban_cells = Vec::new();
                for cell in 0..self.cells {
                    let center = cell * stride;
                    if info.component[center].is_none() && could_be_path[center] {
                        ban_cells.push(cell);
                    }
                }
                if !ban_cells.is_empty() {
                    let mask = self.paths[pi].path_mask.clone();
                    for cell in ban_cells {
                        if !self.ban_mask(cell, &mask, stack) {
                            self.last_reason =
                                "banning unreachable path component emptied a cell".to_string();
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn propagate_all(&mut self, stack: &mut Vec<(usize, usize)>) -> bool {
        loop {
            if !self.propagate_ac4(stack) {
                return false;
            }
            if !self.check_counts(stack) {
                return false;
            }
            if !stack.is_empty() {
                continue;
            }
            if !self.check_paths(stack) {
                return false;
            }
            if stack.is_empty() {
                return true;
            }
        }
    }

    fn undo_to(&mut self, target_len: usize) {
        while self.trail.len() > target_len {
            let Some(entry) = self.trail.pop() else {
                break;
            };
            match entry {
                TrailEntry::Removed { cell, pattern } => {
                    let rem_before = self.remaining[cell];
                    self.possible[cell * self.model.count + pattern] = true;
                    self.remaining[cell] = rem_before + 1;
                    self.weight_sum[cell] += self.model.weights[pattern];
                    self.weight_log_sum[cell] += self.model.weight_log_weight[pattern];
                    self.entropy_dirty[cell] = true;
                    for ct in &mut self.counts {
                        ct.on_undo(cell, pattern, rem_before);
                    }
                    for pt in &mut self.paths {
                        pt.on_undo(cell, pattern);
                    }
                }
                TrailEntry::SupportDecremented { cell, dir, pattern } => {
                    let at = self.support_index(cell, dir, pattern);
                    self.supports[at] += 1;
                }
            }
        }
    }

    fn recompute_sums(&mut self, cell: usize) -> f64 {
        let count = self.model.count;
        let mut total = 0.0;
        let mut logged = 0.0;
        for pattern in 0..count {
            if self.possible[cell * count + pattern] {
                total += self.model.weights[pattern];
                logged += self.model.weight_log_weight[pattern];
            }
        }
        self.weight_sum[cell] = total;
        self.weight_log_sum[cell] = logged;
        total
    }

    fn cell_entropy(&mut self, cell: usize) -> f64 {
        if self.entropy_dirty[cell] {
            let mut total = self.weight_sum[cell];
            if !(total > 0.0 && total.is_finite()) {
                total = self.recompute_sums(cell);
            }
            let entropy = if total > 0.0 && total.is_finite() {
                detmath::log2(total) - self.weight_log_sum[cell] / total + self.noise[cell]
            } else {
                self.noise[cell]
            };
            self.entropy_cache[cell] = entropy;
            self.entropy_dirty[cell] = false;
        }
        self.entropy_cache[cell]
    }

    /// Selects the next undecided cell using minimum entropy, guided by DeBroglie's
    /// `FollowPathHeuristic` while a path constraint's endpoints are not yet committed.
    fn choose_cell(&mut self) -> Option<usize> {
        let active_path = self.paths.iter().position(|pt| {
            pt.use_pick_heuristic && !pt.endpoints.is_empty() && !pt.endpoints_committed(&self.remaining)
        });

        let mut best_high: Option<(usize, f64)> = None;
        let mut best_med: Option<(usize, f64)> = None;
        let mut best_any: Option<(usize, f64)> = None;

        for cell in 0..self.cells {
            if self.remaining[cell] <= 1 {
                continue;
            }
            let entropy = self.cell_entropy(cell);
            if !entropy.is_finite() {
                continue;
            }
            if best_any.is_none_or(|(_, be)| entropy < be) {
                best_any = Some((cell, entropy));
            }
            if let Some(pi) = active_path {
                let is_must = self.paths[pi].must_be_path(cell, &self.remaining);
                if is_must {
                    if best_high.is_none_or(|(_, be)| entropy < be) {
                        best_high = Some((cell, entropy));
                    }
                    continue;
                }
                if !self.paths[pi].could_be_path(cell) {
                    continue;
                }
                let edged = self.paths[pi].edged;
                let dirs = self.paths[pi].dirs_per_cell;
                let mut touches_frontier = false;
                for dir_idx in 0..dirs {
                    let Some(nb) = self.neighbor(cell, dir_idx) else {
                        continue;
                    };
                    if edged {
                        if let Some(dir) = Direction::from_index(dir_idx) {
                            let opp = dir.opposite().index();
                            if self.paths[pi].must_be_exit(nb, opp, &self.remaining)
                                && self.paths[pi].could_be_exit(cell, dir_idx)
                            {
                                touches_frontier = true;
                                break;
                            }
                        }
                    } else if self.paths[pi].must_be_path(nb, &self.remaining) {
                        touches_frontier = true;
                        break;
                    }
                }
                if touches_frontier && best_med.is_none_or(|(_, be)| entropy < be) {
                    best_med = Some((cell, entropy));
                }
            }
        }

        best_high.or(best_med).or(best_any).map(|(cell, _)| cell)
    }

    fn choose_pattern(&mut self, cell: usize) -> usize {
        let count = self.model.count;
        let total = self.recompute_sums(cell);
        let mut fallback = 0usize;
        let mut draw = self.rng.f64() * total;
        for pattern in 0..count {
            if !self.possible[cell * count + pattern] {
                continue;
            }
            fallback = pattern;
            let weight = self.model.weights[pattern];
            if draw < weight {
                return pattern;
            }
            draw -= weight;
        }
        fallback
    }

    fn collapse_and_propagate(&mut self, cell: usize, pattern: usize) -> bool {
        let mut stack = Vec::new();
        for other in 0..self.model.count {
            if other != pattern {
                self.ban(cell, other, &mut stack);
            }
        }
        if self.remaining[cell] == 0 {
            return false;
        }
        self.propagate_all(&mut stack)
    }

    fn forbid_and_propagate(&mut self, cell: usize, pattern: usize) -> bool {
        let mut stack = Vec::new();
        self.ban(cell, pattern, &mut stack);
        if self.remaining[cell] == 0 {
            return false;
        }
        self.propagate_all(&mut stack)
    }

    /// Runs DeBroglie's optional `Eager` count initialization.
    fn apply_eager_counts(&mut self) -> bool {
        let mut stack = Vec::new();
        for ci in 0..self.counts.len() {
            if !self.counts[ci].eager {
                continue;
            }
            let min = self.counts[ci].min;
            let max = self.counts[ci].max;
            let mask = self.counts[ci].mask.clone();
            // Eagerly seed `min` cells when a lower bound is present, else ban until `max` holds.
            if let Some(target_min) = min {
                while self.counts[ci].yes_count < target_min {
                    let maybe_cells: Vec<usize> = (0..self.cells)
                        .filter(|&c| {
                            cell_quadstate(self.remaining[c], self.counts[ci].in_set[c]) == Quadstate::Maybe
                        })
                        .collect();
                    if maybe_cells.is_empty() {
                        break;
                    }
                    let pick_idx = (self.rng.f64() * maybe_cells.len() as f64) as usize;
                    let cell = maybe_cells[pick_idx.min(maybe_cells.len() - 1)];
                    self.made_random_choice = true;
                    if !self.restrict_cell(cell, &mask, &mut stack) || !self.propagate_all(&mut stack) {
                        return false;
                    }
                }
            } else if let Some(target_max) = max {
                while self.counts[ci].yes_count + self.counts[ci].maybe_count > target_max {
                    let maybe_cells: Vec<usize> = (0..self.cells)
                        .filter(|&c| {
                            cell_quadstate(self.remaining[c], self.counts[ci].in_set[c]) == Quadstate::Maybe
                        })
                        .collect();
                    if maybe_cells.is_empty() {
                        break;
                    }
                    let pick_idx = (self.rng.f64() * maybe_cells.len() as f64) as usize;
                    let cell = maybe_cells[pick_idx.min(maybe_cells.len() - 1)];
                    self.made_random_choice = true;
                    if !self.ban_mask(cell, &mask, &mut stack) || !self.propagate_all(&mut stack) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn backtrack(
        &mut self,
        max_backtracks: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), AttemptOutcome> {
        loop {
            if cancelled() {
                return Err(AttemptOutcome::Cancelled);
            }
            let Some(decision) = self.decisions.pop() else {
                if self.made_random_choice {
                    return Err(AttemptOutcome::GaveUp(self.backtracks_used));
                }
                return Err(AttemptOutcome::Unsatisfiable(self.last_reason.clone()));
            };
            if self.backtracks_used >= max_backtracks {
                return Err(AttemptOutcome::GaveUp(self.backtracks_used));
            }
            self.backtracks_used += 1;
            self.undo_to(decision.trail_checkpoint);
            if self.forbid_and_propagate(decision.cell, decision.pattern) {
                return Ok(());
            }
        }
    }

    fn run(&mut self, max_backtracks: usize, cancelled: &dyn Fn() -> bool) -> AttemptOutcome {
        loop {
            if cancelled() {
                return AttemptOutcome::Cancelled;
            }
            let Some(cell) = self.choose_cell() else {
                return AttemptOutcome::Solved(self.solved_tiles(), self.backtracks_used);
            };
            let pattern = self.choose_pattern(cell);
            self.decisions.push(Decision {
                cell,
                pattern,
                trail_checkpoint: self.trail.len(),
            });
            if !self.collapse_and_propagate(cell, pattern)
                && let Err(stop) = self.backtrack(max_backtracks, cancelled)
            {
                return stop;
            }
        }
    }

    fn solved_tiles(&self) -> Vec<TileId> {
        let mut out = Vec::with_capacity(self.cells);
        for cell in 0..self.cells {
            let mut chosen = 0usize;
            for pattern in 0..self.model.count {
                if self.possible[cell * self.model.count + pattern] {
                    chosen = pattern;
                    break;
                }
            }
            out.push(chosen);
        }
        out
    }
}

fn validate_request(
    model: &CompiledModel,
    overlap: Option<(usize, &[u32])>,
    size: GridSize,
    constraints: &CellConstraints,
    global: &GlobalConstraints,
) -> Result<usize, WfcConstraintError> {
    if size.width == 0 || size.height == 0 || size.depth == 0 {
        return Err(WfcConstraintError::InvalidModel(
            "output grid dimensions must all be non-zero".to_string(),
        ));
    }
    let Some(cells) = size.cell_count() else {
        return Err(WfcConstraintError::InvalidModel(
            "output grid dimensions overflow".to_string(),
        ));
    };
    if cells > MAX_CELLS {
        return Err(WfcConstraintError::InvalidModel(format!(
            "output grid of {cells} cells exceeds the {MAX_CELLS}-cell limit"
        )));
    }
    if let Some((dims, _)) = overlap
        && dims != size.dimensions()
    {
        return Err(WfcConstraintError::InvalidModel(format!(
            "the model is {dims}D but the output size {size:?} is {}D",
            size.dimensions()
        )));
    }
    for (coord, allowed) in constraints.iter() {
        if size.index(coord[0], coord[1], coord[2]).is_none() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "constraint cell {coord:?} is outside the output size {size:?}"
            )));
        }
        if allowed.is_empty() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "constraint cell {coord:?} allows no tiles"
            )));
        }
        for &tile in allowed {
            if tile >= model.count {
                return Err(WfcConstraintError::InvalidModel(format!(
                    "constraint cell {coord:?} allows tile {tile} but the model has only {} tiles",
                    model.count
                )));
            }
        }
    }
    for (i, border) in global.borders.iter().enumerate() {
        if !border.ban && border.tiles.is_empty() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "border constraint {i} allows no tiles"
            )));
        }
        for &tile in &border.tiles {
            if tile >= model.count {
                return Err(WfcConstraintError::InvalidModel(format!(
                    "border constraint {i} names tile {tile} but the model has only {} tiles",
                    model.count
                )));
            }
        }
    }
    for (i, count) in global.counts.iter().enumerate() {
        if count.tiles.is_empty() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "count constraint {i} names no tiles"
            )));
        }
        for &tile in &count.tiles {
            if tile >= model.count {
                return Err(WfcConstraintError::InvalidModel(format!(
                    "count constraint {i} names tile {tile} but the model has only {} tiles",
                    model.count
                )));
            }
        }
        if let (Some(lo), Some(hi)) = (count.min, count.max)
            && lo > hi
        {
            return Err(WfcConstraintError::InvalidModel(format!(
                "count constraint {i} has min ({lo}) greater than max ({hi})"
            )));
        }
    }
    for (i, path) in global.paths.iter().enumerate() {
        if path.tiles.is_empty() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "path constraint {i} names no tiles"
            )));
        }
        for &tile in &path.tiles {
            if tile >= model.count {
                return Err(WfcConstraintError::InvalidModel(format!(
                    "path constraint {i} names tile {tile} but the model has only {} tiles",
                    model.count
                )));
            }
        }
        for &ep in &path.endpoints {
            if size.index(ep[0], ep[1], ep[2]).is_none() {
                return Err(WfcConstraintError::InvalidModel(format!(
                    "path constraint {i} endpoint {ep:?} is outside the output size {size:?}"
                )));
            }
        }
        if let PathConnectivity::TileExits(exits) = &path.connectivity
            && exits.len() != model.count
        {
            return Err(WfcConstraintError::InvalidModel(format!(
                "path constraint {i} exits table has length {} but model has {} tiles",
                exits.len(),
                model.count
            )));
        }
    }
    let count = model.count;
    let Some(domain_len) = cells.checked_mul(count) else {
        return Err(WfcConstraintError::InvalidModel(
            "grid times tile count overflows".to_string(),
        ));
    };
    let Some(support_len) = domain_len.checked_mul(6) else {
        return Err(WfcConstraintError::InvalidModel(
            "support table size overflows".to_string(),
        ));
    };
    if support_len > MAX_SUPPORT_ENTRIES {
        return Err(WfcConstraintError::InvalidModel(format!(
            "{cells} cells x {count} tiles needs {support_len} support counters, over the \
             {MAX_SUPPORT_ENTRIES} limit"
        )));
    }
    Ok(cells)
}

fn derive_attempt_seed(base_seed: u64, attempt: usize) -> u64 {
    if attempt == 0 {
        return base_seed;
    }
    // SplitMix64 mixing so each restart gets an independent, deterministic RNG stream.
    let mut z = base_seed.wrapping_add((attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

struct AttemptInput<'a> {
    model: &'a CompiledModel,
    size: GridSize,
    cells: usize,
    constraints: &'a CellConstraints,
    global: &'a GlobalConstraints,
    opts: &'a WfcOptions,
}

fn run_single_attempt(
    input: &AttemptInput<'_>,
    seed: u64,
    max_backtracks: usize,
    cancelled: &dyn Fn() -> bool,
) -> AttemptOutcome {
    let AttemptInput {
        model,
        size,
        cells,
        constraints,
        global,
        opts,
    } = *input;
    let count = model.count;
    let domain_len = cells * count;
    let support_len = domain_len * 6;
    let mut neighbors = vec![-1i64; cells * 6];
    for cell in 0..cells {
        if let Some(coord) = size.coords(cell) {
            for dir in Direction::ALL_3D {
                if let Some(other) = neighbor_index(size, coord, dir, opts.boundary) {
                    neighbors[cell * 6 + dir.index()] = other as i64;
                }
            }
        }
    }
    let mut rng = Rng::new(seed);
    let noise: Vec<f64> = (0..cells).map(|_| rng.f64() * 1e-6).collect();
    let full_weight: f64 = model.weights.iter().sum();
    let full_weight_log: f64 = model.weight_log_weight.iter().sum();
    let count_trackers: Vec<CountTracker> = global
        .counts
        .iter()
        .map(|c| CountTracker::new(count, cells, c))
        .collect();
    let path_trackers: Vec<PathTracker> = global
        .paths
        .iter()
        .map(|p| PathTracker::new(size, count, &neighbors, p))
        .collect();

    let mut solver = ConstrainedSolver {
        model,
        cells,
        neighbors,
        possible: vec![true; domain_len],
        remaining: vec![count; cells],
        supports: vec![1; support_len],
        weight_sum: vec![full_weight; cells],
        weight_log_sum: vec![full_weight_log; cells],
        noise,
        entropy_cache: vec![f64::INFINITY; cells],
        entropy_dirty: vec![true; cells],
        trail: Vec::new(),
        decisions: Vec::new(),
        counts: count_trackers,
        paths: path_trackers,
        backtracks_used: 0,
        made_random_choice: false,
        last_reason: String::new(),
        rng,
    };

    for cell in 0..cells {
        for dir in 0..6 {
            if solver.neighbor(cell, dir).is_none() {
                continue;
            }
            for pattern in 0..count {
                let support = model.allowed_list[dir * count + pattern].len() as i32;
                let at = solver.support_index(cell, dir, pattern);
                solver.supports[at] = support;
            }
        }
    }

    let mut stack: Vec<(usize, usize)> = Vec::new();
    // 1. Patterns with zero initial support in any present direction.
    for cell in 0..cells {
        for pattern in 0..count {
            let unsupported = (0..6).any(|dir| {
                solver.neighbor(cell, dir).is_some()
                    && solver.supports[solver.support_index(cell, dir, pattern)] == 0
            });
            if unsupported {
                solver.ban(cell, pattern, &mut stack);
            }
        }
    }
    // 2. Per-cell pre-constraints.
    for (coord, allowed) in constraints.iter() {
        if let Some(cell) = size.index(coord[0], coord[1], coord[2]) {
            let mut keep = vec![false; count];
            for &tile in allowed {
                keep[tile] = true;
            }
            if !solver.restrict_cell(cell, &keep, &mut stack) {
                return AttemptOutcome::Unsatisfiable(format!(
                    "cell constraint at {coord:?} leaves no valid tile"
                ));
            }
        }
    }
    // 3. Border constraints (intersecting cleanly with existing domains).
    for border in &global.borders {
        let mut mask = vec![false; count];
        for &tile in &border.tiles {
            mask[tile] = true;
        }
        for z in 0..size.depth {
            for y in 0..size.height {
                for x in 0..size.width {
                    if !border.matches_cell(size, x, y, z) {
                        continue;
                    }
                    if let Some(cell) = size.index(x, y, z) {
                        let ok = if border.ban {
                            solver.ban_mask(cell, &mask, &mut stack)
                        } else {
                            solver.restrict_cell(cell, &mask, &mut stack)
                        };
                        if !ok {
                            return AttemptOutcome::Unsatisfiable(format!(
                                "border constraint at ({x}, {y}, {z}) conflicts with cell domains"
                            ));
                        }
                    }
                }
            }
        }
    }
    // 4. Path endpoints must hold a path tile.
    for pi in 0..solver.paths.len() {
        let mask = solver.paths[pi].path_mask.clone();
        let endpoints = solver.paths[pi].endpoints.clone();
        for ep in endpoints {
            if !solver.restrict_cell(ep, &mask, &mut stack) {
                return AttemptOutcome::Unsatisfiable(
                    "path endpoint conflicts with border or cell constraints".to_string(),
                );
            }
        }
    }
    for cell in 0..cells {
        if solver.remaining[cell] == 0 {
            return AttemptOutcome::Unsatisfiable("initial constraints empty a cell".to_string());
        }
    }
    if !solver.propagate_all(&mut stack) {
        return AttemptOutcome::Unsatisfiable(solver.last_reason);
    }
    // Initial bans are deterministic problem facts and must never be undone.
    solver.trail.clear();
    if !solver.apply_eager_counts() {
        return if solver.made_random_choice {
            AttemptOutcome::GaveUp(0)
        } else {
            AttemptOutcome::Unsatisfiable(solver.last_reason)
        };
    }
    solver.trail.clear();
    solver.run(max_backtracks, cancelled)
}

/// Solves `model` on `size` under both per-cell `constraints` and `global` constraints.
///
/// # Errors
///
/// Returns [`WfcConstraintError::InvalidModel`] on malformed input,
/// [`WfcConstraintError::Unsatisfiable`] when no valid grid exists, and
/// [`WfcConstraintError::GaveUp`] when the bounded backtrack/restart budget is exhausted.
pub fn solve_constrained(
    model: &WfcModel,
    size: GridSize,
    constraints: &CellConstraints,
    global: &GlobalConstraints,
    seed: u64,
    opts: &WfcOptions,
) -> Result<WfcGrid, WfcConstraintError> {
    solve_constrained_with_stats(model, size, constraints, global, seed, opts).map(|(g, _)| g)
}

/// Solves `model` under `global` constraints and reports attempt, backtrack and block-repair counts.
///
/// # Errors
///
/// As [`solve_constrained`].
pub fn solve_constrained_with_stats(
    model: &WfcModel,
    size: GridSize,
    constraints: &CellConstraints,
    global: &GlobalConstraints,
    seed: u64,
    opts: &WfcOptions,
) -> Result<(WfcGrid, WfcConstrainedStats), WfcConstraintError> {
    solve_constrained_cancellable(model, size, constraints, global, seed, opts, &|| false)
}

/// [`solve_constrained_with_stats`] with a cancellation callback checked on each decision and
/// backtrack.
///
/// # Errors
///
/// As [`solve_constrained`], plus [`WfcConstraintError::Cancelled`].
pub fn solve_constrained_cancellable(
    model: &WfcModel,
    size: GridSize,
    constraints: &CellConstraints,
    global: &GlobalConstraints,
    seed: u64,
    opts: &WfcOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<(WfcGrid, WfcConstrainedStats), WfcConstraintError> {
    let (compiled, overlap) = model.compiled_and_overlap();
    let cells = validate_request(compiled, overlap, size, constraints, global)?;

    if global.is_empty() {
        let grid =
            solve_cancellable(model, size, constraints, seed, opts, cancelled).map_err(|e| match e {
                WfcError::InvalidModel(m) => WfcConstraintError::InvalidModel(m),
                WfcError::Contradiction => WfcConstraintError::Unsatisfiable(e.to_string()),
                WfcError::BacktrackLimit => WfcConstraintError::GaveUp {
                    attempts: 1,
                    backtracks: opts.max_backtracks,
                },
                WfcError::Cancelled => WfcConstraintError::Cancelled,
            })?;
        return Ok((
            grid,
            WfcConstrainedStats {
                attempts: 1,
                backtracks: 0,
                block_repairs: 0,
            },
        ));
    }

    let total_attempts = global.max_restarts.saturating_add(1);
    let per_attempt_budget = if opts.max_backtracks == 0 {
        0
    } else if total_attempts == 1 {
        opts.max_backtracks
    } else {
        (opts.max_backtracks / total_attempts).max(1)
    };

    let attempt_input = AttemptInput {
        model: compiled,
        size,
        cells,
        constraints,
        global,
        opts,
    };
    let mut total_backtracks = 0usize;
    let mut attempts_run = 0usize;
    for attempt in 0..total_attempts {
        if cancelled() {
            return Err(WfcConstraintError::Cancelled);
        }
        attempts_run += 1;
        let attempt_seed = derive_attempt_seed(seed, attempt);
        let remaining_budget = if opts.max_backtracks == 0 {
            0
        } else {
            let left = opts.max_backtracks.saturating_sub(total_backtracks);
            if attempt + 1 == total_attempts {
                left
            } else {
                left.min(per_attempt_budget)
            }
        };
        match run_single_attempt(&attempt_input, attempt_seed, remaining_budget, cancelled) {
            AttemptOutcome::Solved(tiles, bt) => {
                total_backtracks += bt;
                let values: Vec<u32> = match overlap {
                    Some((_, origins)) => tiles
                        .iter()
                        .map(|t| origins.get(*t).copied().unwrap_or(0))
                        .collect(),
                    None => tiles.iter().map(|t| *t as u32).collect(),
                };
                return Ok((
                    WfcGrid::from_raw(size, tiles, values),
                    WfcConstrainedStats {
                        attempts: attempts_run,
                        backtracks: total_backtracks,
                        block_repairs: 0,
                    },
                ));
            }
            AttemptOutcome::Unsatisfiable(reason) => {
                return Err(WfcConstraintError::Unsatisfiable(reason));
            }
            AttemptOutcome::GaveUp(bt) => {
                total_backtracks += bt;
                if opts.max_backtracks > 0 && total_backtracks >= opts.max_backtracks {
                    break;
                }
            }
            AttemptOutcome::Cancelled => return Err(WfcConstraintError::Cancelled),
        }
    }

    // Bounded Model Synthesis sub-block repair fallback: solve a relaxed grid (keeping cell pins
    // and borders) and attempt localized sub-block re-synthesis against the full global constraints.
    if global.block_repair_attempts > 0
        && (!global.counts.is_empty() || !global.paths.is_empty())
        && !cancelled()
    {
        let relaxed = GlobalConstraints {
            borders: global.borders.clone(),
            counts: Vec::new(),
            paths: Vec::new(),
            max_restarts: 2,
            block_repair_attempts: 0,
        };
        let repair_ctx = BlockModifyContext {
            model,
            base_constraints: constraints,
            global,
            opts,
        };
        if let Ok((seed_grid, _)) = solve_constrained_cancellable(
            model,
            size,
            constraints,
            &relaxed,
            derive_attempt_seed(seed, attempts_run + 1),
            &WfcOptions {
                boundary: opts.boundary,
                max_backtracks: opts.max_backtracks.min(1_000),
            },
            cancelled,
        ) && let Some((repaired, repair_steps)) = repair_grid_with_blocks(
            &repair_ctx,
            &seed_grid,
            derive_attempt_seed(seed, attempts_run + 2),
            global.block_repair_attempts,
            cancelled,
        ) {
            return Ok((
                repaired,
                WfcConstrainedStats {
                    attempts: attempts_run,
                    backtracks: total_backtracks,
                    block_repairs: repair_steps,
                },
            ));
        }
    }

    Err(WfcConstraintError::GaveUp {
        attempts: attempts_run,
        backtracks: total_backtracks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wfc::{TileDef, TiledModel};

    #[test]
    fn articulation_points_find_bridge_and_ignore_cycle() {
        // Chain 0 - 1 - 2 with endpoints 0 and 2: node 1 is the unique articulation point.
        let chain = vec![vec![1], vec![0, 2], vec![1]];
        let info = get_articulation_points(&chain, &[true, true, true], Some(&[true, false, true]));
        assert_eq!(info.component_count, 1);
        assert!(!info.unreachable_relevant);
        assert_eq!(info.is_articulation, vec![false, true, false]);

        // Cycle 0 - 1 - 3 - 2 - 0 with endpoints 0 and 3: no articulation point.
        let cycle = vec![vec![1, 2], vec![0, 3], vec![0, 3], vec![1, 2]];
        let info = get_articulation_points(
            &cycle,
            &[true, true, true, true],
            Some(&[true, false, false, true]),
        );
        assert_eq!(info.component_count, 1);
        assert_eq!(info.is_articulation, vec![false, false, false, false]);

        // Removing node 2 makes node 1 an articulation point.
        let info = get_articulation_points(
            &cycle,
            &[true, true, false, true],
            Some(&[true, false, false, true]),
        );
        assert_eq!(info.component_count, 1);
        assert_eq!(info.is_articulation, vec![false, true, false, false]);

        // Removing both 1 and 2 splits 0 and 3 into two components.
        let info = get_articulation_points(
            &cycle,
            &[true, false, false, true],
            Some(&[true, false, false, true]),
        );
        assert_eq!(info.component_count, 2);
    }

    #[test]
    fn block_repair_modifies_sub_block_and_keeps_boundary_intact() {
        let model = WfcModel::Tiled(
            TiledModel::new(
                vec![TileDef::with_weight("a", 1.0), TileDef::with_weight("b", 1.0)],
                Vec::new(),
            )
            .expect("model"),
        );
        let size = GridSize::new_2d(6, 6);
        let initial = crate::wfc::solve(&model, size, &CellConstraints::new(), 1, &WfcOptions::default())
            .expect("initial");
        let window =
            crate::wfc_block_repair::BlockWindow::clamped(size, [1, 1, 0], [4, 4, 1]).expect("window");
        let global = GlobalConstraints::new().with_count(CountConstraint::range(vec![1], 14, 22));
        let pins = CellConstraints::new();
        let opts = WfcOptions::default();
        let ctx = BlockModifyContext {
            model: &model,
            base_constraints: &pins,
            global: &global,
            opts: &opts,
        };
        let modified = crate::wfc_block_repair::modify_block(&ctx, &initial, window, 99, &|| false)
            .expect("block modification should succeed");
        // Exterior boundary cells outside [1..5, 1..5] stay bit-identical to `initial`.
        for y in 0..6 {
            for x in 0..6 {
                if !window.contains([x, y, 0]) {
                    assert_eq!(modified.get_2d(x, y), initial.get_2d(x, y));
                }
            }
        }
        assert!(verify_global_constraints(&modified, Boundary::Fixed, &global));
    }
}
