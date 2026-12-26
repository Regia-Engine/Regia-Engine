// SPDX-License-Identifier: MPL-2.0
//! Compact agent surface: `compact.look`, `compact.query`, `compact.act` and `compact.undo`
//! (ADR-15789, `book/agents/compact-surface.md`).
//!
//! The four methods are extension methods. They exist only when this module is compiled
//! (`compact-surface`) and a host calls [`install_compact_surface`]. Acts edit a prototype
//! integer scene, not the ECS world. See `docs/specs/agent-compact-surface.md`.

use regia_app::prelude::*;
use serde_json::{Map, Value, json};

use crate::extension::AgentExtension;
use crate::protocol::{self, RpcError};
use crate::schema::{MethodSchema, ParamSchema, Permission};

use facade::tool_census;
use world::parse_acts;

pub use facade::{CompactTool, ToolCensus, tool_for_method, tool_for_name};
pub use gbnf::{GbnfError, MAX_GRAMMAR_INPUT, export_act_gbnf, gbnf_accepts, sample_act_calls};
pub use query::{
    Axis, Clearance, OutlineSeg, QuadViews, Section, SliceRect, clearance, pack_quad, section_outline,
};
pub use world::{
    Act, COORD_LIMIT, CompactError, CompactWorld, MAX_ACTS, MAX_EXTENT, MAX_OBJECTS, MAX_UNDO, MIN_EXTENT,
    Solid,
};

mod facade;
mod gbnf;
mod query;
mod world;

const NO_PARAMS: &[ParamSchema] = &[];

const QUERY_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "kind",
        kind: "string",
        required: true,
        description: "`gbnf`, `map`, `method`, `clearance` or `section`",
    },
    ParamSchema {
        name: "name",
        kind: "string",
        required: false,
        description: "For `method`: the built-in method name",
    },
    ParamSchema {
        name: "axis",
        kind: "string",
        required: false,
        description: "For `section`: `x`, `y` or `z`",
    },
    ParamSchema {
        name: "at",
        kind: "integer",
        required: false,
        description: "For `section`: the plane position on `axis`",
    },
];

const ACT_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "acts",
        kind: "array",
        required: false,
        description: "A batch of act objects. Omit it to send one act as the params object.",
    },
    ParamSchema {
        name: "verb",
        kind: "string",
        required: false,
        description: "For one act: `spawn`, `move` or `remove`",
    },
    ParamSchema {
        name: "id",
        kind: "string",
        required: false,
        description: "Object id, `[a-z][a-z0-9_]{0,15}`",
    },
    ParamSchema {
        name: "x",
        kind: "integer",
        required: false,
        description: "Center x",
    },
    ParamSchema {
        name: "y",
        kind: "integer",
        required: false,
        description: "Center y",
    },
    ParamSchema {
        name: "z",
        kind: "integer",
        required: false,
        description: "Center z",
    },
    ParamSchema {
        name: "hx",
        kind: "integer",
        required: false,
        description: "Half extent on x (`spawn` only)",
    },
    ParamSchema {
        name: "hy",
        kind: "integer",
        required: false,
        description: "Half extent on y (`spawn` only)",
    },
    ParamSchema {
        name: "hz",
        kind: "integer",
        required: false,
        description: "Half extent on z (`spawn` only)",
    },
];

/// Packed RGBA8 image stored for `compact.look`. `bytes` is the pixel buffer, not returned inline.
#[derive(Clone, Debug)]
struct StoredQuad {
    width: u32,
    height: u32,
    bytes: Vec<u8>,
}

/// Session state for the four compact tools.
#[derive(Resource, Clone, Debug, Default)]
pub struct CompactSession {
    world: CompactWorld,
    quad: Option<StoredQuad>,
}

impl CompactSession {
    /// The prototype scene.
    #[must_use]
    pub fn world(&self) -> &CompactWorld {
        &self.world
    }

    /// Pack four thumbnails and keep the image for `compact.look`.
    ///
    /// `look` reports `width`, `height` and the byte length. It does not return the pixels.
    pub fn set_views(&mut self, views: QuadViews<'_>) -> Result<(), CompactError> {
        let width = views.width.checked_mul(2).ok_or(CompactError::ImageSize)?;
        let height = views.height.checked_mul(2).ok_or(CompactError::ImageSize)?;
        let bytes = pack_quad(views)?;
        self.quad = Some(StoredQuad { width, height, bytes });
        Ok(())
    }
}

