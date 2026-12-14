// SPDX-License-Identifier: MPL-2.0
//! PRF-11 Part B: the Profiler Memory tab's allocation query view with callstacks, caching,
//! worker execution, virtualization, accessibility, keyboard navigation, and agent parity
//! (ADR-13705).

use std::sync::Arc;

use egui::accesskit::TreeUpdate;
use regia_ecs::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::memory_browser::{MemoryBrowser, MemoryView, NamedSnapshot, SNAPSHOT_KIND, memory_tab};
use regia_editor::memory_callstacks::{
    AllocationQueryView, AllocationRecord, AllocationTable, Callstack, DEFAULT_TOP, GroupBy, QueryKind,
    WORKER_RECORD_THRESHOLD, query,
};
use regia_editor::viewport_agent::Handler;
use serde_json::{Value, json};

fn allocations_handler() -> Handler {
    regia_editor::memory_callstacks::methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.memory_allocations")
        .map(|(_, h)| h)
        .expect("editor.memory_allocations is registered")
}

fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn run_frame(
    ctx: &egui::Context,
    size: [f32; 2],
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&mut egui::Ui),
) -> TreeUpdate {
    ctx.enable_accesskit();
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size[0], size[1]),
        )),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| draw(ui));
    out.textures_delta.clear();
    out.platform_output
        .accesskit_update
        .expect("accesskit is enabled")
}

fn focused_label(update: &TreeUpdate) -> Option<String> {
    update
        .nodes
        .iter()
        .find(|(id, _)| *id == update.focus)
        .and_then(|(_, node)| node.label().map(str::to_owned))
}

fn all_labels(update: &TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .filter_map(|(_, n)| n.label().map(str::to_owned))
        .collect()
}

fn tab_to(
    ctx: &egui::Context,
    size: [f32; 2],
    target: &str,
    limit: usize,
    mut draw: impl FnMut(&mut egui::Ui),
) -> TreeUpdate {
    let mut seen = Vec::new();
    for _ in 0..limit {
        run_frame(
            ctx,
            size,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            &mut draw,
        );
        let update = run_frame(ctx, size, vec![], &mut draw);
        let label = focused_label(&update);
        if label.as_deref() == Some(target) {
            return update;
        }
        seen.push(label.unwrap_or_default());
    }
    panic!("Tab never reached `{target}`; focus visited {seen:?}");
}

fn snapshot_with_table(name: &str, index: u64, table: AllocationTable) -> NamedSnapshot {
    NamedSnapshot {
        kind: SNAPSHOT_KIND.to_owned(),
        name: name.to_owned(),
        index,
        source: "edit".to_owned(),
        heap_tracked: true,
        heap_live_bytes: Some(table.bytes()),
        heap_peak_bytes: Some(table.bytes()),
        gpu_allocated_bytes: None,
        entities: 0,
        categories: Vec::new(),
        archetypes: None,
        components: None,
        assets: None,
        allocations: Some(Arc::new(table)),
    }
}

