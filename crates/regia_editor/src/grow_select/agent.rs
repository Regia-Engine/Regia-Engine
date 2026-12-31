// SPDX-License-Identifier: MPL-2.0
//! `editor.select_grow` and `editor.grow_transform` (book page `book/agents/grow-region-select.md`).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

use super::sources::{bounds_of, group_offset};
use super::{
    GroupTransform, GrowAxis, GrowError, GrowKind, GrowRules, GrowSeed, GrownGroup, cancel_live,
    current_group, grow_from, origin_offset, set_group, transform_group,
};
use crate::command::resolve_entity;
use crate::viewport_agent::Handler;

/// Member ids a reply lists unless `limit` says otherwise.
const DEFAULT_LIMIT: u64 = 4096;
/// Most member ids one reply may list.
const MAX_LIMIT: u64 = 1 << 20;

impl From<GrowError> for RpcError {
    fn from(err: GrowError) -> Self {
        Self::new(INVALID_PARAMS, err.code(), err.to_string(), err.hint())
    }
}

fn bad_seed(message: impl Into<String>) -> RpcError {
    GrowError::Seed(message.into()).into()
}

fn bad_transform(message: impl Into<String>) -> RpcError {
    GrowError::Transform(message.into()).into()
}

/// The object `value`, holding no key outside `known`.
fn object<'a>(value: &'a Value, what: &str, known: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let map = value
        .as_object()
        .ok_or_else(|| format!("`{what}` must be an object"))?;
    match map.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("`{what}` has no `{key}` (it takes {})", known.join(", "))),
        None => Ok(map),
    }
}

/// `value` as `N` finite numbers.
fn numbers<const N: usize>(value: &Value, what: &str) -> Result<[f32; N], String> {
    let wrong = || format!("`{what}` must be {N} finite numbers");
    let items = value
        .as_array()
        .filter(|items| items.len() == N)
        .ok_or_else(wrong)?;
    let mut out = [0.0; N];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = number(item).ok_or_else(wrong)?;
    }
    Ok(out)
}

fn number(value: &Value) -> Option<f32> {
    value.as_f64().map(|v| v as f32).filter(|v| v.is_finite())
}

/// `params[name]`, with `null` read as absent.
fn given<'a>(params: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    params.get(name).filter(|v| !v.is_null())
}

