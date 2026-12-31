// SPDX-License-Identifier: MPL-2.0
//! Inspector panel tests for property search, categories, Modified only, pinned fields, the lock,
//! pinned windows and the add-component picker (spec addendum § 7.1-7.3), driven through egui
//! input (keyboard where the control has a keyboard path) and read back from the AccessKit tree.

use regia_ecs::attrs::Category;
use regia_physics::Collider;
use regia_render::{MeshSource, PointLight};
use regia_scene::prelude::{Name, Transform};

use super::pinned::{InspectorLock, InspectorPins, PinnedInspectors};
use super::search::InspectorSearch;
use super::*;

/// A component whose fields carry categories (uncategorized ones mixed in).
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
struct Door {
    #[reflect(@Category("Audio"))]
    creak_volume: f32,
    open_angle: f32,
    #[reflect(@Category("Motion"))]
    swing_speed: f32,
    #[reflect(@Category("Audio"))]
    slam_volume: f32,
    locked: bool,
}

fn app() -> regia_app::App {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<MeshSource>();
    app.register_type::<PointLight>();
    app.register_type::<Collider>();
    app.register_type::<Door>();
    app.init_resource::<UndoStack>();
    app
}

fn select(world: &mut World, entity: Entity) {
    let mut selection = Selection::default();
    selection.select(entity, crate::selection::SelectMode::Replace);
    world.insert_resource(selection);
}

/// One inspector frame with `events`; returns the AccessKit tree.
fn frame(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) -> egui::accesskit::TreeUpdate {
    ctx.enable_accesskit();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 1400.0),
        )),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| inspector_panel(ui, world));
    output.textures_delta.clear();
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

/// The centre of the first node labeled (or valued) `text`.
fn find(update: &egui::accesskit::TreeUpdate, text: &str) -> Option<egui::Pos2> {
    update.nodes.iter().find_map(|(_, node)| {
        let named = node.label() == Some(text) || node.value() == Some(text);
        let bounds = node.bounds()?;
        named.then(|| {
            egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            )
        })
    })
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

fn press(pos: egui::Pos2, button: egui::PointerButton, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: egui::Modifiers::default(),
    }
}

fn click(ctx: &egui::Context, world: &mut World, pos: egui::Pos2, button: egui::PointerButton) {
    frame(
        ctx,
        world,
        vec![egui::Event::PointerMoved(pos), press(pos, button, true)],
    );
    frame(ctx, world, vec![press(pos, button, false)]);
}

fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// Ctrl+F with the pointer over the Inspector, then `text` typed: the keyboard path of search.
fn type_search(ctx: &egui::Context, world: &mut World, text: &str) -> egui::accesskit::TreeUpdate {
    frame(
        ctx,
        world,
        vec![
            egui::Event::PointerMoved(egui::pos2(400.0, 600.0)),
            key(egui::Key::F, egui::Modifiers::COMMAND),
        ],
    );
    frame(ctx, world, vec![egui::Event::Text(text.to_owned())]);
    frame(ctx, world, Vec::new())
}

fn lamp(world: &mut World, intensity: f32) -> Entity {
    world
        .spawn((
            Name::new("Lamp"),
            Transform::default(),
            PointLight {
                intensity,
                ..PointLight::default()
            },
        ))
        .id()
}

