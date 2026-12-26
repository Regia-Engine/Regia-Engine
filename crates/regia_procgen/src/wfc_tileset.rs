// SPDX-License-Identifier: MPL-2.0
//! Versioned socket tile set for wave-function collapse (`.wfctiles.ron`, `wfc-tileset` v1).
//!
//! A tile set names each tile, a positive weight, and a socket label on each side. Two tiles may
//! share an edge when the labels that face each other are allowed to meet. [`generate`] compiles
//! that table into a [`crate::wfc::TiledModel`] and runs the existing seeded solver, including
//! cells pinned in advance and cells already occupied by level geometry.
//!
//! Socket order is east, south, west, north, then up and down: the same clockwise order as
//! [`crate::wfc::SocketTile`], with `y` growing south. An empty `up` or `down` label leaves that
//! vertical side unconstrained. `match_mode` `"same"` (the default) lets two facing labels meet
//! when they are equal, or, when `connections` is non-empty, only when that list names the pair.
//! `"edge"` uses Wang edge matching: a label meets the reverse of the facing label, and any pair
//! in `connections` is also allowed.
//!
//! Version 0 is a versionless file whose tiles carry `edge: [east, south, west, north]`. It is
//! two-dimensional and uses `"same"` matching. [`migrate_wfc_tileset`] writes version 1.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::wfc::{
    Boundary, CellConstraints, Direction, GridSize, TileDef, TileId, TiledModel, WfcError, WfcGrid, WfcModel,
    WfcOptions, solve_with_stats,
};
use crate::wfc_constraints::{
    GlobalConstraints, WfcConstrainedStats, WfcConstraintError, solve_constrained_with_stats,
};

/// Registry name (`docs/formats/format-hashes.ron`, `regia upgrade-project`).
pub const WFC_TILESET_FORMAT: &str = "wfc-tileset";

/// File suffix the upgrade registry recognizes.
pub const WFC_TILESET_SUFFIX: &str = ".wfctiles.ron";

/// Current `.wfctiles.ron` version. Version 1 is the first published shape.
pub const WFC_TILESET_FORMAT_VERSION: u32 = 1;

/// BLAKE3 of [`wfc_tileset_schema_fingerprint`], recorded in `docs/formats/format-hashes.ron`.
pub const WFC_TILESET_SCHEMA_HASH: &str = "3d15e9f1af605ea068fcd311c51409833036b845c3f86a8ede98fc2d2575912d";

fn default_weight() -> f64 {
    1.0
}

fn default_match_mode() -> String {
    "same".to_string()
}

/// How facing socket labels are allowed to meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchMode {
    /// Equal labels meet. A non-empty connection list replaces that rule.
    Same,
    /// A label meets the character-reverse of the facing label. Listed pairs also meet.
    Edge,
}

/// One socket label on each side of a tile.
///
/// Horizontal labels are read clockwise from the east (`y` grows south). Empty `up` and `down`
/// leave the vertical sides unconstrained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WfcSockets {
    /// Socket facing east (`+x`).
    #[serde(default)]
    pub east: String,
    /// Socket facing south (`+y`).
    #[serde(default)]
    pub south: String,
    /// Socket facing west (`-x`).
    #[serde(default)]
    pub west: String,
    /// Socket facing north (`-y`).
    #[serde(default)]
    pub north: String,
    /// Socket facing up (`+z`). Empty means this side is unconstrained.
    #[serde(default)]
    pub up: String,
    /// Socket facing down (`-z`). Empty means this side is unconstrained.
    #[serde(default)]
    pub down: String,
}

impl WfcSockets {
    /// Four horizontal sockets and unconstrained vertical sides.
    pub fn horizontal(
        east: impl Into<String>,
        south: impl Into<String>,
        west: impl Into<String>,
        north: impl Into<String>,
    ) -> Self {
        Self {
            east: east.into(),
            south: south.into(),
            west: west.into(),
            north: north.into(),
            up: String::new(),
            down: String::new(),
        }
    }

    /// Horizontal sockets plus `up` and `down`.
    pub fn with_vertical(mut self, up: impl Into<String>, down: impl Into<String>) -> Self {
        self.up = up.into();
        self.down = down.into();
        self
    }

    fn facing(&self, direction: Direction) -> &str {
        match direction {
            Direction::East => &self.east,
            Direction::West => &self.west,
            Direction::South => &self.south,
            Direction::North => &self.north,
            Direction::Up => &self.up,
            Direction::Down => &self.down,
        }
    }
}

/// One declared tile. Each orientation is its own record; the file does not turn tiles itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WfcTileRecord {
    /// Tile name. Unique in the file, and non-empty.
    pub name: String,
    /// Relative choice weight. Finite and strictly greater than zero.
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Socket label on each side.
    pub sockets: WfcSockets,
}

