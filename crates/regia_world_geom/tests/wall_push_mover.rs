// SPDX-License-Identifier: MPL-2.0

//! The disc wall push mover ([`DiscWallPush`]) beside the default swept mover ([`SweptSlide`]): the
//! same [`SlideMover`] trait, the variant chosen by setting. Pins the hull slide along a wall, the
//! thin-wall tunnelling a position-write mover keeps (and the swept mover fixes), the bounds rule on
//! both variants, Regia's defaults against the fixture values, and the state round trips.

use std::cell::Cell;

use regia_detsim::math::sqrt;
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::mover_world::{ConvexPiece, ConvexSet, MoverBody};
use regia_phys_core::motion::{
    BoundsRule, MoveLimits, MoverShape, SlideBody, SlideMover, SweptSlide, SweptSlideParams,
};
use regia_phys_core::state::{DetReadLimits, from_bytes, to_bytes};
use regia_world_geom::compat::hover_ground::NoGroundDelta;
use regia_world_geom::compat::mesh::{
    TunnelCollisionMesh, TunnelFaceKind, TunnelTriangle, synthetic_gallery,
};
use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
use regia_world_geom::compat::state::TunnelsState;
use regia_world_geom::compat::wall_push::{
    CompatSlideGround, DiscWallPush, DiscWallPushParams, GroundPassParams, HullMover, MoverVariant,
    PassageRule, WallPushBody, fits_passage, hull_slide, hull_slide_tangent,
};

const FLOOR_Y: f32 = -12.0;
const CEILING_Y: f32 = -4.0;
const BODY_Y: f32 = -11.0;
const WALL_X: f32 = 3.0;

fn terrain() -> TerrainSampler {
    TerrainSampler::new(HeightGrid::square(8, vec![0; 64]).expect("grid"), 120.0)
}

/// A 40 m gallery with a thin wall across it at `x = WALL_X`, floor to ceiling.
fn walled_gallery() -> TunnelsState<()> {
    let mut tris = synthetic_gallery(20.0, 20.0, FLOOR_Y, CEILING_Y, false).triangles;
    let (a, b) = ([WALL_X, FLOOR_Y, -20.0], [WALL_X, FLOOR_Y, 20.0]);
    let (c, d) = ([WALL_X, CEILING_Y, 20.0], [WALL_X, CEILING_Y, -20.0]);
    for (p, q, r) in [(a, b, c), (a, c, d)] {
        tris.push(TunnelTriangle {
            a: p,
            b: q,
            c: r,
            kind: TunnelFaceKind::Wall,
            portal: false,
            pilot_only: false,
        });
    }
    TunnelsState::<()>::with_mesh(true, TunnelCollisionMesh::new(tris))
}

/// The same thin wall as a solid for the swept mover.
fn walled_set() -> ConvexSet {
    let mut set = ConvexSet::new();
    set.add(ConvexPiece::cuboid(
        Vec3::new(WALL_X, (FLOOR_Y + CEILING_Y) * 0.5, 0.0),
        Vec3::new(0.05, (CEILING_Y - FLOOR_Y) * 0.5, 20.0),
        MoverBody::fixed(1),
    ))
    .expect("wall");
    set
}

fn run<M: SlideMover, G: regia_phys_core::motion::SlideGround>(
    mover: &mut M,
    ground: &G,
    from: Vec3,
    to: Vec3,
    v: Vec3,
) -> SlideBody {
    let mut body = SlideBody {
        start: from,
        position: to,
        velocity: v,
        rest: None,
        speed_cap: f32::MAX,
    };
    mover.slide(ground, &mut body);
    body
}

#[test]
fn blocked_hull_slides_along_the_wall() {
    let keep = DiscWallPushParams::compat_fixture().wall.slide_keep;
    // Head on: a hull stopped dead by a wall slides off along it at the kept share of its speed.
    let mut v = [0.0, 0.0, 0.0];
    hull_slide(&mut v, 0.0, 1.0, 10.0, keep, 1.0);
    let speed = sqrt(v[0] * v[0] + v[2] * v[2]);
    assert!((speed - 6.0).abs() < 1e-4, "{v:?}");
    assert!(v[2].abs() < 1e-6, "the slide is along the wall: {v:?}");
    // Glancing: the speed along the wall grows by the kept share, never past the speed it had.
    let before = [3.0f32, 0.0, 8.0];
    let toward = before[2];
    let mut v = [before[0], 0.0, 0.0];
    hull_slide(&mut v, 0.0, 1.0, toward, keep, -1.0);
    let speed = sqrt(v[0] * v[0] + v[2] * v[2]);
    let speed_before = sqrt(before[0] * before[0] + before[2] * before[2]);
    assert!(v[0] > 3.0, "{v:?}");
    assert!(speed <= speed_before, "{v:?}");
    // Nothing removed: nothing changes.
    let mut v = [3.0, 1.0, -2.0];
    hull_slide_tangent(&mut v, 0.0, 1.0, 0.0, keep, 1.0);
    assert_eq!(v, [3.0, 1.0, -2.0]);
}