/// Item 1 acceptance: on a light, Ctrl+F then "int" shows intensity (its header expanded, the
/// other fields hidden); a non-contiguous "lgtclr" finds the light's color; Esc clears.
#[test]
fn ctrl_f_search_filters_fields_fuzzily_and_esc_clears() {
    let mut app = app();
    let entity = lamp(app.world_mut(), 900.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    assert!(!has(&tree, "intensity"), "the PointLight header starts closed");
    let tree = type_search(&ctx, world, "int");
    assert_eq!(
        world.resource::<InspectorSearch>().query,
        "int",
        "Ctrl+F focused the box"
    );
    assert!(has(&tree, "intensity"), "int shows intensity: {:?}", texts(&tree));
    for hidden in ["radius", "color", "translation", "scale"] {
        assert!(
            !has(&tree, hidden),
            "{hidden} hidden under int: {:?}",
            texts(&tree)
        );
    }
    // Select all and type the next query.
    frame(&ctx, world, vec![key(egui::Key::A, egui::Modifiers::COMMAND)]);
    frame(&ctx, world, vec![egui::Event::Text("lgtclr".into())]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(world.resource::<InspectorSearch>().query, "lgtclr");
    assert!(
        has(&tree, "color"),
        "lgtclr finds the light color: {:?}",
        texts(&tree)
    );
    assert!(!has(&tree, "intensity"));
    frame(&ctx, world, vec![key(egui::Key::Escape, egui::Modifiers::NONE)]);
    let tree = frame(&ctx, world, Vec::new());
    assert_eq!(
        world.resource::<InspectorSearch>().query,
        "",
        "Esc clears the search"
    );
    assert!(
        has(&tree, "translation"),
        "every field is back: {:?}",
        texts(&tree)
    );
}

/// Item 2: @Category fields draw under collapsible sub-headers in first-seen order, after the
/// uncategorized fields.
#[test]
fn categorized_fields_draw_under_sub_headers_after_the_uncategorized_ones() {
    let mut app = app();
    let entity = app
        .world_mut()
        .spawn((Name::new("Gate"), Transform::default(), Door::default()))
        .id();
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "Door").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    let y = |text: &str| {
        find(&tree, text)
            .unwrap_or_else(|| panic!("{text}: {:?}", texts(&tree)))
            .y
    };
    assert!(
        y("open_angle") < y("locked"),
        "uncategorized fields keep their order"
    );
    assert!(y("locked") < y("Audio"), "uncategorized fields come first");
    assert!(y("Audio") < y("creak_volume") && y("creak_volume") < y("slam_volume"));
    assert!(y("slam_volume") < y("Motion"), "categories in first-seen order");
    assert!(y("Motion") < y("swing_speed"));
    // Collapsing a category hides its fields.
    let audio = find(&tree, "Audio").expect("audio header");
    click(&ctx, world, audio, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    assert!(!has(&tree, "creak_volume"), "Audio collapsed: {:?}", texts(&tree));
    assert!(has(&tree, "swing_speed"));
}

/// Item 3: Modified only hides fields equal to the component's default (the shared helper in
/// `inspector::defaults`), and components with none.
#[test]
fn modified_only_hides_fields_equal_to_their_default() {
    let mut app = app();
    let entity = lamp(app.world_mut(), PointLight::default().intensity + 50.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let toggle = find(&tree, "Modified only").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, toggle, egui::PointerButton::Primary);
    assert!(world.resource::<InspectorSearch>().modified_only);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "intensity"), "{:?}", texts(&tree));
    assert!(
        !has(&tree, "radius"),
        "radius equals its default: {:?}",
        texts(&tree)
    );
    assert!(
        !has(&tree, "Transform"),
        "a default Transform has no modified field: {:?}",
        texts(&tree)
    );
}

