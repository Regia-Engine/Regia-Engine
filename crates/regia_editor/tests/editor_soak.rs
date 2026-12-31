// SPDX-License-Identifier: MPL-2.0
//! The editor soak (ADR-11339, M18 "editor soaks"): one fixed input script, replayed for many
//! iterations over the editor shell, with a crash counter.
//!
//! The monkey test (`tests/monkey.rs`, ADR-3290) feeds random input from a seed. This test feeds
//! the same scripted editing session again and again, the way a long working day repeats the same
//! handful of edits: every built-in panel comes forward and draws, entities are created, selected
//! with a click in the Outliner, moved, duplicated, deleted with the Delete key, undone and redone
//! with Ctrl+Z / Ctrl+Y, renamed in place (F2, typing, Enter), played and stopped from the toolbar,
//! saved, and the window is resized. Each iteration then undoes back to where it started.
//!
//! The script is the `SCRIPT` table below: data, the same on every platform and every run. Each
//! iteration draws real egui frames through `EditorShell::ui` in the editor binary's per-frame
//! order (PIE requests, play and panel pumps, world update, UI, frame effects), like the monkey.
//!
//! Counters (the result line `editor-soak: result: crashes=C invariant_failures=I ...`):
//!
//! - **crashes**: steps that panicked. A crash does not end the soak: the iteration is abandoned,
//!   the editor is built again (a user restarting it) and the next iteration runs, so the counter
//!   counts every crash the script reaches, not only the first.
//! - **invariant failures**: after every step, every `Transform` / `GlobalTransform` of the edit
//!   and play worlds is finite, the undo and redo stacks are within `UNDO_CAP` and egui painted no
//!   ID clash warning; the script's `Count` steps hold (an edit that silently stopped working is a
//!   failure, not a quiet pass); a GUI target the script clicks is on screen. At the end of every
//!   iteration, undoing back to the start returns the scene snapshot to its starting text, the
//!   level saved from that restored scene is byte-identical to the first iteration's, and the edit
//!   world holds as many entities as after the first iteration (no growth per iteration).
//!
//! The test passes when both counters are 0. Gate run (no arguments): two planted-fault checks
//! first (a panic planted in iteration 0 of a 2-iteration run must count exactly one crash and
//! still finish iteration 1 clean; a NaN `Transform` planted the same way must count exactly one
//! invariant failure), then `GATE_ITERATIONS` iterations. The soak size is a release run:
//!
//! ```text
//! cargo test -p regia_editor --test editor_soak                          # gate size
//! cargo test -p regia_editor --release --test editor_soak -- --iterations 200
//! cargo test -p regia_editor --test editor_soak -- --iterations 3 --plant panic@1
//! REGIA_EDITOR_SOAK_ITERATIONS=50 cargo test -p regia_editor --release --test editor_soak
//! cargo xtask editor-soak                  # both M18 blocks: this soak and the monkey run
//! ```
//!
//! `--plant panic@I` / `nan@I` plants the fault into iteration `I` and passes only when exactly that
//! one failure is counted and every other iteration is clean.

use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::{Quat, Vec3};
use regia_editor::command::{EditorCommand, SpawnEntities, UNDO_CAP, UndoStack};
use regia_editor::editor_layout::{BUILT_IN_PANELS, LayoutRequest, LayoutRequests};
use regia_editor::pie::{PieRequest, PieSession, PlayMode};
use regia_editor::shell::{EditorShell, Panel};
use regia_scene::level::LEVEL_SETTINGS_PATH;
use regia_scene::prelude::{GlobalTransform, Name, Transform, snapshot_scene};
use regia_scene::spawn::SnapshotFilter;
use serde_json::Value;

/// Iterations of the gate run.
const GATE_ITERATIONS: u32 = 3;
/// The entities every editor instance starts with (`seed_scene`).
const SCENE_NAMES: &[&str] = &["Base Rock", "Base Tree"];
/// Where the script saves the level (project-relative).
const SOAK_LEVEL: &str = "assets/levels/soak.level.ron";
/// Where the end-of-iteration check saves the restored level (project-relative).
const RESTORED_LEVEL: &str = "assets/levels/soak-restored.level.ron";

// ------------------------------------------------------------------------------------------------
// The script
// ------------------------------------------------------------------------------------------------

/// One step of the fixed input script.
#[derive(Debug, Clone, Copy)]
enum Step {
    /// The window's new size.
    Resize(f32, f32),
    /// Every built-in panel comes forward (Window ▸ panel) and draws twice.
    OpenAll,
    /// One panel comes forward and draws.
    Open(Panel),
    /// An `editor.*` agent method through the installed agent extension. `"$x"` in `params` (with
    /// the quotes) becomes the entity id bound to `x`; `bind` keeps the reply's `entity` as `x`.
    Call {
        method: &'static str,
        params: &'static str,
        bind: Option<&'static str>,
    },
    /// A primary click on the painted label containing `text` inside `panel`'s body.
    Click { panel: Panel, text: &'static str },
    /// A key press and release with the pointer over `panel`'s body.
    Key {
        panel: Panel,
        key: egui::Key,
        modifiers: egui::Modifiers,
    },
    /// Typed text (to whatever has keyboard focus).
    Type(&'static str),
    /// The toolbar button with this exact accessible name (`▶ Play`, `⏹ Stop`).
    Toolbar(&'static str),
    /// Frames with no input.
    Frames(u32),
    /// The scene holds exactly `count` entities whose name starts with `prefix`.
    Count { prefix: &'static str, count: usize },
    /// The editor's selection holds only the entity bound to `bind` (and it is primary).
    ExpectSelected(&'static str),
    /// The entity bound to `bind` has a `Transform` whose translation matches `translation`.
    ExpectTranslation {
        bind: &'static str,
        translation: [f32; 3],
    },
    /// Play in editor is (or is not) running.
    ExpectPlaying(bool),
    /// Where a planted fault goes (nothing unless `--plant` names this iteration).
    Plant,
}

const NONE: egui::Modifiers = egui::Modifiers::NONE;
const CTRL: egui::Modifiers = egui::Modifiers::COMMAND;

/// One iteration: a short editing session. Every iteration runs exactly these steps.
const SCRIPT: &[Step] = &[
    Step::Resize(1280.0, 800.0),
    Step::OpenAll,
    Step::Open(Panel::Viewport),
    // Create two entities, the second under the first.
    Step::Call {
        method: "editor.spawn",
        params: r#"{"name":"Soak Rock","translation":[1.0,0.5,-2.0]}"#,
        bind: Some("rock"),
    },
    Step::Call {
        method: "editor.spawn",
        params: r#"{"name":"Soak Lamp","translation":[0.0,2.0,0.0],"parent":"$rock"}"#,
        bind: Some("lamp"),
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 1,
    },
    Step::Count {
        prefix: "Soak Lamp",
        count: 1,
    },
    // Select the rock with a click on its Outliner row, look at it in the Inspector.
    Step::Open(Panel::Outliner),
    Step::Click {
        panel: Panel::Outliner,
        text: "Soak Rock",
    },
    Step::ExpectSelected("rock"),
    Step::Open(Panel::Inspector),
    Step::Frames(2),
    // Move, turn and scale it (the gizmo's edit), frame it, cycle the gizmo modes.
    Step::Call {
        method: "editor.set_transform",
        params: r#"{"entity":"$rock","translation":[3.0,0.5,-2.0],"rotation":[0.0,0.38268343,0.0,0.9238795],"scale":[2.0,2.0,2.0]}"#,
        bind: None,
    },
    Step::ExpectTranslation {
        bind: "rock",
        translation: [3.0, 0.5, -2.0],
    },
    Step::Open(Panel::Viewport),
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::F,
        modifiers: NONE,
    },
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::E,
        modifiers: NONE,
    },
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::R,
        modifiers: NONE,
    },
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::W,
        modifiers: NONE,
    },
    // Duplicate it (with its child), then delete the copy from the Outliner with the Delete key.
    Step::Call {
        method: "editor.duplicate",
        params: r#"{"entity":"$rock","offset":[0.0,0.0,4.0]}"#,
        bind: Some("copy"),
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 2,
    },
    Step::Call {
        method: "editor.select",
        params: r#"{"entities":["$copy"]}"#,
        bind: None,
    },
    Step::Open(Panel::Outliner),
    Step::Key {
        panel: Panel::Outliner,
        key: egui::Key::Delete,
        modifiers: NONE,
    },
    Step::Frames(2),
    Step::Count {
        prefix: "Soak Rock",
        count: 1,
    },
    // Undo and redo the delete with the keyboard, then through the agent methods.
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::Z,
        modifiers: CTRL,
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 2,
    },
    Step::Key {
        panel: Panel::Viewport,
        key: egui::Key::Y,
        modifiers: CTRL,
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 1,
    },
    Step::Call {
        method: "editor.undo",
        params: "{}",
        bind: None,
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 2,
    },
    Step::Call {
        method: "editor.redo",
        params: "{}",
        bind: None,
    },
    Step::Count {
        prefix: "Soak Rock",
        count: 1,
    },
    Step::Count {
        prefix: "Soak Lamp",
        count: 1,
    },
    // Rename the lamp in place: select it, F2, replace the text, Enter.
    Step::Call {
        method: "editor.select",
        params: r#"{"entities":["$lamp"]}"#,
        bind: None,
    },
    Step::Open(Panel::Outliner),
    Step::Key {
        panel: Panel::Outliner,
        key: egui::Key::F2,
        modifiers: NONE,
    },
    Step::Key {
        panel: Panel::Outliner,
        key: egui::Key::A,
        modifiers: CTRL,
    },
    Step::Type("Soak Lamp Renamed"),
    Step::Key {
        panel: Panel::Outliner,
        key: egui::Key::Enter,
        modifiers: NONE,
    },
    Step::Frames(2),
    Step::Count {
        prefix: "Soak Lamp Renamed",
        count: 1,
    },
    Step::Plant,
    // Play for half a second from the toolbar, then stop.
    Step::Toolbar("▶ Play"),
    Step::ExpectPlaying(true),
    Step::Frames(30),
    Step::Toolbar("⏹ Stop"),
    Step::ExpectPlaying(false),
    Step::Count {
        prefix: "Soak Lamp Renamed",
        count: 1,
    },
    // Save, then a small window and back.
    Step::Call {
        method: "editor.save_level",
        params: r#"{"path":"assets/levels/soak.level.ron"}"#,
        bind: None,
    },
    Step::Resize(640.0, 480.0),
    Step::Frames(2),
    Step::Resize(1280.0, 800.0),
    Step::Frames(2),
];

