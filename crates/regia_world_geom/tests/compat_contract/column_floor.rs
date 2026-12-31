// SPDX-License-Identifier: MPL-2.0

//! C8: [`ColumnFloor`] under [`ColumnFloorParams::compat_fixture`] answers the compat column
//! ground bit for bit.
//!
//! The oracle is the compat ground as a partner game calls it: [`CompatFloorQuery`] and
//! [`sample_floor_with_tunnels`] for the unified queries, and below, test-only copies of the
//! game's own wrappers over [`column`] (the body floor at its reach, the placed floor, the
//! nearest floor, the covered and below-surface tests and the moving floor with its ground delta).
//! Seeded synthetic scenes (passage tubes and ramps under the terrain, open and lidded decks over
//! it, open trenches, trim strips, lips welded to the ground, mouth holes, patches and a skylight
//! shaft) are queried 100 000 times and every answer is compared by its bits, through the mesh's
//! own index, a [`CellTriIndex`] and a BVH. A failure is a Regia bug: the game's behaviour is the
//! contract (ADR-14832).

use regia_phys_core::geom::mesh::BvhTriIndex;
use regia_phys_core::query::floor::{
    FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample as PhysFloorSample, GroundRule,
};
use regia_world_geom::column_floor::{
    CellTriIndex, ColumnFloor, ColumnFloorParams, SkylightProps, SupportShapes,
};
use regia_world_geom::compat::ground::{
    CompatFloorQuery, HULL_FIT_M, SampleFloorTunnels, sample_floor_with_tunnels,
};
use regia_world_geom::compat::hover_ground::{GroundDelta, sample_move_floor, sample_move_floor_with_rule};
use regia_world_geom::compat::layout::MouthHole;
use regia_world_geom::compat::mesh::{
    TunnelCollisionMesh, TunnelFaceKind, TunnelTriangle, synthetic_building_decks, synthetic_four_decks,
    synthetic_gallery,
};
use regia_world_geom::compat::sampler::{
    FloorSample, FloorSurface, HEIGHT_METERS_PER_COUNT, HeightGrid, TerrainSampler, sample_floor,
};
use regia_world_geom::compat::state::{
    BODY_REACH_M, TUNNELS_DEFAULT, TunnelsState, UNDERGROUND_M, floor_with_skylight_prop,
};
use regia_world_geom::compat::surface::column;
use regia_world_geom::compat::terrain_patch::{NONE_M, TerrainPatch};

const SCENES: u64 = 20;
const QUERIES_PER_SCENE: u32 = 5_000;

// ---------------------------------------------------------------------------------------------
// The oracle: the partner game's wrappers over the compat column, copied for this test.
// ---------------------------------------------------------------------------------------------

fn oracle_support(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
    y: f32,
) -> (FloorSample, Option<f32>) {
    let span = column(terrain, mesh, x, z).span_at(y);
    (span.floor, span.ceiling)
}

fn oracle_body_support(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
    body_y: f32,
) -> (FloorSample, Option<f32>) {
    oracle_support(terrain, mesh, x, z, body_y + BODY_REACH_M)
}

fn oracle_move_floor(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
    body_y: f32,
) -> FloorSample {
    oracle_body_support(terrain, mesh, x, z, body_y).0
}

fn oracle_place_floor(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
) -> FloorSample {
    let outdoor = sample_floor(terrain, x, z, 0.0, FloorSurface::Heightfield);
    let Some(mesh) = mesh else {
        return outdoor;
    };
    column(terrain, Some(mesh), x, z)
        .highest_mesh_span(HULL_FIT_M)
        .map_or(outdoor, |span| span.floor)
}

fn oracle_nearest_floor(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    x: f32,
    z: f32,
    y: f32,
) -> f32 {
    let col = column(terrain, mesh, x, z);
    let spans = col.spans();
    let mut best = spans[0].floor.point[1];
    for span in spans {
        let fy = span.floor.point[1];
        if (fy - y).abs() < (best - y).abs() {
            best = fy;
        }
    }
    best
}

fn oracle_underground(mesh: Option<&TunnelCollisionMesh>, pos: [f32; 3]) -> bool {
    let Some(mesh) = mesh else {
        return false;
    };
    let waist = pos[1] + BODY_REACH_M;
    column(None, Some(mesh), pos[0], pos[2])
        .spans()
        .iter()
        .any(|span| {
            span.floor.surface == FloorSurface::TunnelFloor
                && span.floor.point[1] <= waist
                && span.ceiling.is_some_and(|lid| lid > pos[1])
        })
}

