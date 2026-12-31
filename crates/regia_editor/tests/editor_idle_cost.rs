// SPDX-License-Identifier: MPL-2.0
//! Allocation counts for the editor's idle cost.
//!
//! These tests do not assert a wall-clock budget. They record how much `UndoStack::history` and one
//! settled `history_panel` draw allocate, and they lock the default viewport switches. The
//! viewport renders on change by default (ADR-10809) and a settled history draw does not grow
//! with the history.
//!
//! `docs/perf/budgets.ron` reads the `perf-count` lines:
//!
//! ```text
//! cargo test -p regia_editor --release --test editor_idle_cost -- --nocapture --test-threads=1 perf_count
//! ```
//!
//! This file is its own test binary because it installs the shared counting allocator.

use regia_ecs::prelude::World;
use regia_editor::command::{CommandTouch, EditorCommand, UndoStack};
use regia_editor::history_panel::history_panel;
use regia_editor::viewport::ViewportSettings;
use regia_editor::views::ShowFlags;
use regia_test_utils::alloc_counter::{self, AllocStats, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

/// A history entry with a fixed-width label and one property touch.
struct Labeled {
    label: String,
}

impl EditorCommand for Labeled {
    fn apply(&mut self, _world: &mut World) {}

    fn revert(&mut self, _world: &mut World) {}

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::entity(1, Some("Transform.translation".into()))]
    }
}

fn stack_of(entries: usize) -> UndoStack {
    let mut stack = UndoStack::new();
    for index in 0..entries {
        stack.push(Box::new(Labeled {
            label: format!("idle-cost-{index:04}"),
        }));
    }
    stack
}

fn history_of(entries: usize) -> (usize, AllocStats) {
    let stack = stack_of(entries);
    let (listed, stats) = alloc_counter::measure(|| stack.history());
    let bytes = listed.iter().map(|entry| entry.description.len()).sum();
    (bytes, stats)
}

/// RGBA8 bytes of one full-pane overlay image (`ColorImage::filled` in the GPU pane path).
fn stamp_bytes(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height) * 4
}

/// ADR-10809 (v08-perf-editor-idle): an untouched viewport renders on change, not every frame.
/// The show flags keep their defaults (grid, icons, outline and proxies on).
#[test]
fn default_viewport_renders_on_change_with_grid_icons_and_outline() {
    let settings = ViewportSettings::default();
    assert!(
        !settings.realtime,
        "an untouched viewport renders on change (ADR-10809)"
    );
    assert!(settings.grid, "the reference grid is on");
    let show = ShowFlags::default();
    assert!(show.grid, "show flags draw the grid");
    assert!(show.icons, "show flags walk icon entities");
    assert!(show.outline, "show flags ask for an outline stamp");
    assert!(show.proxies, "show flags walk proxy entities");
    // 1920 x 1080 x 4: the GPU pane's stamp buffer, now kept between draws and uploaded only
    // when its pixels change (`regia_editor::pane_stamps`).
    assert_eq!(stamp_bytes(1920, 1080), 8_294_400);
}

#[test]
fn perf_count_undo_history_256() {
    let (bytes_16, stats_16) = history_of(16);
    let (bytes_256, stats_256) = history_of(256);
    assert_eq!(bytes_16, 16 * "idle-cost-0000".len());
    assert_eq!(bytes_256, 256 * "idle-cost-0000".len());
    assert!(
        stats_256.bytes > stats_16.bytes * 4,
        "history() bytes must grow with the entry count (16: {}, 256: {})",
        stats_16.bytes,
        stats_256.bytes
    );
    assert!(
        stats_256.allocs > stats_16.allocs,
        "history() allocations must grow with the entry count (16: {}, 256: {})",
        stats_16.allocs,
        stats_256.allocs
    );
    println!(
        "perf-count editor_undo_history_256: ops=256 allocs={} bytes={}",
        stats_256.allocs, stats_256.bytes
    );
}

fn draw_history(ctx: &egui::Context, world: &mut World, time: f64) {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(280.0, 80.0),
        )),
        time: Some(time),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        history_panel(ui, world);
    });
    output.textures_delta.clear();
}

/// Heap use of one draw after two warm-up frames, in an 80-point-tall viewport.
fn settled_panel(entries: usize) -> AllocStats {
    let mut world = World::new();
    world.insert_resource(stack_of(entries));
    let ctx = egui::Context::default();
    draw_history(&ctx, &mut world, 0.0);
    draw_history(&ctx, &mut world, 1.0 / 60.0);
    let (_, stats) = alloc_counter::measure(|| draw_history(&ctx, &mut world, 2.0 / 60.0));
    stats
}

