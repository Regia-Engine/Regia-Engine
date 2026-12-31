// SPDX-License-Identifier: MPL-2.0
//! Allocator live-bytes reconciliation for `WorldGeom` ownership, sharing, rebuild and drop.
#![allow(clippy::unwrap_used)]

use regia_world_geom::WorldGeom;
use regia_world_geom::allocation_counter as alloc_counter;
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::{
    CookedPlug, CookedPortal, CookedSection, CookedTile, CookedTriangle, CookedZone, CookedZoneShape,
    CutBitmap, TriKind, TriRange, WorldGeomCooked, encode_canonical,
};
use std::mem::size_of;
use std::sync::Arc;

#[global_allocator]
static GLOBAL: alloc_counter::CountingAlloc = alloc_counter::CountingAlloc::new();

fn build_canonical_bytes(n: u32, tri_groups: u32, section_count: u16) -> Vec<u8> {
    let ground = GroundInput {
        lattice_n: n,
        width_m: (n - 1) as f32,
        offset_m: -40.0,
        step_m: 1.0 / 32.0,
        counts: (0..n * n).map(|k| ((k % n) * 19 + (k / n) * 37) as u16).collect(),
    };
    let mut canonical: WorldGeomCooked = cook(&CookInputs {
        document: b"(version:1, ground_tile_cells:16, layers:[])",
        ground: &ground,
        terrain: None,
        read_file: &|_| Err("no external files".into()),
    })
    .unwrap()
    .file
    .canonical;

    let mut triangles = Vec::new();
    for k in 0..tri_groups {
        let x = (k as i32) * 2_000;
        triangles.push(CookedTriangle {
            v: [[x, -2_000, 0], [x + 2_000, -2_000, 0], [x, -2_000, 2_000]],
            kind: TriKind::Floor,
            flags: 0,
            section: None,
            material: 0,
            layer: 0,
            index: k * 3,
        });
        triangles.push(CookedTriangle {
            v: [[x, -2_000, 0], [x, 1_000, 0], [x + 2_000, -2_000, 0]],
            kind: TriKind::Wall,
            flags: 0,
            section: None,
            material: 0,
            layer: 0,
            index: k * 3 + 1,
        });
        triangles.push(CookedTriangle {
            v: [[x, 1_000, 0], [x, 1_000, 2_000], [x + 2_000, 1_000, 0]],
            kind: TriKind::Roof,
            flags: 0,
            section: None,
            material: 0,
            layer: 0,
            index: k * 3 + 2,
        });
    }
    if !triangles.is_empty() {
        canonical.tiles.push(CookedTile {
            origin_mm: [0, 0],
            triangles,
        });
    }
    canonical.cut_bitmaps.push(CutBitmap {
        tile: 0,
        bits: vec![0u64; (2 * 16 * 16usize).div_ceil(64)],
    });
    for i in 0..section_count {
        canonical.sections.push(CookedSection {
            id: i,
            source: format!("section_allocator_probe_{i:02}"),
            covered: true,
            bounds_mm: [[-4_000, -3_000, -4_000], [4_000, 2_000, 4_000]],
            triangles: vec![TriRange {
                layer: 0,
                start: 0,
                end: 1,
            }],
            portals: vec![i],
            blocker: Some(i),
        });
        canonical.portals.push(CookedPortal {
            id: i,
            sides: [Some(i), None],
            polygon_mm: vec![
                [-1_000, -2_000, 0],
                [1_000, -2_000, 0],
                [1_000, 1_000, 0],
                [-1_000, 1_000, 0],
            ],
            nav_mm: [0, -2_000, 0],
            mouth: Some(format!("portal_allocator_probe_{i:02}")),
            blocker: Some(i),
        });
        canonical.zones.push(CookedZone {
            section: i,
            shape: CookedZoneShape::OrientedBox {
                center_mm: [0, -500, 0],
                half_mm: [4_000, 2_500, 4_000],
                yaw: 0.0,
            },
            exposure: [-2.0, 0.0, 2.0],
            reverb_preset: format!("reverb_allocator_probe_{i:02}"),
            reverb_size_m: 10.0,
        });
        canonical.plugs.push(CookedPlug {
            id: i,
            section: i,
            initially_active: false,
            triangles: TriRange {
                layer: 0,
                start: 0,
                end: 1,
            },
        });
    }
    encode_canonical(&canonical).unwrap()
}