fn oracle_below_ground_at(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    feet: [f32; 3],
) -> bool {
    if mesh.is_none() {
        return false;
    }
    let (floor, ceiling) = oracle_body_support(terrain, mesh, feet[0], feet[2], feet[1]);
    if ceiling.is_some() {
        return true;
    }
    let ground = sample_floor(terrain, feet[0], feet[2], feet[1], FloorSurface::Heightfield).point[1];
    floor.surface == FloorSurface::TunnelFloor && feet[1] < ground - UNDERGROUND_M
}

fn oracle_moving_floor(
    terrain: Option<&TerrainSampler>,
    mesh: Option<&TunnelCollisionMesh>,
    delta: &impl GroundDelta,
    x: f32,
    z: f32,
    body_y: f32,
) -> f32 {
    if mesh.is_some() {
        let floor = oracle_move_floor(terrain, mesh, x, z, body_y);
        if floor.surface == FloorSurface::Heightfield {
            floor.point[1] + delta.height_delta(x, z)
        } else {
            floor.point[1]
        }
    } else {
        sample_floor(terrain, x, z, body_y, FloorSurface::Heightfield).point[1] + delta.height_delta(x, z)
    }
}

// ---------------------------------------------------------------------------------------------
// Seeded scenes.
// ---------------------------------------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    /// Uniform in `[lo, hi)`.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        let unit = (self.next() & 0x00FF_FFFF) as f32 / 16_777_216.0;
        lo + (hi - lo) * unit
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Craters: a dish `depth` deep at the centre of each disc, zero at its rim.
struct Craters(Vec<[f32; 4]>);

impl GroundDelta for Craters {
    fn height_delta(&self, x: f32, z: f32) -> f32 {
        let mut total = 0.0f32;
        for &[cx, cz, r, depth] in &self.0 {
            let d2 = (x - cx) * (x - cx) + (z - cz) * (z - cz);
            if d2 < r * r {
                total -= depth * (1.0 - d2 / (r * r));
            }
        }
        total
    }
}

fn tri(a: [f32; 3], b: [f32; 3], c: [f32; 3], kind: TunnelFaceKind) -> TunnelTriangle {
    TunnelTriangle {
        a,
        b,
        c,
        kind,
        portal: false,
        pilot_only: false,
    }
}

fn quad(out: &mut Vec<TunnelTriangle>, p: [[f32; 3]; 4], kind: TunnelFaceKind) {
    out.push(tri(p[0], p[1], p[2], kind));
    out.push(tri(p[0], p[2], p[3], kind));
}

/// A passage tube along X (or Z when `along_z`), from `u0` to `u1` along its axis, `half_w` wide each
/// side of `v`, its floor rising from `y0` to `y1` and its lid `height` over the floor.
#[allow(clippy::too_many_arguments)]
fn tube(
    out: &mut Vec<TunnelTriangle>,
    along_z: bool,
    u0: f32,
    u1: f32,
    v: f32,
    half_w: f32,
    y0: f32,
    y1: f32,
    height: f32,
) {
    let p = |u: f32, y: f32, w: f32| if along_z { [w, y, u] } else { [u, y, w] };
    let (va, vb) = (v - half_w, v + half_w);
    quad(
        out,
        [p(u0, y0, va), p(u1, y1, va), p(u1, y1, vb), p(u0, y0, vb)],
        TunnelFaceKind::Floor,
    );
    let (c0, c1) = (y0 + height, y1 + height);
    quad(
        out,
        [p(u0, c0, va), p(u1, c1, va), p(u1, c1, vb), p(u0, c0, vb)],
        TunnelFaceKind::Ceiling,
    );
    quad(
        out,
        [p(u0, y0, va), p(u1, y1, va), p(u1, c1, va), p(u0, c0, va)],
        TunnelFaceKind::Wall,
    );
    quad(
        out,
        [p(u0, y0, vb), p(u1, y1, vb), p(u1, c1, vb), p(u0, c0, vb)],
        TunnelFaceKind::Wall,
    );
}

/// A flat floor over `[x0, x1] x [z0, z1]` at `y`, with a lid `lid` over it when given.
fn deck(out: &mut Vec<TunnelTriangle>, x0: f32, x1: f32, z0: f32, z1: f32, y: f32, lid: Option<f32>) {
    quad(
        out,
        [[x0, y, z0], [x1, y, z0], [x1, y, z1], [x0, y, z1]],
        TunnelFaceKind::Floor,
    );
    if let Some(top) = lid {
        quad(
            out,
            [[x0, top, z0], [x1, top, z0], [x1, top, z1], [x0, top, z1]],
            TunnelFaceKind::Ceiling,
        );
    }
}

