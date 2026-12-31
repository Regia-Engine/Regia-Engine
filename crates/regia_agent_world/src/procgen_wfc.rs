// SPDX-License-Identifier: MPL-2.0
//! `procgen.wfc_solve`: run the Wave Function Collapse generator (`regia_procgen::wfc`) on an
//! inline tileset or sample and answer the solved grid (book `agents/procgen.md`, guide topic
//! `procgen`). Stateless: nothing in the world is read or written.
//!
//! Errors answer `F0002` (invalid params) with `data.reason` one of `wfc_bad_params`,
//! `wfc_invalid_model`, `wfc_contradiction` or `wfc_backtrack_limit`. A call that supplies
//! `border`, `count` or `path` can also answer `wfc_unsatisfiable` or `wfc_gave_up`.
//!
//! `procgen.wfc_generate` solves a versioned socket tile set (`wfc-tileset` v1) and adds
//! `wfc_tileset_invalid` to that list. Its hint points at `book/agents/wfc-tiles.md`.
//! Constraint parameters are in `book/agents/wfc-constraints.md`.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;
use regia_procgen::wfc::{
    AdjacencyRule, CellConstraints, Direction, GridSize, OverlappingModel, SampleGrid, Symmetry, TileClass,
    TileDef, TileId, TileSpec, TiledModel, WfcError, WfcModel, WfcOptions, solve,
};
use regia_procgen::wfc_constraints::{
    BorderConstraint, BorderSides, CountConstraint, GlobalConstraints, PathConstraint, TileTagMap,
    WfcConstraintError, solve_constrained_with_stats, tiles_and_exits_for_sockets,
    tiles_and_exits_for_tile_specs,
};
use regia_procgen::wfc_tileset::{
    FixedCell, LevelOccupancy, WfcGenerateRequest, WfcTileSetFile, generate, generate_constrained,
};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// Most output cells one `procgen.wfc_solve` call may ask for (the answer carries two arrays of
/// this length).
pub(crate) const MAX_WFC_CELLS: usize = 65_536;

/// Most tile variants one call may build: the input tiles times the transforms `symmetry` adds
/// to each socket tile (ADR-5597). Building the adjacency table costs `6 * n * n` checks for
/// `n` variants on the world thread, so an unbounded tile list could hang the engine for
/// minutes or abort it on the table allocation.
pub(crate) const MAX_WFC_TILE_VARIANTS: usize = 2_048;

/// Most patterns an overlapping sample may yield: its cells times the transforms of
/// `symmetry` (ADR-5597). Pattern adjacency compares every pair of patterns.
pub(crate) const MAX_WFC_SAMPLE_PATTERNS: usize = 4_096;

/// Largest pattern block (`n` squared in 2D, `n` cubed in 3D) an overlapping model may use.
pub(crate) const MAX_WFC_PATTERN_CELLS: usize = 64;

/// Maximum deterministic restarts an agent WFC call may request.
pub(crate) const MAX_WFC_RESTARTS: usize = 1_000;

/// Maximum sub-block repair attempts an agent WFC call may request.
pub(crate) const MAX_WFC_BLOCK_REPAIRS: usize = 64;

/// Maximum global constraint entries (per category: border, count, path) an agent call may pass.
pub(crate) const MAX_WFC_GLOBAL_CONSTRAINTS: usize = 128;

fn reason(why: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({ "code": "F0002", "reason": why, "hint": "see book/agents/procgen.md" })),
    }
}

fn bad(message: impl Into<String>) -> RpcError {
    reason("wfc_bad_params", message)
}

fn from_wfc(error: WfcError) -> RpcError {
    let why = match &error {
        WfcError::InvalidModel(_) => "wfc_invalid_model",
        WfcError::Contradiction => "wfc_contradiction",
        WfcError::BacktrackLimit => "wfc_backtrack_limit",
        // This method runs to the end of the budget: it never passes a cancel check.
        WfcError::Cancelled => "cancelled",
    };
    reason(why, error.to_string())
}

fn from_constraint_error(error: WfcConstraintError, make: fn(&str, String) -> RpcError) -> RpcError {
    make(error.code(), error.to_string())
}

struct ResolvedAgentSelector {
    tiles: Vec<TileId>,
    /// Directional exits when the selector included `sockets`. `None` when it did not.
    exits: Option<Vec<[bool; 6]>>,
    /// `sockets` was the only selector, so a path defaults to exit connectivity.
    sockets_only: bool,
}

struct ConstraintContext<'a> {
    model: &'a WfcModel,
    /// `(variant_name, base_name)` indexed by `TileId`.
    names: Vec<(String, String)>,
    specs: Option<&'a [TileSpec]>,
    tileset: Option<&'a WfcTileSetFile>,
    tags: TileTagMap,
    make_err: fn(&str, String) -> RpcError,
}

