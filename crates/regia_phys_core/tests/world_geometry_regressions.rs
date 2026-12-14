// SPDX-License-Identifier: MPL-2.0
//! World geometry regression and edge-contract checks.
use regia_phys_core::field::{HeightDeltaEdit, HeightDeltaField};
use regia_phys_core::geom::TerrainHeight;
use regia_phys_core::geom::height::{CELL_HOLE, GridFrame, HeightGrid, HeightInterp, PeakBound};
use regia_phys_core::geom::terrain::{HoleMaskMode, LayeredTerrain, LayeredTerrainRule};
use regia_phys_core::geom::tri_source::TriangleSource;
use regia_phys_core::geom::tris::StaticTriSet;
use regia_phys_core::hash::StateHash;
fn grid() -> HeightGrid {
    HeightGrid::new(
        GridFrame {
            mirror_x: false,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        2,
        2,
        vec![0.; 4],
    )
    .expect("valid test fixture")
}
#[test]
fn regression_peak_bound_hash_collision() {
    let a = grid();
    let b = a.clone().with_peak_bound(PeakBound {
        absolute: 10.,
        ..PeakBound::default()
    });
    assert_ne!(a.state_hash(), b.state_hash());
    let p = [0.25, 1., 0.25];
    assert_ne!(a.above_run(p, [0.; 3], 0, 1, 1), b.above_run(p, [0.; 3], 0, 1, 1));
}
#[test]
fn regression_crater_overflow() {
    let g = grid();
    let mut f = HeightDeltaField::new(2, 2);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.apply_edit(
            &g,
            &HeightDeltaEdit::Crater {
                center_mm: [0, 0],
                radius_mm: 10_000_000,
                depth_mm: 1_000_000
            }
        )))
        .is_ok()
    );
}
#[test]
fn regression_polygon_hole_has_collision_triangle() {
    let layers = StaticTriSet::new(&[], &[vec![[-1., -1.], [2., -1.], [2., 2.], [-1., 2.]]])
        .expect("valid test fixture");
    let t = LayeredTerrain::new(grid(), layers);
    assert_eq!(t.height(0.25, 0.25), None);
    assert!(t.triangle_by_id(0).is_none());
    let mut n = 0;
    t.visit_overlaps(
        regia_phys_core::linalg::Aabb {
            lower: regia_phys_core::linalg::Vec3::new(0., -1., 0.),
            upper: regia_phys_core::linalg::Vec3::new(1., 1., 1.),
        },
        &mut |_| {
            n += 1;
            true
        },
    );
    assert_eq!(n, 0);
}
#[test]
fn regression_polygon_only_still_suppresses_cell_holes() {
    let g = grid()
        .with_hole_mask(vec![CELL_HOLE])
        .expect("valid test fixture");
    let t = LayeredTerrain::from_grid(g).with_rule(LayeredTerrainRule {
        hole_mode: HoleMaskMode::PolygonOnly,
        ..LayeredTerrainRule::default()
    });
    assert!(!t.in_hole(0.25, 0.25));
    assert_eq!(t.height(0.25, 0.25), Some(0.));
    assert!(t.triangle_by_id(0).is_some());
    assert!(t.triangle_by_id(1).is_some());
}
#[test]
fn regression_scaled_boundary_miss() {
    use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef};
    use regia_phys_core::geom::tri_index::TriIndex;
    use regia_phys_core::linalg::Vec3;
    let verts = [
        Vec3::new(0.1, 0., 0.),
        Vec3::new(0.1, 1., 0.),
        Vec3::new(0.1, 0., 1.),
    ];
    let data = MeshData::build(&MeshDef::new(&verts, &[0, 1, 2])).expect("valid test fixture");
    let m = Mesh::with_scale(std::sync::Arc::new(data), Vec3::new(0.1, 1., 1.)).expect("valid test fixture");
    assert!(m.is_valid());
    let tri = m.triangle_by_id(0).expect("valid test fixture");
    let mut ids = Vec::new();
    m.query_column(tri.vertices[0].x, 0.25, &mut ids);
    assert_eq!(ids, [0]);
    println!(
        "scaled x bits {:08x}, inverse bits {:08x}, raw bits {:08x}",
        tri.vertices[0].x.to_bits(),
        (tri.vertices[0].x * 10.).to_bits(),
        0.1f32.to_bits()
    );
}
#[test]
fn regression_mesh_hash_skips_mutable_material_and_restore_keeps_nodes() {
    use regia_phys_core::geom::mesh::{MeshData, MeshDef};
    use regia_phys_core::linalg::Vec3;
    let verts = [
        Vec3::new(0., 0., 0.),
        Vec3::new(1., 0., 0.),
        Vec3::new(0., 0., 1.),
    ];
    let a = MeshData::build(&MeshDef::new(&verts, &[0, 1, 2])).expect("valid test fixture");
    let mut b = a.clone();
    b.material_indices[0] = 99;
    b.nodes[0].lower.x = -123.;
    assert_ne!(a.state_hash(), b.state_hash());
    let bytes = regia_phys_core::state::snapshot(&b, 0).expect("valid test fixture");
    let (_, restored): (u64, MeshData) = regia_phys_core::state::restore(&bytes).expect("valid test fixture");
    assert_eq!(restored.nodes[0].lower.x, 0.);
}
#[test]
fn regression_layer_params_hash_collision() {
    use regia_phys_core::geom::tris::LayeredGroundParams;
    let a = StaticTriSet::new_with(&[], &[], LayeredGroundParams::default()).expect("valid test fixture");
    let b = StaticTriSet::new_with(
        &[],
        &[],
        LayeredGroundParams {
            overhead_reach: 999.,
            ..LayeredGroundParams::default()
        },
    )
    .expect("valid test fixture");
    assert_ne!(a.state_hash(), b.state_hash());
}
#[test]
fn sat_closed_edges_and_degenerates() {
    use regia_phys_core::geom::tri_source::aabb_overlaps_triangle;
    use regia_phys_core::linalg::{Aabb, Vec3};
    let tri = [Vec3::ZERO, Vec3::new(1., 0., 0.), Vec3::new(0., 1., 0.)];
    assert!(aabb_overlaps_triangle(
        Aabb {
            lower: Vec3::new(0.5, 0.5, 0.),
            upper: Vec3::new(0.5, 0.5, 0.)
        },
        tri
    ));
    assert!(!aabb_overlaps_triangle(
        Aabb {
            lower: Vec3::new(0.75, 0.75, -0.1),
            upper: Vec3::new(1., 1., 0.1)
        },
        tri
    ));
    let b = Aabb {
        lower: Vec3::new(-0.1, -0.1, -0.1),
        upper: Vec3::new(0.1, 0.1, 0.1),
    };
    assert!(aabb_overlaps_triangle(b, [Vec3::ZERO; 3]));
    assert!(aabb_overlaps_triangle(
        b,
        [
            Vec3::new(-1., 0., 0.),
            Vec3::new(1., 0., 0.),
            Vec3::new(1., 0., 0.)
        ]
    ));
    assert!(!aabb_overlaps_triangle(
        Aabb {
            lower: Vec3::new(1., 0., 0.),
            upper: Vec3::ZERO
        },
        tri
    ));
    assert!(!aabb_overlaps_triangle(
        Aabb {
            lower: Vec3::new(f32::NEG_INFINITY, 0., 0.),
            upper: Vec3::new(f32::INFINITY, 1., 1.)
        },
        tri
    ));
    assert!(!aabb_overlaps_triangle(
        Aabb {
            lower: Vec3::new(f32::NAN, 0., 0.),
            upper: Vec3::new(1., 1., 1.)
        },
        tri
    ));
}
#[test]
fn bvh_original_ids_and_infinite_queries() {
    use regia_phys_core::geom::mesh::BvhTriIndex;
    use regia_phys_core::geom::tri_index::TriIndex;
    let ts = [
        [[f32::NAN; 3]; 3],
        [[0., 0., 0.], [1., 0., 0.], [0., 0., 1.]],
        [[2., 0., 0.]; 3],
    ];
    let b = BvhTriIndex::from_triangles(&ts);
    let mut ids = vec![99];
    b.query_box([f32::NEG_INFINITY; 3], [f32::INFINITY; 3], &mut ids);
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    b.query_column(0.25, 0.25, &mut ids);
    assert_eq!(ids, [1]);
    b.query_box([1.; 3], [0.; 3], &mut ids);
    assert!(ids.is_empty());
}
#[test]
fn canonical_hull_and_error_paths() {
    use regia_phys_core::geom::shape::{CollisionModelShapeError, Shape};
    use regia_phys_core::geom::{
        HullParams,
        model::{CollisionModel, ConvexPart},
    };
    use regia_phys_core::narrow::hull::{Hull, HullBuildError};
    let mut pts = Vec::new();
    for x in [0., 1.] {
        for y in [0., 1.] {
            for z in [0., 1.] {
                pts.push([x, y, z]);
            }
        }
    }
    let a = ConvexPart::from_points("cube", &pts, &HullParams::default()).expect("valid test fixture");
    let mut b = a.clone();
    b.vertices.reverse();
    b.vertices.extend_from_slice(&a.vertices);
    assert_eq!(Hull::from_convex_part(&a), Hull::from_convex_part(&b));
    let mut bad = a.clone();
    bad.vertices = vec![[0.; 3]; 4];
    assert_eq!(Hull::from_convex_part(&bad), Err(HullBuildError::BadTopology));
    bad.vertices = vec![[0., 0., 0.], [1., 0., 0.], [0., 0., 1.], [1., 0., 1.]];
    assert_eq!(Hull::from_convex_part(&bad), Err(HullBuildError::BadTopology));
    bad.vertices[0][0] = f32::NAN;
    assert_eq!(Hull::from_convex_part(&bad), Err(HullBuildError::BadTopology));
    let mut model = CollisionModel::from_parts(vec![a.clone()]).expect("valid test fixture");
    model.parts.clear();
    assert_eq!(
        Shape::from_collision_model(&model),
        Err(CollisionModelShapeError::Empty)
    );
    model.parts = vec![a, bad];
    assert!(matches!(
        Shape::from_collision_model(&model),
        Err(CollisionModelShapeError::Hull { part_index: 1, .. })
    ));
}
#[test]
fn regression_patch_ignored_by_collision_surface() {
    use regia_phys_core::geom::height::{HeightPatch, PatchRule};
    use regia_phys_core::geom::tri_source::HeightField;
    let p = HeightPatch {
        origin: [0., 0.],
        spacing: 1.,
        cols: 2,
        rows: 2,
        samples: vec![-2.; 4],
        unset_sentinel: -1e9,
        edge_radius_sq: 0.25,
        is_shaft: false,
    };
    let g = grid().with_patches(vec![p], PatchRule::MinWithGrid);
    assert_eq!(g.base_height(0.25, 0.25), -2.);
    let h = HeightField::from_grid(g).expect("valid test fixture");
    assert_eq!(h.height_at(0.25, 0.25), Some(-2.));
    assert_eq!(h.bounds().lower.y, -2.);
}