/// Ctrl+F also works with the keyboard focus on an Inspector
/// widget and no pointer over the panel (a keyboard-only user).
#[test]
fn ctrl_f_with_the_keyboard_focus_in_the_inspector_focuses_search() {
    let mut app = app();
    let entity = lamp(app.world_mut(), 900.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    frame(&ctx, world, Vec::new());
    // Tab: the keyboard focus goes to the Inspector's first control (the lock), not the search.
    frame(&ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    let focused = ctx.memory(|m| m.focused());
    assert!(focused.is_some(), "Tab focused an Inspector control");
    assert_ne!(
        focused,
        Some(egui::Id::new(SEARCH_BOX_ID)),
        "not the search box yet"
    );
    assert!(ctx.pointer_hover_pos().is_none(), "no pointer over the panel");
    frame(&ctx, world, vec![key(egui::Key::F, egui::Modifiers::COMMAND)]);
    frame(&ctx, world, vec![egui::Event::Text("int".to_owned())]);
    frame(&ctx, world, Vec::new());
    assert_eq!(
        world.resource::<InspectorSearch>().query,
        "int",
        "Ctrl+F moved the keyboard focus to the search box"
    );
}

/// Item 4: right-click a field ▸ Pin to top pins it for the component type; a Pinned section
/// shows it at the top for every entity with that component, and the pins file is written.
#[test]
fn pin_to_top_shows_a_pinned_section_for_every_entity_with_the_component() {
    let config = regia_test_utils::unique_temp_dir("inspector-pins-ui");
    let mut app = app();
    app.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&config));
    let first = lamp(app.world_mut(), 10.0);
    let second = lamp(app.world_mut(), 20.0);
    select(app.world_mut(), first);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "PointLight").expect("header");
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    assert!(!has(&tree, "Pinned"));
    let label = find(&tree, "radius").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, label, egui::PointerButton::Secondary);
    let tree = frame(&ctx, world, Vec::new());
    let pin = find(&tree, "Pin to top").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, pin, egui::PointerButton::Primary);
    assert!(
        world
            .resource::<InspectorPins>()
            .is_pinned("regia_render::lights::PointLight", "radius")
    );
    let file = std::fs::read_to_string(config.join(pinned::PINS_FILE)).expect("pins file");
    assert!(file.contains("radius"), "{file}");
    select(world, second);
    let tree = frame(&ctx, world, Vec::new());
    let tree = if has(&tree, "Pinned") {
        tree
    } else {
        let header = find(&tree, "PointLight").expect("header");
        click(&ctx, world, header, egui::PointerButton::Primary);
        frame(&ctx, world, Vec::new())
    };
    let pinned_y = find(&tree, "Pinned")
        .unwrap_or_else(|| panic!("{:?}", texts(&tree)))
        .y;
    let first_field = find(&tree, "position").expect("position").y;
    assert!(pinned_y < first_field, "the Pinned section is at the top");
    // Each row has two nodes named radius (the label and the number's spoken name).
    let radius_y: Vec<f32> = tree
        .nodes
        .iter()
        .filter(|(_, node)| node.label() == Some("radius") || node.value() == Some("radius"))
        .filter_map(|(_, node)| node.bounds().map(|b| ((b.y0 + b.y1) / 2.0) as f32))
        .collect();
    assert!(
        radius_y.iter().any(|y| *y < first_field),
        "radius in the Pinned section: {radius_y:?}"
    );
    assert!(
        radius_y.iter().any(|y| *y > first_field),
        "radius still in place: {radius_y:?}"
    );
}

/// The field label the keyboard focus is on, if the focus is on one. A field label is a frameless
/// button (3216: egui keeps plain labels out of the Tab order), so its node is a `Button` named
/// after the field; a plain `Label` node counts too.
fn focused_label(tree: &egui::accesskit::TreeUpdate) -> Option<String> {
    use egui::accesskit::Role;
    tree.nodes
        .iter()
        .find(|(id, node)| *id == tree.focus && matches!(node.role(), Role::Label | Role::Button))
        .and_then(|(_, node)| node.label().or(node.value()).map(str::to_owned))
}

