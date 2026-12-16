// SPDX-License-Identifier: MPL-2.0
//! Outliner folder persistence, creation-order sort across reload, folder keyboard menus
//! (OUT-07, KI-ED-023) and pinned Outliner rows (OUT-10, ADR-14151).

use egui::{Event, Key, Modifiers, Pos2, Rect, vec2};
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_editor::agent_ext::EditorProject;
use regia_editor::command::UndoStack;
use regia_editor::level_io::{OpenLevel, new_level, open_level_file, save_level_file};
use regia_editor::outliner::{OutlinerRows, outliner_panel};
use regia_editor::outliner_columns::VIEW_STATE_FILE;
use regia_editor::selection::{SelectMode, Selection};
use regia_scene::prelude::{
    EntityGuid, Level, LevelId, LevelLibrary, LevelMember, LoadMode, Name, Transform,
};
use serde_json::{Value, json};

const SHIFT: Modifiers = Modifiers {
    alt: false,
    ctrl: false,
    shift: true,
    mac_cmd: false,
    command: false,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>();
    app
}

fn spawn_in_level(world: &mut World, level: LevelId, name: &str, guid: Guid) -> Entity {
    world
        .spawn((
            Name::new(name.to_string()),
            Transform::default(),
            EntityGuid(guid),
            LevelMember::from_level(level),
        ))
        .id()
}

fn try_call(
    world: &mut World,
    method: &str,
    params: Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let (_, handler) = regia_editor::agent_ext::all_methods()
        .into_iter()
        .find(|(schema, _)| schema.name == method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    regia_editor::visibility::mark_internal_entities(world);
    handler(world, &params)
}

fn ok(world: &mut World, method: &str, params: Value) -> Value {
    try_call(world, method, params).unwrap_or_else(|err| panic!("{method} failed: {err:?}"))
}

fn err_code(world: &mut World, method: &str, params: Value) -> String {
    let err = try_call(world, method, params).expect_err("expected refusal");
    err.data
        .as_ref()
        .and_then(|d| {
            d.get("reason")
                .or_else(|| d.get("outliner_error"))
                .or_else(|| d.get("folder_error"))
                .or_else(|| d.get("code"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string()
}

struct Harness {
    ctx: egui::Context,
    time: f64,
}

impl Harness {
    fn new() -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        Self { ctx, time: 0.0 }
    }

    fn frame_with(
        &mut self,
        world: &mut World,
        events: Vec<Event>,
        modifiers: Modifiers,
    ) -> egui::accesskit::TreeUpdate {
        regia_editor::visibility::mark_internal_entities(world);
        self.time += 0.05;
        let mut all = vec![Event::ModifiersChanged(modifiers)];
        all.extend(events);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(720.0, 540.0))),
            events: all,
            time: Some(self.time),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| outliner_panel(ui, world));
        });
        output.textures_delta.clear();
        output.platform_output.accesskit_update.expect("accesskit is on")
    }

    fn settle(&mut self, world: &mut World) -> egui::accesskit::TreeUpdate {
        self.frame_with(world, vec![], Modifiers::NONE);
        self.frame_with(world, vec![], Modifiers::NONE)
    }

    fn key(
        &mut self,
        world: &mut World,
        at: Pos2,
        key: Key,
        modifiers: Modifiers,
    ) -> egui::accesskit::TreeUpdate {
        self.frame_with(world, vec![Event::PointerMoved(at)], modifiers);
        self.frame_with(
            world,
            vec![
                Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                },
                Event::Key {
                    key,
                    physical_key: None,
                    pressed: false,
                    repeat: false,
                    modifiers,
                },
            ],
            modifiers,
        );
        self.frame_with(world, vec![], Modifiers::NONE)
    }
}

fn focused_name(update: &egui::accesskit::TreeUpdate) -> String {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_string))
        .unwrap_or_default()
}

fn a11y_labels(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .filter_map(|(_, node)| node.label().or_else(|| node.value()).map(str::to_string))
        .collect()
}