macro_rules! peak_sensitive {
    ($name:ident, $field:ident, $value:expr) => {
        #[test]
        fn $name() {
            let a = grid();
            let b = a.clone().with_peak_bound(PeakBound {
                $field: $value,
                ..PeakBound::default()
            });
            assert_ne!(a.state_hash(), b.state_hash());
        }
    };
}
peak_sensitive!(hash_peak_tiles, tile_cells, 2);
peak_sensitive!(hash_peak_padding, pad_cells, 2);
peak_sensitive!(hash_peak_relative, relative, 0.1);
peak_sensitive!(hash_peak_absolute, absolute, 10.0);

macro_rules! param_sensitive {
    ($name:ident, $field:ident, $value:expr) => {
        #[test]
        fn $name() {
            use regia_phys_core::geom::tris::LayeredGroundParams;
            let a =
                StaticTriSet::new_with(&[], &[], LayeredGroundParams::default()).expect("valid test fixture");
            let b = StaticTriSet::new_with(
                &[],
                &[],
                LayeredGroundParams {
                    $field: $value,
                    ..LayeredGroundParams::default()
                },
            )
            .expect("valid test fixture");
            assert_ne!(a.state_hash(), b.state_hash());
            assert_ne!(
                LayeredTerrain::new(grid(), a).state_hash(),
                LayeredTerrain::new(grid(), b).state_hash()
            );
        }
    };
}
param_sensitive!(hash_walkable, walkable_ny, 0.9);
param_sensitive!(hash_step_up, step_up, 0.75);
param_sensitive!(hash_head_clearance, head_clearance, 2.0);
param_sensitive!(hash_wall_foot, wall_foot, 0.75);
param_sensitive!(hash_wall_radius_min, wall_radius_min, 0.5);
param_sensitive!(hash_wall_radius_max, wall_radius_max, 5.0);
param_sensitive!(hash_overhead_reach, overhead_reach, 100.0);
param_sensitive!(hash_lost_depth, lost_depth, 100.0);
param_sensitive!(hash_ride_base, ride_base, 2.0);
param_sensitive!(hash_ride_kink, ride_kink, 1.0);
param_sensitive!(hash_ride_fall, ride_fall, 300.0);
param_sensitive!(hash_shot_step, shot_step, 3.0);
param_sensitive!(hash_shot_max_steps, shot_max_steps, 128);
param_sensitive!(hash_shot_refine, shot_refine, 5);
param_sensitive!(hash_edge_slack, edge_slack, 0.01);
param_sensitive!(hash_overhead_clearance, overhead_clearance_eps, 0.5);
param_sensitive!(hash_head_slop, head_slop, 0.01);
param_sensitive!(hash_roof_normal, roof_normal_epsilon, 0.01);
param_sensitive!(hash_wall_passes, wall_passes, 4);

