// SPDX-License-Identifier: MPL-2.0
//! Redraw-region overlay (ADR-13273): extract outlines exactly the subtrees it walked again, the
//! outline fades on clean frames and expires, and nothing is drawn while the overlay is off.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_app::prelude::*;
use regia_ui::node::ComputedNode;
use regia_ui::prelude::*;
use regia_ui::redraw_regions::UiRedrawRegions;
use regia_ui::render::SharedUiRenderer;
use regia_ui::style::FlexDirection;
use regia_ui::{BackgroundKind, UiQuad};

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
    app
}

/// A column of three panels, each a top-level subtree with a label.
fn panels(app: &mut App) -> Vec<Entity> {
    let world = app.world_mut();
    let root = world
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                direction: FlexDirection::Column,
                ..Default::default()
            }),
        ))
        .id();
    let mut out = Vec::new();
    for i in 0..3 {
        let panel = world
            .spawn((
                UiNode,
                NodeStyle::new(Style {
                    size: [Dimension::Points(220.0), Dimension::Points(40.0)],
                    ..Default::default()
                }),
                Background {
                    kind: BackgroundKind::Color(UiColor::from_hex("#0c1117").unwrap()),
                },
            ))
            .id();
        let label = world.spawn((UiNode, Text::new(format!("Panel {i}")))).id();
        world.entity_mut(root).add_child(panel);
        world.entity_mut(panel).add_child(label);
        out.push(panel);
    }
    out
}

/// The overlay quads in the window list: drawn above every root and the layout overlay.
fn region_quads(app: &App) -> Vec<UiQuad> {
    app.world()
        .resource::<SharedUiRenderer>()
        .lock()
        .quads()
        .iter()
        .filter(|q| q.z > 1.0e6)
        .copied()
        .collect()
}

fn shown(app: &App) -> Vec<[f32; 4]> {
    app.world()
        .resource::<UiRedrawRegions>()
        .regions()
        .iter()
        .map(|r| r.rect)
        .collect()
}

/// Runs frames until no region is shown (bounded), so start-up rebuilds have expired.
fn settle(app: &mut App) {
    for _ in 0..40 {
        app.update();
        if shown(app).is_empty() {
            return;
        }
    }
    panic!("regions never expired: {:?}", shown(app));
}

#[test]
fn only_the_changed_subtree_is_outlined_and_the_outline_fades_out() {
    let mut app = ui_app();
    let panels = panels(&mut app);
    let mut overlay = UiRedrawRegions::on();
    overlay.hold_frames = 4;
    app.world_mut().insert_resource(overlay);
    app.update();
    assert_eq!(shown(&app).len(), 3, "the first build walks every panel");
    assert_eq!(region_quads(&app).len(), 6, "a fill and an outline per region");
    settle(&mut app);
    assert!(region_quads(&app).is_empty(), "a steady UI draws no region");
    let marked = app.world().resource::<UiRedrawRegions>().marked();

    app.world_mut().get_mut::<Background>(panels[1]).unwrap().kind = BackgroundKind::Color(UiColor::WHITE);
    app.update();
    let rect = app.world().get::<ComputedNode>(panels[1]).unwrap().rect;
    let regions = shown(&app);
    assert_eq!(regions.len(), 1, "only the changed panel: {regions:?}");
    for (got, want) in regions[0].iter().zip(rect) {
        assert!(
            (got - want).abs() < 0.5,
            "region {:?} is the panel {rect:?}",
            regions[0]
        );
    }
    assert_eq!(app.world().resource::<UiRedrawRegions>().marked(), marked + 1);
    let lit = region_quads(&app);
    assert_eq!(lit.len(), 2);
    assert!(lit.iter().all(|q| q.pos == [regions[0][0], regions[0][1]]));

    // Clean frames keep drawing it, fainter, until the hold runs out.
    app.update();
    let faded = region_quads(&app);
    assert_eq!(faded.len(), 2, "still shown on a clean frame");
    assert!(faded[1].color2.0[3] < lit[1].color2.0[3], "fades");
    settle(&mut app);
    assert!(region_quads(&app).is_empty());
}

#[test]
fn the_overlay_off_draws_nothing() {
    let mut app = ui_app();
    let panels = panels(&mut app);
    app.world_mut().insert_resource(UiRedrawRegions::default());
    for _ in 0..3 {
        app.update();
    }
    app.world_mut().get_mut::<Background>(panels[0]).unwrap().kind = BackgroundKind::Color(UiColor::WHITE);
    app.update();
    assert!(shown(&app).is_empty());
    assert!(region_quads(&app).is_empty());
    assert_eq!(app.world().resource::<UiRedrawRegions>().marked(), 0);

    // Switched on mid-run: the next change is outlined.
    app.world_mut().resource_mut::<UiRedrawRegions>().enabled = true;
    app.update();
    assert!(shown(&app).is_empty(), "turning it on redraws nothing");
    app.world_mut().get_mut::<Background>(panels[2]).unwrap().kind = BackgroundKind::Color(UiColor::BLACK);
    app.update();
    assert_eq!(shown(&app).len(), 1);
}