/// A fast body whose move ends past a thin wall: the position-write mover only pushes the disc at
/// its end, which is clear of the wall, so it crosses; the swept mover casts the move and stops at
/// the wall. One trait, both variants.
#[test]
fn fast_body_crosses_a_thin_wall_only_with_the_wall_push() {
    let t = terrain();
    let tunnels = walled_gallery();
    let ground = CompatSlideGround::new(Some(&t), &tunnels, &NoGroundDelta);
    let from = Vec3::new(0.0, BODY_Y, 0.0);
    let to = Vec3::new(8.0, BODY_Y, 0.0);
    let v = Vec3::new(240.0, 0.0, 0.0);

    let params = DiscWallPushParams {
        radius_m: 1.0,
        ..DiscWallPushParams::compat_fixture()
    };
    let mut push = DiscWallPush::new(params, Some(&t), &tunnels);
    let pushed = run(&mut push, &ground, from, to, v);
    assert!(
        pushed.position.x > WALL_X,
        "the wall push tunnels a thin wall: {:?}",
        pushed.position
    );

    // A slower move that ends inside the disc's reach of the wall is pushed back to its face.
    let near = run(&mut push, &ground, from, Vec3::new(WALL_X - 0.5, BODY_Y, 0.0), v);
    assert!(
        (near.position.x - (WALL_X - 1.0)).abs() < 1e-3,
        "the wall push holds a disc that reaches the wall: {:?}",
        near.position
    );

    let set = walled_set();
    let world = set.mover_world();
    let mut swept = SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(1.0), &world);
    let blocked = run(&mut swept, &ground, from, to, v);
    assert!(
        blocked.position.x < WALL_X - 0.9,
        "the swept mover stops at the wall: {:?}",
        blocked.position
    );
}

/// The bounds rule in both variants: the same `ClampXZ` holds the end in the box and removes the
/// speed across it.
#[test]
fn bounds_hold_both_variants() {
    let limits = MoveLimits {
        ceiling: None,
        bounds: BoundsRule::ClampXZ {
            min: [-1.0, -1.0],
            max: [1.5, 1.5],
        },
    };
    let t = terrain();
    let tunnels = walled_gallery();
    let ground = CompatSlideGround::new(Some(&t), &tunnels, &NoGroundDelta);
    let from = Vec3::new(0.0, BODY_Y, 0.0);
    let to = Vec3::new(2.0, BODY_Y, 0.0);
    let v = Vec3::new(4.0, 0.0, 0.5);

    let mut push = DiscWallPush::new(
        DiscWallPushParams {
            radius_m: 0.5,
            limits,
            ..DiscWallPushParams::compat_fixture()
        },
        Some(&t),
        &tunnels,
    );
    let pushed = run(&mut push, &ground, from, to, v);
    assert_eq!(pushed.position.x, 1.5, "{pushed:?}");
    assert_eq!(pushed.velocity.x, 0.0, "{pushed:?}");
    assert_eq!(pushed.velocity.z, 0.5, "{pushed:?}");

    let set = ConvexSet::new();
    let world = set.mover_world();
    let mut swept = SweptSlide::new(
        SweptSlideParams {
            limits,
            ..SweptSlideParams::REGIA
        },
        MoverShape::sphere(0.5),
        &world,
    );
    let slid = run(&mut swept, &ground, from, to, v);
    assert!(slid.position.x <= 1.5, "{slid:?}");
    assert!(slid.velocity.x <= 0.0, "{slid:?}");

    // Unbounded, the same move is left where the controller put it.
    let mut free = DiscWallPush::new(
        DiscWallPushParams {
            radius_m: 0.5,
            ..DiscWallPushParams::compat_fixture()
        },
        Some(&t),
        &tunnels,
    );
    let moved = run(&mut free, &ground, from, to, v);
    assert_eq!(moved.position.x, 2.0, "{moved:?}");
}

