// SPDX-License-Identifier: MPL-2.0
//! Elevation tokens draw shadows (`docs/specs/ui-default-design.md` § 2.5, ADR-15212): a node whose
//! theme resolves an `elevation` step casts the shadow that step's `elevation.N.y|blur|alpha`
//! tokens describe, tinted by `elevation.color`, in every built-in game-UI theme. An explicit
//! [`Shadow`] component still wins, and step 0 (or a step with no tokens) draws nothing.
//! Headless: the draw list is read from the extract pass, no GPU, no goldens, fixed 16 ms steps.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_ui::prelude::*;
use regia_ui::render::SharedUiRenderer;
use regia_ui::theme::VisualOverrides;
use regia_ui::theme_file::ResolvedTheme;
use regia_ui::theme_resolve::builtin_theme_set;
use regia_ui::{ActiveTheme, TextureRef, ThemeOverride, UiQuad};

fn ui_app() -> App {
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

fn theme(name: &str) -> ResolvedTheme {
    builtin_theme_set()
        .resolve(name, None)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn num(t: &ResolvedTheme, key: &str) -> f32 {
    t.number(key)
        .unwrap_or_else(|| panic!("no number {key} in {}", t.name))
}

fn root(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            UiRoot::default(),
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                padding: Edges::px(60.0),
                gap: [Dimension::Points(60.0), Dimension::Points(60.0)],
                ..Default::default()
            }),
        ))
        .id()
}

/// A panel of `size` UI px carrying `classes`, under `parent`.
fn panel(app: &mut App, parent: Entity, classes: &[&str], size: [f32; 2]) -> Entity {
    let world = app.world_mut();
    let e = world
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(size[0]), Dimension::Points(size[1])],
                flex_shrink: 0.0,
                ..Default::default()
            }),
            Classes(classes.iter().map(|c| (*c).to_owned()).collect()),
        ))
        .id();
    world.entity_mut(parent).add_child(e);
    e
}

fn settle(app: &mut App) {
    for _ in 0..8 {
        app.update();
    }
}

fn quads(app: &App) -> Vec<UiQuad> {
    app.world().resource::<SharedUiRenderer>().lock().quads().to_vec()
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-3
}

/// Shadow quads cast by the node whose border box is `rect`: blurred rect quads of the caster's
/// size, offset from it.
fn shadows_of(app: &App, rect: [f32; 4]) -> Vec<UiQuad> {
    quads(app)
        .into_iter()
        .filter(|q| {
            q.texture == TextureRef::Rect
                && q.blur > 0.0
                && close(q.size[0], rect[2])
                && close(q.size[1], rect[3])
                && close(q.pos[0] - q.shadow_offset[0], rect[0])
                && close(q.pos[1] - q.shadow_offset[1], rect[1])
        })
        .collect()
}

fn node_rect(app: &App, e: Entity) -> ([f32; 4], f32) {
    let c = app.world().get::<ComputedNode>(e).unwrap();
    (c.rect, c.scale)
}

/// The shadow a step's tokens describe, in physical px: `(y offset, blur, alpha)`.
fn want(t: &ResolvedTheme, step: u8, scale: f32) -> (f32, f32, f32) {
    let color = t
        .color("elevation.color")
        .or_else(|| t.color("color.shadow"))
        .unwrap_or_else(|| panic!("no elevation color in {}", t.name));
    (
        num(t, &format!("elevation.{step}.y")) * scale,
        num(t, &format!("elevation.{step}.blur")) * scale,
        num(t, &format!("elevation.{step}.alpha")) * color.0[3],
    )
}

fn assert_shadow(q: &UiQuad, (y, blur, alpha): (f32, f32, f32), what: &str) {
    assert!(
        close(q.shadow_offset[0], 0.0) && close(q.shadow_offset[1], y),
        "{what}: offset {:?}, want [0, {y}]",
        q.shadow_offset
    );
    assert!(close(q.blur, blur), "{what}: blur {}, want {blur}", q.blur);
    assert!(
        close(q.color.0[3], alpha),
        "{what}: shadow alpha {}, want {alpha}",
        q.color.0[3]
    );
}

