// SPDX-License-Identifier: MPL-2.0
//! Debug-draw acceptance checks: per-item line and label expiry, and debug text drawn with the UI
//! glyph source.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{DebugDraw, DebugLabelGlyphs, ExtractedFrame, gizmos::GizmoPlugin};

fn app() -> App {
    let mut app = App::new();
    app.init_resource::<ExtractedFrame>()
        .add_plugins(GizmoPlugin)
        .add_plugins(regia_ui::UiPlugin::code_only());
    app
}

#[test]
fn debug_item_expires_after_its_duration() {
    let mut app = app();
    let mut draw = DebugDraw::default();
    for duration in [1, 3] {
        draw.line_for([0.0; 3], [1.0, 0.0, 0.0], [1.0; 4], duration);
        draw.text([0.0; 3], format!("{duration}"), 0.5, [1.0; 4], duration);
    }
    app.insert_resource(draw);

    // Each fixed step runs extraction once, with no wall clock or GPU involved.
    for (step, remaining) in [1, 1, 0, 0].into_iter().enumerate() {
        app.world_mut().run_schedule(Render);
        let draw = app.world().resource::<DebugDraw>();
        assert_eq!(draw.lines.len(), remaining, "step {}", step + 1);
        assert_eq!(draw.texts.len(), remaining, "step {}", step + 1);
        if step == 1 {
            assert_eq!(draw.lines[0].duration, 1);
            assert_eq!(draw.texts[0].text, "3");
        }
        let frame = &app.world().resource::<ExtractedFrame>().gizmos;
        assert_eq!(frame.segment_count(), [2, 1, 1, 0][step]);
        let glyph_count: usize = frame.labels.iter().map(|batch| batch.vertices.len() / 6).sum();
        assert_eq!(glyph_count, [2, 1, 1, 0][step]);
    }
}

#[test]
fn debug_text_uses_the_ui_atlas() {
    let mut app = app();
    // UiPlugin installed the source. Keep its page identity before extraction so a
    // separate debug font (even one whose page index is also zero) cannot pass.
    let (glyphs, pages) = app
        .world_mut()
        .resource_mut::<DebugLabelGlyphs>()
        .layout("Hi 7")
        .expect("UI glyph source installed");
    assert_eq!(glyphs.len(), 3);
    let mut draw = DebugDraw::default();
    draw.text([0.0; 3], "Hi 7", 0.5, [1.0; 4], 1);
    draw.texts[0].depth_test = false;
    app.insert_resource(draw);
    app.world_mut().run_schedule(Render);

    let frame = &app.world().resource::<ExtractedFrame>().gizmos;
    assert_eq!(frame.segment_count(), 0, "UI labels use quads");
    assert_eq!(frame.labels.len(), pages.len());
    for batch in &frame.labels {
        let (id, page) = pages
            .iter()
            .find(|(id, _)| *id == batch.page.0)
            .expect("UI atlas page id");
        assert_eq!(batch.page.0, *id);
        assert!(Arc::ptr_eq(&batch.page.1.texels, &page.texels));
        assert_eq!(batch.page.1.generation, page.generation);
        assert!(batch.on_top);
        assert_eq!(
            batch.vertices.len(),
            glyphs.iter().filter(|g| g.page == *id).count() * 6
        );
    }
    app.world_mut().run_schedule(Render);
    assert!(app.world().resource::<ExtractedFrame>().gizmos.labels.is_empty());
}
