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
use regia_ui::{
    Split, SplitAxis, SplitDivider, Toast, ToastHost, ToastQueue, check_theme_schema, resolve_markup_icons,
    spawn_split,
};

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

/// The JSON schema names every widget type and variation of the built-in theme and every property
/// a type may set, so an editor completes them; other type names stay allowed.
#[test]
fn theme_schema_matches_the_types() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/formats/theme.schema.json"))
            .expect("schema is JSON");
    let (_, source) = BUILTIN_THEME_SOURCES
        .iter()
        .find(|(name, _)| *name == "regia-dark")
        .expect("regia-dark");
    let theme = parse_theme_ron(source, "regia-dark.theme.ron").expect("regia-dark parses");
    for (section, names) in [
        ("types", theme.types.keys().collect::<Vec<_>>()),
        ("variations", theme.variations.keys().collect()),
    ] {
        let listed = schema["properties"][section]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{section} lists no names"));
        let names: Vec<&String> = names.into_iter().collect();
        let mut listed: Vec<&String> = listed.keys().collect();
        listed.sort();
        assert_eq!(listed, names, "{section}");
        assert!(
            schema["properties"][section]["additionalProperties"].is_object(),
            "{section} stays open to a game's own names"
        );
    }
}

fn toast_app() -> (App, Entity) {
    let mut app = app();
    let root = column(&mut app);
    // One physical pixel per UI pixel, so the computed rects are the theme's sizes.
    app.world_mut().get_mut::<UiRoot>(root).unwrap().scale_mode = ScaleMode::ConstantPixelSize;
    let host = app.world_mut().spawn((UiNode, ToastHost::default())).id();
    app.world_mut().entity_mut(root).add_child(host);
    app.world_mut().resource_mut::<ToastQueue>().push("Saved", 4.0);
    settle(&mut app);
    let world = app.world_mut();
    let mut q = world.query_filtered::<Entity, With<Toast>>();
    let toast = q.iter(world).next().expect("the toast is shown");
    (app, toast)
}

#[test]
fn toast_draws_its_role_bar() {
    let (app, toast) = toast_app();
    let world = app.world();
    let bar = world
        .get::<Children>(toast)
        .unwrap()
        .iter()
        .find(|e| {
            world
                .get::<Classes>(*e)
                .is_some_and(|c| c.0.iter().any(|c| c == "Toast.bar"))
        })
        .expect("the toast has a role bar");
    let outer = world.get::<ComputedNode>(toast).unwrap().rect;
    let rect = world.get::<ComputedNode>(bar).unwrap().rect;
    assert_eq!(rect[2], 3.0, "3 px wide");
    assert_eq!(rect[0], outer[0], "at the leading edge");
    assert_eq!([rect[1], rect[3]], [outer[1], outer[3]], "over the full height");
    let resolver = world.resource::<regia_ui::ThemeResolver>();
    assert_eq!(
        world.get::<Themed>(bar).unwrap().background,
        resolver.resolved_theme().unwrap().color("color.info"),
        "an unmarked toast is an info toast"
    );
}

#[test]
fn toast_hover_pauses_the_timeout() {
    let (mut app, toast) = toast_app();
    let remaining = |app: &App| app.world().get::<Toast>(toast).expect("still shown").remaining;
    let step = |app: &mut App, frames: usize| {
        let before = app.world().get::<Toast>(toast).expect("still shown").remaining;
        for _ in 0..frames {
            app.update();
        }
        before - app.world().get::<Toast>(toast).expect("still shown").remaining
    };
    assert!((step(&mut app, 10) - 0.16).abs() < 1e-4, "ages at 16 ms a frame");
    let rect = app.world().get::<ComputedNode>(toast).unwrap().rect;
    let point_at = |app: &mut App, x: f32, y: f32| {
        app.world_mut().write_message(regia_platform::CursorMoved {
            window: Entity::PLACEHOLDER,
            position: (f64::from(x), f64::from(y)),
            timestamp: Default::default(),
        });
        settle(app);
    };
    point_at(&mut app, rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5);
    // Longer than the whole time-out.
    let held = remaining(&app);
    step(&mut app, 400);
    assert_eq!(remaining(&app), held, "no time passes under the pointer");
    point_at(&mut app, rect[0] + rect[2] + 300.0, rect[1] + rect[3] + 300.0);
    assert!(
        (step(&mut app, 10) - 0.16).abs() < 1e-4,
        "resumes where it stopped"
    );
    // Focus on something inside the toast holds it the same way.
    let action = tile(&mut app, toast, None);
    settle(&mut app);
    app.world_mut().resource_mut::<FocusState>().focused = Some(action);
    settle(&mut app);
    let held = remaining(&app);
    step(&mut app, 400);
    assert_eq!(remaining(&app), held, "no time passes while it has focus");
    app.world_mut().resource_mut::<FocusState>().focused = None;
    for _ in 0..300 {
        app.update();
    }
    assert!(app.world().get_entity(toast).is_err(), "then it times out");
}

#[test]
fn split_key_step_is_five_percent() {
    for (axis, back, forward, cross) in [
        (SplitAxis::Horizontal, "ArrowLeft", "ArrowRight", "ArrowDown"),
        (SplitAxis::Vertical, "ArrowUp", "ArrowDown", "ArrowRight"),
    ] {
        let mut app = app();
        let root = column(&mut app);
        let (split, _, _) = spawn_split(&mut app.world_mut().commands(), root, axis, 0.5);
        app.world_mut().flush();
        {
            let world = app.world_mut();
            let mut style = world.get_mut::<NodeStyle>(split).unwrap();
            style.0.size = [Dimension::Points(408.0), Dimension::Points(408.0)];
            style.0.flex_shrink = 0.0;
            let mut s = world.get_mut::<Split>(split).unwrap();
            s.min_ratio = 0.4;
        }
        settle(&mut app);
        let divider = {
            let world = app.world_mut();
            let mut q = world.query_filtered::<Entity, With<SplitDivider>>();
            q.iter(world).next().unwrap()
        };
        app.world_mut().resource_mut::<FocusState>().focused = Some(divider);
        settle(&mut app);
        let ratio = |app: &App| app.world().get::<Split>(split).unwrap().ratio;
        key(&mut app, forward);
        assert!(
            (ratio(&app) - 0.55).abs() < 1e-5,
            "{axis:?} forward: {}",
            ratio(&app)
        );
        key(&mut app, back);
        key(&mut app, back);
        assert!(
            (ratio(&app) - 0.45).abs() < 1e-5,
            "{axis:?} back: {}",
            ratio(&app)
        );
        assert_eq!(focused(&app), Some(divider), "the divider keeps focus");
        for _ in 0..8 {
            key(&mut app, back);
        }
        assert!(
            (ratio(&app) - 0.4).abs() < 1e-5,
            "{axis:?} minimum: {}",
            ratio(&app)
        );
        key(&mut app, cross);
        assert!(
            (ratio(&app) - 0.4).abs() < 1e-5,
            "{axis:?}: the other axis does nothing"
        );
    }
}
