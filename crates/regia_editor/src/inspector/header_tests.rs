// SPDX-License-Identifier: MPL-2.0
//! Inspector header tests (ADR-12781): the entity name field (INS-01), the stored section state
//! with Expand all, Collapse all and Open modified (INS-02), and revealing a field (INS-08), driven
//! through egui input and read back from the AccessKit tree and the painted shapes.

use regia_ecs::attrs::Category;
use regia_ecs::reflect::TypePath;
use regia_render::PointLight;
use regia_scene::prelude::{Name, Transform};
use regia_scene::unique_name::UniqueName;

use super::reveal::{HIGHLIGHT_FRAMES, InspectorReveal};
use super::sections::{InspectorSections, SECTIONS_FILE, SectionsMode};
use super::*;
use crate::editor_prefs::EditorConfigPaths;

/// A component whose fields carry categories.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Hatch {
    #[reflect(@Category("Audio"))]
    creak_volume: f32,
    open_angle: f32,
    #[reflect(@Category("Motion"))]
    swing_speed: f32,
}

fn app() -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<PointLight>();
    app.register_type::<Hatch>();
    app.register_type::<UniqueName>();
    app.init_resource::<UndoStack>();
    app
}

fn select(world: &mut World, entity: Entity) {
    let mut selection = Selection::default();
    selection.select(entity, crate::selection::SelectMode::Replace);
    world.insert_resource(selection);
}

fn raw(events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 1400.0),
        )),
        events,
        ..Default::default()
    }
}

fn tree_of(output: egui::FullOutput) -> egui::accesskit::TreeUpdate {
    output
        .platform_output
        .accesskit_update
        .unwrap_or_else(|| egui::accesskit::TreeUpdate {
            nodes: Vec::new(),
            tree: None,
            focus: egui::accesskit::NodeId(0),
            tree_id: egui::accesskit::TreeId::ROOT,
        })
}

/// One Inspector frame with `events`; returns the full output.
fn frame_full(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::FullOutput {
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let mut output = ctx.run_ui(raw(events), |ui| inspector_panel(ui, world));
    output.textures_delta.clear();
    output
}

/// One Inspector frame with `events`; returns the AccessKit tree.
fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
    tree_of(frame_full(ctx, world, events))
}

fn key(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn texts(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .flat_map(|(_, node)| [node.label(), node.value()])
        .flatten()
        .map(str::to_owned)
        .collect()
}

fn has(update: &egui::accesskit::TreeUpdate, text: &str) -> bool {
    texts(update).iter().any(|t| t == text)
}

fn mentions(update: &egui::accesskit::TreeUpdate, text: &str) -> bool {
    texts(update).iter().any(|t| t.contains(text))
}

/// The centre of the first node labeled `label` (or whose label starts with it, `prefix`).
fn find(update: &egui::accesskit::TreeUpdate, label: &str, prefix: bool) -> Option<egui::Pos2> {
    update.nodes.iter().find_map(|(_, node)| {
        let text = node.label()?;
        let named = if prefix {
            text.starts_with(label)
        } else {
            text == label
        };
        let bounds = node.bounds()?;
        named.then(|| {
            egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            )
        })
    })
}

/// The label of the node with keyboard focus.
fn focused(update: &egui::accesskit::TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_owned))
}

/// The value of the node labeled `label`.
fn value_of(update: &egui::accesskit::TreeUpdate, label: &str) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(_, node)| node.label() == Some(label))
        .and_then(|(_, node)| node.value().map(str::to_owned))
}

fn press(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::default(),
    }
}

fn click(ctx: &egui::Context, world: &mut World, pos: egui::Pos2) {
    frame(ctx, world, vec![egui::Event::PointerMoved(pos), press(pos, true)]);
    frame(ctx, world, vec![press(pos, false)]);
}

fn click_label(ctx: &egui::Context, world: &mut World, label: &str) {
    let tree = frame(ctx, world, Vec::new());
    let pos = find(&tree, label, false).unwrap_or_else(|| panic!("{label}: {:?}", texts(&tree)));
    click(ctx, world, pos);
}