#[test]
fn hash_cell() {
    use regia_phys_core::geom::tris::LayeredGroundParams;
    // An 8 m triangle changes CSR cell counts when the cell size goes from 8 m to 4 m.
    let tri = [[0.0, 0.0, 0.0], [8.0, 0.0, 0.0], [0.0, 0.0, 8.0]];
    let a = StaticTriSet::new_with(&[tri], &[], LayeredGroundParams::default()).expect("valid test fixture");
    let b = StaticTriSet::new_with(
        &[tri],
        &[],
        LayeredGroundParams {
            cell: 4.0,
            ..LayeredGroundParams::default()
        },
    )
    .expect("valid test fixture");
    // Cell size only shapes the derived CSR grid, so the persistent hash stays put.
    assert_eq!(a.state_hash(), b.state_hash());
    assert_ne!(a.grid_dims(), b.grid_dims());
    assert_ne!(a.csr_starts(), b.csr_starts());
    assert_eq!(
        LayeredTerrain::new(grid(), a).state_hash(),
        LayeredTerrain::new(grid(), b).state_hash()
    );
}

macro_rules! limit_sensitive {
    ($name:ident, $field:ident) => {
        #[test]
        fn $name() {
            use regia_phys_core::geom::tris::LayeredGroundParams;
            let p = LayeredGroundParams::default();
            let a = StaticTriSet::new_with(&[], &[], p).expect("valid test fixture");
            let mut q = p;
            q.limits.$field += 1;
            let b = StaticTriSet::new_with(&[], &[], q).expect("valid test fixture");
            assert_ne!(a.state_hash(), b.state_hash());
        }
    };
}
limit_sensitive!(hash_limit_triangles, max_triangles);
limit_sensitive!(hash_limit_cells, max_cells);
limit_sensitive!(hash_limit_references, max_references);
limit_sensitive!(hash_limit_axis, max_axis_cells);

