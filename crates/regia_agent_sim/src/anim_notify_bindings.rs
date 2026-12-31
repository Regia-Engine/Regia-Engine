// SPDX-License-Identifier: MPL-2.0
//! Notify map authoring and diagnostic journal (ADR-11403).
use crate::anim_montage::invalid;
use crate::protocol::RpcError;
use regia_ecs::prelude::*;
use regia_framework::notify_bindings::{NotifyMap, NotifyMaps, NotifyRow, NotifyRuntime};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

#[doc(hidden)]
#[derive(Resource, Default)]
pub struct History(pub BTreeMap<String, Vec<Snapshot>>);
#[doc(hidden)]
#[derive(Clone)]
pub struct Snapshot {
    text: Option<String>,
    map: Option<NotifyMap>,
    default: Option<String>,
}
static TEMP_ID: AtomicU64 = AtomicU64::new(0);
fn error(error: impl std::fmt::Display) -> RpcError {
    invalid("notify_map_invalid", error.to_string())
}
fn asset(params: &Value) -> Result<String, RpcError> {
    let name = params
        .get("asset")
        .and_then(Value::as_str)
        .ok_or_else(|| error("asset must be a .notifymap.ron path"))?;
    if name.len() > 1024 || !name.ends_with(".notifymap.ron") {
        return Err(error("asset must end in .notifymap.ron"));
    }
    let clean = regia_core::project_path::check_relative(name).map_err(error)?;
    Ok(clean
        .iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}
fn text(world: &World, name: &str) -> Result<Option<String>, RpcError> {
    let path = crate::req_path::project_path(world, "asset", name)?;
    match crate::confined_fs::read_regular_capped(&path, 256 * 1024) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(error),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(invalid("notify_map_io", e.to_string())),
    }
}
fn write(world: &World, name: &str, text: &str) -> Result<(), RpcError> {
    let path = crate::req_path::project_path(world, "asset", name)?;
    let parent = path.parent().ok_or_else(|| error("asset has no parent"))?;
    std::fs::create_dir_all(parent).map_err(|e| invalid("notify_map_io", e.to_string()))?;
    let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("ron.{}.{}.tmp", std::process::id(), id));
    crate::req_path::write_new_temp(&temp, text.as_bytes())
        .map_err(|e| invalid("notify_map_io", e.to_string()))?;
    crate::confined_fs::rename(&temp, &path)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
        .map_err(|e| invalid("notify_map_io", e.to_string()))
}
/// Read a loaded map or an on-disk asset without changing runtime state.
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if params.get("asset").is_none() {
        return Ok(
            json!({ "maps": world.get_resource::<NotifyMaps>().map(|m| m.names().collect::<Vec<_>>()).unwrap_or_default(), "default": world.get_resource::<NotifyMaps>().and_then(|m| m.default.clone()) }),
        );
    }
    let name = asset(params)?;
    let map = match world
        .get_resource::<NotifyMaps>()
        .and_then(|m| m.get(&name))
        .cloned()
    {
        Some(map) => map,
        None => NotifyMap::from_ron(
            &text(world, &name)?.ok_or_else(|| invalid("notify_map_missing", "no loaded map or file"))?,
        )
        .map_err(error)?,
    };
    Ok(json!({ "asset": name, "map": map, "ron": map.to_ron().map_err(error)? }))
}
/// Apply one validated atomic edit and install it in the runtime. File publication precedes
/// runtime publication; rejected edits preserve bytes, runtime state, and undo history.
pub fn edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = asset(params)?;
    let edit = params.get("edit").ok_or_else(|| error("edit is required"))?;
    let op = edit
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| error("edit.op must be a string"))?;
    let before = text(world, &name)?;
    let existing = world
        .get_resource::<NotifyMaps>()
        .and_then(|m| m.get(&name))
        .cloned();
    if matches!(op, "load" | "set_default") && before.is_none() && existing.is_none() {
        return Err(invalid("notify_map_missing", "no loaded map or file"));
    }
    // `set` replaces the whole document and `undo` restores a snapshot, so neither reads the
    // current body; both can repair a file another writer left unparsable.
    let mut map = if matches!(op, "set" | "undo") {
        NotifyMap::new(Vec::new())
    } else {
        match before.as_deref() {
            Some(text) => NotifyMap::from_ron(text).map_err(error)?,
            None => existing.clone().unwrap_or_else(|| NotifyMap::new(Vec::new())),
        }
    };
    let undo = op == "undo";
    let previous = if undo {
        Some(
            world
                .get_resource::<History>()
                .and_then(|h| h.0.get(&name))
                .and_then(|s| s.last())
                .cloned()
                .ok_or_else(|| invalid("notify_map_no_undo", "no undo history"))?,
        )
    } else {
        None
    };
    match op {
        "set" => {
            map = NotifyMap::from_ron(
                edit.get("ron")
                    .and_then(Value::as_str)
                    .ok_or_else(|| error("set requires ron"))?,
            )
            .map_err(error)?
        }
        "add_row" => map.rows.push(
            serde_json::from_value::<NotifyRow>(
                edit.get("row").cloned().ok_or_else(|| error("row is required"))?,
            )
            .map_err(error)?,
        ),
        "set_row" | "remove_row" => {
            // A non-integer index is a type error (invalid_params); a missing or
            // out-of-range one is outside the row list.
            let index = crate::params::opt_u64(edit, "index")?
                .and_then(|n| usize::try_from(n).ok())
                .filter(|i| *i < map.rows.len())
                .ok_or_else(|| error("index is outside the row list"))?;
            if op == "remove_row" {
                map.rows.remove(index);
            } else {
                map.rows[index] =
                    serde_json::from_value(edit.get("row").cloned().ok_or_else(|| error("row is required"))?)
                        .map_err(error)?;
            }
        }
        "undo" => {
            let snapshot = previous.as_ref().ok_or_else(|| error("missing undo snapshot"))?;
            map = snapshot
                .map
                .clone()
                .or_else(|| snapshot.text.as_deref().and_then(|t| NotifyMap::from_ron(t).ok()))
                .unwrap_or_else(|| NotifyMap::new(Vec::new()));
        }
        "load" | "set_default" => {}
        _ => return Err(error("unknown edit op")),
    }
    map.validate().map_err(error)?;
    let rendered = if undo {
        previous.as_ref().and_then(|s| s.text.clone())
    } else {
        Some(map.to_ron().map_err(error)?)
    };
    if crate::params::opt_bool(params, "dry_run")?.unwrap_or(false) {
        return Ok(json!({"saved": false, "map": map}));
    }
    if undo && rendered.is_none() {
        let path = crate::req_path::project_path(world, "asset", &name)?;
        if path.exists() {
            std::fs::remove_file(path).map_err(|e| invalid("notify_map_io", e.to_string()))?;
        }
    } else if op != "load" && op != "set_default" {
        write(
            world,
            &name,
            rendered
                .as_deref()
                .ok_or_else(|| error("missing serialized map"))?,
        )?;
    }
    let default_before = world.get_resource::<NotifyMaps>().and_then(|m| m.default.clone());
    world.init_resource::<NotifyMaps>();
    if let Some(snapshot) = &previous {
        let mut maps = world.resource_mut::<NotifyMaps>();
        if let Some(old) = &snapshot.map {
            maps.insert(&name, old.clone()).map_err(error)?;
        } else {
            maps.remove(&name);
        }
        maps.default = snapshot.default.clone();
    } else {
        world
            .resource_mut::<NotifyMaps>()
            .insert(&name, map.clone())
            .map_err(error)?;
        if op == "set_default" {
            world.resource_mut::<NotifyMaps>().default = Some(name.clone());
        }
    }
    world.init_resource::<History>();
    let mut history = world.resource_mut::<History>();
    let stack = history.0.entry(name.clone()).or_default();
    if undo {
        stack.pop();
    } else {
        if stack.len() == 16 {
            stack.remove(0);
        }
        stack.push(Snapshot {
            text: before,
            map: existing,
            default: default_before,
        });
    }
    Ok(
        json!({"asset": name, "saved": op != "load" && op != "set_default", "map": map, "undo_depth": stack.len()}),
    )
}
/// Bounded recent dispatch outcomes, optionally restricted by entity and frame window.
pub fn log(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let frames = match params.get("frames") {
        None => 60,
        Some(v) => v
            .as_u64()
            .filter(|n| *n <= 120)
            .ok_or_else(|| error("frames must be an integer in 0..=120"))?,
    };
    let entity = match params.get("entity") {
        None => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| error("entity must be an integer"))?),
    };
    let Some(rt) = world.get_resource::<NotifyRuntime>() else {
        return Ok(json!({"frame": 0, "log": [], "stats": null}));
    };
    let rows: Vec<_> = rt
        .log
        .iter()
        .filter(|r| rt.frame.saturating_sub(r.frame) < frames && entity.is_none_or(|e| e == r.entity))
        .collect();
    Ok(json!({"frame": rt.frame, "log": rows, "stats": rt.stats}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::App;
    use regia_framework::notify_bindings::{NotifyAction, NotifyBindingsPlugin};
    // The dispatcher links its own build of this module, so its types are the ones to name.
    use regia_agent::internals::anim_notify_bindings::History;
    fn call(app: &mut App, method: &str, params: Value) -> Result<Value, RpcError> {
        crate::dispatch::call_in_process(app.world_mut(), method, params).expect("synchronous handler")
    }
    #[test]
    fn notify_binding_guide_exposes_methods_and_book_topic() {
        for method in ["anim.notify_map_get", "anim.notify_map_edit", "anim.notify_log"] {
            assert!(
                crate::discovery::guide_mentions(method),
                "{method} is discoverable"
            );
        }
        let mut app = App::new();
        let topic = call(&mut app, "agent.guide", json!({"topic": "notify-bindings"}))
            .expect("notify binding guide topic");
        assert_eq!(topic["topic"], "notify-bindings");
        assert!(
            topic["text"]
                .as_str()
                .expect("guide text")
                .contains("FixedUpdate")
        );
    }

    #[test]
    fn notify_binding_contracts_publish_explainable_handler_codes() {
        for (method, codes) in [
            (
                "anim.notify_map_get",
                &["notify_map_invalid", "notify_map_io", "notify_map_missing"][..],
            ),
            (
                "anim.notify_map_edit",
                &[
                    "notify_map_invalid",
                    "notify_map_io",
                    "notify_map_missing",
                    "notify_map_no_undo",
                ][..],
            ),
            ("anim.notify_log", &["notify_map_invalid"][..]),
        ] {
            let contract = crate::contract::contract(method).expect("notify contract");
            assert_eq!(contract.errors, codes, "{method} publishes handler errors");
            for code in codes {
                let help = crate::discovery::errors_explain(&json!({"code": code}))
                    .expect("notify error is explained");
                assert_eq!(help["code"], *code);
                assert_eq!(help["jsonrpc"], crate::protocol::INVALID_PARAMS);
                assert!(!help["fix"].as_str().expect("recovery hint").is_empty());
            }
        }
    }

    #[test]
    fn atomic_edits_undo_validation_and_dispatch_log_through_protocol() {
        let root = regia_test_utils::unique_temp_dir("notify-map-agent");
        std::fs::create_dir_all(&root).expect("root");
        let mut app = App::new();
        app.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.add_plugins(NotifyBindingsPlugin);
        let name = "anim/notify.notifymap.ron";
        let map = NotifyMap::new(vec![NotifyRow::new(
            "Swing*",
            NotifyAction::Event { name: "hit".into() },
        )]);
        call(
            &mut app,
            "anim.notify_map_edit",
            json!({"asset":name, "edit":{"op":"set", "ron":map.to_ron().expect("ron")}}),
        )
        .expect("set");
        let before = std::fs::read(root.join(name)).expect("file");
        let read = call(&mut app, "anim.notify_map_get", json!({"asset":name})).expect("read");
        assert_eq!(read["map"]["rows"].as_array().expect("rows").len(), 1);
        let normalized = call(
            &mut app,
            "anim.notify_map_get",
            json!({"asset":"anim\\notify.notifymap.ron"}),
        )
        .expect("normalized path");
        assert_eq!(normalized["asset"], name);
        assert_eq!(normalized["map"], read["map"]);
        let row = NotifyRow::new("Jump", NotifyAction::Event { name: "jump".into() });
        call(
            &mut app,
            "anim.notify_map_edit",
            json!({"asset":name,"edit":{"op":"add_row","row":row}}),
        )
        .expect("add");
        let depth = app.world().resource::<History>().0[name].len();
        let invalid_row = json!({"match":"Sw*ing", "action":{"Event":{"name":"hit"}}});
        assert!(
            call(
                &mut app,
                "anim.notify_map_edit",
                json!({"asset":name,"edit":{"op":"set_row","index":0,"row":invalid_row}})
            )
            .is_err()
        );
        assert_eq!(app.world().resource::<History>().0[name].len(), depth);
        call(
            &mut app,
            "anim.notify_map_edit",
            json!({"asset":name,"edit":{"op":"undo"}}),
        )
        .expect("undo");
        assert_eq!(std::fs::read(root.join(name)).expect("undo file"), before);
        let rig = app.world_mut().spawn_empty().id();
        call(
            &mut app,
            "scene.add_component",
            json!({"entity": rig.to_bits(), "component": "NotifyBindings", "value": {"map": name}}),
        )
        .expect("bind through the agent protocol");
        app.world_mut()
            .write_message(regia_animation::events::AnimNotify {
                entity: rig,
                name: "Swing".into(),
                payload: Some("payload".into()),
            });
        app.world_mut().run_schedule(regia_app::PostUpdate);
        app.world_mut().run_schedule(regia_app::FixedUpdate);
        let log = call(
            &mut app,
            "anim.notify_log",
            json!({"entity":rig.to_bits(), "frames":120}),
        )
        .expect("log");
        assert_eq!(log["log"][0]["outcome"], "triggered");
        assert_eq!(log["log"][0]["payload"], "payload");
        assert!(call(&mut app, "anim.notify_map_edit", json!({"asset":"../outside.notifymap.ron","edit":{"op":"set","ron":"(format_version:1,rows:[])"}})).is_err());
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[cfg(test)]
mod undo_tests {
    use super::*;
    #[test]
    fn undo_creation_and_default_selection_restore_prior_presence() {
        let root = regia_test_utils::unique_temp_dir("notify-undo-presence");
        std::fs::create_dir_all(&root).expect("root");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        let asset = "empty.notifymap.ron";
        edit(
            &mut world,
            &json!({"asset":asset,"edit":{"op":"set","ron":"(format_version:1,rows:[])"}}),
        )
        .expect("create");
        edit(&mut world, &json!({"asset":asset,"edit":{"op":"set_default"}})).expect("default");
        assert_eq!(world.resource::<NotifyMaps>().default.as_deref(), Some(asset));
        edit(&mut world, &json!({"asset":asset,"edit":{"op":"undo"}})).expect("undo selection");
        assert!(world.resource::<NotifyMaps>().default.is_none());
        assert!(root.join(asset).exists());
        edit(&mut world, &json!({"asset":asset,"edit":{"op":"undo"}})).expect("undo creation");
        assert!(!root.join(asset).exists());
        assert!(world.resource::<NotifyMaps>().get(asset).is_none());
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn set_and_undo_repair_an_unparsable_file_while_row_edits_still_reject_it() {
        let root = regia_test_utils::unique_temp_dir("notify-repair-unparsable");
        std::fs::create_dir_all(&root).expect("root");
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.clone()),
        });
        let asset = "hero.notifymap.ron";
        let first = "(format_version:1,rows:[])";
        let second = NotifyMap::new(vec![NotifyRow::new(
            "Swing*",
            regia_framework::notify_bindings::NotifyAction::Event { name: "hit".into() },
        )])
        .to_ron()
        .expect("ron");
        edit(
            &mut world,
            &json!({"asset":asset,"edit":{"op":"set","ron":first}}),
        )
        .expect("first");
        let first_bytes = std::fs::read(root.join(asset)).expect("first file");
        edit(
            &mut world,
            &json!({"asset":asset,"edit":{"op":"set","ron":second}}),
        )
        .expect("second");
        let truncated = "(format_version:1,rows:[(match:\"Sw";
        std::fs::write(root.join(asset), truncated).expect("truncate");
        let row = NotifyRow::new(
            "Jump",
            regia_framework::notify_bindings::NotifyAction::Event { name: "jump".into() },
        );
        assert!(
            edit(
                &mut world,
                &json!({"asset":asset,"edit":{"op":"add_row","row":row}})
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join(asset)).expect("unchanged"),
            truncated
        );
        edit(&mut world, &json!({"asset":asset,"edit":{"op":"undo"}})).expect("undo repairs");
        assert_eq!(std::fs::read(root.join(asset)).expect("restored"), first_bytes);
        std::fs::write(root.join(asset), truncated).expect("truncate again");
        let saved = edit(
            &mut world,
            &json!({"asset":asset,"edit":{"op":"set","ron":second}}),
        )
        .expect("set repairs");
        assert_eq!(saved["map"]["rows"].as_array().expect("rows").len(), 1);
        let text = std::fs::read_to_string(root.join(asset)).expect("repaired");
        assert_eq!(NotifyMap::from_ron(&text).expect("parses").rows.len(), 1);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;
    use regia_animation::events::AnimNotify;
    use regia_app::{App, FixedUpdate, PostUpdate};
    use regia_framework::notify_bindings::{NotifyAction, NotifyBindings, NotifyBindingsPlugin};

    #[test]
    fn evicted_pending_records_cannot_change_retained_record_outcomes() {
        let mut app = App::new();
        app.add_plugins(NotifyBindingsPlugin);
        app.world_mut()
            .resource_mut::<NotifyMaps>()
            .insert(
                "journal",
                NotifyMap::new(vec![NotifyRow::new(
                    "Hit",
                    NotifyAction::Event { name: "hit".into() },
                )]),
            )
            .expect("map");
        let rig = app
            .world_mut()
            .spawn(NotifyBindings {
                map: "journal".into(),
            })
            .id();
        for (name, count) in [("Hit", 100), ("Hit", 256), ("Noise", 300)] {
            for _ in 0..count {
                app.world_mut().write_message(AnimNotify {
                    entity: rig,
                    name: name.into(),
                    // Identical events still need distinct journal identities.
                    payload: Some("same".into()),
                });
            }
            app.world_mut().run_schedule(PostUpdate);
        }
        app.world_mut().run_schedule(FixedUpdate);
        let observed = log(app.world_mut(), &json!({"frames": 120})).expect("journal");
        assert_eq!(observed["stats"]["triggered"][4], 256);
        assert_eq!(observed["stats"]["cap"], 100);
        // The first frame and the first 44 records of the second frame were evicted.
        // Fixed delivery accepts second-frame records 0..156, so 112 retained ones succeed.
        let retained: Vec<_> = observed["log"]
            .as_array()
            .expect("journal rows")
            .iter()
            .filter(|r| r["frame"] == 2)
            .collect();
        assert_eq!(retained.len(), 212);
        assert_eq!(
            retained.iter().filter(|r| r["outcome"] == "triggered").count(),
            112
        );
        assert_eq!(retained.iter().filter(|r| r["outcome"] == "cap").count(), 100);

        app.world_mut().resource_mut::<NotifyRuntime>().log.clear();
        app.world_mut().write_message(AnimNotify {
            entity: rig,
            name: "Hit".into(),
            payload: Some("same".into()),
        });
        app.world_mut().run_schedule(PostUpdate);
        app.world_mut().run_schedule(FixedUpdate);
        let observed = log(app.world_mut(), &json!({"frames": 120})).expect("reused journal");
        assert_eq!(observed["log"].as_array().expect("rows").len(), 1);
        assert_eq!(observed["log"][0]["outcome"], "triggered");
        assert_eq!(observed["stats"]["triggered"][4], 257);

        for _ in 0..120 {
            app.world_mut().run_schedule(PostUpdate);
        }
        assert!(
            app.world().resource::<NotifyRuntime>().log.is_empty(),
            "raw journal retention has the same 120-frame bound as the agent window"
        );
    }
}