fn setup_empty_level(world: &mut World) -> OpenLevel {
    let id = LevelId(Guid::new_random());
    let level = Level {
        id,
        settings: Default::default(),
        scene: Default::default(),
    };
    world.get_resource_or_insert_with(LevelLibrary::new).insert(level);
    regia_scene::level::open_level(world, id, LoadMode::Replace).expect("open empty level");
    OpenLevel { id, path: None }
}

fn entity_by_name(world: &World, target: &str) -> Entity {
    world
        .iter_entities()
        .map(|e| e.id())
        .find(|e| world.get::<Name>(*e).is_some_and(|n| n.as_str() == target))
        .unwrap_or_else(|| panic!("no entity named {target:?}"))
}

fn row_labels(reply: &Value) -> Vec<String> {
    reply["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .filter_map(|row| row.get("entity").and_then(|_| row["label"].as_str()))
        .map(str::to_string)
        .collect()
}

fn folder_paths(reply: &Value) -> Vec<String> {
    reply["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .filter_map(|row| row.get("folder").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// OUT-07: empty folders survive save and reload directly in the Outliner panel and
/// `editor.outliner_rows` (without needing a folder edit first), do not leak across level
/// switches, and creation-order sort survives save and reload in both Creation and Hierarchy sort.
#[test]
fn out07_reloaded_empty_folders_appear_in_outliner_and_clear_on_level_switch() {
    let dir = regia_test_utils::unique_temp_dir("out07-folders-creation");
    let level_a = dir.join("level_a.level.ron");
    let level_b = dir.join("level_b.level.ron");

    let mut first = app();
    let open = setup_empty_level(first.world_mut());
    // Spawn "Zebra" first, then "Alpha" so creation order differs from alphabetical order.
    let g_zebra = Guid::from_u128(0x0700_0000_0000_0001);
    let g_alpha = Guid::from_u128(0x0700_0000_0000_0002);
    let _zebra = spawn_in_level(first.world_mut(), open.id, "Zebra", g_zebra);
    let _alpha = spawn_in_level(first.world_mut(), open.id, "Alpha", g_alpha);
    ok(
        first.world_mut(),
        "editor.folder_create",
        json!({ "path": "Empty/Inner" }),
    );
    save_level_file(first.world_mut(), &open, &level_a).expect("save level A");

    // Save a second level B with no folders at all.
    let mut second = app();
    let open_b = setup_empty_level(second.world_mut());
    spawn_in_level(
        second.world_mut(),
        open_b.id,
        "Lonely",
        Guid::from_u128(0x0700_0000_0000_0099),
    );
    save_level_file(second.world_mut(), &open_b, &level_b).expect("save level B");

    // Reopen level A in a brand-new App and check the Outliner immediately (no folder edits).
    let mut reopened = app();
    open_level_file(reopened.world_mut(), &level_a).expect("reopen level A");

    let rows = ok(reopened.world_mut(), "editor.outliner_rows", json!({}));
    let folders = folder_paths(&rows);
    assert!(
        folders.contains(&"Empty".to_string()) && folders.contains(&"Empty/Inner".to_string()),
        "reloaded empty folders must appear in editor.outliner_rows immediately: {rows}"
    );

    // Draw the real panel and verify the empty folders are drawn as folder rows.
    let mut ui = Harness::new();
    ui.settle(reopened.world_mut());
    let drawn_folders: Vec<String> = reopened
        .world()
        .resource::<OutlinerRows>()
        .folders
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    assert!(
        drawn_folders.contains(&"Empty".to_string()) && drawn_folders.contains(&"Empty/Inner".to_string()),
        "reloaded empty folders must draw in outliner_panel: {drawn_folders:?}"
    );

    // Creation-order sort keeps Zebra before Alpha after reload, even when loaded fresh.
    ok(
        reopened.world_mut(),
        "editor.outliner_columns",
        json!({ "sort": "creation" }),
    );
    let rows = ok(reopened.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows),
        vec!["Zebra", "Alpha"],
        "creation-order sort must survive save and reload"
    );

    // Hierarchy sort's top-level order follows saved creation order too.
    ok(
        reopened.world_mut(),
        "editor.outliner_columns",
        json!({ "sort": "hierarchy" }),
    );
    let rows = ok(reopened.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows),
        vec!["Zebra", "Alpha"],
        "hierarchy sort top-level order must honor saved CreationOrdinal"
    );

    // Opening level B (Replace) must drop level A's empty folders so they cannot leak into level B.
    open_level_file(reopened.world_mut(), &level_b).expect("open level B");
    let rows = ok(reopened.world_mut(), "editor.outliner_rows", json!({}));
    assert!(
        folder_paths(&rows).is_empty(),
        "level A's empty folders must not leak into level B: {rows}"
    );

    // Creating a new empty folder, then calling new_level, must clear it too.
    ok(
        reopened.world_mut(),
        "editor.folder_create",
        json!({ "path": "Transient" }),
    );
    let _ = new_level(reopened.world_mut());
    assert!(
        regia_editor::outliner_folders::all_folders(reopened.world()).is_empty(),
        "new_level must clear session empty folders"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// OUT-07: a folder row answers Shift+F10 from the keyboard on both its arrow toggle button and
/// its label button — even while an entity is selected — opening the folder menu (not the
/// selected entity's menu).
#[test]
fn out07_folder_row_menu_opens_from_keyboard_toggle_or_label() {
    let mut app = app();
    let world = app.world_mut();
    let open = setup_empty_level(world);
    let alpha = spawn_in_level(world, open.id, "Alpha", Guid::from_u128(0x0700_0001_0000_0001));
    ok(world, "editor.folder_create", json!({ "path": "Props" }));
    world
        .get_resource_or_insert_with(Selection::default)
        .select(alpha, SelectMode::Replace);

    let mut ui = Harness::new();
    ui.settle(world);
    let at = Pos2::new(40.0, 40.0);

    // Tab until the folder's arrow toggle button ("Collapse folder") has keyboard focus.
    let mut reached_toggle = false;
    for _ in 0..32 {
        let tree = ui.key(world, at, Key::Tab, Modifiers::NONE);
        if focused_name(&tree) == "Collapse folder" {
            reached_toggle = true;
            break;
        }
    }
    assert!(reached_toggle, "Tab must reach the folder toggle button");

    let tree = ui.key(world, at, Key::F10, SHIFT);
    let labels = a11y_labels(&tree);
    assert!(
        labels.iter().any(|l| l == "Rename folder"),
        "Shift+F10 on the folder row's toggle button must open the folder menu, got: {labels:?}"
    );

    // Close the popup with Escape, then Tab to the folder label button and press Shift+F10.
    ui.key(world, at, Key::Escape, Modifiers::NONE);
    let mut reached_label = false;
    for _ in 0..32 {
        let tree = ui.key(world, at, Key::Tab, Modifiers::NONE);
        if focused_name(&tree).contains("Props") {
            reached_label = true;
            break;
        }
    }
    assert!(reached_label, "Tab must reach the folder label button");

    let tree = ui.key(world, at, Key::F10, SHIFT);
    let labels = a11y_labels(&tree);
    assert!(
        labels.iter().any(|l| l == "Rename folder")
            && labels.iter().any(|l| l == "New folder inside")
            && labels.iter().any(|l| l == "Delete folder (keeps its entities)"),
        "Shift+F10 on the folder label button must open the folder menu, got: {labels:?}"
    );
}

/// OUT-10: pinned Outliner rows stay at the top of the tree under every sort and search filter,
/// stay off the undo stack, live in per-user `.regia/outliner_view.ron`, and survive reload.
#[test]
fn out10_pinned_rows_stay_at_top_across_sort_filter_and_reload() {
    let dir = regia_test_utils::unique_temp_dir("out10-pins-persist");
    let level_path = dir.join("scene.level.ron");

    let g_alpha = Guid::from_u128(0x1000_0000_0000_0001);
    let g_bravo = Guid::from_u128(0x1000_0000_0000_0002);
    let g_charlie = Guid::from_u128(0x1000_0000_0000_0003);
    let g_zebra = Guid::from_u128(0x1000_0000_0000_0004);

    let mut first = app();
    first.world_mut().insert_resource(EditorProject {
        root: Some(dir.clone()),
    });
    let open = setup_empty_level(first.world_mut());
    let alpha = spawn_in_level(first.world_mut(), open.id, "Alpha", g_alpha);
    let bravo = spawn_in_level(first.world_mut(), open.id, "Bravo", g_bravo);
    first.world_mut().entity_mut(bravo).insert(ChildOf(alpha));
    let charlie = spawn_in_level(first.world_mut(), open.id, "Charlie", g_charlie);
    let zebra = spawn_in_level(first.world_mut(), open.id, "Zebra", g_zebra);
    ok(
        first.world_mut(),
        "editor.folder_move",
        json!({ "entities": [charlie.to_bits()], "path": "Props" }),
    );
    save_level_file(first.world_mut(), &open, &level_path).expect("save level");

    // Reset undo stack so we can assert pinning never pushes to undo.
    first.world_mut().insert_resource(UndoStack::new());

    // Pin Zebra first, then Bravo (a child of Alpha).
    let reply = ok(
        first.world_mut(),
        "editor.outliner_pin",
        json!({ "entities": [zebra.to_bits(), bravo.to_bits()], "pinned": true }),
    );
    assert_eq!(
        reply["pinned"],
        json!([g_zebra.to_string(), g_bravo.to_string()]),
        "{reply}"
    );
    assert_eq!(
        first.world().resource::<UndoStack>().undo_depth(),
        0,
        "pinning is view state and must never touch the undo stack"
    );
    assert!(
        dir.join(VIEW_STATE_FILE).exists(),
        "pins must write to per-user .regia/outliner_view.ron"
    );

    // Name sort: pinned rows Zebra, Bravo appear at the very top (in pin order), no duplicates.
    ok(
        first.world_mut(),
        "editor.outliner_columns",
        json!({ "sort": "name" }),
    );
    let rows = ok(first.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows),
        vec!["Zebra", "Bravo", "Charlie", "Alpha"],
        "Name sort: pinned rows at top, then folder Props/Charlie, then Alpha (no duplicate Bravo): {rows}"
    );
    assert_eq!(rows["rows"][0]["pinned"], json!(true));
    assert_eq!(rows["rows"][1]["pinned"], json!(true));

    // Creation sort: pinned rows STILL at top.
    ok(
        first.world_mut(),
        "editor.outliner_columns",
        json!({ "sort": "creation" }),
    );
    let rows = ok(first.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows)[..2],
        ["Zebra", "Bravo"],
        "Creation sort must keep pinned rows at the top: {rows}"
    );

    // Hierarchy sort: pinned rows STILL at top.
    ok(
        first.world_mut(),
        "editor.outliner_columns",
        json!({ "sort": "hierarchy" }),
    );
    let rows = ok(first.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows)[..2],
        ["Zebra", "Bravo"],
        "Hierarchy sort must keep pinned rows at the top: {rows}"
    );

    // Active search filter that matches ONLY Alpha: pinned Zebra and Bravo STILL stay at the top!
    let mut ui = Harness::new();
    let filter_id = regia_editor::panel_instances::scoped_id(
        first.world(),
        regia_editor::panel_instances::OUTLINER_FILTER_KEY,
    );
    ui.ctx.data_mut(|d| d.insert_temp(filter_id, "Alpha".to_string()));
    ui.settle(first.world_mut());
    let drawn: Vec<String> = first
        .world()
        .resource::<OutlinerRows>()
        .order()
        .into_iter()
        .map(|e| first.world().get::<Name>(e).expect("name").as_str().to_string())
        .collect();
    assert_eq!(
        drawn,
        vec!["Zebra", "Bravo", "Alpha"],
        "pinned rows must stay at the top even when excluded by the active filter"
    );

    // Group by category mode: pinned rows STILL stay at the top.
    let group_id = regia_editor::panel_instances::scoped_id(first.world(), "outliner-group-by-category");
    ui.ctx.data_mut(|d| d.insert_temp(group_id, true));
    ui.ctx.data_mut(|d| d.insert_temp(filter_id, String::new()));
    ui.settle(first.world_mut());
    let drawn: Vec<String> = first
        .world()
        .resource::<OutlinerRows>()
        .order()
        .into_iter()
        .map(|e| first.world().get::<Name>(e).expect("name").as_str().to_string())
        .collect();
    assert_eq!(
        drawn[..2],
        ["Zebra", "Bravo"],
        "pinned rows must stay at the top in Group by category mode"
    );

    // Reload in a brand-new App pointing at the same project root: pins survive reload!
    let mut reloaded = app();
    reloaded.world_mut().insert_resource(EditorProject {
        root: Some(dir.clone()),
    });
    open_level_file(reloaded.world_mut(), &level_path).expect("reopen level");

    let view = ok(reloaded.world_mut(), "editor.outliner_view", json!({}));
    assert_eq!(
        view["pinned"],
        json!([g_zebra.to_string(), g_bravo.to_string()]),
        "editor.outliner_view must report persisted pins after reload: {view}"
    );
    let rows = ok(reloaded.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(
        row_labels(&rows)[..2],
        ["Zebra", "Bravo"],
        "persisted pins must appear at the top immediately on reload: {rows}"
    );

    // Unpin one, verify Bravo returns under Alpha, then clear all pins.
    let bravo_reloaded = entity_by_name(reloaded.world(), "Bravo");
    let zebra_reloaded = entity_by_name(reloaded.world(), "Zebra");
    ok(
        reloaded.world_mut(),
        "editor.outliner_pin",
        json!({ "entity": bravo_reloaded.to_bits(), "pinned": false }),
    );
    let rows = ok(reloaded.world_mut(), "editor.outliner_rows", json!({}));
    assert_eq!(row_labels(&rows)[0], "Zebra");
    let bravo_row = rows["rows"]
        .as_array()
        .expect("rows array")
        .iter()
        .find(|r| r["label"] == "Bravo")
        .expect("Bravo listed under Alpha again");
    assert_eq!(
        bravo_row["depth"],
        json!(1),
        "unpinned child returns to its hierarchy depth"
    );
    assert_eq!(bravo_row["pinned"], json!(false));

    // Error codes.
    let no_guid = reloaded.world_mut().spawn(Name::new("Guidless")).id();
    assert_eq!(
        err_code(
            reloaded.world_mut(),
            "editor.outliner_pin",
            json!({ "entity": no_guid.to_bits(), "pinned": true }),
        ),
        "no_guid"
    );
    assert_eq!(
        err_code(
            reloaded.world_mut(),
            "editor.outliner_pin",
            json!({ "entity": zebra_reloaded.to_bits(), "clear": true }),
        ),
        "pin_clear_conflict"
    );
    assert_eq!(
        err_code(reloaded.world_mut(), "editor.outliner_pin", json!({})),
        "no_entities"
    );

    // Clear all pins.
    let cleared = ok(
        reloaded.world_mut(),
        "editor.outliner_pin",
        json!({ "clear": true }),
    );
    assert_eq!(cleared["cleared"], json!(1), "{cleared}");
    assert_eq!(cleared["pinned"], json!([]), "{cleared}");
    assert_eq!(
        reloaded.world().resource::<UndoStack>().undo_depth(),
        0,
        "unpinning and clearing pins never touch the undo stack"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// OUT-10 accessibility & UI: pinning a row via Shift+F10 → Pin to top moves it to the top of
/// the panel, exposes a focusable accessible unpin button (`Unpin <name> from top`), and
/// activating that button from the keyboard unpins it without touching the undo stack.
#[test]
fn out10_keyboard_pin_and_unpin_from_outliner_panel() {
    let mut app = app();
    let world = app.world_mut();
    let open = setup_empty_level(world);
    let alpha = spawn_in_level(world, open.id, "Alpha", Guid::from_u128(0x1001_0000_0000_0001));
    let zebra = spawn_in_level(world, open.id, "Zebra", Guid::from_u128(0x1001_0000_0000_0002));
    world
        .get_resource_or_insert_with(Selection::default)
        .select(zebra, SelectMode::Replace);

    let mut ui = Harness::new();
    ui.settle(world);
    assert_eq!(world.resource::<OutlinerRows>().order(), vec![alpha, zebra]);

    let at = world
        .resource::<OutlinerRows>()
        .row(zebra)
        .expect("zebra row")
        .rect
        .center();
    // Open Zebra's context menu from the keyboard (Shift+F10).
    let tree = ui.key(world, at, Key::F10, SHIFT);
    assert!(
        a11y_labels(&tree).iter().any(|l| l == "Pin to top"),
        "Shift+F10 row menu must contain Pin to top"
    );

    // Tab to "Pin to top" and activate it with Enter.
    let mut pinned_clicked = false;
    for _ in 0..48 {
        let tree = ui.key(world, at, Key::Tab, Modifiers::NONE);
        if focused_name(&tree) == "Pin to top" {
            ui.key(world, at, Key::Enter, Modifiers::NONE);
            pinned_clicked = true;
            break;
        }
    }
    assert!(pinned_clicked, "Tab must reach Pin to top in the row menu");
    ui.settle(world);
    assert_eq!(
        world.resource::<OutlinerRows>().order(),
        vec![zebra, alpha],
        "Pin to top moves Zebra above Alpha"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    // Tab to the accessible unpin button on Zebra's row and activate it with Enter.
    let mut unpinned_clicked = false;
    for _ in 0..48 {
        let tree = ui.key(world, at, Key::Tab, Modifiers::NONE);
        if focused_name(&tree) == "Unpin Zebra from top" {
            ui.key(world, at, Key::Enter, Modifiers::NONE);
            unpinned_clicked = true;
            break;
        }
    }
    assert!(
        unpinned_clicked,
        "Tab must reach the accessible 'Unpin Zebra from top' button on a pinned row"
    );
    ui.settle(world);
    assert_eq!(
        world.resource::<OutlinerRows>().order(),
        vec![alpha, zebra],
        "Unpinning Zebra returns it to alphabetical order"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
}

/// Prefab mode swaps a fresh level in and the stashed one back out; neither swap is a level
/// switch, so an empty Outliner folder of the open level survives the round trip.
#[test]
fn out07_empty_folder_survives_a_prefab_edit_round_trip() {
    let dir = regia_test_utils::unique_temp_dir("out07-folders-prefab");
    std::fs::create_dir_all(dir.join("assets/props")).expect("props dir");
    let prefab = dir.join("assets/props/box.prefab.ron");
    std::fs::write(
        &prefab,
        r#"( format_version: 1, entities: [
            ( guid: "8b6f2a11-0000-4000-8000-0000000000a1", name: "Root",
              components: { "regia_scene::transform::Transform": () } ),
        ] )"#,
    )
    .expect("write prefab");

    let mut app = app();
    let world = app.world_mut();
    world.insert_resource(EditorProject {
        root: Some(dir.clone()),
    });
    let open = new_level(world);
    world.insert_resource(open);
    ok(world, "editor.folder_create", json!({ "path": "Notes" }));
    assert!(regia_editor::outliner_folders::all_folders(world).contains("Notes"));

    regia_editor::prefab_edit::enter_prefab_edit(world, &prefab).expect("enter prefab mode");
    regia_editor::prefab_edit::exit_prefab_edit(world, false).expect("exit prefab mode");

    let folders = regia_editor::outliner_folders::all_folders(world);
    assert!(
        folders.contains("Notes"),
        "the empty folder was dropped by the prefab round trip: {folders:?}"
    );
}