// ------------------------------------------------------------------------------------------------
// Arguments
// ------------------------------------------------------------------------------------------------

/// What to run.
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    iterations: u32,
    /// Whether the planted-fault checks run first (the default gate run only).
    gate: bool,
    plant: Option<Plant>,
}

/// A fault planted at the script's `Plant` step of one iteration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plant {
    kind: PlantKind,
    iteration: u32,
}

/// What a [`Plant`] breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlantKind {
    /// The step panics.
    Panic,
    /// The step writes a NaN translation into a scene entity's `Transform`.
    NonFinite,
}

impl Plant {
    /// `panic@1` / `nan@1`.
    fn parse(text: &str) -> Result<Self, String> {
        let (kind, iteration) = text
            .split_once('@')
            .ok_or_else(|| format!("--plant {text}: expected panic@ITERATION or nan@ITERATION"))?;
        let kind = match kind {
            "panic" => PlantKind::Panic,
            "nan" => PlantKind::NonFinite,
            other => return Err(format!("--plant {other}: expected panic or nan")),
        };
        let iteration = iteration
            .parse()
            .map_err(|_| format!("--plant {text}: {iteration} is not an iteration"))?;
        Ok(Self { kind, iteration })
    }
}

/// Reads `--iterations N`, `--plant KIND@I` and `REGIA_EDITOR_SOAK_ITERATIONS`. Flags libtest would
/// take are ignored; a filter that does not name this test skips it (`None`).
fn plan(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Option<Plan>, String> {
    let mut iterations: Option<u32> = None;
    let mut plant = None;
    let mut filtered_out = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let mut value = |name: &str| {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "--iterations" => {
                let text = value("--iterations")?;
                iterations = Some(
                    text.parse()
                        .map_err(|_| format!("--iterations {text}: not a count"))?,
                );
            }
            "--plant" => plant = Some(Plant::parse(&value("--plant")?)?),
            "--list" => {
                println!("editor_soak: test");
                return Ok(None);
            }
            other if other.starts_with('-') => {}
            filter => filtered_out |= !"editor_soak".contains(filter),
        }
    }
    if filtered_out {
        return Ok(None);
    }
    if iterations.is_none()
        && let Some(text) = env("REGIA_EDITOR_SOAK_ITERATIONS")
    {
        iterations = Some(
            text.parse()
                .map_err(|_| format!("REGIA_EDITOR_SOAK_ITERATIONS={text}: not a count"))?,
        );
    }
    let gate = iterations.is_none() && plant.is_none();
    let iterations = iterations.unwrap_or(GATE_ITERATIONS);
    if iterations == 0 {
        return Err("--iterations 0: nothing to soak".into());
    }
    if let Some(plant) = plant
        && plant.iteration >= iterations
    {
        return Err(format!(
            "--plant at iteration {} but the run has {iterations} iteration(s)",
            plant.iteration
        ));
    }
    Ok(Some(Plan {
        iterations,
        gate,
        plant,
    }))
}

// ------------------------------------------------------------------------------------------------
// Counters
// ------------------------------------------------------------------------------------------------

/// What a failure was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    /// A step panicked (or building the editor did).
    Crash,
    /// A check failed.
    Invariant,
}

/// One counted failure.
#[derive(Debug, Clone)]
struct Failure {
    kind: FailureKind,
    iteration: u32,
    /// The script step index (`None`: building the editor or the end-of-iteration check).
    step: Option<usize>,
    message: String,
}

/// The soak's counters and its failures.
#[derive(Debug, Default)]
struct Outcome {
    iterations_run: u32,
    iterations_clean: u32,
    steps: u64,
    frames: u64,
    restarts: u32,
    calls: BTreeMap<&'static str, u32>,
    failures: Vec<Failure>,
}

impl Outcome {
    fn crashes(&self) -> usize {
        self.failures
            .iter()
            .filter(|f| f.kind == FailureKind::Crash)
            .count()
    }

    fn invariant_failures(&self) -> usize {
        self.failures
            .iter()
            .filter(|f| f.kind == FailureKind::Invariant)
            .count()
    }

