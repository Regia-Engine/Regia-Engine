// SPDX-License-Identifier: MPL-2.0
//! Playtest checklists (spec 146 § 5, ADR-16410).
//!
//! An agent proposes manual items (a person marks Works or Broken) and auto items
//! (a `play.expect` condition the editor judges once while Play is running). The
//! checklist is editor-local JSON under `.regia/playtest/`, not a content format.
//! `save_as_test` writes the auto items as an existing `.functest.ron` script.
//!
//! The method is `editor.playtest`. The schema permission is Read because the method
//! table has one permission: the handler checks Play, EditScene, or an in-process
//! caller per action. A hosted caller is checked against its tool scope. Propose mode
//! removes Play from the narrowed profile even when that scope still has Play.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{INVALID_PARAMS, PERMISSION_DENIED, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::viewport_agent::Handler;

/// Bytes of one captured frame, filled by a capture path or a test.
///
/// Attach screenshot copies `bytes` into `.regia/playtest/`. An empty buffer is
/// `playtest_no_frame`: this module does not invent a frame.
#[derive(Resource, Clone, Debug, Default)]
pub struct PlaytestFramePng {
    /// PNG bytes of the frame. Empty means no frame is available.
    pub bytes: Vec<u8>,
    /// Play frame the bytes came from.
    pub frame: u64,
}

const FORMAT_VERSION: u32 = 1;
const MAX_ITEMS: usize = 32;
const MAX_KEPT: usize = 32;
const MAX_TEXT: usize = 512;
const MAX_NOTE: usize = 1024;
const MAX_KINDS: usize = 32;
const MAX_KIND_BYTES: usize = 32;
const KIND_RESULT: &str = "playtest_result";
const KIND_OFFER: &str = "playtest_offer";

static TMP_N: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Item {
    text: String,
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expect: Option<Value>,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    screenshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Checklist {
    format_version: u32,
    id: String,
    title: String,
    items: Vec<Item>,
    closed: bool,
}

#[derive(Clone, Debug, Default)]
struct Caps {
    result: bool,
    offer: bool,
}

#[derive(Resource, Clone, Debug, Default)]
struct Store {
    root: Option<PathBuf>,
    loaded: bool,
    next_n: u64,
    checklists: Vec<Checklist>,
    caps: BTreeMap<u64, Caps>,
    offers: BTreeSet<u64>,
    outbound: Vec<(u64, Value)>,
    /// Last hot-reload generation already observed. `None` means not yet observed.
    seen_generation: Option<u32>,
    drafts: BTreeMap<(String, usize), String>,
    note_focused: bool,
    /// Manual row whose note field should take focus on the next draw.
    focus_note: Option<usize>,
}

const PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "action",
        kind: "string",
        required: true,
        description: "propose, state, answer, close, or save_as_test.",
    },
    ParamSchema {
        name: "title",
        kind: "string",
        required: false,
        description: "For propose: checklist title, 1 to 512 bytes.",
    },
    ParamSchema {
        name: "items",
        kind: "array",
        required: false,
        description: "For propose: 1 to 32 {text, kind: manual|auto, expect?}. \
            An auto item's expect is a play.expect object.",
    },
    ParamSchema {
        name: "id",
        kind: "string",
        required: false,
        description: "Checklist id (pt-N). state without id returns the newest open checklist.",
    },
    ParamSchema {
        name: "index",
        kind: "integer",
        required: false,
        description: "For answer: zero-based item index.",
    },
    ParamSchema {
        name: "status",
        kind: "string",
        required: false,
        description: "For answer: works or broken. passed and failed are set by the editor.",
    },
    ParamSchema {
        name: "note",
        kind: "string",
        required: false,
        description: "For answer: note, at most 1024 bytes. Empty clears it.",
    },
    ParamSchema {
        name: "screenshot",
        kind: "boolean",
        required: false,
        description: "For answer: true copies the current PlaytestFramePng onto a manual item.",
    },
];

fn fail(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "See book/agents/playtest.md")
}

fn owner_only() -> RpcError {
    RpcError::new(
        PERMISSION_DENIED,
        "session_owner_only",
        "Only an in-process editor call can do this",
        "Use the Playtest panel",
    )
}

fn io_err(err: &std::io::Error) -> RpcError {
    fail("playtest_io", format!("Playtest file error: {err}"))
}

/// `editor.playtest`, installed by `agent_ext::all_methods`.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.playtest",
            tool: "editor_playtest",
            description: "Playtest checklist. propose (needs play) opens manual and auto items and \
                raises the Playtest panel. state reads one checklist. answer and close are \
                in-process only. save_as_test (needs edit_scene) writes auto items as a \
                .functest.ron script. Auto items are judged once while Play is running.",
            params: PARAMS,
            result: "{id, title, items, closed} for propose, state, answer and close; \
                {path, id} for save_as_test. Item fields: text, kind, status, note?, screenshot?, frame?.",
            mutating: true,
            permission: Permission::Read,
        },
        playtest as Handler,
    )]
}

fn playtest(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("playtest_bad_action", "`action` must be a string"))?;
    match action {
        "propose" => propose(world, params),
        "state" => state(world, params),
        "answer" => answer(world, params),
        "close" => close(world, params),
        "save_as_test" => save_as_test(world, params),
        _ => Err(fail(
            "playtest_bad_action",
            "`action` must be propose, state, answer, close, or save_as_test",
        )),
    }
}

fn require_permission(world: &World, permission: Permission) -> Result<(), RpcError> {
    if let Some(caller) = regia_agent::scope::current_caller(world) {
        if caller.allows_permission(permission) {
            Ok(())
        } else {
            Err(caller.denied_error("editor.playtest", permission))
        }
    } else if world
        .get_resource::<regia_agent::AgentPermissions>()
        .is_some_and(|profile| !profile.allows(permission))
    {
        Err(world
            .resource::<regia_agent::AgentPermissions>()
            .denied_error(permission))
    } else {
        Ok(())
    }
}

fn sync_project(world: &mut World) -> Result<(), RpcError> {
    // The panel calls this every frame, so the paths are compared in place and cloned only when
    // the project changed.
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_ref());
    let same = world
        .get_resource::<Store>()
        .is_some_and(|store| store.loaded && store.root.as_ref() == root);
    if same {
        return Ok(());
    }
    let root = root.cloned();
    let (caps, offers, outbound, seen, drafts, note_focused, focus_note) = world
        .get_resource::<Store>()
        .map(|store| {
            (
                store.caps.clone(),
                store.offers.clone(),
                store.outbound.clone(),
                store.seen_generation,
                store.drafts.clone(),
                store.note_focused,
                store.focus_note,
            )
        })
        .unwrap_or_default();
    let mut store = Store {
        root: root.clone(),
        loaded: true,
        next_n: 1,
        caps,
        offers,
        outbound,
        seen_generation: seen,
        drafts,
        note_focused,
        focus_note,
        ..Store::default()
    };
    if let Some(root) = &root {
        load_dir(root, &mut store)?;
    }
    world.insert_resource(store);
    Ok(())
}

fn require_root(world: &mut World) -> Result<PathBuf, RpcError> {
    sync_project(world)?;
    world
        .get_resource::<Store>()
        .and_then(|store| store.root.clone())
        .ok_or_else(|| {
            fail(
                "playtest_no_project",
                "Open a project before saving a playtest checklist",
            )
        })
}