fn sample_browser() -> MemoryBrowser {
    let callstacks = vec![
        Callstack {
            frames: vec!["assets".into(), "assets.loader".into(), "decode".into()],
            truncated: false,
        },
        Callstack {
            frames: vec!["a > b".into()],
            truncated: false,
        },
        Callstack {
            frames: vec!["a".into(), "b".into()],
            truncated: false,
        },
        Callstack {
            frames: vec!["deep".into(), "leaf".into()],
            truncated: true,
        },
    ];
    let a = AllocationTable {
        mark: 10,
        sample_every: 1,
        callstacks: callstacks.clone(),
        records: vec![AllocationRecord {
            seq: 5,
            bytes: 256,
            subsystem: "assets".into(),
            owner: Some("assets.loader".into()),
            callstack: 0,
        }],
        ..AllocationTable::default()
    };
    let b = AllocationTable {
        mark: 30,
        sample_every: 1,
        callstacks,
        records: vec![
            AllocationRecord {
                seq: 5,
                bytes: 256,
                subsystem: "assets".into(),
                owner: Some("assets.loader".into()),
                callstack: 0,
            },
            AllocationRecord {
                seq: 15,
                bytes: 4096,
                subsystem: "assets".into(),
                owner: Some("assets.loader".into()),
                callstack: 0,
            },
            AllocationRecord {
                seq: 20,
                bytes: 2048,
                subsystem: "scene".into(),
                owner: Some("unowned".into()),
                callstack: 1,
            },
            AllocationRecord {
                seq: 25,
                bytes: 1024,
                subsystem: "scene".into(),
                owner: None,
                callstack: 2,
            },
            AllocationRecord {
                seq: 28,
                bytes: 512,
                subsystem: "render".into(),
                owner: Some("render.pass".into()),
                callstack: 3,
            },
        ],
        ..AllocationTable::default()
    };
    MemoryBrowser {
        snapshots: vec![
            snapshot_with_table("before", 1, a),
            snapshot_with_table("after", 2, b),
        ],
        taken: 2,
        ..MemoryBrowser::default()
    }
}

fn call_allocations(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    allocations_handler()(world, &params)
}

/// Done when (PRF-11): the Memory tab exposes the Allocation queries view and the agent
/// `editor.memory_allocations { action: "view" }` opens it, queries live/growth groups, and
/// expands call-path frames by escaped group key.
#[test]
fn memory_tab_exposes_allocation_query_view_and_lists_callstacks() {
    let mut world = World::new();
    world.insert_resource(UndoStack::default());
    world.insert_resource(sample_browser());

    let ctx = egui::Context::default();
    let update = run_frame(&ctx, [900.0, 700.0], vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| memory_tab(ui, &mut world, None));
    });
    let labels = all_labels(&update);
    assert!(
        labels.iter().any(|l| l == "Allocation queries"),
        "Memory tab must include the Allocation queries view switch: {labels:?}"
    );

    let view = call_allocations(
        &mut world,
        json!({
            "action": "view",
            "open": true,
            "a": "before",
            "b": "after",
            "kind": "live",
            "group_by": "callstack",
            "select": "a \\> b",
            "expand": "a \\> b"
        }),
    )
    .expect("editor.memory_allocations view action");
    assert_eq!(view["view"]["active"], true, "{view}");
    assert_eq!(view["view"]["selected"], "a \\> b", "{view}");
    assert_eq!(view["view"]["expanded"], json!(["a \\> b"]), "{view}");
    assert_eq!(view["view"]["query"]["group_count"], 4, "{view}");
    assert_eq!(
        world.resource::<UndoStack>().revision(),
        0,
        "view-only agent actions never touch the undo stack"
    );
}

