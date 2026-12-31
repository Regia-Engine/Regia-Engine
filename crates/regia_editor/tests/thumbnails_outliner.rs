// SPDX-License-Identifier: MPL-2.0
//! Thumbnail loading and automatic names (ADR-16857, `book/agents/editor-asset-browser.md`,
//! `book/agents/outliner-batch-edits.md`): a folder of ten thousand pictures asks only for the
//! tiles on screen and decodes none of them on the UI thread, scrolling away cancels what was
//! still on its way, and naming a selection from its content is one undo step.

use std::collections::HashSet;
use std::path::Path;

use crossbeam_channel::Sender;
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::content::{ContentBrowserState, ContentView, content_browser_panel};
use regia_editor::level_io;
use regia_editor::selection::Selection;
use regia_editor::thumb_cache::{KEEP_FRAMES, ThumbCache, ThumbState};
use regia_render::MeshSource;
use regia_scene::prelude::Name;
use serde_json::{Value, json};

const SCREEN: egui::Vec2 = egui::vec2(1200.0, 900.0);

/// A solid `side`×`side` PNG: a large one is a small file that still takes long to decode.
fn png(side: u32) -> Vec<u8> {
    use image::ImageEncoder as _;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            &[200u8, 40, 40, 255].repeat((side * side) as usize),
            side,
            side,
            image::ExtendedColorType::Rgba8,
        )
        .expect("png encode");
    bytes
}

/// A project whose `assets/tex` folder holds `count` copies of `picture`, named `t_00000.png` on.
fn picture_project(tag: &str, count: usize, picture: &[u8]) -> std::path::PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    let folder = root.join("assets/tex");
    std::fs::create_dir_all(&folder).expect("dirs");
    for i in 0..count {
        std::fs::write(folder.join(format!("t_{i:05}.png")), picture).expect("write");
    }
    root
}

/// The Content Browser's grid drawn by itself.
struct Grid {
    world: World,
    state: ContentBrowserState,
    ctx: egui::Context,
}

impl Grid {
    fn new(root: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        let mut world = std::mem::take(app.world_mut());
        let open = level_io::new_level(&mut world);
        world.insert_resource(open);
        world.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        world.insert_resource(ContentView {
            grid: true,
            tile: 96.0,
        });
        let state = ContentBrowserState {
            project_root: Some(root.to_path_buf()),
            folder: "assets/tex".to_string(),
            ..Default::default()
        };
        Self {
            world,
            state,
            ctx: egui::Context::default(),
        }
    }

    /// Draws one frame. Returns the pictures on screen: project-relative path and where its name is.
    fn frame(&mut self, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) if text.galley.text().starts_with("t_") => {
                    out.push((format!("assets/tex/{}", text.galley.text()), text.pos));
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            events,
            ..Default::default()
        };
        let mut open = self
            .world
            .remove_resource::<level_io::OpenLevel>()
            .expect("open level");
        let mut output = self.ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                content_browser_panel(ui, &mut self.world, &mut self.state, &mut open);
            });
        });
        self.world.insert_resource(open);
        output.textures_delta.clear();
        let mut tiles = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut tiles);
        }
        tiles
    }

    fn cache(&mut self) -> Mut<'_, ThumbCache> {
        self.world.resource_mut::<ThumbCache>()
    }

    /// One counter as `editor.asset_thumbnails` reports it.
    fn counter(&self, name: &str) -> u64 {
        let stats = self.world.resource::<ThumbCache>().stats_json();
        stats[name]
            .as_u64()
            .unwrap_or_else(|| panic!("editor.asset_thumbnails reports `{name}`: {stats}"))
    }
}