impl ConstraintContext<'_> {
    fn bad(&self, msg: impl Into<String>) -> RpcError {
        (self.make_err)("wfc_bad_params", msg.into())
    }

    fn invalid(&self, msg: impl Into<String>) -> RpcError {
        (self.make_err)("wfc_invalid_model", msg.into())
    }

    fn resolve_tile_value(&self, v: &Value, what: &str) -> Result<Vec<TileId>, RpcError> {
        if let Some(n) = v.as_u64() {
            let id = usize::try_from(n).map_err(|_| self.bad(format!("{what} tile id out of range")))?;
            if id >= self.model.tile_count() {
                return Err(self.invalid(format!(
                    "{what} names tile id {id} but the model has only {} tiles",
                    self.model.tile_count()
                )));
            }
            return Ok(vec![id]);
        }
        if let Some(name) = v.as_str() {
            let exact: Vec<TileId> = self
                .names
                .iter()
                .enumerate()
                .filter(|(_, (n, _))| n == name)
                .map(|(i, _)| i)
                .collect();
            if !exact.is_empty() {
                return Ok(exact);
            }
            let by_base: Vec<TileId> = self
                .names
                .iter()
                .enumerate()
                .filter(|(_, (_, b))| b == name)
                .map(|(i, _)| i)
                .collect();
            if !by_base.is_empty() {
                return Ok(by_base);
            }
            return Err(self.invalid(format!("{what} names unknown tile `{name}`")));
        }
        Err(self.bad(format!(
            "{what} entries must be tile names or non-negative integer ids"
        )))
    }

    fn load_top_level_tags(&mut self, params: &Value) -> Result<(), RpcError> {
        match params.get("tile_tags") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::Object(map)) => {
                for (tag, list) in map {
                    let Some(items) = list.as_array() else {
                        return Err(
                            self.bad(format!("tile_tags.{tag} must be an array of tile names or ids"))
                        );
                    };
                    for item in items {
                        let ids = self.resolve_tile_value(item, "tile_tags")?;
                        self.tags.insert_all(tag.as_str(), &ids);
                    }
                }
                Ok(())
            }
            Some(_) => Err(self.bad("`tile_tags` must be an object mapping tag names to tile arrays")),
        }
    }

    fn resolve_selector(
        &self,
        obj: &serde_json::Map<String, Value>,
        what: &str,
    ) -> Result<ResolvedAgentSelector, RpcError> {
        let mut ids = BTreeSet::new();
        let mut has_non_socket = false;
        if let Some(v) = obj.get("tiles").filter(|v| !v.is_null()) {
            has_non_socket = true;
            let Some(items) = v.as_array() else {
                return Err(self.bad(format!("{what}.tiles must be an array")));
            };
            for item in items {
                for id in self.resolve_tile_value(item, &format!("{what}.tiles[]"))? {
                    ids.insert(id);
                }
            }
        }
        if let Some(v) = obj.get("tags").filter(|v| !v.is_null()) {
            has_non_socket = true;
            let Some(items) = v.as_array() else {
                return Err(self.bad(format!("{what}.tags must be an array of strings")));
            };
            for item in items {
                let tag = item
                    .as_str()
                    .ok_or_else(|| self.bad(format!("{what}.tags[] must be a string")))?;
                let found = self.tags.tiles(tag);
                if found.is_empty() {
                    return Err(self.invalid(format!("{what} names unknown tag `{tag}`")));
                }
                for &id in found {
                    ids.insert(id);
                }
            }
        }
        let mut socket_exits = None;
        if let Some(v) = obj.get("sockets").filter(|v| !v.is_null()) {
            let Some(items) = v.as_array() else {
                return Err(self.bad(format!("{what}.sockets must be an array of strings")));
            };
            let labels: Vec<&str> = items
                .iter()
                .map(|item| {
                    item.as_str()
                        .ok_or_else(|| self.bad(format!("{what}.sockets[] must be a string")))
                })
                .collect::<Result<_, _>>()?;
            let (sock_ids, exits) = if let Some(ts) = self.tileset {
                tiles_and_exits_for_sockets(ts, &labels)
            } else if let (Some(specs), WfcModel::Tiled(tiled)) = (self.specs, self.model) {
                tiles_and_exits_for_tile_specs(tiled, specs, &labels)
            } else {
                return Err(self.invalid(format!("{what}.sockets requires socket tiles or a wfc-tileset")));
            };
            for id in sock_ids {
                ids.insert(id);
            }
            // Keep the exit table even when `tiles` or `tags` are also set, so an explicit
            // `edged: true` can use it. The sockets-only default is recorded separately.
            socket_exits = Some(exits);
        }
        let resolved: Vec<TileId> = ids.into_iter().collect();
        if resolved.is_empty() {
            return Err(self.invalid(format!(
                "{what} must select at least one tile via `tiles`, `tags` or `sockets`"
            )));
        }
        Ok(ResolvedAgentSelector {
            tiles: resolved,
            sockets_only: socket_exits.is_some() && !has_non_socket,
            exits: socket_exits,
        })
    }

    fn parse_sides(&self, value: Option<&Value>, what: &str) -> Result<Option<BorderSides>, RpcError> {
        let Some(value) = value.filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let Some(items) = value.as_array() else {
            return Err(self.bad(format!("{what} must be an array of face names")));
        };
        let mut mask = BorderSides::NONE;
        for item in items {
            let name = item
                .as_str()
                .ok_or_else(|| self.bad(format!("{what}[] must be a string")))?;
            let side = BorderSides::from_name(name)
                .ok_or_else(|| self.bad(format!("{what}[] unknown side `{name}`")))?;
            mask = mask | side;
        }
        Ok(Some(mask))
    }

    fn parse_global(&mut self, params: &Value) -> Result<GlobalConstraints, RpcError> {
        self.load_top_level_tags(params)?;
        let mut global = GlobalConstraints::new();

        if let Some(v) = params.get("max_restarts").filter(|v| !v.is_null()) {
            let r = index(v, "`max_restarts`").map_err(|e| self.bad(e.message))?;
            if r > MAX_WFC_RESTARTS {
                return Err(self.bad(format!(
                    "`max_restarts` ({r}) exceeds the {MAX_WFC_RESTARTS} limit"
                )));
            }
            global.max_restarts = r;
        }
        if let Some(v) = params.get("block_repair_attempts").filter(|v| !v.is_null()) {
            let b = index(v, "`block_repair_attempts`").map_err(|e| self.bad(e.message))?;
            if b > MAX_WFC_BLOCK_REPAIRS {
                return Err(self.bad(format!(
                    "`block_repair_attempts` ({b}) exceeds the {MAX_WFC_BLOCK_REPAIRS} limit"
                )));
            }
            global.block_repair_attempts = b;
        }

        if let Some(v) = params.get("border").filter(|v| !v.is_null()) {
            let Some(items) = v.as_array() else {
                return Err(self.bad("`border` must be an array of border constraint objects"));
            };
            if items.len() > MAX_WFC_GLOBAL_CONSTRAINTS {
                return Err(self.bad(format!(
                    "`border` exceeds the {MAX_WFC_GLOBAL_CONSTRAINTS}-entry limit"
                )));
            }
            for (i, item) in items.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    return Err(self.bad(format!("border[{i}] must be an object")));
                };
                let resolved = self.resolve_selector(obj, &format!("border[{i}]"))?;
                let sides = self.parse_sides(obj.get("sides"), &format!("border[{i}].sides"))?;
                let exclude_sides = self
                    .parse_sides(obj.get("exclude_sides"), &format!("border[{i}].exclude_sides"))?
                    .unwrap_or(BorderSides::NONE);
                let invert_area = match obj.get("invert_area").filter(|v| !v.is_null()) {
                    None => false,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| self.bad(format!("border[{i}].invert_area must be a boolean")))?,
                };
                let ban = match obj.get("ban").filter(|v| !v.is_null()) {
                    None => false,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| self.bad(format!("border[{i}].ban must be a boolean")))?,
                };
                global.borders.push(BorderConstraint {
                    tiles: resolved.tiles,
                    sides,
                    exclude_sides,
                    invert_area,
                    ban,
                });
            }
        }

        if let Some(v) = params.get("count").filter(|v| !v.is_null()) {
            let Some(items) = v.as_array() else {
                return Err(self.bad("`count` must be an array of count constraint objects"));
            };
            if items.len() > MAX_WFC_GLOBAL_CONSTRAINTS {
                return Err(self.bad(format!(
                    "`count` exceeds the {MAX_WFC_GLOBAL_CONSTRAINTS}-entry limit"
                )));
            }
            for (i, item) in items.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    return Err(self.bad(format!("count[{i}] must be an object")));
                };
                let resolved = self.resolve_selector(obj, &format!("count[{i}]"))?;
                let min = match obj.get("min").filter(|v| !v.is_null()) {
                    None => None,
                    Some(v) => Some(index(v, &format!("count[{i}].min")).map_err(|e| self.bad(e.message))?),
                };
                let max = match obj.get("max").filter(|v| !v.is_null()) {
                    None => None,
                    Some(v) => Some(index(v, &format!("count[{i}].max")).map_err(|e| self.bad(e.message))?),
                };
                if min.is_none() && max.is_none() {
                    return Err(self.bad(format!("count[{i}] must specify at least one of `min` or `max`")));
                }
                let eager = match obj.get("eager").filter(|v| !v.is_null()) {
                    None => false,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| self.bad(format!("count[{i}].eager must be a boolean")))?,
                };
                global.counts.push(CountConstraint {
                    tiles: resolved.tiles,
                    min,
                    max,
                    eager,
                });
            }
        }

        if let Some(v) = params.get("path").filter(|v| !v.is_null()) {
            let Some(items) = v.as_array() else {
                return Err(self.bad("`path` must be an array of path constraint objects"));
            };
            if items.len() > MAX_WFC_GLOBAL_CONSTRAINTS {
                return Err(self.bad(format!(
                    "`path` exceeds the {MAX_WFC_GLOBAL_CONSTRAINTS}-entry limit"
                )));
            }
            for (i, item) in items.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    return Err(self.bad(format!("path[{i}] must be an object")));
                };
                let resolved = self.resolve_selector(obj, &format!("path[{i}]"))?;
                let tiles = resolved.tiles;
                let socket_exits = resolved.exits;
                let sockets_only = resolved.sockets_only;
                let mut endpoints = Vec::new();
                if let Some(ep_v) = obj.get("endpoints").filter(|v| !v.is_null()) {
                    let Some(ep_items) = ep_v.as_array() else {
                        return Err(self.bad(format!(
                            "path[{i}].endpoints must be an array of [x, y] or [x, y, z]"
                        )));
                    };
                    if ep_items.len() > MAX_WFC_CELLS {
                        return Err(self.bad(format!("path[{i}].endpoints exceeds {MAX_WFC_CELLS} entries")));
                    }
                    for ep in ep_items {
                        let c =
                            coord3(ep, &format!("path[{i}].endpoints[]")).map_err(|e| self.bad(e.message))?;
                        endpoints.push(c);
                    }
                }
                let single_component = match obj.get("single_component").filter(|v| !v.is_null()) {
                    None => endpoints.is_empty(),
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| self.bad(format!("path[{i}].single_component must be a boolean")))?,
                };
                let use_pick_heuristic = match obj.get("use_pick_heuristic").filter(|v| !v.is_null()) {
                    None => true,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| self.bad(format!("path[{i}].use_pick_heuristic must be a boolean")))?,
                };
                let edged_opt = match obj.get("edged").filter(|v| !v.is_null()) {
                    None => None,
                    Some(v) => Some(
                        v.as_bool()
                            .ok_or_else(|| self.bad(format!("path[{i}].edged must be a boolean")))?,
                    ),
                };
                let mut path = PathConstraint::between(tiles, endpoints)
                    .with_single_component(single_component)
                    .with_pick_heuristic(use_pick_heuristic);
                // Omitted `edged` follows exit connectivity only for a sockets-only selector.
                // An explicit `edged: true` needs that exit table; falling back to adjacency
                // would report a path that does not share directional sockets.
                let want_exits = match edged_opt {
                    Some(true) => true,
                    Some(false) => false,
                    None => sockets_only,
                };
                if want_exits {
                    let Some(exits) = socket_exits else {
                        return Err(self.invalid(format!(
                            "path[{i}].edged requires a `sockets` selector so directional exits are known"
                        )));
                    };
                    path = path.with_exits(exits);
                }
                global.paths.push(path);
            }
        }

        Ok(global)
    }
}