    /// The machine-readable result line (`cargo xtask editor-soak` reads it).
    fn result_line(&self) -> String {
        format!(
            "editor-soak: result: crashes={} invariant_failures={} iterations={} clean={} steps={} frames={} restarts={}",
            self.crashes(),
            self.invariant_failures(),
            self.iterations_run,
            self.iterations_clean,
            self.steps,
            self.frames,
            self.restarts
        )
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic payload".to_owned())
}

// ------------------------------------------------------------------------------------------------
// The editor under the script
// ------------------------------------------------------------------------------------------------

/// A text label the last frame painted, with its screen rectangle.
#[derive(Debug, Clone)]
struct Label {
    text: String,
    rect: egui::Rect,
}

struct Soak {
    app: App,
    shell: EditorShell,
    ctx: egui::Context,
    session: Option<PieSession>,
    screen: egui::Vec2,
    time: f64,
    pointer: egui::Pos2,
    labels: Vec<Label>,
    /// The named widgets of the last frame drawn with AccessKit on (see [`Soak::named_center`]).
    named: Vec<Label>,
    id_clashes: Vec<String>,
    bound: BTreeMap<&'static str, u64>,
    frames: u64,
    root: PathBuf,
    config: PathBuf,
}

/// The edit world the editor binary builds (`main.rs` `edit_app`), without the parts that start
/// threads or sockets (agent server, asset server, extension discovery, SpaceMouse). The same
/// world the monkey drives.
fn edit_app(root: &Path, config: &Path) -> Result<App, String> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.world_mut()
        .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(config));
    regia_editor::editor_prefs::load_prefs(app.world_mut());
    regia_editor::editor_keymap::load_keymap(app.world_mut());
    regia_editor::quit::install(&mut app);
    app.init_resource::<regia_render::RuntimeRenderer>()
        .init_resource::<regia_render::ExtractedFrame>();
    app.world_mut().spawn(regia_platform::PrimaryWindow);
    app.init_resource::<regia_render::ScreenshotRequests>()
        .init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<regia_editor::pie::PieRequests>()
        .init_resource::<regia_editor::pie::PieStatus>()
        .init_resource::<regia_editor::pie_net::PieNet>()
        .init_resource::<regia_editor::prefab_edit::PrefabEditMode>()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.register_type::<regia_framework::camera::CameraRig>()
        .register_type::<regia_framework::camera::CameraMode>()
        .register_type::<regia_framework::camera::ThirdPerson>()
        .register_type::<regia_framework::camera::Overhead>()
        .register_type::<regia_framework::camera::FirstPerson>()
        .register_type::<regia_framework::camera::Free>()
        .register_type::<regia_framework::camera::ChaseCamera>()
        .register_type::<regia_render::Primitive>()
        .register_type::<regia_ai::smart_object::SmartObject>()
        .register_type::<regia_ai::smart_object::SmartObjectSlot>()
        .init_resource::<regia_editor::state_tree_panel::StateTreePanel>()
        .init_resource::<regia_editor::smart_object_panel::SmartObjectPanel>()
        .init_resource::<regia_editor::camera_panel::CameraPanel>();
    app.add_plugins(regia_framework::camera::load::CameraAssetsPlugin);
    regia_editor::lightmap_panel::install_level_lightmaps(&mut app);
    app.world_mut()
        .resource_mut::<regia_framework::camera::director::CameraHooks>()
        .accept_any_name();
    regia_editor::project::open_project(app.world_mut(), root)
        .map_err(|err| format!("the soak project did not open: {err}"))?;
    app.insert_resource(regia_procgen::world::ProcGenSettings {
        editor: true,
        source: regia_procgen::world::ProcGraphSource::Dir(root.to_path_buf()),
        ..regia_procgen::world::ProcGenSettings::default()
    });
    app.add_plugins(regia_procgen::ProcGenPlugin);
    regia_editor::agent_ext::install(app.world_mut());
    app.finish_plugins();
    app.update();
    regia_editor::visibility::mark_internal_entities(app.world_mut());
    Ok(app)
}

/// A project with a level and a code-editor setting that names no real program.
fn soak_project() -> Result<(PathBuf, PathBuf), String> {
    let root = regia_test_utils::unique_temp_dir("editor-soak");
    let config = regia_test_utils::unique_temp_dir("editor-soak-config");
    let write = |path: PathBuf, text: &str| -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    write(
        root.join("Regia.toml"),
        "[project]\nname = \"Soak\"\nid = \"com.example.soak\"\n",
    )?;
    write(
        root.join("assets/levels/main.level.ron"),
        "( format_version: 1, entities: [] )",
    )?;
    write(
        root.join(".regia/agent.toml"),
        "[editor]\ncode_editor = [\"regia-soak-no-such-editor\", \"{file}\"]\n",
    )?;
    write(
        config.join(regia_editor::editor_prefs::PREFS_FILE),
        "(\n    format_version: 1,\n    values: {\n        \"code.editor_command\": Text(\"regia-soak-no-such-editor {file}\"),\n        \"layout.save_on_exit\": Bool(false),\n    },\n)",
    )?;
    Ok((root, config))
}

/// Two entities through the editor's undoable spawn path, then the stack is sealed so no
/// iteration undoes them.
fn seed_scene(world: &mut World) -> Result<(), String> {
    for (i, name) in SCENE_NAMES.iter().copied().enumerate() {
        let transform = Transform {
            translation: Vec3::new(i as f32 * 2.0 - 1.0, 0.5, -1.0),
            rotation: Quat::from_rotation_y(i as f32 * 0.5),
            scale: Vec3::ONE,
        };
        let mut command = SpawnEntities::new_entity(world, Guid::new_random(), name, transform)
            .map_err(|e| format!("seed spawn {name}: {e}"))?;
        command.apply(world);
        world
            .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
            .push(Box::new(command));
    }
    // Save-time ordering metadata belongs to the sealed scene, not to the scripted edits.
    let level = world.resource::<regia_editor::level_io::OpenLevel>().id;
    regia_editor::outliner_columns::stamp_creation_ordinals(world, level);
    world.resource_mut::<UndoStack>().seal();
    Ok(())
}

/// The level snapshot `editor.save_level` and PIE use, as text.
fn scene_text(world: &mut World) -> Result<String, String> {
    let filter = SnapshotFilter {
        level: None,
        resources: vec![LEVEL_SETTINGS_PATH.to_string()],
    };
    snapshot_scene(world, &filter)
        .map_err(|e| format!("snapshot failed: {e}"))?
        .to_ron_string()
        .map_err(|e| format!("snapshot does not serialize: {e}"))
}

/// The first line where `a` and `b` differ, for the failure report.
fn first_difference(a: &str, b: &str) -> String {
    for (i, (la, lb)) in a.lines().zip(b.lines()).enumerate() {
        if la != lb {
            return format!("line {}: before `{}`, after `{}`", i + 1, la.trim(), lb.trim());
        }
    }
    format!("lengths {} and {} lines", a.lines().count(), b.lines().count())
}

/// The non-finite transforms of `world`.
fn bad_transforms(world: &mut World, which: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let mut local = world.query::<(Entity, &Transform)>();
    for (entity, t) in local.iter(world) {
        if !(t.translation.is_finite() && t.rotation.is_finite() && t.scale.is_finite()) {
            bad.push(format!("{which} {entity:?} Transform {t:?}"));
        }
    }
    let mut global = world.query::<(Entity, &GlobalTransform)>();
    for (entity, g) in global.iter(world) {
        if !g.0.is_finite() {
            bad.push(format!("{which} {entity:?} GlobalTransform {:?}", g.0));
        }
    }
    bad
}

/// The widgets of an AccessKit tree update with an accessible name and bounds, as labels at their
/// bounds (in points: these harnesses run at one pixel per point).
fn collect_named(update: &egui::accesskit::TreeUpdate, named: &mut Vec<Label>) {
    for (_, node) in &update.nodes {
        let (Some(name), Some(b)) = (node.label(), node.bounds()) else {
            continue;
        };
        let rect = egui::Rect::from_min_max(
            egui::pos2(b.x0 as f32, b.y0 as f32),
            egui::pos2(b.x1 as f32, b.y1 as f32),
        );
        if rect.is_positive() {
            named.push(Label {
                text: name.to_owned(),
                rect,
            });
        }
    }
}