/// An extra pair of socket labels that are allowed to meet, in either order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WfcSocketLink {
    /// One label.
    pub a: String,
    /// The label `a` may face.
    pub b: String,
}

/// A `.wfctiles.ron` document at [`WFC_TILESET_FORMAT_VERSION`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WfcTileSetFile {
    /// Always [`WFC_TILESET_FORMAT_VERSION`] after a successful load.
    #[serde(default)]
    pub format_version: u32,
    /// `2` or `3`. A 2D set refuses a grid whose depth is not 1.
    pub dimensions: u8,
    /// `"same"` or `"edge"`. Missing means `"same"`.
    #[serde(default = "default_match_mode")]
    pub match_mode: String,
    /// Tiles in id order. The first record is tile id 0.
    pub tiles: Vec<WfcTileRecord>,
    /// Extra label pairs. Empty means the match mode's own rule and nothing else.
    #[serde(default)]
    pub connections: Vec<WfcSocketLink>,
}

impl WfcTileSetFile {
    /// A set in `"same"` mode with no extra connections, stamped at the current version.
    pub fn new(dimensions: u8, tiles: Vec<WfcTileRecord>) -> Self {
        Self {
            format_version: WFC_TILESET_FORMAT_VERSION,
            dimensions,
            match_mode: default_match_mode(),
            tiles,
            connections: Vec::new(),
        }
    }

    /// Parses version-1 RON. A versionless file is refused here; [`migrate_wfc_tileset`] accepts it.
    ///
    /// # Errors
    ///
    /// Malformed RON, a version other than [`WFC_TILESET_FORMAT_VERSION`], or a set [`Self::check_shape`]
    /// rejects.
    pub fn from_ron(text: &str) -> Result<Self, String> {
        let file: Self = ron::from_str(text).map_err(|err| format!("wfc-tileset: {err}"))?;
        file.check_shape().map_err(|err| err.to_string())?;
        Ok(file)
    }

    /// Canonical pretty RON (`struct` names omitted) so two writes of the same value match.
    ///
    /// # Errors
    ///
    /// The serializer rejected a value. A set that passed [`Self::check_shape`] serializes.
    pub fn to_ron(&self) -> Result<String, String> {
        let pretty = regia_core::ron_pretty().struct_names(false);
        ron::ser::to_string_pretty(self, pretty).map_err(|err| format!("wfc-tileset: {err}"))
    }

    /// Checks version, dimensions, match mode, names and weights. Does not compile adjacency.
    ///
    /// # Errors
    ///
    /// [`WfcTilesetError::Invalid`] naming the field that failed.
    pub fn check_shape(&self) -> Result<(), WfcTilesetError> {
        if self.format_version != WFC_TILESET_FORMAT_VERSION {
            return Err(invalid(format!(
                "wfc-tileset format_version {} is not {WFC_TILESET_FORMAT_VERSION}",
                self.format_version
            )));
        }
        if self.dimensions != 2 && self.dimensions != 3 {
            return Err(invalid(format!(
                "wfc-tileset dimensions must be 2 or 3, got {}",
                self.dimensions
            )));
        }
        if parse_mode(&self.match_mode).is_none() {
            return Err(invalid(format!(
                "wfc-tileset match_mode must be \"same\" or \"edge\", got {}",
                self.match_mode
            )));
        }
        if self.tiles.is_empty() {
            return Err(invalid("wfc-tileset needs at least one tile"));
        }
        let mut names = BTreeSet::new();
        for tile in &self.tiles {
            if tile.name.is_empty() {
                return Err(invalid("wfc-tileset tile name must be non-empty"));
            }
            if !names.insert(tile.name.as_str()) {
                return Err(invalid(format!(
                    "wfc-tileset tile name `{}` is repeated",
                    tile.name
                )));
            }
            if !tile.weight.is_finite() || tile.weight <= 0.0 {
                return Err(invalid(format!(
                    "wfc-tileset tile `{}` has weight {}; weights must be finite and > 0",
                    tile.name, tile.weight
                )));
            }
        }
        Ok(())
    }

    /// Compiles the file into a tiled model. Tile ids are the record order.
    ///
    /// # Errors
    ///
    /// [`Self::check_shape`], or the solver rejecting the weights.
    pub fn compile(&self) -> Result<CompiledTileset, WfcTilesetError> {
        self.check_shape()?;
        let mode = parse_mode(&self.match_mode).ok_or_else(|| invalid("wfc-tileset match_mode"))?;
        let defs: Vec<TileDef> = self
            .tiles
            .iter()
            .map(|tile| TileDef::with_weight(tile.name.clone(), tile.weight))
            .collect();
        let adjacency = Adjacency {
            dimensions: self.dimensions,
            mode,
            table_empty: self.connections.is_empty(),
            links: &self.connections,
            tiles: &self.tiles,
        };
        let model =
            TiledModel::with_adjacency(defs, |a, dir, b| adjacency.allows(a, dir, b)).map_err(from_wfc)?;
        Ok(CompiledTileset { model })
    }
}