#[test]
fn inactive_displacement_clock_is_hashed() {
    use regia_phys_core::geom::tri_source::HeightField;
    let a = HeightField::from_grid(grid())
        .expect("valid test fixture")
        .with_displacement_tick_hz(30);
    let b = HeightField::from_grid(grid())
        .expect("valid test fixture")
        .with_displacement_tick_hz(60);
    assert_ne!(a.state_hash(), b.state_hash());
}

#[test]
fn scaled_closed_boundaries_both_signs() {
    use regia_phys_core::geom::mesh::{Mesh, MeshData, MeshDef};
    use regia_phys_core::geom::tri_index::TriIndex;
    use regia_phys_core::linalg::Vec3;
    let vertices = [
        Vec3::new(0.1, 0., 0.),
        Vec3::new(0.1, 1., 0.),
        Vec3::new(0.1, 0., 1.),
    ];
    let data = std::sync::Arc::new(
        MeshData::build(&MeshDef::new(&vertices, &[0, 1, 2])).expect("valid test fixture"),
    );
    for scale in [0.1, -0.1, 0.3, -0.3, 1.7, -1.7] {
        let mesh = Mesh::with_scale(data.clone(), Vec3::new(scale, 1., 1.)).expect("valid test fixture");
        let x = mesh.triangle_by_id(0).expect("valid test fixture").vertices[0].x;
        let mut ids = Vec::new();
        mesh.query_column(x, 0.25, &mut ids);
        assert_eq!(ids, [0], "scale {scale}");
        assert!(mesh.any_in_box([x, 0.25, 0.25], [x, 0.25, 0.25], &mut |id| id == 0));
        let mut triangles = Vec::new();
        mesh.visit_overlaps(
            regia_phys_core::linalg::Aabb {
                lower: Vec3::new(x, 0.25, 0.25),
                upper: Vec3::new(x, 0.25, 0.25),
            },
            &mut |tri| {
                triangles.push(tri.id);
                true
            },
        );
        assert_eq!(triangles, [0], "scaled collision source {scale}");
        mesh.query_column(x.next_up(), 0.25, &mut ids);
        assert!(
            ids.is_empty(),
            "inverse widening must not change the exact candidate set"
        );
        assert!(
            !mesh.any_in_box([x.next_up(), 0.25, 0.25], [x.next_up(), 0.25, 0.25], &mut |_| {
                true
            })
        );
    }
}