/// Pin to top has a keyboard path. Tab to a field's label,
/// Shift+F10 opens its menu, Tab reaches Pin to top and Enter pins the field.
#[test]
fn pin_to_top_works_from_the_keyboard() {
    let config = regia_test_utils::unique_temp_dir("inspector-pins-keys");
    let mut app = app();
    app.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&config));
    let entity = lamp(app.world_mut(), 10.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    // Setup only: open the PointLight header so its fields are drawn.
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "PointLight").expect("header");
    click(&ctx, world, header, egui::PointerButton::Primary);
    let mut tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "radius"), "{:?}", texts(&tree));
    // Keyboard from here on: Tab until the radius label has the focus.
    let mut tabs = 0;
    while focused_label(&tree).as_deref() != Some("radius") {
        assert!(tabs < 400, "Tab never reached the radius label");
        tree = frame(&ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        tabs += 1;
    }
    let tree = frame(&ctx, world, vec![key(egui::Key::F10, egui::Modifiers::SHIFT)]);
    assert!(
        has(&tree, "Pin to top"),
        "Shift+F10 opened the field menu: {:?}",
        texts(&tree)
    );
    // Tab walks the menu's items: the field tools (Copy value, Paste value, Copy as RON, Copy agent
    // path, Reset to default; 3216), Add to sequence, then Pin to top.
    let mut tree = tree;
    let mut steps = 0;
    while tree
        .nodes
        .iter()
        .find(|(id, _)| *id == tree.focus)
        .and_then(|(_, node)| node.label().or(node.value()))
        != Some("Pin to top")
    {
        assert!(steps < 12, "Tab never reached Pin to top: {:?}", texts(&tree));
        tree = frame(&ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        steps += 1;
    }
    frame(&ctx, world, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    assert!(
        world
            .resource::<InspectorPins>()
            .is_pinned("regia_render::lights::PointLight", "radius"),
        "Enter on Pin to top pinned the field"
    );
    let _ = std::fs::remove_dir_all(&config);
}

/// KI-ED-025: a component header's menu (Copy component, Paste, Reset, Remove) has a keyboard
/// path too: Tab to the header, Shift+F10 opens the menu under it, Tab reaches Copy component and
/// Enter copies the component (it was a right-click only).
#[test]
fn a_component_header_menu_opens_from_the_keyboard() {
    let mut app = app();
    let entity = lamp(app.world_mut(), 10.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let mut tree = frame(&ctx, world, Vec::new());
    let focused = |tree: &egui::accesskit::TreeUpdate| -> Option<String> {
        tree.nodes
            .iter()
            .find(|(id, _)| *id == tree.focus)
            .and_then(|(_, node)| node.label().or(node.value()))
            .map(str::to_owned)
    };
    let mut tabs = 0;
    while focused(&tree).as_deref() != Some("PointLight") {
        assert!(
            tabs < 400,
            "Tab never reached the PointLight header: {:?}",
            focused(&tree)
        );
        tree = frame(&ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        tabs += 1;
    }
    assert!(!has(&tree, "Copy component"), "the menu is closed before the key");
    let mut tree = frame(&ctx, world, vec![key(egui::Key::F10, egui::Modifiers::SHIFT)]);
    assert!(
        has(&tree, "Copy component"),
        "Shift+F10 opened the header menu: {:?}",
        texts(&tree)
    );
    let mut steps = 0;
    while focused(&tree).as_deref() != Some("Copy component") {
        assert!(steps < 12, "Tab never reached Copy component: {:?}", texts(&tree));
        tree = frame(&ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
        steps += 1;
    }
    frame(&ctx, world, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    assert!(
        world
            .get_resource::<super::clipboard::InspectorClipboard>()
            .is_some_and(|clip| clip.entry.as_ref().is_some_and(|entry| entry.is_component())),
        "Enter on Copy component copied the component"
    );
}

/// Item 5: the lock keeps the Inspector on its entity while the selection changes, and drops
/// when the entity is despawned; Open pinned inspector opens a floating window that closes with
/// its entity.
#[test]
fn the_lock_and_pinned_windows_follow_their_entity() {
    let mut app = app();
    let lamp_entity = lamp(app.world_mut(), 1.0);
    let other = app
        .world_mut()
        .spawn((Name::new("Rock"), Transform::default()))
        .id();
    select(app.world_mut(), lamp_entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let lock =
        find(&tree, "Lock the Inspector to this entity").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, lock, egui::PointerButton::Primary);
    assert_eq!(world.resource::<InspectorLock>().entity, Some(lamp_entity));
    select(world, other);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "Entity: Lamp"), "locked: {:?}", texts(&tree));
    let open = find(&tree, "Open pinned inspector").expect("open pinned");
    click(&ctx, world, open, egui::PointerButton::Primary);
    assert_eq!(world.resource::<PinnedInspectors>().windows, [lamp_entity]);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "Inspector: Lamp"), "window title: {:?}", texts(&tree));
    world.despawn(lamp_entity);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "Entity: Rock"), "the lock dropped: {:?}", texts(&tree));
    assert!(
        !has(&tree, "Inspector: Lamp"),
        "the window closed with its entity"
    );
    assert_eq!(world.resource::<InspectorLock>().entity, None);
    assert!(world.resource::<PinnedInspectors>().windows.is_empty());
}