/// The variant is a setting: `HullMover::pick` builds only the named mover, its slide is that
/// mover's bit for bit, and the default setting is the swept mover.
#[test]
fn the_setting_picks_the_variant() {
    assert_eq!(MoverVariant::default(), MoverVariant::SweptSlide);
    let t = terrain();
    let tunnels = walled_gallery();
    let ground = CompatSlideGround::new(Some(&t), &tunnels, &NoGroundDelta);
    let set = walled_set();
    let world = set.mover_world();
    let params = DiscWallPushParams {
        radius_m: 1.0,
        ..DiscWallPushParams::compat_fixture()
    };
    let from = Vec3::new(0.0, BODY_Y, 0.0);
    let v = Vec3::new(240.0, 0.0, 0.0);
    for to in [Vec3::new(8.0, BODY_Y, 0.0), Vec3::new(WALL_X - 0.5, BODY_Y, 0.25)] {
        for variant in [MoverVariant::SweptSlide, MoverVariant::DiscWallPush] {
            let built = Cell::new([false; 2]);
            let mut picked = HullMover::pick(
                variant,
                || {
                    built.set([true, built.get()[1]]);
                    SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(1.0), &world)
                },
                || {
                    built.set([built.get()[0], true]);
                    DiscWallPush::new(params, Some(&t), &tunnels)
                },
            );
            assert_eq!(picked.variant(), variant);
            assert_eq!(
                built.get(),
                [
                    variant == MoverVariant::SweptSlide,
                    variant == MoverVariant::DiscWallPush
                ],
                "only the picked mover is built"
            );
            let got = run(&mut picked, &ground, from, to, v);
            let want = match variant {
                MoverVariant::SweptSlide => run(
                    &mut SweptSlide::new(SweptSlideParams::REGIA, MoverShape::sphere(1.0), &world),
                    &ground,
                    from,
                    to,
                    v,
                ),
                MoverVariant::DiscWallPush => run(
                    &mut DiscWallPush::new(params, Some(&t), &tunnels),
                    &ground,
                    from,
                    to,
                    v,
                ),
            };
            assert_eq!(
                got.position.to_array().map(f32::to_bits),
                want.position.to_array().map(f32::to_bits)
            );
            assert_eq!(
                got.velocity.to_array().map(f32::to_bits),
                want.velocity.to_array().map(f32::to_bits)
            );
        }
    }
    for variant in [MoverVariant::SweptSlide, MoverVariant::DiscWallPush] {
        let back: MoverVariant =
            from_bytes(&to_bytes(&variant).expect("save"), DetReadLimits::DEFAULT).expect("load");
        assert_eq!(back, variant);
    }
    assert_ne!(
        MoverVariant::SweptSlide.state_hash(),
        MoverVariant::DiscWallPush.state_hash()
    );
}

#[test]
fn regia_defaults_are_not_the_fixture_values() {
    let regia = DiscWallPushParams::default();
    let fixture = DiscWallPushParams::compat_fixture();
    assert_eq!(regia, DiscWallPushParams::REGIA);
    assert_ne!(regia.wall, fixture.wall);
    assert_ne!(regia.ledge, fixture.ledge);
    assert_ne!(regia.passage, fixture.passage);
    assert_eq!(regia.limits, MoveLimits::NONE);
    assert_eq!(fixture.limits, MoveLimits::NONE);
    assert_ne!(GroundPassParams::default(), GroundPassParams::compat_fixture());
    // The passage query: a diameter equal to the passage fits, one wider does not, and a size
    // outside the contract never fits.
    let rule = PassageRule { max_m: 10.0 };
    assert!(fits_passage(5.0, rule));
    assert!(!fits_passage(5.01, rule));
    assert!(!fits_passage(0.0, rule));
    assert!(!fits_passage(f32::NAN, rule));
}

#[test]
fn state_round_trips() {
    let params = DiscWallPushParams {
        limits: MoveLimits {
            ceiling: Some(40.0),
            bounds: BoundsRule::ClampXZ {
                min: [-3.0, -2.0],
                max: [5.0, 7.0],
            },
        },
        ..DiscWallPushParams::compat_fixture()
    };
    for p in [params, DiscWallPushParams::REGIA] {
        let back: DiscWallPushParams =
            from_bytes(&to_bytes(&p).expect("save"), DetReadLimits::DEFAULT).expect("load");
        assert_eq!(back, p);
        assert_eq!(back.state_hash(), p.state_hash());
    }
    let g = GroundPassParams::compat_fixture();
    let back: GroundPassParams =
        from_bytes(&to_bytes(&g).expect("save"), DetReadLimits::DEFAULT).expect("load");
    assert_eq!(back, g);
    let b = WallPushBody {
        position: [1.0, -2.0, 3.5],
        velocity: [0.25, -9.0, 4.0],
        altitude: 1.5,
        prev_terrain: Some(-3.0),
    };
    let back: WallPushBody = from_bytes(&to_bytes(&b).expect("save"), DetReadLimits::DEFAULT).expect("load");
    assert_eq!(back, b);
    assert_ne!(
        b.state_hash(),
        WallPushBody {
            prev_terrain: None,
            ..b
        }
        .state_hash()
    );
}