/// ADR-10809: a settled Undo History draw reuses its rows and lays out only the rows in view, so
/// 512 entries cost what 64 do. Before the fix every draw cloned the whole history and built a
/// widget per entry (64 entries: 1,259 allocations and 213,754 bytes per draw).
#[test]
fn perf_count_undo_history_panel_64() {
    let builds = regia_editor::history_panel::row_builds();
    let mid = settled_panel(64);
    let mid_rows = regia_editor::history_panel::rows_laid_out();
    let large = settled_panel(512);
    let large_rows = regia_editor::history_panel::rows_laid_out();
    assert_eq!(
        regia_editor::history_panel::row_builds() - builds,
        2,
        "one row build per panel, none in the settled draws"
    );
    assert_eq!(mid_rows, large_rows, "the same rows in view");
    assert!(large_rows < 10, "only the rows in view: {large_rows}");
    assert!(
        large.allocs <= mid.allocs + 8 && large.bytes <= mid.bytes + 4096,
        "a settled draw does not grow with the history (64: {} allocs {} bytes, 512: {} allocs {} bytes)",
        mid.allocs,
        mid.bytes,
        large.allocs,
        large.bytes
    );
    println!(
        "perf-count editor_undo_history_panel_64: ops=1 allocs={} bytes={}",
        mid.allocs, mid.bytes
    );
}

/// A temp project with an empty main level.
fn idle_project(label: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(&format!("idle-cost-{label}"));
    std::fs::create_dir_all(dir.join("assets/levels")).expect("assets");
    std::fs::write(
        dir.join("Regia.toml"),
        "[project]\nname = \"Idle\"\nid = \"com.example.idle\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.join("assets/levels/main.level.ron"),
        "( format_version: 1, entities: [] )",
    )
    .expect("level");
    dir
}

/// The editor world the shell draws (the same plugins the shell tests use).
fn idle_app(root: &std::path::Path, config: &std::path::Path) -> regia_app::App {
    use regia_app::prelude::*;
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
        .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(config));
    app.world_mut()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
    app.update();
    app
}

/// One shell frame at 1280 x 800 (egui time `n` / 60 s).
fn shell_frame(shell: &mut regia_editor::shell::EditorShell, ctx: &egui::Context, world: &mut World, n: u32) {
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    let mut raw = egui::RawInput {
        screen_rect: Some(rect),
        time: Some(f64::from(n) / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    raw.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(rect),
            ..Default::default()
        },
    );
    let mut out = ctx.run_ui(raw, |ui| shell.ui(ui, world, None));
    shell.frame_effects(ctx, world);
    out.textures_delta.clear();
}

/// Heap use of `FRAMES` settled shell frames (after `WARM` warm-up frames), with `entities`
/// named transforms (and one point light per 1,000) in the level. Lavapipe renders the panes.
fn settled_shell(entities: u32) -> Option<(AllocStats, f64)> {
    const WARM: u32 = 30;
    const FRAMES: u32 = 10;
    let device = match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skipped: no GPU adapter (install Mesa lavapipe): {err}");
            return None;
        }
    };
    let root = idle_project(&format!("shell-{entities}"));
    let config = regia_test_utils::unique_temp_dir(&format!("idle-cost-config-{entities}"));
    let mut app = idle_app(&root, &config);
    {
        let world = app.world_mut();
        for i in 0..entities {
            let mut entity = world.spawn((
                regia_scene::prelude::Name::new(format!("e{i}")),
                regia_scene::prelude::Transform::from_translation(regia_core::math::Vec3::new(
                    (i % 100) as f32,
                    0.0,
                    (i / 100) as f32,
                )),
            ));
            if i.is_multiple_of(1000) {
                entity.insert(regia_render::PointLight::default());
            }
        }
    }
    app.update();
    let mut shell = regia_editor::shell::EditorShell::new(Some(device), Some(root));
    let ctx = egui::Context::default();
    let world = app.world_mut();
    for n in 0..WARM {
        shell_frame(&mut shell, &ctx, world, n);
    }
    let start = std::time::Instant::now();
    let (_, stats) = alloc_counter::measure(|| {
        for n in WARM..WARM + FRAMES {
            shell_frame(&mut shell, &ctx, world, n);
        }
    });
    let ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(FRAMES);
    // Trace an additional settled frame after measuring, so the diagnostic cannot warm the
    // measured batch or contribute its own reporting work to the budget.
    // REGIA_EDITOR_ALLOC_TRACE_SITES sets how many of the busiest sites to print (default 40).
    if std::env::var_os("REGIA_EDITOR_ALLOC_TRACE").is_some() {
        let most = std::env::var("REGIA_EDITOR_ALLOC_TRACE_SITES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(40);
        let (_, trace) = alloc_counter::trace(|| shell_frame(&mut shell, &ctx, world, WARM + FRAMES));
        println!("editor idle {entities}: {}", trace.report(most));
    }
    // What still asks egui for another frame once the shell has settled (information: the window
    // loop draws a requested frame at once, so these set the idle editor's frame rate).
    println!(
        "editor_shell_idle_frame_{entities}: repaint requested: {} causes: {:?}",
        ctx.has_requested_repaint(),
        ctx.repaint_causes()
    );
    Some((
        AllocStats {
            allocs: stats.allocs / u64::from(FRAMES),
            bytes: stats.bytes / u64::from(FRAMES),
        },
        ms,
    ))
}