struct Scene {
    terrain: TerrainSampler,
    triangles: Vec<TunnelTriangle>,
    craters: Craters,
}

fn scene(seed: u64) -> Scene {
    let mut rng = Lcg(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x00C0_FFEE);
    let side = 33usize;
    let heights: Vec<u16> = (0..side * side).map(|_| 640 + rng.below(160) as u16).collect();
    let grid = HeightGrid::square(side, heights).expect("grid");
    let base = TerrainSampler::from_cells(grid, 4.0);

    let mut triangles = Vec::new();
    // Passage tubes and ramps under the ground, crossing each other.
    let tubes = 2 + rng.below(4);
    let mut first_tube = None;
    for _ in 0..tubes {
        let along_z = rng.below(2) == 1;
        let u0 = rng.range(-60.0, -10.0);
        let u1 = u0 + rng.range(15.0, 70.0);
        let v = rng.range(-50.0, 50.0);
        let half_w = rng.range(1.0, 5.0);
        let y0 = rng.range(-22.0, -6.0);
        let y1 = if rng.below(3) == 0 {
            y0 + rng.range(-6.0, 6.0)
        } else {
            y0
        };
        let height = rng.range(1.5, 7.0);
        tube(&mut triangles, along_z, u0, u1, v, half_w, y0, y1, height);
        if first_tube.is_none() {
            let top = if y1 > y0 { y1 } else { y0 };
            first_tube = Some((along_z, (u0 + u1) * 0.5, v, top, height));
        }
    }
    // Open and lidded decks over the ground, some stacked.
    for _ in 0..rng.below(4) {
        let x0 = rng.range(-60.0, 40.0);
        let z0 = rng.range(-60.0, 40.0);
        let x1 = x0 + rng.range(4.0, 20.0);
        let z1 = z0 + rng.range(4.0, 20.0);
        let y = rng.range(1.0, 10.0);
        let lid = (rng.below(2) == 0).then(|| y + rng.range(2.0, 5.0));
        deck(&mut triangles, x0, x1, z0, z1, y, lid);
        if rng.below(2) == 0 {
            let y2 = lid.unwrap_or(y + 3.0) + 0.2;
            deck(&mut triangles, x0, x1, z0, z1, y2, None);
        }
    }
    // An open trench floor under the ground (cuts it).
    if rng.below(2) == 0 {
        let x0 = rng.range(-50.0, 30.0);
        let z0 = rng.range(-50.0, 30.0);
        deck(
            &mut triangles,
            x0,
            x0 + 12.0,
            z0,
            z0 + 6.0,
            rng.range(-5.0, -2.0),
            None,
        );
    }
    // Trim: narrow strips just over the floors of the first triangles.
    for _ in 0..rng.below(4) {
        let Some(t) = triangles.get(rng.below(triangles.len() as u64) as usize).copied() else {
            break;
        };
        if t.kind != TunnelFaceKind::Floor {
            continue;
        }
        let y = t.a[1] + rng.range(0.05, 0.6);
        let w = rng.range(0.3, 2.5);
        deck(&mut triangles, t.a[0], t.a[0] + 6.0, t.a[2], t.a[2] + w, y, None);
    }
    // Lips a hair over the ground (welded down when the mesh is built).
    for _ in 0..rng.below(3) {
        let x0 = rng.range(-50.0, 40.0);
        let z0 = rng.range(-50.0, 40.0);
        let lift = rng.range(0.0, 0.3);
        let h = |x: f32, z: f32| base.height_at_world(x, z) + lift;
        quad(
            &mut triangles,
            [
                [x0, h(x0, z0), z0],
                [x0 + 5.0, h(x0 + 5.0, z0), z0],
                [x0 + 5.0, h(x0 + 5.0, z0 + 5.0), z0 + 5.0],
                [x0, h(x0, z0 + 5.0), z0 + 5.0],
            ],
            TunnelFaceKind::Floor,
        );
    }

    // Patches: a funnel dipping under the grid, and a skylight shaft into the first tube.
    let mut patches = Vec::new();
    if rng.below(2) == 0 {
        let cols = 8;
        let heights = (0..cols * cols)
            .map(|i| if i % 7 == 3 { NONE_M } else { rng.range(-8.0, 2.0) })
            .collect();
        patches.push(TerrainPatch {
            id: "funnel".into(),
            origin: [rng.range(-50.0, 40.0), rng.range(-50.0, 40.0)],
            spacing: 1.0,
            cols,
            rows: cols,
            heights,
        });
    }
    if let Some((along_z, u, v, floor, height)) = first_tube
        && rng.below(3) != 0
    {
        let cols = 6;
        let heights = (0..cols * cols)
            .map(|_| floor + rng.range(0.2, height - 0.2))
            .collect();
        let (x, z) = if along_z { (v, u) } else { (u, v) };
        patches.push(TerrainPatch {
            id: "shaft_skylight".into(),
            origin: [x - 2.5, z - 2.5],
            spacing: 1.0,
            cols,
            rows: cols,
            heights,
        });
    }
    let holes = (0..rng.below(3))
        .map(|i| MouthHole {
            opening: format!("mouth{i}"),
            center: [rng.range(-50.0, 50.0), rng.range(-50.0, 50.0)],
            half: [rng.range(2.0, 8.0), rng.range(1.0, 4.0)],
            yaw: rng.range(-3.0, 3.0),
        })
        .collect();
    let terrain = base.with_patches(patches).with_holes(holes);

    let craters = Craters(
        (0..rng.below(4))
            .map(|_| {
                [
                    rng.range(-50.0, 50.0),
                    rng.range(-50.0, 50.0),
                    rng.range(2.0, 9.0),
                    rng.range(0.2, 2.0),
                ]
            })
            .collect(),
    );
    Scene {
        terrain,
        triangles,
        craters,
    }
}