/// Collects the painted text labels and the ID clash warnings of a frame's shapes.
fn collect_shapes(shapes: &[egui::epaint::ClippedShape], labels: &mut Vec<Label>, clashes: &mut Vec<String>) {
    fn walk(
        shape: &egui::epaint::Shape,
        clip: egui::Rect,
        labels: &mut Vec<Label>,
        clashes: &mut Vec<String>,
    ) {
        match shape {
            egui::epaint::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, clip, labels, clashes);
                }
            }
            egui::epaint::Shape::Text(text) => {
                let string = text.galley.text().to_owned();
                if string.contains(" use of ") && string.contains(" ID ") {
                    clashes.push(string);
                    return;
                }
                let rect = text.visual_bounding_rect().intersect(clip);
                if rect.is_positive() && !string.trim().is_empty() {
                    labels.push(Label { text: string, rect });
                }
            }
            _ => {}
        }
    }
    for clipped in shapes {
        walk(&clipped.shape, clipped.clip_rect, labels, clashes);
    }
}

fn key_event(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    }
}

fn button_event(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: NONE,
    }
}

/// Replaces each `"$name"` (with its quotes) in `params` by the bound entity id.
fn bind_params(params: &str, bound: &BTreeMap<&'static str, u64>) -> Result<Value, String> {
    let mut text = params.to_owned();
    for (name, id) in bound {
        text = text.replace(&format!("\"${name}\""), &id.to_string());
    }
    if let Some(at) = text.find("\"$") {
        return Err(format!("unbound variable in params at byte {at}: {params}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("params {params}: {e}"))
}

impl Soak {
    fn new() -> Result<Self, String> {
        let (root, config) = soak_project()?;
        let mut app = edit_app(&root, &config)?;
        seed_scene(app.world_mut())?;
        let shell = EditorShell::new(None, Some(root.clone()));
        let ctx = egui::Context::default();
        ctx.options_mut(|o| o.warn_on_id_clash = true);
        let mut soak = Self {
            app,
            shell,
            ctx,
            session: None,
            screen: egui::vec2(1280.0, 800.0),
            time: 0.0,
            pointer: egui::Pos2::ZERO,
            labels: Vec::new(),
            named: Vec::new(),
            id_clashes: Vec::new(),
            bound: BTreeMap::new(),
            frames: 0,
            root,
            config,
        };
        for panel in BUILT_IN_PANELS {
            LayoutRequests::push(soak.app.world_mut(), LayoutRequest::Open(*panel));
        }
        LayoutRequests::push(soak.app.world_mut(), LayoutRequest::Open(Panel::Viewport));
        soak.frames(2, Vec::new());
        Ok(soak)
    }

    /// One frame in the editor binary's order: PIE requests, play and panel pumps, the edit world's
    /// update, then the UI with `events` and the shell's frame effects.
    fn frame(&mut self, events: Vec<egui::Event>) {
        let _span = tracing::trace_span!("editor_soak.frame", frame = self.frames).entered();
        let Self {
            app, shell, session, ..
        } = self;
        let requests = std::mem::take(
            &mut app
                .world_mut()
                .resource_mut::<regia_editor::pie::PieRequests>()
                .queue,
        );
        for request in requests {
            let toast = regia_editor::pie::apply_request(app.world_mut(), session, request, None);
            shell.set_toast(toast);
        }
        regia_editor::pie_worlds::pump(app.world_mut(), session.as_mut());
        if let Some(running) = session.as_mut()
            && let Some(panic) = running.frame()
        {
            shell.set_toast(format!("play stopped by a panic: {panic}"));
            if let Some(stopped) = session.take() {
                regia_editor::pie::stop_play(stopped);
            }
        }
        regia_editor::pie::sync_status(app.world_mut(), session.as_ref());
        let paused = session.as_ref().is_some_and(|s| s.mode == PlayMode::Paused);
        regia_editor::pie_net::sync_with_play(app.world_mut(), session.is_some());
        regia_editor::pie_net::step_frame(app.world_mut(), paused);
        regia_editor::abilities_panel::pump(app.world_mut(), session.as_mut());
        regia_editor::audio_mixer_panel::pump(app.world_mut(), session.as_mut());
        regia_editor::xr_simulator::pump(app.world_mut(), session.as_mut());
        regia_editor::tests_panel::pump(app.world_mut(), session.as_mut());
        regia_editor::state_tree_panel::pump(app.world_mut(), session.as_mut());
        regia_editor::bt_editor::pump(app.world_mut(), session.as_mut());
        regia_editor::smart_object_panel::pump(app.world_mut(), session.as_mut());
        regia_editor::camera_panel::pump(app.world_mut(), session.as_mut());
        app.update();
        if let Some(mut quit) = app
            .world_mut()
            .get_resource_mut::<regia_editor::quit::EditorQuit>()
        {
            let _ = quit.take();
        }

        self.time += 1.0 / 60.0;
        let mut events = events;
        let held = events.iter().rev().find_map(|e| match e {
            egui::Event::Key { modifiers, .. } | egui::Event::PointerButton { modifiers, .. } => {
                Some(*modifiers)
            }
            _ => None,
        });
        if let Some(held) = held {
            events.insert(0, egui::Event::ModifiersChanged(held));
        }
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen)),
            time: Some(self.time),
            predicted_dt: 1.0 / 60.0,
            events,
            focused: true,
            ..Default::default()
        };
        let Self {
            app,
            shell,
            ctx,
            session,
            ..
        } = self;
        let world = app.world_mut();
        let mut play = session.as_mut().map(|s| s.app.world_mut());
        regia_editor::asset_watch::pump_asset_watch(world, play.as_deref_mut());
        let mut output = ctx.run_ui(raw, |ui| shell.ui(ui, world, play.as_deref_mut()));
        shell.frame_effects(ctx, world);
        let _ = shell.take_close_decision();
        output.textures_delta.clear();
        self.labels.clear();
        let mut clashes = Vec::new();
        collect_shapes(&output.shapes, &mut self.labels, &mut clashes);
        self.id_clashes.extend(clashes);
        self.named.clear();
        if let Some(update) = output.platform_output.accesskit_update.take() {
            collect_named(&update, &mut self.named);
        }
        self.frames += 1;
    }

    fn frames(&mut self, count: u32, events: Vec<egui::Event>) {
        let mut pending = events;
        for _ in 0..count {
            self.frame(std::mem::take(&mut pending));
        }
    }

    /// The center of the widget whose accessible name is `name`, from one frame drawn with
    /// AccessKit on. The toolbar draws a line icon in place of a registry label's leading symbol
    /// (and only the icon for some buttons), so its buttons are found by the accessible name,
    /// which keeps the full registry label, not by a painted text run.
    fn named_center(&mut self, name: &str) -> Option<egui::Pos2> {
        self.ctx.enable_accesskit();
        self.frames(1, Vec::new());
        self.ctx.disable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen);
        self.named
            .iter()
            .find(|l| l.text == name && screen.contains(l.rect.center()))
            .map(|l| l.rect.center())
    }

    /// `panel`'s body, bringing the panel forward first when it is hidden.
    fn body(&mut self, panel: Panel) -> Result<egui::Rect, String> {
        if self.shell.panel_area(panel).is_none_or(|a| !a.active) {
            LayoutRequests::push(self.app.world_mut(), LayoutRequest::Open(panel));
            self.frames(1, Vec::new());
        }
        self.shell
            .panel_area(panel)
            .filter(|a| a.active && a.body.is_positive())
            .map(|a| a.body)
            .ok_or_else(|| format!("{} has no body on screen", panel.title()))
    }

    fn click(&mut self, pos: egui::Pos2) {
        self.pointer = pos;
        self.frames(1, vec![egui::Event::PointerMoved(pos)]);
        self.frames(1, vec![button_event(pos, true)]);
        self.frames(1, vec![button_event(pos, false)]);
    }

    fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        self.frames(1, vec![key_event(key, true, modifiers)]);
        self.frames(
            1,
            vec![
                key_event(key, false, modifiers),
                egui::Event::ModifiersChanged(NONE),
            ],
        );
    }

    /// Entities of the edit world whose name starts with `prefix`.
    fn count_named(&mut self, prefix: &str) -> usize {
        let world = self.app.world_mut();
        let mut query = world.query::<&Name>();
        query
            .iter(world)
            .filter(|n| n.as_str().starts_with(prefix))
            .count()
    }

    /// Calls an agent method of the installed extension.
    fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        let world = self.app.world_mut();
        let handler = world
            .get_resource::<regia_agent::extension::AgentExtension>()
            .and_then(|ext| ext.method(method).map(|(_, handler)| handler))
            .ok_or_else(|| format!("{method} is not registered"))?;
        handler(world, params).map_err(|e| format!("{method} answered an error: {e:?}"))
    }

    /// Runs one script step. `Err` is an invariant failure (a missing target, a count step that
    /// does not hold, a method error); a panic propagates to the caller's counter.
    fn run_step(
        &mut self,
        step: Step,
        plant: Option<PlantKind>,
        calls: &mut BTreeMap<&'static str, u32>,
    ) -> Result<(), String> {
        match step {
            Step::Resize(w, h) => {
                self.screen = egui::vec2(w, h);
                self.frames(2, Vec::new());
            }
            Step::OpenAll => {
                for panel in BUILT_IN_PANELS {
                    LayoutRequests::push(self.app.world_mut(), LayoutRequest::Open(*panel));
                    self.frames(2, Vec::new());
                    if self.shell.panel_area(*panel).is_none_or(|a| !a.active) {
                        return Err(format!("{} did not come forward", panel.title()));
                    }
                }
            }
            Step::Open(panel) => {
                LayoutRequests::push(self.app.world_mut(), LayoutRequest::Open(panel));
                self.frames(1, Vec::new());
            }
            Step::Call { method, params, bind } => {
                let params = bind_params(params, &self.bound)?;
                let reply = self.call(method, &params)?;
                *calls.entry(method).or_default() += 1;
                if let Some(name) = bind {
                    let id = reply
                        .get("entity")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| format!("{method} reply has no entity to bind: {reply}"))?;
                    self.bound.insert(name, id);
                }
                self.frames(1, Vec::new());
            }
            Step::Click { panel, text } => {
                let body = self.body(panel)?;
                let pos = self
                    .labels
                    .iter()
                    .filter(|l| body.contains(l.rect.center()) && l.text.contains(text))
                    .map(|l| l.rect.center())
                    .next()
                    .ok_or_else(|| format!("no label {text:?} in {}", panel.title()))?;
                self.click(pos);
            }
            Step::Key {
                panel,
                key,
                modifiers,
            } => {
                let body = self.body(panel)?;
                if !body.contains(self.pointer) {
                    self.pointer = body.center();
                    self.frames(1, vec![egui::Event::PointerMoved(self.pointer)]);
                }
                self.key(key, modifiers);
            }
            Step::Type(text) => self.frames(1, vec![egui::Event::Text(text.to_owned())]),
            Step::Toolbar(label) => {
                let pos = self
                    .named_center(label)
                    .ok_or_else(|| format!("toolbar button {label:?} not on screen"))?;
                self.click(pos);
                self.frames(2, Vec::new());
            }
            Step::Frames(count) => self.frames(count, Vec::new()),
            Step::Count { prefix, count } => {
                let found = self.count_named(prefix);
                if found != count {
                    return Err(format!(
                        "expected {count} entities named {prefix:?}..., found {found}"
                    ));
                }
            }
            Step::ExpectSelected(bind) => {
                let id = *self
                    .bound
                    .get(bind)
                    .ok_or_else(|| format!("unbound entity {bind:?} for selection check"))?;
                let entity = Entity::try_from_bits(id)
                    .ok_or_else(|| format!("invalid entity bits {id} for {bind:?}"))?;
                let selection = self.app.world().resource::<regia_editor::selection::Selection>();
                if selection.entities() != [entity] || selection.primary() != Some(entity) {
                    return Err(format!(
                        "expected selection to be [{bind} ({entity:?})], found {:?} (primary {:?})",
                        selection.entities(),
                        selection.primary()
                    ));
                }
            }
            Step::ExpectTranslation { bind, translation } => {
                let id = *self
                    .bound
                    .get(bind)
                    .ok_or_else(|| format!("unbound entity {bind:?} for transform check"))?;
                let entity = Entity::try_from_bits(id)
                    .ok_or_else(|| format!("invalid entity bits {id} for {bind:?}"))?;
                let actual = self
                    .app
                    .world()
                    .get::<Transform>(entity)
                    .map(|t| t.translation)
                    .ok_or_else(|| format!("{bind} ({entity:?}) has no Transform"))?;
                let expected = Vec3::from_array(translation);
                let delta = (actual - expected).length();
                if !(delta.is_finite() && delta <= 1e-5) {
                    return Err(format!(
                        "expected {bind} ({entity:?}) translation {expected:?}, found {actual:?}"
                    ));
                }
            }
            Step::ExpectPlaying(playing) => {
                if self.session.is_some() != playing {
                    return Err(format!(
                        "expected play in editor to be {}",
                        if playing { "running" } else { "stopped" }
                    ));
                }
            }
            Step::Plant => match plant {
                None => {}
                Some(PlantKind::Panic) => panic!("planted panic in the editor soak"),
                Some(PlantKind::NonFinite) => {
                    let id = self.bound.get("rock").copied().unwrap_or_default();
                    let world = self.app.world_mut();
                    if let Some(entity) = Entity::try_from_bits(id)
                        && let Some(mut transform) = world.get_mut::<Transform>(entity)
                    {
                        transform.translation.x = f32::NAN;
                    }
                }
            },
        }
        Ok(())
    }

    /// The per-step checks.
    fn check(&mut self) -> Result<(), String> {
        let mut bad = bad_transforms(self.app.world_mut(), "edit");
        if let Some(session) = self.session.as_mut() {
            bad.extend(bad_transforms(session.app.world_mut(), "play"));
        }
        if !bad.is_empty() {
            return Err(format!("non-finite transform: {}", bad.join("; ")));
        }
        let stack = self.app.world().resource::<UndoStack>();
        if stack.undo_depth() > UNDO_CAP || stack.redo_depth() > UNDO_CAP {
            return Err(format!(
                "undo stack over its cap {UNDO_CAP}: undo {} redo {}",
                stack.undo_depth(),
                stack.redo_depth()
            ));
        }
        if !self.id_clashes.is_empty() {
            let mut clashes = std::mem::take(&mut self.id_clashes);
            clashes.sort();
            clashes.dedup();
            return Err(format!("egui ID clash: {}", clashes.join("; ")));
        }
        Ok(())
    }

    /// Stops play, lets go of the pointer and keyboard focus.
    fn settle(&mut self) {
        if self.session.is_some() {
            self.app
                .world_mut()
                .resource_mut::<regia_editor::pie::PieRequests>()
                .push(PieRequest::Stop);
        }
        self.frames(1, vec![key_event(egui::Key::Escape, true, NONE)]);
        self.frames(
            2,
            vec![
                key_event(egui::Key::Escape, false, NONE),
                egui::Event::PointerGone,
            ],
        );
    }

    /// Undoes back to `depth`; returns how many entries were undone.
    fn undo_to(&mut self, depth: usize) -> u32 {
        let mut undone = 0;
        while self.app.world().resource::<UndoStack>().undo_depth() > depth {
            if !regia_editor::command::undo_world(self.app.world_mut()) {
                break;
            }
            undone += 1;
            self.frames(1, Vec::new());
        }
        undone
    }

    /// Saves the open level to `path` (project-relative) and reads the bytes back.
    fn saved_level(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let params = serde_json::json!({ "path": path });
        self.call("editor.save_level", &params)?;
        std::fs::read(self.root.join(path)).map_err(|e| format!("{path}: {e}"))
    }

    /// Closes the editor, drains autosave writes, removes its project and configuration folders,
    /// and fails if any autosave job remained in flight or either folder still exists.
    ///
    /// `editor.save_level` queues version-history copies on the detached `regia-autosave`
    /// thread, which creates its folders as it writes. The queue is drained and the editor
    /// dropped before the folders go, so no late write recreates the project after removal
    /// (a leftover folder seen on macOS, resume 5 of the lane).
    fn cleanup(self) -> Result<(), String> {
        let Self {
            mut app,
            shell,
            ctx,
            session,
            root,
            config,
            ..
        } = self;
        if let Some(session) = session {
            regia_editor::pie::stop_play(session);
        }
        let _ = regia_editor::doc_autosave::flush(app.world_mut(), std::time::Duration::from_secs(10));
        let in_flight = app
            .world()
            .get_resource::<regia_editor::doc_autosave::AutosaveState>()
            .map_or(0, |state| state.worker.in_flight());
        drop(shell);
        drop(ctx);
        drop(app);
        finalize_cleanup(in_flight, &root, &config)
    }
}