/// A tile set compiled to the solver's tiled model.
#[derive(Clone, Debug)]
pub struct CompiledTileset {
    model: TiledModel,
}

impl CompiledTileset {
    /// The tiled model [`generate`] solves.
    pub fn model(&self) -> &TiledModel {
        &self.model
    }

    /// Tile id of `name`, or `None` when the set has no such tile.
    pub fn tile_id(&self, name: &str) -> Option<TileId> {
        (0..self.model.tile_count()).find(|id| self.model.tile_name(*id) == Some(name))
    }

    /// Consumes the compiled set and returns the model.
    pub fn into_model(self) -> TiledModel {
        self.model
    }
}

/// One cell pinned to a named tile before the search starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedCell {
    /// Cell column.
    pub x: usize,
    /// Cell row (`y` grows south).
    pub y: usize,
    /// Cell layer. `0` on a 2D grid.
    pub z: usize,
    /// Tile name in the set.
    pub tile: String,
}

/// Cells already filled by level geometry, pinned to one solid tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LevelOccupancy<'a> {
    /// Occupied cells as `(x, y, z)`.
    pub cells: &'a [[usize; 3]],
    /// Tile name written into every occupied cell.
    pub solid_tile: &'a str,
}

/// One `generate` call: the tile set, the grid, the seed, and the cells that are already decided.
#[derive(Clone, Copy, Debug)]
pub struct WfcGenerateRequest<'a> {
    /// The tile set to compile and solve.
    pub tileset: &'a WfcTileSetFile,
    /// Output size. Depth must be 1 when the set is 2D.
    pub size: GridSize,
    /// Seed of the solver's generator. The same request and seed yield the same grid.
    pub seed: u64,
    /// Cells pinned to a named tile. A later entry replaces an earlier one on the same coordinate.
    pub fixed: &'a [FixedCell],
    /// Wrap every axis when true. Fixed edges when false.
    pub periodic: bool,
    /// Chronological backtrack budget. `0` stops at the first contradiction after a decision.
    pub max_backtracks: usize,
    /// Cells occupied by existing level geometry, pinned to `solid_tile`.
    pub occupancy: Option<LevelOccupancy<'a>>,
}

/// The solved grid, one tile name per cell, and the counters for that run.
#[derive(Clone, Debug, PartialEq)]
pub struct WfcGenerateResult {
    /// One tile id per cell, x-fastest.
    pub grid: WfcGrid,
    /// Tile name for each cell, in the same order as [`WfcGrid::tiles`].
    pub names: Vec<String>,
    /// Counters for this run.
    pub stats: WfcGenerateStats,
}

/// Counters [`generate`] reports with a completed grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WfcGenerateStats {
    /// The seed the request asked for.
    pub seed: u64,
    /// Number of cells in the grid.
    pub cells: usize,
    /// Chronological backtracks the search used.
    pub backtracks: usize,
    /// Cells pinned by `fixed` or by level occupancy (a cell pinned both ways counts once).
    pub constrained_cells: usize,
    /// How many distinct tile ids the grid contains.
    pub distinct_tiles: usize,
    /// Whether every adjacent pair satisfies the compiled rules.
    pub rules_ok: bool,
}

/// Why a tile-set load or a generate call failed.
///
/// A contradiction and a spent backtrack budget carry no partial grid.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum WfcTilesetError {
    /// The file or the request is malformed.
    #[error("{0}")]
    Invalid(String),
    /// The compiled model or the grid size was rejected by the solver.
    #[error("{0}")]
    Model(String),
    /// No complete grid satisfies the rules and the pins.
    #[error("WFC contradiction: no valid grid satisfies the tile set and constraints")]
    Contradiction,
    /// The backtrack budget ran out before the search proved the request.
    #[error("WFC backtrack limit reached")]
    BacktrackLimit,
}

impl WfcTilesetError {
    /// Agent `data.reason` for this failure: `wfc_tileset_invalid`, `wfc_invalid_model`,
    /// `wfc_contradiction` or `wfc_backtrack_limit`.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "wfc_tileset_invalid",
            Self::Model(_) => "wfc_invalid_model",
            Self::Contradiction => "wfc_contradiction",
            Self::BacktrackLimit => "wfc_backtrack_limit",
        }
    }
}

fn invalid(message: impl Into<String>) -> WfcTilesetError {
    WfcTilesetError::Invalid(message.into())
}

fn from_wfc(error: WfcError) -> WfcTilesetError {
    match error {
        WfcError::InvalidModel(message) => WfcTilesetError::Model(message),
        WfcError::Contradiction => WfcTilesetError::Contradiction,
        WfcError::BacktrackLimit => WfcTilesetError::BacktrackLimit,
        WfcError::Cancelled => WfcTilesetError::Model("solve cancelled".to_string()),
    }
}