/// A 64-bit id: a number, or decimal text from a client whose numbers are doubles.
fn id_of(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

fn seed_entity(world: &World, seed: &Map<String, Value>) -> Result<Option<Entity>, RpcError> {
    given(seed, "entity")
        .map(|value| {
            id_of(value)
                .and_then(|bits| resolve_entity(world, bits))
                .ok_or_else(|| bad_seed("`seed.entity` names no live entity"))
        })
        .transpose()
}

/// Reads `seed`.
fn read_seed(world: &mut World, value: &Value) -> Result<GrowSeed, RpcError> {
    let seed = object(
        value,
        "seed",
        &["kind", "entity", "cell", "at", "class", "id", "index"],
    )
    .map_err(bad_seed)?;
    let kind = seed
        .get("kind")
        .and_then(Value::as_str)
        .and_then(GrowKind::parse)
        .ok_or_else(|| bad_seed("`seed.kind` must be terrain, scatter, voxel or splat"))?;
    let entity = seed_entity(world, seed)?;
    let terrain = |world: &mut World| {
        entity
            .or_else(|| crate::terrain_tool::target_terrain(world))
            .ok_or_else(|| bad_seed("the level has no terrain"))
    };
    match kind {
        GrowKind::Terrain => {
            let terrain = terrain(world)?;
            let cell = match (given(seed, "cell"), given(seed, "at")) {
                (Some(cell), None) => cell
                    .as_array()
                    .and_then(|items| match items.as_slice() {
                        [col, row] => Some([
                            u32::try_from(col.as_u64()?).ok()?,
                            u32::try_from(row.as_u64()?).ok()?,
                        ]),
                        _ => None,
                    })
                    .ok_or_else(|| bad_seed("`seed.cell` must be [column, row]"))?,
                (None, Some(at)) => {
                    let [x, z] = numbers(at, "seed.at").map_err(bad_seed)?;
                    let offset = origin_offset(world);
                    cell_at(world, terrain, x + offset.x, z + offset.z)?
                }
                _ => return Err(bad_seed("a terrain seed takes `cell` or `at`, one of them")),
            };
            Ok(GrowSeed::Terrain { terrain, cell })
        }
        GrowKind::Scatter => match (given(seed, "class"), given(seed, "id")) {
            (Some(class), Some(id)) => Ok(GrowSeed::Painted {
                terrain: terrain(world)?,
                class: class
                    .as_str()
                    .ok_or_else(|| bad_seed("`seed.class` must be a string"))?
                    .to_owned(),
                id: id_of(id).ok_or_else(|| bad_seed("`seed.id` must be an instance id"))?,
            }),
            (None, None) => Ok(GrowSeed::Instance {
                entity: entity
                    .ok_or_else(|| bad_seed("a scatter seed takes `entity`, or `class` and `id`"))?,
            }),
            _ => Err(bad_seed("a painted scatter seed takes both `class` and `id`")),
        },
        GrowKind::Voxel => Ok(GrowSeed::Voxel {
            entity: entity.ok_or_else(|| bad_seed("a voxel seed takes `entity`"))?,
        }),
        GrowKind::Splat => Ok(GrowSeed::Splat {
            index: given(seed, "index")
                .and_then(Value::as_u64)
                .and_then(|index| u32::try_from(index).ok())
                .ok_or_else(|| bad_seed("a splat seed takes `index`"))?,
        }),
    }
}

/// The height sample nearest to map position (`x`, `z`).
pub(super) fn cell_at(world: &World, terrain: Entity, x: f32, z: f32) -> Result<[u32; 2], GrowError> {
    let map = &world
        .get::<regia_terrain::Terrain>(terrain)
        .ok_or_else(|| GrowError::Seed("the seed's entity is not a terrain".into()))?
        .map;
    let [col, row] = map.world_to_grid(x, z).map(f32::round);
    let inside = |at: f32, count: u32| at >= 0.0 && at < count as f32;
    if inside(col, map.width()) && inside(row, map.height()) {
        Ok([col as u32, row as u32])
    } else {
        Err(GrowError::Seed("the point is outside the terrain".into()))
    }
}

/// `rules` over the kind's defaults: a missing limit keeps its default, `null` turns it off.
fn read_rules(value: Option<&Value>, kind: GrowKind) -> Result<GrowRules, GrowError> {
    let mut rules = kind.default_rules();
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(rules);
    };
    let map = object(
        value,
        "rules",
        &[
            "label",
            "height_step",
            "normal_angle",
            "max_distance",
            "link_distance",
        ],
    )
    .map_err(GrowError::Rules)?;
    match map.get("label") {
        None => {}
        Some(Value::Null) => rules.label = false,
        Some(Value::Bool(on)) => rules.label = *on,
        Some(_) => return Err(GrowError::Rules("`label` must be true, false or null".into())),
    }
    for (name, slot) in [
        ("height_step", &mut rules.height_step),
        ("normal_angle", &mut rules.normal_angle),
        ("max_distance", &mut rules.max_distance),
    ] {
        match map.get(name) {
            None => {}
            Some(Value::Null) => *slot = None,
            Some(value) => {
                *slot =
                    Some(number(value).ok_or_else(|| {
                        GrowError::Rules(format!("`{name}` must be a finite number, or null"))
                    })?);
            }
        }
    }
    if let Some(value) = given(map, "link_distance") {
        rules.link_distance = number(value)
            .ok_or_else(|| GrowError::Rules("`link_distance` must be a finite number".into()))?;
    }
    rules.validate()?;
    Ok(rules)
}