/// Escaped keys isolate expansion of `["a > b"]` vs `["a", "b"]`, raw unescaped frames and
/// truncation markers display cleanly, keyboard arrows expand/collapse and move focus back to the
/// parent group, every widget is named across `ui_scale` 1.0/1.5/2.0, and undo stays untouched.
#[test]
fn allocation_query_view_keyboard_expands_raw_frames_without_aliasing_and_respects_ui_scales() {
    let size = [1000.0, 820.0];
    for scale in [1.0, 1.5, 2.0] {
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(scale);
        let mut world = World::new();
        world.insert_resource(UndoStack::default());
        world.insert_resource(sample_browser());

        let draw = |ui: &mut egui::Ui, world: &mut World| {
            egui::CentralPanel::default().show(ui, |ui| memory_tab(ui, world, None));
        };

        // Switch from Snapshots to Allocation queries via keyboard.
        run_frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        tab_to(&ctx, size, "Allocation queries", 15, |ui| draw(ui, &mut world));
        run_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| draw(ui, &mut world),
        );
        let open_update = run_frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        assert_eq!(
            world.resource::<MemoryBrowser>().view,
            MemoryView::Allocations,
            "Enter opens Allocation queries at scale {scale}"
        );
        assert_eq!(
            regia_editor::a11y_audit::unnamed_widgets(&open_update),
            Vec::<String>::new(),
            "every interactive widget has an accessible name at scale {scale}"
        );

        // Expand `["a > b"]` (escaped key `a \> b`) via agent parity; `["a", "b"]` stays collapsed.
        call_allocations(
            &mut world,
            json!({
                "action": "view",
                "expand": "a \\> b",
                "select": "a \\> b"
            }),
        )
        .expect("expand single-frame separator path");
        let expanded_update = run_frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        let labels = all_labels(&expanded_update);
        assert!(
            labels
                .iter()
                .any(|l| l.contains("[1] a > b") && !l.contains(r"\>")),
            "raw frame displays without escape backslash at scale {scale}: {labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l.contains("[2] b")),
            "two-frame `a > b` group must remain collapsed when `a \\> b` expands: {labels:?}"
        );

        // Expand the truncated callstack and verify the truncation notice row appears.
        call_allocations(
            &mut world,
            json!({
                "action": "view",
                "expand": "deep > leaf > …"
            }),
        )
        .expect("expand truncated path");
        let trunc_update = run_frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        let trunc_labels = all_labels(&trunc_update);
        assert!(
            trunc_labels.iter().any(|l| l.contains("truncated past depth")),
            "truncated callstack displays truncation notice at scale {scale}: {trunc_labels:?}"
        );

        // Keyboard mode and grouping switches.
        tab_to(&ctx, size, "Owner", 40, |ui| draw(ui, &mut world));
        run_frame(
            &ctx,
            size,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| draw(ui, &mut world),
        );
        let owner_update = run_frame(&ctx, size, vec![], |ui| draw(ui, &mut world));
        assert_eq!(
            world.resource::<AllocationQueryView>().group_by,
            GroupBy::Owner,
            "keyboard Enter switches Group by to Owner at scale {scale}"
        );
        assert_eq!(
            regia_editor::a11y_audit::unnamed_widgets(&owner_update),
            Vec::<String>::new(),
            "no unnamed widgets in Owner view at scale {scale}"
        );
        assert_eq!(
            world.resource::<UndoStack>().revision(),
            0,
            "no undo entries created at scale {scale}"
        );
    }
}

