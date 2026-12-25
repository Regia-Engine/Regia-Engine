// SPDX-License-Identifier: MPL-2.0
//! A settled scatter frame allocates nothing on the calling thread (ADR-16527).
//!
//! The field is warmed until a frame places no tiles, including the collect that fills the
//! record cache and the output `Vec`. The next update and collect, same eye and same view,
//! must ask the allocator for nothing. The output buffer is cleared and reused. Tracing is
//! quiet so a disabled span is not an allocation.

#![allow(clippy::unwrap_used)]
// An empty draw list is transmuted so its capacity survives `update` (ADR-16527).
// The package denies `unsafe_code`, and a test target may opt out (docs/04 § 5).
#![allow(unsafe_code)]

use std::sync::Arc;

use regia_render::FrameMesh;
use regia_terrain::{
    RockStyle, ScatterClass, ScatterField, ScatterLibrary, ScatterMeshRef, ScatterSet, ScatterSource,
    ScatterView, TerrainMap, procedural_rock,
};
use regia_test_utils::alloc_counter::{self, CountingAlloc, quiet_tracing};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

fn boulder_field() -> (ScatterField, ScatterView, [f32; 3]) {
    let map = Arc::new(TerrainMap::from_heights(65, 65, vec![10.0; 65 * 65], 1024.0, 1.0, 0.0).expect("map"));
    let set = ScatterSet {
        classes: vec![ScatterClass {
            name: "boulders".into(),
            meshes: vec![ScatterMeshRef {
                mesh: "rock_a".into(),
                weight: 1.0,
                min_scale: 0.5,
                max_scale: 1.5,
                scale_bias: 1.0,
            }],
            cell_size: 4.0,
            density: 1.0,
            fade_start: 80.0,
            fade_end: 120.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut library = ScatterLibrary::new();
    library.insert(
        "rock_a".into(),
        procedural_rock(3, RockStyle::angular([0.5, 0.4, 0.35])),
    );
    let mut field = ScatterField::new(&set, ScatterSource::new(map), &library, 1).expect("field");
    field.set_background_streaming(false);
    field.apply_default_frame_budget();
    let eye = [0.0, 12.0, 0.0];
    let view = ScatterView::look_at(eye, [0.0, 10.0, -40.0], 1.0, 16.0 / 9.0, 0.1, 500.0);
    (field, view, eye)
}

/// An empty draw list, detached from the field so the next `update` can borrow it mutably.
///
/// The buffer keeps its capacity. A non-empty list still holds meshes that borrow the field,
/// so the caller clears it first.
fn freeze(draws: Vec<FrameMesh<'_>>) -> Vec<FrameMesh<'static>> {
    assert!(draws.is_empty());
    // SAFETY: the list is empty, so it stores no borrows. `FrameMesh`'s layout does not depend
    // on the lifetime.
    unsafe { std::mem::transmute::<Vec<FrameMesh<'_>>, Vec<FrameMesh<'static>>>(draws) }
}

/// Attaches `buf` to the next collect. `buf` must be empty.
fn revive<'a>(buf: Vec<FrameMesh<'static>>) -> Vec<FrameMesh<'a>> {
    // SAFETY: the list is empty. The next collect writes meshes for `'a` and nothing reads a
    // `'static` element.
    unsafe { std::mem::transmute::<Vec<FrameMesh<'static>>, Vec<FrameMesh<'a>>>(buf) }
}

#[test]
fn a_settled_frame_allocates_nothing() {
    quiet_tracing();
    let (mut field, view, eye) = boulder_field();
    let mut parked: Vec<FrameMesh<'static>> = Vec::new();
    let mut idle = 0u32;
    let mut emitted = 0usize;
    for _ in 0..10_000 {
        let stream = field.update(eye);
        let mut draws = revive(parked);
        let _stats = field.collect(&view, &mut draws);
        emitted = draws.len();
        draws.clear();
        parked = freeze(draws);
        if stream.pending_tiles == 0 && stream.placed_tiles == 0 {
            idle += 1;
            if idle >= 2 {
                break;
            }
        } else {
            idle = 0;
        }
    }
    assert!(idle >= 2, "streaming did not settle");
    assert!(emitted > 0, "the boulder field emitted nothing");
    let ((stream, got), allocated) = alloc_counter::measure(|| {
        let stream = field.update(eye);
        let mut draws = revive(std::mem::take(&mut parked));
        field.collect(&view, &mut draws);
        let got = draws.len();
        draws.clear();
        parked = freeze(draws);
        (stream, got)
    });
    assert_eq!(got, emitted);
    assert_eq!(
        allocated.allocs,
        0,
        "settled frame allocated {} bytes ({} requests); phases {:?}",
        allocated.bytes,
        allocated.allocs,
        field.cpu_phases()
    );
    assert_eq!(field.cpu_phases().tiles_placed, 0);
    assert_eq!(field.cpu_phases().tiles_rebuilt, 0);
    assert_eq!(stream.placed_tiles, 0);
}