fn load_dir(root: &Path, store: &mut Store) -> Result<(), RpcError> {
    let dir = playtest_dir(root);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_err(&err)),
    };
    let mut loaded = Vec::new();
    let mut max_n = 0u64;
    for entry in entries {
        let entry = entry.map_err(|err| io_err(&err))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(n) = checklist_file_number(name) else {
            continue;
        };
        max_n = max_n.max(n);
        let text = match regia_agent::confined_fs::read_to_string(entry.path()) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let Ok(list) = serde_json::from_str::<Checklist>(&text) else {
            continue;
        };
        if list.format_version == FORMAT_VERSION && list.id == format!("pt-{n}") {
            loaded.push(list);
        }
    }
    loaded.sort_by_key(|list| id_number(&list.id).unwrap_or(0));
    if loaded.len() > MAX_KEPT {
        let drop_n = loaded.len() - MAX_KEPT;
        loaded.drain(0..drop_n);
    }
    store.checklists = loaded;
    store.next_n = max_n.saturating_add(1).max(1);
    Ok(())
}

fn playtest_dir(root: &Path) -> PathBuf {
    root.join(".regia").join("playtest")
}

fn checklist_file_number(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".json")?;
    id_number(stem)
}

fn id_number(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("pt-")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn propose(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_permission(world, Permission::Play)?;
    let root = require_root(world)?;
    let title = params
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("playtest_bad_items", "`title` must be a non-empty string"))?;
    if title.is_empty() || title.len() > MAX_TEXT {
        return Err(fail("playtest_bad_items", "`title` must be 1 to 512 bytes"));
    }
    let raw_items = params
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("playtest_bad_items", "`items` must be an array of 1 to 32 items"))?;
    if raw_items.is_empty() || raw_items.len() > MAX_ITEMS {
        return Err(fail("playtest_bad_items", "`items` must hold 1 to 32 items"));
    }
    let mut items = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        items.push(parse_item(raw)?);
    }
    let id_n = world.resource::<Store>().next_n;
    let list = Checklist {
        format_version: FORMAT_VERSION,
        id: format!("pt-{id_n}"),
        title: title.to_string(),
        items,
        closed: false,
    };
    persist_one(&root, &list)?;
    {
        let mut store = world.resource_mut::<Store>();
        store.next_n = id_n.saturating_add(1);
        store.checklists.push(list);
    }
    prune(&root, world)?;
    let id = format!("pt-{id_n}");
    checklist_value(world, &id)
}

fn parse_item(raw: &Value) -> Result<Item, RpcError> {
    let obj = raw
        .as_object()
        .ok_or_else(|| fail("playtest_bad_items", "each item must be an object"))?;
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("playtest_bad_items", "each item needs `text`"))?;
    if text.is_empty() || text.len() > MAX_TEXT {
        return Err(fail("playtest_bad_items", "item `text` must be 1 to 512 bytes"));
    }
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("playtest_bad_items", "each item needs `kind`"))?;
    let expect = match kind {
        "manual" => None,
        "auto" => {
            let expect = obj
                .get("expect")
                .ok_or_else(|| fail("playtest_bad_items", "an auto item needs an `expect` object"))?;
            if !expect.is_object() {
                return Err(fail(
                    "playtest_bad_items",
                    "an auto item's `expect` must be an object",
                ));
            }
            Some(expect.clone())
        }
        _ => {
            return Err(fail("playtest_bad_items", "`kind` must be manual or auto"));
        }
    };
    Ok(Item {
        text: text.to_string(),
        kind: kind.to_string(),
        expect,
        status: "open".to_string(),
        note: None,
        screenshot: None,
        frame: None,
    })
}

fn state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    sync_project(world)?;
    let id = match params.get("id") {
        None | Some(Value::Null) => newest_id(world)?,
        Some(value) => value
            .as_str()
            .ok_or_else(|| fail("playtest_bad_items", "`id` must be a string"))?
            .to_string(),
    };
    checklist_value(world, &id)
}

fn newest_id(world: &World) -> Result<String, RpcError> {
    let store = world
        .get_resource::<Store>()
        .ok_or_else(|| fail("playtest_not_found", "No playtest checklist is open"))?;
    store
        .checklists
        .iter()
        .rev()
        .find(|list| !list.closed)
        .or_else(|| store.checklists.last())
        .map(|list| list.id.clone())
        .ok_or_else(|| fail("playtest_not_found", "No playtest checklist is open"))
}

fn answer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if regia_agent::scope::current_caller(world).is_some() {
        return Err(owner_only());
    }
    let root = require_root(world)?;
    let id = required_id(params)?;
    let index = required_index(params)?;
    let screenshot = match params.get("screenshot") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(fail("playtest_bad_items", "`screenshot` must be a boolean"));
        }
    };
    let note = match params.get("note") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            if text.len() > MAX_NOTE {
                return Err(fail("playtest_bad_items", "`note` must be at most 1024 bytes"));
            }
            Some(text.clone())
        }
        Some(_) => return Err(fail("playtest_bad_items", "`note` must be a string")),
    };
    let status = match params.get("status") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(fail("playtest_bad_items", "`status` must be a string")),
    };
    if let Some(status) = &status
        && status != "works"
        && status != "broken"
    {
        return Err(fail("playtest_bad_items", "`status` must be works or broken"));
    }
    let frame_png = if screenshot {
        let frame = world.get_resource::<PlaytestFramePng>().cloned();
        let Some(frame) = frame.filter(|frame| !frame.bytes.is_empty()) else {
            return Err(fail(
                "playtest_no_frame",
                "No frame has been captured for this play session",
            ));
        };
        Some(frame)
    } else {
        None
    };
    let relative = frame_png
        .as_ref()
        .map(|_| format!(".regia/playtest/{id}-{index}.png"));
    let (before, after) = {
        let mut store = world.resource_mut::<Store>();
        let list = store
            .checklists
            .iter_mut()
            .find(|list| list.id == id)
            .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
        if list.closed {
            return Err(fail("playtest_closed", "That checklist is already closed"));
        }
        let before = list.clone();
        {
            let item = list
                .items
                .get_mut(index)
                .ok_or_else(|| fail("playtest_bad_items", "`index` is outside the checklist"))?;
            if item.kind != "manual" {
                return Err(fail(
                    "playtest_bad_items",
                    "answer applies to a manual item; auto items are judged while Play runs",
                ));
            }
            if let Some(status) = status {
                item.status = status;
            } else if item.status != "works" && item.status != "broken" {
                return Err(fail(
                    "playtest_bad_items",
                    "answer needs `status` works or broken while the item is still open",
                ));
            }
            if let Some(note) = note {
                item.note = if note.is_empty() { None } else { Some(note) };
            }
            if let Some(relative) = relative {
                item.screenshot = Some(relative);
                item.frame = frame_png.as_ref().map(|frame| frame.frame);
            }
        }
        let after = list.clone();
        (before, after)
    };
    // The picture is written once the answer is accepted.
    let shot = match &frame_png {
        Some(frame) => write_atomic(
            &playtest_dir(&root).join(format!("{id}-{index}.png")),
            &frame.bytes,
        ),
        None => Ok(()),
    };
    if let Err(err) = shot.and_then(|()| persist_one(&root, &after)) {
        if let Some(slot) = world
            .resource_mut::<Store>()
            .checklists
            .iter_mut()
            .find(|list| list.id == id)
        {
            *slot = before;
        }
        return Err(err);
    }
    world.resource_mut::<Store>().drafts.remove(&(id.clone(), index));
    checklist_value(world, &id)
}