#[test]
fn elevated_panels_render_their_shadow_in_every_game_ui_theme() {
    for (active, resolved) in [
        (ActiveTheme::default(), "regia-dark"),
        (ActiveTheme::named("regia-light"), "regia-light"),
        (
            ActiveTheme {
                high_contrast: true,
                ..ActiveTheme::default()
            },
            "regia-high-contrast",
        ),
        (
            ActiveTheme {
                high_contrast: true,
                ..ActiveTheme::named("regia-light")
            },
            "regia-light-high-contrast",
        ),
    ] {
        let mut app = ui_app();
        app.world_mut().insert_resource(active);
        let r = root(&mut app);
        let menu = panel(&mut app, r, &["Menu"], [240.0, 160.0]);
        let tooltip = panel(&mut app, r, &["Tooltip"], [180.0, 40.0]);
        settle(&mut app);
        let t = theme(resolved);
        for (node, kind) in [(menu, "Menu"), (tooltip, "Tooltip")] {
            let themed = *app.world().get::<Themed>(node).unwrap();
            assert_eq!(themed.elevation, Some(2), "{resolved} {kind}: elevation step");
            let (rect, scale) = node_rect(&app, node);
            let found = shadows_of(&app, rect);
            assert_eq!(found.len(), 1, "{resolved} {kind}: one shadow under the panel");
            assert_shadow(&found[0], want(&t, 2, scale), &format!("{resolved} {kind}"));
            // The shadow paints before (under) the panel's own fill.
            let all = quads(&app);
            let shadow_at = all.iter().position(|q| *q == found[0]).unwrap();
            let fill_at = all
                .iter()
                .position(|q| q.blur == 0.0 && close(q.pos[0], rect[0]) && close(q.pos[1], rect[1]))
                .unwrap_or_else(|| panic!("{resolved} {kind}: no panel fill"));
            assert!(shadow_at < fill_at, "{resolved} {kind}: shadow under the fill");
        }
    }
}

#[test]
fn a_flat_widget_casts_no_shadow_and_an_explicit_shadow_wins() {
    let mut app = ui_app();
    let r = root(&mut app);
    let flat = panel(&mut app, r, &["MenuBar"], [240.0, 40.0]);
    let custom = panel(&mut app, r, &["Menu"], [240.0, 160.0]);
    let explicit = Shadow {
        color: UiColor([0.2, 0.0, 0.0, 0.8]),
        blur: 3.0,
        offset: [5.0, 6.0],
    };
    app.world_mut().entity_mut(custom).insert(explicit);
    settle(&mut app);

    let (rect, _) = node_rect(&app, flat);
    assert!(shadows_of(&app, rect).is_empty(), "no elevation, no shadow");

    let (rect, scale) = node_rect(&app, custom);
    let found = shadows_of(&app, rect);
    assert_eq!(found.len(), 1, "the explicit shadow replaces the theme's");
    assert_eq!(found[0].color, explicit.color);
    assert!(close(found[0].blur, 3.0 * scale));
    assert!(close(found[0].shadow_offset[0], 5.0 * scale) && close(found[0].shadow_offset[1], 6.0 * scale));
}

#[test]
fn step_zero_and_steps_without_tokens_draw_nothing() {
    let mut app = ui_app();
    let r = root(&mut app);
    let zero = panel(&mut app, r, &["Menu"], [200.0, 100.0]);
    let missing = panel(&mut app, r, &["Menu"], [200.0, 100.0]);
    let raised = panel(&mut app, r, &["Menu"], [200.0, 100.0]);
    for (e, step) in [(zero, 0u8), (missing, 9), (raised, 3)] {
        app.world_mut()
            .entity_mut(e)
            .insert(ThemeOverride::new(VisualOverrides {
                elevation: Some(step),
                ..Default::default()
            }));
    }
    settle(&mut app);
    for (e, what) in [(zero, "step 0"), (missing, "step 9 (no tokens)")] {
        let (rect, _) = node_rect(&app, e);
        assert!(shadows_of(&app, rect).is_empty(), "{what} draws no shadow");
        assert_eq!(
            app.world().get::<Themed>(e).unwrap().elevation_shadow,
            None,
            "{what}"
        );
    }
    let (rect, scale) = node_rect(&app, raised);
    let found = shadows_of(&app, rect);
    assert_eq!(
        found.len(),
        1,
        "a per-node step override picks that step's tokens"
    );
    assert_shadow(&found[0], want(&theme("regia-dark"), 3, scale), "step 3");
}

#[test]
fn a_theme_swap_restyles_the_shadow() {
    let mut app = ui_app();
    let r = root(&mut app);
    let menu = panel(&mut app, r, &["Menu"], [240.0, 160.0]);
    settle(&mut app);
    let (rect, scale) = node_rect(&app, menu);
    assert_shadow(
        &shadows_of(&app, rect)[0],
        want(&theme("regia-dark"), 2, scale),
        "dark",
    );
    app.world_mut().insert_resource(ActiveTheme::named("regia-light"));
    // Long enough for the swap's cross-fade to finish.
    for _ in 0..60 {
        app.update();
    }
    let found = shadows_of(&app, rect);
    assert_eq!(found.len(), 1);
    assert_shadow(&found[0], want(&theme("regia-light"), 2, scale), "light");
}