fn read_limit(params: &Value) -> Result<usize, RpcError> {
    match params.get("limit") {
        None | Some(Value::Null) => Ok(DEFAULT_LIMIT as usize),
        Some(value) => value
            .as_u64()
            .filter(|limit| *limit <= MAX_LIMIT)
            .map(|limit| limit as usize)
            .ok_or_else(|| RpcError::invalid_params(format!("`limit` must be 0 to {MAX_LIMIT}"))),
    }
}

/// The reply's description of `group`. Terrain members are `[column, row]`, as a seed's `cell` is.
/// Painted ids are text: they use all 64 bits.
fn group_json(world: &World, group: &GrownGroup, limit: usize) -> Result<Value, RpcError> {
    let offset = group_offset(world, group);
    let [min, max] = bounds_of(world, group)?.map(|p| p - offset);
    let ids = group.member_ids(limit);
    let members: Vec<Value> = match group {
        GrownGroup::Painted { .. } => ids.iter().map(|id| json!(id.to_string())).collect(),
        GrownGroup::Terrain { terrain, .. } => {
            let width = resolve_entity(world, *terrain)
                .and_then(|e| world.get::<regia_terrain::Terrain>(e))
                .map(|t| u64::from(t.map.width()))
                .ok_or(GrowError::Stale)?;
            ids.iter().map(|id| json!([id % width, id / width])).collect()
        }
        _ => ids.into_iter().map(Value::from).collect(),
    };
    let mut out = json!({
        "kind": group.kind().name(),
        "count": group.len(),
        "truncated": members.len() < group.len(),
        "members": members,
        "bounds": { "min": min.to_array(), "max": max.to_array() },
    });
    match group {
        GrownGroup::Terrain { terrain, .. } => out["terrain"] = json!(terrain),
        GrownGroup::Painted { terrain, class, .. } => {
            out["terrain"] = json!(terrain);
            out["class"] = json!(class);
        }
        GrownGroup::Instances(_) | GrownGroup::Voxels(_) | GrownGroup::Splats(_) => {}
    }
    Ok(out)
}

/// `editor.select_grow`.
fn select_grow(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = read_limit(params)?;
    let seed = params
        .get("seed")
        .ok_or_else(|| bad_seed("`seed` is missing (null clears the group)"))?;
    if seed.is_null() {
        cancel_live(world);
        set_group(world, None);
        return Ok(json!({ "kind": null, "count": 0, "members": [], "truncated": false }));
    }
    let seed = read_seed(world, seed)?;
    let rules = read_rules(params.get("rules"), seed.kind())?;
    // A dragged group is not where it belongs until the drag ends.
    cancel_live(world);
    let group = grow_from(world, &seed, &rules)?;
    let out = group_json(world, &group, limit)?;
    set_group(world, Some(group));
    Ok(out)
}

/// `editor.grow_transform`.
fn grow_transform(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = read_limit(params)?;
    let empty = Map::new();
    let map = params.as_object().unwrap_or(&empty);
    let copy = match given(map, "op").map(Value::as_str) {
        None | Some(Some("move")) => false,
        Some(Some("copy")) => true,
        Some(_) => return Err(bad_transform("`op` must be move or copy")),
    };
    let mut transform = GroupTransform::default();
    if let Some(value) = given(map, "translate") {
        transform.translate = Vec3::from_array(numbers(value, "translate").map_err(bad_transform)?);
    }
    if let Some(value) = given(map, "rotate") {
        let rotate = object(value, "rotate", &["axis", "degrees"]).map_err(bad_transform)?;
        transform.axis = match given(rotate, "axis").map(Value::as_str) {
            None => GrowAxis::Y,
            Some(name) => [GrowAxis::X, GrowAxis::Y, GrowAxis::Z]
                .into_iter()
                .find(|axis| Some(axis.name()) == name)
                .ok_or_else(|| bad_transform("`rotate.axis` must be x, y or z"))?,
        };
        transform.degrees = given(rotate, "degrees")
            .and_then(number)
            .ok_or_else(|| bad_transform("`rotate.degrees` must be a finite number"))?;
    }
    if let Some(value) = given(map, "scale") {
        transform.scale = number(value).ok_or_else(|| bad_transform("`scale` must be a finite number"))?;
    }
    cancel_live(world);
    let group = current_group(world).ok_or(GrowError::NoGroup)?;
    let pivot = given(map, "pivot")
        .map(|value| numbers(value, "pivot").map(Vec3::from_array))
        .transpose()
        .map_err(bad_transform)?
        .map(|p| p + group_offset(world, &group));
    let changed = transform_group(world, copy, pivot, &transform)?;
    let group = current_group(world).ok_or(GrowError::NoGroup)?;
    let mut out = group_json(world, &group, limit)?;
    out["changed"] = json!(changed);
    Ok(out)
}

