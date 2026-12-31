// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests and cross-target Strict/Fast goldens for physics v2 D2 world geometry
//! (spec 142 § 4, ADR-14309):
//!
//! - `ConvexPart -> Hull` and `CollisionModel -> Shape` conversion and dynamic contact.
//! - Unified `TriIndex` + `TriangleSource` over `MeshData`/`Mesh`, `BvhTriIndex`, and
//!   `StaticTriSet` with original `u32` triangle ids unchanged.
//! - Widened single `HeightGrid` (`GridConvention`, `HeightInterp`, `EdgeRule`, `PatchRule`,
//!   cell-mask holes/shafts) and parameterized `LayeredTerrain` (holes + extra floor layers).
//! - Deterministic `HeightDeltaField` displacement hook wired into `HeightField` and Stage 0 of
//!   `World::step` (crater, quake wave, custom integer-mm hook, waking overlapping sleeping bodies,
//!   deterministic dirty-cell list, snapshot/restore persistence).

#[path = "support/rng.rs"]
mod rng;

use std::sync::Arc;

use regia_phys_core::field::{
    DirtyCell, DisplacementWave, HeightDeltaEdit, HeightDeltaHook, HeightDeltaWriter, WaveProfile,
};
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::height::{
    CELL_HOLE, CELL_SHAFT, CELL_SOLID, Diagonal, EdgeRule, GridConvention, GridFrame, HeightGrid,
    HeightInterp, HeightPatch, PatchRule,
};
use regia_phys_core::geom::mesh::{BvhTriIndex, Mesh, MeshData, MeshDef};
use regia_phys_core::geom::model::{CollisionModel, ConvexPart};
use regia_phys_core::geom::terrain::{LayeredTerrain, LayeredTerrainRule};
use regia_phys_core::geom::tri_index::TriIndex;
use regia_phys_core::geom::tri_source::{HeightField, TriangleSource};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::geom::{HullParams, TerrainHeight};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::state;
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};

const DT: f32 = 1.0 / 60.0;
const GOLDEN_TAG: u64 = u64::from_le_bytes(*b"RGD2WGGD");

fn make_box_points(min: [f32; 3], max: [f32; 3]) -> Vec<[f32; 3]> {
    let mut pts = Vec::with_capacity(8);
    for &x in &[min[0], max[0]] {
        for &y in &[min[1], max[1]] {
            for &z in &[min[2], max[2]] {
                pts.push([x, y, z]);
            }
        }
    }
    pts
}

fn flat_height_field(cols: usize, rows: usize, origin: [f32; 2], spacing: f32) -> HeightField {
    let frame = GridFrame {
        origin,
        spacing,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Rising),
        cols,
        rows,
        vec![0.0; cols * rows],
    )
    .expect("flat grid");
    HeightField::from_grid(grid).expect("valid test fixture")
}