/// DT25: a folder of 10 000 pictures asks for the tiles on screen only, and the thread that
/// draws the grid decodes no picture, neither from the sources nor from the disk cache.
#[test]
fn a_ten_thousand_picture_grid_asks_for_the_tiles_on_screen_and_decodes_none_on_the_ui_thread() {
    let root = picture_project("thumbs_10k", 10_000, &png(4));
    let mut grid = Grid::new(&root);
    let tiles = grid.frame(Vec::new());
    assert!(
        !tiles.is_empty() && tiles.len() < 300,
        "only the rows on screen are drawn: {}",
        tiles.len()
    );
    let asked =
        grid.counter("queued") + grid.counter("in_flight") + grid.counter("made") + grid.counter("disk_hits");
    assert_eq!(
        asked,
        tiles.len() as u64,
        "one request per tile on screen, not 10 000"
    );
    assert_eq!(
        grid.counter("file_stats"),
        tiles.len() as u64,
        "no other file was looked at"
    );

    grid.cache().finish();
    assert_eq!(grid.counter("made"), tiles.len() as u64);
    assert_eq!(grid.counter("ui_decodes"), 0, "the worker decoded every picture");

    // From the disk cache too.
    grid.cache().clear_memory();
    grid.frame(Vec::new());
    grid.cache().finish();
    assert_eq!(grid.counter("disk_hits"), tiles.len() as u64);
    assert_eq!(grid.counter("made"), tiles.len() as u64, "none made again");
    assert_eq!(
        grid.counter("ui_decodes"),
        0,
        "the worker read the disk cache too"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// DT25: scrolling away from tiles whose pictures are still on their way cancels them: nothing of
/// the old view stays queued, and the tiles now on screen get their pictures.
#[test]
fn scrolling_away_cancels_the_pending_requests() {
    // Pictures slow enough to decode that most of the first screen is pending when it scrolls away.
    let root = picture_project("thumbs_scroll", 400, &png(2048));
    let mut grid = Grid::new(&root);
    let first = grid.frame(Vec::new());
    assert!(first.len() > 8, "a screen of tiles: {}", first.len());
    let first_paths: HashSet<String> = first.iter().map(|(path, _)| path.clone()).collect();

    let over = first[first.len() / 2].1;
    grid.frame(vec![egui::Event::PointerMoved(over)]);
    let mut now = Vec::new();
    for _ in 0..30 {
        now = grid.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -20_000.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        }]);
        if now.iter().all(|(path, _)| !first_paths.contains(path)) {
            break;
        }
    }
    assert!(
        !now.is_empty() && now.iter().all(|(path, _)| !first_paths.contains(path)),
        "the wheel scrolled the first screen away"
    );
    for _ in 0..=KEEP_FRAMES + 1 {
        now = grid.frame(Vec::new());
    }
    assert!(now.iter().all(|(path, _)| !first_paths.contains(path)));

    let cancelled = grid.counter("cancelled") + grid.counter("dropped");
    assert!(cancelled > 0, "tiles that left the view were cancelled");
    let waiting = grid.counter("queued");
    grid.cache().finish();
    assert_eq!(
        (grid.counter("queued"), grid.counter("in_flight")),
        (0, 0),
        "nothing is left ({waiting} were queued)"
    );
    let made_of_first = {
        let cache = grid.cache();
        first_paths
            .iter()
            .filter(|path| cache.state(path) == ThumbState::Ready)
            .count()
    };
    assert!(
        made_of_first < first_paths.len(),
        "finishing the queue did not make the pictures of the old view"
    );
    // Every tile that stayed on screen has its picture.
    let settled = grid.frame(Vec::new());
    grid.cache().finish();
    for (path, _) in &settled {
        assert_eq!(grid.cache().state(path), ThumbState::Ready, "{path} is on screen");
    }
    assert_eq!(grid.counter("failed"), 0, "a cancelled picture is not a failure");
    assert_eq!(grid.counter("ui_decodes"), 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// The editor behind the agent dispatcher, without a window.
struct Agent {
    app: App,
    inbox: Sender<Inbound>,
    next_id: u64,
}

impl Agent {
    fn new(project: &Path) -> Self {
        std::fs::create_dir_all(project.join("assets")).expect("assets dir");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        app.init_resource::<UndoStack>()
            .init_resource::<Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        app.register_type::<MeshSource>()
            .register_type::<regia_render::PointLight>();
        let open = level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded::<Inbound>();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.rate_limit_per_second = 10_000;
        app.world_mut().insert_resource(permissions);
        Self {
            app,
            inbox,
            next_id: 0,
        }
    }

    fn try_call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        let request = Request {
            jsonrpc: "2.0".into(),
            id: Some(json!(self.next_id)),
            method: method.into(),
            params,
        };
        self.inbox.send(Inbound { request, reply }).expect("inbox open");
        self.app.update();
        let response = answer
            .try_recv()
            .expect("the dispatcher answers within the frame");
        match (response.result, response.error) {
            (_, Some(error)) => Err(error),
            (Some(value), None) => Ok(value),
            (None, None) => panic!("{method}: empty response"),
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        match self.try_call(method, params.clone()) {
            Ok(value) => value,
            Err(err) => panic!("{method} {params}: {err:?}"),
        }
    }

    /// Spawns a named entity with `content`.
    fn spawn(&mut self, name: &str, content: impl Bundle) -> u64 {
        let id = self.call("editor.spawn", json!({ "name": name }))["entity"]
            .as_u64()
            .expect("an entity id");
        self.app
            .world_mut()
            .entity_mut(Entity::from_bits(id))
            .insert(content);
        id
    }

    fn names(&self, ids: &[u64]) -> Vec<String> {
        ids.iter()
            .map(|id| {
                self.app
                    .world()
                    .get::<Name>(Entity::from_bits(*id))
                    .map(|name| name.as_str().to_string())
                    .unwrap_or_default()
            })
            .collect()
    }

    fn undo_depth(&self) -> usize {
        self.app.world().resource::<UndoStack>().undo_depth()
    }
}

/// DT15: the selection gets names from its meshes, materials and components, an entity with
/// nothing to name it after keeps its name, and one undo brings every old name back.
#[test]
fn auto_name_renames_the_selection_from_its_content_and_undoes_in_one_step() {
    let project = regia_test_utils::unique_temp_dir("auto_name_agent");
    let mut agent = Agent::new(&project);
    let crate_mesh = || MeshSource::new("assets/props/wooden_crate.glb", "assets/mat/oak.material.ron");
    let ids = [
        agent.spawn("Entity 1", crate_mesh()),
        agent.spawn("Entity 2", crate_mesh()),
        agent.spawn("Entity 3", MeshSource::new(MeshSource::BUILTIN_SPHERE, "")),
        agent.spawn(
            "Entity 4",
            MeshSource::new("", "assets/mat/red_brick.material.ron"),
        ),
        agent.spawn("Entity 5", regia_render::PointLight::default()),
        agent.spawn("Keep me", ()),
    ];
    let bystander = agent.spawn("Entity 7", crate_mesh());
    let old = agent.names(&ids);
    let new = [
        "wooden_crate",
        "wooden_crate 2",
        "Sphere",
        "red_brick",
        "Point Light",
        "Keep me",
    ];
    agent.call("editor.select", json!({ "entities": ids }));
    let depth = agent.undo_depth();

    // The preview only plans.
    let reply = agent.call("editor.outliner_auto_name", json!({ "preview": true }));
    let rows = reply["rows"].as_array().expect("rows");
    let planned: Vec<&str> = rows.iter().filter_map(|row| row["new"].as_str()).collect();
    assert_eq!(planned, new, "{reply}");
    let from: Vec<&Value> = rows.iter().map(|row| &row["from"]).collect();
    assert_eq!(
        from,
        [
            &json!("mesh"),
            &json!("mesh"),
            &json!("mesh"),
            &json!("material"),
            &json!("component"),
            &Value::Null
        ],
        "{reply}"
    );
    assert_eq!(reply["renamed"], 0, "{reply}");
    assert_eq!(agent.names(&ids), old, "a preview renames nothing");
    assert_eq!(agent.undo_depth(), depth);

    let reply = agent.call("editor.outliner_auto_name", json!({}));
    assert_eq!(reply["renamed"], 5, "{reply}");
    assert_eq!(reply["skipped"], 1, "{reply}");
    assert_eq!(agent.names(&ids), new);
    assert_eq!(agent.names(&[bystander]), ["Entity 7"], "not selected");
    assert_eq!(agent.undo_depth(), depth + 1, "one undo step");

    agent.call("editor.undo", json!({}));
    assert_eq!(agent.names(&ids), old, "one undo restores every name");
    assert_eq!(agent.undo_depth(), depth);
    agent.call("editor.redo", json!({}));
    assert_eq!(agent.names(&ids), new, "and one redo gives them back");

    // Named after its content already: nothing to do, and no empty undo step.
    let depth = agent.undo_depth();
    let reply = agent.call("editor.outliner_auto_name", json!({ "entities": ids }));
    assert_eq!(reply["renamed"], 0, "{reply}");
    assert_eq!(agent.undo_depth(), depth);

    let gone = agent.spawn("Gone", ());
    agent.app.world_mut().despawn(Entity::from_bits(gone));
    let error = agent
        .try_call("editor.outliner_auto_name", json!({ "entities": [ids[0], gone] }))
        .expect_err("a missing entity");
    assert_eq!(
        error.data.expect("error data")["hierarchy_error"],
        "hierarchy_entity_missing"
    );
    assert_eq!(agent.names(&ids), new, "a refused call renames nothing");
    let _ = std::fs::remove_dir_all(&project);
}
