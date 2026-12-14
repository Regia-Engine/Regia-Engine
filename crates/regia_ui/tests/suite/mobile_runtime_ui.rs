// SPDX-License-Identifier: MPL-2.0
//! Runtime UI mobile rows (`docs/specs/18-runtime-ui.md` § 2, § 3, § 7):
//! - Android sub-pixel text positioning disabled (zero sub-pixel bins, fewer atlas entries).
//! - Virtualised 1,000-item list scrolling at mobile resolution with bounded live rows and no
//!   full flexbox pass per scrolled frame.
//! - Touch inertia scrolling driven by real `TouchInput` events, including high-rate touch
//!   digitizer frames where `Moved` and `Ended` land in the same frame batch.
//! - Notch / display-cutout safe-area insets driven from `regia_platform::SafeAreaOverride`
//!   through `PlatformPlugin` into `SafeAreaPadding` layout, across portrait, landscape and clear.
//!
//! Headless, no GPU, deterministic fixed 60 Hz steps (no wall-clock asserts).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::time::Duration;

use cosmic_text as ct;
use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_platform::{
    PrimaryWindow, SafeArea, SafeAreaOverride, TouchInput, TouchPhase, Window, WindowResized,
};
use regia_ui::list::ListRow;
use regia_ui::prelude::*;
use regia_ui::scroll::{live_rows, max_offset};
use regia_ui::style::FlexDirection;
use regia_ui::{
    GlyphAtlases, ItemCount, ListItem, ListItems, SafeAreaPadding, ScrollMotion, ScrollVelocity, ShapedText,
    TextSystem, UiLayoutStats, UiScales,
};

const FRAME_60HZ: Duration = Duration::from_nanos(16_666_667);

fn ui_app(size: [f32; 2]) -> App {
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
    app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME_60HZ));
    app.insert_resource(regia_platform::WindowSettings {
        window: Window {
            logical_size: (f64::from(size[0]), f64::from(size[1])),
            physical_size: (size[0] as u32, size[1] as u32),
            scale_factor: 1.0,
            ..Default::default()
        },
    });
    app.world_mut().resource_mut::<UiScales>().window_size = size;
    app
}

fn send_touch(app: &mut App, id: u64, phase: TouchPhase, x: f64, y: f64) {
    app.world_mut().write_message(TouchInput {
        window: Entity::PLACEHOLDER,
        id,
        phase,
        position: (x, y),
        timestamp: Default::default(),
    });
}

#[test]
fn subpixel_off_shapes_all_text_nodes_with_zero_bins_and_reduces_atlas_entries() {
    let run = |subpixel: bool| -> (usize, usize) {
        let mut app = ui_app([1080.0, 2400.0]);
        app.world_mut()
            .resource_mut::<TextSystem>()
            .set_subpixel_positioning(subpixel);
        let root = app
            .world_mut()
            .spawn((
                UiRoot {
                    scale_mode: ScaleMode::ConstantPixelSize,
                    ..Default::default()
                },
                NodeStyle::new(Style {
                    direction: FlexDirection::Column,
                    size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                    ..Default::default()
                }),
            ))
            .id();
        let samples = [
            "The quick brown fox jumps over the lazy dog.",
            "Pack my box with five dozen liquor jugs.",
            "Sphinx of black quartz, judge my vow 0123456789.",
        ];
        let mut nodes = Vec::new();
        for s in samples {
            let n = app
                .world_mut()
                .spawn((
                    UiNode,
                    Text::new(s).with_style(TextStyle {
                        font_px: 17.0,
                        ..Default::default()
                    }),
                    ChildOf(root),
                ))
                .id();
            nodes.push(n);
        }
        for _ in 0..3 {
            app.update();
        }
        let mut bins = HashSet::new();
        let mut atlas = GlyphAtlases::default();
        let mut sys = app.world_mut().remove_resource::<TextSystem>().unwrap();
        for n in nodes {
            let shaped = app.world().get::<ShapedText>(n).expect("shaped");
            assert!(!shaped.glyphs.is_empty());
            for g in &shaped.glyphs {
                bins.insert((g.cache_key.x_bin, g.cache_key.y_bin));
                let key = g.cache_key;
                let _ = atlas.get_or_insert(key, || sys.glyph_image(key));
            }
        }
        app.insert_resource(sys);
        (bins.len(), atlas.len())
    };

    let (bins_on, entries_on) = run(true);
    let (bins_off, entries_off) = run(false);
    assert!(bins_on > 1, "subpixel on should span multiple bins ({bins_on})");
    assert_eq!(
        bins_off, 1,
        "subpixel off must collapse every glyph to SubpixelBin::Zero ({bins_off})"
    );
    assert!(
        entries_off < entries_on,
        "subpixel off must cache fewer atlas bitmaps ({entries_off} vs {entries_on})"
    );
    // Double-check the exact bin variant when off.
    let mut sys = TextSystem::embedded_only();
    sys.set_subpixel_positioning(false);
    let shaped = sys.shape(
        &Text::new("Mobile atlas budget"),
        1.0,
        None,
        &Localization::default(),
    );
    assert!(
        shaped
            .glyphs
            .iter()
            .all(|g| g.cache_key.x_bin == ct::SubpixelBin::Zero && g.cache_key.y_bin == ct::SubpixelBin::Zero)
    );
}