#[test]
fn convex_part_and_collision_model_convert_and_collide() {
    let params = HullParams::default();
    let base_pts = make_box_points([-1.0, 0.0, -0.5], [1.0, 0.5, 0.5]);
    let turret_pts = make_box_points([-0.4, 0.5, -0.4], [0.4, 1.1, 0.4]);

    let part_a = ConvexPart::from_points("hull_base", &base_pts, &params).expect("base part");
    let part_b = ConvexPart::from_points("turret", &turret_pts, &params).expect("turret part");

    // Direct ConvexPart -> Hull conversion.
    let hull_a = Hull::from_convex_part(&part_a).expect("hull from convex part");
    let hull_a_try = Hull::try_from(&part_a).expect("TryFrom<&ConvexPart>");
    assert_eq!(hull_a, hull_a_try);
    let single_shape = Shape::from_convex_part(&part_a).expect("shape from convex part");
    assert!(matches!(single_shape, Shape::Hull(_)));
    assert!(single_shape.is_valid());

    // Single-part CollisionModel -> Shape::Hull.
    let single_model = CollisionModel::from_parts(vec![part_a.clone()]).expect("single model");
    let single_model_shape = Shape::from_collision_model(&single_model).expect("single model shape");
    assert_eq!(single_model_shape, single_shape);

    // Multi-part CollisionModel -> Shape::Compound of hulls.
    let model = CollisionModel::from_parts(vec![part_a, part_b]).expect("compound model");
    let compound_shape = Shape::from_collision_model(&model).expect("compound model shape");
    assert!(matches!(compound_shape, Shape::Compound(_)));
    assert!(compound_shape.is_valid());

    // DetState + StateHash round-trip on the converted Shape.
    let bytes = state::snapshot(&compound_shape, 0).expect("snapshot shape");
    let (_, restored): (u64, Shape) = state::restore(&bytes).expect("restore shape");
    assert_eq!(restored.state_hash(), compound_shape.state_hash());
    assert_eq!(restored, compound_shape);

    // Drop the converted compound model onto a flat height field in World.
    let mut world = World::new(WorldDef::default());
    let ground_def = BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::height_field(flat_height_field(17, 17, [-8.0, -8.0], 1.0))),
    );
    world.create_body(&ground_def).expect("ground");
    let body_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 2.0, 0.0),
        ShapeDef::new(compound_shape),
    );
    let body = world.create_body(&body_def).expect("compound body");
    assert!(world.mass(body) > 0.0);

    for _ in 0..180 {
        world.step(DT);
    }
    assert!(world.validate().is_ok());
    let pos = world.position(body);
    assert!(
        pos.y > -0.05 && pos.y < 0.25,
        "converted compound should rest on flat ground, got y={}",
        pos.y
    );
}

