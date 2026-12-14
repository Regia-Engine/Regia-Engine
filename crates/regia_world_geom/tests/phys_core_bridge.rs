// SPDX-License-Identifier: MPL-2.0
//! Integration tests verifying `regia_world_geom` geometry over `regia_phys_core`'s unified
//! `HeightGrid`, `TerrainHeight`, `TriIndex`, `BvhTriIndex` and `TriangleSource` traits.

use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::tri_index::TriIndex;
use regia_phys_core::geom::tri_source::TriangleSource;
use regia_phys_core::geom::tris::LayeredGroundParams;
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_phys_core::query::floor::{FloorKind, FloorQuery, FloorRule, GroundRule};
use regia_world_geom::WorldGeom;
use regia_world_geom::compat::ground::{CompatFloorQuery, HULL_FIT_M, query_ground};
use regia_world_geom::compat::hover_ground::{NoGroundDelta, sample_move_floor, sample_move_floor_with_rule};
use regia_world_geom::compat::layout::MouthHole;
use regia_world_geom::compat::mesh::{synthetic_four_decks, synthetic_gallery};
use regia_world_geom::compat::onfoot::{
    Blocker, OnFootFloorQuery, OnFootParams, OnFootSolids, PilotGrid, PilotSolids, WaistReachFloorQuery,
    pilot_floor_y, resolve_feet, resolve_feet_on_floor,
};
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::compat::state::{BODY_REACH_M, TunnelsState};
use regia_world_geom::compat::terrain_patch::{NONE_M, TerrainPatch};
use regia_world_geom::cook::{CookInputs, GroundInput, cook};
use regia_world_geom::cooked::encode_canonical;
use regia_world_geom::ground::GroundLattice;

#[test]
fn terrain_sampler_matches_phys_height_grid_bit_for_bit() {
    let mut raw = Vec::with_capacity(16 * 12);
    for z in 0..12usize {
        for x in 0..16usize {
            raw.push(((x * 7 + z * 13 + ((x ^ z) & 7) * 19) % 4096) as u16);
        }
    }
    let grid = HeightGrid::new(16, 12, raw).expect("16x12 grid");
    let patch = TerrainPatch {
        id: "mouth_west".into(),
        origin: [-10.0, -10.0],
        spacing: 2.0,
        cols: 4,
        rows: 4,
        heights: vec![
            0.0, -2.0, -4.0, NONE_M, //
            -1.0, -6.0, -5.0, -1.0, //
            -2.0, -8.0, -6.0, -2.0, //
            NONE_M, -3.0, -2.0, 0.0,
        ],
    };
    let sampler = TerrainSampler::from_cells(grid, 5.0)
        .with_patches(vec![patch])
        .with_holes(vec![MouthHole {
            opening: "west".into(),
            center: [12.0, 6.0],
            half: [6.0, 6.0],
            yaw: 0.0,
        }]);

    let phys = sampler.to_phys_height_grid();

    // Sample interior, patch, ragged edge, and clamped outside coordinates.
    for iz in -5..=25 {
        for ix in -5..=30 {
            let x = -50.0 + ix as f32 * 3.1;
            let z = -40.0 + iz as f32 * 3.1;
            assert_eq!(
                sampler.grid_height_at_world(x, z).to_bits(),
                phys.grid_base_height(x, z).to_bits(),
                "unpatched grid mismatch at ({x}, {z})"
            );
            assert_eq!(
                sampler.height_at_world(x, z).to_bits(),
                phys.base_height(x, z).to_bits(),
                "patched height mismatch at ({x}, {z})"
            );
        }
    }

    // TerrainHeight returns None inside the mouth hole and Some outside.
    assert!(TerrainHeight::height(&sampler, 12.0, 6.0).is_none());
    assert!(TerrainHeight::height(&sampler, 0.0, 0.0).is_some());

    // TriangleSource yields ascending ids and skips cells inside the hole.
    let mut ids = Vec::new();
    sampler.visit_overlaps(sampler.bounds(), &mut |tri| {
        ids.push(tri.id);
        true
    });
    assert!(!ids.is_empty());
    for w in ids.windows(2) {
        assert!(w[0] < w[1], "TriangleSource ids must be strictly ascending");
    }
}