/// Checks that no autosave jobs remained in flight, removes `root` and `config`, and fails if
/// removal errored (other than `NotFound`) or either path still exists.
fn finalize_cleanup(in_flight: u64, root: &Path, config: &Path) -> Result<(), String> {
    let mut problems = Vec::new();
    if in_flight > 0 {
        problems.push(format!(
            "autosave worker still had {in_flight} job(s) in flight after flush"
        ));
    }
    for (label, path) in [("project", root), ("config", config)] {
        if let Err(err) = std::fs::remove_dir_all(path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            problems.push(format!("cannot remove {label} {}: {err}", path.display()));
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => problems.push(format!(
                "{label} folder still exists after cleanup: {}",
                path.display()
            )),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => problems.push(format!(
                "cannot verify removal of {label} {}: {err}",
                path.display()
            )),
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("cleanup failed: {}", problems.join("; ")))
    }
}

/// Records a cleanup error as an invariant failure before the result line is printed.
fn record_cleanup(result: Result<(), String>, iteration: u32, outcome: &mut Outcome) {
    if let Err(message) = result {
        eprintln!("editor-soak: iteration {iteration} cleanup: INVARIANT {message}");
        outcome.failures.push(Failure {
            kind: FailureKind::Invariant,
            iteration,
            step: None,
            message,
        });
    }
}