#[test]
fn tri_index_and_triangle_source_agree_across_mesh_bvh_and_static_set() {
    let mut r = rng::Rng::new(0xD200_0001_5452_4953);
    let mut floor_tris: Vec<[[f32; 3]; 3]> = Vec::new();
    let mut wall_tris: Vec<[[f32; 3]; 3]> = Vec::new();

    // 48 upward floor triangles and 24 solid wall/ceiling triangles.
    for _ in 0..48 {
        let cx = r.f32() * 40.0 - 20.0;
        let cy = r.f32() * 6.0;
        let cz = r.f32() * 40.0 - 20.0;
        let sx = 1.5 + r.f32() * 3.0;
        let sz = 1.5 + r.f32() * 3.0;
        floor_tris.push([
            [cx, cy, cz],
            [cx, cy + (r.f32() - 0.5) * 0.4, cz + sz],
            [cx + sx, cy + (r.f32() - 0.5) * 0.4, cz],
        ]);
    }
    for _ in 0..24 {
        let cx = r.f32() * 40.0 - 20.0;
        let cy = r.f32() * 4.0;
        let cz = r.f32() * 40.0 - 20.0;
        wall_tris.push([[cx, cy, cz], [cx + 2.5, cy, cz], [cx + 2.5, cy + 3.0, cz]]);
    }

    // 1. MeshData / Mesh BVH vs standalone BvhTriIndex on the exact same stored triangle list.
    let mut all_verts = Vec::with_capacity((floor_tris.len() + wall_tris.len()) * 3);
    let mut all_indices = Vec::with_capacity((floor_tris.len() + wall_tris.len()) * 3);
    for tri in floor_tris.iter().chain(wall_tris.iter()) {
        let base = all_verts.len() as u32;
        for &v in tri {
            all_verts.push(Vec3::new(v[0], v[1], v[2]));
        }
        all_indices.extend_from_slice(&[base, base + 1, base + 2]);
    }

    let mesh_data = MeshData::build(&MeshDef::new(&all_verts, &all_indices)).expect("mesh data");
    let stored_raw: Vec<[[f32; 3]; 3]> = mesh_data
        .triangles
        .iter()
        .map(|t| {
            let v0 = mesh_data.vertices[t.index1 as usize];
            let v1 = mesh_data.vertices[t.index2 as usize];
            let v2 = mesh_data.vertices[t.index3 as usize];
            [[v0.x, v0.y, v0.z], [v1.x, v1.y, v1.z], [v2.x, v2.y, v2.z]]
        })
        .collect();
    let mesh = Mesh::from_data(Arc::new(mesh_data));
    let standalone_bvh = BvhTriIndex::from_triangles(&stored_raw);

    // Derived BVH is rebuilt on DetState restore and produces identical StateHash.
    let mesh_bytes = state::snapshot(&mesh, 0).expect("snapshot mesh");
    let (_, mesh_restored): (u64, Mesh) = state::restore(&mesh_bytes).expect("restore mesh");
    assert_eq!(mesh_restored.state_hash(), mesh.state_hash());

    let mut mesh_ids = Vec::new();
    let mut bvh_ids = Vec::new();
    let mut brute_ids = Vec::new();
    for _ in 0..512 {
        let min_x = r.f32() * 44.0 - 22.0;
        let min_y = r.f32() * 8.0 - 2.0;
        let min_z = r.f32() * 44.0 - 22.0;
        let max_x = min_x + 0.5 + r.f32() * 6.0;
        let max_y = min_y + 0.5 + r.f32() * 5.0;
        let max_z = min_z + 0.5 + r.f32() * 6.0;

        mesh.query_box([min_x, min_y, min_z], [max_x, max_y, max_z], &mut mesh_ids);
        standalone_bvh.query_box([min_x, min_y, min_z], [max_x, max_y, max_z], &mut bvh_ids);
        brute_ids.clear();
        for (idx, t) in stored_raw.iter().enumerate() {
            let tmin_x = det_min(det_min(t[0][0], t[1][0]), t[2][0]);
            let tmin_y = det_min(det_min(t[0][1], t[1][1]), t[2][1]);
            let tmin_z = det_min(det_min(t[0][2], t[1][2]), t[2][2]);
            let tmax_x = det_max(det_max(t[0][0], t[1][0]), t[2][0]);
            let tmax_y = det_max(det_max(t[0][1], t[1][1]), t[2][1]);
            let tmax_z = det_max(det_max(t[0][2], t[1][2]), t[2][2]);
            if tmax_x >= min_x
                && tmin_x <= max_x
                && tmax_y >= min_y
                && tmin_y <= max_y
                && tmax_z >= min_z
                && tmin_z <= max_z
            {
                brute_ids.push(idx as u32);
            }
        }
        mesh_ids.sort_unstable();
        bvh_ids.sort_unstable();
        assert_eq!(mesh_ids, brute_ids, "Mesh TriIndex set must match brute force");
        assert_eq!(bvh_ids, brute_ids, "BvhTriIndex set must match brute force");
    }

    // 2. StaticTriSet CSR grid vs BvhTriIndex over the SAME StaticTriSet triangle list.
    let set = StaticTriSet::build(&floor_tris, &wall_tris, &[], LayeredGroundParams::default())
        .expect("static tri set");
    let set_bvh = set.build_bvh_index();
    let bvh_source = set.as_triangle_source_with(&set_bvh);

    let mut csr_ids = Vec::new();
    let mut set_bvh_ids = Vec::new();
    for _ in 0..512 {
        let min_x = r.f32() * 44.0 - 22.0;
        let min_y = r.f32() * 8.0 - 2.0;
        let min_z = r.f32() * 44.0 - 22.0;
        let max_x = min_x + 0.5 + r.f32() * 6.0;
        let max_y = min_y + 0.5 + r.f32() * 5.0;
        let max_z = min_z + 0.5 + r.f32() * 6.0;

        csr_ids.clear();
        set_bvh_ids.clear();
        let query_box = Aabb {
            lower: Vec3::new(min_x, min_y, min_z),
            upper: Vec3::new(max_x, max_y, max_z),
        };
        set.visit_overlaps(query_box, &mut |tri| {
            assert_eq!(set.triangle_by_id(tri.id), Some(tri));
            csr_ids.push(tri.id);
            true
        });
        bvh_source.visit_overlaps(query_box, &mut |tri| {
            assert_eq!(bvh_source.triangle_by_id(tri.id), Some(tri));
            set_bvh_ids.push(tri.id);
            true
        });
        csr_ids.sort_unstable();
        set_bvh_ids.sort_unstable();
        assert_eq!(
            csr_ids, set_bvh_ids,
            "StaticTriSet TriangleSource via CSR grid and BvhTriIndex must agree"
        );
    }
}