#[test]
fn tunnel_mesh_tri_index_matches_bvh_candidate_sets_and_keeps_ids() {
    let mesh = synthetic_four_decks();
    assert!(!mesh.is_empty());

    let bvh = mesh.build_bvh_index();
    assert_eq!(bvh.len(), mesh.triangles.len());

    let mut cell_ids = Vec::new();
    let mut bvh_ids = Vec::new();
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut next_f32 = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((state >> 40) as f32) / ((1u32 << 24) as f32)
    };

    let (b_lo, b_hi) = mesh.bounds().expect("non-empty bounds");
    for q in 0..500 {
        let cx = b_lo[0] - 2.0 + (b_hi[0] - b_lo[0] + 4.0) * next_f32();
        let cy = b_lo[1] - 2.0 + (b_hi[1] - b_lo[1] + 4.0) * next_f32();
        let cz = b_lo[2] - 2.0 + (b_hi[2] - b_lo[2] + 4.0) * next_f32();
        let hx = 0.25 + 12.0 * next_f32();
        let hy = 0.25 + 6.0 * next_f32();
        let hz = 0.25 + 12.0 * next_f32();
        let lo = [cx - hx, cy - hy, cz - hz];
        let hi = [cx + hx, cy + hy, cz + hz];

        mesh.query_box(lo, hi, &mut cell_ids);
        bvh.query_box(lo, hi, &mut bvh_ids);
        bvh_ids.sort_unstable();
        assert_eq!(
            cell_ids, bvh_ids,
            "query {q}: 16 m cell TriIndex and BvhTriIndex candidate sets diverged"
        );
    }

    // TriangleSource ids match mesh.triangles indices unchanged.
    for id in 0..mesh.triangles.len() as u32 {
        let src = mesh.triangle_by_id(id).expect("valid id");
        assert_eq!(src.id, id);
        assert_eq!(
            [src.vertices[0].x, src.vertices[0].y, src.vertices[0].z],
            mesh.triangles[id as usize].a
        );
    }

    // StaticTriSet conversion keeps finite triangles queryable.
    let set = mesh
        .to_static_tri_set(LayeredGroundParams::default())
        .expect("static tri set");
    assert_eq!(set.triangle_count(), mesh.triangles.len());
}

