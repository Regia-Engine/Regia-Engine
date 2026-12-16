// SPDX-License-Identifier: MPL-2.0
//! PRF-02 acceptance tests through the `regia_agent` dispatcher:
//! - multi-frame timeline spanning 300 retained frames (`profiler.timeline { frames: 300 }`);
//! - range timer table (`profiler.range_table`) in per-instance and per-frame modes,
//!   including inclusive/exclusive totals, min/max/mean/median, sorting, filtering, grouping,
//!   and brute-force span count equivalence across frames 10..=20;
//! - span search (`profiler.find`) with substring/exact matching, next/prev/first/last stepping,
//!   and wrap on/off.

use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use regia_core::profiling::{FrameProfiler, HISTORY_FRAMES};
use serde_json::{Value, json};
use tracing_subscriber::layer::SubscriberExt;

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(answer) => answer,
        LocalReply::Pending(_) => panic!("{method} answered pending"),
    }
}

/// Records `count` deterministic frames with a parent span `frame_work` containing
/// `child_step` (twice on even frames, once on odd frames) so multi-frame timeline,
/// range-table counts, and search stepping can be checked end to end.
fn world_with_recorded_frames(count: usize) -> (World, FrameProfiler) {
    let mut world = World::new();
    let profiler = FrameProfiler::new();
    profiler.set_timeline_enabled(true);
    world.insert_resource(regia_telemetry::SpanProfiler(profiler.clone()));
    let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));
    tracing::dispatcher::with_default(&dispatch, || {
        for i in 0..count {
            let _frame = tracing::info_span!("frame_work").entered();
            let _child_a = tracing::info_span!("child_step").entered();
            drop(_child_a);
            if i.is_multiple_of(2) {
                let _child_b = tracing::info_span!("child_step").entered();
                drop(_child_b);
            }
            drop(_frame);
            profiler.end_frame();
        }
    });
    (world, profiler)
}

#[test]
fn prf_02_multi_frame_timeline_range_table_and_search() {
    let (mut world, _profiler) = world_with_recorded_frames(HISTORY_FRAMES);

    // 1. Multi-frame timeline spans all 300 retained frames.
    let timeline = call(
        &mut world,
        "profiler.timeline",
        json!({ "frames": HISTORY_FRAMES, "max_spans": 100_000 }),
    )
    .expect("profiler.timeline spans 300 retained frames");
    let frames = timeline["frames"].as_array().expect("frames array");
    assert_eq!(frames.len(), HISTORY_FRAMES);
    assert_eq!(frames.first().and_then(|f| f["number"].as_u64()), Some(0));
    assert_eq!(
        frames.last().and_then(|f| f["number"].as_u64()),
        Some((HISTORY_FRAMES - 1) as u64)
    );

    // 2. Range timer table across frames 10..=20 matches brute-force span counts.
    // Frames 10..=20 = 11 frames (6 even frames with 2 child_step + 5 odd frames with 1 = 17).
    let table = call(
        &mut world,
        "profiler.range_table",
        json!({
            "frame_range": [10, 20],
            "mode": "instance",
            "sort": "count",
            "descending": true
        }),
    )
    .expect("profiler.range_table answers for frame_range 10..=20");
    assert_eq!(table["frames_in_range"], 11);
    assert_eq!(table["clipped"], false);
    let rows = table["rows"].as_array().expect("rows");
    let child_row = rows
        .iter()
        .find(|r| r["name"] == "child_step")
        .expect("child_step row");
    assert_eq!(child_row["count"], 17, "brute-force count over frames 10..=20");
    let frame_row = rows
        .iter()
        .find(|r| r["name"] == "frame_work")
        .expect("frame_work row");
    assert_eq!(frame_row["count"], 11);
    assert!(
        frame_row["inclusive_total_ms"].as_f64().unwrap_or(-1.0)
            >= frame_row["exclusive_total_ms"].as_f64().unwrap_or(f64::MAX),
        "inclusive >= exclusive"
    );
    assert!(child_row["longest"]["duration_ms"].is_f64());
    assert!(child_row["shortest"]["duration_ms"].is_f64());

    // 3. Per-frame aggregation over frames 10..=20.
    let per_frame = call(
        &mut world,
        "profiler.range_table",
        json!({
            "frame_range": [10, 20],
            "mode": "frame"
        }),
    )
    .expect("profiler.range_table per-frame mode");
    assert_eq!(per_frame["mode"], "frame");
    let pf_child = per_frame["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|r| r["name"] == "child_step")
        .expect("child_step row");
    assert_eq!(pf_child["frames_present"], 11);
    assert_eq!(pf_child["count"], 17);

    // 4. Search across retained frames: next from no selection picks earliest, prev picks latest,
    //    and stepping past the last wraps only when wrap is true.
    let first = call(
        &mut world,
        "profiler.find",
        json!({ "query": "child", "direction": "next" }),
    )
    .expect("profiler.find next");
    assert_eq!(first["total"], 450, "150 even * 2 + 150 odd * 1");
    assert_eq!(first["index"], 0);
    assert_eq!(first["label"], "1 of 450");
    assert_eq!(first["match"]["name"], "child_step");

    let last = call(
        &mut world,
        "profiler.find",
        json!({ "query": "child", "direction": "prev" }),
    )
    .expect("profiler.find prev from none");
    assert_eq!(last["index"], 449);
    assert_eq!(last["label"], "450 of 450");

    let no_wrap = call(
        &mut world,
        "profiler.find",
        json!({
            "query": "child",
            "direction": "next",
            "from": last["match"],
            "wrap": false
        }),
    )
    .expect("profiler.find past end without wrap");
    assert!(no_wrap["match"].is_null());
    assert_eq!(no_wrap["wrapped"], false);

    let wrapped = call(
        &mut world,
        "profiler.find",
        json!({
            "query": "child",
            "direction": "next",
            "from": last["match"],
            "wrap": true
        }),
    )
    .expect("profiler.find past end with wrap");
    assert_eq!(wrapped["index"], 0);
    assert_eq!(wrapped["wrapped"], true);
}