fn inline_tile_tags(tiles: &[Value], model: &TiledModel) -> Result<TileTagMap, RpcError> {
    let mut map = TileTagMap::new();
    for (base_idx, tile) in tiles.iter().enumerate() {
        let Some(v) = tile.get("tags").filter(|v| !v.is_null()) else {
            continue;
        };
        let Some(items) = v.as_array() else {
            return Err(bad(format!("tiles[{base_idx}].tags must be an array of strings")));
        };
        let ids: Vec<TileId> = (0..model.tile_count())
            .filter(|&id| model.variant(id).is_some_and(|var| var.base == base_idx))
            .collect();
        for item in items {
            let tag = item
                .as_str()
                .ok_or_else(|| bad(format!("tiles[{base_idx}].tags[] must be a string")))?;
            map.insert_all(tag, &ids);
        }
    }
    Ok(map)
}

fn index(value: &Value, what: &str) -> Result<usize, RpcError> {
    value
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| bad(format!("{what} must be a non-negative integer")))
}

fn index_list(value: Option<&Value>, what: &str) -> Result<Vec<usize>, RpcError> {
    let Some(Value::Array(items)) = value else {
        return Err(bad(format!("{what} must be an array of non-negative integers")));
    };
    items.iter().map(|v| index(v, what)).collect()
}

/// `[w, h]` or `[w, h, d]`.
fn grid_size(value: Option<&Value>, what: &str) -> Result<GridSize, RpcError> {
    let dims = index_list(value, what)?;
    match dims.as_slice() {
        [w, h] => Ok(GridSize::new_2d(*w, *h)),
        [w, h, d] => Ok(GridSize::new_3d(*w, *h, *d)),
        _ => Err(bad(format!(
            "{what} must be [width, height] or [width, height, depth]"
        ))),
    }
}

fn direction(value: Option<&Value>) -> Result<Direction, RpcError> {
    match value.and_then(Value::as_str) {
        Some("east") => Ok(Direction::East),
        Some("west") => Ok(Direction::West),
        Some("south") => Ok(Direction::South),
        Some("north") => Ok(Direction::North),
        Some("up") => Ok(Direction::Up),
        Some("down") => Ok(Direction::Down),
        _ => Err(bad(
            "rules[].dir must be one of east, west, south, north, up, down",
        )),
    }
}

/// `symmetry`: none (default), rotate, reflect or all.
fn symmetry(params: &Value) -> Result<Symmetry, RpcError> {
    match params.get("symmetry") {
        None | Some(Value::Null) => Ok(Symmetry::None),
        Some(v) => v
            .as_str()
            .and_then(Symmetry::from_name)
            .ok_or_else(|| bad("`symmetry` must be one of none, rotate, reflect, all")),
    }
}

/// Socket tiles (`tiles[].sockets: [east, south, west, north]`, optional `class` and `up`/`down`)
/// expanded by `symmetry`.
fn socket_model(tiles: &[Value], params: &Value) -> Result<(TiledModel, Vec<TileSpec>), RpcError> {
    if params.get("rules").is_some_and(|r| !r.is_null()) {
        return Err(bad(
            "socket tiles derive their adjacency: give `rules` or `sockets`, not both",
        ));
    }
    let transforms = symmetry(params)?.transforms().len();
    if tiles.len().saturating_mul(transforms) > MAX_WFC_TILE_VARIANTS {
        return Err(bad(format!(
            "{} socket tiles with {transforms} symmetry transforms each exceed the \
             {MAX_WFC_TILE_VARIANTS}-variant limit; run larger tilesets from code",
            tiles.len()
        )));
    }
    let mut defs = Vec::with_capacity(tiles.len());
    for (i, tile) in tiles.iter().enumerate() {
        // A wrong-typed name is refused, not replaced by `tile<i>` (ADR-2622).
        let name = match tile.get("name") {
            None | Some(Value::Null) => format!("tile{i}"),
            Some(n) => n
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| bad(format!("tiles[{i}].name must be a string")))?,
        };
        let weight = match tile.get("weight") {
            None | Some(Value::Null) => 1.0,
            Some(v) => v
                .as_f64()
                .ok_or_else(|| bad(format!("tiles[{i}].weight must be a number")))?,
        };
        let sockets: Option<Vec<String>> = tile
            .get("sockets")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
        let sockets = sockets
            .and_then(|v| <[String; 4]>::try_from(v).ok())
            .ok_or_else(|| {
                bad(format!(
                    "tiles[{i}].sockets must be four strings (east, south, west, north)"
                ))
            })?;
        let class = match tile.get("class") {
            None | Some(Value::Null) => None,
            Some(c) => Some(
                c.as_str()
                    .and_then(TileClass::from_name)
                    .ok_or_else(|| bad(format!("tiles[{i}].class must be one of X, I, \\, T, L, F")))?,
            ),
        };
        let text = |k: &str| {
            tile.get(k)
                .filter(|v| !v.is_null())
                .map(|v| v.as_str().map(str::to_string))
        };
        let vertical = match (text("up"), text("down")) {
            (None, None) => None,
            (Some(Some(up)), Some(Some(down))) => Some([up, down]),
            _ => {
                return Err(bad(format!(
                    "tiles[{i}].up and tiles[{i}].down are socket strings, given together"
                )));
            }
        };
        defs.push(TileSpec {
            name,
            weight,
            sockets,
            class,
            vertical,
        });
    }
    let model = TiledModel::from_specs(&defs, symmetry(params)?).map_err(from_wfc)?;
    Ok((model, defs))
}