/// Register `compact.look`, `compact.query`, `compact.act` and `compact.undo`.
pub fn install_compact_surface(world: &mut World) {
    {
        let _session = world.get_resource_or_insert_with(CompactSession::default);
    }
    let mut extension = world
        .get_resource::<AgentExtension>()
        .cloned()
        .unwrap_or_default();
    extension.register(look_schema(), on_look);
    extension.register(query_schema(), on_query);
    extension.register(act_schema(), on_act);
    extension.register(undo_schema(), on_undo);
    extension.add_capability(
        "compact_surface",
        "Four tools over the method table: look, query, act and undo.",
    );
    world.insert_resource(extension);
}

fn look_schema() -> MethodSchema {
    MethodSchema {
        name: "compact.look",
        tool: "compact_look",
        description: "List the compact scene and, when a host stored one, the packed four-view thumbnail size.",
        params: NO_PARAMS,
        result: "{ count, objects: [{ id, x, y, z, hx, hy, hz }], quad: null | { width, height, bytes } }",
        mutating: false,
        permission: Permission::Read,
    }
}

fn query_schema() -> MethodSchema {
    MethodSchema {
        name: "compact.query",
        tool: "compact_query",
        description: "Query the act grammar, the tool map, one method card, clearance or a section outline.",
        params: QUERY_PARAMS,
        result: "gbnf: { gbnf }; map: { look, query, act, undo, methods }; method: { name, tool, mutating, permission, description }; clearance: { id_a, id_b, distance_sq, distance_floor }; section: { axis, at, rects, outline }",
        mutating: false,
        permission: Permission::Read,
    }
}

fn act_schema() -> MethodSchema {
    MethodSchema {
        name: "compact.act",
        tool: "compact_act",
        description: "Apply one act or a batch. A failed batch restores the scene to the checkpoint taken before it.",
        params: ACT_PARAMS,
        result: "{ applied: true, objects, undo_depth }",
        mutating: true,
        permission: Permission::EditScene,
    }
}

fn undo_schema() -> MethodSchema {
    MethodSchema {
        name: "compact.undo",
        tool: "compact_undo",
        description: "Restore the compact scene to the checkpoint before the last successful batch.",
        params: NO_PARAMS,
        result: "{ objects, undo_depth }",
        mutating: true,
        permission: Permission::EditScene,
    }
}

fn on_look(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    with_session(world, |session| {
        empty_params(params)?;
        let objects: Vec<Value> = session
            .world
            .iter()
            .map(|(id, solid)| {
                json!({
                    "id": id,
                    "x": solid.x,
                    "y": solid.y,
                    "z": solid.z,
                    "hx": solid.hx,
                    "hy": solid.hy,
                    "hz": solid.hz,
                })
            })
            .collect();
        let quad = session.quad.as_ref().map(|image| {
            json!({
                "width": image.width,
                "height": image.height,
                "bytes": image.bytes.len(),
            })
        });
        Ok(json!({
            "count": session.world.len(),
            "objects": objects,
            "quad": quad,
        }))
    })
}

fn on_query(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    with_session(world, |session| {
        let map = object_params(params)?;
        let kind = map
            .get("kind")
            .and_then(Value::as_str)
            .ok_or(CompactError::BadArgs)?;
        match kind {
            "gbnf" => {
                allow_only(map, &["kind"])?;
                Ok(json!({ "gbnf": export_act_gbnf() }))
            }
            "map" => {
                allow_only(map, &["kind"])?;
                let census = tool_census();
                Ok(json!({
                    "look": census.look,
                    "query": census.query,
                    "act": census.act,
                    "undo": census.undo,
                    "methods": census.methods(),
                }))
            }
            "method" => {
                allow_only(map, &["kind", "name"])?;
                let name = map
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or(CompactError::BadArgs)?;
                let Some(method) = crate::schema::method(name) else {
                    return Err(CompactError::UnknownMethod);
                };
                Ok(json!({
                    "name": method.name,
                    "tool": tool_for_method(method).name(),
                    "mutating": method.mutating,
                    "permission": method.permission.name(),
                    "description": method.description,
                }))
            }
            "clearance" => {
                allow_only(map, &["kind"])?;
                let gap = clearance(&session.world)?;
                Ok(json!({
                    "id_a": gap.id_a,
                    "id_b": gap.id_b,
                    "distance_sq": gap.distance_sq,
                    "distance_floor": gap.distance_floor,
                }))
            }
            "section" => {
                allow_only(map, &["kind", "axis", "at"])?;
                let axis_name = map
                    .get("axis")
                    .and_then(Value::as_str)
                    .ok_or(CompactError::BadArgs)?;
                let axis = query::Axis::parse(axis_name)?;
                let at_value = map.get("at").ok_or(CompactError::BadArgs)?;
                let at = json_i32(at_value)?;
                Ok(section_json(&section_outline(&session.world, axis, at)))
            }
            _ => Err(CompactError::UnknownKind),
        }
    })
}