// ---------------------------------------------------------------------------------------------
// Bit comparisons.
// ---------------------------------------------------------------------------------------------

type PhysBits = (u32, [u32; 3], FloorKind, u32, FloorHitId, FloorRule);

fn phys_bits(s: Option<PhysFloorSample>) -> Option<PhysBits> {
    s.map(|s| {
        (
            s.y.to_bits(),
            s.normal.map(f32::to_bits),
            s.kind,
            s.layer,
            s.hit_id,
            s.rule,
        )
    })
}

fn compat_bits(s: FloorSample) -> ([u32; 3], [u32; 3], FloorSurface) {
    (s.point.map(f32::to_bits), s.normal.map(f32::to_bits), s.surface)
}

fn lid_bits(lid: Option<f32>) -> Option<u32> {
    lid.map(f32::to_bits)
}

fn bvh_over(triangles: &[TunnelTriangle]) -> BvhTriIndex {
    let raw: Vec<[[f32; 3]; 3]> = triangles.iter().map(|t| [t.a, t.b, t.c]).collect();
    BvhTriIndex::from_triangles(&raw)
}

/// Every query of `floor` against the oracle at one point, `oracle_mesh` being the compat mesh
/// (`None` when the mesh layer is off).
#[allow(clippy::too_many_arguments)]
fn check_point(
    floor: &ColumnFloor<'_>,
    layered: &ColumnFloor<'_>,
    terrain: &TerrainSampler,
    oracle_mesh: Option<&TunnelCollisionMesh>,
    state: &TunnelsState,
    craters: &Craters,
    [x, y, z]: [f32; 3],
    clearance: f32,
    ctx: &str,
) {
    let t = Some(terrain);
    let compat = CompatFloorQuery::new(t, oracle_mesh);
    let xz = [x, z];

    assert_eq!(
        phys_bits(floor.floor_under(xz, y)),
        phys_bits(compat.floor_under(xz, y)),
        "floor_under {ctx}"
    );
    assert_eq!(
        phys_bits(floor.raw_ground(xz)),
        phys_bits(compat.raw_ground(xz)),
        "raw_ground {ctx}"
    );
    assert_eq!(
        phys_bits(floor.nearest_floor(xz, y)),
        phys_bits(compat.nearest_floor(xz, y)),
        "nearest_floor {ctx}"
    );
    for fit in [HULL_FIT_M, clearance] {
        assert_eq!(
            phys_bits(floor.rest_floor(xz, y, fit)),
            phys_bits(compat.rest_floor(xz, y, fit)),
            "rest_floor {fit} {ctx}"
        );
    }
    assert_eq!(
        lid_bits(floor.ceiling_over(xz, y)),
        lid_bits(compat.ceiling_over(xz, y)),
        "ceiling_over {ctx}"
    );
    assert_eq!(
        floor.layer_of_point([x, y, z]),
        compat.layer_of_point([x, y, z]),
        "layer {ctx}"
    );

    let (o_floor, o_lid) = oracle_support(t, oracle_mesh, x, z, y);
    let got = floor.support_at(xz, y);
    assert_eq!(
        compat_bits(got.floor),
        compat_bits(o_floor),
        "support floor {ctx}"
    );
    assert_eq!(lid_bits(got.ceiling), lid_bits(o_lid), "support lid {ctx}");

    let (o_floor, o_lid) = oracle_body_support(t, oracle_mesh, x, z, y);
    let got = floor.body_floor(xz, y);
    assert_eq!(compat_bits(got.floor), compat_bits(o_floor), "body floor {ctx}");
    assert_eq!(lid_bits(got.ceiling), lid_bits(o_lid), "body lid {ctx}");
    assert_eq!(
        compat_bits(floor.move_floor(xz, y)),
        compat_bits(oracle_move_floor(t, oracle_mesh, x, z, y)),
        "move_floor {ctx}"
    );
    assert_eq!(
        compat_bits(floor.place_floor(xz)),
        compat_bits(oracle_place_floor(t, oracle_mesh, x, z)),
        "place_floor {ctx}"
    );
    let tunnels = SampleFloorTunnels {
        mesh: oracle_mesh,
        enabled: oracle_mesh.is_some(),
    };
    assert_eq!(
        compat_bits(floor.place_sample(xz, y)),
        compat_bits(sample_floor_with_tunnels(t, x, z, y, tunnels)),
        "place_sample {ctx}"
    );
    assert_eq!(
        floor.nearest_floor(xz, y).map(|s| s.y.to_bits()),
        Some(oracle_nearest_floor(t, oracle_mesh, x, z, y).to_bits()),
        "nearest y {ctx}"
    );
    assert_eq!(
        floor.underground([x, y, z]),
        oracle_underground(oracle_mesh, [x, y, z]),
        "underground {ctx}"
    );
    assert_eq!(
        floor.below_surface([x, y, z]),
        oracle_below_ground_at(t, oracle_mesh, [x, y, z]),
        "below_surface {ctx}"
    );

    // The moving floor: raw grid under the fixture, layered for the game's own wrapper.
    assert_eq!(
        floor.move_floor_y(xz, y).to_bits(),
        sample_move_floor_with_rule(t, state, craters, x, z, y, GroundRule::RawGrid).to_bits(),
        "move_floor_y raw {ctx}"
    );
    assert_eq!(
        layered.move_floor_y(xz, y).to_bits(),
        oracle_moving_floor(t, oracle_mesh, craters, x, z, y).to_bits(),
        "move_floor_y layered {ctx}"
    );
    assert_eq!(
        layered.move_floor_y(xz, y).to_bits(),
        sample_move_floor_with_rule(t, state, craters, x, z, y, GroundRule::Layered).to_bits(),
        "move_floor_y layered vs compat {ctx}"
    );

    // The support shape hook: the skylight rubble a body on foot stands on.
    let base = floor.move_floor(xz, y).point[1];
    assert_eq!(
        floor.floor_with_support(xz, y, base).to_bits(),
        floor_with_skylight_prop(t, x, z, y, base).to_bits(),
        "floor_with_support {ctx}"
    );
}