fn tiled_model(tiles: &[Value], params: &Value) -> Result<(TiledModel, Vec<TileSpec>), RpcError> {
    if tiles.iter().any(|t| t.get("sockets").is_some()) {
        return socket_model(tiles, params);
    }
    if !matches!(symmetry(params)?, Symmetry::None) {
        return Err(bad(
            "`symmetry` needs socket tiles (`tiles[].sockets`) or a `sample`",
        ));
    }
    if tiles.len() > MAX_WFC_TILE_VARIANTS {
        return Err(bad(format!(
            "{} tiles exceed the {MAX_WFC_TILE_VARIANTS}-tile limit; run larger tilesets from code",
            tiles.len()
        )));
    }
    let mut defs = Vec::with_capacity(tiles.len());
    for (i, tile) in tiles.iter().enumerate() {
        let name = crate::params::opt_str(tile, "name")?.map_or_else(|| format!("tile{i}"), str::to_string);
        let weight = match tile.get("weight") {
            None | Some(Value::Null) => 1.0,
            Some(v) => v
                .as_f64()
                .ok_or_else(|| bad(format!("tiles[{i}].weight must be a number")))?,
        };
        defs.push(TileDef::with_weight(name, weight));
    }
    let mut rules = Vec::new();
    match params.get("rules") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for rule in items {
                let tile = index(rule.get("tile").unwrap_or(&Value::Null), "rules[].tile")?;
                let dir = direction(rule.get("dir"))?;
                let allowed: Vec<TileId> = index_list(rule.get("allowed"), "rules[].allowed")?;
                rules.push(AdjacencyRule::new(tile, dir, allowed));
            }
        }
        Some(_) => return Err(bad("`rules` must be an array")),
    }
    let model = TiledModel::new(defs, rules).map_err(from_wfc)?;
    Ok((model, Vec::new()))
}

fn overlapping_model(sample: &Value, params: &Value) -> Result<OverlappingModel, RpcError> {
    let size = grid_size(sample.get("size"), "sample.size")?;
    let Some(Value::Array(cells)) = sample.get("cells") else {
        return Err(bad("sample.cells must be an array of symbols (u32)"));
    };
    let transforms = symmetry(params)?.transforms().len();
    if cells.len().saturating_mul(transforms) > MAX_WFC_SAMPLE_PATTERNS {
        return Err(bad(format!(
            "a sample of {} cells with {transforms} symmetry transforms can yield more than \
             {MAX_WFC_SAMPLE_PATTERNS} patterns; use a smaller sample",
            cells.len()
        )));
    }
    let cells: Vec<u32> = cells
        .iter()
        .map(|v| v.as_u64().and_then(|s| u32::try_from(s).ok()))
        .collect::<Option<_>>()
        .ok_or_else(|| bad("sample.cells must hold u32 symbols"))?;
    let grid = SampleGrid::new(size, cells).map_err(from_wfc)?;
    let n = match params.get("n") {
        None | Some(Value::Null) => 3,
        Some(v) => index(v, "`n`")?,
    };
    let dimensions = u32::try_from(size.dimensions()).unwrap_or(3);
    if n.checked_pow(dimensions)
        .is_none_or(|block| block > MAX_WFC_PATTERN_CELLS)
    {
        return Err(bad(format!(
            "`n` = {n} makes a pattern block over {MAX_WFC_PATTERN_CELLS} cells"
        )));
    }
    let periodic_input = crate::params::opt_bool(params, "periodic_input")?.unwrap_or(true);
    OverlappingModel::from_sample_symmetric(&grid, n, periodic_input, symmetry(params)?).map_err(from_wfc)
}

fn tiles_have_sockets(params: &Value) -> bool {
    params
        .get("tiles")
        .and_then(Value::as_array)
        .is_some_and(|t| t.iter().any(|x| x.get("sockets").is_some()))
}

/// `procgen.wfc_solve { size, tiles?, rules?, sample?, n?, periodic_input?, constraints?, seed?,
/// periodic?, max_backtracks?, tile_tags?, border?, count?, path?, max_restarts?,
/// block_repair_attempts? }`: builds a tiled model (`tiles` + `rules`) or an overlapping model
/// (`sample` + `n`), solves it, and answers `{ model, size, tile_count, seed, tiles, values }`.
///
/// With `border`, `count` or `path`, failures use `wfc_unsatisfiable` or `wfc_gave_up` instead of
/// `wfc_contradiction` or `wfc_backtrack_limit`. `path[].edged: true` requires a `sockets` selector.
#[doc(hidden)]
pub fn wfc_solve(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("agent.procgen.wfc_solve").entered();
    let size = grid_size(params.get("size"), "`size`")?;
    match size.cell_count() {
        Some(cells) if cells <= MAX_WFC_CELLS => {}
        _ => {
            return Err(bad(format!(
                "`size` asks for more than {MAX_WFC_CELLS} cells; run larger grids from code"
            )));
        }
    }
    let (model, kind, specs, inline_tags) = match (params.get("tiles"), params.get("sample")) {
        (Some(Value::Array(tiles)), None | Some(Value::Null)) => {
            let (m, specs) = tiled_model(tiles, params)?;
            let tags = inline_tile_tags(tiles, &m)?;
            (WfcModel::Tiled(m), "tiled", specs, tags)
        }
        (None | Some(Value::Null), Some(sample @ Value::Object(_))) => (
            WfcModel::Overlapping(overlapping_model(sample, params)?),
            "overlapping",
            Vec::new(),
            TileTagMap::new(),
        ),
        _ => return Err(bad("give exactly one of `tiles` (array) or `sample` (object)")),
    };
    let tile_names: Vec<(String, String)> = match &model {
        WfcModel::Tiled(m) => (0..m.tile_count())
            .map(|id| {
                let name = m.tile_name(id).unwrap_or("").to_string();
                let base = m
                    .variant(id)
                    .and_then(|v| {
                        specs
                            .get(v.base)
                            .map(|s| s.name.clone())
                            .or_else(|| m.tile_name(v.base).map(str::to_string))
                    })
                    .unwrap_or_else(|| name.clone());
                (name, base)
            })
            .collect(),
        WfcModel::Overlapping(m) => (0..m.tile_count())
            .map(|id| (id.to_string(), id.to_string()))
            .collect(),
    };
    let mut ctx = ConstraintContext {
        model: &model,
        names: tile_names,
        specs: (!specs.is_empty()).then_some(specs.as_slice()),
        tileset: None,
        tags: inline_tags,
        make_err: reason,
    };
    let global = ctx.parse_global(params)?;
    let mut constraints = CellConstraints::new();
    match params.get("constraints") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let cell = index_list(item.get("cell"), "constraints[].cell")?;
                let coord = match cell.as_slice() {
                    [x, y] => [*x, *y, 0],
                    [x, y, z] => [*x, *y, *z],
                    _ => return Err(bad("constraints[].cell must be [x, y] or [x, y, z]")),
                };
                let allowed = index_list(item.get("allowed"), "constraints[].allowed")?;
                constraints.force(coord, &allowed);
            }
        }
        Some(_) => return Err(bad("`constraints` must be an array")),
    }
    let seed = match params.get("seed") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64().ok_or_else(|| bad("`seed` must be a u64"))?,
    };
    let mut opts = WfcOptions::default();
    if crate::params::opt_bool(params, "periodic")? == Some(true) {
        opts = WfcOptions::periodic();
    }
    if let Some(v) = params.get("max_backtracks").filter(|v| !v.is_null()) {
        opts.max_backtracks = index(v, "`max_backtracks`")?;
    }
    let grid = if global.is_empty() {
        solve(&model, size, &constraints, seed, &opts).map_err(from_wfc)?
    } else {
        solve_constrained_with_stats(&model, size, &constraints, &global, seed, &opts)
            .map_err(|err| from_constraint_error(err, reason))?
            .0
    };
    let mut out = json!({
        "model": kind,
        "size": [size.width, size.height, size.depth],
        "tile_count": model.tile_count(),
        "seed": seed,
        "tiles": grid.tiles(),
        "values": grid.values(),
    });
    // Socket tiles: what each tile id is (declared tile, quarter turns, mirror).
    if let (WfcModel::Tiled(m), Value::Object(o)) = (&model, &mut out)
        && tiles_have_sockets(params)
    {
        let variants: Vec<Value> = (0..m.tile_count())
            .filter_map(|id| {
                let v = m.variant(id)?;
                Some(json!({ "name": m.tile_name(id), "base": v.base, "turns": v.rotation, "mirrored": v.mirrored }))
            })
            .collect();
        o.insert("variants".into(), Value::Array(variants));
    }
    Ok(out)
}