/// v08-perf-editor-idle: per-frame heap use of a settled editor shell (default dock, lavapipe
/// panes), on an empty level and with 10,000 entities. Printed for `docs/perf/budgets.ron`; the
/// milliseconds are information only (no wall-clock assert).
#[test]
fn perf_count_editor_shell_idle_frame() {
    for entities in [0_u32, 10_000] {
        let Some((stats, ms)) = settled_shell(entities) else {
            return;
        };
        assert!(stats.allocs > 0, "a shell frame draws something");
        println!(
            "perf-count editor_shell_idle_frame_{entities}: ops=1 allocs={} bytes={} (info: {ms:.1} ms/frame)",
            stats.allocs, stats.bytes
        );
    }
}

/// A settled pass of the shell's per-frame token watch and theme sync allocates nothing.
/// Both run on every editor frame; the first pass may join paths and install fonts.
#[test]
fn settled_token_watch_and_theme_sync_allocate_nothing() {
    let root = regia_test_utils::unique_temp_dir("idle-token-root");
    let config = regia_test_utils::unique_temp_dir("idle-token-config");
    std::fs::create_dir_all(root.join("assets/ui/themes")).expect("themes dir");
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject { root: Some(root) });
    world.insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(&config));
    regia_editor::design_tokens::sync_hot_reload(&mut world);
    let (_, token_stats) =
        alloc_counter::measure(|| regia_editor::design_tokens::sync_hot_reload(&mut world));
    assert_eq!(
        token_stats.allocs, 0,
        "a second token sync with the same roots allocated {}",
        token_stats.allocs
    );

    let ctx = egui::Context::default();
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
    for n in 0..6 {
        let mut raw = egui::RawInput {
            screen_rect: Some(rect),
            time: Some(f64::from(n) / 60.0),
            predicted_dt: 1.0 / 60.0,
            ..Default::default()
        };
        raw.viewports.insert(
            egui::ViewportId::ROOT,
            egui::ViewportInfo {
                inner_rect: Some(rect),
                ..Default::default()
            },
        );
        // A font install queues a texture update. Dropping that update unapplied fails a debug
        // assertion in epaint; this test does not own a renderer, so it discards the update.
        let mut output = ctx.run_ui(raw, |_| {});
        output.textures_delta.clear();
        regia_editor::theme::sync(&ctx, &world);
    }
    let (_, theme_stats) = alloc_counter::measure(|| regia_editor::theme::sync(&ctx, &world));
    assert_eq!(
        theme_stats.allocs, 0,
        "a settled theme sync allocated {}",
        theme_stats.allocs
    );
    let mut raw = egui::RawInput {
        screen_rect: Some(rect),
        time: Some(6.0 / 60.0),
        predicted_dt: 1.0 / 60.0,
        ..Default::default()
    };
    raw.viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            inner_rect: Some(rect),
            ..Default::default()
        },
    );
    let mut output = ctx.run_ui(raw, |_| {});
    output.textures_delta.clear();
}