#[test]
fn cooked_world_geom_and_ground_lattice_implement_triangle_source() {
    let layout = regia_world_geom::compat::fixtures::for_map("switchbacks").expect("switchbacks");
    let passages = regia_world_geom::passages::PassagesDocument::from_layout(layout)
        .to_ron()
        .expect("passages ron");
    let doc = "(version: 1, ground_tile_cells: 16, layers: [(id: \"tubes\", source: Passages(path: \"map.passages.ron\"))])";
    let terrain = TerrainSampler::new(HeightGrid::square(4, vec![8192; 16]).expect("4x4"), 1280.0)
        .with_zero_counts(16384);
    let ground = GroundInput {
        lattice_n: 4,
        width_m: 1280.0,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; 16],
    };
    let read = |p: &str| {
        if p == "map.passages.ron" {
            Ok(passages.as_bytes().to_vec())
        } else {
            Err(format!("{p}: not found"))
        }
    };
    let run = |d: &str| {
        cook(&CookInputs {
            document: d.as_bytes(),
            ground: &ground,
            terrain: Some(&terrain),
            read_file: &read,
        })
    };
    let out = match run(doc) {
        Ok(o) => o,
        Err(regia_world_geom::cook::CookError::Checks(report))
            if regia_world_geom::checks::only_ramp_facet_failures(&report) =>
        {
            let waived =
                regia_world_geom::checks::waive_ramp_facets(doc, &report).expect("waive ramp facets");
            run(&waived).expect("cook cave waived")
        }
        Err(e) => panic!("cook cave: {e:?}"),
    };
    let bytes = encode_canonical(&out.file.canonical).expect("encode");
    let geom = WorldGeom::from_canonical_bytes(&bytes).expect("load");

    // WorldGeom as TriIndex and TriangleSource over its carved tunnel triangles.
    let mut wg_ids = Vec::new();
    let b = geom.bounds();
    geom.query_box(
        [b.lower.x, b.lower.y, b.lower.z],
        [b.upper.x, b.upper.y, b.upper.z],
        &mut wg_ids,
    );
    assert!(!wg_ids.is_empty());
    let mut src_ids = Vec::new();
    geom.visit_overlaps(b, &mut |tri| {
        assert_eq!(geom.triangle_by_id(tri.id), Some(tri));
        src_ids.push(tri.id);
        true
    });
    assert_eq!(src_ids, wg_ids);

    // GroundLattice as TriangleSource yields ascending cell/triangle ids.
    let lattice = GroundLattice::new(geom.cooked());
    let mut lat_ids = Vec::new();
    lattice.visit_overlaps(
        Aabb {
            lower: Vec3::new(-120.0, -300.0, -120.0),
            upper: Vec3::new(120.0, 100.0, 120.0),
        },
        &mut |tri| {
            assert_eq!(lattice.triangle_by_id(tri.id), Some(tri));
            lat_ids.push(tri.id);
            true
        },
    );
    assert!(!lat_ids.is_empty());
    for w in lat_ids.windows(2) {
        assert!(w[0] < w[1], "lattice triangle ids must be strictly ascending");
    }

    #[cfg(feature = "stage_b")]
    {
        let state = geom.new_state();
        let fq = geom.as_floor_query(&state);
        for (x, z, y) in [
            (0.0, 0.0, 5.0),
            (0.0, 0.0, -50.0),
            (25.0, -15.0, 10.0),
            (-40.0, 30.0, -10.0),
        ] {
            let sup = geom.support(&state, x, z, y);
            let sample = fq.floor_under([x, z], y).expect("stage_b floor_under");
            assert_eq!(sample.y.to_bits(), sup.floor.y.to_bits());
            assert_eq!(sample.normal, sup.floor.normal);
            let raw = fq
                .floor_with_rule([x, z], y, GroundRule::RawGrid)
                .expect("raw_ground");
            assert_eq!(raw.rule, FloorRule::RawGrid);
            assert_eq!(
                fq.ceiling_over([x, z], sup.floor.y),
                geom.ceiling_above(&state, x, z, sup.floor.y).map(|h| h.y)
            );
            let placed = geom.place_floor(&state, x, z);
            let rest = fq
                .rest_floor([x, z], y, geom.settings().hull_fit_m)
                .expect("rest_floor");
            assert_eq!(rest.y.to_bits(), placed.y.to_bits());
        }
    }
}

struct TestSolids {
    solids: PilotSolids,
    fixed: Vec<Blocker>,
}

impl OnFootSolids for TestSolids {
    fn pilot_solids(&self) -> &PilotSolids {
        &self.solids
    }
    fn for_each_building(&self, _f: &mut dyn FnMut(&str, [f32; 3], f32)) {}
    fn for_each_loose_blocker(&self, _f: &mut dyn FnMut(Blocker)) {}
    fn for_each_fixed_blocker(&self, f: &mut dyn FnMut(Blocker)) {
        for &b in &self.fixed {
            f(b);
        }
    }
    fn rock_push_out(&self, x: f32, z: f32, _feet_y: f32, _radius: f32) -> [f32; 2] {
        [x, z]
    }
}