fn parse_mode(text: &str) -> Option<MatchMode> {
    match text {
        "same" => Some(MatchMode::Same),
        "edge" => Some(MatchMode::Edge),
        _ => None,
    }
}

fn pair_listed(links: &[WfcSocketLink], left: &str, right: &str) -> bool {
    links
        .iter()
        .any(|link| (link.a == left && link.b == right) || (link.a == right && link.b == left))
}

fn labels_meet(mode: MatchMode, table_empty: bool, links: &[WfcSocketLink], left: &str, right: &str) -> bool {
    match mode {
        MatchMode::Same => {
            if table_empty {
                left == right
            } else {
                pair_listed(links, left, right)
            }
        }
        MatchMode::Edge => left.chars().eq(right.chars().rev()) || pair_listed(links, left, right),
    }
}

struct Adjacency<'a> {
    dimensions: u8,
    mode: MatchMode,
    table_empty: bool,
    links: &'a [WfcSocketLink],
    tiles: &'a [WfcTileRecord],
}

impl Adjacency<'_> {
    fn allows(&self, a: TileId, direction: Direction, b: TileId) -> bool {
        if self.dimensions == 2 && matches!(direction, Direction::Up | Direction::Down) {
            return true;
        }
        let Some(left_tile) = self.tiles.get(a) else {
            return false;
        };
        let Some(right_tile) = self.tiles.get(b) else {
            return false;
        };
        let left = left_tile.sockets.facing(direction);
        let right = right_tile.sockets.facing(direction.opposite());
        if matches!(direction, Direction::Up | Direction::Down) && (left.is_empty() || right.is_empty()) {
            return true;
        }
        labels_meet(self.mode, self.table_empty, self.links, left, right)
    }
}

/// Pins `occupied` cells to `solid_tile`.
///
/// The same coordinate twice keeps one pin. Coordinates outside `size`, and an unknown
/// `solid_tile`, are errors.
///
/// # Errors
///
/// [`WfcTilesetError::Invalid`] when a cell is outside `size` or the tile name is missing.
pub fn constraints_from_level(
    compiled: &CompiledTileset,
    size: GridSize,
    occupied: &[[usize; 3]],
    solid_tile: &str,
) -> Result<CellConstraints, WfcTilesetError> {
    let id = compiled.tile_id(solid_tile).ok_or_else(|| {
        invalid(format!(
            "wfc-tileset has no tile `{solid_tile}` to pin over level geometry"
        ))
    })?;
    let mut constraints = CellConstraints::new();
    for coord in occupied {
        if size.index(coord[0], coord[1], coord[2]).is_none() {
            return Err(invalid(format!(
                "level cell {coord:?} is outside the output size {size:?}"
            )));
        }
        constraints.force_one(*coord, id);
    }
    Ok(constraints)
}

/// Compiles `request.tileset` and solves it.
///
/// On success every adjacent pair satisfies the socket rules (`stats.rules_ok` is that check).
/// [`WfcTilesetError::Contradiction`] and [`WfcTilesetError::BacktrackLimit`] mean the call
/// produced no grid.
///
/// # Errors
///
/// A bad tile set, a 3D size on a 2D set, a pin outside the grid or naming an unknown tile, or a
/// solver failure mapped onto [`WfcTilesetError`].
pub fn generate(request: &WfcGenerateRequest<'_>) -> Result<WfcGenerateResult, WfcTilesetError> {
    if request.tileset.dimensions == 2 && request.size.depth != 1 {
        return Err(invalid(format!(
            "wfc-tileset is 2D but the output size {:?} has depth {}",
            request.size, request.size.depth
        )));
    }
    let compiled = request.tileset.compile()?;
    let mut constraints = match request.occupancy {
        Some(occupancy) => {
            constraints_from_level(&compiled, request.size, occupancy.cells, occupancy.solid_tile)?
        }
        None => CellConstraints::new(),
    };
    for cell in request.fixed {
        if request.size.index(cell.x, cell.y, cell.z).is_none() {
            return Err(invalid(format!(
                "fixed cell ({}, {}, {}) is outside the output size {:?}",
                cell.x, cell.y, cell.z, request.size
            )));
        }
        let id = compiled.tile_id(&cell.tile).ok_or_else(|| {
            invalid(format!(
                "wfc-tileset has no tile `{}` to pin at ({}, {}, {})",
                cell.tile, cell.x, cell.y, cell.z
            ))
        })?;
        constraints.force_one([cell.x, cell.y, cell.z], id);
    }
    let constrained_cells = constraints.len();
    let boundary = if request.periodic {
        Boundary::Periodic
    } else {
        Boundary::Fixed
    };
    let options = WfcOptions {
        boundary,
        max_backtracks: request.max_backtracks,
    };
    let model = WfcModel::Tiled(compiled.into_model());
    let (grid, run) =
        solve_with_stats(&model, request.size, &constraints, request.seed, &options).map_err(from_wfc)?;
    let rules_ok = grid.validate(&model, boundary);
    let WfcModel::Tiled(solved_model) = &model else {
        return Err(WfcTilesetError::Model(
            "compiled tile set was not a tiled model".to_string(),
        ));
    };
    let mut names = Vec::with_capacity(grid.len());
    let mut distinct = BTreeSet::new();
    for id in grid.tiles() {
        let Some(name) = solved_model.tile_name(*id) else {
            return Err(WfcTilesetError::Model(format!(
                "solved tile id {id} is outside the tile set"
            )));
        };
        names.push(name.to_string());
        distinct.insert(*id);
    }
    let cells = grid.len();
    Ok(WfcGenerateResult {
        grid,
        names,
        stats: WfcGenerateStats {
            seed: request.seed,
            cells,
            backtracks: run.backtracks,
            constrained_cells,
            distinct_tiles: distinct.len(),
            rules_ok,
        },
    })
}

