// SPDX-License-Identifier: MPL-2.0
//! Unified query acceptance tests: canonical total hit order, intentional tie-breaking,
//! parameterized `floor_under` rule family, saved-state purity, `Mode::Strict == Mode::Fast`,
//! and worker-count independence (spec 142 § 5, ADR-14315).

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::body::{BodyDef, BodyType, QueryGeometry, ShapeDef};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::query::floor::{
    FloorBodyPolicy, FloorHitId, FloorHolePolicy, FloorKind, FloorLayerMode, FloorQuery, FloorRule,
    FloorSample, FloorTiePolicy, FloorUnderHook, FloorUnderParams, FloorUnderRule, GroundRule,
};
use regia_phys_core::query::layered::LayeredGround;
use regia_phys_core::query::unified::{
    BodyEntry, BodyTypeMask, BruteForceBodyBackend, ClosestPointInput, EmptyBodyBackend, HitSource,
    NO_CHILD_ID, OverlapQuery, QueryFilter, QueryFilterHook, QueryHit, RayInput, ShapeCastInput,
    SliceBodyBackend, StaticScene, UnifiedQueryWorld, sort_hits,
};
use regia_phys_core::state::{self, DetState};
use regia_phys_core::{Mode, World, WorldDef};
use rng::Rng;

fn flat_quad_mesh(y: f32, half_xz: f32) -> Mesh {
    let vertices = [
        Vec3::new(-half_xz, y, -half_xz),
        Vec3::new(-half_xz, y, half_xz),
        Vec3::new(half_xz, y, half_xz),
        Vec3::new(half_xz, y, -half_xz),
    ];
    // CCW from +Y so front-face normal points +Y.
    let indices = [0, 1, 2, 0, 2, 3];
    Mesh::build(&MeshDef::new(&vertices, &indices)).expect("flat quad mesh")
}

fn flat_grid(y: f32) -> HeightGrid {
    let cols = 9;
    let rows = 9;
    let frame = GridFrame {
        origin: [-16.0, -16.0],
        spacing: 4.0,
        mirror_x: false,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    HeightGrid::new(frame, HeightInterp::Bilinear, cols, rows, vec![y; cols * rows]).expect("flat grid")
}

fn assert_hits_bit_equal(a: &[QueryHit], b: &[QueryHit], ctx: &str) {
    assert_eq!(a.len(), b.len(), "{ctx}: hit count mismatch");
    for (i, (ha, hb)) in a.iter().zip(b.iter()).enumerate() {
        assert_eq!(
            ha.fraction.to_bits(),
            hb.fraction.to_bits(),
            "{ctx} hit {i} fraction"
        );
        assert_eq!(
            ha.point.x.to_bits(),
            hb.point.x.to_bits(),
            "{ctx} hit {i} point.x"
        );
        assert_eq!(
            ha.point.y.to_bits(),
            hb.point.y.to_bits(),
            "{ctx} hit {i} point.y"
        );
        assert_eq!(
            ha.point.z.to_bits(),
            hb.point.z.to_bits(),
            "{ctx} hit {i} point.z"
        );
        assert_eq!(
            ha.normal.x.to_bits(),
            hb.normal.x.to_bits(),
            "{ctx} hit {i} normal.x"
        );
        assert_eq!(
            ha.normal.y.to_bits(),
            hb.normal.y.to_bits(),
            "{ctx} hit {i} normal.y"
        );
        assert_eq!(
            ha.normal.z.to_bits(),
            hb.normal.z.to_bits(),
            "{ctx} hit {i} normal.z"
        );
        assert_eq!(ha.source, hb.source, "{ctx} hit {i} source");
        assert_eq!(ha.stable_id, hb.stable_id, "{ctx} hit {i} stable_id");
        assert_eq!(ha.feature_id, hb.feature_id, "{ctx} hit {i} feature_id");
        assert_eq!(ha.material, hb.material, "{ctx} hit {i} material");
        assert_eq!(
            ha.started_overlapping, hb.started_overlapping,
            "{ctx} hit {i} started_overlapping"
        );
    }
}

/// Raw-bit word over a hit list: signed zeros and NaN payloads are distinguished, so equal words
/// mean every returned float is bit-identical.
fn hash_hit_list(hits: &[QueryHit]) -> u64 {
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"RGUNIHIT"));
    mix.u64(hits.len() as u64);
    for h in hits {
        h.hash_into(&mut mix);
    }
    mix.finish()
}