fn name_of(world: &World, entity: Entity) -> String {
    world
        .get::<Name>(entity)
        .map(|n| n.as_str().to_owned())
        .unwrap_or_default()
}

/// A pending name edit must never rename a newly selected entity.
#[test]
fn changing_selection_during_a_name_edit_does_not_rename_the_new_entity() {
    let mut app = app();
    let first = app
        .world_mut()
        .spawn((Name::new("First"), Transform::default()))
        .id();
    let second = app
        .world_mut()
        .spawn((Name::new("Second"), Transform::default()))
        .id();
    let ctx = egui::Context::default();
    let world = app.world_mut();
    select(world, first);
    frame(
        &ctx,
        world,
        vec![egui::Event::PointerMoved(egui::pos2(450.0, 700.0))],
    );
    let tree = frame(&ctx, world, vec![key(egui::Key::F2)]);
    assert_eq!(focused(&tree).as_deref(), Some("Entity name"));
    frame(&ctx, world, vec![egui::Event::Text("Draft".into())]);
    assert_eq!(name_of(world, first), "First");

    select(world, second);
    frame(&ctx, world, vec![key(egui::Key::Enter)]);
    frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, second), "Second");
    assert_eq!(
        name_of(world, first),
        "Draft",
        "leaving commits the original edit"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    world.resource_scope(|world, mut stack: Mut<UndoStack>| assert!(stack.undo(world)));
    assert_eq!(name_of(world, first), "First");
    assert_eq!(name_of(world, second), "Second");
}

/// Hiding the single-entity Inspector finishes its pending name edit once.
#[test]
fn clearing_selection_during_a_name_edit_commits_the_original_entity() {
    let mut app = app();
    let entity = app
        .world_mut()
        .spawn((Name::new("First"), Transform::default()))
        .id();
    let ctx = egui::Context::default();
    let world = app.world_mut();
    select(world, entity);
    frame(
        &ctx,
        world,
        vec![egui::Event::PointerMoved(egui::pos2(450.0, 700.0))],
    );
    let tree = frame(&ctx, world, vec![key(egui::Key::F2)]);
    assert_eq!(focused(&tree).as_deref(), Some("Entity name"));
    frame(&ctx, world, vec![egui::Event::Text("Draft".into())]);

    world.insert_resource(Selection::default());
    frame(&ctx, world, Vec::new());
    frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, entity), "Draft");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    world.resource_scope(|world, mut stack: Mut<UndoStack>| assert!(stack.undo(world)));
    assert_eq!(name_of(world, entity), "First");
}