fn on_act(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    with_session(world, |session| {
        let acts = parse_acts(params)?;
        session.world.apply_batch(&acts)?;
        Ok(json!({
            "applied": true,
            "objects": session.world.len(),
            "undo_depth": session.world.undo_depth(),
        }))
    })
}

fn on_undo(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    with_session(world, |session| {
        empty_params(params)?;
        session.world.undo()?;
        Ok(json!({
            "objects": session.world.len(),
            "undo_depth": session.world.undo_depth(),
        }))
    })
}

fn with_session(
    world: &mut World,
    body: impl FnOnce(&mut CompactSession) -> Result<Value, CompactError>,
) -> Result<Value, RpcError> {
    if world.get_resource::<CompactSession>().is_none() {
        world.insert_resource(CompactSession::default());
    }
    let Some(mut session) = world.get_resource_mut::<CompactSession>() else {
        return Err(to_rpc(CompactError::BadCheckpoint));
    };
    body(&mut session).map_err(to_rpc)
}

fn to_rpc(error: CompactError) -> RpcError {
    let json_code = match &error {
        CompactError::UnknownObject { .. } | CompactError::UnknownMethod | CompactError::NoCheckpoint => {
            protocol::NOT_FOUND
        }
        CompactError::BadCheckpoint | CompactError::RestoreMismatch => protocol::INTERNAL_ERROR,
        _ => protocol::INVALID_PARAMS,
    };
    let mut rpc = RpcError::new(
        json_code,
        error.code(),
        error.to_string(),
        "see book/agents/compact-surface.md",
    );
    if let CompactError::RolledBack { index, cause } = &error
        && let Some(Value::Object(data)) = rpc.data.as_mut()
    {
        data.insert("index".to_string(), json!(index));
        data.insert("cause".to_string(), json!(cause.code()));
    }
    rpc
}

fn empty_params(params: &Value) -> Result<(), CompactError> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) if map.is_empty() => Ok(()),
        Value::Object(_) => Err(CompactError::UnknownField),
        _ => Err(CompactError::BadArgs),
    }
}

fn object_params(params: &Value) -> Result<&Map<String, Value>, CompactError> {
    params.as_object().ok_or(CompactError::BadArgs)
}

fn allow_only(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), CompactError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        Err(CompactError::UnknownField)
    } else {
        Ok(())
    }
}

fn json_i32(value: &Value) -> Result<i32, CompactError> {
    let Some(number) = value.as_i64() else {
        return Err(CompactError::BadNumber);
    };
    i32::try_from(number).map_err(|_| CompactError::BadNumber)
}

