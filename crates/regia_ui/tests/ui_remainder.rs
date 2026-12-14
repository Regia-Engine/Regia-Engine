// SPDX-License-Identifier: MPL-2.0
//! Runtime UI remainder: a checkbox toggles, `FocusMode` changes which widget takes focus,
//! `<icon=name>` resolves in the icon atlas, and the theme schema rejects an unknown key.
//! Headless: code-only UI, no window, no GPU, fixed 16 ms steps.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_platform::ButtonState;
use regia_ui::focus::{DefaultFocus, FocusState};
use regia_ui::icons::{ICON_IMAGE_BASE, IconAtlas, IconPage, IconSheet};
use regia_ui::prelude::*;
use regia_ui::style::{Align, FlexDirection};
use regia_ui::theme_file::{BUILTIN_THEME_SOURCES, parse_theme_ron};
use regia_ui::{check_theme_schema, resolve_markup_icons};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app
}

fn column(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            UiRoot::default(),
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                padding: Edges::px(40.0),
                gap: [Dimension::Points(40.0), Dimension::Points(40.0)],
                direction: FlexDirection::Column,
                align_items: Align::Start,
                ..Default::default()
            }),
        ))
        .id()
}

fn tile(app: &mut App, parent: Entity, mode: Option<FocusMode>) -> Entity {
    let world = app.world_mut();
    let e = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(120.0), Dimension::Points(44.0)],
                flex_shrink: 0.0,
                ..Default::default()
            }),
            Focusable::default(),
            Interactable::default(),
        ))
        .id();
    world.entity_mut(parent).add_child(e);
    if let Some(mode) = mode {
        world.entity_mut(e).insert(mode);
    }
    e
}

fn settle(app: &mut App) {
    for _ in 0..6 {
        app.update();
    }
}

fn key(app: &mut App, logical: &str) {
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(regia_platform::KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: logical.into(),
            logical_key: logical.into(),
            state,
            repeat: false,
            timestamp: Default::default(),
        });
        app.update();
    }
}

/// A press and release on `target`'s laid-out center. The click is emitted during the release
/// update, which is the window `iter_current_update_messages` still holds it.
fn click(app: &mut App, target: Entity) {
    let rect = app.world().get::<ComputedNode>(target).unwrap().rect;
    let at = (
        f64::from(rect[0] + rect[2] * 0.5),
        f64::from(rect[1] + rect[3] * 0.5),
    );
    app.world_mut().write_message(regia_platform::CursorMoved {
        window: Entity::PLACEHOLDER,
        position: at,
        timestamp: Default::default(),
    });
    app.update();
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(regia_platform::MouseButtonInput {
            window: Entity::PLACEHOLDER,
            button: regia_platform::MouseButton::Left,
            state,
            timestamp: Default::default(),
        });
        app.update();
    }
}

fn focused(app: &App) -> Option<Entity> {
    app.world().resource::<FocusState>().focused
}

fn bool_changes(app: &mut App, target: Entity) -> Vec<bool> {
    app.world_mut()
        .resource_mut::<Messages<UiEvent>>()
        .drain()
        .filter_map(|event| match event.kind {
            UiEventKind::ValueChanged(UiValue::Bool(value)) if event.target == target => Some(value),
            _ => None,
        })
        .collect()
}

#[test]
fn a_checkbox_toggles() {
    let mut app = app();
    let root = column(&mut app);
    let box_ = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(40.0), Dimension::Points(40.0)],
                flex_shrink: 0.0,
                ..Default::default()
            }),
            Interactable::default(),
            Checkbox {
                checked: false,
                indeterminate: false,
            },
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(box_);
    settle(&mut app);
    assert!(!app.world().get::<Checkbox>(box_).unwrap().checked);
    assert!(app.world().get::<Selected>(box_).is_none());

    click(&mut app, box_);
    let checkbox = *app.world().get::<Checkbox>(box_).unwrap();
    assert!(checkbox.checked);
    assert!(!checkbox.indeterminate);
    assert!(app.world().get::<Selected>(box_).is_some());
    assert_eq!(bool_changes(&mut app, box_), vec![true]);

    click(&mut app, box_);
    let checkbox = *app.world().get::<Checkbox>(box_).unwrap();
    assert!(!checkbox.checked);
    assert!(app.world().get::<Selected>(box_).is_none());
    assert_eq!(bool_changes(&mut app, box_), vec![false]);

    let mixed = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(40.0), Dimension::Points(40.0)],
                flex_shrink: 0.0,
                ..Default::default()
            }),
            Interactable::default(),
            Checkbox {
                checked: false,
                indeterminate: true,
            },
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(mixed);
    settle(&mut app);
    click(&mut app, mixed);
    let checkbox = *app.world().get::<Checkbox>(mixed).unwrap();
    assert!(checkbox.checked);
    assert!(!checkbox.indeterminate);
    assert!(app.world().get::<Selected>(mixed).is_some());
    assert_eq!(bool_changes(&mut app, mixed), vec![true]);
}

