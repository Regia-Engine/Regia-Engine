// SPDX-License-Identifier: MPL-2.0
//! PRF-11 end to end through the agent methods, with the tagging allocator installed
//! (ADR-13385): with the allocation trace on, memory snapshots carry callstacks, and
//! `editor.memory_allocations` lists the allocations made between two snapshots that are still
//! live, grouped by callstack, owner or subsystem.
//!
//! The trace is process-wide, so the tests in this binary run one at a time under `SERIAL`.

use std::sync::{Mutex, PoisonError};

use regia_core::memory::{self, CallFrame, MemoryOwner, Subsystem, TaggingAllocator};
use regia_ecs::prelude::*;
use regia_editor::profiler_source::ProfilerView;
use regia_editor::viewport_agent::Handler;
use serde_json::{Value, json};

#[global_allocator]
static ALLOC: TaggingAllocator = TaggingAllocator::system();

static SERIAL: Mutex<()> = Mutex::new(());

static LOADER: MemoryOwner = MemoryOwner::new(Subsystem::Assets, "assets.alloc_query_loader");
static DECODE: CallFrame = CallFrame::new("alloc_query.decode");

fn handler(name: &str) -> Handler {
    regia_editor::memory_callstacks::methods()
        .into_iter()
        .chain(regia_editor::memory_browser::methods())
        .find(|(schema, _)| schema.name == name)
        .map(|(_, h)| h)
        .unwrap_or_else(|| panic!("{name} is registered"))
}

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(ProfilerView::default());
    world
}

fn group<'q>(answer: &'q Value, key: &str) -> Option<&'q Value> {
    answer["query"]["groups"]
        .as_array()
        .and_then(|groups| groups.iter().find(|g| g["key"] == key))
}

/// Done when (PRF-11): memory snapshots carry callstacks and a query lists them. A block
/// allocated between two snapshots under an owner and a call frame, and still live, is listed
/// under that callstack and owner with its exact size; a block freed in between is not; the
/// export holds the table and the take answer does not.
#[test]
fn a_block_leaked_between_two_snapshots_is_listed_under_its_callstack() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let dir = regia_test_utils::unique_temp_dir("memory-allocations-tracked");
    let allocations = handler("editor.memory_allocations");
    let snapshot = handler("editor.memory_snapshot");
    let mut world = world();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(dir.clone()),
    });

    let on = allocations(&mut world, &json!({ "action": "trace", "on": true })).expect("trace on");
    assert_eq!(on["trace"]["armed"], true, "{on}");
    assert_eq!(on["trace"]["tracking"], true, "{on}");
    // Register the frame before measuring. Some platforms allocate the registry mutex's
    // backing storage on first use, which would otherwise count against the loader.
    memory::scoped_owner(&LOADER, || memory::scoped_frame(&DECODE, || ()));
    let before = snapshot(&mut world, &json!({ "action": "take", "name": "before" })).expect("take");
    assert!(
        before["snapshot"].get("allocations").is_none(),
        "the take answer leaves the table out: {before}"
    );

    let leaked: Vec<u8> = {
        let _owner = memory::enter_owner(&LOADER);
        memory::scoped_frame(&DECODE, || Vec::with_capacity(48_000))
    };
    let freed: Vec<u8> = memory::scoped_frame(&DECODE, || Vec::with_capacity(52_000));
    drop(freed);
    snapshot(&mut world, &json!({ "action": "take", "name": "after" })).expect("take");

    let live = allocations(
        &mut world,
        &json!({ "action": "query", "a": "before", "b": "after", "kind": "live" }),
    )
    .expect("live query");
    let stack = group(&live, "assets.alloc_query_loader > alloc_query.decode")
        .unwrap_or_else(|| panic!("the leaked block's callstack is listed: {live}"));
    assert_eq!(stack["b_bytes"], 48_000, "{stack}");
    assert_eq!(stack["b_count"], 1, "{stack}");
    assert_eq!(
        stack["frames"],
        json!(["assets.alloc_query_loader", "alloc_query.decode"])
    );
    assert!(
        group(&live, "alloc_query.decode").is_none(),
        "the block freed before the second snapshot is not live: {live}"
    );
    assert_eq!(live["query"]["incomplete"], false);

    let by_owner = allocations(
        &mut world,
        &json!({ "action": "query", "a": "before", "b": "after", "group_by": "owner" }),
    )
    .expect("owner query");
    let owner = group(&by_owner, "assets.alloc_query_loader").expect("owner group");
    assert_eq!(
        (owner["b_bytes"].as_u64(), owner["b_count"].as_u64()),
        (Some(48_000), Some(1))
    );

    let growth = allocations(
        &mut world,
        &json!({ "action": "query", "kind": "growth", "group_by": "subsystem" }),
    )
    .expect("growth query over the two newest");
    let assets = group(&growth, "assets").expect("assets grew");
    assert_eq!(assets["delta_bytes"], 48_000, "{growth}");

    let export = snapshot(&mut world, &json!({ "action": "export", "name": "after" })).expect("export");
    let path = export["path"].as_str().expect("path");
    let text = std::fs::read_to_string(path).expect("read back");
    let back: Value = serde_json::from_str(&text).expect("valid JSON");
    let frames = back["allocations"]["callstacks"]
        .as_array()
        .expect("callstacks exported");
    assert!(
        frames
            .iter()
            .any(|c| c["frames"] == json!(["assets.alloc_query_loader", "alloc_query.decode"])),
        "{}",
        back["allocations"]
    );

    let off = allocations(&mut world, &json!({ "action": "trace", "on": false })).expect("trace off");
    assert_eq!(off["trace"]["armed"], false);
    drop(leaked);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A snapshot taken with the trace off has no table; a query over it says so.
#[test]
fn a_snapshot_taken_with_the_trace_off_cannot_be_queried() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let allocations = handler("editor.memory_allocations");
    let snapshot = handler("editor.memory_snapshot");
    let mut world = world();
    allocations(&mut world, &json!({ "action": "trace", "on": false })).expect("trace off");
    snapshot(&mut world, &json!({ "action": "take", "name": "one" })).expect("take");
    snapshot(&mut world, &json!({ "action": "take", "name": "two" })).expect("take");
    let err = allocations(&mut world, &json!({ "action": "query" })).expect_err("no table");
    let reason = err
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str);
    assert_eq!(reason, Some("memory_no_allocations"), "{err:?}");
}