#[test]
fn mesh_hash_ignores_bvh_and_restore_preserves_ids() {
    use regia_phys_core::geom::mesh::{MeshData, MeshDef};
    use regia_phys_core::linalg::Vec3;
    use regia_phys_core::state::{restore, snapshot};
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for x in [10., -5., 8., 20., 0., 1., 15., -20., 100.] {
        let i = vertices.len() as u32;
        vertices.extend([
            Vec3::new(x, 0., 0.),
            Vec3::new(x + 0.5, 0., 0.),
            Vec3::new(x, 0., 1.),
        ]);
        indices.extend([i, i + 1, i + 2]);
    }
    let a = MeshData::build(&MeshDef::new(&vertices, &indices)).expect("valid test fixture");
    let mut b = a.clone();
    b.nodes.clear();
    assert_eq!(a.state_hash(), b.state_hash());
    assert_eq!(
        snapshot(&a, 0).expect("valid test fixture"),
        snapshot(&b, 0).expect("valid test fixture")
    );
    let (_, c): (_, MeshData) =
        restore(&snapshot(&b, 0).expect("valid test fixture")).expect("valid test fixture");
    assert!(!c.nodes.is_empty());
    assert_eq!(c.triangles, a.triangles);
    assert_eq!(c.state_hash(), a.state_hash());
    assert_eq!(
        snapshot(&c, 0).expect("valid test fixture"),
        snapshot(&a, 0).expect("valid test fixture")
    );
    use regia_phys_core::geom::tri_index::TriIndex;
    for tri in &a.triangles {
        let x = a.vertices[tri.index1 as usize].x + 0.25;
        let mut expected = Vec::new();
        let mut got = Vec::new();
        a.query_column(x, 0.25, &mut expected);
        c.query_column(x, 0.25, &mut got);
        assert!(!expected.is_empty());
        assert_eq!(got, expected);
    }
}

