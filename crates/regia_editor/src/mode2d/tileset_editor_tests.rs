// SPDX-License-Identifier: MPL-2.0
//! The Tileset editor section: the atlas (pointer, keyboard, accessible names, virtualization),
//! the tile inspector's edits (one undo command each, drags coalesced and sealed), the cutter
//! (pick, drop, preview, add, replace) and the `editor.tileset_editor` view-state method.
#![cfg(test)]

use std::path::{Path, PathBuf};

use egui::accesskit::TreeUpdate;
use regia_2d::atlas::RgbaImage;
use regia_2d::tilemap::TileMapAsset;

use super::super::tileset_image::SliceGrid;
use super::super::tileset_image::tests::sheet;
use super::*;
use crate::canvas_keys::test_input::key;

fn agent_world(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    crate::agent_ext::install(&mut world);
    world
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let (_, handler) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .unwrap_or_else(|| panic!("{method} is registered"));
    handler(world, &params)
}

fn code(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|d| d["mode2d_error"].as_str())
        .unwrap_or_default()
        .to_string()
}

fn save_png(path: &Path, image: &RgbaImage) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    image::RgbaImage::from_raw(image.width, image.height, image.rgba8.clone())
        .expect("buffer")
        .save(path)
        .expect("png");
}

const PLAIN: SliceGrid = SliceGrid {
    tile_width: 16,
    tile_height: 16,
    margin: 0,
    spacing: 0,
};

/// A project with an 8x4 sheet of 16-pixel tiles and a new 4x4 map bound to it, open in the 2D
/// mode.
fn opened(name: &str) -> (PathBuf, World) {
    let dir = regia_test_utils::unique_temp_dir(name);
    save_png(
        &dir.join("assets/tiles/sheet.png"),
        &sheet(PLAIN, 8, 4, &[], false),
    );
    let mut world = agent_world(&dir);
    call(
        &mut world,
        "editor.tilemap_new",
        json!({
            "path": "assets/maps/level.tilemap.ron",
            "size": [4, 4],
            "tile_size": [16, 16],
            "tilesets": [{ "image": "assets/tiles/sheet.png" }],
        }),
    )
    .expect("creates the map");
    (dir, world)
}

fn doc_map(world: &World) -> TileMapAsset {
    world
        .resource::<Mode2d>()
        .doc
        .as_ref()
        .map(|d| d.map.clone())
        .expect("a map is open")
}

fn depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn tile(world: &World, local: u32) -> TileDef {
    tile_def(&doc_map(world).tilesets[0], local)
}

fn state(world: &World) -> &TilesetEditor {
    world.resource::<TilesetEditor>()
}

/// A native OS file drop for the headless egui harness.
#[derive(Debug)]
struct DroppedPath(PathBuf);

impl egui::DroppedFile for DroppedPath {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// Drives `section_ui` headless: pointer and key events, the accessibility tree of the last frame.
struct Screen {
    ctx: egui::Context,
    world: World,
    tree: Option<TreeUpdate>,
    pointer: egui::Pos2,
}

impl Screen {
    fn new(world: World) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let mut screen = Self {
            ctx,
            world,
            tree: None,
            pointer: egui::Pos2::ZERO,
        };
        screen.frame(Vec::new());
        screen.frame(Vec::new());
        screen
    }