/// INS-01: the name field at the top of the Inspector renames the entity with one undo step; F2
/// puts the cursor in it only while the Inspector has the pointer or the keyboard focus; a blank
/// name and a taken unique name are refused with their reason; Escape restores the name.
#[test]
fn ins01_name_field_renames_with_undo_and_f2_focuses_it() {
    let mut app = app();
    let thing = app
        .world_mut()
        .spawn((Name::new("Thing"), Transform::default()))
        .id();
    let other = app
        .world_mut()
        .spawn((Name::new("Other"), Transform::default()))
        .id();
    let ctx = egui::Context::default();
    let world = app.world_mut();
    select(world, thing);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(
        value_of(&tree, "Entity name").as_deref(),
        Some("Thing"),
        "{:?}",
        texts(&tree)
    );

    // F2 with neither the pointer nor the keyboard focus in the Inspector does nothing.
    let tree = frame(&ctx, world, vec![key(egui::Key::F2)]);
    assert_ne!(focused(&tree).as_deref(), Some("Entity name"));

    // F2 with the pointer over the Inspector focuses the field with the name selected: typing
    // replaces it, Enter commits one undo step.
    let over = egui::pos2(450.0, 700.0);
    frame(&ctx, world, vec![egui::Event::PointerMoved(over)]);
    let tree = frame(&ctx, world, vec![key(egui::Key::F2)]);
    assert_eq!(focused(&tree).as_deref(), Some("Entity name"));
    let depth = world.resource::<UndoStack>().undo_depth();
    frame(&ctx, world, vec![egui::Event::Text("Lamp".into())]);
    assert_eq!(name_of(world, thing), "Thing", "nothing renames while typing");
    frame(&ctx, world, vec![key(egui::Key::Enter)]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, thing), "Lamp");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth + 1,
        "one undo step"
    );
    assert_eq!(value_of(&tree, "Entity name").as_deref(), Some("Lamp"));
    world.resource_scope(|world, mut stack: Mut<UndoStack>| assert!(stack.undo(world)));
    assert_eq!(name_of(world, thing), "Thing", "undo restores the name");
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(value_of(&tree, "Entity name").as_deref(), Some("Thing"));
    let depth = world.resource::<UndoStack>().undo_depth();

    // A blank name is refused with its reason.
    let tree = frame(&ctx, world, vec![key(egui::Key::F2)]);
    assert_eq!(focused(&tree).as_deref(), Some("Entity name"), "F2 again");
    let tree = frame(&ctx, world, vec![key(egui::Key::Backspace)]);
    assert_eq!(
        value_of(&tree, "Entity name").as_deref(),
        Some(""),
        "the selected name is deleted"
    );
    frame(&ctx, world, vec![key(egui::Key::Enter)]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, thing), "Thing");
    assert!(mentions(&tree, "the name is blank"), "{:?}", texts(&tree));
    let tree = frame(&ctx, world, Vec::new());
    assert!(
        mentions(&tree, "the name is blank"),
        "the refusal stays after egui's repeated lost-focus frame: {:?}",
        texts(&tree)
    );

    // Escape discards the edit and the refusal.
    frame(&ctx, world, vec![key(egui::Key::F2)]);
    frame(&ctx, world, vec![egui::Event::Text("Zed".into())]);
    frame(&ctx, world, vec![key(egui::Key::Escape)]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, thing), "Thing");
    assert!(!mentions(&tree, "the name is blank"));
    assert_eq!(value_of(&tree, "Entity name").as_deref(), Some("Thing"));

    // An entity marked unique cannot take the name of another marked entity.
    world.entity_mut(thing).insert(UniqueName);
    world.entity_mut(other).insert(UniqueName);
    frame(&ctx, world, vec![key(egui::Key::F2)]);
    frame(&ctx, world, vec![egui::Event::Text("Other".into())]);
    frame(&ctx, world, vec![key(egui::Key::Enter)]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(name_of(world, thing), "Thing");
    assert!(mentions(&tree, "already named Other"), "{:?}", texts(&tree));
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth,
        "refusals push nothing"
    );

    // The palette's Rename focuses the field without a key.
    frame(&ctx, world, vec![egui::Event::PointerGone]);
    let status = crate::command_palette::run(world, "inspector.rename").expect("command");
    assert!(status.contains("Rename"), "{status}");
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(focused(&tree).as_deref(), Some("Entity name"));
}