#[test]
fn widened_height_grid_and_layered_terrain_holes_patches_and_layers() {
    // 1. Both grid conventions on the ONE HeightGrid type.
    let f_n_minus_1 = GridFrame::from_extent([0.0, 0.0], 8.0, 5, GridConvention::SpanNMinus1);
    let f_n = GridFrame::from_extent([0.0, 0.0], 8.0, 4, GridConvention::SpanN);
    assert_eq!(f_n_minus_1.spacing, 2.0);
    assert_eq!(f_n.spacing, 2.0);
    assert_eq!(GridConvention::SpanNMinus1.spacing(8.0, 5), 2.0);
    assert_eq!(GridConvention::SpanN.spacing(8.0, 4), 2.0);

    // 2. Edge rules + patches + cell holes/shafts on HeightGrid.
    let cols = 5usize;
    let rows = 5usize;
    let mut samples = vec![2.0f32; cols * rows];
    samples[2 * cols + 2] = 4.0;
    let mut mask = vec![CELL_SOLID; (cols - 1) * (rows - 1)];
    mask[0] = CELL_HOLE; // cell (0, 0) is a hole
    mask[1] = CELL_SHAFT; // cell (1, 0) is a vertical shaft

    let patch = HeightPatch {
        origin: [4.0, 4.0],
        spacing: 2.0,
        cols: 2,
        rows: 2,
        samples: vec![0.5; 4],
        unset_sentinel: -10_000.0,
        edge_radius_sq: 0.0,
        is_shaft: false,
    };
    let grid = HeightGrid::new(f_n_minus_1, HeightInterp::BilinearDiff, cols, rows, samples)
        .expect("grid")
        .with_edge_rule(EdgeRule::NoneOutside)
        .with_hole_mask(mask)
        .expect("mask")
        .with_patches(vec![patch], PatchRule::MinWithGrid);

    assert!(grid.is_hole_at(1.0, 1.0));
    assert!(grid.is_shaft_at(3.0, 1.0));
    assert_eq!(grid.sample_checked(1.0, 1.0), None);
    assert_eq!(grid.sample_checked(-1.0, 1.0), None);
    assert_eq!(grid.sample_checked(5.0, 5.0), Some(0.5));

    // DetState + StateHash round-trip on widened HeightGrid.
    let g_bytes = state::snapshot(&grid, 0).expect("snapshot grid");
    let (_, g_restored): (u64, HeightGrid) = state::restore(&g_bytes).expect("restore grid");
    assert_eq!(g_restored.state_hash(), grid.state_hash());
    assert_eq!(g_restored.sample_checked(5.0, 5.0), Some(0.5));
    assert_eq!(g_restored.sample_checked(1.0, 1.0), None);

    // 3. LayeredTerrain: base grid with cell hole + upper bridge deck + roof ceiling.
    let bridge_deck = [
        [[0.0, 5.0, 0.0], [0.0, 5.0, 4.0], [4.0, 5.0, 4.0]],
        [[0.0, 5.0, 0.0], [4.0, 5.0, 4.0], [4.0, 5.0, 0.0]],
    ];
    let roof = [[[0.0, 9.0, 0.0], [4.0, 9.0, 0.0], [4.0, 9.0, 4.0]]];
    let layers =
        StaticTriSet::build(&bridge_deck, &roof, &[], LayeredGroundParams::default()).expect("layers");
    let layered = LayeredTerrain::new(grid, layers).with_rule(LayeredTerrainRule::default());

    // Inside cell (0, 0) where base grid has a hole, only the bridge deck at y=5 exists.
    assert!(layered.in_hole(1.2, 0.8));
    let hole_floors = layered.floors_at(1.2, 0.8);
    assert_eq!(hole_floors.len(), 1);
    assert_eq!(hole_floors[0].height, 5.0);
    assert_eq!(layered.standing_floor(1.2, 0.8, 6.0).map(|h| h.height), Some(5.0));
    // Standing at y=6 sees the roof overhead at y=9.
    assert_eq!(layered.overhead(1.2, 0.8, 6.0), Some(9.0));

    // At (3.2, 2.8) (cell (1, 1), solid base + bridge deck at y=5), two floors exist (descending).
    let floors = layered.floors_at(3.2, 2.8);
    assert_eq!(floors.len(), 2);
    assert!((floors[0].height - 5.0).abs() < 1e-5 && floors[1].height < 4.5);
    assert!(
        layered
            .standing_floor(3.2, 2.8, 3.0)
            .expect("lower standing floor")
            .height
            < 4.5
    );
    assert!(
        (layered
            .standing_floor(3.2, 2.8, 6.0)
            .expect("upper standing floor")
            .height
            - 5.0)
            .abs()
            < 1e-5
    );
    assert!((TerrainHeight::height(&layered, 3.2, 2.8).expect("top height") - 5.0).abs() < 1e-5);

    // Unified TriangleSource id space over LayeredTerrain: every emitted triangle round-trips by id.
    let mut emitted_ids = Vec::new();
    layered.visit_overlaps(
        Aabb {
            lower: Vec3::new(-1.0, -1.0, -1.0),
            upper: Vec3::new(9.0, 10.0, 9.0),
        },
        &mut |tri| {
            assert_eq!(layered.triangle_by_id(tri.id), Some(tri));
            emitted_ids.push(tri.id);
            true
        },
    );
    assert!(
        emitted_ids.windows(2).all(|w| w[0] < w[1]),
        "LayeredTerrain TriangleSource ids must be strictly ascending"
    );
    assert!(emitted_ids.iter().any(|&id| id >= layered.grid_triangle_count()));

    // DetState + StateHash round-trip on LayeredTerrain (rebuilds derived CSR index on restore).
    let lt_bytes = state::snapshot(&layered, 0).expect("snapshot layered terrain");
    let (_, lt_restored): (u64, LayeredTerrain) = state::restore(&lt_bytes).expect("restore layered terrain");
    assert_eq!(lt_restored.state_hash(), layered.state_hash());
    assert_eq!(lt_restored.floors_at(3.0, 3.0), layered.floors_at(3.0, 3.0));
}