/// What the end-of-iteration check compares against, from the first clean iteration of an editor
/// instance.
#[derive(Default)]
struct Baseline {
    restored_level: Option<Vec<u8>>,
    entities: Option<u32>,
}

/// One iteration: the script, then the undo-back and growth checks.
fn run_iteration(
    soak: &mut Soak,
    baseline: &mut Baseline,
    plant: Option<PlantKind>,
    outcome: &mut Outcome,
    iteration: u32,
) -> Result<(), Failure> {
    let fail = |kind, step, message| Failure {
        kind,
        iteration,
        step,
        message,
    };
    soak.settle();
    // A save gives every unnumbered entity of the open level its creation ordinal (ADR-12507), and
    // undo does not take that back: the ordinal is saved identity, not an edit. The baseline is the
    // scene as a save leaves it, so the undo-back compare below still covers every undoable change.
    let open_level = soak
        .app
        .world()
        .get_resource::<regia_editor::level_io::OpenLevel>()
        .map(|open| open.id);
    if let Some(level) = open_level {
        regia_editor::outliner_columns::stamp_creation_ordinals(soak.app.world_mut(), level);
    }
    let start_depth = soak.app.world().resource::<UndoStack>().undo_depth();
    let before =
        scene_text(soak.app.world_mut()).map_err(|message| fail(FailureKind::Invariant, None, message))?;
    soak.bound.clear();
    for (index, step) in SCRIPT.iter().copied().enumerate() {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            soak.run_step(step, plant, &mut outcome.calls)?;
            soak.check()
        }));
        outcome.steps += 1;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                return Err(fail(
                    FailureKind::Invariant,
                    Some(index),
                    format!("{step:?}: {message}"),
                ));
            }
            Err(payload) => {
                return Err(fail(
                    FailureKind::Crash,
                    Some(index),
                    format!("{step:?}: panic: {}", panic_text(&*payload)),
                ));
            }
        }
    }
    let end = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<(), String> {
        soak.settle();
        let undone = soak.undo_to(start_depth);
        soak.check()?;
        let after = scene_text(soak.app.world_mut())?;
        if before != after {
            return Err(format!(
                "undo back to the iteration's start ({undone} undos) did not restore the scene: {}",
                first_difference(&before, &after)
            ));
        }
        let restored = soak.saved_level(RESTORED_LEVEL)?;
        match &baseline.restored_level {
            None => baseline.restored_level = Some(restored),
            Some(first) if *first != restored => {
                return Err(format!(
                    "the level saved after undo differs from the first iteration's ({} and {} bytes): {}",
                    first.len(),
                    restored.len(),
                    first_difference(
                        &String::from_utf8_lossy(first),
                        &String::from_utf8_lossy(&restored)
                    )
                ));
            }
            Some(_) => {}
        }
        let entities = soak.app.world().entities().count_spawned();
        match baseline.entities {
            None => baseline.entities = Some(entities),
            Some(first) if entities != first => {
                return Err(format!(
                    "the edit world holds {entities} entities after the iteration, {first} after the first one"
                ));
            }
            Some(_) => {}
        }
        Ok(())
    }));
    match end {
        Ok(Ok(())) => Ok(()),
        Ok(Err(message)) => Err(fail(FailureKind::Invariant, None, message)),
        Err(payload) => Err(fail(
            FailureKind::Crash,
            None,
            format!("end-of-iteration check: panic: {}", panic_text(&*payload)),
        )),
    }
}

/// Builds the editor; a panic or an error is a counted crash.
fn build(iteration: u32) -> Result<Soak, Failure> {
    match std::panic::catch_unwind(Soak::new) {
        Ok(Ok(soak)) => Ok(soak),
        Ok(Err(message)) => Err(Failure {
            kind: FailureKind::Crash,
            iteration,
            step: None,
            message: format!("building the editor failed: {message}"),
        }),
        Err(payload) => Err(Failure {
            kind: FailureKind::Crash,
            iteration,
            step: None,
            message: format!("building the editor panicked: {}", panic_text(&*payload)),
        }),
    }
}

/// Runs the soak: `iterations` passes of the script. A failure is counted, the editor is built
/// again and the next iteration runs.
fn soak(iterations: u32, plant: Option<Plant>, verbose: bool) -> Outcome {
    let mut outcome = Outcome::default();
    let mut current: Option<Soak> = None;
    let mut baseline = Baseline::default();
    for iteration in 0..iterations {
        if current.is_none() {
            match build(iteration) {
                Ok(fresh) => {
                    outcome.frames += fresh.frames;
                    current = Some(fresh);
                    baseline = Baseline::default();
                }
                Err(failure) => {
                    eprintln!("editor-soak: iteration {iteration}: CRASH {}", failure.message);
                    outcome.failures.push(failure);
                    outcome.iterations_run += 1;
                    continue;
                }
            }
        }
        let Some(soak) = current.as_mut() else {
            continue;
        };
        let frames_before = soak.frames;
        let planted = plant.filter(|p| p.iteration == iteration).map(|p| p.kind);
        let result = run_iteration(soak, &mut baseline, planted, &mut outcome, iteration);
        outcome.frames += soak.frames - frames_before;
        outcome.iterations_run += 1;
        match result {
            Ok(()) => {
                outcome.iterations_clean += 1;
                if verbose {
                    println!(
                        "editor-soak: iteration {iteration}: ok ({} frames)",
                        soak.frames - frames_before
                    );
                }
            }
            Err(failure) => {
                let step = failure
                    .step
                    .map_or_else(|| "end of iteration".to_owned(), |s| format!("step {s}"));
                eprintln!(
                    "editor-soak: iteration {iteration} {step}: {} {}\n  project: {}\n  replay: cargo test -p regia_editor --test editor_soak -- --iterations {}",
                    match failure.kind {
                        FailureKind::Crash => "CRASH",
                        FailureKind::Invariant => "INVARIANT",
                    },
                    failure.message,
                    soak.root.display(),
                    iteration + 1
                );
                outcome.failures.push(failure);
                // Restart: the next iteration gets a fresh editor (a crashed one may hold any
                // state). The failed instance's project folder is kept for inspection, except
                // in a planted run (the gate's self check), which leaves nothing behind.
                if let Some(broken) = current.take() {
                    if plant.is_some() {
                        record_cleanup(broken.cleanup(), iteration, &mut outcome);
                    } else {
                        let Soak {
                            mut app,
                            shell,
                            ctx,
                            session,
                            config,
                            ..
                        } = broken;
                        if let Some(session) = session {
                            regia_editor::pie::stop_play(session);
                        }
                        let _ = regia_editor::doc_autosave::flush(
                            app.world_mut(),
                            std::time::Duration::from_secs(10),
                        );
                        drop(shell);
                        drop(ctx);
                        drop(app);
                        let _ = std::fs::remove_dir_all(&config);
                    }
                }
                outcome.restarts += 1;
            }
        }
    }
    if let Some(soak) = current {
        record_cleanup(soak.cleanup(), iterations.saturating_sub(1), &mut outcome);
    }
    outcome
}