#[test]
fn touch_quick_two_frame_flick_flings_instead_of_dropping() {
    let mut app = ui_app([1080.0, 2400.0]);
    let list = app
        .world_mut()
        .spawn((
            ScrollView::vertical(),
            Interactable::default(),
            ComputedNode {
                rect: [0.0, 0.0, 1080.0, 2000.0],
                clip_rect: [0.0, 0.0, 1080.0, 2000.0],
                content_size: [1080.0, 40_000.0],
                z: 1.0,
                scale: 1.0,
                paint_order: 0,
            },
        ))
        .id();
    app.update();

    // Frame 1: finger touches down.
    send_touch(&mut app, 1, TouchPhase::Started, 540.0, 1200.0);
    app.update();

    // Frame 2: high-rate touch batch delivers final Moved + Ended in the same frame.
    send_touch(&mut app, 1, TouchPhase::Moved, 540.0, 1060.0);
    send_touch(&mut app, 1, TouchPhase::Ended, 540.0, 1060.0);
    app.update();

    // Drag movement must be applied on Frame 2 (140 px upward swipe -> +140 offset).
    let after_drag = app.world().get::<ScrollOffset>(list).unwrap().0[1];
    assert!(
        (after_drag - 140.0).abs() < 1.0,
        "same-frame Moved+Ended must not drop the drag delta; got {after_drag}"
    );

    // Frame 3: deferred lift fires DragEnd and launches the inertia fling.
    app.update();
    let flings = app.world().get::<ScrollMotion>(list).unwrap().flings();
    let vel = app.world().get::<ScrollVelocity>(list).unwrap().v[1];
    assert_eq!(flings, 1, "quick two-frame touch flick must start a fling");
    assert!(vel > 500.0, "expected strong fling velocity, got {vel}");

    // Coast for 60 frames (1 second at 60 Hz) and verify smooth exponential coasting to rest.
    let mut prev = app.world().get::<ScrollOffset>(list).unwrap().0[1];
    for _ in 0..90 {
        app.update();
        let now = app.world().get::<ScrollOffset>(list).unwrap().0[1];
        assert!(
            now >= prev - 1e-3,
            "inertia must advance monotonically ({prev} -> {now})"
        );
        prev = now;
    }
    assert!(
        prev > after_drag + 100.0,
        "inertia must coast well past the lift offset ({after_drag} -> {prev})"
    );
    assert_eq!(app.world().get::<ScrollVelocity>(list).unwrap().v, [0.0, 0.0]);
}