    fn frame_with(&mut self, events: Vec<egui::Event>, dropped: Vec<PathBuf>) {
        let mut input = crate::canvas_keys::test_input::raw([900.0, 2400.0], events);
        input.dropped_files = dropped
            .into_iter()
            .map(|p| {
                std::sync::Arc::new(DroppedPath(p)) as std::sync::Arc<dyn egui::DroppedFile + Send + Sync>
            })
            .collect();
        let world = &mut self.world;
        let mut output = self.ctx.run_ui(input, |ui| section_ui(ui, world));
        output.textures_delta.clear();
        if let Some(tree) = output.platform_output.accesskit_update {
            self.tree = Some(tree);
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.frame_with(events, Vec::new());
    }

    fn labels(&self) -> Vec<String> {
        self.tree
            .iter()
            .flat_map(|t| t.nodes.iter())
            .flat_map(|(_, n)| [n.label(), n.value()])
            .flatten()
            .map(str::to_owned)
            .collect()
    }

    /// The center of the node labelled exactly `label`.
    fn find(&self, label: &str) -> Option<egui::Pos2> {
        self.tree.as_ref()?.nodes.iter().find_map(|(_, node)| {
            (node.label() == Some(label) || node.value() == Some(label))
                .then(|| node.bounds())
                .flatten()
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
        })
    }

    /// The rectangle of the node labelled exactly `label`.
    fn rect(&self, label: &str) -> egui::Rect {
        self.tree
            .as_ref()
            .and_then(|t| {
                t.nodes
                    .iter()
                    .find_map(|(_, node)| (node.label() == Some(label)).then(|| node.bounds()).flatten())
            })
            .map(|b| {
                egui::Rect::from_min_max(
                    egui::pos2(b.x0 as f32, b.y0 as f32),
                    egui::pos2(b.x1 as f32, b.y1 as f32),
                )
            })
            .unwrap_or_else(|| panic!("a `{label}` node: {:?}", self.labels()))
    }

    fn move_to(&mut self, pos: egui::Pos2) {
        self.pointer = pos;
        self.frame(vec![egui::Event::PointerMoved(pos)]);
    }

    fn pointer_button(&mut self, pos: egui::Pos2, pressed: bool, secondary: bool) {
        self.frame(vec![egui::Event::PointerButton {
            pos,
            button: if secondary {
                egui::PointerButton::Secondary
            } else {
                egui::PointerButton::Primary
            },
            pressed,
            modifiers: egui::Modifiers::NONE,
        }]);
    }

    fn click_at(&mut self, pos: egui::Pos2) {
        self.move_to(pos);
        self.pointer_button(pos, true, false);
        self.pointer_button(pos, false, false);
        self.frame(Vec::new());
    }

    fn click(&mut self, label: &str) {
        let pos = self
            .find(label)
            .unwrap_or_else(|| panic!("a `{label}` control: {:?}", self.labels()));
        self.click_at(pos);
    }

    fn press(&mut self, k: egui::Key) {
        self.frame(vec![key(k, egui::Modifiers::NONE)]);
        self.frame(Vec::new());
    }

    fn drag(&mut self, from: egui::Pos2, to: egui::Pos2) {
        self.move_to(from);
        self.pointer_button(from, true, false);
        for step in 1..=8 {
            let t = step as f32 / 8.0;
            self.move_to(from + (to - from) * t);
        }
        self.pointer_button(to, false, false);
        self.frame(Vec::new());
    }

    /// Opens the section and the tile inspector's sub-sections.
    fn open(&mut self, label: &str) {
        if self.find(label).is_some() {
            self.click(label);
        }
    }

    fn editor(&self) -> &TilesetEditor {
        state(&self.world)
    }
}

// ---- Pure helpers ---------------------------------------------------------------------------

/// The polygon helpers: the full-tile rectangle, inserting a point on an edge, the nearest edge,
/// and snapping a canvas point to a whole pixel inside the tile.
#[test]
fn polygon_helpers_insert_on_the_nearest_edge_and_snap_inside_the_tile() {
    let set = &doc_or_set();
    let rect = full_tile_polygon(set);
    assert_eq!(rect, vec![[0.0, 0.0], [16.0, 0.0], [16.0, 16.0], [0.0, 16.0]]);
    assert_eq!(nearest_edge(&rect, [8.0, 15.0]), Some(2), "the bottom edge");
    assert_eq!(nearest_edge(&rect, [0.5, 9.0]), Some(3), "the closing edge");
    assert_eq!(nearest_edge(&[], [0.0, 0.0]), None);
    let split = split_edge(&rect, 3);
    assert_eq!(split.len(), 5);
    assert_eq!(split[4], [0.0, 8.0], "the closing edge's midpoint goes last");
    assert_eq!(snap_point(set, [3.6, -2.0]), [4.0, 0.0]);
    assert_eq!(snap_point(set, [40.0, 7.4]), [16.0, 7.0]);
}

fn doc_or_set() -> TilesetDef {
    TilesetDef {
        name: "sheet".into(),
        first_gid: 1,
        image: "sheet.png".into(),
        image_width: 128,
        image_height: 64,
        tile_width: 16,
        tile_height: 16,
        columns: 8,
        tile_count: 32,
        spacing: 0,
        margin: 0,
        tiles: Vec::new(),
        properties: std::collections::BTreeMap::new(),
    }
}

/// The atlas arrow keys: left and right by one, up and down by a row, Home and End; never past
/// either end.
#[test]
fn atlas_keys_step_by_cell_and_row_and_stop_at_the_ends() {
    use egui::Key;
    assert_eq!(atlas_step(5, 8, 32, Key::ArrowLeft), Some(4));
    assert_eq!(atlas_step(5, 8, 32, Key::ArrowRight), Some(6));
    assert_eq!(atlas_step(5, 8, 32, Key::ArrowDown), Some(13));
    assert_eq!(atlas_step(13, 8, 32, Key::ArrowUp), Some(5));
    assert_eq!(atlas_step(0, 8, 32, Key::ArrowLeft), None);
    assert_eq!(atlas_step(31, 8, 32, Key::ArrowRight), None);
    assert_eq!(atlas_step(28, 8, 32, Key::ArrowDown), None);
    assert_eq!(atlas_step(3, 8, 32, Key::ArrowUp), None);
    assert_eq!(atlas_step(17, 8, 32, Key::Home), Some(0));
    assert_eq!(atlas_step(17, 8, 32, Key::End), Some(31));
    assert_eq!(atlas_step(0, 0, 0, Key::End), None, "an empty tileset");
}

/// Switching alternatives keeps the list sorted and without repeats; the menu offers the seven
/// non-identity variants.
#[test]
fn alternative_toggles_keep_a_sorted_list_without_repeats() {
    let all = all_alternatives();
    assert_eq!(all.len(), 7);
    assert!(all.iter().all(|a| !a.is_identity()));
    let x = TileAlternative::parse("x").expect("x");
    let yd = TileAlternative::parse("yd").expect("yd");
    let list = toggle_alternative(&[], yd, true);
    let list = toggle_alternative(&list, x, true);
    let list = toggle_alternative(&list, x, true);
    let mut sorted = vec![x, yd];
    sorted.sort_unstable();
    assert_eq!(list, sorted);
    assert_eq!(toggle_alternative(&list, yd, false), vec![x]);
}

// ---- The atlas ------------------------------------------------------------------------------

/// A click on an atlas cell selects that tile; the focused cell's arrow keys, Home and End move
/// the selection and the keyboard focus; Enter selects the focused cell.
#[test]
fn atlas_click_selects_a_tile_and_the_keyboard_moves_the_selection() {
    let (dir, world) = opened("tileset-editor-atlas");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.click("Atlas tile 3");
    assert_eq!(screen.editor().tile, Some(3));
    assert!(
        screen.labels().iter().any(|l| l == "Tile 3 (gid 4)"),
        "{:?}",
        screen.labels()
    );
    screen.press(egui::Key::ArrowRight);
    assert_eq!(screen.editor().tile, Some(4));
    screen.press(egui::Key::ArrowDown);
    assert_eq!(screen.editor().tile, Some(12), "down one atlas row of 8");
    screen.press(egui::Key::End);
    assert_eq!(screen.editor().tile, Some(31));
    screen.press(egui::Key::ArrowRight);
    assert_eq!(screen.editor().tile, Some(31), "no cell past the last");
    screen.press(egui::Key::Home);
    assert_eq!(screen.editor().tile, Some(0));
    assert_eq!(
        depth(&screen.world),
        0,
        "selection is view state, off the undo stack"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Every drawn atlas cell is a named button; a tile with data says so in its name; a large atlas
/// draws only the cells in view (the accessibility tree holds a bounded number of cells).
#[test]
fn atlas_cells_are_named_and_a_large_atlas_draws_only_visible_cells() {
    let (dir, mut world) = opened("tileset-editor-atlas-names");
    edit_tile(&mut world, 0, 2, &TileOp::Class("door".into()), false).expect("class");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    let labels = screen.labels();
    for local in [0, 1, 3, 31] {
        let name = format!("Atlas tile {local}");
        assert!(labels.contains(&name), "{name}: {labels:?}");
    }
    assert!(
        labels.iter().any(|l| l == "Atlas tile 2 (has data)"),
        "{labels:?}"
    );

    // A 512 x 512 atlas: one screenful of cells, not 262 144.
    {
        let mut mode = screen.world.resource_mut::<Mode2d>();
        let set = &mut mode.doc.as_mut().expect("doc").map.tilesets[0];
        set.columns = 512;
        set.tile_count = 512 * 512;
    }
    screen.frame(Vec::new());
    screen.frame(Vec::new());
    let cells = screen
        .labels()
        .iter()
        .filter(|l| l.starts_with("Atlas tile "))
        .count();
    assert!(cells > 0 && cells < 2_000, "{cells} atlas cells in the tree");
    let _ = std::fs::remove_dir_all(dir);
}

// ---- The tile inspector ---------------------------------------------------------------------

/// Collision, Clear tile and the alternatives checkboxes: each click is one undo command, undone
/// by one undo.
#[test]
fn inspector_clicks_are_one_undo_command_each() {
    let (dir, world) = opened("tileset-editor-inspector");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.click("Atlas tile 5");
    screen.click("Solid");
    assert_eq!(tile(&screen.world, 5).collision, TileCollision::Solid);
    assert_eq!(depth(&screen.world), 1);
    screen.click("One way");
    assert_eq!(tile(&screen.world, 5).collision, TileCollision::OneWay);
    assert_eq!(depth(&screen.world), 2);

    screen.open("Alternatives");
    screen.click("Flip x");
    let x = TileAlternative::parse("x").expect("x");
    assert_eq!(
        tile_alternatives(&tile(&screen.world, 5)).expect("decodes"),
        vec![x]
    );
    assert_eq!(depth(&screen.world), 3);

    screen.click("Clear tile");
    assert!(
        doc_map(&screen.world).tilesets[0].tile(5).is_none(),
        "the tile has no data left"
    );
    assert_eq!(depth(&screen.world), 4);
    assert!(crate::command::undo_world(&mut screen.world));
    assert_eq!(tile(&screen.world, 5).collision, TileCollision::OneWay);
    assert_eq!(
        tile_alternatives(&tile(&screen.world, 5)).expect("decodes"),
        vec![x]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// **Add polygon** adds the full-tile rectangle; dragging a corner on the canvas moves it to a
/// whole pixel in one undo command; a click on an edge inserts a point; a right-click removes one.
#[test]
fn canvas_drag_moves_a_point_in_one_command_and_clicks_add_and_remove_points() {
    let (dir, world) = opened("tileset-editor-canvas");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.click("Atlas tile 1");
    screen.click("Add polygon");
    let polygons = |s: &Screen| tile_polygons(&tile(&s.world, 1), TileShapeKind::Collision).expect("decodes");
    assert_eq!(polygons(&screen), vec![full_tile_polygon(&doc_or_set())]);
    assert_eq!(depth(&screen.world), 1);

    screen.frame(Vec::new());
    let canvas = screen.rect("Shape canvas: tile 1, 1 polygons");
    let scale = canvas.width() / 16.0;
    screen.drag(
        canvas.min + egui::vec2(1.0, 1.0),
        canvas.min + egui::vec2(4.2, 3.1) * scale,
    );
    assert_eq!(
        polygons(&screen)[0][0],
        [4.0, 3.0],
        "the corner snaps to a whole pixel"
    );
    assert_eq!(depth(&screen.world), 2, "the whole drag is one command");
    assert!(screen.editor().drag.is_none(), "released");

    // A click on the bottom edge's midpoint inserts a point there.
    screen.click_at(canvas.min + egui::vec2(8.0, 16.0) * scale - egui::vec2(0.0, 1.0));
    assert_eq!(polygons(&screen)[0].len(), 5);
    assert_eq!(polygons(&screen)[0][3], [8.0, 16.0]);
    assert_eq!(depth(&screen.world), 3);

    // A right-click on that point removes it again.
    let point = canvas.min + egui::vec2(8.0, 16.0) * scale - egui::vec2(0.0, 1.0);
    screen.move_to(point);
    screen.pointer_button(point, true, true);
    screen.pointer_button(point, false, true);
    screen.frame(Vec::new());
    assert_eq!(polygons(&screen)[0].len(), 4);
    assert_eq!(depth(&screen.world), 4);

    // Undo the removal, the insert and the drag: the rectangle again.
    for _ in 0..3 {
        assert!(crate::command::undo_world(&mut screen.world));
    }
    assert_eq!(polygons(&screen), vec![full_tile_polygon(&doc_or_set())]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A primary click away from the polygon's edges (at the tile center, or outside the edge pick
/// radius) inserts no vertex and leaves the undo depth unchanged.
#[test]
fn canvas_click_away_from_edges_does_not_insert_a_point() {
    let (dir, world) = opened("tileset-editor-canvas-miss");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.click("Atlas tile 1");
    screen.click("Add polygon");
    let polygons = |s: &Screen| tile_polygons(&tile(&s.world, 1), TileShapeKind::Collision).expect("decodes");
    let rect = full_tile_polygon(&doc_or_set());
    assert_eq!(polygons(&screen), vec![rect.clone()]);
    assert_eq!(depth(&screen.world), 1);

    screen.frame(Vec::new());
    let canvas = screen.rect("Shape canvas: tile 1, 1 polygons");
    let scale = canvas.width() / 16.0;

    // A click at the tile center is far from every edge.
    screen.click_at(canvas.center());
    assert_eq!(
        polygons(&screen),
        vec![rect.clone()],
        "clicking the tile center leaves the polygon unchanged"
    );
    assert_eq!(
        depth(&screen.world),
        1,
        "clicking the tile center pushes no undo entry"
    );

    // A click just past GRAB_RADIUS from the bottom edge is also outside the pick distance.
    screen.click_at(canvas.min + egui::vec2(8.0, 16.0) * scale - egui::vec2(0.0, GRAB_RADIUS + 2.0));
    assert_eq!(
        polygons(&screen),
        vec![rect],
        "clicking outside the edge pick distance leaves the polygon unchanged"
    );
    assert_eq!(depth(&screen.world), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// The edits the number fields and canvas drags send coalesce into one command until the drag
/// ends (`Seal` or `Drag(None)`); the next edit starts a new one.
#[test]
fn coalesced_edits_merge_until_the_drag_ends() {
    let (dir, mut world) = opened("tileset-editor-coalesce");
    let mut editor = TilesetEditor::default();
    let rect = full_tile_polygon(&doc_or_set());
    let shapes = |p: [f32; 2]| {
        let mut polygon = rect.clone();
        polygon[0] = p;
        EditorAction::Edit {
            tileset: 0,
            tile: 2,
            op: TileOp::Shapes(TileShapeKind::Navigation, vec![polygon]),
            coalesce: true,
        }
    };
    for step in 1..=5 {
        apply(&mut world, &mut editor, shapes([step as f32, 0.0])).expect("edit");
    }
    assert_eq!(depth(&world), 1, "five drag steps, one command");
    apply(&mut world, &mut editor, EditorAction::Drag(None)).expect("release");
    apply(&mut world, &mut editor, shapes([9.0, 9.0])).expect("edit");
    assert_eq!(depth(&world), 2, "a new drag is a new command");
    apply(&mut world, &mut editor, EditorAction::Seal).expect("seal");
    apply(&mut world, &mut editor, shapes([10.0, 10.0])).expect("edit");
    assert_eq!(depth(&world), 3);
    assert!(crate::command::undo_world(&mut world));
    assert!(crate::command::undo_world(&mut world));
    let navigation = tile_polygons(&tile(&world, 2), TileShapeKind::Navigation).expect("decodes");
    assert_eq!(navigation[0][0], [5.0, 0.0], "the first drag's last position");
    let _ = std::fs::remove_dir_all(dir);
}

/// Shape kinds: the occlusion and navigation layers are edited apart from collision, and
/// **Remove polygon** and **Clear shapes** each take one undo step.
#[test]
fn shape_kinds_are_separate_layers_and_removing_is_one_step() {
    let (dir, world) = opened("tileset-editor-kinds");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.click("Atlas tile 6");
    screen.click("Occlusion");
    assert_eq!(screen.editor().shape, TileShapeKind::Occlusion);
    screen.click("Add polygon");
    screen.click("Add polygon");
    let t = |s: &Screen, k| tile_polygons(&tile(&s.world, 6), k).expect("decodes");
    assert_eq!(t(&screen, TileShapeKind::Occlusion).len(), 2);
    assert!(t(&screen, TileShapeKind::Collision).is_empty());
    assert_eq!(screen.editor().polygon, 1, "the new polygon is the one edited");
    screen.click("Remove polygon");
    assert_eq!(t(&screen, TileShapeKind::Occlusion).len(), 1);
    screen.click("Clear shapes");
    assert!(t(&screen, TileShapeKind::Occlusion).is_empty());
    assert_eq!(depth(&screen.world), 4);
    let _ = std::fs::remove_dir_all(dir);
}

/// **Add property** adds a typed property with its starting value; a reserved key is refused and
/// shown; a typed edit and Remove each take one undo step.
#[test]
fn properties_are_added_typed_edited_and_removed() {
    let (dir, mut world) = opened("tileset-editor-properties");
    world.insert_resource(TilesetEditor {
        tile: Some(4),
        new_key: "hp".into(),
        new_kind: PropertyKind::Int,
        ..TilesetEditor::default()
    });
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.open("Custom properties");
    screen.click("Add property");
    assert_eq!(
        tile(&screen.world, 4).properties.get("hp"),
        Some(&PropertyValue::Int(0))
    );
    assert_eq!(depth(&screen.world), 1);

    screen.world.resource_mut::<TilesetEditor>().new_key = "regia.collision".into();
    screen.click("Add property");
    assert!(screen.editor().error.is_some(), "a reserved key is refused");
    assert_eq!(depth(&screen.world), 1, "and leaves no command");
    let shown = screen
        .editor()
        .error
        .as_ref()
        .map(|e| crate::controls::status_line(crate::theme::Tone::Error, e));
    assert!(
        screen.labels().iter().any(|l| Some(l) == shown.as_ref()),
        "the refusal is shown: {:?}",
        screen.labels()
    );

    let mut editor = TilesetEditor::default();
    let edit = |op| EditorAction::Edit {
        tileset: 0,
        tile: 4,
        op,
        coalesce: false,
    };
    for kind in PropertyKind::ALL {
        assert_eq!(PropertyKind::of(&kind.initial()), kind);
        apply(
            &mut screen.world,
            &mut editor,
            edit(TileOp::Property(format!("p_{}", kind.name()), kind.initial())),
        )
        .unwrap_or_else(|e| panic!("{}: {e}", kind.name()));
    }
    apply(
        &mut screen.world,
        &mut editor,
        edit(TileOp::Property("hp".into(), PropertyValue::Int(12))),
    )
    .expect("edit");
    apply(
        &mut screen.world,
        &mut editor,
        edit(TileOp::RemoveProperty("hp".into())),
    )
    .expect("remove");
    assert!(!tile(&screen.world, 4).properties.contains_key("hp"));
    assert_eq!(depth(&screen.world), 1 + 7 + 2);
    let _ = std::fs::remove_dir_all(dir);
}

/// **Fill from atlas** reads its frame count, duration and columns from the form; **Add frame**
/// continues from the last frame; **Clear animation** empties it; one undo step each.
#[test]
fn animation_controls_fill_add_and_clear_frames() {
    let (dir, mut world) = opened("tileset-editor-animation");
    world.insert_resource(TilesetEditor {
        tile: Some(8),
        grid: [3, 80, 2],
        ..TilesetEditor::default()
    });
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.open("Animation");
    screen.click("Fill from atlas");
    let frames = |s: &Screen| tile(&s.world, 8).animation;
    assert_eq!(
        frames(&screen),
        vec![
            TileFrame {
                tile: 8,
                duration_ms: 80
            },
            TileFrame {
                tile: 9,
                duration_ms: 80
            },
            TileFrame {
                tile: 16,
                duration_ms: 80
            },
        ],
        "two cells across, then down one atlas row"
    );
    screen.click("Add frame");
    assert_eq!(
        frames(&screen).last(),
        Some(&TileFrame {
            tile: 17,
            duration_ms: 80
        })
    );
    screen.click("Clear animation");
    assert!(frames(&screen).is_empty());
    assert_eq!(depth(&screen.world), 3);
    let _ = std::fs::remove_dir_all(dir);
}

/// The class field commits when it loses the focus: one command for the whole typed word.
#[test]
fn the_class_field_commits_once_when_it_loses_focus() {
    let (dir, mut world) = opened("tileset-editor-class");
    world.insert_resource(TilesetEditor {
        tile: Some(7),
        ..TilesetEditor::default()
    });
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.ctx.memory_mut(|m| m.request_focus(class_field_id(0, 7)));
    screen.frame(Vec::new());
    screen.frame(vec![egui::Event::Text("ladder".into())]);
    screen.frame(Vec::new());
    assert_eq!(tile(&screen.world, 7).class, "", "nothing commits while typing");
    screen.press(egui::Key::Enter);
    assert_eq!(tile(&screen.world, 7).class, "ladder");
    assert_eq!(depth(&screen.world), 1);
    let _ = std::fs::remove_dir_all(dir);
}

// ---- The cutter -----------------------------------------------------------------------------

/// Preview cuts the image (margin and spacing guessed, empty cells counted); **Add tileset**
/// binds it in one undo step and shows it in the atlas; a form changed since the preview is
/// refused.
#[test]
fn cutter_preview_then_add_binds_the_tileset_in_one_step() {
    let (dir, mut world) = opened("tileset-editor-cutter");
    let spaced = SliceGrid {
        tile_width: 16,
        tile_height: 16,
        margin: 2,
        spacing: 1,
    };
    save_png(
        &dir.join("assets/tiles/props.png"),
        &sheet(spaced, 4, 3, &[5, 11], false),
    );
    world.insert_resource(TilesetEditor {
        cut: CutForm {
            image: "assets/tiles/props.png".into(),
            ..CutForm::default()
        },
        ..TilesetEditor::default()
    });
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.open("Tileset from image");
    screen.click("Preview");
    let preview = screen.editor().preview.as_ref().expect("a preview");
    assert_eq!(preview.cut.cells, [4, 3]);
    assert_eq!((preview.cut.grid.margin, preview.cut.grid.spacing), (2, 1));
    assert_eq!(preview.cut.empty, vec![5, 11]);
    assert!(
        screen
            .labels()
            .iter()
            .any(|l| l == "Cut preview: 12 tiles, 2 empty"),
        "{:?}",
        screen.labels()
    );
    assert_eq!(depth(&screen.world), 0, "a preview is not an edit");

    screen.click("Add tileset");
    let map = doc_map(&screen.world);
    assert_eq!(map.tilesets.len(), 2);
    assert_eq!(map.tilesets[1].name, "props");
    assert_eq!(depth(&screen.world), 1);
    assert_eq!(screen.editor().tileset, 1, "the atlas shows the new tileset");
    assert!(screen.editor().preview.is_none());

    // A form edited after its preview is refused.
    let mut editor = TilesetEditor {
        cut: CutForm {
            image: "assets/tiles/props.png".into(),
            ..CutForm::default()
        },
        ..TilesetEditor::default()
    };
    apply(&mut screen.world, &mut editor, EditorAction::Preview).expect("preview");
    editor.cut.tile_size = [8, 8];
    assert!(apply(&mut screen.world, &mut editor, EditorAction::ApplyCut).is_err());
    assert_eq!(doc_map(&screen.world).tilesets.len(), 2);

    assert!(crate::command::undo_world(&mut screen.world));
    assert_eq!(doc_map(&screen.world).tilesets.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// **Into: replace** swaps a bound tileset for the cut in one undo step; an image dropped on the
/// drop zone fills the path.
#[test]
fn cutter_replaces_a_tileset_and_takes_a_dropped_image() {
    let (dir, world) = opened("tileset-editor-replace");
    let image = dir.join("assets/tiles/big.png");
    save_png(&image, &sheet(PLAIN, 2, 2, &[], false));
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.open("Tileset from image");
    let zone = screen
        .find("Drop an image here")
        .unwrap_or_else(|| panic!("a drop zone: {:?}", screen.labels()));
    screen.frame_with(vec![egui::Event::PointerMoved(zone)], vec![image.clone()]);
    screen.frame(Vec::new());
    assert_eq!(
        screen.editor().cut.image,
        "assets/tiles/big.png",
        "project-relative"
    );

    // A drop elsewhere on the screen is not the cutter's.
    screen.frame_with(
        vec![egui::Event::PointerMoved(egui::pos2(890.0, 2390.0))],
        vec![dir.join("elsewhere.png")],
    );
    assert_eq!(screen.editor().cut.image, "assets/tiles/big.png");

    edit_tile(&mut screen.world, 0, 0, &TileOp::Class("wall".into()), false).expect("tile data");
    assert_eq!(tile(&screen.world, 0).class, "wall");
    screen.world.resource_mut::<TilesetEditor>().cut.replace = Some(0);
    screen.frame(Vec::new());
    screen.click("Preview");
    screen.click("Replace tileset");
    let map = doc_map(&screen.world);
    assert_eq!(map.tilesets.len(), 1);
    assert_eq!(map.tilesets[0].tile_count, 4);
    assert!(
        map.tilesets[0].tiles.is_empty(),
        "Replace tileset drops the replaced tileset's per-tile data"
    );
    assert_eq!(depth(&screen.world), 2);
    assert!(crate::command::undo_world(&mut screen.world));
    assert_eq!(doc_map(&screen.world).tilesets[0].tile_count, 32);
    assert_eq!(
        tile(&screen.world, 0).class,
        "wall",
        "undo restores the replaced tileset and its per-tile data in one step"
    );
    let _ = std::fs::remove_dir_all(dir);
}

// ---- Round trip -----------------------------------------------------------------------------

/// Every field authored through the editor's actions saves to the tilemap file and loads back
/// unchanged; undoing every edit restores the loaded map.
#[test]
fn every_field_authored_in_the_editor_round_trips_with_undo() {
    let (dir, mut world) = opened("tileset-editor-round-trip");
    let loaded = doc_map(&world);
    let mut editor = TilesetEditor::default();
    let x = TileAlternative::parse("x").expect("x");
    let ops = vec![
        TileOp::Class("crate".into()),
        TileOp::Collision(TileCollision::Solid),
        TileOp::Shapes(TileShapeKind::Collision, vec![full_tile_polygon(&doc_or_set())]),
        TileOp::Shapes(
            TileShapeKind::Navigation,
            vec![vec![[0.0, 0.0], [16.0, 0.0], [8.0, 8.0]]],
        ),
        TileOp::Shapes(
            TileShapeKind::Occlusion,
            vec![vec![[0.0, 8.0], [16.0, 8.0], [16.0, 16.0]]],
        ),
        TileOp::Property("weight".into(), PropertyValue::Float(2.5)),
        TileOp::Property("tint".into(), PropertyValue::Color("#ff8800ff".into())),
        TileOp::AnimationGrid {
            count: 2,
            duration_ms: 120,
            columns: 2,
        },
        TileOp::Alternatives(vec![x]),
    ];
    let count = ops.len();
    for op in ops {
        let action = EditorAction::Edit {
            tileset: 0,
            tile: 10,
            op,
            coalesce: false,
        };
        apply(&mut world, &mut editor, action).expect("edit");
    }
    assert_eq!(depth(&world), count);
    let edited = doc_map(&world);
    call(&mut world, "editor.tilemap_save", json!({})).expect("saves");
    let text = std::fs::read_to_string(dir.join("assets/maps/level.tilemap.ron")).expect("read");
    let reread = TileMapAsset::from_ron(&text).expect("the saved map loads");
    assert_eq!(reread.tilesets[0].tile(10), edited.tilesets[0].tile(10));
    let def = reread.tilesets[0].tile(10).expect("saved");
    assert_eq!(def.class, "crate");
    assert_eq!(
        tile_polygons(def, TileShapeKind::Occlusion)
            .expect("decodes")
            .len(),
        1
    );
    assert_eq!(def.animation.len(), 2);
    for _ in 0..count {
        assert!(crate::command::undo_world(&mut world));
    }
    assert_eq!(doc_map(&world), loaded);
    let _ = std::fs::remove_dir_all(dir);
}

// ---- Agent method ---------------------------------------------------------------------------

/// `editor.tileset_editor` reads and sets the section's view state without touching the undo
/// stack, and refuses bad parameters with `mode2d_bad_params` and a closed map with
/// `mode2d_no_map`.
#[test]
fn the_view_state_method_sets_selection_off_the_undo_stack() {
    let dir = regia_test_utils::unique_temp_dir("tileset-editor-method-none");
    let mut empty = agent_world(&dir);
    let e = call(&mut empty, "editor.tileset_editor", json!({})).expect_err("no map");
    assert_eq!(code(&e), "mode2d_no_map");

    let (dir2, mut world) = opened("tileset-editor-method");
    let v = call(
        &mut world,
        "editor.tileset_editor",
        json!({ "tileset": "sheet", "tile": 9, "shape": "navigation", "cut_image": "assets/tiles/sheet.png" }),
    )
    .expect("set");
    assert_eq!(v["tileset_index"], 0);
    assert_eq!(v["tile"], 9);
    assert_eq!(v["tile_count"], 32);
    assert_eq!(v["shape"], "navigation");
    assert_eq!(v["cut"]["image"], "assets/tiles/sheet.png");
    assert_eq!(state(&world).tile, Some(9));
    assert_eq!(state(&world).focus, Some(9), "the atlas cell takes the focus");
    assert_eq!(depth(&world), 0);
    let v = call(&mut world, "editor.tileset_editor", json!({ "tile": null })).expect("clear");
    assert_eq!(v["tile"], Value::Null);
    for bad in [
        json!({ "tile": 32 }),
        json!({ "tile": "one" }),
        json!({ "tileset": "missing" }),
        json!({ "tileset": 4 }),
        json!({ "shape": "light" }),
        json!({ "polygon": -1 }),
    ] {
        let e = call(&mut world, "editor.tileset_editor", bad.clone()).expect_err("refused");
        assert_eq!(code(&e), "mode2d_bad_params", "{bad}");
    }

    // Add a second tileset so multi-field rejections can test tileset switches alongside bad tiles.
    save_png(
        &dir2.join("assets/tiles/props.png"),
        &sheet(PLAIN, 2, 2, &[], false),
    );
    call(
        &mut world,
        "editor.tileset_from_image",
        json!({ "image": "assets/tiles/props.png", "tile_size": [16, 16] }),
    )
    .expect("adds props tileset");
    call(
        &mut world,
        "editor.tileset_editor",
        json!({ "tileset": "sheet", "tile": 9, "shape": "navigation", "polygon": 2, "cut_image": "assets/tiles/sheet.png" }),
    )
    .expect("sets known state");
    world.resource_mut::<TilesetEditor>().drag = Some(1);

    // Every multi-field rejection leaves tileset, tile, focus, shape, polygon, drag and cut_image unchanged.
    for bad in [
        json!({ "tile": 3, "shape": "light" }),
        json!({ "tileset": "props", "tile": 100 }),
        json!({ "shape": "occlusion", "polygon": -1 }),
    ] {
        let e = call(&mut world, "editor.tileset_editor", bad.clone()).expect_err("refused");
        assert_eq!(code(&e), "mode2d_bad_params", "{bad}");
        let s = state(&world);
        assert_eq!(s.tileset, 0, "tileset unchanged after {bad}");
        assert_eq!(s.tile, Some(9), "tile unchanged after {bad}");
        assert_eq!(s.focus, Some(9), "focus unchanged after {bad}");
        assert_eq!(s.shape, TileShapeKind::Navigation, "shape unchanged after {bad}");
        assert_eq!(s.polygon, 2, "polygon unchanged after {bad}");
        assert_eq!(s.drag, Some(1), "drag unchanged after {bad}");
        assert_eq!(
            s.cut.image, "assets/tiles/sheet.png",
            "cut_image unchanged after {bad}"
        );
    }

    // A bad cut_image after valid earlier fields also leaves the whole state unchanged.
    let e = call(
        &mut world,
        "editor.tileset_editor",
        json!({ "tileset": "props", "tile": 1, "shape": "occlusion", "polygon": 0, "cut_image": "../escape.png" }),
    )
    .expect_err("outside project refused");
    assert_eq!(
        e.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("path_outside_project")
    );
    let s = state(&world);
    assert_eq!(s.tileset, 0);
    assert_eq!(s.tile, Some(9));
    assert_eq!(s.shape, TileShapeKind::Navigation);
    assert_eq!(s.polygon, 2);
    assert_eq!(s.drag, Some(1));
    assert_eq!(s.cut.image, "assets/tiles/sheet.png");

    // Passing the current shape kind keeps polygon and drag intact; switching shape resets them.
    let v = call(
        &mut world,
        "editor.tileset_editor",
        json!({ "shape": "navigation" }),
    )
    .expect("same shape");
    assert_eq!(v["shape"], "navigation");
    assert_eq!(v["polygon"], 2);
    assert_eq!(state(&world).drag, Some(1));
    let v = call(
        &mut world,
        "editor.tileset_editor",
        json!({ "shape": "occlusion" }),
    )
    .expect("new shape");
    assert_eq!(v["shape"], "occlusion");
    assert_eq!(v["polygon"], 0);
    assert_eq!(state(&world).drag, None);

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(dir2);
}

// ---- Tileset maintenance and the scene-tile count -------------------------------------------

use super::super::tileset_maintenance::MaintenanceState;

/// The painted scene-tile count is computed once per map revision: the same revision reuses the
/// cached number, and a revision seen before is not a hit.
#[test]
fn scene_tile_count_is_computed_once_per_map_revision() {
    let mut cache = SceneTileCount::default();
    let revision = |history: u64| SceneCountRevision {
        path: PathBuf::from("assets/maps/level.tilemap.ron"),
        images: 7,
        history,
    };
    let computed = std::cell::Cell::new(0usize);
    let compute = || {
        computed.set(computed.get() + 1);
        computed.get()
    };
    assert_eq!(cached_scene_count(&mut cache, revision(1), compute), 1);
    assert_eq!(cached_scene_count(&mut cache, revision(1), compute), 1);
    assert_eq!(cached_scene_count(&mut cache, revision(1), compute), 1);
    assert_eq!(computed.get(), 1, "an unchanged revision does not scan the map");
    assert_eq!(cached_scene_count(&mut cache, revision(2), compute), 2);
    assert_eq!(cached_scene_count(&mut cache, revision(3), compute), 3);
    assert_eq!(computed.get(), 3);
    assert_eq!(
        cached_scene_count(&mut cache, revision(1), compute),
        4,
        "a revision that came back recomputes"
    );
    assert_eq!(
        cached_scene_count(
            &mut cache,
            SceneCountRevision {
                path: PathBuf::from("assets/maps/other.tilemap.ron"),
                images: 7,
                history: 1
            },
            compute
        ),
        5,
        "another document recomputes"
    );
}

/// The **Scene / prefab tiles** count follows the map: painting a scene tile, undoing it and
/// redoing it each move the undo history's revision, so the label changes with them.
#[test]
fn scene_tile_count_follows_paint_undo_and_redo() {
    let (dir, mut world) = opened("tileset-editor-scene-count");
    std::fs::create_dir_all(dir.join("assets/maps/props")).expect("props dir");
    std::fs::write(dir.join("assets/maps/props/door.prefab.ron"), "()").expect("stub prefab");
    call(
        &mut world,
        "editor.tileset_tile_edit",
        json!({ "tileset": 0, "tile": 2, "op": "scene", "value": "props/door.prefab.ron" }),
    )
    .expect("assigns the scene");
    let paint = |world: &mut World, cell: u64| {
        call(world, "editor.mode2d_set", json!({ "brush": { "tile": 3 } })).expect("picks tile 2");
        call(world, "editor.tile_stroke", json!({ "cells": [[cell, 1]] })).expect("paints");
    };
    paint(&mut world, 1);
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    screen.open("Scene / prefab tiles");
    let painted = |screen: &Screen| {
        screen
            .labels()
            .iter()
            .find(|label| label.ends_with("painted in map"))
            .cloned()
            .unwrap_or_else(|| panic!("the count label: {:?}", screen.labels()))
    };
    assert_eq!(painted(&screen), "1 scene tiles in tileset, 1 painted in map");
    for _ in 0..3 {
        screen.frame(Vec::new());
    }
    assert_eq!(painted(&screen), "1 scene tiles in tileset, 1 painted in map");

    paint(&mut screen.world, 2);
    screen.frame(Vec::new());
    assert_eq!(painted(&screen), "1 scene tiles in tileset, 2 painted in map");

    call(&mut screen.world, "editor.undo", json!({})).expect("undoes the stroke");
    screen.frame(Vec::new());
    assert_eq!(painted(&screen), "1 scene tiles in tileset, 1 painted in map");

    call(&mut screen.world, "editor.redo", json!({})).expect("redoes the stroke");
    screen.frame(Vec::new());
    assert_eq!(painted(&screen), "1 scene tiles in tileset, 2 painted in map");
    let _ = std::fs::remove_dir_all(dir);
}

/// The **Tileset maintenance** subsection is reached through the Tileset editor section, and its
/// **Tile ID remap table** scans the project's maps only when asked, never per rendered frame.
#[test]
fn maintenance_section_scans_project_maps_only_on_demand() {
    let (dir, world) = opened("tileset-editor-maintenance");
    let mut screen = Screen::new(world);
    screen.open("Tileset editor");
    for _ in 0..3 {
        screen.frame(Vec::new());
    }
    assert!(
        screen
            .world
            .resource::<MaintenanceState>()
            .project_maps
            .is_empty(),
        "a rendered frame never scans the project"
    );
    assert!(
        screen.labels().iter().any(|label| label == "Tileset maintenance"),
        "the subsection sits inside the Tileset editor: {:?}",
        screen.labels()
    );
    screen.open("Tileset maintenance");
    screen.open("Tile ID remap table");
    assert!(
        screen
            .world
            .resource::<MaintenanceState>()
            .project_maps
            .is_empty()
    );
    screen.click("Scan project maps");
    assert_eq!(
        screen.world.resource::<MaintenanceState>().project_maps,
        vec!["assets/maps/level.tilemap.ron"]
    );
    for _ in 0..3 {
        screen.frame(Vec::new());
    }
    assert_eq!(
        screen.world.resource::<MaintenanceState>().project_maps,
        vec!["assets/maps/level.tilemap.ron"],
        "later frames neither rescan nor drop the list"
    );
    let _ = std::fs::remove_dir_all(dir);
}