/// INS-02: Expand all, Collapse all and Open modified in the Inspector header (and the palette)
/// set every component and category section; header clicks are stored too; the state is per
/// component kind and kept in the user's `inspector_sections.ron` across sessions.
#[test]
fn ins02_section_commands_set_and_keep_the_open_state() {
    let config = regia_test_utils::unique_temp_dir("inspector-sections-ui");
    let mut app = app();
    app.insert_resource(EditorConfigPaths::at(&config));
    let gate = app
        .world_mut()
        .spawn((
            Name::new("Gate"),
            Transform::default(),
            Hatch::default(),
            PointLight {
                intensity: PointLight::default().intensity + 50.0,
                ..PointLight::default()
            },
        ))
        .id();
    let ctx = egui::Context::default();
    let world = app.world_mut();
    select(world, gate);
    let tree = frame(&ctx, world, Vec::new());
    assert!(
        has(&tree, "translation"),
        "the Transform starts open: {:?}",
        texts(&tree)
    );
    assert!(!has(&tree, "open_angle"), "other components start closed");

    click_label(&ctx, world, "Expand all sections");
    let tree = frame(&ctx, world, Vec::new());
    for field in [
        "translation",
        "open_angle",
        "creak_volume",
        "swing_speed",
        "intensity",
    ] {
        assert!(has(&tree, field), "{field} after Expand all: {:?}", texts(&tree));
    }

    click_label(&ctx, world, "Collapse all sections");
    let tree = frame(&ctx, world, Vec::new());
    for field in ["translation", "open_angle", "intensity"] {
        assert!(!has(&tree, field), "{field} after Collapse all");
    }

    click_label(&ctx, world, "Open only the sections holding changed values");
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "intensity"), "the modified light opens");
    assert!(!has(&tree, "open_angle"), "the default hatch stays closed");
    assert!(!has(&tree, "translation"), "the default transform stays closed");

    // A header click is stored: the hatch opens, its categories stay as they were (closed).
    click_label(&ctx, world, "Hatch");
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "open_angle"));
    assert!(
        !has(&tree, "creak_volume"),
        "Audio stayed closed: {:?}",
        texts(&tree)
    );
    click_label(&ctx, world, "Audio");
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "creak_volume"), "Audio opened by its header");
    assert!(!has(&tree, "swing_speed"), "Motion stayed closed");
    let hatch = Hatch::type_path();
    let state = world.resource::<InspectorSections>();
    assert!(state.component_open(hatch));
    assert!(state.category_open(hatch, "Audio"));
    assert!(!state.category_open(hatch, "Motion"));

    // The palette runs the same commands on the inspected entity.
    for (id, mode) in [
        ("inspector.collapse_all", SectionsMode::Collapse),
        ("inspector.expand_all", SectionsMode::Expand),
        ("inspector.open_modified", SectionsMode::Modified),
    ] {
        let def = crate::command_palette::find(id).expect("in the palette");
        assert_eq!(def.category, "Inspector");
        let status = crate::command_palette::run(world, id).expect("runs");
        assert!(status.contains(mode.name()), "{status}");
    }
    assert!(!world.resource::<InspectorSections>().component_open(hatch));
    assert!(
        world
            .resource::<InspectorSections>()
            .component_open(PointLight::type_path())
    );

    // Kept across sessions: a fresh editor reads the same state.
    let text = std::fs::read_to_string(config.join(SECTIONS_FILE)).expect("written");
    assert!(text.contains("format_version: 1"), "{text}");
    let mut next = World::new();
    next.insert_resource(EditorConfigPaths::at(&config));
    sections::ensure_loaded(&mut next);
    let state = next.resource::<InspectorSections>();
    assert!(!state.component_open(hatch));
    assert!(state.component_open(PointLight::type_path()));
    assert!(!state.component_open(Transform::type_path()));
    assert!(!state.category_open(hatch, "Audio"));
    // View state: nothing on the undo stack.
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    let _ = std::fs::remove_dir_all(&config);
}

/// Whether the frame painted the reveal highlight.
fn painted_highlight(ctx: &egui::Context, output: &egui::FullOutput) -> bool {
    let tokens = crate::theme::ui_tokens(ctx);
    let fill = tokens.accents.select.gamma_multiply(0.3);
    output.shapes.iter().any(|clipped| match &clipped.shape {
        egui::Shape::Rect(rect) => rect.fill == fill,
        _ => false,
    })
}