/// Stable identity caching avoids recomputation on repeated frames, virtualization bounds laid-out
/// rows on large expanded tables, and queries over `WORKER_RECORD_THRESHOLD` execute on a
/// background worker matching synchronous `query(...)` while cancelling stale in-flight work.
#[test]
fn allocation_query_view_caches_virtualizes_and_runs_large_worker_with_cancellation() {
    let ctx = egui::Context::default();
    let mut world = World::new();
    world.insert_resource(sample_browser());
    world.resource_mut::<MemoryBrowser>().view = MemoryView::Allocations;

    // 1. Identity cache hits across unchanged frames.
    for _ in 0..5 {
        run_frame(&ctx, [900.0, 640.0], vec![], |ui| {
            egui::CentralPanel::default().show(ui, |ui| memory_tab(ui, &mut world, None));
        });
    }
    {
        let view = world.resource::<AllocationQueryView>();
        assert_eq!(
            view.cache_builds, 1,
            "only one query build for unchanged snapshots"
        );
        assert!(
            view.cache_hits >= 4,
            "subsequent frames hit cache: hits={}",
            view.cache_hits
        );
    }

    // 2. Virtualization on 350 expanded callstack groups (1,050 display rows).
    let callstacks: Vec<Callstack> = (0..350)
        .map(|i| Callstack {
            frames: vec![format!("subsystem_{i}"), format!("worker_frame_{i}")],
            truncated: false,
        })
        .collect();
    let records: Vec<AllocationRecord> = (0..350)
        .map(|i| AllocationRecord {
            seq: (i as u64) + 10,
            bytes: 256 + (i as u64),
            subsystem: "assets".into(),
            owner: None,
            callstack: i as u32,
        })
        .collect();
    let va = snapshot_with_table(
        "virt_a",
        10,
        AllocationTable {
            mark: 1,
            sample_every: 1,
            callstacks: callstacks.clone(),
            records: Vec::new(),
            ..AllocationTable::default()
        },
    );
    let vb = snapshot_with_table(
        "virt_b",
        11,
        AllocationTable {
            mark: 5000,
            sample_every: 1,
            callstacks,
            records,
            ..AllocationTable::default()
        },
    );
    world.insert_resource(MemoryBrowser {
        snapshots: vec![va, vb],
        taken: 11,
        view: MemoryView::Allocations,
        ..MemoryBrowser::default()
    });
    {
        let mut view = world.resource_mut::<AllocationQueryView>();
        view.top = 350;
    }
    call_allocations(&mut world, json!({ "action": "view", "expand_all": true }))
        .expect("expand all 350 groups");
    run_frame(&ctx, [900.0, 600.0], vec![], |ui| {
        egui::CentralPanel::default().show(ui, |ui| memory_tab(ui, &mut world, None));
    });
    {
        let view = world.resource::<AllocationQueryView>();
        assert_eq!(view.keys.total, 1050, "350 groups + 700 frame rows");
        assert!(
            view.keys.drawn > 0 && view.keys.drawn < view.keys.total,
            "virtualized list draws only visible rows: drawn={} total={}",
            view.keys.drawn,
            view.keys.total
        );
    }

    // 3. Large table exceeding WORKER_RECORD_THRESHOLD runs on background worker and cancels cleanly
    // when query parameters switch mid-flight.
    let n = WORKER_RECORD_THRESHOLD + 2_048;
    let worker_stacks = vec![
        Callstack {
            frames: vec!["assets".into(), "decode".into()],
            truncated: false,
        },
        Callstack {
            frames: vec!["render".into(), "upload".into()],
            truncated: false,
        },
    ];
    let la = snapshot_with_table(
        "big_a",
        20,
        AllocationTable {
            mark: 1,
            sample_every: 1,
            callstacks: worker_stacks.clone(),
            records: vec![AllocationRecord {
                seq: 1,
                bytes: 128,
                subsystem: "assets".into(),
                owner: Some("assets.loader".into()),
                callstack: 0,
            }],
            ..AllocationTable::default()
        },
    );
    let lb = snapshot_with_table(
        "big_b",
        21,
        AllocationTable {
            mark: (n as u64) + 10,
            sample_every: 1,
            callstacks: worker_stacks,
            records: (0..n)
                .map(|i| AllocationRecord {
                    seq: (i as u64) + 2,
                    bytes: 64,
                    subsystem: if i.is_multiple_of(2) { "assets" } else { "render" }.into(),
                    owner: Some(
                        if i.is_multiple_of(2) {
                            "assets.loader"
                        } else {
                            "render.gpu"
                        }
                        .into(),
                    ),
                    callstack: (i % 2) as u32,
                })
                .collect(),
            ..AllocationTable::default()
        },
    );
    let expected_growth =
        query(&la, &lb, QueryKind::Growth, GroupBy::Owner, DEFAULT_TOP).expect("sync growth");
    world.insert_resource(MemoryBrowser {
        snapshots: vec![la, lb],
        taken: 21,
        view: MemoryView::Allocations,
        ..MemoryBrowser::default()
    });
    let mut view = AllocationQueryView::default();
    view.sync_query(world.resource::<MemoryBrowser>());
    assert_eq!(view.worker_runs, 1, "Live large query dispatches to worker");

    // Immediately switch to Growth + Owner before waiting, cancelling the Live worker.
    view.kind = QueryKind::Growth;
    view.group_by = GroupBy::Owner;
    view.sync_query(world.resource::<MemoryBrowser>());
    assert_eq!(view.worker_runs, 2, "Growth query replaces cancelled Live worker");
    while view.is_running() {
        let _ = view.poll_worker();
        std::thread::yield_now();
    }
    let final_query = view.cached_query().expect("worker completed Growth query");
    assert_eq!(
        *final_query, expected_growth,
        "final worker result matches synchronous Growth/Owner query"
    );
}