/// The text of one `budgets.ron` entry, from its `name` line through the entry's closing.
fn budget_entry<'a>(text: &'a str, name: &str) -> &'a str {
    let marker = format!("name: \"{name}\"");
    let at = text
        .find(&marker)
        .unwrap_or_else(|| panic!("docs/perf/budgets.ron has no row {name}"));
    let rest = &text[at + marker.len()..];
    let end = rest.find("\n        (").unwrap_or(rest.len());
    &rest[..end]
}

/// The shell-frame allocation count (empty project, 10k entities) is printed by
/// `perf_count_editor_shell_idle_frame`, whose only assert is `allocs > 0`. A `Count` ceiling in
/// the registry is what fails a change that puts the full-pane clone back (ADR-10854).
#[test]
fn review10854_shell_idle_frame_budget_is_a_count_ceiling() {
    let text = include_str!("../../../docs/perf/budgets.ron");
    for name in [
        "editor_shell_idle_frame_0_bytes",
        "editor_shell_idle_frame_10000_bytes",
    ] {
        let entry = budget_entry(text, name);
        assert!(
            entry.contains("budget: Count("),
            "{name} must be a Count ceiling, not missing or Unbudgeted: {entry}"
        );
    }
}

/// `editor_undo_history_256_*` still says the history panel calls `UndoStack::history` on every
/// draw. ADR-10809 caches the rows; the note describes the cost that caching removed (ADR-10854).
#[test]
fn review10854_undo_history_budget_note_matches_the_cached_panel() {
    let text = include_str!("../../../docs/perf/budgets.ron");
    let entry = budget_entry(text, "editor_undo_history_256_bytes");
    let panel = budget_entry(text, "editor_undo_history_panel_64_bytes");
    let stale_history = entry.contains("every draw");
    let stale_panel = panel.contains("above the clip");
    assert!(
        !stale_history && !stale_panel,
        "history note still says every draw: {stale_history}; panel note still says rows above the clip are built: {stale_panel}\n256: {entry}\npanel: {panel}"
    );
}

/// An unchanged preference generation must not clone the saved settings every UI frame.
#[test]
fn unchanged_preferences_allocate_nothing() {
    use regia_editor::editor_prefs::{EditorPreferences, PrefValue, apply_prefs};
    let mut world = World::new();
    world.insert_resource(EditorPreferences::default());
    assert!(apply_prefs(None, &mut world).is_empty());
    let (changed, stats) = alloc_counter::measure(|| apply_prefs(None, &mut world));
    assert!(changed.is_empty());
    assert_eq!(stats.allocs, 0, "an unchanged generation only reads its stamp");

    world
        .resource_mut::<EditorPreferences>()
        .set("camera.fly_speed", &PrefValue::Float(20.0))
        .expect("known preference");
    assert_eq!(apply_prefs(None, &mut world), ["camera.fly_speed"]);
    let (changed, stats) = alloc_counter::measure(|| apply_prefs(None, &mut world));
    assert!(changed.is_empty());
    assert_eq!(stats.allocs, 0, "the changed generation settles too");
}

/// The macOS menu bar refreshes every native menu entry's enabled state each frame. A refresh
/// resolves no paths and clones nothing, so it allocates nothing; the table is built for the Mac
/// menu layout on every host so the cost is checked everywhere.
#[test]
fn native_menu_refresh_allocates_nothing() {
    use regia_editor::os_input::{KeyOs, NativeMenuStates, native_menus};
    let items = regia_editor::menus::menu_tree();
    let menus = native_menus(&items, KeyOs::Mac, "Regia Engine");
    let states = NativeMenuStates::new(&menus, items);
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(std::path::PathBuf::from("project")),
    });
    let mut flags = Vec::new();
    states.fill(&world, &mut flags);
    assert_eq!(flags.len(), states.len());
    assert!(!states.is_empty(), "the Mac menu bar lists the editor's items");
    let (_, stats) = alloc_counter::measure(|| states.fill(&world, &mut flags));
    assert_eq!(
        stats.allocs,
        0,
        "a refresh of {} entries allocated {} times",
        states.len(),
        stats.allocs
    );
}

/// The shell calls `sync_native_menu_enabled` every frame. On macOS it refreshes the native menu
/// bar; once its lookup table and flag buffers exist, a refresh allocates nothing. On other hosts
/// the call does nothing.
#[test]
fn warm_native_menu_sync_allocates_nothing() {
    use regia_editor::os_input::sync_native_menu_enabled;
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(std::path::PathBuf::from("project")),
    });
    sync_native_menu_enabled(&world);
    sync_native_menu_enabled(&world);
    let (_, stats) = alloc_counter::measure(|| sync_native_menu_enabled(&world));
    assert_eq!(
        stats.allocs, 0,
        "a warm menu bar refresh allocated {} times ({} bytes)",
        stats.allocs, stats.bytes
    );
}

