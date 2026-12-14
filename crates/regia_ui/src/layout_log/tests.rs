// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::layout::{LayoutChanges, LayoutDirty, mark_layout_dirty};
use crate::node::UiNode;
use crate::scale::UiScales;

fn app() -> App {
    let mut app = App::new();
    app.init_resource::<LayoutDirty>()
        .init_resource::<LayoutChanges>()
        .init_resource::<UiScales>()
        .init_resource::<LayoutInvalidationLog>()
        .add_systems(PostUpdate, mark_layout_dirty);
    app
}

/// One frame with the layout pass's bookkeeping done by hand: the change list is drained and the
/// full-relayout flag cleared, as `run_ui_layout` does.
fn step(app: &mut App) {
    app.update();
    app.world_mut().resource_mut::<LayoutChanges>().0.clear();
    app.world_mut().resource_mut::<LayoutDirty>().0 = false;
}

fn last(app: &App) -> LayoutInvalidation {
    app.world()
        .resource::<LayoutInvalidationLog>()
        .frames()
        .last()
        .cloned()
        .expect("a logged frame")
}

#[test]
fn layout_invalidations_name_the_full_cause_and_each_nodes_changed_inputs() {
    let mut app = app();
    // Off by default: frames pass with no log entry.
    let node = app
        .world_mut()
        .spawn((UiNode, NodeStyle::default(), Text::new("Save")))
        .id();
    step(&mut app);
    assert_eq!(app.world().resource::<LayoutInvalidationLog>().frames().len(), 0);

    let out = layout_invalidations(app.world_mut(), Some(true), None);
    assert_eq!(out["recording"], true);
    assert_eq!(out["frames"].as_array().map(Vec::len), Some(0));

    // A text edit is an incremental frame naming the node and its input.
    app.world_mut().get_mut::<Text>(node).expect("text").set_changed();
    step(&mut app);
    let frame = last(&app);
    assert!(frame.full.is_empty(), "{frame:?}");
    assert_eq!(
        frame.nodes,
        vec![NodeInvalidation {
            node,
            reasons: vec!["text"]
        }]
    );

    // A new styled node reports both inputs; a style edit on the first reports only "style".
    let other = app
        .world_mut()
        .spawn((UiNode, NodeStyle::default(), NodeName("Panel".into())))
        .id();
    app.world_mut()
        .get_mut::<NodeStyle>(node)
        .expect("style")
        .set_changed();
    step(&mut app);
    let frame = last(&app);
    let reasons = |e: Entity| {
        frame
            .nodes
            .iter()
            .find(|n| n.node == e)
            .map(|n| n.reasons.clone())
    };
    assert_eq!(reasons(node), Some(vec!["style"]));
    assert_eq!(reasons(other), Some(vec!["added", "style"]));
    assert_eq!(frame.nodes_total, 2);

    // A window resize is a full relayout with the window as its cause.
    app.world_mut().resource_mut::<UiScales>().window_size = [800.0, 600.0];
    step(&mut app);
    assert_eq!(last(&app).full, vec!["window"]);

    // An explicit request (a widget or an agent marking the flag) is named too.
    app.world_mut().resource_mut::<LayoutDirty>().mark();
    app.update();
    assert_eq!(last(&app).full, vec!["requested"]);

    // A quiet frame logs nothing.
    app.world_mut().resource_mut::<LayoutDirty>().0 = false;
    let before = app.world().resource::<LayoutInvalidationLog>().frames().len();
    step(&mut app);
    assert_eq!(
        app.world().resource::<LayoutInvalidationLog>().frames().len(),
        before
    );

    // The method reports names read now, newest frames last, and limits to `frames`.
    let out = layout_invalidations(app.world_mut(), None, Some(2));
    let frames = out["frames"].as_array().expect("frames");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1]["full"], json!(["requested"]));
    let out = layout_invalidations(app.world_mut(), None, Some(3));
    let named = &out["frames"][0]["nodes"];
    assert!(
        named
            .as_array()
            .expect("nodes")
            .iter()
            .any(|n| n["name"] == "Panel" && n["reasons"] == json!(["added", "style"]))
    );
    assert_eq!(out["frames"][1]["full"], json!(["window"]));

    // Stopping keeps the log; recording again starts a fresh one.
    let out = layout_invalidations(app.world_mut(), Some(false), None);
    assert_eq!(out["recording"], false);
    assert_eq!(out["logged"], 4);
    let out = layout_invalidations(app.world_mut(), Some(true), None);
    assert_eq!(out["logged"], 0);
}

#[test]
fn the_log_is_bounded_in_frames_and_nodes_per_frame() {
    let mut log = LayoutInvalidationLog::default();
    log.set_recording(true);
    let mut world = World::new();
    let many: HashMap<Entity, u16> = (0..LAYOUT_LOG_NODES_PER_FRAME + 10)
        .map(|_| (world.spawn_empty().id(), bit(3)))
        .collect();
    for frame in 0..(LAYOUT_LOG_FRAMES as u64 + 5) {
        log.push(frame, 0, &many);
    }
    assert_eq!(log.frames().len(), LAYOUT_LOG_FRAMES);
    let first = log.frames().next().expect("first");
    assert_eq!(first.frame, 5);
    assert_eq!(first.nodes.len(), LAYOUT_LOG_NODES_PER_FRAME);
    assert_eq!(first.nodes_total, LAYOUT_LOG_NODES_PER_FRAME + 10);
    assert!(
        first
            .nodes
            .windows(2)
            .all(|p| p[0].node.to_bits() < p[1].node.to_bits())
    );
}