fn close(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if regia_agent::scope::current_caller(world).is_some() {
        return Err(owner_only());
    }
    let root = require_root(world)?;
    let id = required_id(params)?;
    let result_line = {
        let mut store = world.resource_mut::<Store>();
        let snapshot = {
            let list = store
                .checklists
                .iter_mut()
                .find(|list| list.id == id)
                .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
            if list.closed {
                return Err(fail("playtest_closed", "That checklist is already closed"));
            }
            list.closed = true;
            list.clone()
        };
        let line = json!({
            "kind": KIND_RESULT,
            "id": snapshot.id,
            "items": snapshot.items.iter().map(item_value).collect::<Vec<_>>(),
        });
        let targets: Vec<u64> = store
            .caps
            .iter()
            .filter(|(_, caps)| caps.result)
            .map(|(session, _)| *session)
            .collect();
        for session in targets {
            store.outbound.push((session, line.clone()));
        }
        snapshot
    };
    persist_one(&root, &result_line)?;
    checklist_value(world, &id)
}

fn save_as_test(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_permission(world, Permission::EditScene)?;
    let root = require_root(world)?;
    let id = required_id(params)?;
    let (title, autos) = {
        let store = world.resource::<Store>();
        let list = store
            .checklists
            .iter()
            .find(|list| list.id == id)
            .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
        if list.closed {
            return Err(fail(
                "playtest_closed",
                "A closed checklist cannot be saved as a test",
            ));
        }
        let autos: Vec<(String, Value)> = list
            .items
            .iter()
            .filter(|item| item.kind == "auto")
            .filter_map(|item| item.expect.clone().map(|expect| (item.text.clone(), expect)))
            .collect();
        if autos.is_empty() {
            return Err(fail(
                "playtest_no_auto_items",
                "save_as_test needs at least one auto item",
            ));
        }
        (list.title.clone(), autos)
    };
    let body = script_ron(&title, &autos)?;
    let relative = format!("tests/functional/{id}.functest.ron");
    let path = root
        .join("tests")
        .join("functional")
        .join(format!("{id}.functest.ron"));
    crate::atomic_write::guard_direct_write(&path).map_err(|message| fail("locked_by_other", message))?;
    write_atomic(&path, body.as_bytes())?;
    Ok(json!({"path": relative, "id": id}))
}

fn required_id(params: &Value) -> Result<String, RpcError> {
    params
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| fail("playtest_bad_items", "`id` must be a non-empty string"))
}

fn required_index(params: &Value) -> Result<usize, RpcError> {
    let number = params
        .get("index")
        .and_then(Value::as_u64)
        .ok_or_else(|| fail("playtest_bad_items", "`index` must be an integer"))?;
    usize::try_from(number).map_err(|_| fail("playtest_bad_items", "`index` is out of range"))
}

fn checklist_value(world: &World, id: &str) -> Result<Value, RpcError> {
    let store = world
        .get_resource::<Store>()
        .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
    let list = store
        .checklists
        .iter()
        .find(|list| list.id == id)
        .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
    Ok(json!({
        "id": list.id,
        "title": list.title,
        "closed": list.closed,
        "items": list.items.iter().map(item_value).collect::<Vec<_>>(),
    }))
}

fn item_value(item: &Item) -> Value {
    let mut value = json!({
        "text": item.text,
        "kind": item.kind,
        "status": item.status,
    });
    if let Some(note) = &item.note {
        value["note"] = json!(note);
    }
    if let Some(screenshot) = &item.screenshot {
        value["screenshot"] = json!(screenshot);
    }
    if let Some(frame) = item.frame {
        value["frame"] = json!(frame);
    }
    value
}

fn persist_one(root: &Path, list: &Checklist) -> Result<(), RpcError> {
    let path = playtest_dir(root).join(format!("{}.json", list.id));
    let bytes =
        serde_json::to_vec_pretty(list).map_err(|_| fail("playtest_io", "Cannot encode the checklist"))?;
    write_atomic(&path, &bytes)
}

fn prune(root: &Path, world: &mut World) -> Result<(), RpcError> {
    let dir = playtest_dir(root);
    loop {
        let too_many = world.resource::<Store>().checklists.len() > MAX_KEPT;
        if !too_many {
            return Ok(());
        }
        let old = world.resource_mut::<Store>().checklists.remove(0);
        let json_path = dir.join(format!("{}.json", old.id));
        match std::fs::remove_file(&json_path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_err(&err)),
        }
        remove_shots(&dir, &old.id)?;
    }
}

fn remove_shots(dir: &Path, id: &str) -> Result<(), RpcError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(io_err(&err)),
    };
    let prefix = format!("{id}-");
    for entry in entries {
        let entry = entry.map_err(|err| io_err(&err))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(&prefix) && name.ends_with(".png") {
            std::fs::remove_file(entry.path()).map_err(|err| io_err(&err))?;
        }
    }
    Ok(())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RpcError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| io_err(&err))?;
    }
    let n = TMP_N.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("playtest");
    let tmp = path.with_file_name(format!(".{file_name}.{}.{n}.tmp", std::process::id()));
    regia_agent::confined_fs::write(&tmp, bytes).map_err(|err| io_err(&err))?;
    match regia_agent::confined_fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(first) => {
            let _ = std::fs::remove_file(path);
            if path.exists() {
                let _ = std::fs::remove_file(&tmp);
                Err(io_err(&first))
            } else {
                regia_agent::confined_fs::rename(&tmp, path).map_err(|err| {
                    let _ = std::fs::remove_file(&tmp);
                    io_err(&err)
                })
            }
        }
    }
}

fn script_ron(title: &str, autos: &[(String, Value)]) -> Result<String, RpcError> {
    let mut expects = String::new();
    for (index, (name, condition)) in autos.iter().enumerate() {
        if index > 0 {
            expects.push_str(", ");
        }
        expects.push_str(&format!(
            "(name: {}, condition: {})",
            ron_string(name),
            json_to_ron(condition)?
        ));
    }
    Ok(format!(
        "FuncTestScript(\n    format_version: 1,\n    steps: [\n        (\n            name: {},\n            expect: [{expects}],\n        ),\n    ],\n)\n",
        ron_string(title)
    ))
}