/// Panel keys are immutable metadata; a settled title lookup only owns its returned text.
#[test]
fn settled_panel_titles_allocate_only_the_returned_strings() {
    use regia_editor::editor_layout::BUILT_IN_PANELS;
    use regia_editor::shell::{InstancedPanel, MAX_PANEL_INSTANCE, Panel};
    let panels: Vec<Panel> = BUILT_IN_PANELS
        .iter()
        .copied()
        .chain(
            InstancedPanel::ALL
                .into_iter()
                .flat_map(|kind| (1..=MAX_PANEL_INSTANCE).filter_map(move |n| kind.instance(n))),
        )
        .collect();
    for panel in &panels {
        assert!(!panel.display_title().is_empty());
    }
    let (_, stats) = alloc_counter::measure(|| {
        for panel in &panels {
            std::hint::black_box(panel.display_title());
        }
    });
    assert_eq!(stats.allocs, panels.len() as u64, "no per-draw key construction");

    // Only the immutable key may be cached: a selected language or replacement catalog
    // must still change the displayed title on the very next call.
    let english = Panel::Viewport.display_title();
    regia_editor::l10n::with(|state| {
        assert!(state.add_catalog("fr", "ed-panel-viewport = Vue\ned-panel-outliner-1 = Arbre 1\n"));
        state.set_language("fr");
    });
    assert_eq!(Panel::Viewport.display_title(), "Vue");
    assert_eq!(
        Panel::ExtensionPanel("test", "Extension title").display_title(),
        "Extension title"
    );
    assert_eq!(
        Panel::UtilityPanel("test", "Utility title").display_title(),
        "Utility title"
    );
    assert_eq!(
        Panel::Instance(InstancedPanel::Outliner, 1).display_title(),
        "Arbre 1"
    );
    regia_editor::l10n::with(|state| {
        assert!(state.add_catalog("fr", "ed-panel-viewport = Nouvelle vue\n"));
    });
    assert_eq!(Panel::Viewport.display_title(), "Nouvelle vue");
    regia_editor::l10n::with(|state| {
        state.set_language("en");
    });
    assert_eq!(Panel::Viewport.display_title(), english);
}

/// The shortcut dispatch reads the built-in chords every UI frame: parsing them owns nothing.
#[test]
fn built_in_shortcuts_parse_without_allocating() {
    use regia_editor::command_palette::{COMMANDS, GLOBAL_SHORTCUT_COMMANDS, KeyChord, find};
    // Some shortcut texts are for display only (not a single chord); the ones that bind a chord
    // are the ones the dispatch reads.
    let shortcuts: Vec<&'static str> = COMMANDS
        .iter()
        .map(|def| def.shortcut)
        .filter(|s| KeyChord::parse(s).is_some())
        .collect();
    assert!(shortcuts.len() >= 10, "{shortcuts:?}");
    for id in GLOBAL_SHORTCUT_COMMANDS {
        let def = find(id).expect("global shortcut command");
        assert!(
            KeyChord::parse(def.shortcut).is_some(),
            "{id}: {:?}",
            def.shortcut
        );
    }
    let (_, stats) = alloc_counter::measure(|| {
        for s in &shortcuts {
            std::hint::black_box(KeyChord::parse(std::hint::black_box(s)));
        }
    });
    assert_eq!(stats.allocs, 0, "{} built-in shortcuts", shortcuts.len());
}

/// Every visible Outliner row reads its tree's columns and its row color: neither may copy.
#[test]
fn outliner_row_view_state_reads_own_nothing() {
    use regia_editor::outliner_columns::{Column, ColumnSet, MAIN_TREE, OutlinerViewState};
    use regia_scene::components::EntityGuid;
    let mut state = OutlinerViewState::default();
    let guid = EntityGuid::new_random();
    let mut tagged = ColumnSet::default();
    tagged.set_shown(Column::Tags, true);
    state.trees.insert("outliner#1".to_owned(), tagged.clone());
    // The first read builds the shared default once.
    assert_eq!(state.columns_ref(MAIN_TREE), &ColumnSet::default());
    let (_, stats) = alloc_counter::measure(|| {
        std::hint::black_box(state.columns_ref(MAIN_TREE));
        std::hint::black_box(state.columns_ref("outliner#1"));
        std::hint::black_box(state.color_of(&guid));
    });
    assert_eq!(
        stats.allocs, 0,
        "borrowed columns, no guid key without row colors"
    );
    assert_eq!(state.columns_ref("outliner#1"), &tagged);
    assert_eq!(state.columns("outliner#1"), tagged);

    state.colors.insert(guid.to_string(), "red".to_owned());
    assert_eq!(state.color_of(&guid), Some("red"));
    assert_eq!(state.color_of(&EntityGuid::new_random()), None);
}

