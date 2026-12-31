// SPDX-License-Identifier: MPL-2.0
//! Hidden editor windows (ADR-16811) without a window system: [`Editor`] takes the events a window
//! gets, keeps the main window's [`WindowVisibility`], and runs the frames [`HiddenPacer`] plans on
//! a real shell and edit world, as the editor binary's event loop does. Time is virtual.

use std::path::Path;
use std::time::{Duration, Instant};

use regia_agent::extension::AgentExtension;
use regia_app::prelude::*;
use regia_editor::editor_prefs::EditorConfigPaths;
use regia_editor::shell::EditorShell;
use regia_editor::window_visibility::{
    HiddenFrame, HiddenNeeds, HiddenPacer, MainPanesPaused, WindowName, WindowRow, WindowVisibility,
    WindowVisibilityStatus,
};
use serde_json::{Value, json};

const TICK: Duration = Duration::from_millis(16);

/// The settle window after an agent request, as the event loop keeps it.
const SETTLE: Duration = Duration::from_secs(1);

/// What a window event does to the main window here.
enum Event {
    Occluded(bool),
    /// The minimized state the window system answers.
    Minimized(bool),
}

struct Editor {
    app: App,
    shell: EditorShell,
    ctx: egui::Context,
    now: Instant,
    start: Instant,
    main: WindowVisibility,
    pacer: HiddenPacer,
    settle_until: Instant,
    /// Frames of either kind, and those with a UI pass.
    frames: u32,
    ui_frames: u32,
}

impl Editor {
    fn new(root: &Path) -> Self {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<regia_editor::command::UndoStack>()
            .init_resource::<regia_editor::selection::Selection>()
            .init_resource::<regia_editor::viewport::EditorCamera>()
            .init_resource::<regia_editor::viewport::GizmoState>()
            .init_resource::<regia_editor::viewport::ViewportSettings>();
        let open = regia_editor::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        regia_editor::agent_ext::install(app.world_mut());
        app.world_mut()
            .insert_resource(EditorConfigPaths::at(root.join("config")));
        app.update();
        let now = Instant::now();
        Self {
            app,
            shell: EditorShell::new(None, Some(root.to_path_buf())),
            ctx: egui::Context::default(),
            now,
            start: now,
            main: WindowVisibility::default(),
            pacer: HiddenPacer::default(),
            settle_until: now,
            frames: 0,
            ui_frames: 0,
        }
    }

    fn event(&mut self, event: &Event) {
        match event {
            Event::Occluded(occluded) => self.main.occlusion_event(*occluded),
            Event::Minimized(minimized) => self.main.poll(Some(*minimized), self.now),
        }
        if self.main.transition() == Some(true) {
            self.pacer.hidden_at(self.now);
        }
    }

    fn frame(&mut self, hidden: Option<HiddenFrame>) {
        if hidden.is_some() {
            self.main.note_skipped();
        }
        let world = self.app.world_mut();
        world.insert_resource(MainPanesPaused(matches!(
            hidden,
            Some(HiddenFrame::Step | HiddenFrame::Ui)
        )));
        world.insert_resource(WindowVisibilityStatus {
            windows: vec![WindowRow {
                name: WindowName::Main,
                visibility: self.main,
            }],
        });
        self.app.update();
        self.frames += 1;
        if hidden == Some(HiddenFrame::Step) {
            return;
        }
        self.ui_frames += 1;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            time: Some((self.now - self.start).as_secs_f64()),
            ..Default::default()
        };
        let world = self.app.world_mut();
        let mut out = self.ctx.run_ui(input, |ui| self.shell.ui(ui, world, None));
        out.textures_delta.clear();
        self.shell.frame_effects(&self.ctx, world);
        if hidden.is_none() {
            self.main.note_painted();
        }
    }

    /// `count` ticks of the event loop: a visible window draws at each, a hidden one when the
    /// pacer says so.
    fn ticks(&mut self, count: u32) {
        for _ in 0..count {
            self.now += TICK;
            if self.main.hidden() {
                let needs = HiddenNeeds {
                    settling: self.now < self.settle_until,
                    ..HiddenNeeds::default()
                };
                if let Some(frame) = self.pacer.plan(self.now, &needs).frame {
                    self.pacer.ran(self.now, frame);
                    self.frame(Some(frame));
                }
            } else {
                self.frame(None);
            }
        }
    }

    /// An agent request: it wakes the loop, and the edit world answers it.
    fn call(&mut self, method: &str, params: &Value) -> Value {
        self.settle_until = self.now + SETTLE;
        self.pacer.wake();
        self.ticks(1);
        let world = self.app.world_mut();
        let extension = world.resource::<AgentExtension>().clone();
        let (_, handler) = extension
            .method(method)
            .unwrap_or_else(|| panic!("{method} is not registered"));
        handler(world, params).unwrap_or_else(|e| panic!("{method}: {}", e.message))
    }
}