fn section_json(section: &query::Section) -> Value {
    let rects: Vec<Value> = section
        .rects
        .iter()
        .map(|rect| {
            json!({
                "id": rect.id,
                "u0": rect.u0,
                "v0": rect.v0,
                "u1": rect.u1,
                "v1": rect.v1,
            })
        })
        .collect();
    let outline: Vec<Value> = section
        .outline
        .iter()
        .map(|edge| {
            json!({
                "u0": edge.u0,
                "v0": edge.v0,
                "u1": edge.u1,
                "v1": edge.v1,
            })
        })
        .collect();
    json!({
        "axis": section.axis.name(),
        "at": section.at,
        "rects": rects,
        "outline": outline,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{AgentInbox, process_requests};
    use crate::protocol::{Request, Response};
    use crate::server::Inbound;

    fn code_of(error: &RpcError) -> Option<&str> {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
    }

    #[test]
    fn registered_names_are_the_four_tools() {
        let mut world = World::new();
        install_compact_surface(&mut world);
        let names = world
            .get_resource::<AgentExtension>()
            .map(AgentExtension::method_names)
            .unwrap_or_default();
        assert!(names.contains(&"compact.look"));
        assert!(names.contains(&"compact.query"));
        assert!(names.contains(&"compact.act"));
        assert!(names.contains(&"compact.undo"));
    }

    #[test]
    fn compact_act_batch_failure_answers_rolled_back_and_look_is_unchanged() {
        let mut world = World::new();
        install_compact_surface(&mut world);
        let spawned = on_act(
            &mut world,
            &json!({
                "verb": "spawn",
                "id": "a",
                "x": 0,
                "y": 0,
                "z": 0,
                "hx": 1,
                "hy": 1,
                "hz": 1
            }),
        );
        assert!(spawned.is_ok());
        let before = on_look(&mut world, &Value::Null);
        let failed = on_act(
            &mut world,
            &json!({
                "acts": [
                    { "verb": "spawn", "id": "b", "x": 5, "y": 0, "z": 0, "hx": 1, "hy": 1, "hz": 1 },
                    { "verb": "remove", "id": "missing" }
                ]
            }),
        );
        match failed {
            Err(error) => {
                assert_eq!(code_of(&error), Some("compact_batch_rolled_back"));
                assert_eq!(
                    error
                        .data
                        .as_ref()
                        .and_then(|data| data.get("index"))
                        .and_then(Value::as_u64),
                    Some(1)
                );
                assert_eq!(
                    error
                        .data
                        .as_ref()
                        .and_then(|data| data.get("cause"))
                        .and_then(Value::as_str),
                    Some("compact_unknown_object")
                );
            }
            Ok(value) => panic!("{value}"),
        }
        assert_eq!(on_look(&mut world, &Value::Null).ok(), before.ok());
        let grammar = on_query(&mut world, &json!({ "kind": "gbnf" }));
        match grammar {
            Ok(value) => assert!(
                value
                    .get("gbnf")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.contains("root ::="))
            ),
            Err(error) => panic!("{error:?}"),
        }
    }

    fn drive(app: &mut App, method: &str, params: Value) -> Response {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
        let queued = inbox_tx.send(Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: method.into(),
                params,
            },
            reply: tx,
        });
        assert!(queued.is_ok());
        app.world_mut().insert_resource(AgentInbox(inbox_rx));
        process_requests(app.world_mut());
        drop(inbox_tx);
        match rx.try_recv() {
            Ok(response) => response,
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn compact_methods_round_trip_through_the_dispatcher() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        install_compact_surface(app.world_mut());
        let look = drive(&mut app, "compact.look", Value::Null);
        assert_eq!(
            look.result
                .as_ref()
                .and_then(|value| value.get("count"))
                .and_then(Value::as_u64),
            Some(0)
        );
        let act = drive(
            &mut app,
            "compact.act",
            json!({ "verb": "spawn", "id": "a", "x": 0, "y": 0, "z": 0, "hx": 1, "hy": 1, "hz": 1 }),
        );
        assert_eq!(
            act.result
                .as_ref()
                .and_then(|value| value.get("applied"))
                .and_then(Value::as_bool),
            Some(true)
        );
        let again = drive(&mut app, "compact.look", json!({}));
        assert_eq!(
            again
                .result
                .as_ref()
                .and_then(|value| value.get("count"))
                .and_then(Value::as_u64),
            Some(1)
        );
        let undo = drive(&mut app, "compact.undo", Value::Null);
        assert_eq!(
            undo.result
                .as_ref()
                .and_then(|value| value.get("objects"))
                .and_then(Value::as_u64),
            Some(0)
        );
        let query = drive(
            &mut app,
            "compact.query",
            json!({ "kind": "method", "name": "agent.hello" }),
        );
        assert_eq!(
            query
                .result
                .as_ref()
                .and_then(|value| value.get("tool"))
                .and_then(Value::as_str),
            Some("look")
        );
    }
}