#[test]
fn play_button_mode_reads_do_not_allocate() {
    use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
    use regia_editor::play_memory::{self, DEFAULT_MODE_PREF, PlayLaunch};

    for launch in PlayLaunch::ALL {
        let mut prefs = EditorPreferences::default();
        prefs
            .set(DEFAULT_MODE_PREF, &PrefValue::Text(launch.as_str().to_owned()))
            .expect("registered play-mode preference");
        let mut world = World::new();
        world.insert_resource(prefs);
        assert_eq!(play_memory::default_mode(&world), launch);
        assert_eq!(play_memory::button_mode(&world), launch);

        let (modes, stats) = alloc_counter::measure(|| {
            let world = std::hint::black_box(&world);
            (play_memory::default_mode(world), play_memory::button_mode(world))
        });
        assert_eq!(modes, (launch, launch));
        assert_eq!(
            stats.allocs, 0,
            "reading the selected mode is an idle-frame operation"
        );
        assert_eq!(stats.bytes, 0, "reading the selected mode borrows its text");
    }
}

/// The UI preview menu mirror is refreshed every frame; once it shows the current themes and locales, a refresh
/// builds nothing (the built-in theme names are not copied out of the theme set each frame).
#[test]
fn settled_ui_preview_sync_allocates_nothing() {
    use regia_editor::ui_theme_preview::{UiPreviewMenu, sync_frame, theme_names};

    // No runtime UI anywhere (the built-in names), then a play world with its own loaded set.
    let mut edit = World::new();
    sync_frame(&mut edit, None);
    sync_frame(&mut edit, None);
    let (_, stats) = alloc_counter::measure(|| sync_frame(std::hint::black_box(&mut edit), None));
    assert_eq!(
        stats.allocs, 0,
        "a settled preview menu refresh is an idle-frame operation"
    );
    assert_eq!(edit.resource::<UiPreviewMenu>().themes, theme_names(&edit, None));
    assert!(!edit.resource::<UiPreviewMenu>().themes.is_empty());

    let mut play = World::new();
    play.insert_resource(regia_ui::UiThemes::default());
    sync_frame(&mut edit, Some(&mut play));
    sync_frame(&mut edit, Some(&mut play));
    let (_, stats) = alloc_counter::measure(|| {
        sync_frame(
            std::hint::black_box(&mut edit),
            Some(std::hint::black_box(&mut play)),
        );
    });
    assert_eq!(
        stats.allocs, 0,
        "the play-world mirror is copied only when it differs"
    );
    assert_eq!(
        play.resource::<UiPreviewMenu>(),
        edit.resource::<UiPreviewMenu>(),
        "both worlds hold the same mirror"
    );
}

/// The configuration checks run every frame; with nothing changed they find no changed entity without building a
/// query per watched component type.
#[test]
fn idle_config_checks_update_allocates_nothing() {
    use regia_editor::config_checks;

    let mut world = World::new();
    world.spawn(regia_render::PointLight::default());
    world.spawn(regia_physics::Collider::default());
    config_checks::update(&mut world);
    config_checks::update(&mut world);
    let (evaluated, stats) =
        alloc_counter::measure(|| config_checks::update(std::hint::black_box(&mut world)));
    assert_eq!(evaluated, 0, "nothing changed");
    assert_eq!(
        stats.allocs, 0,
        "an idle configuration-check update is an idle-frame operation"
    );

    // A change is still seen.
    let light = world.spawn(regia_render::PointLight::default()).id();
    config_checks::update(&mut world);
    {
        use regia_ecs::prelude::DetectChangesMut as _;
        world
            .entity_mut(light)
            .get_mut::<regia_render::PointLight>()
            .expect("light")
            .set_changed();
    }
    assert_eq!(
        config_checks::update(&mut world),
        1,
        "the changed light is re-checked"
    );
}