const LIMIT_PARAM: ParamSchema = ParamSchema {
    name: "limit",
    kind: "integer",
    required: false,
    description: "Most member ids to list (default 4096, at most 1048576); `count` is always the full number.",
};

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.select_grow",
                tool: "select_grow",
                description: "Select one connected region from a seed: a terrain cell, a scatter instance, a voxel \
                    (grid block) or a splat. It grows over connected neighbors until a rule stops it: a material or \
                    label change, a height step, a normal angle or a distance from the seed. The result is the \
                    current grown group that editor.grow_transform moves or copies; groups of entities are also \
                    selected. The same scene, seed and rules give the same members.",
                params: &[
                    ParamSchema {
                        name: "seed",
                        kind: "object",
                        required: true,
                        description: "{ kind: terrain, cell: [column, row] | at: [x, z], entity? }, { kind: scatter, \
                            entity } or { kind: scatter, class, id, entity? } for painted scatter, { kind: voxel, \
                            entity }, { kind: splat, index }. null clears the group.",
                    },
                    ParamSchema {
                        name: "rules",
                        kind: "object",
                        required: false,
                        description: "{ label: bool, height_step: meters, normal_angle: degrees, max_distance: meters, \
                            link_distance: meters }. A missing rule keeps the kind's default, null turns it off. \
                            link_distance is how far apart scatter instances or splats may be and still connect.",
                    },
                    LIMIT_PARAM,
                ],
                result: "{ kind, count, members: [id] (terrain: [[column, row]]), truncated, bounds: { min, max }, \
                    terrain?, class? }; error codes grow_seed, grow_rules, grow_too_large, grow_too_dense, grow_no_splats",
                mutating: true,
                permission: Permission::EditScene,
            },
            select_grow as Handler,
        ),
        (
            MethodSchema {
                name: "editor.grow_transform",
                tool: "grow_transform",
                description: "Move, turn or scale the group of editor.select_grow as one, or place a transformed copy \
                    of it, as one undo step. Afterwards the moved members or the copies are the current group. Terrain \
                    cells move by whole samples, voxels by whole blocks.",
                params: &[
                    ParamSchema {
                        name: "op",
                        kind: "string",
                        required: false,
                        description: "move (default) or copy.",
                    },
                    ParamSchema {
                        name: "translate",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] meters. Painted scatter stays on the ground: y must be 0.",
                    },
                    ParamSchema {
                        name: "rotate",
                        kind: "object",
                        required: false,
                        description: "{ axis: x | y | z (default y), degrees }. Terrain cells and painted scatter turn \
                            about y only.",
                    },
                    ParamSchema {
                        name: "scale",
                        kind: "number",
                        required: false,
                        description: "Uniform scale about the pivot, 0.01 to 100 (default 1).",
                    },
                    ParamSchema {
                        name: "pivot",
                        kind: "array",
                        required: false,
                        description: "[x, y, z] to turn and scale about (default: the middle of the group's bounds).",
                    },
                    LIMIT_PARAM,
                ],
                result: "{ changed, kind, count, members, truncated, bounds: { min, max }, terrain?, class? }; \
                    error codes grow_no_group, grow_stale, grow_transform, grow_outside_terrain, grow_full, grow_busy, \
                    grow_edit",
                mutating: true,
                permission: Permission::EditScene,
            },
            grow_transform as Handler,
        ),
    ]
}