fn tileset_reason(why: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({
            "code": "F0002",
            "reason": why,
            "hint": "see book/agents/wfc-tiles.md",
        })),
    }
}

fn tileset_bad(message: impl Into<String>) -> RpcError {
    tileset_reason("wfc_bad_params", message)
}

fn coord3(value: &Value, what: &str) -> Result<[usize; 3], RpcError> {
    let dims = index_list(Some(value), what)
        .map_err(|_| tileset_bad(format!("{what} must be [x, y] or [x, y, z]")))?;
    match dims.as_slice() {
        [x, y] => Ok([*x, *y, 0]),
        [x, y, z] => Ok([*x, *y, *z]),
        _ => Err(tileset_bad(format!("{what} must be [x, y] or [x, y, z]"))),
    }
}

fn parse_fixed(params: &Value) -> Result<Vec<FixedCell>, RpcError> {
    match params.get("fixed") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > MAX_WFC_CELLS {
                return Err(tileset_bad(format!(
                    "`fixed` lists more than {MAX_WFC_CELLS} cells"
                )));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(item) = item.as_object() else {
                    return Err(tileset_bad("`fixed` entries must be objects"));
                };
                let x = index(
                    item.get("x")
                        .ok_or_else(|| tileset_bad("fixed[].x is required"))?,
                    "fixed[].x",
                )
                .map_err(|err| tileset_reason("wfc_bad_params", err.message))?;
                let y = index(
                    item.get("y")
                        .ok_or_else(|| tileset_bad("fixed[].y is required"))?,
                    "fixed[].y",
                )
                .map_err(|err| tileset_reason("wfc_bad_params", err.message))?;
                let z = match item.get("z") {
                    None | Some(Value::Null) => 0,
                    Some(v) => {
                        index(v, "fixed[].z").map_err(|err| tileset_reason("wfc_bad_params", err.message))?
                    }
                };
                let tile = match item.get("tile") {
                    Some(Value::String(name)) if !name.is_empty() => name,
                    _ => return Err(tileset_bad("fixed[].tile must be a non-empty string")),
                };
                out.push(FixedCell {
                    x,
                    y,
                    z,
                    tile: tile.to_string(),
                });
            }
            Ok(out)
        }
        Some(_) => Err(tileset_bad("`fixed` must be an array")),
    }
}

struct ParsedOccupancy {
    cells: Vec<[usize; 3]>,
    solid_tile: String,
}

fn parse_occupancy(params: &Value) -> Result<Option<ParsedOccupancy>, RpcError> {
    match params.get("occupancy") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(obj)) => {
            let solid = match obj.get("solid_tile") {
                Some(Value::String(name)) if !name.is_empty() => name,
                _ => return Err(tileset_bad("`occupancy.solid_tile` must be a non-empty string")),
            };
            let cells = obj
                .get("cells")
                .ok_or_else(|| tileset_bad("`occupancy.cells` is required"))?;
            let Value::Array(items) = cells else {
                return Err(tileset_bad("`occupancy.cells` must be an array of coordinates"));
            };
            if items.len() > MAX_WFC_CELLS {
                return Err(tileset_bad(format!(
                    "`occupancy.cells` lists more than {MAX_WFC_CELLS} cells"
                )));
            }
            let mut coords = Vec::with_capacity(items.len());
            for item in items {
                coords.push(coord3(item, "occupancy.cells[]")?);
            }
            Ok(Some(ParsedOccupancy {
                cells: coords,
                solid_tile: solid.to_string(),
            }))
        }
        Some(_) => Err(tileset_bad("`occupancy` must be an object")),
    }
}