/// Item 6: Add component… opens a search box (focused); typing filters, Enter adds the first
/// match as one undo step; a component already present is listed grayed with the reason.
#[test]
fn the_add_component_picker_searches_and_enter_adds() {
    let mut app = app();
    let entity = lamp(app.world_mut(), 1.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let add = find(&tree, "Add component…").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, add, egui::PointerButton::Primary);
    frame(&ctx, world, vec![egui::Event::Text("pointli".into())]);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "PointLight"), "{:?}", texts(&tree));
    assert!(
        texts(&tree).iter().any(|t| t.contains("already on this entity")),
        "the present type is grayed with its reason: {:?}",
        texts(&tree)
    );
    // Select all, type a new query, Enter adds the first available row.
    frame(&ctx, world, vec![key(egui::Key::A, egui::Modifiers::COMMAND)]);
    frame(&ctx, world, vec![egui::Event::Text("Collider".into())]);
    frame(&ctx, world, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    assert!(
        world.get::<Collider>(entity).is_some(),
        "Enter added the Collider"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    let picker = world.resource::<categories::AddComponentPicker>();
    assert!(!picker.open, "the picker closes after a pick");
    assert_eq!(
        picker.recent.first().map(String::as_str),
        Some("regia_physics::components::Collider")
    );
}

/// The per-object motion blur limit is a level component: the picker adds it and the panel
/// shows its fields.
#[test]
fn the_picker_adds_an_object_motion_blur_and_the_panel_shows_its_fields() {
    let mut app = app();
    crate::mesh_source::register_level_types(app.world_mut());
    let entity = app.world_mut().spawn(Transform::default()).id();
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let add = find(&tree, "Add component…").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, add, egui::PointerButton::Primary);
    frame(&ctx, world, vec![egui::Event::Text("ObjectMotionBlur".into())]);
    frame(&ctx, world, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    assert_eq!(
        world.get::<regia_render::ObjectMotionBlur>(entity),
        Some(&regia_render::ObjectMotionBlur::default())
    );
    let tree = frame(&ctx, world, Vec::new());
    assert!(!has(&tree, "scope"), "the new section starts closed");
    let header = find(&tree, "ObjectMotionBlur").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    // `Transform` above it has a `scale` too, so that field is looked for below the header.
    for field in ["scale", "scope", "keep_spin"] {
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.label().or(node.value()) == Some(field)
                    && node.bounds().is_some_and(|b| b.y0 as f32 > header.y)),
            "{field}: {:?}",
            texts(&tree)
        );
    }
}

/// Down in the picker's search box highlights
/// the next row that can be added and Enter adds that row (not the first match).
#[test]
fn down_then_enter_adds_the_highlighted_component() {
    let mut app = app();
    let entity = lamp(app.world_mut(), 1.0);
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let add = find(&tree, "Add component…").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, add, egui::PointerButton::Primary);
    frame(&ctx, world, Vec::new());
    // The rows the picker lists for this entity with no query.
    let present: std::collections::BTreeSet<String> = component_paths(world, entity).into_iter().collect();
    let entries = {
        let registry = world.resource::<regia_ecs::reflect::AppTypeRegistry>().clone();
        let registry = registry.read();
        categories::picker_entries(&registry, &present, "", &[])
    };
    let first = categories::enter_target(&entries, None)
        .expect("an addable row")
        .type_path;
    let second = categories::step_highlight(&entries, None, true).expect("a second row");
    assert_ne!(first, second, "the test needs two addable rows: {entries:?}");
    frame(
        &ctx,
        world,
        vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
    );
    frame(&ctx, world, Vec::new());
    assert_eq!(
        world
            .resource::<categories::AddComponentPicker>()
            .highlight
            .as_deref(),
        Some(second),
        "Down highlighted the next addable row"
    );
    frame(&ctx, world, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    frame(&ctx, world, Vec::new());
    let now = component_paths(world, entity);
    assert!(
        now.iter().any(|name| name == second),
        "Enter added the highlighted {second} (the first match is {first}): {now:?}"
    );
}

/// Item 6: an entity with many components gets a component filter box over the list.
#[test]
fn a_component_filter_narrows_a_long_component_list() {
    let mut app = app();
    let entity = app
        .world_mut()
        .spawn((
            Name::new("Busy"),
            Transform::default(),
            PointLight::default(),
            Collider::default(),
            MeshSource::new("builtin:cube", ""),
            Door::default(),
        ))
        .id();
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let filter = find(&tree, "Filter components").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, filter, egui::PointerButton::Primary);
    frame(&ctx, world, vec![egui::Event::Text("door".into())]);
    let tree = frame(&ctx, world, Vec::new());
    assert!(has(&tree, "Door"), "{:?}", texts(&tree));
    assert!(!has(&tree, "PointLight"), "{:?}", texts(&tree));
    assert!(!has(&tree, "Collider"));
}