fn json_to_ron(value: &Value) -> Result<String, RpcError> {
    Ok(match value {
        Value::Null => {
            return Err(fail("playtest_bad_items", "an auto expect cannot contain null"));
        }
        Value::Bool(value) => {
            if *value {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Value::Number(number) => {
            if let Some(float) = number.as_f64()
                && !float.is_finite()
            {
                return Err(fail(
                    "playtest_bad_items",
                    "an auto expect cannot contain a non-finite number",
                ));
            }
            number.to_string()
        }
        Value::String(text) => ron_string(text),
        Value::Array(items) => {
            let mut parts = Vec::with_capacity(items.len());
            for item in items {
                parts.push(json_to_ron(item)?);
            }
            format!("[{}]", parts.join(", "))
        }
        Value::Object(map) => format!("({})", ron_object(map)?),
    })
}

fn ron_object(map: &Map<String, Value>) -> Result<String, RpcError> {
    let mut parts = Vec::with_capacity(map.len());
    for (key, value) in map {
        parts.push(format!("{}: {}", ron_key(key), json_to_ron(value)?));
    }
    Ok(parts.join(", "))
}

fn ron_key(key: &str) -> String {
    let mut chars = key.chars();
    let ident = match chars.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {
            chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
        }
        _ => false,
    };
    if ident { key.to_string() } else { ron_string(key) }
}

fn ron_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Whether `line` is a child `accepts` message, including one whose other fields are invalid.
///
/// Invalid `accepts` lines stop the session. Other unknown kinds stay ignored.
#[must_use]
pub fn is_accepts_line(line: &[u8]) -> bool {
    serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|value| value.get("kind").and_then(Value::as_str).map(str::to_string))
        .is_some_and(|kind| kind == "accepts")
}

/// An `accepts` line that is not the documented object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AcceptsError;

impl std::fmt::Display for AcceptsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid accepts line")
    }
}

impl std::error::Error for AcceptsError {}

/// Parses an `accepts` line into kind names.
///
/// The object has exactly `kind` and `kinds`. `kinds` holds 0 to 32 non-empty ASCII names
/// of at most 32 bytes, each alphanumeric or `_`. Any other shape is an error.
///
/// # Errors
///
/// Returns [`AcceptsError`] when the line is not that object.
pub fn parse_accepts(line: &str) -> Result<Vec<String>, AcceptsError> {
    let value: Value = serde_json::from_str(line).map_err(|_| AcceptsError)?;
    let obj = value.as_object().ok_or(AcceptsError)?;
    if obj.len() != 2 {
        return Err(AcceptsError);
    }
    if obj.get("kind").and_then(Value::as_str) != Some("accepts") {
        return Err(AcceptsError);
    }
    let kinds = obj.get("kinds").and_then(Value::as_array).ok_or(AcceptsError)?;
    if kinds.len() > MAX_KINDS {
        return Err(AcceptsError);
    }
    let mut names = Vec::with_capacity(kinds.len());
    for kind in kinds {
        let name = kind.as_str().ok_or(AcceptsError)?;
        if name.is_empty() || name.len() > MAX_KIND_BYTES {
            return Err(AcceptsError);
        }
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(AcceptsError);
        }
        names.push(name.to_string());
    }
    Ok(names)
}

/// Records the kinds `session_id` accepted. Only `playtest_result` and `playtest_offer` change behavior.
pub fn note_accepts(world: &mut World, session_id: u64, kinds: &[String]) {
    let _ = sync_project(world);
    let mut store = world.get_resource_or_insert_with::<Store>(Store::default);
    store.caps.insert(
        session_id,
        Caps {
            result: kinds.iter().any(|kind| kind == KIND_RESULT),
            offer: kinds.iter().any(|kind| kind == KIND_OFFER),
        },
    );
}

/// Marks that `session_id` should be offered a playtest choice, when it accepted `playtest_offer`.
pub fn note_scene_change(world: &mut World, session_id: u64) {
    let Some(mut store) = world.get_resource_mut::<Store>() else {
        return;
    };
    if store.caps.get(&session_id).is_some_and(|caps| caps.offer) {
        store.offers.insert(session_id);
    }
}

/// Notes a hot-reload generation change for every session that accepted `playtest_offer`.
///
/// The first observation records the generation and does not offer. A later change does.
pub fn observe_code(world: &mut World) {
    let generation = world
        .get_resource::<crate::pie::CurrentGame>()
        .map(|game| game.generation);
    let Some(mut store) = world.get_resource_mut::<Store>() else {
        return;
    };
    match (store.seen_generation, generation) {
        (None, Some(generation)) => store.seen_generation = Some(generation),
        (Some(previous), Some(generation)) if previous != generation => {
            store.seen_generation = Some(generation);
            let ids: Vec<u64> = store
                .caps
                .iter()
                .filter(|(_, caps)| caps.offer)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                store.offers.insert(id);
            }
        }
        (Some(_), None) => store.seen_generation = None,
        _ => {}
    }
}

/// Takes queued `playtest_result` and `playtest_choice` lines, as `(session id, JSON)`.
#[must_use]
pub fn take_outbound(world: &mut World) -> Vec<(u64, Value)> {
    world
        .get_resource_mut::<Store>()
        .map(|mut store| std::mem::take(&mut store.outbound))
        .unwrap_or_default()
}

/// How many playtest reasons the Agent panel should count: 1 while a checklist is open or an offer is waiting.
#[must_use]
pub fn attention(world: &World) -> usize {
    usize::from(
        world.get_resource::<Store>().is_some_and(|store| {
            store.checklists.iter().any(|list| !list.closed) || !store.offers.is_empty()
        }),
    )
}

/// Judges open auto items once, while `session` is playing.
///
/// A held condition becomes `passed`. A miss or a broken finding becomes `failed`.
/// Paused play and a missing session leave every item `open`. A later pump does not
/// change an item that has already left `open`.
pub fn pump(edit: &mut World, session: Option<&mut crate::pie::PieSession>) {
    let Some(session) = session else {
        return;
    };
    if session.mode != crate::pie::PlayMode::Playing {
        return;
    }
    let frame = session.frames;
    let pending = {
        let Some(store) = edit.get_resource::<Store>() else {
            return;
        };
        let mut pending = Vec::new();
        for list in &store.checklists {
            if list.closed {
                continue;
            }
            for (index, item) in list.items.iter().enumerate() {
                if item.kind == "auto"
                    && item.status == "open"
                    && let Some(expect) = &item.expect
                {
                    pending.push((list.id.clone(), index, expect.clone()));
                }
            }
        }
        pending
    };
    if pending.is_empty() {
        return;
    }
    let _span = tracing::trace_span!("playtest_checklist_pump", items = pending.len()).entered();
    let play = session.app.world_mut();
    let has_registry = play.contains_resource::<regia_app::prelude::AppTypeRegistry>();
    let mut judged = Vec::with_capacity(pending.len());
    for (id, index, expect) in pending {
        let passed = if has_registry {
            matches!(regia_agent::evaluate_predicate(play, &expect), Ok((true, _)))
        } else {
            false
        };
        judged.push((id, index, passed));
    }
    let root = edit.get_resource::<Store>().and_then(|store| store.root.clone());
    let mut dirty = Vec::new();
    {
        let mut store = edit.resource_mut::<Store>();
        for (id, index, passed) in judged {
            let Some(list) = store.checklists.iter_mut().find(|list| list.id == id) else {
                continue;
            };
            let Some(item) = list.items.get_mut(index) else {
                continue;
            };
            if item.status != "open" {
                continue;
            }
            item.status = if passed {
                "passed".to_string()
            } else {
                "failed".to_string()
            };
            item.frame = Some(frame);
            if !dirty.contains(&list.id) {
                dirty.push(list.id.clone());
            }
        }
    }
    if let Some(root) = root {
        let snapshots: Vec<Checklist> = {
            let store = edit.resource::<Store>();
            store
                .checklists
                .iter()
                .filter(|list| dirty.iter().any(|id| id == &list.id))
                .cloned()
                .collect()
        };
        for list in snapshots {
            let _ = persist_one(&root, &list);
        }
    }
}