#[test]
fn mesh_snapshot_rejects_invalid_indices_and_adjacency() {
    use regia_phys_core::geom::mesh::MeshData;
    use regia_phys_core::state::{restore, snapshot};
    let mesh = MeshData::create_box(
        regia_phys_core::linalg::Vec3::ZERO,
        regia_phys_core::linalg::Vec3::new(1.0, 1.0, 1.0),
        true,
    )
    .expect("valid test fixture");
    for kind in 0..6 {
        let mut invalid = mesh.clone();
        match kind {
            0 => invalid.triangles[0].index1 = u32::MAX,
            1 => {
                invalid.material_indices.pop();
            }
            2 => invalid.vertex_ring_starts[0] = u32::MAX,
            3 => {
                invalid.edge_angles.pop();
            }
            4 => invalid.vertex_ring_cliff_counts[0] = u16::MAX,
            _ => invalid.vertices[0].x = f32::NAN,
        }
        let result = snapshot(&invalid, 0).and_then(|bytes| restore::<MeshData>(&bytes));
        assert!(result.is_err(), "invalid case {kind}");
    }
}

#[test]
fn parabolic_maxima_and_large_coordinates() {
    use regia_phys_core::field::HeightDeltaLimits;
    for (radius, magnitude) in [(10_000_000, 1_000_000), (i32::MAX, i32::MAX)] {
        let mut f = HeightDeltaField::new(2, 2);
        f.apply_edit(
            &grid(),
            &HeightDeltaEdit::Crater {
                center_mm: [0, 0],
                radius_mm: radius,
                depth_mm: magnitude,
            },
        );
        assert_eq!(f.delta_mm(0, 0), HeightDeltaLimits::REGIA.min_mm);
    }
    let wide_grid = HeightGrid::new(
        GridFrame {
            spacing: 1_073_741_824.,
            mirror_x: false,
            ..GridFrame::default()
        },
        HeightInterp::Bilinear,
        2,
        2,
        vec![0.; 4],
    )
    .expect("valid test fixture");
    let mut wide = HeightDeltaField::new(2, 2).with_limits(HeightDeltaLimits {
        unit_m: 1.,
        min_mm: i32::MIN,
        max_mm: i32::MAX,
    });
    wide.apply_edit(
        &wide_grid,
        &HeightDeltaEdit::Raise {
            center_mm: [0, 0],
            radius_mm: i32::MAX,
            height_mm: i32::MAX,
        },
    );
    assert_eq!(wide.delta_mm(0, 0), i32::MAX);
    assert_eq!(wide.delta_mm(1, 0), 1_610_612_734);
    assert_eq!(wide.delta_mm(1, 1), 1_073_741_822);
    for origin in [f32::MAX, -f32::MAX] {
        let g = HeightGrid::new(
            GridFrame {
                origin: [origin, origin],
                mirror_x: false,
                ..GridFrame::default()
            },
            HeightInterp::Bilinear,
            2,
            2,
            vec![0.; 4],
        )
        .expect("valid test fixture");
        let mut f = HeightDeltaField::new(2, 2);
        f.apply_edit(
            &g,
            &HeightDeltaEdit::Raise {
                center_mm: [i32::MIN, i32::MAX],
                radius_mm: i32::MAX,
                height_mm: i32::MAX,
            },
        );
        assert!(f.is_empty());
    }
}