/// Compiles `request.tileset` and solves it under `global` constraints (border, count and path).
///
/// Leaves `.wfctiles.ron` v1 unchanged: all global constraints are solve-request parameters.
///
/// # Errors
///
/// Returns [`WfcConstraintError::InvalidModel`] for malformed tile sets, pins or constraints,
/// [`WfcConstraintError::Unsatisfiable`] when no valid grid exists, and
/// [`WfcConstraintError::GaveUp`] when the bounded backtrack/restart budget is exhausted.
pub fn generate_constrained(
    request: &WfcGenerateRequest<'_>,
    global: &GlobalConstraints,
) -> Result<(WfcGenerateResult, WfcConstrainedStats), WfcConstraintError> {
    if request.tileset.dimensions == 2 && request.size.depth != 1 {
        return Err(WfcConstraintError::InvalidModel(format!(
            "wfc-tileset is 2D but the output size {:?} has depth {}",
            request.size, request.size.depth
        )));
    }
    let compiled = request
        .tileset
        .compile()
        .map_err(|err| WfcConstraintError::InvalidModel(err.to_string()))?;
    let mut constraints = match request.occupancy {
        Some(occupancy) => {
            constraints_from_level(&compiled, request.size, occupancy.cells, occupancy.solid_tile)
                .map_err(|err| WfcConstraintError::InvalidModel(err.to_string()))?
        }
        None => CellConstraints::new(),
    };
    for cell in request.fixed {
        if request.size.index(cell.x, cell.y, cell.z).is_none() {
            return Err(WfcConstraintError::InvalidModel(format!(
                "fixed cell ({}, {}, {}) is outside the output size {:?}",
                cell.x, cell.y, cell.z, request.size
            )));
        }
        let id = compiled.tile_id(&cell.tile).ok_or_else(|| {
            WfcConstraintError::InvalidModel(format!(
                "wfc-tileset has no tile `{}` to pin at ({}, {}, {})",
                cell.tile, cell.x, cell.y, cell.z
            ))
        })?;
        constraints.force_one([cell.x, cell.y, cell.z], id);
    }
    let constrained_cells = constraints.len();
    let boundary = if request.periodic {
        Boundary::Periodic
    } else {
        Boundary::Fixed
    };
    let options = WfcOptions {
        boundary,
        max_backtracks: request.max_backtracks,
    };
    let model = WfcModel::Tiled(compiled.into_model());
    let (grid, run_stats) =
        solve_constrained_with_stats(&model, request.size, &constraints, global, request.seed, &options)?;
    let rules_ok = grid.validate(&model, boundary);
    let WfcModel::Tiled(solved_model) = &model else {
        return Err(WfcConstraintError::InvalidModel(
            "compiled tile set was not a tiled model".to_string(),
        ));
    };
    let mut names = Vec::with_capacity(grid.len());
    let mut distinct = BTreeSet::new();
    for id in grid.tiles() {
        let Some(name) = solved_model.tile_name(*id) else {
            return Err(WfcConstraintError::InvalidModel(format!(
                "solved tile id {id} is outside the tile set"
            )));
        };
        names.push(name.to_string());
        distinct.insert(*id);
    }
    let cells = grid.len();
    Ok((
        WfcGenerateResult {
            grid,
            names,
            stats: WfcGenerateStats {
                seed: request.seed,
                cells,
                backtracks: run_stats.backtracks,
                constrained_cells,
                distinct_tiles: distinct.len(),
                rules_ok,
            },
        },
        run_stats,
    ))
}

/// Wire field names of the file, one tile, its sockets and one connection, joined for
/// `cargo xtask check-formats`.
pub fn wfc_tileset_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<WfcTileSetFile>(),
        regia_core::schema::serde_field_names::<WfcTileRecord>(),
        regia_core::schema::serde_field_names::<WfcSockets>(),
        regia_core::schema::serde_field_names::<WfcSocketLink>(),
    ])
}