/// Intentional tie test 1: two coplanar static floors at the exact same elevation `y = 2.0`
/// inserted in reverse stable-id order. Every query kind (ray, shape cast, overlap, closest point)
/// must order hits by `(fraction, Static, stable_id, feature_id)` independent of insertion order.
#[test]
fn coplanar_static_floors_break_ties_by_stable_id_then_feature_id() {
    let floor_high = Shape::mesh(flat_quad_mesh(2.0, 10.0));
    let floor_low = Shape::mesh(flat_quad_mesh(2.0, 10.0));
    let plane_mid = Shape::half_space(Vec3::Y, 2.0);

    // Build two scenes with reversed insertion orders to prove insertion order never leaks.
    let mut scene_a = StaticScene::new();
    scene_a.push_shape(30, Transform::IDENTITY, &floor_high);
    scene_a.push_shape(20, Transform::IDENTITY, &plane_mid);
    scene_a.push_shape(10, Transform::IDENTITY, &floor_low);

    let mut scene_b = StaticScene::new();
    scene_b.push_shape(10, Transform::IDENTITY, &floor_low);
    scene_b.push_shape(20, Transform::IDENTITY, &plane_mid);
    scene_b.push_shape(30, Transform::IDENTITY, &floor_high);

    let world_a = UnifiedQueryWorld::new(&scene_a, &EmptyBodyBackend);
    let world_b = UnifiedQueryWorld::new(&scene_b, &EmptyBodyBackend);

    // 1. Vertical downward ray off the quad diagonal hitting all three coplanar surfaces at exact
    //    fraction 0.5 (one triangle per mesh + plane = 3 hits).
    let ray = RayInput::segment(Vec3::new(2.0, 6.0, -1.0), Vec3::new(2.0, -2.0, -1.0));
    let hits_a = world_a.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    let hits_b = world_b.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    assert_hits_bit_equal(&hits_a, &hits_b, "coplanar ray insertion invariance");
    assert_eq!(hits_a.len(), 3);
    assert_eq!(hits_a[0].stable_id, 10);
    assert_eq!(hits_a[1].stable_id, 20);
    assert_eq!(hits_a[2].stable_id, 30);
    for h in &hits_a {
        assert_eq!(h.source, HitSource::Static);
        assert_eq!(h.fraction, 0.5);
    }

    // 2. Ray along the shared diagonal x == z hits both triangles (0 and 1) of each coplanar quad
    //    mesh plus the half-space (5 hits at exact fraction 0.5); hits must sort by
    //    (stable_id, feature_id) ascending.
    let diag_ray = RayInput::segment(Vec3::new(1.0, 6.0, 1.0), Vec3::new(1.0, -2.0, 1.0));
    let diag_hits = world_a.ray_cast_all(diag_ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(diag_hits.len(), 5);
    assert_eq!(
        diag_hits
            .iter()
            .map(|h| (h.stable_id, h.feature_id))
            .collect::<Vec<_>>(),
        vec![(10, 0), (10, 1), (20, 0), (30, 0), (30, 1)]
    );

    // 3. Shape cast of a sphere down onto the coplanar floors (off-diagonal so one triangle per mesh).
    //    The two coplanar meshes run the identical GJK cast and tie at the exact same fraction, so
    //    stable_id 10 must strictly precede 30; insertion order never changes any hit bit.
    let sphere = Shape::sphere(Vec3::ZERO, 0.5);
    let cast = ShapeCastInput {
        shape: &sphere,
        transform: Transform {
            p: Vec3::new(3.0, 5.5, -1.0),
            q: Quaternion::IDENTITY,
        },
        translation: Vec3::new(0.0, -6.0, 0.0),
        max_fraction: 1.0,
    };
    let cast_a = world_a.shape_cast_all(&cast, &QueryFilter::ALL, Mode::Strict);
    let cast_b = world_b.shape_cast_all(&cast, &QueryFilter::ALL, Mode::Strict);
    assert_hits_bit_equal(&cast_a, &cast_b, "coplanar shape cast insertion invariance");
    assert_eq!(cast_a.len(), 3);
    let mesh_hits: Vec<QueryHit> = cast_a
        .iter()
        .copied()
        .filter(|h| h.stable_id == 10 || h.stable_id == 30)
        .collect();
    assert_eq!(mesh_hits.len(), 2);
    assert_eq!(mesh_hits[0].fraction.to_bits(), mesh_hits[1].fraction.to_bits());
    assert_eq!((mesh_hits[0].stable_id, mesh_hits[1].stable_id), (10, 30));

    // 4. Overlap at y = 2.0 (off-diagonal) hits all three at fraction 0.0.
    let overlap = OverlapQuery {
        shape: &sphere,
        transform: Transform {
            p: Vec3::new(3.0, 2.0, -1.0),
            q: Quaternion::IDENTITY,
        },
    };
    let ov_a = world_a.overlap_all(&overlap, &QueryFilter::ALL, Mode::Strict);
    let ov_b = world_b.overlap_all(&overlap, &QueryFilter::ALL, Mode::Strict);
    assert_hits_bit_equal(&ov_a, &ov_b, "coplanar overlap insertion invariance");
    assert_eq!(ov_a[0].stable_id, 10);
    assert_eq!(ov_a[1].stable_id, 20);
    assert_eq!(ov_a[2].stable_id, 30);

    // 5. Closest point from y = 4.0 (off-diagonal) is distance 2.0 to all three.
    let cp = ClosestPointInput {
        point: Vec3::new(3.0, 4.0, -1.0),
        max_distance: 5.0,
    };
    let cp_a = world_a.closest_point_all(cp, &QueryFilter::ALL, Mode::Strict);
    let cp_b = world_b.closest_point_all(cp, &QueryFilter::ALL, Mode::Strict);
    assert_hits_bit_equal(&cp_a, &cp_b, "coplanar closest point insertion invariance");
    assert!(cp_a.len() >= 3);
    assert_eq!(cp_a[0].stable_id, 10);
    assert_eq!(cp_a[1].stable_id, 20);
    assert_eq!(cp_a[2].stable_id, 30);
    for h in &cp_a[..3] {
        assert!((h.fraction - 2.0).abs() < 1e-5);
    }
}

/// Intentional tie test 2: a body resting directly on terrain/static floor so both are hit at
/// the exact same fraction/distance. Static MUST sort strictly before Body even when the static's
/// `stable_id` is larger than the body's `stable_id`.
#[test]
fn body_resting_on_terrain_sorts_static_before_body_on_equal_fraction() {
    let terrain = Shape::height_field(HeightField::from_grid(flat_grid(0.0)).expect("valid test fixture"));
    let mut statics = StaticScene::new();
    // Deliberately give static a large id (999) and the body id 0.
    statics.push_shape(999, Transform::IDENTITY, &terrain);

    // Box of half-height 1.0 centered at y = -1.0 has its top face at y = 0.0 (coplanar with terrain).
    // A second box centered at y = 1.0 rests on terrain (bottom at y = 0.0).
    let box_shape = Shape::cuboid(2.0, 1.0, 2.0);
    let body_entries = [
        BodyEntry {
            stable_id: 0,
            body_type: BodyType::Dynamic,
            layer_mask: u32::MAX,
            transform: Transform {
                p: Vec3::new(0.0, -1.0, 0.0),
                q: Quaternion::IDENTITY,
            },
            shape: &box_shape,
        },
        BodyEntry {
            stable_id: 1,
            body_type: BodyType::Dynamic,
            layer_mask: u32::MAX,
            transform: Transform {
                p: Vec3::new(0.0, 1.0, 0.0),
                q: Quaternion::IDENTITY,
            },
            shape: &box_shape,
        },
    ];
    let bodies = SliceBodyBackend(&body_entries);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);

    // Ray downward from y = 4.0 to y = -4.0 at (0.8, z = 0.2) (off the cell diagonal):
    // Hits top of body 1 at y = 2.0 (t = 0.25), then hits BOTH static terrain (id 999) and
    // top of body 0 (id 0) at y = 0.0 (t = 0.5). Static 999 must precede Body 0 at t = 0.5!
    let ray = RayInput::segment(Vec3::new(0.8, 4.0, 0.2), Vec3::new(0.8, -4.0, 0.2));
    let hits = uworld.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(
        hits.len(),
        3,
        "expected body1 top, static terrain, body0 top: {hits:?}"
    );
    assert_eq!((hits[0].source, hits[0].stable_id), (HitSource::Body, 1));
    assert_eq!(hits[0].fraction, 0.25);
    assert_eq!(hits[1].fraction, 0.5);
    assert_eq!(hits[2].fraction, 0.5);
    assert_eq!((hits[1].source, hits[1].stable_id), (HitSource::Static, 999));
    assert_eq!((hits[2].source, hits[2].stable_id), (HitSource::Body, 0));

    // Also probe directly on the heightfield cell diagonal (0.5, z = 0.5): hits both terrain
    // triangles in ascending triangle-id order BEFORE Body 0 at the exact same fraction 0.5!
    let diag_ray = RayInput::segment(Vec3::new(0.5, 4.0, 0.5), Vec3::new(0.5, -4.0, 0.5));
    let diag_hits = uworld.ray_cast_all(diag_ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(diag_hits.len(), 4);
    assert_eq!(diag_hits[1].source, HitSource::Static);
    assert_eq!(diag_hits[2].source, HitSource::Static);
    assert!(diag_hits[1].feature_id < diag_hits[2].feature_id);
    assert_eq!(
        (diag_hits[3].source, diag_hits[3].stable_id),
        (HitSource::Body, 0)
    );

    // Overlap query centered right on the contact plane y = 0.0: touches static terrain (999) and
    // both bodies (0 and 1) at fraction 0.0 -> Static 999 must precede Body 0 and Body 1!
    let probe = Shape::sphere(Vec3::ZERO, 0.1);
    let ov = uworld.overlap_all(
        &OverlapQuery {
            shape: &probe,
            transform: Transform {
                p: Vec3::new(0.5, 0.0, 0.5),
                q: Quaternion::IDENTITY,
            },
        },
        &QueryFilter::ALL,
        Mode::Strict,
    );
    assert!(ov.len() >= 3);
    assert_eq!(ov[0].source, HitSource::Static);
    assert_eq!(ov[0].stable_id, 999);
    let first_body = ov
        .iter()
        .position(|h| h.source == HitSource::Body)
        .expect("body hit");
    assert!(first_body > 0);
    assert_eq!(ov[first_body].stable_id, 0);
    assert_eq!(ov[first_body + 1].stable_id, 1);

    // Closest point at (0.5, 0.0, 0.5): distance 0.0 to static terrain AND both touching bodies.
    let cp = uworld.closest_point_all(
        ClosestPointInput {
            point: Vec3::new(0.5, 0.0, 0.5),
            max_distance: 2.0,
        },
        &QueryFilter::ALL,
        Mode::Strict,
    );
    assert!(cp.len() >= 3);
    assert_eq!(cp[0].source, HitSource::Static);
    assert_eq!(cp[0].stable_id, 999);
    assert_eq!(cp[0].fraction, 0.0);
}

/// Verify canonical sort treats `-0.0` and `+0.0` identically and places `NaN` last.
#[test]
fn canonical_sort_handles_signed_zero_and_nan() {
    let mk = |fraction: f32, source: HitSource, stable_id: u64, feature_id: u32| QueryHit {
        fraction,
        point: Vec3::ZERO,
        normal: Vec3::Y,
        source,
        stable_id,
        feature_id,
        child_id: NO_CHILD_ID,
        query_child_id: NO_CHILD_ID,
        material: 0,
        started_overlapping: false,
    };
    let mut hits = vec![
        mk(f32::NAN, HitSource::Static, 0, 0),
        mk(0.0, HitSource::Body, 1, 0),
        mk(-0.0, HitSource::Static, 5, 2),
        mk(0.0, HitSource::Static, 5, 1),
        mk(-0.0, HitSource::Body, 0, 0),
    ];
    sort_hits(&mut hits);
    assert_eq!(
        (hits[0].source, hits[0].stable_id, hits[0].feature_id),
        (HitSource::Static, 5, 1)
    );
    assert_eq!(
        (hits[1].source, hits[1].stable_id, hits[1].feature_id),
        (HitSource::Static, 5, 2)
    );
    assert_eq!(
        (hits[2].source, hits[2].stable_id, hits[2].feature_id),
        (HitSource::Body, 0, 0)
    );
    assert_eq!(
        (hits[3].source, hits[3].stable_id, hits[3].feature_id),
        (HitSource::Body, 1, 0)
    );
    assert!(hits[4].fraction.is_nan());
}

/// Exercise all `FloorUnderRule` parameters: layer mode (`HighestBelow`, `Nearest`,
/// `HighestWithHeadroom`), search band (`search_above`, `search_below`), `FloorHolePolicy`
/// (`SuppressTerrain`, `IgnoreHoles`, `HardVoid`), `FloorBodyPolicy` (`Exclude`, `Include` with
/// slope/layer/exclude filters and static-before-body ties), `FloorTiePolicy`, and `FloorUnderHook`.
#[test]
fn floor_under_rule_family_covers_layers_bands_holes_bodies_and_hooks() {
    let terrain = flat_grid(0.0);
    // Build a multi-level column at (0, 0):
    // - Tunnel floor at y = -10.0 (ceiling at y = -6.0 -> 4.0 m headroom)
    // - Terrain at y = 0.0 (with hole covering [-2, 2] x [-2, 2] around (0, 0), and solid terrain at (8, 0))
    // - Low crawl deck at y = 4.0 with ceiling at y = 5.2 (1.2 m headroom!)
    // - Upper bridge deck at y = 8.0 under open sky (unlimited headroom)
    let floors = vec![
        [[-5.0, -10.0, -5.0], [5.0, -10.0, 5.0], [5.0, -10.0, -5.0]],
        [[-5.0, -10.0, -5.0], [-5.0, -10.0, 5.0], [5.0, -10.0, 5.0]],
        [[-5.0, 4.0, -5.0], [5.0, 4.0, 5.0], [5.0, 4.0, -5.0]],
        [[-5.0, 4.0, -5.0], [-5.0, 4.0, 5.0], [5.0, 4.0, 5.0]],
        [[-5.0, 8.0, -5.0], [5.0, 8.0, 5.0], [5.0, 8.0, -5.0]],
        [[-5.0, 8.0, -5.0], [-5.0, 8.0, 5.0], [5.0, 8.0, 5.0]],
    ];
    let ceilings = vec![
        // Tunnel ceiling at y = -6.0 (downward normal -Y)
        [[-5.0, -6.0, -5.0], [5.0, -6.0, -5.0], [5.0, -6.0, 5.0]],
        [[-5.0, -6.0, -5.0], [5.0, -6.0, 5.0], [-5.0, -6.0, 5.0]],
        // Crawl deck ceiling at y = 5.2
        [[-5.0, 5.2, -5.0], [5.0, 5.2, -5.0], [5.0, 5.2, 5.0]],
        [[-5.0, 5.2, -5.0], [5.0, 5.2, 5.0], [-5.0, 5.2, 5.0]],
    ];
    let holes = vec![vec![[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, 2.0]]];
    let surfaces = StaticTriSet::build(&floors, &ceilings, &holes, LayeredGroundParams::default())
        .expect("multi-level surfaces");

    // 1. Default HighestBelow inside hole at y = 1.0: skips suppressed terrain at 0.0, lands on tunnel -10.0.
    let g_default = LayeredGround::new(&terrain, Some(&surfaces), LayeredGroundParams::default());
    let s = g_default.floor_under([0.0, 0.0], 1.0).expect("tunnel floor");
    assert_eq!(s.y, -10.0);
    assert_eq!(s.kind, FloorKind::Surface);
    assert_eq!(s.rule, FloorRule::SurfaceInReach);

    // 2. HolePolicy::IgnoreHoles at y = 1.0: terrain at 0.0 wins over tunnel at -10.0!
    let g_ignore = g_default.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        hole_policy: FloorHolePolicy::IgnoreHoles,
        ..FloorUnderParams::REGIA
    }));
    let s = g_ignore
        .floor_under([0.0, 0.0], 1.0)
        .expect("terrain ignores hole");
    assert_eq!(s.y, 0.0);
    assert_eq!(s.kind, FloorKind::Terrain);
    assert_eq!(s.hit_id, FloorHitId::Terrain);

    // 3. HolePolicy::HardVoid vs SuppressTerrain below every floor (y = -80.0, below low_y - lost_depth = -74.0):
    let g_void = g_default.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        hole_policy: FloorHolePolicy::HardVoid,
        ..FloorUnderParams::REGIA
    }));
    assert!(
        g_void.floor_under([0.0, 0.0], -80.0).is_none(),
        "HardVoid must disable lost-depth recovery onto terrain inside a hole"
    );
    let rec = g_default
        .floor_under([0.0, 0.0], -80.0)
        .expect("SuppressTerrain recovers");
    assert_eq!(rec.kind, FloorKind::Recovered);
    assert_eq!(rec.rule, FloorRule::LostDepthRecovery);

    // 4. Search band above & below: at y = 1.0 inside hole with search_below = 5.0 (min_y = -4.0),
    //    tunnel at -10.0 is outside the band -> None!
    let g_band = g_default.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        search_above: Some(1.0),
        search_below: 5.0,
        allow_lost_depth_recovery: false,
        ..FloorUnderParams::REGIA
    }));
    assert!(g_band.floor_under([0.0, 0.0], 1.0).is_none());

    // 5. LayerMode::Nearest with search_above = 3.0, search_below = 6.0 at y = 6.5:
    //    deck at 8.0 is 1.5 m away; crawl deck at 4.0 is 2.5 m away -> 8.0 wins with NearestBand!
    let g_nearest = g_default.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        layer_mode: FloorLayerMode::Nearest,
        search_above: Some(3.0),
        search_below: 6.0,
        ..FloorUnderParams::REGIA
    }));
    let sn = g_nearest.floor_under([0.0, 0.0], 6.5).expect("nearest floor");
    assert_eq!(sn.y, 8.0);
    assert_eq!(sn.rule, FloorRule::NearestBand);

    // 6. LayerMode::HighestWithHeadroom { min_headroom: 2.5 } at y = 4.5 (search_above = 0.5):
    //    crawl deck at 4.0 only has 1.2 m clearance below 5.2 ceiling -> skipped!
    //    tunnel at -10.0 has 4.0 m clearance below -6.0 ceiling -> selected with HeadroomFit!
    let g_headroom = g_default.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        layer_mode: FloorLayerMode::HighestWithHeadroom { min_headroom: 2.5 },
        search_above: Some(0.5),
        search_below: 20.0,
        ..FloorUnderParams::REGIA
    }));
    let sh = g_headroom.floor_under([0.0, 0.0], 4.5).expect("roomy floor");
    assert_eq!(sh.y, -10.0);
    assert_eq!(sh.rule, FloorRule::HeadroomFit);

    // 7. Bodies counting as floor: place a platform box (top at y = 2.5) at (8.0, 0.0) over terrain y = 0.0,
    //    plus a second platform box whose top is coplanar with terrain at y = 0.0 at (12.0, 0.0).
    let plat = Shape::cuboid(2.0, 0.5, 2.0);
    let body_entries = [
        BodyEntry {
            stable_id: 42,
            body_type: BodyType::Kinematic,
            layer_mask: 0b0010,
            transform: Transform {
                p: Vec3::new(8.0, 2.0, 0.0), // top at y = 2.5
                q: Quaternion::IDENTITY,
            },
            shape: &plat,
        },
        BodyEntry {
            stable_id: 7,
            body_type: BodyType::Dynamic,
            layer_mask: 0b0010,
            transform: Transform {
                p: Vec3::new(12.0, -0.5, 0.0), // top at y = 0.0, coplanar with terrain
                q: Quaternion::IDENTITY,
            },
            shape: &plat,
        },
    ];
    let body_backend = SliceBodyBackend(&body_entries);

    // Excluded by default -> terrain at 0.0 wins.
    let without_bodies = g_default.floor_under([8.0, 0.0], 3.0).expect("terrain");
    assert_eq!(without_bodies.y, 0.0);
    assert_eq!(without_bodies.kind, FloorKind::Terrain);

    // Included with matching layer -> platform body 42 at y = 2.5 wins!
    let body_rule = FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::Include {
            min_normal_y: 0.7,
            layer_mask: 0b0010,
            exclude_body: None,
            include_static: true,
            include_dynamic: true,
            include_kinematic: true,
        },
        ..FloorUnderParams::REGIA
    });
    let g_bodies = g_default.with_floor_rule(body_rule).with_bodies(&body_backend);
    let on_body = g_bodies.floor_under([8.0, 0.0], 3.0).expect("body floor");
    assert!((on_body.y - 2.5).abs() < 1e-5);
    assert_eq!(on_body.kind, FloorKind::Body);
    assert_eq!(on_body.hit_id, FloorHitId::Body(42));
    assert_eq!(on_body.rule, FloorRule::BodyInReach);

    // Self-exclusion skips body 42 and falls back to terrain at 0.0.
    let self_excl_rule = FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::Include {
            min_normal_y: 0.7,
            layer_mask: 0b0010,
            exclude_body: Some(42),
            include_static: true,
            include_dynamic: true,
            include_kinematic: true,
        },
        ..FloorUnderParams::REGIA
    });
    let below_self = g_default
        .with_floor_rule(self_excl_rule)
        .with_bodies(&body_backend)
        .floor_under([8.0, 0.0], 3.0)
        .expect("terrain under self");
    assert_eq!(below_self.kind, FloorKind::Terrain);
    assert_eq!(below_self.y, 0.0);

    // Coplanar tie at (12.0, 0.0): terrain (y = 0.0) vs body 7 top (y = 0.0) -> static terrain wins!
    let tie = g_bodies.floor_under([12.0, 0.0], 1.0).expect("static wins tie");
    assert_eq!(tie.y, 0.0);
    assert_eq!(tie.kind, FloorKind::Terrain);
    assert_eq!(tie.hit_id, FloorHitId::Terrain);

    // 8. GroundRule::RawGrid always reads raw terrain even inside holes.
    let raw = g_void
        .floor_with_rule([0.0, 0.0], 1.0, GroundRule::RawGrid)
        .expect("raw grid");
    assert_eq!(raw.y, 0.0);
    assert_eq!(raw.rule, FloorRule::RawGrid);

    // 9. Escape-hatch FloorUnderHook: always pick the lowest candidate in the band.
    fn pick_lowest(_xz: [f32; 2], _y: f32, cands: &[FloorSample]) -> Option<FloorSample> {
        cands.last().copied()
    }
    let g_hook = g_default.with_floor_rule(
        FloorUnderRule::from_params(FloorUnderParams {
            search_above: Some(10.0),
            search_below: 20.0,
            ..FloorUnderParams::REGIA
        })
        .with_hook(FloorUnderHook(pick_lowest)),
    );
    let sh_low = g_hook.floor_under([0.0, 0.0], 5.0).expect("hook lowest");
    assert_eq!(sh_low.y, -10.0);
    assert_eq!(sh_low.rule, FloorRule::CustomHook);

    // 10. Tie policy TerrainBeforeSurface vs SurfaceBeforeTerrain on a surface flush with terrain.
    let flush_tri = vec![[[6.0, 0.0, -2.0], [10.0, 0.0, 2.0], [10.0, 0.0, -2.0]]];
    let flush_set = StaticTriSet::build(&flush_tri, &[], &[], LayeredGroundParams::default()).expect("flush");
    let g_flush = LayeredGround::new(&terrain, Some(&flush_set), LayeredGroundParams::default());
    assert_eq!(
        g_flush.floor_under([9.0, -1.0], 1.0).expect("surf").kind,
        FloorKind::Surface
    );
    let g_terr_first = g_flush.with_floor_rule(FloorUnderRule::from_params(FloorUnderParams {
        tie_policy: FloorTiePolicy::TerrainBeforeSurface,
        ..FloorUnderParams::REGIA
    }));
    assert_eq!(
        g_terr_first.floor_under([9.0, -1.0], 1.0).expect("terr").kind,
        FloorKind::Terrain
    );
}