/// A component under trial: experimental as a whole, one field already deprecated.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default, @regia_ecs::attrs::EditorStatus::Experimental)]
struct Trial {
    #[reflect(@regia_ecs::attrs::EditorStatus::Deprecated)]
    old_rate: f32,
    speed: f32,
}

/// INS-09: an experimental component draws its banner and its deprecated field a tag (named for
/// a screen reader); `editor.inspect_selection` reports both; the header's manual button queues
/// the same manual page and section `editor.help_context` answers for the component.
#[test]
fn ins09_component_header_opens_manual_and_status_banner_draws() {
    let mut app = app();
    app.register_type::<Trial>();
    let entity = app
        .world_mut()
        .spawn((
            Name::new("Rig"),
            Transform::default(),
            PointLight::default(),
            Trial::default(),
        ))
        .id();
    select(app.world_mut(), entity);
    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "Trial").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    assert!(
        has(
            &tree,
            "Trial is experimental: its fields and behavior may change."
        ),
        "{:?}",
        texts(&tree)
    );
    assert!(has(&tree, "old_rate is deprecated"), "{:?}", texts(&tree));
    assert!(!has(&tree, "speed is deprecated"));

    let out =
        crate::agent_ext::test_support::inspect_selection(world, &serde_json::json!({})).expect("inspect");
    let components = out["components"].as_array().expect("components");
    let trial = components
        .iter()
        .find(|c| c["component"] == "Trial")
        .unwrap_or_else(|| panic!("{out}"));
    assert_eq!(trial["status"], "experimental", "{trial}");
    let field = |path: &str| {
        trial["fields"]
            .as_array()
            .and_then(|fields| fields.iter().find(|f| f["path"] == path))
            .cloned()
            .unwrap_or_else(|| panic!("{path}: {trial}"))
    };
    assert_eq!(field("old_rate")["status"], "deprecated");
    assert!(field("speed").get("status").is_none());
    let light = components
        .iter()
        .find(|c| c["component"] == "PointLight")
        .unwrap_or_else(|| panic!("{out}"));
    assert!(light.get("status").is_none(), "{light}");

    // The PointLight header's manual button.
    world.remove_resource::<crate::about::PendingHelp>();
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "PointLight").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    let button =
        find(&tree, "Open the manual for PointLight").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, button, egui::PointerButton::Primary);
    let expected = crate::about::context_help_in(
        &crate::about::search_roots(),
        Some(crate::shell::Panel::Inspector),
        Some(&crate::about::HoveredField {
            component: "PointLight".into(),
            path: String::new(),
        }),
    );
    assert_eq!(expected.panel, Some("inspector"));
    assert!(
        expected.path.is_some(),
        "the repository's book is found: {expected:?}"
    );
    let queued = world
        .get_resource::<crate::about::PendingHelp>()
        .map(|pending| pending.0.clone());
    assert_eq!(queued, Some(expected));
}

#[derive(Component, Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Component, Default, @regia_ecs::attrs::EditorStatus::Deprecated)]
struct LegacyAnchor {
    #[reflect(@regia_ecs::attrs::VectorHandle)]
    target: regia_core::math::Vec3,
    #[reflect(@regia_ecs::attrs::EditorStatus::Experimental)]
    bias: f32,
}