#[test]
fn touch_swipe_inertia_is_caught_by_a_finger_down() {
    let mut app = ui_app([1080.0, 2400.0]);
    let view = app
        .world_mut()
        .spawn((
            ScrollView::vertical(),
            Interactable::default(),
            ComputedNode {
                rect: [0.0, 0.0, 1080.0, 2000.0],
                clip_rect: [0.0, 0.0, 1080.0, 2000.0],
                content_size: [1080.0, 40_000.0],
                z: 1.0,
                scale: 1.0,
                paint_order: 0,
            },
        ))
        .id();
    app.update();

    send_touch(&mut app, 7, TouchPhase::Started, 540.0, 1400.0);
    app.update();
    for step in 1..=4 {
        send_touch(&mut app, 7, TouchPhase::Moved, 540.0, 1400.0 - 90.0 * step as f64);
        app.update();
    }
    send_touch(&mut app, 7, TouchPhase::Ended, 540.0, 1040.0);
    app.update();
    assert_eq!(app.world().get::<ScrollMotion>(view).unwrap().flings(), 1);
    assert!(app.world().get::<ScrollVelocity>(view).unwrap().v[1] > 1000.0);

    // Let it coast a few frames, then catch with a new finger.
    for _ in 0..4 {
        app.update();
    }
    let before_catch = app.world().get::<ScrollOffset>(view).unwrap().0[1];
    assert!(
        before_catch > 360.0,
        "must have coasted past 360 ({before_catch})"
    );

    send_touch(&mut app, 8, TouchPhase::Started, 540.0, 1000.0);
    app.update();
    let caught_at = app.world().get::<ScrollOffset>(view).unwrap().0[1];
    assert_eq!(app.world().get::<ScrollVelocity>(view).unwrap().v, [0.0, 0.0]);
    for _ in 0..5 {
        app.update();
    }
    assert_eq!(app.world().get::<ScrollOffset>(view).unwrap().0[1], caught_at);
    send_touch(&mut app, 8, TouchPhase::Ended, 540.0, 1000.0);
    app.update();
    assert_eq!(app.world().get::<ScrollOffset>(view).unwrap().0[1], caught_at);
}

#[test]
fn virtualised_1000_item_list_keeps_bounded_pool_and_skips_full_flexbox_while_scrolling() {
    let mut app = ui_app([1080.0, 2400.0]);
    let root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let items: Vec<ListItem> = (0..1000)
        .map(|i| ListItem {
            label: format!("Item {i:04}"),
            ..Default::default()
        })
        .collect();
    let list = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            {
                let mut s = ScrollView::vertical();
                s.inertia = 0.2;
                s
            },
            ScrollOffset::default(),
            ListView::new(80.0, 4),
            ListItems(items),
            ItemCount(1000),
            ClipChildren,
            Interactable::default(),
            ChildOf(root),
        ))
        .id();

    // Settle initial layout and row pool.
    for _ in 0..6 {
        app.update();
    }
    let initial_pool = live_rows(app.world().get::<ListView>(list).unwrap());
    assert!(
        initial_pool > 0 && initial_pool <= 45,
        "1,000-item list must only materialize visible+overscan rows, got {initial_pool}"
    );
    let max_y = max_offset(app.world().get::<ComputedNode>(list).unwrap())[1];
    assert!(
        max_y > 70_000.0,
        "1,000 x 80 px rows in 2400 px viewport should have ~77,600 px scroll range, got {max_y}"
    );

    let full_runs_before = app.world().resource::<UiLayoutStats>().full_runs;
    let fast_runs_before = {
        let stats = app.world().resource::<UiLayoutStats>();
        stats.incremental_runs + stats.scroll_runs
    };

    // Drive repeated touch flings across 120 frames (2 seconds at 60 Hz).
    for flick in 0..4 {
        let finger = 10 + flick;
        send_touch(&mut app, finger, TouchPhase::Started, 540.0, 1800.0);
        app.update();
        for s in 1..=5 {
            send_touch(
                &mut app,
                finger,
                TouchPhase::Moved,
                540.0,
                1800.0 - 180.0 * s as f64,
            );
            app.update();
        }
        send_touch(&mut app, finger, TouchPhase::Ended, 540.0, 900.0);
        app.update();
        for _ in 0..23 {
            app.update();
        }
    }

    let pool_after = live_rows(app.world().get::<ListView>(list).unwrap());
    let stats_after = *app.world().resource::<UiLayoutStats>();
    let offset_y = app.world().get::<ScrollOffset>(list).unwrap().0[1];
    assert!(
        pool_after <= 45,
        "pool must stay bounded after scrolling (got {pool_after})"
    );
    assert_eq!(
        stats_after.full_runs, full_runs_before,
        "scrolling a virtualised 1,000-item list must not trigger full flexbox runs"
    );
    assert!(
        stats_after.incremental_runs + stats_after.scroll_runs > fast_runs_before,
        "expected incremental/scroll-only layout runs while scrolling (got {stats_after:?})"
    );
    assert!(
        offset_y > 5000.0,
        "expected deep scroll into the 1,000-item list, got {offset_y}"
    );

    // Catch inertia and run a small sub-row drag that recycles zero rows: must take scroll_runs.
    send_touch(&mut app, 99, TouchPhase::Started, 540.0, 1200.0);
    app.update();
    send_touch(&mut app, 99, TouchPhase::Ended, 540.0, 1200.0);
    app.update();
    let settled_y = app.world().get::<ScrollOffset>(list).unwrap().0[1];
    let step_y = if (settled_y % 80.0) < 40.0 { -4.0 } else { 4.0 };
    let scroll_runs_before_subrow = app.world().resource::<UiLayoutStats>().scroll_runs;
    app.world_mut()
        .write_message(UiEvent::new(list, UiEventKind::Drag([0.0, step_y])));
    app.update();
    assert!(
        app.world().resource::<UiLayoutStats>().scroll_runs > scroll_runs_before_subrow,
        "sub-row scroll must increment scroll_runs without running taffy"
    );

    let max_visible_index = {
        let world = app.world_mut();
        world
            .query::<&ListRow>()
            .iter(world)
            .filter(|r| r.list == list)
            .map(|r| r.index)
            .max()
            .unwrap_or(0)
    };
    assert!(
        max_visible_index >= 60,
        "recycled rows must reflect scrolled item indices (max seen: {max_visible_index})"
    );
}