/// Item 5 proof: 1,000 mixed queries (rays, shape casts, overlaps, closest points, and body-aware
/// `floor_under`) between two steps never alter saved `World` state or future step hashes, yield
/// bit-identical hit lists in `Mode::Strict` and `Mode::Fast`, and are invariant across worker
/// thread counts (1, 2, 4, 8).
#[test]
fn thousand_mixed_queries_preserve_world_hash_match_strict_fast_and_are_worker_independent() {
    let mut world = World::new(WorldDef::default());
    // Static floor plane + mixed dynamic/kinematic bodies (sphere, capsule, box hull, compound).
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground");

    let mut rng = Rng::new(0xD3_0001_2026_1208);
    for i in 0..16 {
        let x = -12.0 + (i % 4) as f32 * 8.0 + rng.f32() * 0.5;
        let z = -12.0 + (i / 4) as f32 * 8.0 + rng.f32() * 0.5;
        let y = 2.0 + (i % 3) as f32 * 2.5;
        let shape = match i % 4 {
            0 => Shape::sphere(Vec3::ZERO, 0.8),
            1 => Shape::capsule(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0), 0.4),
            2 => Shape::cuboid(0.9, 0.6, 0.9),
            _ => {
                let comp = Compound::new(vec![
                    CompoundChild::new(
                        Shape::cuboid(0.7, 0.3, 0.7),
                        Transform {
                            p: Vec3::new(0.0, -0.3, 0.0),
                            q: Quaternion::IDENTITY,
                        },
                    ),
                    CompoundChild::new(
                        Shape::sphere(Vec3::ZERO, 0.45),
                        Transform {
                            p: Vec3::new(0.0, 0.5, 0.0),
                            q: Quaternion::IDENTITY,
                        },
                    ),
                ])
                .expect("compound");
                Shape::compound(comp)
            }
        };
        let btype = if i % 5 == 0 {
            BodyType::Kinematic
        } else {
            BodyType::Dynamic
        };
        world
            .create_body(&BodyDef::new(btype, Vec3::new(x, y, z), ShapeDef::new(shape)))
            .expect("body");
    }

    // Step 20 ticks before the query batch.
    for _ in 0..20 {
        world.step(1.0 / 60.0);
    }

    // Clone a clean twin that never runs queries, and record hash + snapshot bytes before queries.
    let mut clean_twin = world.clone();
    let hash_before = world.state_hash();
    let snap_before = state::snapshot(&world, 20).expect("snap before");

    // Static scene with heightfield, static mesh deck, and a static box.
    let grid = flat_grid(0.0);
    let hf_shape = Shape::height_field(HeightField::from_grid(grid.clone()).expect("valid test fixture"));
    let deck_mesh = Shape::mesh(flat_quad_mesh(4.0, 14.0));
    let pillar = Shape::cuboid(1.0, 3.0, 1.0);
    let mut statics = StaticScene::new();
    statics.push_shape(100, Transform::IDENTITY, &hf_shape);
    statics.push_shape(200, Transform::IDENTITY, &deck_mesh);
    statics.push_shape(
        300,
        Transform {
            p: Vec3::new(4.0, 3.0, -4.0),
            q: Quaternion::IDENTITY,
        },
        &pillar,
    );

    let deck_tris = vec![
        [[-14.0, 4.0, -14.0], [14.0, 4.0, 14.0], [14.0, 4.0, -14.0]],
        [[-14.0, 4.0, -14.0], [-14.0, 4.0, 14.0], [14.0, 4.0, 14.0]],
    ];
    let tri_set =
        StaticTriSet::build(&deck_tris, &[], &[], LayeredGroundParams::default()).expect("deck tris");

    let bodies = BruteForceBodyBackend::new(&world);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);
    let body_floor_rule = FloorUnderRule::from_params(FloorUnderParams {
        body_policy: FloorBodyPolicy::include_all(0.5),
        ..FloorUnderParams::REGIA
    });
    let layered = LayeredGround::new(&grid, Some(&tri_set), LayeredGroundParams::default())
        .with_floor_rule(body_floor_rule)
        .with_bodies(&bodies);

    // Pre-generate 1,000 deterministic mixed query descriptors.
    #[derive(Clone, Copy)]
    enum MixedQuery {
        Ray(RayInput),
        Cast { origin: Vec3, trans: Vec3, radius: f32 },
        Overlap { pos: Vec3, radius: f32 },
        Closest(ClosestPointInput),
        Floor { xz: [f32; 2], y: f32 },
    }
    let mut queries = Vec::with_capacity(1000);
    for q in 0..1000 {
        let rx = rng.f32() * 32.0 - 16.0;
        let ry = rng.f32() * 14.0 - 1.0;
        let rz = rng.f32() * 32.0 - 16.0;
        let dx = rng.f32() * 12.0 - 6.0;
        let dy = rng.f32() * 12.0 - 8.0;
        let dz = rng.f32() * 12.0 - 6.0;
        let item = match q % 5 {
            0 => MixedQuery::Ray(RayInput {
                origin: Vec3::new(rx, ry, rz),
                translation: Vec3::new(dx, dy, dz),
                max_fraction: 1.0,
            }),
            1 => MixedQuery::Cast {
                origin: Vec3::new(rx, ry, rz),
                trans: Vec3::new(dx, dy, dz),
                radius: 0.25 + rng.f32() * 0.6,
            },
            2 => MixedQuery::Overlap {
                pos: Vec3::new(rx, ry, rz),
                radius: 0.5 + rng.f32() * 1.5,
            },
            3 => MixedQuery::Closest(ClosestPointInput {
                point: Vec3::new(rx, ry, rz),
                max_distance: 4.0 + rng.f32() * 6.0,
            }),
            _ => MixedQuery::Floor { xz: [rx, rz], y: ry },
        };
        queries.push(item);
    }

    let eval_one = |q: MixedQuery, mode: Mode| -> u64 {
        match q {
            MixedQuery::Ray(ray) => hash_hit_list(&uworld.ray_cast_all(ray, &QueryFilter::ALL, mode)),
            MixedQuery::Cast {
                origin,
                trans,
                radius,
            } => {
                let s = Shape::sphere(Vec3::ZERO, radius);
                let hits = uworld.shape_cast_all(
                    &ShapeCastInput {
                        shape: &s,
                        transform: Transform {
                            p: origin,
                            q: Quaternion::IDENTITY,
                        },
                        translation: trans,
                        max_fraction: 1.0,
                    },
                    &QueryFilter::ALL,
                    mode,
                );
                hash_hit_list(&hits)
            }
            MixedQuery::Overlap { pos, radius } => {
                let s = Shape::sphere(Vec3::ZERO, radius);
                let hits = uworld.overlap_all(
                    &OverlapQuery {
                        shape: &s,
                        transform: Transform {
                            p: pos,
                            q: Quaternion::IDENTITY,
                        },
                    },
                    &QueryFilter::ALL,
                    mode,
                );
                hash_hit_list(&hits)
            }
            MixedQuery::Closest(cp) => hash_hit_list(&uworld.closest_point_all(cp, &QueryFilter::ALL, mode)),
            MixedQuery::Floor { xz, y } => {
                let sample = layered.floor_under_with(xz, y, &body_floor_rule, Some(&bodies), mode);
                let mut mix = Mix::new_raw(u64::from_le_bytes(*b"RGUNIFLR"));
                sample.hash_into(&mut mix);
                mix.finish()
            }
        }
    };

    // Run all 1,000 queries in Mode::Strict and Mode::Fast sequentially.
    let strict_hashes: Vec<u64> = queries.iter().map(|&q| eval_one(q, Mode::Strict)).collect();
    let fast_hashes: Vec<u64> = queries.iter().map(|&q| eval_one(q, Mode::Fast)).collect();
    assert_eq!(
        strict_hashes, fast_hashes,
        "Mode::Strict and Mode::Fast must match bit for bit"
    );

    // Run all 1,000 queries across 2, 4 and 8 worker threads and verify identical per-query hashes.
    for workers in [2usize, 4, 8] {
        let mut results = vec![0u64; queries.len()];
        let chunk_len = queries.len().div_ceil(workers);
        std::thread::scope(|scope| {
            for (chunk_idx, out_chunk) in results.chunks_mut(chunk_len).enumerate() {
                let start = chunk_idx * chunk_len;
                let slice = &queries[start..start + out_chunk.len()];
                scope.spawn(move || {
                    for (slot, &q) in out_chunk.iter_mut().zip(slice.iter()) {
                        *slot = eval_one(q, Mode::Fast);
                    }
                });
            }
        });
        assert_eq!(
            results, strict_hashes,
            "worker count {workers} diverged from single-threaded Strict results"
        );
    }

    // World saved state hash and snapshot bytes must be untouched after 5,000+ queries.
    let hash_after = world.state_hash();
    let snap_after = state::snapshot(&world, 20).expect("snap after");
    assert_eq!(
        hash_before, hash_after,
        "queries must never change World state_hash"
    );
    assert_eq!(
        snap_before, snap_after,
        "queries must never change World snapshot bytes"
    );

    // Step both worlds 20 more ticks and verify they stay bit-identical.
    for _ in 0..20 {
        world.step(1.0 / 60.0);
        clean_twin.step(1.0 / 60.0);
    }
    assert_eq!(
        world.state_hash(),
        clean_twin.state_hash(),
        "post-query simulation diverged from unqueried twin"
    );
}