/// Custom integer-mm cone-dig + outer ring-raise hook exercising [`HeightDeltaHook`].
struct ConeDigAndBermHook {
    center_col: i32,
    center_row: i32,
    dig_radius_cells: i32,
    dig_depth_mm: i32,
    berm_height_mm: i32,
}

impl HeightDeltaHook for ConeDigAndBermHook {
    fn apply(&self, _grid: &HeightGrid, writer: &mut HeightDeltaWriter<'_>) {
        let cols = writer.cols() as i32;
        let rows = writer.rows() as i32;
        let outer = self.dig_radius_cells + 1;
        for r in (self.center_row - outer).max(0)..=(self.center_row + outer).min(rows - 1) {
            for c in (self.center_col - outer).max(0)..=(self.center_col + outer).min(cols - 1) {
                let d2 = (c - self.center_col) * (c - self.center_col)
                    + (r - self.center_row) * (r - self.center_row);
                let r2 = self.dig_radius_cells * self.dig_radius_cells;
                if d2 < r2 {
                    let delta = -(self.dig_depth_mm * (r2 - d2) / r2);
                    writer.add_delta_mm(c as u32, r as u32, delta);
                } else if d2 <= outer * outer {
                    writer.add_delta_mm(c as u32, r as u32, self.berm_height_mm);
                }
            }
        }
    }
}