/// INS-08: revealing a field selects its entity, clears the search, opens the component and the
/// field's category, scrolls the row into view and highlights it for a fixed number of frames;
/// a configuration warning's **Show field** in the Problems panel reveals the field its fix hint
/// names.
#[test]
fn ins08_reveal_opens_scrolls_and_highlights_a_field() {
    let mut app = app();
    let gate = app
        .world_mut()
        .spawn((Name::new("Gate"), Transform::default(), Hatch::default()))
        .id();
    let lamp = app
        .world_mut()
        .spawn((
            Name::new("Lamp"),
            Transform::default(),
            PointLight {
                intensity: 0.0,
                ..PointLight::default()
            },
        ))
        .id();
    let ctx = egui::Context::default();
    let world = app.world_mut();
    select(world, lamp);
    world.insert_resource(super::search::InspectorSearch {
        query: "range".into(),
        ..Default::default()
    });
    sections::ensure_loaded(world);
    sections::set_all(world, gate, SectionsMode::Collapse);
    let output = frame_full(&ctx, world, Vec::new());
    assert!(!painted_highlight(&ctx, &output));

    let revealed = reveal::request_reveal(world, Some(gate), "Hatch", "swing_speed").expect("reveal");
    assert_eq!(revealed.category.as_deref(), Some("Motion"));
    assert_eq!(world.resource::<Selection>().primary(), Some(gate));
    assert_eq!(
        *world.resource::<super::search::InspectorSearch>(),
        super::search::InspectorSearch::default(),
        "the search is cleared"
    );
    let output = frame_full(&ctx, world, Vec::new());
    assert!(painted_highlight(&ctx, &output), "the row is highlighted");
    let tree = tree_of(output);
    let row = find(&tree, "swing_speed", false).unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    assert!(row.y >= 0.0 && row.y <= 1400.0, "on screen: {row:?}");
    assert!(!has(&tree, "creak_volume"), "only the field's own category opens");
    let state = world.resource::<InspectorReveal>();
    assert!(state.scrolled, "scrolled once");
    assert_eq!(state.frames, 1);
    for _ in 0..HIGHLIGHT_FRAMES {
        frame(&ctx, world, Vec::new());
    }
    assert!(
        world.get_resource::<InspectorReveal>().is_none(),
        "the reveal ends"
    );
    let output = frame_full(&ctx, world, Vec::new());
    assert!(!painted_highlight(&ctx, &output));

    // Refusals.
    let code = |world: &mut World, component: &str, path: &str| {
        reveal::request_reveal(world, Some(gate), component, path)
            .err()
            .map(|(code, _)| code)
    };
    assert_eq!(code(world, "Hatch", "nope"), Some("path_unknown"));
    assert_eq!(code(world, "Hatch", " "), Some("path_required"));
    assert_eq!(code(world, "NoSuchThing", "x"), Some("type_unknown"));
    assert_eq!(code(world, "PointLight", "intensity"), Some("component_missing"));

    // The Problems panel's Show field reveals the field the warning's fix hint names.
    assert_eq!(
        crate::config_checks::warning_field(world, lamp, "light_zero_intensity"),
        Some((PointLight::type_path(), "intensity"))
    );
    assert_eq!(
        crate::config_checks::warning_field(world, lamp, "rigid_body_without_collider"),
        None
    );
    world.insert_resource(crate::asset_panels::AssetPanels::default());
    let problems = egui::Context::default();
    problems.enable_accesskit();
    let draw = |events: Vec<egui::Event>, world: &mut World| {
        let mut input = raw(events);
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        ));
        let mut output = problems.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| crate::asset_panels::problems_panel(ui, world));
        });
        output.textures_delta.clear();
        tree_of(output)
    };
    let tree = draw(Vec::new(), world);
    let button = find(&tree, "Show field", true).unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    draw(
        vec![egui::Event::PointerMoved(button), press(button, true)],
        world,
    );
    draw(vec![press(button, false)], world);
    let state = world.resource::<InspectorReveal>();
    assert_eq!(state.entity, lamp);
    assert_eq!(state.type_path, PointLight::type_path());
    assert_eq!(state.path, "intensity");
    assert_eq!(world.resource::<Selection>().primary(), Some(lamp));
    let output = frame_full(&ctx, world, Vec::new());
    assert!(
        painted_highlight(&ctx, &output),
        "the light's intensity row is highlighted"
    );
}