#[test]
fn focus_mode_changes_which_widget_takes_focus() {
    let mut app = app();
    let root = column(&mut app);
    let all_first = tile(&mut app, root, Some(FocusMode::All));
    let click_only = tile(&mut app, root, Some(FocusMode::Click));
    let all_next = tile(&mut app, root, Some(FocusMode::All));
    let none = tile(&mut app, root, Some(FocusMode::None));
    let unmarked = tile(&mut app, root, None);
    app.world_mut().entity_mut(all_first).insert(DefaultFocus);
    settle(&mut app);

    key(&mut app, "Tab");
    assert_eq!(focused(&app), Some(all_first), "the first Tab takes the default");
    key(&mut app, "ArrowDown");
    assert_eq!(
        focused(&app),
        Some(all_next),
        "navigation skips click-only and none"
    );
    key(&mut app, "Tab");
    assert_eq!(
        focused(&app),
        Some(unmarked),
        "a node with no FocusMode stays navigable"
    );

    click(&mut app, click_only);
    assert_eq!(focused(&app), Some(click_only), "click focuses Click mode");
    click(&mut app, none);
    assert_eq!(focused(&app), Some(click_only), "None does not take a click");
    key(&mut app, "Tab");
    assert_eq!(
        focused(&app),
        Some(all_first),
        "Tab from a click-only node starts at the first navigable node"
    );
    click(&mut app, all_next);
    assert_eq!(focused(&app), Some(all_next));
    click(&mut app, unmarked);
    assert_eq!(
        focused(&app),
        Some(all_next),
        "a click does not focus a node that has no FocusMode"
    );
}

#[test]
fn icon_markup_resolves_in_the_atlas() {
    let page = IconPage {
        width: 32,
        height: 16,
        rgba8: vec![0; 32 * 16 * 4],
    };
    let sheet = IconSheet::from_grid(page, [16, 16], &["check", "face-south"]).unwrap();
    let mut atlas = IconAtlas::default();
    assert_eq!(atlas.add_sheet(sheet).unwrap(), 2);

    let spans = parse_markup(
        "go <icon=check> <icon=face-south> <icon=missing> <icon=>",
        TextStyle::default(),
    );
    let families: Vec<_> = spans
        .iter()
        .filter_map(|span| span.style.family.clone())
        .collect();
    let hits = resolve_markup_icons(&spans, &atlas);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].name, "check");
    assert_eq!(hits[1].name, "face-south");
    assert!(hits[0].variant.image >= ICON_IMAGE_BASE);
    assert!(hits[1].variant.image >= ICON_IMAGE_BASE);
    let families_after: Vec<_> = spans
        .iter()
        .filter_map(|span| span.style.family.clone())
        .collect();
    assert_eq!(families_after, families, "resolution does not rewrite the spans");
    assert!(families.iter().any(|family| family == "icon-check"));
    assert!(families.iter().any(|family| family == "icon-missing"));
}

#[test]
fn theme_schema_rejects_an_unknown_key() {
    let source = r#"(
        format_version: 2,
        name: "probe",
        not_a_theme_key: 1,
    )"#;
    let err = check_theme_schema(source, "probe.theme.ron").unwrap_err();
    assert_eq!(err.code(), "theme_unknown_key");
    let text = err.to_string();
    assert!(text.contains("not_a_theme_key"), "{text}");
    assert!(
        parse_theme_ron(source, "probe.theme.ron").is_ok(),
        "the loader still ignores an unknown top-level field"
    );

    let nested = r#"(
        format_version: 2,
        name: "probe",
        types: { "Button": (not_a_type_key: 1) },
    )"#;
    let err = check_theme_schema(nested, "probe.theme.ron").unwrap_err();
    assert_eq!(err.code(), "theme_unknown_key");
    assert!(err.to_string().contains("not_a_type_key"), "{err}");

    for (name, source) in BUILTIN_THEME_SOURCES {
        check_theme_schema(source, name).unwrap_or_else(|err| panic!("{name}: {err}"));
    }

    let schema = include_str!("../../../docs/formats/theme.schema.json");
    assert!(schema.contains("\"additionalProperties\": false"));
    for key in [
        "format_version",
        "name",
        "extends",
        "scheme",
        "density",
        "tokens",
        "densities",
        "fonts",
        "types",
        "variations",
        "sounds",
        "rules",
        "focus_visible",
    ] {
        assert!(
            schema.contains(&format!("\"{key}\"")),
            "{key} missing from the schema"
        );
    }
}