#[test]
fn kib_terrain_memory_accounting_world_geom_reconciles_allocator_live_bytes() {
    let bytes_a = build_canonical_bytes(33, 6, 3);
    let bytes_b = build_canonical_bytes(65, 12, 5);

    alloc_counter::quiet_tracing();
    let _exclusive = alloc_counter::exclusive();
    // Warm any one-time lazy initialization before taking live-byte baselines.
    drop(WorldGeom::from_canonical_bytes(&bytes_a).unwrap());

    let live_0 = alloc_counter::thread_live_bytes();
    let geom_a = WorldGeom::from_canonical_bytes(&bytes_a).unwrap();
    let live_a = alloc_counter::thread_live_bytes() - live_0;
    let reported_heap_a = geom_a.heap_bytes();
    assert_eq!(
        geom_a.resident_bytes(),
        size_of::<WorldGeom>() as u64 + reported_heap_a
    );
    assert_eq!(
        live_a as u64, reported_heap_a,
        "WorldGeom heap allocation delta ({live_a} B) must match WorldGeom::heap_bytes() ({reported_heap_a} B)"
    );

    // Sharing via Arc must not duplicate geometry heap bytes and shared_resident_bytes counts it once.
    let shared_a = Arc::new(geom_a);
    let live_after_arc = alloc_counter::thread_live_bytes() - live_0;
    let shared_a_clone = Arc::clone(&shared_a);
    let live_after_clone = alloc_counter::thread_live_bytes() - live_0;
    assert_eq!(live_after_clone, live_after_arc);
    assert_eq!(
        WorldGeom::shared_resident_bytes([shared_a.as_ref(), shared_a_clone.as_ref()]),
        shared_a.resident_bytes()
    );

    // Rebuilding a second geometry reconciles combined live bytes; dropping the first reconciles back.
    let geom_b = WorldGeom::from_canonical_bytes(&bytes_b).unwrap();
    let reported_heap_b = geom_b.heap_bytes();
    let live_both = alloc_counter::thread_live_bytes() - live_0;
    assert_eq!(
        WorldGeom::shared_resident_bytes([shared_a.as_ref(), shared_a_clone.as_ref(), &geom_b]),
        shared_a.resident_bytes() + geom_b.resident_bytes()
    );
    assert_eq!(
        live_both as u64,
        (live_after_arc as u64) + reported_heap_b,
        "rebuilt geometry live bytes must reconcile with both live instances"
    );

    drop(shared_a_clone);
    assert_eq!(
        alloc_counter::thread_live_bytes() - live_0,
        live_both,
        "dropping one shared handle must keep shared geometry live"
    );
    drop(shared_a);
    let live_only_b = alloc_counter::thread_live_bytes() - live_0;
    assert_eq!(
        live_only_b as u64, reported_heap_b,
        "dropping the last handle to the replaced geometry must reconcile live bytes to the remaining instance"
    );

    drop(geom_b);
    assert_eq!(
        alloc_counter::thread_live_bytes() - live_0,
        0,
        "dropping all geometries must reconcile live bytes back to baseline"
    );
}

#[cfg(feature = "stage_b")]
#[test]
fn kib_terrain_memory_accounting_geom_state_cow_and_drop_reconcile_allocator_live_bytes() {
    use regia_world_geom::{GeomState, GroundEdit};

    let bytes = build_canonical_bytes(65, 6, 2);
    let geom = WorldGeom::from_canonical_bytes(&bytes).unwrap();

    alloc_counter::quiet_tracing();
    let _exclusive = alloc_counter::exclusive();
    // Warm one edit cycle before taking the baseline.
    {
        let mut warm = geom.new_state();
        warm.apply_ground_edit(
            &geom,
            &GroundEdit::Crater {
                x_mm: 0,
                z_mm: 0,
                radius_mm: 4_000,
                depth_mm: 300,
            },
        )
        .unwrap();
    }

    let live_0 = alloc_counter::thread_live_bytes();
    let mut s1 = geom.new_state();
    assert_eq!(
        (alloc_counter::thread_live_bytes() - live_0) as u64,
        s1.heap_bytes(),
        "fresh GeomState heap bytes must match allocator live delta"
    );

    s1.apply_ground_edit(
        &geom,
        &GroundEdit::Crater {
            x_mm: -8_000,
            z_mm: -8_000,
            radius_mm: 6_000,
            depth_mm: 450,
        },
    )
    .unwrap();
    assert!(s1.ground_edits().override_count() > 0);
    let live_s1 = (alloc_counter::thread_live_bytes() - live_0) as u64;
    assert_eq!(
        live_s1,
        s1.heap_bytes(),
        "edited GeomState heap bytes must match allocator live delta"
    );

    // Clone shares override blocks and EditedRanges via Arc: counted once across both states.
    let mut s2 = s1.clone();
    let live_shared = (alloc_counter::thread_live_bytes() - live_0) as u64;
    let shared_heap = GeomState::shared_heap_bytes([&s1, &s2]);
    assert!(
        shared_heap < s1.heap_bytes() + s2.heap_bytes(),
        "cloned states must share Arc allocations rather than double-counting them"
    );
    assert_eq!(
        live_shared, shared_heap,
        "cloned GeomState shared_heap_bytes ({shared_heap}) must equal allocator live delta ({live_shared})"
    );

    // Mutate s2 in another tile: copy-on-write rebuilds EditedRanges and adds new block while
    // keeping s1's untouched override blocks shared.
    s2.apply_ground_edit(
        &geom,
        &GroundEdit::Crater {
            x_mm: 12_000,
            z_mm: 12_000,
            radius_mm: 6_000,
            depth_mm: 500,
        },
    )
    .unwrap();
    let live_diverged = (alloc_counter::thread_live_bytes() - live_0) as u64;
    let diverged_heap = GeomState::shared_heap_bytes([&s1, &s2]);
    assert!(diverged_heap > shared_heap);
    assert_eq!(
        live_diverged, diverged_heap,
        "diverged GeomState shared_heap_bytes ({diverged_heap}) must equal allocator live delta ({live_diverged})"
    );

    // Dropping s2 reconciles back to s1's owned heap bytes; dropping s1 reconciles to 0.
    drop(s2);
    let live_after_drop_s2 = (alloc_counter::thread_live_bytes() - live_0) as u64;
    assert_eq!(
        live_after_drop_s2,
        s1.heap_bytes(),
        "dropping cloned/diverged state must reconcile allocator live bytes back to s1"
    );

    drop(s1);
    assert_eq!(
        alloc_counter::thread_live_bytes() - live_0,
        0,
        "dropping all GeomState instances must reconcile allocator live bytes to 0"
    );
}