#[test]
fn polygon_cuts_crossing_a_cell_suppress_height_and_triangles() {
    let layers = StaticTriSet::new(&[], &[vec![[-1., 0.1], [2., 0.1], [2., 0.2], [-1., 0.2]]])
        .expect("valid test fixture");
    let terrain = LayeredTerrain::new(grid(), layers);
    assert!(terrain.in_hole(0.9, 0.9));
    assert_eq!(terrain.height(0.9, 0.9), None);
    assert!(terrain.triangle_by_id(0).is_none());
    assert!(terrain.triangle_by_id(1).is_none());
}

#[test]
fn changed_snapshot_layouts_reject_v1() {
    use regia_phys_core::geom::tri_source::HeightField;
    use regia_phys_core::state::{DetState, DetWriter, SnapshotKind, frame, restore};
    fn check<T: DetState>(value: &T, version: u32) {
        assert_eq!(T::STATE_VERSION, version);
        let mut body = DetWriter::new();
        value.save(&mut body);
        let bytes = frame(SnapshotKind::State, T::STATE_TAG, 1, 7, body).expect("valid test fixture");
        assert_eq!(
            restore::<T>(&bytes)
                .err()
                .expect("older snapshot version is rejected")
                .code(),
            "bad_version"
        );
    }
    check(&HeightField::from_grid(grid()).expect("valid test fixture"), 2);
    // World moved to the sectioned version 3 layout (ADR-14304) and then to version 4.
    check(&regia_phys_core::world::World::new(Default::default()), 4);
}

#[test]
fn hull_hash_follows_declaration_order() {
    use regia_phys_core::geom::shape::Shape;
    use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
    let shape = Shape::cuboid(1., 2., 3.);
    let Shape::Hull(h) = &shape else {
        panic!("cuboid is a hull")
    };
    let mut m = Mix::new(STATE_HASH_TAG);
    // Shape's variant discriminator precedes the hull's declared fields.
    m.u64(2);
    h.aabb.hash_into(&mut m);
    m.f32(h.inner_radius);
    h.center.hash_into(&mut m);
    m.u64(h.vertices.len() as u64);
    for v in &h.vertices {
        m.u64(u64::from(v.edge));
    }
    h.points.hash_into(&mut m);
    m.u64(h.edges.len() as u64);
    for e in &h.edges {
        for v in [e.next, e.twin, e.origin, e.face] {
            m.u64(u64::from(v));
        }
    }
    m.u64(h.planes.len() as u64);
    for p in &h.planes {
        p.normal.hash_into(&mut m);
        m.f32(p.offset);
    }
    m.u64(h.faces.len() as u64);
    for f in &h.faces {
        m.u64(u64::from(f.edge));
    }
    h.edge_cosines.hash_into(&mut m);
    m.f32(h.volume);
    h.central_inertia.hash_into(&mut m);
    assert_eq!(shape.state_hash(), m.finish());
}

#[test]
fn d2_coverage_names_library_features_and_acceptance() {
    let coverage = include_str!("../../../book/COVERAGE.md");
    for name in [
        "ADR-14309",
        "HeightDeltaField",
        "LayeredTerrain",
        "phys_world_geom_golden",
    ] {
        assert!(coverage.contains(name), "missing coverage: {name}");
    }
}

#[test]
fn mesh_simd_source_and_neutral_compat_headers_are_recorded() {
    let sources = include_str!("../../../docs/ported-sources.toml");
    assert!(sources.contains("\"src/simd.c\""));
    for source in [
        include_str!("../../regia_world_geom/src/compat/mesh.rs"),
        include_str!("../../regia_world_geom/src/compat/sampler.rs"),
        include_str!("../../regia_world_geom/src/compat/terrain_patch.rs"),
    ] {
        assert!(
            !source
                .lines()
                .nth(1)
                .expect("source header")
                .contains("Portions copied")
        );
        assert!(!source.contains("/nonexistent-"));
    }
}