/// Versions [`migrate_wfc_tileset`] accepts. `0` is a versionless file or an explicit
/// `format_version: 0`.
#[must_use]
pub fn wfc_tileset_migration_sources() -> Vec<u32> {
    vec![0]
}

/// The on-disk version of a `.wfctiles.ron`.
///
/// A missing `format_version` is version 0. An empty file is an error.
///
/// # Errors
///
/// The bytes are empty, not UTF-8, or not a RON struct the version scan can read.
pub fn wfc_tileset_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    if bytes.is_empty() {
        return Err("wfc-tileset: empty file".to_string());
    }
    let text = std::str::from_utf8(bytes).map_err(|err| format!("wfc-tileset: {err}"))?;
    match regia_core::version::peek_ron_version(text) {
        Ok(version) => Ok(Some(version)),
        Err(err) if err.contains("no `version` or `format_version`") => Ok(Some(0)),
        Err(err) => Err(format!("wfc-tileset: {err}")),
    }
}

/// Versionless (or `format_version: 0`) bytes become canonical version-1 RON.
///
/// The legacy shape is `tiles[].edge: [east, south, west, north]`, two-dimensional, `"same"`
/// matching, unconstrained vertical sockets and no connection list.
///
/// # Errors
///
/// Empty bytes, a `from` this build does not migrate, or a legacy file that is not valid RON or
/// not a valid tile set. The empty-file error does not use the upgrade registry's gap wording.
pub fn migrate_wfc_tileset(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return Err("wfc-tileset: empty file".to_string());
    }
    if from > WFC_TILESET_FORMAT_VERSION {
        return Err(format!(
            "wfc-tileset: format_version {from} is newer than {WFC_TILESET_FORMAT_VERSION}"
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|err| format!("wfc-tileset: {err}"))?;
    if from == WFC_TILESET_FORMAT_VERSION {
        let _file = WfcTileSetFile::from_ron(text)?;
        return Ok(bytes.to_vec());
    }
    if from != 0 {
        return Err(format!("wfc-tileset: no step from v{from}"));
    }
    let legacy: LegacyFile = ron::from_str(text).map_err(|err| format!("wfc-tileset: {err}"))?;
    if legacy.format_version != 0 {
        return Err(format!(
            "wfc-tileset: version 0 step saw format_version {}",
            legacy.format_version
        ));
    }
    let file = legacy.into_current()?;
    file.to_ron().map(String::into_bytes)
}

/// Versionless document: tiles with an `edge` array and no published version field.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyFile {
    #[serde(default)]
    format_version: u32,
    #[serde(default)]
    tiles: Vec<LegacyTile>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyTile {
    name: String,
    #[serde(default = "default_weight")]
    weight: f64,
    /// Four labels, east then south, west, north. A RON list, not a tuple.
    edge: Vec<String>,
}

impl LegacyFile {
    fn into_current(self) -> Result<WfcTileSetFile, String> {
        let mut tiles = Vec::with_capacity(self.tiles.len());
        for tile in self.tiles {
            let [east, south, west, north] = <[String; 4]>::try_from(tile.edge).map_err(|edge| {
                format!(
                    "wfc-tileset: tile `{}` edge needs 4 labels, got {}",
                    tile.name,
                    edge.len()
                )
            })?;
            tiles.push(WfcTileRecord {
                name: tile.name,
                weight: tile.weight,
                sockets: WfcSockets::horizontal(east, south, west, north),
            });
        }
        let file = WfcTileSetFile::new(2, tiles);
        file.check_shape().map_err(|err| err.to_string())?;
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn must<T>(result: Result<T, WfcTilesetError>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected tile-set error: {err}"),
        }
    }

    fn tile(name: &str, weight: f64, sockets: WfcSockets) -> WfcTileRecord {
        WfcTileRecord {
            name: name.to_string(),
            weight,
            sockets,
        }
    }

    fn road_set() -> WfcTileSetFile {
        WfcTileSetFile::new(
            2,
            vec![
                tile("grass", 6.0, WfcSockets::horizontal("0", "0", "0", "0")),
                tile("road_ew", 1.0, WfcSockets::horizontal("1", "0", "1", "0")),
                tile("road_ns", 1.0, WfcSockets::horizontal("0", "1", "0", "1")),
                tile("cross", 1.0, WfcSockets::horizontal("1", "1", "1", "1")),
            ],
        )
    }

    fn run(
        tileset: &WfcTileSetFile,
        size: GridSize,
        seed: u64,
        fixed: &[FixedCell],
    ) -> Result<WfcGenerateResult, WfcTilesetError> {
        generate(&WfcGenerateRequest {
            tileset,
            size,
            seed,
            fixed,
            periodic: false,
            max_backtracks: 10_000,
            occupancy: None,
        })
    }

    #[test]
    fn fingerprint_and_hash_match_the_recorded_shape() {
        let fingerprint = wfc_tileset_schema_fingerprint();
        assert_eq!(
            fingerprint,
            "format_version,dimensions,match_mode,tiles,connections;name,weight,sockets;east,south,west,north,up,down;a,b"
        );
        let hash = blake3::hash(fingerprint.as_bytes()).to_hex().to_string();
        assert_eq!(hash, WFC_TILESET_SCHEMA_HASH);
    }

    #[test]
    fn ron_round_trip_is_stable_and_a_bad_weight_is_an_error() {
        let file = road_set();
        let text = file.to_ron().expect("serialize");
        let again = WfcTileSetFile::from_ron(&text).expect("parse");
        assert_eq!(again.to_ron().expect("again"), text);
        assert_eq!(again, file);
        let bad = text.replace("weight: 6", "weight: 0");
        let err = WfcTileSetFile::from_ron(&bad).expect_err("zero weight");
        assert!(err.contains("weight"), "{err}");
    }

    #[test]
    fn versionless_edge_file_migrates_to_version_1() {
        let legacy = r#"(
            tiles: [
                (name: "grass", weight: 6.0, edge: ["0", "0", "0", "0"]),
                (name: "road_ew", edge: ["1", "0", "1", "0"]),
            ],
        )"#;
        assert_eq!(
            wfc_tileset_file_version(legacy.as_bytes()).expect("probe"),
            Some(0)
        );
        let bytes = migrate_wfc_tileset(legacy.as_bytes(), 0).expect("migrate");
        let text = String::from_utf8(bytes).expect("utf-8");
        let file = WfcTileSetFile::from_ron(&text).expect("v1");
        assert_eq!(file.format_version, 1);
        assert_eq!(file.dimensions, 2);
        assert_eq!(file.match_mode, "same");
        assert_eq!(file.tiles[1].sockets.east, "1");
        assert_eq!(file.tiles[1].sockets.north, "0");
        assert!(file.tiles[0].sockets.up.is_empty());
        let err = migrate_wfc_tileset(b"", 0).expect_err("empty");
        assert!(err.starts_with("wfc-tileset: empty file"), "{err}");
        assert!(!err.starts_with("no migrator registered"));
    }

    #[test]
    fn same_seed_is_deterministic_and_rules_hold() {
        let tileset = road_set();
        let size = GridSize::new_2d(16, 16);
        let first = must(run(&tileset, size, 7, &[]));
        let second = must(run(&tileset, size, 7, &[]));
        assert_eq!(first.grid.tiles(), second.grid.tiles());
        assert!(first.stats.rules_ok);
        assert_eq!(first.stats.seed, 7);
        assert_eq!(first.stats.cells, 256);
        assert_eq!(first.names.len(), 256);
    }

    #[test]
    fn an_unsatisfiable_pair_is_a_clean_contradiction() {
        let tileset = WfcTileSetFile::new(
            2,
            vec![tile("solo", 1.0, WfcSockets::horizontal("a", "0", "b", "0"))],
        );
        let err = run(&tileset, GridSize::new_2d(2, 1), 1, &[]).expect_err("adjacent pair");
        assert!(matches!(err, WfcTilesetError::Contradiction), "{err}");
        assert_eq!(err.code(), "wfc_contradiction");
        let stopped = generate(&WfcGenerateRequest {
            tileset: &tileset,
            size: GridSize::new_2d(2, 1),
            seed: 1,
            fixed: &[],
            periodic: false,
            max_backtracks: 0,
            occupancy: None,
        })
        .expect_err("no backtracking");
        assert!(matches!(
            stopped,
            WfcTilesetError::Contradiction | WfcTilesetError::BacktrackLimit
        ));
    }

    #[test]
    fn one_tile_still_solves_when_backtracking_is_off() {
        let tileset = WfcTileSetFile::new(
            2,
            vec![tile("grass", 1.0, WfcSockets::horizontal("0", "0", "0", "0"))],
        );
        let result = must(generate(&WfcGenerateRequest {
            tileset: &tileset,
            size: GridSize::new_2d(8, 8),
            seed: 3,
            fixed: &[],
            periodic: false,
            max_backtracks: 0,
            occupancy: None,
        }));
        assert!(result.names.iter().all(|name| name == "grass"));
        assert!(result.stats.rules_ok);
        assert_eq!(result.stats.backtracks, 0);
    }

    #[test]
    fn a_3d_set_fills_a_cube_and_a_2d_set_refuses_depth() {
        let tileset = WfcTileSetFile::new(
            3,
            vec![tile(
                "grass",
                1.0,
                WfcSockets::horizontal("g", "g", "g", "g").with_vertical("g", "g"),
            )],
        );
        let result = must(run(&tileset, GridSize::new_3d(4, 4, 4), 2, &[]));
        assert_eq!(result.stats.cells, 64);
        assert!(result.stats.rules_ok);
        assert!(result.names.iter().all(|name| name == "grass"));
        let flat = road_set();
        let err = run(&flat, GridSize::new_3d(2, 2, 2), 1, &[]).expect_err("depth");
        assert_eq!(err.code(), "wfc_tileset_invalid");
    }

    #[test]
    fn level_geometry_and_named_pins_stay_put() {
        let tileset = WfcTileSetFile::new(
            2,
            vec![
                tile("grass", 4.0, WfcSockets::horizontal("0", "0", "0", "0")),
                tile("wall", 1.0, WfcSockets::horizontal("0", "0", "0", "0")),
            ],
        );
        let occupied = [[0, 0, 0], [3, 3, 0]];
        let result = must(generate(&WfcGenerateRequest {
            tileset: &tileset,
            size: GridSize::new_2d(4, 4),
            seed: 9,
            fixed: &[FixedCell {
                x: 1,
                y: 0,
                z: 0,
                tile: "wall".to_string(),
            }],
            periodic: false,
            max_backtracks: 100,
            occupancy: Some(LevelOccupancy {
                cells: &occupied,
                solid_tile: "wall",
            }),
        }));
        assert_eq!(
            result.grid.get(0, 0, 0).map(|_| result.names[0].as_str()),
            Some("wall")
        );
        assert_eq!(result.names[1], "wall");
        assert_eq!(result.names[3 + 4 * 3], "wall");
        assert_eq!(result.stats.constrained_cells, 3);
        assert!(result.stats.rules_ok);
        let unknown = run(
            &tileset,
            GridSize::new_2d(2, 2),
            1,
            &[FixedCell {
                x: 0,
                y: 0,
                z: 0,
                tile: "nope".to_string(),
            }],
        )
        .expect_err("unknown");
        assert_eq!(unknown.code(), "wfc_tileset_invalid");
    }

    #[test]
    fn reverse_matching_compares_unicode_characters() {
        assert!(labels_meet(MatchMode::Edge, true, &[], "aβ", "βa"));
        assert!(!labels_meet(MatchMode::Edge, true, &[], "aβ", "aβ"));
    }

    #[test]
    fn edge_mode_matches_a_reversed_label_and_listed_pairs_add_meets() {
        let mut edge = WfcTileSetFile::new(
            2,
            vec![tile("ab", 1.0, WfcSockets::horizontal("ab", "0", "ba", "0"))],
        );
        edge.match_mode = "edge".to_string();
        let result = must(run(&edge, GridSize::new_2d(4, 2), 1, &[]));
        assert!(result.stats.rules_ok);
        let mut linked = WfcTileSetFile::new(
            2,
            vec![
                tile("left", 1.0, WfcSockets::horizontal("a", "0", "a", "0")),
                tile("right", 1.0, WfcSockets::horizontal("b", "0", "b", "0")),
            ],
        );
        linked.connections.push(WfcSocketLink {
            a: "a".to_string(),
            b: "b".to_string(),
        });
        let pinned = must(run(
            &linked,
            GridSize::new_2d(2, 1),
            1,
            &[
                FixedCell {
                    x: 0,
                    y: 0,
                    z: 0,
                    tile: "left".to_string(),
                },
                FixedCell {
                    x: 1,
                    y: 0,
                    z: 0,
                    tile: "right".to_string(),
                },
            ],
        ));
        assert!(pinned.stats.rules_ok);
        assert_eq!(pinned.names, ["left", "right"]);
    }

    #[test]
    fn one_hundred_seeds_on_a_32_square_satisfy_every_rule_or_fail_cleanly() {
        let tileset = road_set();
        let compiled = must(tileset.compile());
        let model = WfcModel::Tiled(compiled.into_model());
        let size = GridSize::new_2d(32, 32);
        let mut solved = 0u32;
        for seed in 0..100u64 {
            match run(&tileset, size, seed, &[]) {
                Ok(result) => {
                    assert!(result.stats.rules_ok, "seed {seed} reported rules_ok false");
                    assert!(
                        result.grid.validate(&model, Boundary::Fixed),
                        "seed {seed} breaks an adjacency rule"
                    );
                    assert_eq!(result.names.len(), 32 * 32);
                    assert!(result.stats.distinct_tiles >= 1);
                    solved += 1;
                }
                Err(err @ (WfcTilesetError::Contradiction | WfcTilesetError::BacktrackLimit)) => {
                    assert!(
                        err.code() == "wfc_contradiction" || err.code() == "wfc_backtrack_limit",
                        "{err}"
                    );
                }
                Err(err) => panic!("seed {seed} failed uncleanly: {err}"),
            }
        }
        assert!(solved > 0, "no seed produced a grid");
    }
}