/// Filter coverage (body types, layer masks, exclusions, custom hook) and `Snapshot`/`StateHash`
/// round-trips for the new query types.
#[test]
fn query_filters_and_state_roundtrips_work_deterministically() {
    let sphere = Shape::sphere(Vec3::ZERO, 1.0);
    let mut statics = StaticScene::new();
    statics.push_shape_with_layer(1, 0b0001, Transform::IDENTITY, &sphere);
    statics.push_shape_with_layer(2, 0b0010, Transform::IDENTITY, &sphere);

    let entries = [
        BodyEntry {
            stable_id: 10,
            body_type: BodyType::Static,
            layer_mask: 0b0001,
            transform: Transform::IDENTITY,
            shape: &sphere,
        },
        BodyEntry {
            stable_id: 20,
            body_type: BodyType::Dynamic,
            layer_mask: 0b0010,
            transform: Transform::IDENTITY,
            shape: &sphere,
        },
        BodyEntry {
            stable_id: 30,
            body_type: BodyType::Kinematic,
            layer_mask: 0b0010,
            transform: Transform::IDENTITY,
            shape: &sphere,
        },
    ];
    let bodies = SliceBodyBackend(&entries);
    let uworld = UnifiedQueryWorld::new(&statics, &bodies);
    let ray = RayInput::segment(Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.0, -5.0, 0.0));

    // All 5 hit: Static(1), Static(2), Body(10), Body(20), Body(30).
    let all = uworld.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(all.len(), 5);
    assert_eq!(
        all.iter().map(|h| (h.source, h.stable_id)).collect::<Vec<_>>(),
        vec![
            (HitSource::Static, 1),
            (HitSource::Static, 2),
            (HitSource::Body, 10),
            (HitSource::Body, 20),
            (HitSource::Body, 30),
        ]
    );

    // Layer 0b0010 + DYNAMIC_ONLY + exclude static 2 -> only Body(20).
    let filtered = uworld.ray_cast_all(
        ray,
        &QueryFilter {
            include_statics: true,
            include_bodies: true,
            body_types: BodyTypeMask::DYNAMIC_ONLY,
            layer_mask: 0b0010,
            exclude_static: Some(2),
            exclude_body: None,
            custom: None,
            geometry: QueryGeometry::Simple,
        },
        Mode::Strict,
    );
    assert_eq!(filtered.len(), 1);
    assert_eq!((filtered[0].source, filtered[0].stable_id), (HitSource::Body, 20));

    // Custom hook keeps only even ids.
    fn even_ids(_src: HitSource, id: u64, _layer: u32) -> bool {
        id.is_multiple_of(2)
    }
    let hooked = uworld.ray_cast_all(
        ray,
        &QueryFilter {
            custom: Some(QueryFilterHook(even_ids)),
            ..QueryFilter::ALL
        },
        Mode::Strict,
    );
    assert_eq!(
        hooked.iter().map(|h| h.stable_id).collect::<Vec<_>>(),
        vec![2, 10, 20, 30]
    );

    // Snapshot & StateHash round-trip for QueryHit, FloorSample (Body), and FloorUnderParams.
    let hit = all[3];
    let bytes = state::snapshot(&hit, 1).expect("snap QueryHit");
    let (_, decoded): (u64, QueryHit) = state::restore(&bytes).expect("decode QueryHit");
    assert_eq!(decoded, hit);
    assert_eq!(decoded.state_hash(), hit.state_hash());

    let floor_params = FloorUnderParams {
        layer_mode: FloorLayerMode::HighestWithHeadroom { min_headroom: 2.25 },
        search_above: Some(1.5),
        search_below: 12.0,
        hole_policy: FloorHolePolicy::HardVoid,
        tie_policy: FloorTiePolicy::TerrainBeforeSurface,
        body_policy: FloorBodyPolicy::Include {
            min_normal_y: 0.65,
            layer_mask: 0x0f0f,
            exclude_body: Some(77),
            include_static: false,
            include_dynamic: true,
            include_kinematic: true,
        },
        allow_lost_depth_recovery: false,
    };
    let fp_bytes = state::snapshot(&floor_params, 2).expect("snap FloorUnderParams");
    let (_, fp_dec): (u64, FloorUnderParams) = state::restore(&fp_bytes).expect("decode FloorUnderParams");
    assert_eq!(fp_dec, floor_params);
    assert_eq!(fp_dec.state_hash(), floor_params.state_hash());

    let body_sample = FloorSample {
        y: 3.5,
        normal: [0.0, 1.0, 0.0],
        kind: FloorKind::Body,
        layer: 1,
        hit_id: FloorHitId::Body(999),
        rule: FloorRule::BodyInReach,
    };
    let bs_bytes = state::snapshot(&body_sample, 3).expect("snap FloorSample");
    let (_, bs_dec): (u64, FloorSample) = state::restore(&bs_bytes).expect("decode FloorSample");
    assert_eq!(bs_dec, body_sample);
    assert_eq!(bs_dec.state_hash(), body_sample.state_hash());
    let _ = <FloorUnderParams as DetState>::STATE_TAG;
}