fn editor(label: &str) -> (Editor, std::path::PathBuf) {
    let root = regia_test_utils::unique_temp_dir(&format!("window-occlusion-{label}"));
    std::fs::create_dir_all(root.join("assets/levels")).expect("assets");
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"W\"\nid = \"com.example.w\"\n",
    )
    .expect("manifest");
    (Editor::new(&root), root)
}

#[test]
fn a_hidden_window_paints_nothing_over_many_ticks_and_resumes_on_restore() {
    let (mut editor, root) = editor("paint");
    for (hide, show) in [
        (Event::Occluded(true), Event::Occluded(false)),
        (Event::Minimized(true), Event::Minimized(false)),
        // Back from the macOS Dock: only the occlusion event says so.
        (Event::Minimized(true), Event::Occluded(false)),
    ] {
        editor.ticks(5);
        let painted = editor.main.painted();
        let (frames, ui_frames) = (editor.frames, editor.ui_frames);
        editor.event(&hide);
        editor.ticks(200);
        assert_eq!(editor.main.painted(), painted, "a hidden window paints nothing");
        let hidden_frames = editor.frames - frames;
        assert!(
            (1..=4).contains(&hidden_frames),
            "200 ticks (3.2 s) run only the keep-alive: {hidden_frames}"
        );
        assert_eq!(editor.ui_frames - ui_frames, hidden_frames);

        editor.event(&show);
        editor.ticks(1);
        assert_eq!(
            editor.main.painted(),
            painted + 1,
            "the first tick after a restore"
        );
        editor.ticks(9);
        assert_eq!(editor.main.painted(), painted + 10);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn agent_requests_are_answered_while_the_window_is_hidden() {
    let (mut editor, root) = editor("agent");
    editor.ticks(3);
    let painted = editor.main.painted();
    editor.event(&Event::Occluded(true));
    editor.ticks(10);
    let frames = editor.frames;

    let state = editor.call("editor.window_visibility", &json!({}));
    assert_eq!(editor.frames, frames + 1, "the request runs a frame at once");
    assert_eq!(state["supported"], json!(true));
    assert_eq!(state["windows"][0]["window"], json!("main"));
    assert_eq!(state["windows"][0]["hidden"], json!(true));
    assert_eq!(state["windows"][0]["occluded"], json!(true));
    assert_eq!(state["windows"][0]["frames_painted"], json!(painted));

    editor.call("editor.window_state", &json!({}));
    editor.call("editor.panel_instances", &json!({}));
    assert_eq!(editor.main.painted(), painted, "no answer needed a painted frame");

    // The answers' UI work finishes at a low rate, then the loop goes quiet again.
    editor.ticks(100);
    let settled = editor.frames;
    editor.ticks(125);
    assert!(
        editor.frames - settled <= 3,
        "{} frames in 2 s",
        editor.frames - settled
    );

    editor.event(&Event::Occluded(false));
    editor.ticks(1);
    let state = editor.call("editor.window_visibility", &json!({}));
    assert_eq!(state["windows"][0]["hidden"], json!(false));
    assert!(editor.main.painted() > painted);
    let _ = std::fs::remove_dir_all(root);
}
