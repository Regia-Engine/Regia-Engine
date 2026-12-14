// SPDX-License-Identifier: MPL-2.0

//! [`ColumnFloor`] queries run every frame for every body, so once warm they allocate nothing:
//! through the mesh's own index, a [`CellTriIndex`] and a BVH passed to
//! [`ColumnFloor::with_index`].

use regia_phys_core::geom::mesh::BvhTriIndex;
use regia_phys_core::query::floor::FloorQuery;
use regia_world_geom::allocation_counter as alloc_counter;
use regia_world_geom::column_floor::{CellTriIndex, ColumnFloor, ColumnFloorParams};
use regia_world_geom::compat::mesh::{TunnelTriangle, synthetic_four_decks, synthetic_gallery};

#[global_allocator]
static GLOBAL: alloc_counter::CountingAlloc = alloc_counter::CountingAlloc::new();

fn bvh_over(triangles: &[TunnelTriangle]) -> BvhTriIndex {
    let raw: Vec<[[f32; 3]; 3]> = triangles.iter().map(|t| [t.a, t.b, t.c]).collect();
    BvhTriIndex::from_triangles(&raw)
}

/// A grid of query points over the fixture meshes, at heights under, inside and over them.
fn points() -> Vec<([f32; 2], f32)> {
    let mut out = Vec::new();
    for i in 0..24 {
        for k in 0..24 {
            let xz = [-30.0 + 2.5 * i as f32, -30.0 + 2.5 * k as f32];
            for y in [-8.0, -4.5, 0.5, 6.0, 20.0] {
                out.push((xz, y));
            }
        }
    }
    out
}

/// Every [`FloorQuery`] method at every point, so a warm-up pass and a measured pass walk the
/// same paths.
fn query_all(floor: &ColumnFloor<'_>, points: &[([f32; 2], f32)]) {
    for &(xz, y) in points {
        std::hint::black_box(floor.floor_under(xz, y));
        std::hint::black_box(floor.nearest_floor(xz, y));
        std::hint::black_box(floor.rest_floor(xz, y, 2.0));
        std::hint::black_box(floor.raw_ground(xz));
        std::hint::black_box(floor.ceiling_over(xz, y));
        std::hint::black_box(floor.layer_of_point([xz[0], y, xz[1]]));
    }
}

#[test]
fn column_floor_queries_allocate_nothing_once_warm() {
    let _exclusive = alloc_counter::exclusive();
    let meshes = [
        synthetic_gallery(10.0, 10.0, -5.0, 1.0, true),
        synthetic_four_decks(),
    ];
    let points = points();
    for (m, mesh) in meshes.iter().enumerate() {
        let params = ColumnFloorParams::default();
        let bvh_tris = bvh_over(&mesh.triangles);
        let bvh_support = bvh_over(mesh.support_floors());
        let cell_tris = CellTriIndex::build(&mesh.triangles, params.cell_m, params.wall_pad_m);
        let cell_support = CellTriIndex::build(mesh.support_floors(), params.cell_m, params.wall_pad_m);
        let floors = [
            ("own", ColumnFloor::new(None, Some(mesh))),
            (
                "bvh",
                ColumnFloor::new(None, Some(mesh)).with_index(&bvh_tris, &bvh_support),
            ),
            (
                "cell",
                ColumnFloor::new(None, Some(mesh)).with_index(&cell_tris, &cell_support),
            ),
        ];
        for (name, floor) in &floors {
            query_all(floor, &points);
            let (_, count) = alloc_counter::measure(|| query_all(floor, &points));
            assert_eq!(count.allocs, 0, "mesh {m} index {name}: {count:?}");
        }
    }
}