/// `procgen.wfc_generate { rules, size, seed?, fixed?, periodic?, max_backtracks?, occupancy? }`.
///
/// `rules` is a `wfc-tileset` v1 object. The answer is the grid, one name per cell, and the
/// run counters. A contradiction or a spent backtrack budget is an error and carries no grid.
#[doc(hidden)]
pub fn wfc_generate(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("agent.procgen.wfc_generate").entered();
    let rules = match params.get("rules") {
        Some(value @ Value::Object(_)) => value,
        _ => return Err(tileset_bad("`rules` must be a tile-set object")),
    };
    let tileset: WfcTileSetFile = serde_json::from_value(rules.clone())
        .map_err(|err| tileset_reason("wfc_tileset_invalid", format!("wfc-tileset: {err}")))?;
    if tileset.tiles.len() > MAX_WFC_TILE_VARIANTS {
        return Err(tileset_bad(format!(
            "`rules.tiles` lists more than {MAX_WFC_TILE_VARIANTS} tiles"
        )));
    }
    let size = grid_size(params.get("size"), "`size`")
        .map_err(|err| tileset_reason("wfc_bad_params", err.message))?;
    match size.cell_count() {
        Some(cells) if cells <= MAX_WFC_CELLS => {}
        _ => {
            return Err(tileset_bad(format!(
                "`size` asks for more than {MAX_WFC_CELLS} cells; run larger grids from code"
            )));
        }
    }
    let seed = match params.get("seed") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_u64().ok_or_else(|| tileset_bad("`seed` must be a u64"))?,
    };
    let periodic = crate::params::opt_bool(params, "periodic")
        .map_err(|err| tileset_reason("wfc_bad_params", err.message))?
        .unwrap_or(false);
    let max_backtracks = match params.get("max_backtracks") {
        None | Some(Value::Null) => 10_000,
        Some(v) => {
            index(v, "`max_backtracks`").map_err(|err| tileset_reason("wfc_bad_params", err.message))?
        }
    };
    let fixed = parse_fixed(params)?;
    let occupancy = parse_occupancy(params)?;
    let has_global_params = [
        "tile_tags",
        "border",
        "count",
        "path",
        "max_restarts",
        "block_repair_attempts",
    ]
    .iter()
    .any(|key| params.get(*key).is_some_and(|v| !v.is_null()));
    let global = if has_global_params {
        let compiled = tileset
            .compile()
            .map_err(|err| tileset_reason(err.code(), err.to_string()))?;
        let model = WfcModel::Tiled(compiled.into_model());
        let tile_names: Vec<(String, String)> = tileset
            .tiles
            .iter()
            .map(|t| (t.name.clone(), t.name.clone()))
            .collect();
        let mut ctx = ConstraintContext {
            model: &model,
            names: tile_names,
            specs: None,
            tileset: Some(&tileset),
            tags: TileTagMap::new(),
            make_err: tileset_reason,
        };
        ctx.parse_global(params)?
    } else {
        GlobalConstraints::new()
    };
    let request = WfcGenerateRequest {
        tileset: &tileset,
        size,
        seed,
        fixed: &fixed,
        periodic,
        max_backtracks,
        occupancy: occupancy.as_ref().map(|parsed| LevelOccupancy {
            cells: parsed.cells.as_slice(),
            solid_tile: parsed.solid_tile.as_str(),
        }),
    };
    let result = if global.is_empty() {
        generate(&request).map_err(|err| tileset_reason(err.code(), err.to_string()))?
    } else {
        generate_constrained(&request, &global)
            .map_err(|err| from_constraint_error(err, tileset_reason))?
            .0
    };
    Ok(json!({
        "size": [size.width, size.height, size.depth],
        "seed": result.stats.seed,
        "tiles": result.grid.tiles(),
        "names": result.names,
        "stats": {
            "seed": result.stats.seed,
            "cells": result.stats.cells,
            "backtracks": result.stats.backtracks,
            "constrained_cells": result.stats.constrained_cells,
            "distinct_tiles": result.stats.distinct_tiles,
            "rules_ok": result.stats.rules_ok,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason_of(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn world() -> World {
        World::new()
    }

    /// Grass (0) and an east-west road (1): road must continue east and west.
    fn road_params(seed: u64) -> Value {
        json!({
            "size": [12, 6],
            "tiles": [{ "name": "grass", "weight": 4.0 }, { "name": "road" }],
            "rules": [
                { "tile": 0, "dir": "east", "allowed": [0] },
                { "tile": 0, "dir": "west", "allowed": [0] },
                { "tile": 1, "dir": "east", "allowed": [1] },
                { "tile": 1, "dir": "west", "allowed": [1] },
            ],
            "constraints": [{ "cell": [0, 2], "allowed": [1] }],
            "seed": seed,
        })
    }

    #[test]
    fn tiled_solve_answers_a_valid_grid_and_honors_constraints() {
        let mut w = world();
        let r = wfc_solve(&mut w, &road_params(5)).expect("solve");
        assert_eq!(r["model"], "tiled");
        assert_eq!(r["size"], json!([12, 6, 1]));
        let tiles: Vec<u64> = r["tiles"]
            .as_array()
            .expect("tiles")
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        assert_eq!(tiles.len(), 72);
        // Row 2 is forced to start with road, so the whole row is road; every row is uniform.
        for y in 0..6 {
            let row = &tiles[y * 12..(y + 1) * 12];
            assert!(row.iter().all(|t| *t == row[0]), "row {y} mixes tiles: {row:?}");
        }
        assert!(tiles[24..36].iter().all(|t| *t == 1));
        // Same params, same answer.
        assert_eq!(wfc_solve(&mut w, &road_params(5)).expect("again"), r);
    }

    #[test]
    fn overlapping_solve_reproduces_sample_symbols() {
        let mut w = world();
        let r = wfc_solve(
            &mut w,
            &json!({
                "size": [8, 8],
                "sample": { "size": [4, 4], "cells": [0, 1, 0, 1, 1, 0, 1, 0, 0, 1, 0, 1, 1, 0, 1, 0] },
                "n": 2,
                "periodic": true,
                "seed": 3,
            }),
        )
        .expect("solve");
        assert_eq!(r["model"], "overlapping");
        let values: Vec<u64> = r["values"]
            .as_array()
            .expect("values")
            .iter()
            .filter_map(Value::as_u64)
            .collect();
        assert_eq!(values.len(), 64);
        // A checkerboard sample only admits checkerboard output.
        for y in 0..8 {
            for x in 0..8 {
                assert_ne!(values[y * 8 + x], values[y * 8 + (x + 1) % 8]);
            }
        }
    }

    #[test]
    fn errors_carry_their_reasons() {
        let mut w = world();
        let e = wfc_solve(&mut w, &json!({ "size": [4, 4] })).expect_err("no model");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"));
        let e = wfc_solve(&mut w, &json!({ "size": [1000, 1000], "tiles": [{}] })).expect_err("too big");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"));
        let e = wfc_solve(&mut w, &json!({ "size": [4, 4], "tiles": [] })).expect_err("empty");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_invalid_model"));
        // Two tiles that must alternate cannot fill an odd periodic ring.
        let ring = |budget: u64| {
            json!({
                "size": [3, 1],
                "tiles": [{}, {}],
                "rules": [
                    { "tile": 0, "dir": "east", "allowed": [1] },
                    { "tile": 0, "dir": "west", "allowed": [1] },
                    { "tile": 1, "dir": "east", "allowed": [0] },
                    { "tile": 1, "dir": "west", "allowed": [0] },
                ],
                "periodic": true,
                "max_backtracks": budget,
            })
        };
        let e = wfc_solve(&mut w, &ring(100)).expect_err("unsatisfiable");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_contradiction"));
        let e = wfc_solve(&mut w, &ring(0)).expect_err("no budget");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_backtrack_limit"));
        let e = wfc_solve(
            &mut w,
            &json!({ "size": [4, 4], "tiles": [{}], "rules": [{ "tile": 0, "dir": "sideways", "allowed": [] }] }),
        )
        .expect_err("bad dir");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"));
    }

    /// ADR-5597: the tile list and the overlapping sample are capped, so a read-only call cannot
    /// make the world thread build an adjacency table of `6 * n * n` entries for any `n`
    /// (minutes of work, or an aborting allocation). Each of these calls is refused.
    #[test]
    fn oversized_tilesets_and_samples_are_refused_before_any_table_is_built() {
        let mut w = world();
        // 300 socket tiles x 8 transforms = 2 400 variants (> 2 048).
        let tiles: Vec<Value> = (0..300)
            .map(|i| json!({ "sockets": [format!("a{i}"), format!("b{i}"), format!("c{i}"), format!("d{i}")] }))
            .collect();
        let e = wfc_solve(
            &mut w,
            &json!({ "size": [2, 2], "symmetry": "all", "tiles": tiles }),
        )
        .expect_err("too many socket variants");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"), "{e:?}");
        // The same tiles without symmetry fit.
        assert!(wfc_solve(&mut w, &json!({ "size": [1, 1], "tiles": tiles })).is_ok());

        let plain: Vec<Value> = (0..=MAX_WFC_TILE_VARIANTS).map(|_| json!({})).collect();
        let e = wfc_solve(&mut w, &json!({ "size": [1, 1], "tiles": plain })).expect_err("too many tiles");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"), "{e:?}");

        // A 24 x 24 sample with 8 transforms may yield 4 608 patterns (> 4 096).
        let cells: Vec<u32> = (0..24 * 24).collect();
        let e = wfc_solve(
            &mut w,
            &json!({ "size": [2, 2], "symmetry": "all", "n": 2, "sample": { "size": [24, 24], "cells": cells } }),
        )
        .expect_err("too many patterns");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"), "{e:?}");

        // n = 9 in 2D is an 81-cell block (> 64).
        let cells: Vec<u32> = (0..81).map(|i| i % 2).collect();
        let e = wfc_solve(
            &mut w,
            &json!({ "size": [2, 2], "n": 9, "sample": { "size": [9, 9], "cells": cells } }),
        )
        .expect_err("pattern block too large");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"), "{e:?}");
    }

    #[test]
    fn socket_tiles_with_rotation_symmetry_answer_variants_and_a_matching_grid() {
        let mut w = world();
        // A straight road (sockets r on east and west) and grass: with rotations the road also runs
        // north-south, as variant `road@r1`.
        let params = json!({
            "size": [10, 10],
            "tiles": [
                { "name": "grass", "weight": 3.0, "sockets": ["g", "g", "g", "g"] },
                { "name": "road", "sockets": ["r", "g", "r", "g"] },
            ],
            "symmetry": "rotate",
            "seed": 9,
        });
        let r = wfc_solve(&mut w, &params).expect("solve");
        let names: Vec<&str> = r["variants"]
            .as_array()
            .expect("variants")
            .iter()
            .filter_map(|v| v["name"].as_str())
            .collect();
        assert_eq!(names, ["grass", "road", "road@r1"], "duplicate turns are dropped");
        assert_eq!(
            r,
            wfc_solve(&mut w, &params).expect("again"),
            "same seed, same grid"
        );
    }

    #[test]
    fn symmetry_without_sockets_or_with_rules_is_refused() {
        let mut w = world();
        let mut p = road_params(1);
        p["symmetry"] = json!("all");
        assert_eq!(
            reason_of(&wfc_solve(&mut w, &p).expect_err("no sockets")).as_deref(),
            Some("wfc_bad_params")
        );
        let p = json!({ "size": [4, 4], "tiles": [{ "sockets": ["a", "a", "a", "a"] }], "rules": [], "symmetry": "bad" });
        assert!(wfc_solve(&mut w, &p).is_err());
    }

    /// ADR-3027: classed 3D tiles answer variants by class, and the `wfc.solve` node with the same
    /// `seed` and tiles gives the same grid as this method.
    #[test]
    fn classed_3d_tiles_match_the_wfc_solve_node_for_the_same_seed() {
        use regia_procgen::{
            AttrColumn, CancelToken, Evaluator, NodeEntry, ProcGraph, ProcNodeRegistry, RunInputs,
        };
        let mut w = world();
        let p = json!({
            "size": [8, 8, 3],
            "tiles": [
                { "name": "air", "sockets": ["e", "e", "e", "e"], "class": "X", "up": "a", "down": "a" },
                { "name": "grass", "sockets": ["g", "g", "g", "g"], "class": "X", "up": "a", "down": "a" },
                { "name": "road", "sockets": ["g", "r", "g", "r"], "class": "I", "up": "a", "down": "a" },
                { "name": "corner", "sockets": ["r", "g", "g", "r"], "class": "L", "up": "a", "down": "a" },
            ],
            "symmetry": "all",
            "seed": 2912,
        });
        let answer = wfc_solve(&mut w, &p).expect("solve");
        // air 1, grass 1, road 2, corner 4.
        assert_eq!(answer["tile_count"], json!(8));
        let tiles: Vec<i64> = answer["tiles"]
            .as_array()
            .expect("tiles")
            .iter()
            .filter_map(Value::as_i64)
            .collect();
        let bad = json!({ "size": [4, 4], "tiles": [{ "sockets": ["r", "g", "g", "g"], "class": "T" }], "symmetry": "all" });
        assert_eq!(
            reason_of(&wfc_solve(&mut w, &bad).expect_err("class and sockets disagree")).as_deref(),
            Some("wfc_invalid_model")
        );

        let set = |e: NodeEntry, k: &str, v: &str| {
            e.with(k, regia_procgen::SettingValue::parse(v).expect("setting"))
        };
        let tiles_ron = "[(name: \"air\", sockets: (\"e\", \"e\", \"e\", \"e\"), class: \"X\", up: \"a\", down: \"a\"), \
            (name: \"grass\", sockets: (\"g\", \"g\", \"g\", \"g\"), class: \"X\", up: \"a\", down: \"a\"), \
            (name: \"road\", sockets: (\"g\", \"r\", \"g\", \"r\"), class: \"I\", up: \"a\", down: \"a\"), \
            (name: \"corner\", sockets: (\"r\", \"g\", \"g\", \"r\"), class: \"L\", up: \"a\", down: \"a\")]";
        let mut solve = NodeEntry::new("wfc.solve");
        for (k, v) in [
            ("tiles", tiles_ron),
            ("symmetry", "all"),
            ("size", "(8.0, 8.0, 3.0)"),
            ("seed", "2912"),
        ] {
            solve = set(solve, k, v);
        }
        let g = ProcGraph {
            nodes: [
                (1, solve),
                (2, set(NodeEntry::new("out.points"), "name", "\"cells\"")),
            ]
            .into(),
            edges: vec![regia_procgen::Edge::new(1, "out", 2, "in")],
            ..ProcGraph::default()
        };
        let c = g.compile(&ProcNodeRegistry::with_builtins()).expect("compile");
        let snap = std::sync::Arc::new(regia_procgen::StaticSnapshot::default());
        let r = Evaluator::new()
            .run(&c, &RunInputs::new(snap, 7), &CancelToken::new())
            .expect("run");
        let ids = match r.output.points.get("cells").and_then(|p| p.attrs.get("tile_id")) {
            Some(AttrColumn::Int(v)) => v.to_vec(),
            other => panic!("no tile_id: {other:?}"),
        };
        assert_eq!(ids, tiles, "the node and procgen.wfc_solve answer the same grid");
    }

    /// A wrong-typed socket-tile name is refused, not replaced by `tile<i>` (ADR-2622, ADR-5667).
    /// The rules model already read `name` through `opt_str`; the socket model did not.
    #[test]
    fn a_wrong_typed_socket_tile_name_is_refused() {
        let mut params = json!({
            "size": [10, 10],
            "tiles": [
                { "name": "grass", "weight": 3.0, "sockets": ["g", "g", "g", "g"] },
                { "name": "road", "sockets": ["r", "g", "r", "g"] },
            ],
            "symmetry": "rotate",
            "seed": 9,
        });
        params["tiles"][1]["name"] = json!(5);
        let e = wfc_solve(&mut world(), &params).expect_err("wrong-typed name");
        assert_eq!(reason_of(&e).as_deref(), Some("wfc_bad_params"), "{e:?}");
        assert!(
            e.message.contains("tiles[1].name must be a string"),
            "{}",
            e.message
        );
        params["tiles"][1]["name"] = Value::Null;
        wfc_solve(&mut world(), &params).expect("a null name is the default");
    }

    #[test]
    fn procgen_wfc_generate_answers_names_and_rejects_a_missing_tile_set() {
        let _method = "procgen.wfc_generate";
        let mut w = world();
        let missing = wfc_generate(&mut w, &json!({})).expect_err("no rules");
        assert_eq!(
            missing.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("F0002")
        );
        assert_eq!(reason_of(&missing).as_deref(), Some("wfc_bad_params"));
        let params = json!({
            "rules": {
                "format_version": 1,
                "dimensions": 2,
                "tiles": [{
                    "name": "grass",
                    "sockets": { "east": "0", "south": "0", "west": "0", "north": "0" }
                }]
            },
            "size": [4, 4],
            "seed": 1,
            "fixed": [{ "x": 0, "y": 0, "tile": "grass" }],
            "occupancy": { "cells": [[1, 1, 0]], "solid_tile": "grass" }
        });
        let answer = wfc_generate(&mut w, &params).expect("generate");
        assert_eq!(answer["size"], json!([4, 4, 1]));
        assert_eq!(answer["names"].as_array().map(Vec::len), Some(16));
        assert_eq!(answer["stats"]["rules_ok"], json!(true));
        assert_eq!(answer["stats"]["constrained_cells"], json!(2));
        assert_eq!(
            wfc_generate(&mut w, &params).expect("again")["tiles"],
            answer["tiles"]
        );
    }

    #[test]
    fn wfc_constraints_agent_solve_and_generate_enforce_path_border_count_and_errors() {
        let mut w = world();
        let params = json!({
            "size": [7, 7],
            "tiles": [
                { "name": "grass", "weight": 5.0 },
                { "name": "road", "weight": 1.5, "tags": ["walkable"] },
                { "name": "wall", "weight": 2.0, "tags": ["edge"] }
            ],
            "border": [{ "tags": ["edge"] }],
            "path": [{ "tags": ["walkable"], "endpoints": [[1, 1], [5, 5]] }],
            "count": [{ "tags": ["walkable"], "min": 9, "max": 18 }],
            "seed": 3
        });
        let answer = wfc_solve(&mut w, &params).expect("constrained wfc_solve");
        let tiles: Vec<usize> = answer["tiles"]
            .as_array()
            .expect("tiles")
            .iter()
            .filter_map(|v| v.as_u64().map(|n| n as usize))
            .collect();
        assert_eq!(tiles.len(), 49);
        // Every border cell must be wall (2).
        for x in 0..7 {
            assert_eq!(tiles[x], 2, "north border x={x}");
            assert_eq!(tiles[6 * 7 + x], 2, "south border x={x}");
        }
        for y in 0..7 {
            assert_eq!(tiles[y * 7], 2, "west border y={y}");
            assert_eq!(tiles[y * 7 + 6], 2, "east border y={y}");
        }
        let road_count = tiles.iter().filter(|&&t| t == 1).count();
        assert!(
            (9..=18).contains(&road_count),
            "road_count {road_count} outside [9, 18]"
        );
        // Same seed gives identical output.
        assert_eq!(wfc_solve(&mut w, &params).expect("repeat"), answer);

        // Unsatisfiable count must fail with wfc_unsatisfiable or wfc_gave_up.
        let impossible = json!({
            "size": [4, 4],
            "tiles": [{ "name": "grass" }, { "name": "road" }],
            "count": [{ "tiles": ["road"], "min": 20 }],
            "seed": 1
        });
        let err = wfc_solve(&mut w, &impossible).expect_err("min > cells");
        assert_eq!(reason_of(&err).as_deref(), Some("wfc_unsatisfiable"));

        // procgen.wfc_generate with border + count + socket path.
        let gen_params = json!({
            "rules": {
                "format_version": 1,
                "dimensions": 2,
                "tiles": [
                    { "name": "grass", "weight": 4.0, "sockets": { "east": "0", "south": "0", "west": "0", "north": "0" } },
                    { "name": "road_ew", "weight": 2.0, "sockets": { "east": "1", "south": "0", "west": "1", "north": "0" } },
                    { "name": "road_ns", "weight": 2.0, "sockets": { "east": "0", "south": "1", "west": "0", "north": "1" } },
                    { "name": "turn_es", "weight": 1.5, "sockets": { "east": "1", "south": "1", "west": "0", "north": "0" } },
                    { "name": "turn_sw", "weight": 1.5, "sockets": { "east": "0", "south": "1", "west": "1", "north": "0" } },
                    { "name": "turn_wn", "weight": 1.5, "sockets": { "east": "0", "south": "0", "west": "1", "north": "1" } },
                    { "name": "turn_ne", "weight": 1.5, "sockets": { "east": "1", "south": "0", "west": "0", "north": "1" } },
                    { "name": "cross", "weight": 1.0, "sockets": { "east": "1", "south": "1", "west": "1", "north": "1" } },
                    { "name": "cap_e", "weight": 0.6, "sockets": { "east": "1", "south": "0", "west": "0", "north": "0" } },
                    { "name": "cap_s", "weight": 0.6, "sockets": { "east": "0", "south": "1", "west": "0", "north": "0" } },
                    { "name": "cap_w", "weight": 0.6, "sockets": { "east": "0", "south": "0", "west": "1", "north": "0" } },
                    { "name": "cap_n", "weight": 0.6, "sockets": { "east": "0", "south": "0", "west": "0", "north": "1" } }
                ]
            },
            "size": [7, 7],
            "seed": 5,
            "tile_tags": { "open": ["grass"] },
            "border": [{ "tags": ["open"] }],
            "path": [{ "sockets": ["1"], "endpoints": [[1, 1], [5, 5]] }],
            "count": [{ "sockets": ["1"], "min": 9, "max": 25 }]
        });
        let generated = wfc_generate(&mut w, &gen_params).expect("constrained wfc_generate");
        let names: Vec<&str> = generated["names"]
            .as_array()
            .expect("names")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(names.len(), 49);
        for x in 0..7 {
            assert_eq!(names[x], "grass", "north border x={x}");
            assert_eq!(names[6 * 7 + x], "grass", "south border x={x}");
        }
        let non_grass = names.iter().filter(|&&n| n != "grass").count();
        assert!((9..=25).contains(&non_grass), "road count {non_grass}");
    }

    #[test]
    fn edged_path_without_sockets_is_wfc_invalid_model() {
        let mut w = world();
        let params = json!({
            "size": [4, 4],
            "tiles": [
                { "name": "grass", "weight": 1.0 },
                { "name": "road", "weight": 1.0 }
            ],
            "path": [{
                "tiles": ["road"],
                "edged": true,
                "endpoints": [[0, 0], [3, 3]]
            }],
            "seed": 1
        });
        let err = wfc_solve(&mut w, &params).expect_err("edged without sockets must not solve");
        assert_eq!(reason_of(&err).as_deref(), Some("wfc_invalid_model"));
        assert!(
            err.message.contains("edged"),
            "message should name edged, got {}",
            err.message
        );
    }
}
