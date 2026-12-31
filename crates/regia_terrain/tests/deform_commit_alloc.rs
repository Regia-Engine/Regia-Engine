// SPDX-License-Identifier: MPL-2.0
//! Committing a small dig on a terrain with an edit record costs memory for the dig, not for the
//! whole map. Counted per thread; no wall clock.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use regia_app::prelude::*;
use regia_terrain::{
    CdlodConfig, DeformOp, DeformRegion, DirtyRect, FalloffProfile, MinMaxPyramid, QuadNode, Terrain,
    TerrainDeformation, TerrainEdits, TerrainLayers, commit_terrain_deformation,
};

struct Counting;

thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: every method forwards to `System` with the caller's own arguments; counting touches only
// a thread-local `Cell` and never allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = BYTES.try_with(|c| c.set(c.get() + layout.size()));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = BYTES.try_with(|c| c.set(c.get() + new_size));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[test]
fn a_small_commit_does_not_copy_the_map() {
    let n = 1_025u32;
    let heightfield = regia_asset::Heightfield {
        width: n,
        height: n,
        samples: vec![32_768; (n * n) as usize],
    };
    let terrain = Terrain::new(
        &heightfield,
        1_024.0,
        100.0,
        -50.0,
        CdlodConfig::default(),
        5,
        TerrainLayers::default(),
    )
    .expect("terrain");
    let mut world = World::new();
    world.insert_resource(TerrainDeformation::new());
    let entity = world.spawn((terrain, TerrainEdits::default())).id();
    let mut dig = |x: f32| {
        let mut deform = world.resource_mut::<TerrainDeformation>();
        let tx = deform.begin(DeformRegion::Full).expect("begin");
        let op = DeformOp::Dig {
            center: [x, 0.0],
            radius_m: 3.0,
            depth_m: 1.0,
            falloff: FalloffProfile::Quadratic,
        };
        deform.submit(tx, op).expect("submit");
        let before = BYTES.with(Cell::get);
        let commit = commit_terrain_deformation(&mut world, tx).expect("commit");
        (BYTES.with(Cell::get) - before, commit.dirty_rect)
    };
    dig(-20.0);
    let (bytes, rect): (usize, DirtyRect) = dig(20.0);
    let map_bytes = (n * n) as usize * size_of::<f32>();
    assert!(
        bytes < map_bytes / 8,
        "{bytes} bytes for a 3 m dig on a {map_bytes} byte map"
    );

    // The edit record and the height ranges still follow the dig.
    let terrain = world.get::<Terrain>(entity).expect("terrain");
    let fresh = MinMaxPyramid::build_with_grid(&terrain.map, terrain.root_level, terrain.cdlod.grid_size)
        .expect("pyramid");
    for level in 0..=terrain.root_level {
        for z in 0..1u32 << (terrain.root_level - level) {
            for x in 0..1u32 << (terrain.root_level - level) {
                let node = QuadNode { level, x, z };
                assert_eq!(
                    terrain.minmax.node_min_max(node),
                    fresh.node_min_max(node),
                    "{node:?}"
                );
            }
        }
    }
    let edits = world.get::<TerrainEdits>(entity).expect("edits");
    let reseat = edits.scatter_reseat().expect("reseat");
    assert!(reseat.col_end >= rect.col_end && reseat.col_start <= rect.col_start);
}