/// Whether a planted run counted exactly the planted failure and nothing else.
fn planted_caught(plant: Plant, outcome: &Outcome) -> bool {
    let want = match plant.kind {
        PlantKind::Panic => FailureKind::Crash,
        PlantKind::NonFinite => FailureKind::Invariant,
    };
    let message = match plant.kind {
        PlantKind::Panic => "planted panic",
        PlantKind::NonFinite => "non-finite transform",
    };
    outcome.failures.len() == 1
        && outcome
            .failures
            .iter()
            .all(|f| f.kind == want && f.iteration == plant.iteration && f.message.contains(message))
        && outcome.iterations_clean + 1 == outcome.iterations_run
}

/// The gate's proof that the counters count and the soak goes on after a failure.
fn plant_checks() -> Result<(), String> {
    for kind in [PlantKind::Panic, PlantKind::NonFinite] {
        let plant = Plant { kind, iteration: 0 };
        println!(
            "editor-soak: planted-fault check {kind:?} in iteration 0 of 2 (expected: exactly one counted)"
        );
        let outcome = soak(2, Some(plant), false);
        println!("{}", outcome.result_line());
        if !planted_caught(plant, &outcome) {
            return Err(format!(
                "editor-soak: the planted {kind:?} fault was not counted exactly once with iteration 1 clean: {:?}",
                outcome.failures
            ));
        }
    }
    Ok(())
}

/// Unit checks of the argument parser and the script (no libtest here, so they run first).
fn self_checks() {
    // An invalid scene must be rejected, never compared as two equal error messages.
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    assert!(scene_text(app.world_mut()).is_ok());
    let guid = Guid::from_u128(1);
    app.world_mut().spawn(regia_scene::components::EntityGuid(guid));
    app.world_mut().spawn(regia_scene::components::EntityGuid(guid));
    assert!(
        scene_text(app.world_mut()).is_err(),
        "duplicate entity GUIDs must fail the scene snapshot check"
    );
    let none = |_: &str| None;
    let args = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        plan(&[], none).ok().flatten(),
        Some(Plan {
            iterations: GATE_ITERATIONS,
            gate: true,
            plant: None
        })
    );
    assert_eq!(
        plan(&args(&["--iterations", "40", "--nocapture"]), none)
            .ok()
            .flatten(),
        Some(Plan {
            iterations: 40,
            gate: false,
            plant: None
        })
    );
    let env = |key: &str| (key == "REGIA_EDITOR_SOAK_ITERATIONS").then(|| "7".to_owned());
    assert_eq!(plan(&[], env).ok().flatten().map(|p| p.iterations), Some(7));
    assert!(plan(&args(&["other_test"]), none).ok().flatten().is_none());
    assert!(plan(&args(&["--iterations", "0"]), none).is_err());
    assert!(plan(&args(&["--iterations", "2", "--plant", "panic@2"]), none).is_err());
    assert!(plan(&args(&["--plant", "boom@0"]), none).is_err());
    assert_eq!(
        plan(&args(&["--iterations", "3", "--plant", "nan@1"]), none)
            .ok()
            .flatten()
            .and_then(|p| p.plant),
        Some(Plant {
            kind: PlantKind::NonFinite,
            iteration: 1
        })
    );
    let mut bound = BTreeMap::new();
    bound.insert("rock", 42_u64);
    assert_eq!(
        bind_params(r#"{"entities":["$rock"]}"#, &bound).ok(),
        Some(serde_json::json!({"entities":[42]}))
    );
    assert!(bind_params(r#"{"entity":"$lamp"}"#, &bound).is_err());
    // Every variable the script uses is bound by an earlier step, and the script plants once.
    let mut known: Vec<&str> = Vec::new();
    for step in SCRIPT {
        match step {
            Step::Call { params, bind, .. } => {
                let mut rest = *params;
                while let Some(at) = rest.find("\"$") {
                    let name: String = rest[at + 2..].chars().take_while(|c| *c != '"').collect();
                    assert!(known.contains(&name.as_str()), "{name} used before it is bound");
                    rest = &rest[at + 2..];
                }
                if let Some(name) = bind {
                    known.push(name);
                }
            }
            Step::ExpectSelected(name) | Step::ExpectTranslation { bind: name, .. } => {
                assert!(known.contains(name), "{name} checked before it is bound");
            }
            _ => {}
        }
    }
    assert_eq!(SCRIPT.iter().filter(|s| matches!(s, Step::Plant)).count(), 1);
    assert!(
        SCRIPT
            .iter()
            .any(|s| matches!(s, Step::Call { params, .. } if params.contains(SOAK_LEVEL)))
    );
    let checks: &[(&str, fn())] = &[
        (
            "regression_soak_cleanup_reports_in_flight_and_leftover_as_invariant_failure",
            regression_soak_cleanup_reports_in_flight_and_leftover_as_invariant_failure,
        ),
        (
            "regression_soak_verifies_outliner_selection_and_set_transform",
            regression_soak_verifies_outliner_selection_and_set_transform,
        ),
    ];
    let mut failed = Vec::new();
    for &(name, check) in checks {
        match std::panic::catch_unwind(AssertUnwindSafe(check)) {
            Ok(()) => println!("editor-soak: self-check {name}: PASS"),
            Err(p) => {
                let msg = panic_text(&*p);
                eprintln!("editor-soak: self-check {name}: FAIL: {msg}");
                failed.push(format!("{name}: {msg}"));
            }
        }
    }
    assert!(
        failed.is_empty(),
        "editor-soak self-checks failed:\n  {}",
        failed.join("\n  ")
    );
}

/// Removes a temporary directory when dropped, even if a check panics.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
struct DirRestoreGuard {
    unlock: PathBuf,
    remove: Vec<PathBuf>,
}

#[cfg(unix)]
impl Drop for DirRestoreGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.unlock, std::fs::Permissions::from_mode(0o755));
        for path in &self.remove {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// `Soak::cleanup` must report failure when an autosave job stays in
/// flight or either directory still exists after removal, and count it as an invariant failure
/// before the result line.
fn regression_soak_cleanup_reports_in_flight_and_leftover_as_invariant_failure() {
    let root = regia_test_utils::unique_temp_dir("editor-soak-inflight");
    let config = regia_test_utils::unique_temp_dir("editor-soak-inflight-config");
    let _root_guard = TempDirGuard(root.clone());
    let _config_guard = TempDirGuard(config.clone());
    if let Err(err) = std::fs::create_dir_all(&root) {
        panic!("cannot create temp root: {err}");
    }
    if let Err(err) = std::fs::create_dir_all(&config) {
        panic!("cannot create temp config: {err}");
    }
    let mut outcome = Outcome::default();
    record_cleanup(finalize_cleanup(1, &root, &config), 0, &mut outcome);
    assert_eq!(
        outcome.invariant_failures(),
        1,
        "in-flight autosave job after flush must count as an invariant failure: {:?}",
        outcome.failures
    );
    assert_eq!(outcome.crashes(), 0);
    assert!(
        outcome.result_line().contains("invariant_failures=1"),
        "result line must reflect cleanup failure: {}",
        outcome.result_line()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let soak = match Soak::new() {
            Ok(soak) => soak,
            Err(err) => panic!("Soak::new failed: {err}"),
        };
        let soak_root = soak.root.clone();
        let soak_config = soak.config.clone();
        let _guard = DirRestoreGuard {
            unlock: soak_root.clone(),
            remove: vec![soak_root.clone(), soak_config.clone()],
        };
        if let Err(err) = std::fs::set_permissions(&soak_root, std::fs::Permissions::from_mode(0o555)) {
            panic!("cannot chmod temp root read-only: {err}");
        }
        if !read_only_enforced(&soak_root) {
            // Root (or a filesystem without modes) ignores the read-only mode, so no folder can
            // be made undeletable here; the in-flight case above still proves the failure path.
            println!(
                "editor-soak: self-check: read-only folder not enforced here (root?); leftover case skipped"
            );
            let _ = soak.cleanup();
            return;
        }
        let mut leftover_outcome = Outcome::default();
        record_cleanup(soak.cleanup(), 0, &mut leftover_outcome);
        assert_eq!(
            leftover_outcome.invariant_failures(),
            1,
            "leftover project directory must count as an invariant failure: {:?}",
            leftover_outcome.failures
        );
        assert_eq!(leftover_outcome.crashes(), 0);
        assert!(
            leftover_outcome.result_line().contains("invariant_failures=1"),
            "result line must reflect leftover directory failure: {}",
            leftover_outcome.result_line()
        );
    }
}

/// Whether a read-only mode on `dir` stops this process from writing in it (it does not for
/// root), so a check that needs an undeletable folder can tell whether it can make one.
#[cfg(unix)]
fn read_only_enforced(dir: &Path) -> bool {
    let probe = dir.join(".regia-permission-probe");
    match std::fs::write(&probe, b"probe") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            false
        }
        Err(_) => true,
    }
}