struct RowView {
    index: usize,
    text: String,
    kind: String,
    status: String,
    note: String,
}

enum Intent {
    Status(usize, &'static str),
    Attach(usize),
    Close,
    Choice(&'static str),
}

/// Draws the Playtest window when a checklist is open or a choice is waiting.
///
/// The window is non-modal and pinned to the top right so it stays up during Play.
/// It is not a dock tab. Shortcuts are Alt+W, Alt+B, Alt+S, and Alt+Enter, and they
/// are ignored while a note field has focus.
pub fn panel(ctx: &egui::Context, world: &mut World) {
    if sync_project(world).is_err() {
        return;
    }
    let (rows, title, id, offers, note_focused, focus_note) = {
        let Some(store) = world.get_resource::<Store>() else {
            return;
        };
        let open = store.checklists.iter().rev().find(|list| !list.closed);
        if open.is_none() && store.offers.is_empty() {
            return;
        }
        let (rows, title, id) = if let Some(list) = open {
            let rows = list
                .items
                .iter()
                .enumerate()
                .map(|(index, item)| RowView {
                    index,
                    text: item.text.clone(),
                    kind: item.kind.clone(),
                    status: item.status.clone(),
                    note: store
                        .drafts
                        .get(&(list.id.clone(), index))
                        .cloned()
                        .or_else(|| item.note.clone())
                        .unwrap_or_default(),
                })
                .collect::<Vec<_>>();
            (rows, list.title.clone(), list.id.clone())
        } else {
            (Vec::new(), String::new(), String::new())
        };
        (
            rows,
            title,
            id,
            !store.offers.is_empty(),
            store.note_focused,
            store.focus_note,
        )
    };
    let mut intents = Vec::new();
    if !note_focused {
        // The chord is the modifiers on the key event. The latched modifier
        // state stays set until a later ModifiersChanged, so it would treat a
        // plain Enter as Alt+Enter.
        let alt = egui::Modifiers::ALT;
        let index = first_manual(&rows);
        ctx.input_mut(|input| {
            if input.consume_key(alt, egui::Key::W) {
                intents.push(Intent::Status(index, "works"));
            } else if input.consume_key(alt, egui::Key::B) {
                intents.push(Intent::Status(index, "broken"));
            } else if input.consume_key(alt, egui::Key::S) {
                intents.push(Intent::Attach(index));
            } else if input.consume_key(alt, egui::Key::Enter) {
                intents.push(Intent::Close);
            }
        });
    }
    let mut edits = Vec::new();
    let mut focused = false;
    egui::Window::new(tr!("ed-playtest-checklist-title", "Playtest"))
        .id(egui::Id::new("playtest-panel"))
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-12.0, 36.0))
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(true)
        .default_width(340.0)
        .show(ctx, |ui| {
            if offers {
                ui.label(tr!(
                    "ed-playtest-checklist-changed",
                    "The scene or the running code changed."
                ));
                ui.horizontal(|ui| {
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_CHOICE_CHECKLIST)
                        .clicked()
                    {
                        intents.push(Intent::Choice("checklist"));
                    }
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_CHOICE_SELF)
                        .clicked()
                    {
                        intents.push(Intent::Choice("self"));
                    }
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_CHOICE_SKIP)
                        .clicked()
                    {
                        intents.push(Intent::Choice("skip"));
                    }
                });
            }
            if id.is_empty() {
                return;
            }
            ui.label(egui::RichText::new(&title).strong());
            for row in &rows {
                ui.separator();
                ui.label(format!("{} ({})", row.text, row.status));
                if row.kind != "manual" {
                    continue;
                }
                ui.horizontal(|ui| {
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_WORKS).clicked()
                    {
                        intents.push(Intent::Status(row.index, "works"));
                    }
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_BROKEN).clicked()
                    {
                        intents.push(Intent::Status(row.index, "broken"));
                    }
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_ATTACH).clicked()
                    {
                        intents.push(Intent::Attach(row.index));
                    }
                });
                let mut note = row.note.clone();
                let response = ui.add(crate::controls::floor_text_line(ui, &mut note));
                if focus_note == Some(row.index) {
                    response.request_focus();
                }
                if response.has_focus() {
                    focused = true;
                }
                edits.push((row.index, note, response.lost_focus()));
            }
            if crate::agent_parity::action_button(ui, &crate::agent_parity::PLAYTEST_CLOSE).clicked() {
                intents.push(Intent::Close);
            }
        });
    if let Some(mut store) = world.get_resource_mut::<Store>() {
        store.note_focused = focused;
        if focus_note.is_some() {
            store.focus_note = None;
        }
        for (index, note, lost) in &edits {
            store.drafts.insert((id.clone(), *index), note.clone());
            if *lost {
                // Commit below, after the store borrow ends.
            }
        }
    }
    for (index, note, lost) in edits {
        if lost && !id.is_empty() {
            let _ = commit_note(world, &id, index, &note);
        }
    }
    for intent in intents {
        match intent {
            Intent::Status(index, status) => {
                if id.is_empty() {
                    continue;
                }
                let note = world
                    .get_resource::<Store>()
                    .and_then(|store| store.drafts.get(&(id.clone(), index)).cloned())
                    .unwrap_or_default();
                let mut params = json!({"action": "answer", "id": id, "index": index, "status": status});
                if !note.is_empty() {
                    params["note"] = json!(note);
                }
                let _ = playtest(world, &params);
            }
            Intent::Attach(index) => {
                if id.is_empty() {
                    continue;
                }
                let _ = playtest(
                    world,
                    &json!({"action": "answer", "id": id, "index": index, "screenshot": true}),
                );
            }
            Intent::Close => {
                if !id.is_empty() {
                    let _ = playtest(world, &json!({"action": "close", "id": id}));
                }
            }
            Intent::Choice(choice) => send_choice(world, choice),
        }
    }
}

fn first_manual(rows: &[RowView]) -> usize {
    rows.iter()
        .find(|row| row.kind == "manual")
        .map(|row| row.index)
        .unwrap_or(0)
}

fn commit_note(world: &mut World, id: &str, index: usize, note: &str) -> Result<Value, RpcError> {
    let status = {
        let store = world.resource::<Store>();
        let list = store
            .checklists
            .iter()
            .find(|list| list.id == id)
            .ok_or_else(|| fail("playtest_not_found", "No playtest checklist has that id"))?;
        let item = list
            .items
            .get(index)
            .ok_or_else(|| fail("playtest_bad_items", "`index` is outside the checklist"))?;
        if item.kind != "manual" {
            return Ok(Value::Null);
        }
        if item.note.as_deref().unwrap_or("") == note {
            return Ok(Value::Null);
        }
        if item.status != "works" && item.status != "broken" {
            return Ok(Value::Null);
        }
        item.status.clone()
    };
    playtest(
        world,
        &json!({"action": "answer", "id": id, "index": index, "status": status, "note": note}),
    )
}

fn send_choice(world: &mut World, choice: &str) {
    let Some(mut store) = world.get_resource_mut::<Store>() else {
        return;
    };
    let line = json!({"kind": "playtest_choice", "choice": choice});
    let targets: Vec<u64> = store.offers.iter().copied().collect();
    for session in targets {
        if store.caps.get(&session).is_some_and(|caps| caps.offer) {
            store.outbound.push((session, line.clone()));
        }
    }
    store.offers.clear();
}