/// Ray, shape cast, overlap and closest point over `Capsule` and `Compound` shapes.
#[test]
fn capsule_and_compound_queries_return_exact_hits() {
    let cap = Shape::capsule(Vec3::new(0.0, 0.0, 0.0), Vec3::new(0.0, 2.0, 0.0), 0.5);
    let comp = Shape::compound(
        Compound::new(vec![
            CompoundChild::new(
                Shape::sphere(Vec3::ZERO, 0.5),
                Transform {
                    p: Vec3::new(-2.0, 1.0, 0.0),
                    q: Quaternion::IDENTITY,
                },
            ),
            CompoundChild::new(
                Shape::cuboid(0.5, 0.5, 0.5),
                Transform {
                    p: Vec3::new(2.0, 1.0, 0.0),
                    q: Quaternion::IDENTITY,
                },
            ),
        ])
        .expect("compound"),
    );

    let mut statics = StaticScene::new();
    statics.push_shape(1, Transform::IDENTITY, &cap);
    statics.push_shape(2, Transform::IDENTITY, &comp);
    let uworld = UnifiedQueryWorld::new(&statics, &EmptyBodyBackend);

    // Horizontal ray at y = 1.0 from x = -5.0 to x = 5.0 hits:
    // - compound child 0 sphere at x = -2.5 (t = 0.25, feature 0)
    // - capsule cylinder body at x = -0.5 (t = 0.45, feature 0)
    // - compound child 1 box at x = 1.5 (t = 0.65, feature 1)
    let ray = RayInput::segment(Vec3::new(-5.0, 1.0, 0.0), Vec3::new(5.0, 1.0, 0.0));
    let hits = uworld.ray_cast_all(ray, &QueryFilter::ALL, Mode::Strict);
    assert_eq!(hits.len(), 3, "hits: {hits:?}");
    assert_eq!((hits[0].stable_id, hits[0].feature_id), (2, 0));
    assert!((hits[0].fraction - 0.25).abs() < 1e-5);
    assert_eq!((hits[1].stable_id, hits[1].feature_id), (1, 0));
    assert!((hits[1].fraction - 0.45).abs() < 1e-5);
    assert_eq!((hits[2].stable_id, hits[2].feature_id), (2, 1));
    assert!((hits[2].fraction - 0.65).abs() < 1e-5);

    // Ray straight down onto capsule top hemisphere cap (feature 2).
    let top_ray = RayInput::segment(Vec3::new(0.0, 5.0, 0.0), Vec3::new(0.0, 0.0, 0.0));
    let top_hit = uworld
        .ray_cast_first(top_ray, &QueryFilter::ALL, Mode::Strict)
        .expect("top cap");
    assert_eq!(top_hit.stable_id, 1);
    assert_eq!(top_hit.feature_id, 2);
    assert!((top_hit.point.y - 2.5).abs() < 1e-5);

    // Closest point to (0.0, 1.0, 3.0) is the capsule surface at (0.0, 1.0, 0.5), distance 2.5.
    let cp = uworld
        .closest_point_first(
            ClosestPointInput {
                point: Vec3::new(0.0, 1.0, 3.0),
                max_distance: 5.0,
            },
            &QueryFilter::ALL,
            Mode::Strict,
        )
        .expect("capsule closest");
    assert_eq!(cp.stable_id, 1);
    assert!((cp.fraction - 2.5).abs() < 1e-5);
    assert!((cp.point.z - 0.5).abs() < 1e-5);
}