/// The fixed script must fail if the Outliner click fails to select
/// the bound rock, or if `editor.set_transform` returns ok without writing the translation.
fn regression_soak_verifies_outliner_selection_and_set_transform() {
    let mut soak = match Soak::new() {
        Ok(soak) => soak,
        Err(err) => panic!("Soak::new failed: {err}"),
    };
    let mut calls = BTreeMap::new();
    let click_index = SCRIPT
        .iter()
        .position(|step| {
            matches!(
                step,
                Step::Click {
                    panel: Panel::Outliner,
                    text: "Soak Rock"
                }
            )
        })
        .unwrap_or_else(|| panic!("SCRIPT is missing the Outliner click on Soak Rock"));
    let set_transform_index = SCRIPT
        .iter()
        .position(|step| {
            matches!(
                step,
                Step::Call {
                    method: "editor.set_transform",
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("SCRIPT is missing editor.set_transform"));
    let duplicate_index = SCRIPT
        .iter()
        .position(|step| {
            matches!(
                step,
                Step::Call {
                    method: "editor.duplicate",
                    ..
                }
            )
        })
        .unwrap_or_else(|| panic!("SCRIPT is missing editor.duplicate"));
    assert!(click_index < set_transform_index && set_transform_index < duplicate_index);

    for step in &SCRIPT[..=click_index] {
        if let Err(err) = soak.run_step(*step, None, &mut calls) {
            panic!("prefix step {step:?} failed: {err}");
        }
    }
    soak.app
        .world_mut()
        .resource_mut::<regia_editor::selection::Selection>()
        .clear();
    let mut selection_caught = false;
    for step in &SCRIPT[click_index + 1..set_transform_index] {
        if soak.run_step(*step, None, &mut calls).is_err() {
            selection_caught = true;
            break;
        }
    }

    if let Some(&rock_id) = soak.bound.get("rock")
        && let Some(rock) = Entity::try_from_bits(rock_id)
    {
        soak.app
            .world_mut()
            .resource_mut::<regia_editor::selection::Selection>()
            .select(rock, regia_editor::selection::SelectMode::Replace);
    }
    if let Err(err) = soak.run_step(SCRIPT[set_transform_index], None, &mut calls) {
        panic!("editor.set_transform failed: {err}");
    }
    if let Some(&rock_id) = soak.bound.get("rock")
        && let Some(rock) = Entity::try_from_bits(rock_id)
        && let Some(mut transform) = soak.app.world_mut().get_mut::<Transform>(rock)
    {
        transform.translation = Vec3::new(1.0, 0.5, -2.0);
    }
    let mut transform_caught = false;
    for step in &SCRIPT[set_transform_index + 1..duplicate_index] {
        if soak.run_step(*step, None, &mut calls).is_err() {
            transform_caught = true;
            break;
        }
    }
    let _ = soak.cleanup();
    assert!(
        selection_caught,
        "SCRIPT must fail when the Outliner click does not select the bound rock"
    );
    assert!(
        transform_caught,
        "SCRIPT must fail when editor.set_transform leaves the rock's translation unchanged"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let plan = match plan(&args, |key| std::env::var(key).ok()) {
        Ok(Some(plan)) => plan,
        Ok(None) => return,
        Err(e) => {
            eprintln!("editor-soak: {e}");
            std::process::exit(2);
        }
    };
    // Debug egui frames are deep: run both self_checks and the soak on a thread with a big stack.
    let worker = std::thread::Builder::new()
        .name("editor-soak".into())
        .stack_size(64 << 20)
        .spawn(move || {
            self_checks();
            run(&plan)
        });
    let code = match worker {
        Ok(handle) => handle.join().unwrap_or_else(|payload| {
            eprintln!("editor-soak: the driver panicked: {}", panic_text(&*payload));
            1
        }),
        Err(e) => {
            eprintln!("editor-soak: cannot spawn the driver: {e}");
            1
        }
    };
    std::process::exit(code);
}

fn run(plan: &Plan) -> i32 {
    if plan.gate
        && let Err(report) = plant_checks()
    {
        eprintln!("{report}");
        eprintln!("editor-soak: test result: FAILED (planted-fault check)");
        return 1;
    }
    println!(
        "editor-soak: {} iteration(s) of a {}-step script",
        plan.iterations,
        SCRIPT.len()
    );
    let outcome = soak(plan.iterations, plan.plant, true);
    println!("{}", outcome.result_line());
    let calls: Vec<String> = outcome
        .calls
        .iter()
        .map(|(method, n)| format!("{method} x{n}"))
        .collect();
    println!("editor-soak: agent calls: {}", calls.join(", "));
    if let Some(plant) = plan.plant {
        if planted_caught(plant, &outcome) {
            println!("editor-soak: planted {:?} counted exactly once", plant.kind);
            println!("editor-soak: test result: ok");
            return 0;
        }
        eprintln!(
            "editor-soak: test result: FAILED (the planted {:?} fault was not counted exactly once)",
            plant.kind
        );
        return 1;
    }
    if outcome.failures.is_empty() {
        println!("editor-soak: test result: ok");
        0
    } else {
        eprintln!(
            "editor-soak: test result: FAILED ({} crash(es), {} invariant failure(s))",
            outcome.crashes(),
            outcome.invariant_failures()
        );
        1
    }
}