/// Asks the next panel draw to focus the note field of manual item `index`.
pub fn focus_note(world: &mut World, index: usize) {
    if let Some(mut store) = world.get_resource_mut::<Store>() {
        store.focus_note = Some(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::protocol::RpcError;
    use regia_agent::schema::Permission;
    use regia_agent::scope::{AgentCaller, ToolScope};
    use std::sync::Arc;

    fn project() -> (World, regia_test_utils::TempDir) {
        let dir = regia_test_utils::TempDir::new("playtest_checklist");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.to_path_buf()),
        });
        (world, dir)
    }

    fn regia_code(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    fn beacon_expect() -> Value {
        json!({
            "entity": {"name": "Beacon"},
            "component": "Transform",
            "path": "translation.x",
            "op": "eq",
            "value": 0.0
        })
    }

    fn sample_items() -> Value {
        json!([
            {"text": "The label is readable", "kind": "manual"},
            {"text": "The beacon is in the scene", "kind": "auto", "expect": beacon_expect()}
        ])
    }

    fn propose_sample(world: &mut World) -> Value {
        playtest(
            world,
            &json!({"action": "propose", "title": "Door", "items": sample_items()}),
        )
        .expect("propose")
    }

    #[test]
    fn editor_playtest_is_the_registered_method() {
        assert_eq!(methods()[0].0.name, "editor.playtest");
        assert_eq!(methods()[0].0.permission, Permission::Read);
        assert!(methods()[0].0.mutating);
    }

    #[test]
    fn checklist_round_trip_writes_json_and_returns_state() {
        let (mut world, dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        assert_eq!(proposed["closed"], false);
        assert_eq!(proposed["items"][0]["status"], "open");
        assert_eq!(proposed["items"][1]["kind"], "auto");
        assert!(proposed["items"][1].get("expect").is_none());
        let path = dir.join(".regia").join("playtest").join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path).expect("json");
        let disk: Value = serde_json::from_str(&text).expect("json value");
        assert_eq!(disk["format_version"], 1);
        assert_eq!(disk["items"][1]["expect"]["component"], "Transform");
        let answered = playtest(
            &mut world,
            &json!({
                "action": "answer",
                "id": id,
                "index": 0,
                "status": "broken",
                "note": "The label is too small"
            }),
        )
        .expect("answer");
        assert_eq!(answered["items"][0]["status"], "broken");
        assert_eq!(answered["items"][0]["note"], "The label is too small");
        let again = playtest(&mut world, &json!({"action": "state"})).expect("state");
        assert_eq!(again["id"], id);
        assert_eq!(again["items"][0]["status"], "broken");
    }

    #[test]
    fn auto_item_passes_during_play_without_injected_input_and_stays_open_before() {
        let (mut world, _dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        pump(&mut world, None);
        let still = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
        assert_eq!(still["items"][1]["status"], "open");
        let mut session = playing_session(true);
        pump(&mut world, Some(&mut session));
        let failed = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
        assert_eq!(failed["items"][1]["status"], "failed");
        let (mut world, _dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        let mut session = playing_session(true);
        session.app.world_mut().spawn((
            regia_scene::prelude::Name::new("Beacon"),
            regia_scene::Transform {
                translation: [0.0, 1.0, 0.0].into(),
                rotation: regia_core::math::Quat::IDENTITY,
                scale: regia_core::math::Vec3::ONE,
            },
        ));
        pump(&mut world, Some(&mut session));
        let passed = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
        assert_eq!(passed["items"][1]["status"], "passed");
        assert_eq!(passed["items"][0]["status"], "open");
        pump(&mut world, Some(&mut session));
        let held = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
        assert_eq!(held["items"][1]["status"], "passed");
    }

    fn playing_session(register: bool) -> crate::pie::PieSession {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_app::MinimalPlugins);
        if register {
            app.register_type::<regia_scene::Transform>();
        }
        crate::pie::PieSession {
            app,
            mode: crate::pie::PlayMode::Playing,
            frames: 3,
            started: std::time::Instant::now(),
            start_elapsed_ms: 0,
            entities: 0,
            game: None,
            panic: None,
            panic_backtrace: None,
            options: crate::pie::PlayOptions::default(),
        }
    }

    #[test]
    fn agent_script_proposes_one_auto_item_and_reads_state_until_passed() {
        let (mut world, _dir) = project();
        let expect = beacon_expect();
        let proposed = playtest(
            &mut world,
            &json!({
                "action": "propose",
                "title": "Beacon",
                "items": [{"text": "Beacon stands at the origin", "kind": "auto", "expect": expect}]
            }),
        )
        .expect("propose");
        assert_eq!(proposed["items"][0]["status"], "open");
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        let mut session = playing_session(true);
        session.app.world_mut().spawn((
            regia_scene::prelude::Name::new("Beacon"),
            regia_scene::Transform {
                translation: [0.0, 0.0, 0.0].into(),
                rotation: regia_core::math::Quat::IDENTITY,
                scale: regia_core::math::Vec3::ONE,
            },
        ));
        let mut status = "open".to_string();
        for _ in 0..4 {
            pump(&mut world, Some(&mut session));
            let state = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
            status = state["items"][0]["status"]
                .as_str()
                .expect("item status")
                .to_string();
            if status == "passed" {
                break;
            }
        }
        assert_eq!(status, "passed");
        assert!(
            world
                .get_resource::<crate::pie::PieRequests>()
                .is_none_or(|requests| requests.queue.is_empty())
        );
    }

    #[test]
    fn close_sends_playtest_result_only_to_a_child_that_accepted_it() {
        let (mut world, _dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        note_accepts(&mut world, 4, &["playtest_offer".to_string()]);
        note_accepts(
            &mut world,
            9,
            &["playtest_result".to_string(), "playtest_offer".to_string()],
        );
        playtest(
            &mut world,
            &json!({"action": "answer", "id": id, "index": 0, "status": "works", "note": "Readable"}),
        )
        .expect("answer");
        let closed = playtest(&mut world, &json!({"action": "close", "id": id})).expect("close");
        assert_eq!(closed["closed"], true);
        let lines = take_outbound(&mut world);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, 9);
        assert_eq!(lines[0].1["kind"], "playtest_result");
        assert_eq!(lines[0].1["id"], id);
        assert_eq!(lines[0].1["items"][0]["status"], "works");
        let again = playtest(&mut world, &json!({"action": "close", "id": id}));
        assert_eq!(regia_code(&again.expect_err("closed")), "playtest_closed");
    }

    #[test]
    fn hosted_answer_refuses_session_owner_only_even_when_play_is_in_scope() {
        let (mut world, _dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id");
        let narrowed = regia_agent::AgentConfig {
            permissions: ["read", "edit_scene", "assets"]
                .into_iter()
                .map(str::to_string)
                .collect(),
            ..Default::default()
        };
        world.insert_resource(regia_agent::AgentPermissions {
            config: narrowed,
            source: None,
        });
        world.insert_resource(AgentCaller(Arc::new(ToolScope::new(
            "child",
            [
                Permission::Read,
                Permission::EditScene,
                Permission::Assets,
                Permission::Play,
            ],
            vec!["*".to_string()],
        ))));
        let err = playtest(
            &mut world,
            &json!({"action": "answer", "id": id, "index": 0, "status": "broken", "note": "no"}),
        )
        .expect_err("hosted answer");
        assert_eq!(err.code, PERMISSION_DENIED);
        assert_eq!(regia_code(&err), "session_owner_only");
        world.remove_resource::<AgentCaller>();
        let hosted_propose = playtest(
            &mut world,
            &json!({"action": "propose", "title": "Again", "items": sample_items()}),
        );
        assert!(hosted_propose.is_err());
        world.insert_resource(AgentCaller(Arc::new(ToolScope::new(
            "child",
            [
                Permission::Read,
                Permission::EditScene,
                Permission::Assets,
                Permission::Play,
            ],
            vec!["*".to_string()],
        ))));
        let proposed = playtest(
            &mut world,
            &json!({"action": "propose", "title": "Scoped", "items": sample_items()}),
        )
        .expect("scope play allows propose despite the narrowed profile");
        assert_eq!(proposed["title"], "Scoped");
    }

    #[test]
    fn saved_auto_item_passes_through_the_functest_runner() {
        let (mut world, dir) = project();
        let proposed = playtest(
            &mut world,
            &json!({
                "action": "propose",
                "title": "Beacon stands",
                "items": [
                    {"text": "Look at the beacon", "kind": "manual"},
                    {"text": "Beacon x is zero", "kind": "auto", "expect": beacon_expect()}
                ]
            }),
        )
        .expect("propose");
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        let saved = playtest(&mut world, &json!({"action": "save_as_test", "id": id})).expect("save");
        assert_eq!(saved["path"], format!("tests/functional/{id}.functest.ron"));
        let ron_path = dir
            .join("tests")
            .join("functional")
            .join(format!("{id}.functest.ron"));
        let text = std::fs::read_to_string(&ron_path).expect("ron");
        let script = regia_framework::functional::script::FuncTestScript::parse(&text).expect("parse");
        assert_eq!(script.format_version, 1);
        assert_eq!(script.steps.len(), 1);
        assert_eq!(script.steps[0].expect.len(), 1);
        assert!(script.steps[0].actions.is_empty());
        let mut app = regia_app::App::new();
        app.add_plugins((
            regia_app::MinimalPlugins,
            regia_framework::functional::FunctionalTestPlugin,
        ));
        app.register_type::<regia_scene::Transform>();
        app.world_mut()
            .resource_mut::<regia_framework::functional::Runner>()
            .set_hooks(regia_agent::functional_test_hooks());
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("Saved checklist"),
            regia_framework::functional::FunctionalTest {
                description: "saved playtest".to_string(),
                frame_limit: 8,
                body: regia_framework::functional::TestBodyRef::Script(format!(
                    "tests/functional/{id}.functest.ron"
                )),
                ..Default::default()
            },
        ));
        app.world_mut().spawn((
            regia_scene::prelude::Name::new("Beacon"),
            regia_scene::Transform {
                translation: [0.0, 0.0, 0.0].into(),
                rotation: regia_core::math::Quat::IDENTITY,
                scale: regia_core::math::Vec3::ONE,
            },
        ));
        app.world_mut()
            .resource_mut::<regia_framework::functional::Runner>()
            .start(
                regia_framework::functional::Selection::default(),
                regia_framework::functional::RunOptions {
                    project_root: Some(dir.to_path_buf()),
                    ..Default::default()
                },
            );
        let mut report = None;
        for _ in 0..32 {
            app.update();
            if app
                .world()
                .resource::<regia_framework::functional::Runner>()
                .is_done()
            {
                report = Some(
                    app.world()
                        .resource::<regia_framework::functional::Runner>()
                        .report()
                        .clone(),
                );
                break;
            }
        }
        let report = report.expect("runner finished");
        assert_eq!(
            report.tests.len(),
            1,
            "{:?}",
            report.tests.first().map(|t| &t.message)
        );
        assert_eq!(
            report.tests[0].verdict,
            regia_framework::functional::Verdict::Passed,
            "{}",
            report.tests[0].message
        );
    }

    #[test]
    fn error_codes_are_stable() {
        let (mut world, _dir) = project();
        let err = playtest(&mut world, &json!({"action": "nope"})).expect_err("action");
        assert_eq!(regia_code(&err), "playtest_bad_action");
        let err = playtest(
            &mut world,
            &json!({"action": "propose", "title": "", "items": []}),
        )
        .expect_err("items");
        assert_eq!(regia_code(&err), "playtest_bad_items");
        let err = playtest(&mut world, &json!({"action": "state", "id": "pt-9"})).expect_err("missing");
        assert_eq!(regia_code(&err), "playtest_not_found");
        let proposed = playtest(
            &mut world,
            &json!({
                "action": "propose",
                "title": "Manual only",
                "items": [{"text": "Look", "kind": "manual"}]
            }),
        )
        .expect("propose");
        let id = proposed["id"].as_str().expect("checklist id");
        let err = playtest(&mut world, &json!({"action": "save_as_test", "id": id})).expect_err("auto");
        assert_eq!(regia_code(&err), "playtest_no_auto_items");
        let err = playtest(
            &mut world,
            &json!({"action": "answer", "id": id, "index": 0, "status": "works", "screenshot": true}),
        )
        .expect_err("frame");
        assert_eq!(regia_code(&err), "playtest_no_frame");
        playtest(&mut world, &json!({"action": "close", "id": id})).expect("close");
        let err = playtest(
            &mut world,
            &json!({"action": "answer", "id": id, "index": 0, "status": "works"}),
        )
        .expect_err("closed");
        assert_eq!(regia_code(&err), "playtest_closed");
        let mut bare = World::new();
        let err = playtest(
            &mut bare,
            &json!({"action": "propose", "title": "Door", "items": sample_items()}),
        )
        .expect_err("project");
        assert_eq!(regia_code(&err), "playtest_no_project");
    }

    #[test]
    fn prune_keeps_the_newest_32() {
        let (mut world, dir) = project();
        let mut last = String::new();
        for n in 1..=33 {
            let proposed = playtest(
                &mut world,
                &json!({
                    "action": "propose",
                    "title": format!("List {n}"),
                    "items": [{"text": "Look", "kind": "manual"}]
                }),
            )
            .expect("propose");
            last = proposed["id"].as_str().expect("checklist id").to_string();
        }
        assert_eq!(last, "pt-33");
        let store_len = world.resource::<Store>().checklists.len();
        assert_eq!(store_len, 32);
        assert!(
            world
                .resource::<Store>()
                .checklists
                .iter()
                .all(|list| list.id != "pt-1")
        );
        assert!(!dir.join(".regia").join("playtest").join("pt-1.json").exists());
        assert!(dir.join(".regia").join("playtest").join("pt-33.json").exists());
    }

    #[test]
    fn choice_is_queued_and_does_not_start_play() {
        let (mut world, _dir) = project();
        note_accepts(&mut world, 3, &["playtest_offer".to_string()]);
        note_scene_change(&mut world, 3);
        note_scene_change(&mut world, 8);
        assert_eq!(attention(&world), 1);
        send_choice(&mut world, "skip");
        let lines = take_outbound(&mut world);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].1["kind"], "playtest_choice");
        assert_eq!(lines[0].1["choice"], "skip");
        assert_eq!(attention(&world), 0);
        assert!(
            world
                .get_resource::<crate::pie::PieRequests>()
                .is_none_or(|requests| requests.queue.is_empty())
        );
    }

    #[test]
    fn accepts_line_rules() {
        assert!(is_accepts_line(
            br#"{"kind":"accepts","kinds":["playtest_result"]}"#
        ));
        assert!(!is_accepts_line(br#"{"kind":"message","text":"hi"}"#));
        assert!(parse_accepts(r#"{"kind":"accepts","kinds":[]}"#).is_ok());
        assert!(parse_accepts(r#"{"kind":"accepts","kinds":["playtest_result","playtest_offer"]}"#).is_ok());
        assert!(parse_accepts(r#"{"kind":"accepts","kinds":["playtest_result"],"extra":1}"#).is_err());
        assert!(parse_accepts(r#"{"kind":"accepts","kinds":["has-dash"]}"#).is_err());
        assert!(parse_accepts(r#"{"kind":"accepts","kinds":[""]}"#).is_err());
        let many = (0..33).map(|n| format!("k{n}")).collect::<Vec<_>>();
        let line = json!({"kind": "accepts", "kinds": many}).to_string();
        assert!(parse_accepts(&line).is_err());
    }

    extern "Rust" fn no_app(_: &mut regia_app::prelude::App) {}
    extern "Rust" fn no_world(_: &mut regia_app::prelude::World) {}

    #[test]
    fn observe_code_offers_only_after_the_generation_changes() {
        let (mut world, _dir) = project();
        note_accepts(&mut world, 2, &["playtest_offer".to_string()]);
        world.insert_resource(crate::pie::CurrentGame {
            exports: regia_framework::GameExports {
                register: no_app,
                on_unload: no_world,
                on_load: no_world,
            },
            generation: 1,
            package: "game".to_string(),
        });
        observe_code(&mut world);
        assert!(world.resource::<Store>().offers.is_empty());
        world.resource_mut::<crate::pie::CurrentGame>().generation = 2;
        observe_code(&mut world);
        assert!(world.resource::<Store>().offers.contains(&2));
    }

    #[test]
    fn keyboard_and_two_pass_panel_keep_works_at_both_scales() {
        use crate::canvas_keys::test_input::key;
        for scale in [1.0_f32, 1.75] {
            let (mut world, _dir) = project();
            let proposed = propose_sample(&mut world);
            let id = proposed["id"].as_str().expect("checklist id").to_string();
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let size = [960.0, 640.0];
            let first = paint(&ctx, &mut world, size, vec![]);
            let second = paint(&ctx, &mut world, size, vec![]);
            let first_labels = labels(&first);
            let second_labels = labels(&second);
            assert!(
                first_labels.contains("Works") && second_labels.contains("Works"),
                "scale {scale}: {second_labels}"
            );
            assert!(second_labels.contains("Broken"));
            assert!(second_labels.contains("Attach screenshot"));
            assert!(second_labels.contains("Close"));
            paint(
                &ctx,
                &mut world,
                size,
                vec![key(
                    egui::Key::B,
                    egui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                )],
            );
            let state = playtest(&mut world, &json!({"action": "state", "id": id})).expect("state");
            assert_eq!(state["items"][0]["status"], "broken", "scale {scale}");
            focus_note(&mut world, 0);
            paint(&ctx, &mut world, size, vec![]);
            paint(
                &ctx,
                &mut world,
                size,
                vec![crate::canvas_keys::test_input::text("too small")],
            );
            paint(
                &ctx,
                &mut world,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::default())],
            );
            paint(&ctx, &mut world, size, vec![]);
            let state = playtest(&mut world, &json!({"action": "state", "id": id})).expect("note");
            assert_eq!(state["items"][0]["note"], "too small", "scale {scale}");
            world.insert_resource(PlaytestFramePng {
                bytes: b"\x89PNG\r\n\x1a\nframe".to_vec(),
                frame: 4,
            });
            paint(
                &ctx,
                &mut world,
                size,
                vec![key(
                    egui::Key::S,
                    egui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                )],
            );
            let state = playtest(&mut world, &json!({"action": "state", "id": id})).expect("shot");
            assert_eq!(state["items"][0]["frame"], 4, "scale {scale}");
            paint(
                &ctx,
                &mut world,
                size,
                vec![key(
                    egui::Key::Enter,
                    egui::Modifiers {
                        alt: true,
                        ..Default::default()
                    },
                )],
            );
            let state = playtest(&mut world, &json!({"action": "state", "id": id})).expect("closed");
            assert_eq!(state["closed"], true, "scale {scale}");
        }
    }

    /// One panel frame. The world borrow ends when the frame returns, so the test can
    /// read state between frames.
    fn paint(
        ctx: &egui::Context,
        world: &mut World,
        size: [f32; 2],
        events: Vec<egui::Event>,
    ) -> egui::accesskit::TreeUpdate {
        crate::canvas_keys::test_input::frame(ctx, size, events, &mut |ui: &mut egui::Ui| {
            panel(ui.ctx(), world);
        })
    }

    fn labels(update: &egui::accesskit::TreeUpdate) -> String {
        update
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// An answer that is refused writes no picture: not a new one, and not over the one an earlier
    /// answer kept.
    #[test]
    fn a_refused_answer_leaves_the_screenshots_alone() {
        let (mut world, dir) = project();
        let proposed = propose_sample(&mut world);
        let id = proposed["id"].as_str().expect("checklist id").to_string();
        let folder = dir.join(".regia").join("playtest");
        let pictures = || {
            let mut found: Vec<(String, Vec<u8>)> = std::fs::read_dir(&folder)
                .expect("folder")
                .map(|entry| entry.expect("entry").path())
                .filter(|path| path.extension().is_some_and(|e| e == "png"))
                .map(|path| {
                    let name = path.file_name().expect("name").to_string_lossy().into_owned();
                    (name, std::fs::read(&path).expect("png"))
                })
                .collect();
            found.sort();
            found
        };
        let answer = |world: &mut World, bytes: &[u8], id: &str, index: u32| {
            world.insert_resource(PlaytestFramePng {
                bytes: bytes.to_vec(),
                frame: 7,
            });
            playtest(
                world,
                &json!({"action": "answer", "id": id, "index": index, "status": "works", "screenshot": true}),
            )
        };
        answer(&mut world, b"none", "no-such-list", 0).expect_err("unknown checklist");
        answer(&mut world, b"none", &id, 9).expect_err("no such item");
        answer(&mut world, b"none", &id, 1).expect_err("an auto item");
        assert_eq!(pictures(), []);

        let answered = answer(&mut world, b"first", &id, 0).expect("answer");
        let kept = vec![(format!("{id}-0.png"), b"first".to_vec())];
        assert_eq!(pictures(), kept);
        assert_eq!(
            answered["items"][0]["screenshot"],
            format!(".regia/playtest/{id}-0.png")
        );
        playtest(&mut world, &json!({"action": "close", "id": id})).expect("close");
        answer(&mut world, b"second", &id, 0).expect_err("closed");
        assert_eq!(pictures(), kept, "the picture of the answer is kept");
    }
}