fn field_with_delta(delta: &HeightDeltaField) -> regia_phys_core::geom::tri_source::HeightField {
    use regia_phys_core::geom::tri_source::HeightField;
    use regia_phys_core::state::{DetReader, DetState, DetWriter};
    let mut w = DetWriter::new();
    HeightField::from_grid(grid())
        .expect("valid test fixture")
        .save(&mut w);
    let mut bytes = w.into_bytes().expect("fixture bytes");
    let mut original = DetWriter::new();
    HeightDeltaField::new(2, 2).save(&mut original);
    bytes.truncate(bytes.len() - original.into_bytes().expect("original displacement bytes").len());
    let mut replacement = DetWriter::new();
    delta.save(&mut replacement);
    bytes.extend(replacement.into_bytes().expect("replacement displacement bytes"));
    HeightField::load(&mut DetReader::new(&bytes, Default::default()).expect("valid test fixture"))
        .expect("valid test fixture")
}

macro_rules! inactive_limit_sensitive {
    ($name:ident, $field:ident, $value:expr) => {
        #[test]
        fn $name() {
            use regia_phys_core::field::HeightDeltaLimits;
            let a = field_with_delta(&HeightDeltaField::new(2, 2));
            let delta = HeightDeltaField::new(2, 2).with_limits(HeightDeltaLimits {
                $field: $value,
                ..HeightDeltaLimits::REGIA
            });
            let b = field_with_delta(&delta);
            assert!(b.displacement().is_empty());
            assert_ne!(a.state_hash(), b.state_hash());
        }
    };
}
inactive_limit_sensitive!(inactive_unit_is_hashed, unit_m, 0.01);
inactive_limit_sensitive!(inactive_min_is_hashed, min_mm, -10);
inactive_limit_sensitive!(inactive_max_is_hashed, max_mm, 10);

#[test]
fn inactive_tick_is_hashed() {
    use regia_phys_core::geom::tri_source::HeightField;
    let a = HeightField::from_grid(grid()).expect("valid test fixture");
    let mut delta = HeightDeltaField::new(2, 2);
    delta.advance_tick(&grid(), 99);
    let b = field_with_delta(&delta);
    assert_eq!(b.displacement().tick(), 99);
    assert!(b.displacement().is_empty());
    assert_ne!(a.state_hash(), b.state_hash());
}

#[test]
fn grid_hash_orders_patches_before_rule_and_bound() {
    use regia_phys_core::geom::height::{HeightPatch, PatchRule};
    use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
    let patch = HeightPatch {
        origin: [0., 0.],
        spacing: 1.,
        cols: 2,
        rows: 2,
        samples: vec![2.; 4],
        unset_sentinel: -1e9,
        edge_radius_sq: 0.25,
        is_shaft: false,
    };
    let g = grid().with_patches(vec![patch.clone()], PatchRule::MaxWithGrid);
    let f = g.frame();
    let mut m = Mix::new(STATE_HASH_TAG);
    f.origin.hash_into(&mut m);
    m.f32(f.spacing);
    m.u64(u64::from(f.mirror_x));
    m.f32(f.height_scale);
    m.u64(0);
    m.u64(0);
    m.u64(0);
    m.u64(2);
    m.u64(2);
    vec![0.0f32; 4].hash_into(&mut m);
    Vec::<u8>::new().hash_into(&mut m);
    vec![patch].hash_into(&mut m);
    m.u64(1);
    let p = g.peak_bound();
    m.u64(p.tile_cells as u64);
    m.u64(p.pad_cells as u64);
    m.f32(p.relative);
    m.f32(p.absolute);
    assert_eq!(g.state_hash(), m.finish());
}