#[test]
fn kib_editor_notification_services_lifecycle_badges_draw_in_multi_selection() {
    let mut app = app();
    app.register_type::<Trial>();
    app.register_type::<LegacyAnchor>();
    let a = app
        .world_mut()
        .spawn((
            Name::new("RigA"),
            Transform::default(),
            Trial::default(),
            LegacyAnchor {
                target: regia_core::math::Vec3::new(1.0, 2.0, 0.0),
                bias: 0.5,
            },
        ))
        .id();
    let b = app
        .world_mut()
        .spawn((
            Name::new("RigB"),
            Transform::default(),
            Trial::default(),
            LegacyAnchor::default(),
        ))
        .id();
    let mut selection = Selection::default();
    selection.select(a, crate::selection::SelectMode::Replace);
    selection.select(b, crate::selection::SelectMode::Add);
    app.world_mut().insert_resource(selection);

    let ctx = egui::Context::default();
    let world = app.world_mut();
    let tree = frame(&ctx, world, Vec::new());
    let header = find(&tree, "Trial").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, header, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    assert!(
        has(
            &tree,
            "Trial is experimental: its fields and behavior may change."
        ),
        "multi-selection inspector must draw @EditorStatus component banner: {:?}",
        texts(&tree)
    );
    let legacy = find(&tree, "LegacyAnchor").unwrap_or_else(|| panic!("{:?}", texts(&tree)));
    click(&ctx, world, legacy, egui::PointerButton::Primary);
    let tree = frame(&ctx, world, Vec::new());
    assert!(
        has(
            &tree,
            "LegacyAnchor is deprecated: it will be removed; see its manual page for the replacement."
        ),
        "multi-selection inspector must draw deprecated banner: {:?}",
        texts(&tree)
    );

    // Verify @VectorHandle consumer end to end (discovery, drag, single undo, feed-owned refusal).
    let fields = crate::handles::vector_field::vector_handle_fields(world, a);
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].field, "target");
    assert_eq!(fields[0].value, regia_core::math::Vec3::new(1.0, 2.0, 0.0));
    assert!(crate::handles::vector_field::handles_show(world, a));

    let depth_before = world.resource::<UndoStack>().undo_depth();
    assert!(crate::handles::vector_field::begin_drag(
        world,
        a,
        "LegacyAnchor",
        "target"
    ));
    assert!(crate::handles::vector_field::update_drag(
        world,
        regia_core::math::Vec3::new(4.0, 5.0, 6.0)
    ));
    assert!(crate::handles::vector_field::end_drag(world));
    assert_eq!(
        world.get::<LegacyAnchor>(a).map(|c| c.target),
        Some(regia_core::math::Vec3::new(4.0, 5.0, 6.0))
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth_before + 1);
    assert!(crate::command::undo_world(world));
    assert_eq!(
        world.get::<LegacyAnchor>(a).map(|c| c.target),
        Some(regia_core::math::Vec3::new(1.0, 2.0, 0.0))
    );

    world.entity_mut(a).insert(regia_scene::prelude::FeedOwned {
        key: "dcc-item".to_string(),
    });
    assert!(
        !crate::handles::vector_field::handles_show(world, a),
        "FeedOwned entities must not show editable vector handles"
    );
}

/// A component whose type path differs from its Rust path (its module is private, or it moved to
/// another crate) lists its fields like any other.
#[test]
fn components_with_a_pinned_type_path_list_their_fields() {
    fn labels(component: impl Component) -> Vec<String> {
        let mut app = app();
        app.register_type::<regia_render::primitives::Primitive>();
        app.register_type::<regia_scene::shape::Shape>();
        app.register_type::<regia_scene::spline::Spline>();
        app.register_type::<regia_framework::functional::FunctionalTest>();
        let world = app.world_mut();
        let entity = world.spawn((Name::new("Item"), component)).id();
        select(world, entity);
        sections::set_all(world, entity, sections::SectionsMode::Expand);
        let ctx = egui::Context::default();
        frame(&ctx, world, Vec::new());
        texts(&frame(&ctx, world, Vec::new()))
    }
    fn lists(labels: &[String], field: &str) -> bool {
        labels
            .iter()
            .any(|text| text.to_lowercase().replace(' ', "_").starts_with(field))
    }
    let missing: Vec<&str> = [
        ("shape", labels(regia_render::primitives::Primitive::default())),
        ("edge", labels(regia_scene::shape::Shape::default())),
        ("points", labels(regia_scene::spline::Spline::default())),
        (
            "enabled",
            labels(regia_framework::functional::FunctionalTest::default()),
        ),
    ]
    .iter()
    .filter(|(field, labels)| !lists(labels, field))
    .map(|(field, _)| *field)
    .collect();
    assert!(missing.is_empty(), "no row for the fields {missing:?}");
}

/// The type paths of the components on `entity`.
fn component_paths(world: &World, entity: Entity) -> Vec<String> {
    let registry = world.resource::<regia_ecs::reflect::AppTypeRegistry>().read();
    world
        .inspect_entity(entity)
        .expect("entity")
        .map(|(_, info)| regia_ecs::describe::component_type_path(&registry, info))
        .collect()
}