#[test]
fn compat_ground_and_onfoot_queries_route_through_unified_floor_query_bit_for_bit() {
    let terrain = TerrainSampler::new(HeightGrid::square(4, vec![0; 16]).expect("4x4"), 80.0);
    let gallery = synthetic_gallery(12.0, 12.0, -6.0, 1.0, true);
    let tunnels = TunnelsState::<()>::with_mesh(true, gallery.clone());
    let fq = CompatFloorQuery::new(Some(&terrain), Some(&gallery));

    // Stage A column support, nearest floor, rest floor, ceiling and move floor match bit-for-bit.
    for y in [-8.0, -5.5, -2.0, 0.5, 4.0] {
        let sup = query_ground(Some(&terrain), Some(&gallery), 0.0, 0.0, y);
        let sample = fq.floor_under([0.0, 0.0], y).expect("compat floor_under");
        assert_eq!(sample.y.to_bits(), sup.floor.point[1].to_bits());
        assert_eq!(sample.normal, sup.floor.normal);
        assert_eq!(fq.ceiling_over([0.0, 0.0], y), sup.ceiling);

        let near_legacy = tunnels.nearest_floor(Some(&terrain), 0.0, 0.0, y);
        let near_fq = fq.nearest_floor([0.0, 0.0], y).expect("nearest").y;
        assert_eq!(near_legacy.to_bits(), near_fq.to_bits());

        let mv = sample_move_floor(Some(&terrain), &tunnels, &NoGroundDelta, 0.0, 0.0, y);
        let mv_layered = sample_move_floor_with_rule(
            Some(&terrain),
            &tunnels,
            &NoGroundDelta,
            0.0,
            0.0,
            y,
            GroundRule::Layered,
        );
        assert_eq!(mv.to_bits(), mv_layered.to_bits());
    }

    // RawGrid bypasses tunnel deck and returns raw terrain height.
    let raw = fq
        .floor_with_rule([0.0, 0.0], -5.5, GroundRule::RawGrid)
        .expect("raw");
    assert_eq!(raw.rule, FloorRule::RawGrid);
    assert_eq!(raw.y.to_bits(), terrain.height_at_world(0.0, 0.0).to_bits());

    // Place floor / rest_floor agree bit-for-bit.
    let placed = tunnels.place_floor(Some(&terrain), 0.0, 0.0);
    let rest = fq.rest_floor([0.0, 0.0], 0.0, HULL_FIT_M).expect("rest");
    assert_eq!(rest.y.to_bits(), placed.point[1].to_bits());

    // On-foot floor query matches pilot_floor_y and resolve_feet bit-for-bit.
    let params = OnFootParams {
        capsule_radius_m: 0.35,
        height_m: 1.8,
        door_width_m: 1.2,
        building_radius_m: 6.0,
    };
    let mut world_grid = PilotGrid::default();
    world_grid.stamp_floor(0.0, 0.0, -5.6);
    let solids = TestSolids {
        solids: PilotSolids {
            world: world_grid.clone(),
            buildings: Default::default(),
        },
        fixed: vec![Blocker {
            min: [-1.0, -6.0, -1.0],
            max: [1.0, -5.55, 1.0],
            force_block: false,
        }],
    };
    let base_y = tunnels.move_floor(Some(&terrain), 0.0, 0.0, -6.0).point[1];
    let legacy_y = pilot_floor_y(&solids, Some(&terrain), &params, 0.0, 0.0, -6.0, base_y);
    let onfoot_fq = OnFootFloorQuery::new(&solids, Some(&terrain), Some(&gallery), &params);
    let onfoot_sample = onfoot_fq.floor_under([0.0, 0.0], -6.0).expect("onfoot floor");
    assert_eq!(onfoot_sample.y.to_bits(), legacy_y.to_bits());
    assert_eq!(onfoot_sample.kind, FloorKind::Support);
    assert_eq!(onfoot_sample.rule, FloorRule::SupportShape);

    let feet_start = [0.0, -6.0, 0.0];
    let delta = [0.4, 0.2];
    let feet_legacy = resolve_feet(
        &params,
        feet_start,
        delta,
        |x, z| fq.floor_under([x, z], feet_start[1] + BODY_REACH_M).expect("f").y,
        &world_grid,
        &solids.fixed,
        true,
    );
    let feet_unified = resolve_feet_on_floor(
        &params,
        feet_start,
        delta,
        (&WaistReachFloorQuery(&fq), GroundRule::Layered),
        &world_grid,
        &solids.fixed,
        true,
    );
    assert_eq!(feet_legacy, feet_unified);
}
