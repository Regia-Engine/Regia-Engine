// SPDX-License-Identifier: MIT-0
//! Two peers of the toy with different presentation agree word for word, a late joiner resumes from a
//! snapshot, and the schedule is unambiguous.

use lockstep_toy::headless_app;
use regia::framework::desync_hash::{MAX_TRACE_ROWS, desync_rows};
use regia::framework::lockstep_ecs::{
    assert_lockstep_schedule_unambiguous, load_lockstep_world, save_lockstep_world,
};

fn rows(app: &regia::prelude::App) -> Vec<(u64, Vec<u64>)> {
    desync_rows(app.world(), None, MAX_TRACE_ROWS)
        .map(|r| r.rows.into_iter().map(|row| (row.tick, row.words)).collect())
        .unwrap_or_default()
}

#[test]
fn peers_with_different_presentation_agree_and_a_late_joiner_resumes() {
    let mut a = headless_app(0, 0).expect("app");
    let mut b = headless_app(3, 41).expect("app");
    a.finish_plugins();
    b.finish_plugins();
    for _ in 0..150 {
        a.update();
        b.update();
    }
    assert_eq!(rows(&a), rows(&b));
    let snapshot = save_lockstep_world(a.world()).expect("saved");
    for _ in 0..200 {
        a.update();
    }

    let mut joiner = headless_app(1, 7).expect("app");
    joiner.finish_plugins();
    joiner.update();
    load_lockstep_world(joiner.world_mut(), &snapshot).expect("joined");
    for _ in 0..200 {
        joiner.update();
    }
    let (left, right) = (rows(&a), rows(&joiner));
    assert_eq!(left.last().map(|r| r.0), Some(350));
    assert_eq!(left, right, "the joiner's newest rows");
}

#[test]
fn the_toy_schedule_is_unambiguous() {
    let mut app = headless_app(2, 0).expect("app");
    assert_lockstep_schedule_unambiguous(&mut app);
}