#[test]
fn safe_area_override_insets_layout_and_clears_back() {
    let mut app = App::new();
    app.add_plugins((regia_platform::PlatformPlugin, UiPlugin::code_only()));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(FRAME_60HZ));
    app.insert_resource(regia_platform::WindowSettings {
        window: Window {
            logical_size: (1080.0, 2400.0),
            physical_size: (1080, 2400),
            scale_factor: 1.0,
            ..Default::default()
        },
    });

    let window = app
        .world_mut()
        .spawn((
            PrimaryWindow,
            Window {
                logical_size: (1080.0, 2400.0),
                physical_size: (1080, 2400),
                scale_factor: 1.0,
                ..Default::default()
            },
        ))
        .id();
    app.world_mut().resource_mut::<UiScales>().window_size = [1080.0, 2400.0];

    // Opt-in safe-area root and full-bleed child.
    let safe_root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                ..Default::default()
            },
            SafeAreaPadding,
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let safe_child = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            ChildOf(safe_root),
        ))
        .id();

    // Sibling root without SafeAreaPadding must stay full-bleed.
    let raw_root = app
        .world_mut()
        .spawn((
            UiRoot {
                scale_mode: ScaleMode::ConstantPixelSize,
                sort_order: 1,
                ..Default::default()
            },
            NodeStyle::new(Style {
                direction: FlexDirection::Column,
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let raw_child = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
            ChildOf(raw_root),
        ))
        .id();

    app.update();
    assert_eq!(
        app.world().get::<ComputedNode>(safe_child).unwrap().rect,
        [0.0, 0.0, 1080.0, 2400.0]
    );

    // Portrait display cutout (118 px top notch) + gesture bar (64 px bottom).
    app.world_mut().resource_mut::<SafeAreaOverride>().0 = Some(SafeArea {
        left: 0,
        top: 118,
        right: 0,
        bottom: 64,
    });
    app.update();
    assert_eq!(
        app.world().get::<ComputedNode>(safe_child).unwrap().rect,
        [0.0, 118.0, 1080.0, 2218.0],
        "SafeAreaPadding child must sit strictly inside the portrait cutout safe rect"
    );
    assert_eq!(
        app.world().get::<ComputedNode>(raw_child).unwrap().rect,
        [0.0, 0.0, 1080.0, 2400.0],
        "roots without SafeAreaPadding must stay full-bleed"
    );

    // Rotate to landscape with a left camera cutout (118 px) and right nav bar (48 px).
    app.world_mut().get_mut::<Window>(window).unwrap().physical_size = (2400, 1080);
    app.world_mut().write_message(WindowResized {
        window,
        width: 2400,
        height: 1080,
    });
    app.world_mut().resource_mut::<SafeAreaOverride>().0 = Some(SafeArea {
        left: 118,
        top: 0,
        right: 48,
        bottom: 0,
    });
    app.update();
    assert_eq!(
        app.world().get::<ComputedNode>(safe_child).unwrap().rect,
        [118.0, 0.0, 2234.0, 1080.0],
        "landscape cutout override must inset left and right edges"
    );

    // Clear the desktop override: layout returns to full-bleed (desktop default zeros).
    app.world_mut().resource_mut::<SafeAreaOverride>().0 = None;
    app.update();
    assert_eq!(
        app.world().get::<ComputedNode>(safe_child).unwrap().rect,
        [0.0, 0.0, 2400.0, 1080.0]
    );
}