fn run_crater_scenario(mode: Mode) -> (u64, Vec<DirtyCell>, f32, f32) {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        ..WorldDef::default()
    });
    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::height_field(flat_height_field(
                33,
                33,
                [-16.0, -16.0],
                1.0,
            ))),
        ))
        .expect("ground");

    let box_shape = Shape::cuboid(0.5, 0.5, 0.5);
    let box_crater = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.52, 0.0),
            ShapeDef::new(box_shape.clone()),
        ))
        .expect("box above crater");
    let box_distant = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(10.0, 0.52, 10.0),
            ShapeDef::new(box_shape),
        ))
        .expect("distant box");

    // Step until both dynamic boxes sleep on the flat height field.
    for _ in 0..180 {
        world.step(DT);
        if !world.is_awake(box_crater) && !world.is_awake(box_distant) {
            break;
        }
    }
    assert!(!world.is_awake(box_crater), "box_crater should sleep before edit");
    assert!(
        !world.is_awake(box_distant),
        "box_distant should sleep before edit"
    );

    // Queue a 2.5 m deep crater directly under box_crater.
    assert!(world.queue_displacement_edit(
        ground,
        HeightDeltaEdit::Crater {
            center_mm: [0, 0],
            radius_mm: 3_000,
            depth_mm: 2_500,
        },
    ));

    // Snapshot WITH queued edit pending; restoring must reproduce the run bit-for-bit.
    let snap_queued = state::snapshot(&world, world.step_count()).expect("snapshot queued world");
    let (_, mut world_clone): (u64, World) = state::restore(&snap_queued).expect("restore queued world");
    assert_eq!(world_clone.state_hash(), world.state_hash());

    // Tick 1 after queuing: Stage 0 applies crater, wakes box_crater, leaves box_distant asleep.
    world.step(DT);
    world_clone.step(DT);
    assert_eq!(world_clone.state_hash(), world.state_hash());

    let dirty: Vec<DirtyCell> = world.last_dirty_cells().iter().map(|&(_, c)| c).collect();
    assert!(!dirty.is_empty(), "crater must report dirty cells");
    assert!(
        dirty.windows(2).all(|w| w[0] < w[1]),
        "dirty cells must be strictly ascending"
    );
    assert!(
        world.is_awake(box_crater),
        "box above crater must wake on the exact tick Stage 0 applies the crater"
    );
    assert!(
        !world.is_awake(box_distant),
        "distant box outside dirty cells must stay asleep"
    );
    let center_h = world
        .height_field(ground)
        .expect("height field")
        .height_at(0.0, 0.0)
        .expect("center height");
    assert!(
        (center_h - (-2.5)).abs() < 1e-4,
        "height_at crater center should be -2.5 m immediately, got {center_h}"
    );

    // Continue stepping and verify mid-run snapshot restore reproduces every bit.
    for _ in 0..30 {
        world.step(DT);
        world_clone.step(DT);
    }
    let snap_mid = state::snapshot(&world, world.step_count()).expect("snapshot mid-run world");
    let (_, mut world_mid): (u64, World) = state::restore(&snap_mid).expect("restore mid-run world");
    assert_eq!(world_mid.state_hash(), world.state_hash());

    for _ in 0..90 {
        world.step(DT);
        world_clone.step(DT);
        world_mid.step(DT);
    }
    assert_eq!(world_clone.state_hash(), world.state_hash());
    assert_eq!(world_mid.state_hash(), world.state_hash());
    assert!(world.validate().is_ok());

    let y_crater = world.position(box_crater).y;
    let y_distant = world.position(box_distant).y;
    assert!(
        y_crater < -1.0,
        "box_crater should fall into the crater, got y={y_crater}"
    );
    assert!(
        y_distant > 0.45 && y_distant < 0.55,
        "box_distant should remain on flat ground, got y={y_distant}"
    );

    (world.state_hash(), dirty, y_crater, y_distant)
}