fn make<'a>(
    terrain: Option<&'a TerrainSampler>,
    mesh: Option<&'a TunnelCollisionMesh>,
    params: ColumnFloorParams,
    props: &'a dyn SupportShapes,
    delta: &'a dyn GroundDelta,
) -> ColumnFloor<'a> {
    ColumnFloor::new(terrain, mesh)
        .with_params(params)
        .with_support_shapes(props)
        .with_height_delta(delta)
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn column_floor_matches_oracle() {
    let fixture = ColumnFloorParams::compat_fixture();
    let layered_params = ColumnFloorParams {
        ground_rule: GroundRule::Layered,
        ..fixture
    };
    let mut checked = 0u32;
    for seed in 0..SCENES {
        let sc = scene(seed);
        let t = Some(&sc.terrain);
        let oracle_mesh = TunnelCollisionMesh::new(sc.triangles.clone()).welded(t);
        let mesh = fixture.build_mesh(sc.triangles.clone(), t);
        let props = SkylightProps(&sc.terrain);
        let armed_state: TunnelsState = TunnelsState::with_mesh(true, oracle_mesh.clone());
        let off_state: TunnelsState = TunnelsState::with_mesh(false, oracle_mesh.clone());

        let bvh_tris = bvh_over(&mesh.triangles);
        let bvh_support = bvh_over(mesh.support_floors());
        let cell_tris = CellTriIndex::build(&mesh.triangles, 16.0, 8.0);
        let cell_support = CellTriIndex::build(mesh.support_floors(), 16.0, 8.0);
        let fine_tris = CellTriIndex::build(&mesh.triangles, 5.0, 2.0);
        let fine_support = CellTriIndex::build(mesh.support_floors(), 5.0, 2.0);

        let armed = make(t, Some(&mesh), fixture, &props, &sc.craters);
        let armed_layered = make(t, Some(&mesh), layered_params, &props, &sc.craters);
        let off = make(t, None, fixture, &props, &sc.craters);
        let off_layered = make(t, None, layered_params, &props, &sc.craters);
        let via_bvh = make(t, Some(&mesh), fixture, &props, &sc.craters).with_index(&bvh_tris, &bvh_support);
        let via_cell =
            make(t, Some(&mesh), fixture, &props, &sc.craters).with_index(&cell_tris, &cell_support);
        let via_fine =
            make(t, Some(&mesh), fixture, &props, &sc.craters).with_index(&fine_tris, &fine_support);

        let mut rng = Lcg(seed ^ 0xA5A5_5A5A);
        for i in 0..QUERIES_PER_SCENE {
            let x = rng.range(-66.0, 66.0);
            let z = rng.range(-66.0, 66.0);
            let y = rng.range(-26.0, 16.0);
            let clearance = rng.range(0.5, 8.0);
            let ctx = format!("seed {seed} query {i} at ({x}, {y}, {z})");
            check_point(
                &armed,
                &armed_layered,
                &sc.terrain,
                Some(&oracle_mesh),
                &armed_state,
                &sc.craters,
                [x, y, z],
                clearance,
                &ctx,
            );
            if i % 4 == 0 {
                check_point(
                    &off,
                    &off_layered,
                    &sc.terrain,
                    None,
                    &off_state,
                    &sc.craters,
                    [x, y, z],
                    clearance,
                    &ctx,
                );
            }
            let want = phys_bits(armed.floor_under([x, z], y));
            let want_place = compat_bits(armed.place_floor([x, z]));
            for (name, q) in [("bvh", &via_bvh), ("cell", &via_cell), ("fine cell", &via_fine)] {
                assert_eq!(
                    phys_bits(q.floor_under([x, z], y)),
                    want,
                    "{name} floor_under {ctx}"
                );
                assert_eq!(
                    compat_bits(q.place_floor([x, z])),
                    want_place,
                    "{name} place_floor {ctx}"
                );
                assert_eq!(
                    lid_bits(q.ceiling_over([x, z], y)),
                    lid_bits(armed.ceiling_over([x, z], y)),
                    "{name} ceiling_over {ctx}"
                );
                assert_eq!(
                    q.underground([x, y, z]),
                    armed.underground([x, y, z]),
                    "{name} underground {ctx}"
                );
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 100_000);
}

#[test]
fn column_floor_fixture_mesh_matches_the_compat_mesh() {
    for seed in 0..SCENES {
        let sc = scene(seed);
        let t = Some(&sc.terrain);
        let plain = TunnelCollisionMesh::new(sc.triangles.clone()).welded(t);
        let tuned = ColumnFloorParams::compat_fixture().build_mesh(sc.triangles.clone(), t);
        assert_eq!(
            plain.support_floors().len(),
            tuned.support_floors().len(),
            "seed {seed}"
        );
        for (a, b) in plain.support_floors().iter().zip(tuned.support_floors()) {
            for (va, vb) in [(a.a, b.a), (a.b, b.b), (a.c, b.c)] {
                assert_eq!(va.map(f32::to_bits), vb.map(f32::to_bits), "seed {seed}");
            }
        }
    }
}

/// A flat terrain at the grid's centre height (the sampler's zero) with one passage 15 m under it.
fn buried_passage() -> (TerrainSampler, TunnelCollisionMesh) {
    let raw = (8.0 / HEIGHT_METERS_PER_COUNT) as u16;
    let terrain = TerrainSampler::from_cells(HeightGrid::square(9, vec![raw; 81]).expect("grid"), 8.0);
    let mut triangles = Vec::new();
    tube(&mut triangles, false, -20.0, 20.0, 0.0, 3.0, -15.0, -15.0, 4.0);
    let mesh = ColumnFloorParams::default().build_mesh(triangles, Some(&terrain));
    (terrain, mesh)
}

#[test]
fn column_floor_ground_rule_layered_lands_on_the_passage_floor() {
    let (terrain, mesh) = buried_passage();
    let ground = terrain.height_at_world(0.0, 0.0);
    let layered = ColumnFloor::new(Some(&terrain), Some(&mesh));
    assert_eq!(layered.params().ground_rule, GroundRule::Layered);
    assert!(near(layered.move_floor_y([0.0, 0.0], -15.0), -15.0));
    let sample = layered
        .floor_with_rule([0.0, 0.0], -14.0, GroundRule::Layered)
        .expect("floor");
    assert!(near(sample.y, -15.0), "{}", sample.y);
    assert_eq!(sample.kind, FloorKind::Surface);
    assert!(sample.layer >= 1);
    assert!(!near(sample.y, ground));
}

#[test]
fn column_floor_ground_rule_raw_grid_lands_on_the_surface_over_the_passage() {
    let (terrain, mesh) = buried_passage();
    let ground = terrain.height_at_world(0.0, 0.0);
    let raw = ColumnFloor::new(Some(&terrain), Some(&mesh)).with_params(ColumnFloorParams {
        ground_rule: GroundRule::RawGrid,
        ..ColumnFloorParams::default()
    });
    assert_eq!(raw.move_floor_y([0.0, 0.0], -15.0), ground);
    let sample = raw
        .floor_with_rule([0.0, 0.0], -14.0, GroundRule::RawGrid)
        .expect("floor");
    assert_eq!(sample.y, ground);
    assert_eq!(sample.kind, FloorKind::Terrain);
    assert_eq!(sample.rule, FloorRule::RawGrid);
    assert_eq!(
        ColumnFloorParams::compat_fixture().ground_rule,
        GroundRule::RawGrid
    );
}

/// The layered compat preset rides the floor level [`sample_move_floor`] (the game's own moving
/// floor) picks, with passages armed and off, on the seeded multi-level scenes. The raw-grid preset
/// answers the outdoor ground on part of the same points, so the rule is what is under test.
#[test]
fn column_floor_layered_fixture_matches_the_moving_floor_on_every_level() {
    let params = ColumnFloorParams::compat_layered_fixture();
    assert_eq!(
        params,
        ColumnFloorParams {
            ground_rule: GroundRule::Layered,
            ..ColumnFloorParams::compat_fixture()
        }
    );
    let (mut on_a_level, mut raw_differs) = (0u32, 0u32);
    for seed in 0..SCENES {
        let sc = scene(seed);
        let t = Some(&sc.terrain);
        let mesh = params.build_mesh(sc.triangles.clone(), t);
        let game_mesh = TunnelCollisionMesh::new(sc.triangles.clone()).welded(t);
        let armed: TunnelsState = TunnelsState::with_mesh(true, game_mesh.clone());
        let disarmed: TunnelsState = TunnelsState::with_mesh(false, game_mesh);
        let props = SkylightProps(&sc.terrain);
        let floor = make(t, Some(&mesh), params, &props, &sc.craters);
        let no_mesh = make(t, None, params, &props, &sc.craters);
        let raw = make(
            t,
            Some(&mesh),
            ColumnFloorParams::compat_fixture(),
            &props,
            &sc.craters,
        );
        let mut rng = Lcg(seed ^ 0x3C3C_C3C3);
        for i in 0..1_000 {
            let (x, z, y) = (
                rng.range(-66.0, 66.0),
                rng.range(-66.0, 66.0),
                rng.range(-26.0, 16.0),
            );
            let want = sample_move_floor(t, &armed, &sc.craters, x, z, y);
            let got = floor.move_floor_y([x, z], y);
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "seed {seed} query {i} at ({x}, {y}, {z}): {got} for {want}"
            );
            let outdoor = sample_move_floor(t, &disarmed, &sc.craters, x, z, y);
            assert_eq!(
                no_mesh.move_floor_y([x, z], y).to_bits(),
                outdoor.to_bits(),
                "no mesh, seed {seed} query {i} at ({x}, {y}, {z})"
            );
            assert_eq!(raw.move_floor_y([x, z], y).to_bits(), outdoor.to_bits());
            on_a_level += u32::from(want.to_bits() != outdoor.to_bits());
            raw_differs += u32::from(raw.move_floor_y([x, z], y).to_bits() != want.to_bits());
        }
    }
    assert!(
        on_a_level > 500,
        "only {on_a_level} points off the outdoor ground"
    );
    assert_eq!(raw_differs, on_a_level);
}

#[test]
fn column_floor_cell_index_and_bvh_agree_on_fixture_meshes() {
    let meshes = [
        synthetic_gallery(10.0, 10.0, -5.0, 1.0, true),
        synthetic_four_decks(),
        synthetic_building_decks(),
    ];
    for (m, mesh) in meshes.iter().enumerate() {
        let bvh_tris = bvh_over(&mesh.triangles);
        let bvh_support = bvh_over(mesh.support_floors());
        let params = ColumnFloorParams::default();
        let cell_tris = CellTriIndex::build(&mesh.triangles, params.cell_m, params.wall_pad_m);
        let cell_support = CellTriIndex::build(mesh.support_floors(), params.cell_m, params.wall_pad_m);
        assert_eq!(cell_tris.len(), mesh.triangles.len());
        let own = ColumnFloor::new(None, Some(mesh));
        let bvh = ColumnFloor::new(None, Some(mesh)).with_index(&bvh_tris, &bvh_support);
        let cell = ColumnFloor::new(None, Some(mesh)).with_index(&cell_tris, &cell_support);
        let mut rng = Lcg(m as u64 + 7);
        for _ in 0..4_000 {
            let (x, z, y) = (
                rng.range(-40.0, 40.0),
                rng.range(-40.0, 40.0),
                rng.range(-10.0, 30.0),
            );
            let want = own.floor_under([x, z], y).map(|s| s.y.to_bits());
            assert_eq!(
                bvh.floor_under([x, z], y).map(|s| s.y.to_bits()),
                want,
                "mesh {m} bvh ({x}, {y}, {z})"
            );
            assert_eq!(
                cell.floor_under([x, z], y).map(|s| s.y.to_bits()),
                want,
                "mesh {m} cell ({x}, {y}, {z})"
            );
            assert_eq!(
                bvh.rest_floor([x, z], y, 2.0).map(|s| s.y.to_bits()),
                cell.rest_floor([x, z], y, 2.0).map(|s| s.y.to_bits()),
                "mesh {m} rest ({x}, {y}, {z})"
            );
        }
    }
}

#[test]
fn column_floor_passages_flag_defaults_off() {
    const { assert!(!TUNNELS_DEFAULT) };
    let state: TunnelsState = TunnelsState::disabled();
    assert!(!state.enabled);
    let raw = (8.0 / HEIGHT_METERS_PER_COUNT) as u16;
    let terrain = TerrainSampler::new(HeightGrid::square(4, vec![raw; 16]).expect("grid"), 40.0);
    let outdoor = sample_floor(Some(&terrain), 0.0, 0.0, -1.0, FloorSurface::Heightfield);
    let floor = ColumnFloor::new(Some(&terrain), None);
    assert_eq!(
        compat_bits(floor.move_floor([0.0, 0.0], -5.0)),
        compat_bits(outdoor)
    );
    assert_eq!(compat_bits(floor.place_floor([0.0, 0.0])), compat_bits(outdoor));
    assert!(!floor.underground([0.0, -5.0, 0.0]));
    assert!(!floor.below_surface([0.0, -5.0, 0.0]));
}

#[test]
fn column_floor_move_floor_is_the_one_ground_query_in_a_gallery() {
    let raw = (8.0 / HEIGHT_METERS_PER_COUNT) as u16;
    let terrain = TerrainSampler::new(HeightGrid::square(4, vec![raw; 16]).expect("grid"), 40.0);
    let mesh = ColumnFloorParams::compat_fixture().build_mesh(
        synthetic_gallery(10.0, 10.0, -5.0, 1.0, true).triangles,
        Some(&terrain),
    );
    let floor =
        ColumnFloor::new(Some(&terrain), Some(&mesh)).with_params(ColumnFloorParams::compat_fixture());
    let body = floor.body_floor([0.0, 0.0], -5.0);
    assert_eq!(body.floor.surface, FloorSurface::TunnelFloor);
    assert!(near(body.floor.point[1], -5.0));
    assert!(body.ceiling.is_some_and(|lid| near(lid, 1.0)));
    assert_eq!(
        compat_bits(floor.move_floor([0.0, 0.0], -5.0)),
        compat_bits(body.floor)
    );
    assert_eq!(
        compat_bits(floor.support_at([0.0, 0.0], -5.0 + BODY_REACH_M).floor),
        compat_bits(body.floor)
    );
    assert!(near(floor.place_floor([0.0, 0.0]).point[1], -5.0));
    assert!(floor.underground([0.0, -5.0, 0.0]));
    assert!(floor.below_surface([0.0, -5.0, 0.0]));
    assert!(floor.step_ok(-5_000, -4_960));
    assert!(!floor.step_ok(-5_000, -4_700));
}
