// SPDX-License-Identifier: MPL-2.0
//! ADR-16219: `ExternalReplication::relevant_clients` does not allocate when the output vector
//! has room for every client. Its own test binary: it installs a counting global allocator and
//! holds a single test. Counts, not time. Only the measuring thread's allocations count
//! (ADR-16365): libtest's main thread makes its own first allocations after it spawns the test
//! thread, and on a loaded host they can fall inside the measured loop.

// A counting global allocator is an `unsafe impl` by definition (as the crate's other allocation
// tests do); the shared one in `regia_test_utils` would pull the engine into this binary.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use glam::Vec3;
use regia_net::PeerId;
use regia_net::external_replication::{ExternalClass, ExternalConfig, ExternalReplication};
use regia_net::interest::RelevanceShape;
use regia_net::snapshot_delta::{FieldDef, FieldKind, SnapshotSchema};

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Set on the test's thread while it measures.
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static MEASURING: Cell<bool> = const { Cell::new(false) };
}

/// Counts one allocation when it happens on a measuring thread. `try_with`: an allocation during
/// thread teardown finds the flag gone and does not count.
fn note() {
    if MEASURING.try_with(Cell::get).unwrap_or(false) {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: forwards every call to the system allocator unchanged; the counter is an atomic.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller's contract for `alloc` is passed through.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: the caller's contract for `realloc` is passed through.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const CLIENTS: u32 = 64;

#[test]
fn relevant_clients_does_not_allocate_with_room_in_the_output() {
    let schema = SnapshotSchema::new(vec![FieldDef::new(
        "pos",
        FieldKind::Vec3Quantised {
            min: Vec3::splat(-4096.0),
            max: Vec3::splat(4096.0),
            bits: 21,
        },
    )])
    .expect("schema");
    let spatial = |radius| ExternalClass {
        relevance: RelevanceShape::Spatial {
            radius,
            hysteresis: 0.1,
        },
        ..ExternalClass::default()
    };
    let config = ExternalConfig {
        classes: vec![
            spatial(120.0),
            spatial(600.0),
            ExternalClass {
                relevance: RelevanceShape::World,
                ..ExternalClass::default()
            },
        ],
        ..ExternalConfig::default()
    };
    let mut rep: ExternalReplication<u32> = ExternalReplication::new(schema, config).expect("new");
    for c in 0..CLIENTS {
        let peer = PeerId(c + 1);
        rep.add_client(peer).expect("client");
        let x = (c % 8) as f32 * 200.0 - 800.0;
        let z = (c / 8) as f32 * 200.0 - 800.0;
        rep.set_viewpoints(peer, &[Vec3::new(x, 0.0, z), Vec3::new(x + 40.0, 0.0, z - 30.0)])
            .expect("viewpoints");
    }
    for key in 0..500u32 {
        let p = Vec3::new(
            (key % 25) as f32 * 64.0 - 800.0,
            0.0,
            (key / 25) as f32 * 80.0 - 800.0,
        );
        rep.upsert(key, p, (key % 3) as u16).expect("upsert");
    }
    let mut out = Vec::with_capacity(CLIENTS as usize);
    let points: Vec<Vec3> = (0..1000u32)
        .map(|i| {
            Vec3::new(
                (i * 37 % 1700) as f32 - 850.0,
                (i % 5) as f32,
                (i * 91 % 1700) as f32 - 850.0,
            )
        })
        .collect();
    // The counter sees an allocation on the measuring thread.
    let probe_before = ALLOCS.load(Ordering::Relaxed);
    MEASURING.set(true);
    let probe = std::hint::black_box(Box::new(0u64));
    MEASURING.set(false);
    drop(probe);
    assert!(
        ALLOCS.load(Ordering::Relaxed) > probe_before,
        "the counting allocator sees this thread"
    );
    let before = ALLOCS.load(Ordering::Relaxed);
    MEASURING.set(true);
    let mut hits = 0usize;
    for (i, p) in points.iter().enumerate() {
        rep.relevant_clients(*p, (i % 3) as u16, &mut out)
            .expect("relevant_clients");
        hits += out.len();
    }
    MEASURING.set(false);
    let allocs = ALLOCS.load(Ordering::Relaxed) - before;
    assert_eq!(
        allocs, 0,
        "relevant_clients allocated {allocs} times over 1000 calls"
    );
    assert!(hits > 1000, "the calls found clients ({hits})");
}