fn run_quake_and_hook_scenario(mode: Mode) -> u64 {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        ..WorldDef::default()
    });
    let hf = flat_height_field(25, 25, [-12.0, -12.0], 1.0).with_displacement_tick_hz(60);
    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::height_field(hf)),
        ))
        .expect("ground");
    let sphere_near = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.52, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("near sphere");
    let sphere_far = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(9.0, 0.52, 9.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        ))
        .expect("far sphere");

    for _ in 0..180 {
        world.step(DT);
        if !world.is_awake(sphere_near) && !world.is_awake(sphere_far) {
            break;
        }
    }
    assert!(!world.is_awake(sphere_near));
    assert!(!world.is_awake(sphere_far));

    // Attach an expanding quake ring centered at (0, 0) starting on the next tick.
    let start_tick = world.step_count() + 1;
    let wave = DisplacementWave {
        centre: [0.0, 0.0],
        start_tick,
        dir: None,
        radius: 4.0,
        max_height: 1.2,
        ramp_up: 0.15,
        ramp_down: 0.45,
        start_offset: 0.0,
        half_width: 2.0,
        profile: WaveProfile::RaisedCosine,
        ..DisplacementWave::default()
    };
    assert!(world.queue_displacement_edit(ground, HeightDeltaEdit::Quake(wave)));

    for _ in 0..20 {
        world.step(DT);
    }
    assert!(
        world.is_awake(sphere_near),
        "expanding quake ring must wake near sphere"
    );
    assert!(
        !world.is_awake(sphere_far),
        "distant sphere outside wave reach must stay asleep"
    );

    // Mid-wave snapshot + restore must match uninterrupted execution bit-for-bit.
    let snap = state::snapshot(&world, world.step_count()).expect("snapshot quake world");
    let (_, mut restored): (u64, World) = state::restore(&snap).expect("restore quake world");
    assert_eq!(restored.state_hash(), world.state_hash());

    for _ in 0..25 {
        world.step(DT);
        restored.step(DT);
    }
    assert_eq!(restored.state_hash(), world.state_hash());

    // Apply custom integer-mm cone-dig + berm hook around (9, 9) -> wakes sphere_far.
    let hook = ConeDigAndBermHook {
        center_col: 21, // -12 + 21 = +9
        center_row: 21, // -12 + 21 = +9
        dig_radius_cells: 2,
        dig_depth_mm: 1_500,
        berm_height_mm: 400,
    };
    let dirty_a = world.apply_displacement_hook(ground, &hook);
    let dirty_b = restored.apply_displacement_hook(ground, &hook);
    assert_eq!(dirty_a, dirty_b);
    assert!(!dirty_a.is_empty());
    assert!(
        world.is_awake(sphere_far),
        "custom cone-dig hook at (9, 9) must wake sphere_far"
    );

    for _ in 0..45 {
        world.step(DT);
        restored.step(DT);
    }
    assert_eq!(restored.state_hash(), world.state_hash());
    assert!(world.validate().is_ok());
    world.state_hash()
}

