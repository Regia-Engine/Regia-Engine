// SPDX-License-Identifier: MPL-2.0
//! Heap traffic of [`regia_editor::tests_panel::pump`] on a steady editor frame.
//!
//! An idle panel, and a panel whose run is already open and not finishing, must not allocate.
//! The level path, the project root and the current test name used to be rebuilt on every play
//! frame. This binary is one test so the count is this thread's requests only. Fixed steps, no
//! wall clock.

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_editor::agent_ext::EditorProject;
use regia_editor::level_io::OpenLevel;
use regia_editor::pie::{PieSession, PlayMode, PlayOptions};
use regia_editor::tests_panel::{self, TestsPanel};
use regia_framework::functional::{
    FunctionalAppExt, FunctionalTest, FunctionalTestPlugin, RunOptions, Runner, Selection, TestBody,
    TestBodyRef, TestContext,
};
use regia_scene::level::LevelId;
use regia_scene::prelude::{Name, Transform};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// Stays open: `begin` records a step and never concludes, so the runner keeps a current test.
#[derive(Default)]
struct Holds;

impl TestBody for Holds {
    fn begin(&mut self, cx: &mut TestContext) {
        cx.begin_step("holding");
    }
}

fn playing_session(play: App) -> PieSession {
    PieSession {
        app: play,
        mode: PlayMode::Playing,
        frames: 0,
        started: std::time::Instant::now(),
        start_elapsed_ms: 0,
        entities: 0,
        game: None,
        panic: None,
        panic_backtrace: None,
        options: PlayOptions::default(),
    }
}

/// Edit world with a project root and a saved level path, the two strings an idle pump used to build.
fn edit_world() -> App {
    let dir = regia_test_utils::unique_temp_dir("tests-panel-frame");
    let mut edit = App::new();
    edit.add_plugins(MinimalPlugins);
    edit.world_mut().insert_resource(EditorProject {
        root: Some(dir.clone()),
    });
    edit.world_mut().insert_resource(OpenLevel {
        id: LevelId(Guid::new_random()),
        path: Some(dir.join("assets/hold.level.ron")),
    });
    edit.world_mut().insert_resource(TestsPanel::default());
    edit
}

/// Most heap requests of one steady `pump`, after four warm-up frames.
fn steady_allocs(edit: &mut App, session: &mut PieSession) -> u64 {
    for _ in 0..4 {
        tests_panel::pump(edit.world_mut(), Some(session));
    }
    let mut worst = 0;
    for _ in 0..8 {
        let (_, stats) = alloc_counter::measure(|| {
            tests_panel::pump(edit.world_mut(), Some(session));
        });
        worst = worst.max(stats.allocs);
    }
    worst
}

#[test]
fn steady_tests_panel_pump_does_not_allocate() {
    alloc_counter::quiet_tracing();

    let mut edit = edit_world();
    let mut play = App::new();
    play.add_plugins(MinimalPlugins);
    let mut session = playing_session(play);
    assert_eq!(
        steady_allocs(&mut edit, &mut session),
        0,
        "an idle panel rebuilds neither the level path nor the project root"
    );

    let mut play = App::new();
    play.add_plugins((MinimalPlugins, FunctionalTestPlugin));
    play.register_functional_test::<Holds>();
    play.world_mut().spawn((
        Name::new("holds"),
        FunctionalTest {
            body: TestBodyRef::Rust(std::any::type_name::<Holds>().to_owned()),
            ..FunctionalTest::default()
        },
        Transform::default(),
    ));
    play.world_mut()
        .resource_mut::<Runner>()
        .start(Selection::default(), RunOptions::default());
    for _ in 0..8 {
        play.update();
        let runner = play.world().resource::<Runner>();
        if runner.current_test_name().is_some_and(|name| !name.is_empty()) && !runner.is_done() {
            break;
        }
    }
    {
        let runner = play.world().resource::<Runner>();
        assert!(
            runner.current_test_name().is_some_and(|name| !name.is_empty()),
            "the run must be inside a test before the steady frames"
        );
        assert!(!runner.is_done());
    }
    edit.world_mut().resource_mut::<TestsPanel>().running = true;
    let mut session = playing_session(play);
    assert_eq!(
        steady_allocs(&mut edit, &mut session),
        0,
        "a frame that does not change the open test copies no name, step, level or report"
    );
    let runner = session.app.world().resource::<Runner>();
    assert!(runner.current_test_name().is_some());
    assert!(!runner.is_done());
}