fn golden_words(mode: Mode) -> [u64; 4] {
    let _fp = mode.enter_step();

    // Slot 0: ConvexPart -> Hull & CollisionModel -> Shape + HeightGrid/LayeredTerrain hash.
    let mut m0 = Mix::new_raw(GOLDEN_TAG);
    let params = HullParams::default();
    let p0 = ConvexPart::from_points(
        "body",
        &make_box_points([-0.8, 0.0, -0.4], [0.8, 0.6, 0.4]),
        &params,
    )
    .expect("p0");
    let p1 = ConvexPart::from_points(
        "cap",
        &make_box_points([-0.3, 0.6, -0.3], [0.3, 1.0, 0.3]),
        &params,
    )
    .expect("p1");
    let model = CollisionModel::from_parts(vec![p0, p1]).expect("model");
    let shape = Shape::from_collision_model(&model).expect("shape");
    shape.hash_into(&mut m0);
    let frame = GridFrame::from_extent([-4.0, -4.0], 8.0, 5, GridConvention::SpanNMinus1);
    let grid = HeightGrid::new(frame, HeightInterp::BilinearDiff, 5, 5, vec![1.0; 25])
        .expect("grid")
        .with_edge_rule(EdgeRule::Wrap)
        .with_hole_mask(vec![CELL_SOLID; 16])
        .expect("mask")
        .with_patches(
            vec![HeightPatch {
                origin: [-2.0, -2.0],
                spacing: 2.0,
                cols: 2,
                rows: 2,
                samples: vec![0.25; 4],
                unset_sentinel: -10_000.0,
                edge_radius_sq: 0.0,
                is_shaft: false,
            }],
            PatchRule::MinWithGrid,
        );
    let deck = [[[-2.0, 4.0, -2.0], [-2.0, 4.0, 2.0], [2.0, 4.0, 2.0]]];
    let layers = StaticTriSet::build(&deck, &[], &[], LayeredGroundParams::default()).expect("layers");
    let layered = LayeredTerrain::new(grid, layers).with_rule(LayeredTerrainRule::default());
    layered.hash_into(&mut m0);
    for z in [-3.5f32, -1.0, 0.5, 2.5] {
        for x in [-3.5f32, -1.0, 0.5, 2.5] {
            if let Some(hit) = layered.standing_floor(x, z, 5.0) {
                m0.f32(hit.height);
            }
        }
    }

    // Slot 1: Unified TriIndex + BvhTriIndex + StaticTriSet TriangleSource queries.
    let mut m1 = Mix::new_raw(GOLDEN_TAG ^ 1);
    let mut r = rng::Rng::new(0xD200_0002_474F_4C44);
    let mut tris = Vec::new();
    for _ in 0..32 {
        let cx = r.f32() * 20.0 - 10.0;
        let cy = r.f32() * 4.0;
        let cz = r.f32() * 20.0 - 10.0;
        tris.push([[cx, cy, cz], [cx, cy, cz + 2.5], [cx + 2.5, cy + 0.3, cz]]);
    }
    let set = StaticTriSet::build(&tris, &[], &[], LayeredGroundParams::default()).expect("set");
    let bvh = set.build_bvh_index();
    let src = set.as_triangle_source_with(&bvh);
    for _ in 0..64 {
        let lx = r.f32() * 20.0 - 10.0;
        let lz = r.f32() * 20.0 - 10.0;
        let aabb = Aabb {
            lower: Vec3::new(lx, -1.0, lz),
            upper: Vec3::new(lx + 4.0, 6.0, lz + 4.0),
        };
        let mut ids = Vec::new();
        src.visit_overlaps(aabb, &mut |tri| {
            ids.push(tri.id);
            true
        });
        ids.sort_unstable();
        m1.u64(ids.len() as u64);
        for id in ids {
            m1.u64(u64::from(id));
        }
    }

    // Slot 2: Crater displacement hook in World.
    let (crater_hash, dirty, _, _) = run_crater_scenario(mode);
    let mut m2 = Mix::new_raw(GOLDEN_TAG ^ 2);
    m2.u64(crater_hash);
    m2.u64(dirty.len() as u64);
    for cell in dirty {
        m2.u64(u64::from(cell.col));
        m2.u64(u64::from(cell.row));
    }

    // Slot 3: Quake wave + custom integer-mm HeightDeltaHook in World.
    let quake_hash = run_quake_and_hook_scenario(mode);

    [m0.finish(), m1.finish(), m2.finish(), quake_hash]
}

#[test]
fn displacement_crater_wakes_and_snapshots() {
    let (h_strict, dirty_s, _, _) = run_crater_scenario(Mode::Strict);
    let (h_fast, dirty_f, _, _) = run_crater_scenario(Mode::Fast);
    assert_eq!(h_strict, h_fast);
    assert_eq!(dirty_s, dirty_f);
}

#[test]
fn displacement_quake_and_custom_hook_determinism() {
    let h_strict = run_quake_and_hook_scenario(Mode::Strict);
    let h_fast = run_quake_and_hook_scenario(Mode::Fast);
    assert_eq!(h_strict, h_fast);
}

#[test]
fn strict_and_fast_world_geom_goldens() {
    let strict = golden_words(Mode::Strict);
    let fast = golden_words(Mode::Fast);
    assert_eq!(
        strict, fast,
        "Mode::Strict and Mode::Fast must produce identical D2 world-geometry goldens"
    );
    println!(
        "PLATFORM LEGS: strict_and_fast_world_geom_goldens 0x{:016x} 0x{:016x} 0x{:016x} 0x{:016x}",
        strict[0], strict[1], strict[2], strict[3]
    );
    // Slot 0 is the single declaration-order static-triangle fold (ADR-15062). Slot 1 is query
    // ids and is unchanged. Slots 2 and 3 are the crater and quake worlds under the
    // `(R * I) * Rᵀ` inertia order (ADR-14732, ADR-15062).
    const EXPECTED: [u64; 4] = [
        0xb3d3_483f_ac8b_8d10,
        0x540d_39a4_f62a_8178,
        0x0390_6e3e_684c_cc0b,
        0x8ad5_24b6_54d8_becd,
    ];
    assert_eq!(strict, EXPECTED, "D2 world-geometry Strict golden moved");
}
