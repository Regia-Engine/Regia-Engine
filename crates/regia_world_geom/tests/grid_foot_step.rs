// SPDX-License-Identifier: MPL-2.0

//! Integration tests for [`regia_world_geom::grid_foot`] and [`regia_world_geom::support_grid`].
//!
//! Covers:
//! - [`GridFootStep`] and [`CapsuleStep`] sharing the [`CharacterStep`] trait;
//! - [`CharacterStepVariant`] default (`Capsule`) and snapshot round-trip;
//! - [`CookedSupportGrid`] cooking, binary encode/decode, content hash, and corruption refusal;
//! - [`FootParams::REGIA`] remaining distinct from [`FootParams::compat_fixture`];
//! - [`PairFilter`], [`SupportShapes`], and [`AirlessThrust`] + air hook behavior;
//! - [`CompatGalleryFloor`] with [`regia_phys_core::query::free_spot`].

use regia_phys_core::character::{
    AirlessThrust, CapsuleParams, CapsuleState, CapsuleStep, CharacterInput, CharacterStep, CharacterWorld,
};
use regia_phys_core::collide::response::hooks::{BodyLayers, PairFilter};
use regia_phys_core::hash::StateHash;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::motion::mover_world::ConvexSet;
use regia_phys_core::query::free_spot::{FloorBandParams, FreeSpotRingParams, free_spot_or_fallback};
use regia_phys_core::state::{restore, snapshot};
use regia_world_geom::column_floor::SupportShapes;
use regia_world_geom::compat::mesh::synthetic_gallery;
use regia_world_geom::compat::onfoot::{Blocker, PilotGrid};
use regia_world_geom::compat::state::TunnelsState;
use regia_world_geom::grid_foot::{
    BuildingCollider, CharacterStepVariant, CompatGalleryFloor, FootParams, GridFootAirAction,
    GridFootAirArgs, GridFootAirHook, GridFootInput, GridFootState, GridFootStep, GridFootWorld,
    HullBoxCollider, SphereBuckets, SphereCollider,
};
use regia_world_geom::support_grid::{
    CookedSupportGrid, SupportGridCookInput, SupportGridError, cook_support_grid,
};

fn advance_any_character<W: ?Sized, S: CharacterStep<W>>(
    stepper: &mut S,
    params: &S::Params,
    world: &W,
    state: &mut S::State,
    input: &S::Input,
    dt: f32,
) -> S::Report {
    stepper.step(params, world, state, input, dt)
}

#[test]
fn grid_foot_and_capsule_share_character_step_trait() {
    assert_eq!(CharacterStepVariant::default(), CharacterStepVariant::Capsule);

    // 1. Default D5 capsule step through the shared CharacterStep trait.
    let mut cap = CapsuleStep::new();
    let cap_params = CapsuleParams::REGIA;
    let mut cap_state = CapsuleState::at(Vec3::new(0.0, 0.9, 0.0));
    let set = ConvexSet::new();
    let mover_world = set.scan_world();
    let cap_world = CharacterWorld::mover(&mover_world);
    let cap_input = CharacterInput {
        wish: Vec3::new(2.0, 0.0, 0.0),
        ..Default::default()
    };
    let cap_report = advance_any_character(
        &mut cap,
        &cap_params,
        &cap_world,
        &mut cap_state,
        &cap_input,
        1.0 / 60.0,
    );
    assert!(!cap_report.skipped);

    // 2. GridFootStep through the exact same generic CharacterStep function.
    let mut grid = PilotGrid::default();
    grid.stamp_wall_box_with([2.0, 0.0, -2.0], [2.4, 3.0, 2.0], FootParams::REGIA.cell_m);
    let mut foot = GridFootStep::new();
    let foot_params = FootParams::REGIA;
    let mut foot_state = GridFootState::at([1.2, 0.0, 0.0]);
    let foot_world = GridFootWorld::grid_only(&grid);
    let foot_input = GridFootInput {
        delta_xz: [2.0, 0.0],
        stick_floor: true,
        thrust: false,
    };
    let foot_report = advance_any_character(
        &mut foot,
        &foot_params,
        &foot_world,
        &mut foot_state,
        &foot_input,
        1.0 / 60.0,
    );
    assert!(
        foot_state.position[0] < 2.0,
        "wall blocks grid foot character through CharacterStep trait: {:?}",
        foot_state.position
    );
    assert!(!foot_report.skipped);
}

#[test]
fn regia_defaults_are_distinct_from_compat_fixture_and_snapshot_round_trip() {
    let regia = FootParams::REGIA;
    let compat = FootParams::compat_fixture();
    assert_eq!(FootParams::default(), regia);
    assert_ne!(regia.radius_m, compat.radius_m);
    assert_ne!(regia.skin_m, compat.skin_m);
    assert_ne!(regia.step_up_m, compat.step_up_m);
    assert_ne!(regia.step_down_m, compat.step_down_m);
    assert_ne!(regia.cell_m, compat.cell_m);
    assert_ne!(regia.push_cap_m, compat.push_cap_m);
    assert_ne!(regia.bucket_m, compat.bucket_m);

    // DetState + StateHash round-trips for FootParams, GridFootState, SphereBuckets, CharacterStepVariant.
    let p_bytes = snapshot(&regia, 4).expect("snapshot foot params");
    let (p_tick, p_back) = restore::<FootParams>(&p_bytes).expect("restore foot params");
    assert_eq!(p_tick, 4);
    assert_eq!(p_back, regia);
    assert_eq!(regia.state_hash(), p_back.state_hash());

    let mut st = GridFootState::at([3.25, 1.5, -2.75]);
    st.velocity = [1.0, -0.5, 2.0];
    st.airborne = true;
    st.underground = true;
    st.layer = 2;
    let s_bytes = snapshot(&st, 9).expect("snapshot foot state");
    let (s_tick, s_back) = restore::<GridFootState>(&s_bytes).expect("restore foot state");
    assert_eq!(s_tick, 9);
    assert_eq!(s_back, st);
    assert_eq!(st.state_hash(), s_back.state_hash());

    let buckets = SphereBuckets::from_params(
        vec![
            SphereCollider {
                x: 4.0,
                y: 0.5,
                z: -3.0,
                r: 1.2,
            },
            SphereCollider {
                x: -12.0,
                y: 0.2,
                z: 8.5,
                r: 0.9,
            },
        ],
        &regia,
    );
    let b_bytes = snapshot(&buckets, 12).expect("snapshot sphere buckets");
    let (b_tick, b_back) = restore::<SphereBuckets>(&b_bytes).expect("restore sphere buckets");
    assert_eq!(b_tick, 12);
    assert_eq!(b_back, buckets);
    assert_eq!(buckets.state_hash(), b_back.state_hash());

    let v = CharacterStepVariant::GridFoot;
    let v_bytes = snapshot(&v, 2).expect("snapshot variant");
    let (_, v_back) = restore::<CharacterStepVariant>(&v_bytes).expect("restore variant");
    assert_eq!(v_back, v);
    assert_eq!(v.state_hash(), v_back.state_hash());
}

#[test]
fn cooked_support_grid_cooks_round_trips_and_refuses_corrupt_bytes() {
    let params = FootParams::REGIA;
    let floor_rects = [[0.0, 4.0, -1.0, 1.0, 0.25]];
    let wall_boxes = [([-4.0, 0.0, -0.3], [4.0, 2.4, 0.3])];
    let door_mouths = [([-0.55, 0.0, -0.08], [0.55, 2.1, 0.08])];
    let tris = [[[-2.0, 0.0, 3.0], [-2.0, 2.5, 3.0], [2.0, 0.0, 3.0]]];

    let cooked = cook_support_grid(&SupportGridCookInput {
        cell_m: params.cell_m,
        floor_match_m: 0.25,
        capsule_radius_m: params.radius_m,
        skin_m: params.skin_m,
        triangles: &tris,
        floor_rects: &floor_rects,
        wall_boxes: &wall_boxes,
        door_mouths: &door_mouths,
        sim_floor: None,
    })
    .expect("cook support grid");

    assert!(!cooked.is_empty());
    assert_eq!(cooked.cell_m(), params.cell_m);
    assert_eq!(cooked.door_cuts().len(), 1);

    let bytes = cooked.to_bytes();
    let decoded = CookedSupportGrid::from_bytes(&bytes).expect("decode support grid");
    assert_eq!(decoded, cooked);
    assert_eq!(decoded.content_hash(), cooked.content_hash());
    assert_eq!(decoded.state_hash(), cooked.state_hash());

    // DetState round-trip.
    let snap = snapshot(&cooked, 7).expect("snapshot cooked support grid");
    let (_, from_snap) = restore::<CookedSupportGrid>(&snap).expect("restore cooked support grid");
    assert_eq!(from_snap, cooked);

    // Corrupt magic, truncated payload, bad version must return Err, never panic.
    assert!(matches!(
        CookedSupportGrid::from_bytes(b"NOPE"),
        Err(SupportGridError::BadMagic)
    ));
    let mut bad_ver = bytes.clone();
    bad_ver[4] = 99;
    assert!(matches!(
        CookedSupportGrid::from_bytes(&bad_ver),
        Err(SupportGridError::UnsupportedVersion(_))
    ));
    assert!(CookedSupportGrid::from_bytes(&bytes[..bytes.len() - 3]).is_err());
}

/// Runs `work` on its own thread and fails when it is still running after `FINISH_S` seconds.
#[expect(
    clippy::disallowed_methods,
    reason = "a watchdog thread; the grids under test never see its timing"
)]
fn finishes<T: Send + 'static>(what: &str, work: impl FnOnce() -> T + Send + 'static) -> T {
    const FINISH_S: u64 = 5;
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    result
        .recv_timeout(std::time::Duration::from_secs(FINISH_S))
        .unwrap_or_else(|err| panic!("{what} did not finish: {err}"))
}

type WallBox = ([f32; 3], [f32; 3]);

fn cook_parts(
    cell_m: f32,
    triangles: &[[[f32; 3]; 3]],
    floor_rects: &[[f32; 5]],
    wall_boxes: &[WallBox],
    door_mouths: &[WallBox],
) -> Result<CookedSupportGrid, SupportGridError> {
    cook_support_grid(&SupportGridCookInput {
        cell_m,
        floor_match_m: 0.25,
        capsule_radius_m: 0.3,
        skin_m: 0.03,
        triangles,
        floor_rects,
        wall_boxes,
        door_mouths,
        sim_floor: None,
    })
}

#[test]
fn cooking_with_a_vanishing_cell_size_is_refused() {
    for cell_m in [1.0e-45, 1.0e-20] {
        let floor = finishes("floor cook", move || {
            cook_parts(cell_m, &[], &[[0.0, 1.0, 0.0, 1.0, 0.0]], &[], &[])
        });
        assert!(
            matches!(floor, Err(SupportGridError::CountLimit { .. })),
            "{floor:?}"
        );
        let wall = finishes("wall cook", move || {
            cook_parts(cell_m, &[], &[], &[([0.0; 3], [1.0; 3])], &[])
        });
        assert!(
            matches!(wall, Err(SupportGridError::CountLimit { .. })),
            "{wall:?}"
        );
        for tri in [
            [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]],
            [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        ] {
            let cooked = finishes("triangle cook", move || cook_parts(cell_m, &[tri], &[], &[], &[]));
            assert!(
                matches!(cooked, Err(SupportGridError::CountLimit { .. })),
                "{cooked:?}"
            );
        }
    }
}

#[test]
fn cooking_a_rect_far_over_the_stamp_limit_is_refused() {
    let cooked = finishes("huge rect cook", || {
        cook_parts(0.001, &[], &[[0.0, 10_000.0, 0.0, 10_000.0, 0.0]], &[], &[])
    });
    assert!(matches!(cooked, Err(SupportGridError::CountLimit { .. })));
}

/// Half a cell is lost to rounding this far out, so the stamp coordinate never moves.
#[test]
fn stamping_where_half_a_cell_rounds_away_returns() {
    const FAR: f32 = 33_554_432.0;
    let cooked = finishes("far cook", || {
        cook_parts(0.75, &[], &[[FAR, FAR + 8.0, 0.0, 1.0, 0.0]], &[], &[])
    });
    assert!(matches!(cooked, Err(SupportGridError::CountLimit { .. })));
    let cells = finishes("direct stamps", || {
        let mut grid = PilotGrid::default();
        grid.stamp_floor_rect(FAR, FAR + 8.0, 0.0, 1.0, 0.0);
        grid.stamp_wall_box([0.0, 0.0, -FAR], [1.0, 1.0, 1.0 - FAR]);
        grid.cells.len()
    });
    assert_eq!(cells, 0, "a refused stamp leaves the grid as it was");
}

#[test]
fn door_cuts_and_queries_with_a_vanishing_cell_size_return() {
    let cooked = finishes("door cook", || {
        cook_parts(1.0e-20, &[], &[], &[], &[([0.0, 0.0, 0.0], [10.0, 2.0, 0.1])])
    })
    .expect("a door cut stamps nothing");
    assert_eq!(cooked.door_cuts().len(), 1);

    let mut grid = PilotGrid::default();
    grid.stamp_floor(0.0, 0.0, 0.1);
    grid.stamp_wall(0.0, 0.0, 0.0, 3.0);
    let (support, slid) = finishes("queries", move || {
        (
            grid.support_with(1.0e-20, 0.3, 0.0, 0.0, 0.0, 0.3),
            grid.slide_with(1.8, 1.0e-20, 0.03, 0.3, 0.0, 0.0, 0.0, 0.3),
        )
    });
    assert_eq!(support, Some(0.1));
    assert!(slid.iter().all(|v| v.is_finite()));
}

/// A body wider than the bucket margin can touch a sphere that is not stored in the body's own bucket.
#[test]
fn a_body_wider_than_the_bucket_margin_is_pushed_out_of_every_sphere() {
    let rock = SphereCollider {
        x: 10.499,
        y: 0.0,
        z: 0.0,
        r: 0.5,
    };
    let wide = FootParams {
        radius_m: 1.5,
        ..FootParams::REGIA
    };
    let buckets = SphereBuckets::from_params(vec![rock], &wide);
    let [x, z] = buckets.push_out(12.01, 0.0, 0.0, &wide);
    assert!(x > 12.01, "not pushed: {x}");
    assert_eq!(z, 0.0);

    // One bucket over the whole field stores every sphere, so it answers for any body width.
    let mut rocks = vec![rock];
    for i in 0..200i32 {
        rocks.push(SphereCollider {
            x: (i * 37 % 101) as f32 * 0.9 + 0.2,
            y: 0.0,
            z: (i * 53 % 97) as f32 * 0.9 + 0.2,
            r: 0.4 + (i % 5) as f32 * 0.1,
        });
    }
    let one = SphereBuckets::with_margin(rocks.clone(), 1.0e6, 2.0, 0.4);
    let many = SphereBuckets::new(rocks, 4.0, 0.4);
    for i in 0..400i32 {
        let (px, pz) = ((i % 20) as f32 * 4.3 + 3.0, (i / 20) as f32 * 4.1 + 3.0);
        assert_eq!(
            many.push_out(px, pz, 0.0, &wide),
            one.push_out(px, pz, 0.0, &wide),
            "body at {px}, {pz}"
        );
    }
}

/// Bucketing walks every bucket a sphere covers. A huge sphere or a tiny bucket must not run for ever or
/// fill memory, and must still push.
#[test]
fn a_sphere_over_far_too_many_buckets_still_builds_and_pushes() {
    for (r, bucket_m) in [(1.0e9, 12.0), (2.0, 1.0e-6)] {
        let buckets = finishes("sphere buckets", move || {
            let rock = SphereCollider {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                r,
            };
            SphereBuckets::new(vec![rock], bucket_m, 0.4)
        });
        assert_eq!(buckets.len(), 1);
        let [x, _] = buckets.push_out(1.0, 0.0, 0.0, &FootParams::REGIA);
        assert!(x > 1.0, "radius {r}, bucket {bucket_m}: {x}");
        let snap = snapshot(&buckets, 1).expect("snapshot");
        let (_, back) = finishes("restore", move || restore::<SphereBuckets>(&snap)).expect("restore");
        assert_eq!(back, buckets);
    }
}

struct RaisedSlab(f32);

impl SupportShapes for RaisedSlab {
    fn top_at(&self, x: f32, z: f32) -> Option<(u32, f32)> {
        (x.abs() <= 2.0 && z.abs() <= 2.0).then_some((1, self.0))
    }
}

#[test]
fn grid_foot_honors_support_shapes_pair_filter_and_airless_hook() {
    let grid = PilotGrid::default();
    let slab = RaisedSlab(0.28);
    let params = FootParams::REGIA;

    let mut world = GridFootWorld::grid_only(&grid);
    world.support_shapes = Some(&slab);
    let y = GridFootStep::floor_y(&params, &world, 0.5, 0.5, 0.0, 0.0);
    assert_eq!(y.to_bits(), 0.28f32.to_bits());

    // PairFilter ignores a hull box on a disjoint layer.
    let hull_boxes = [HullBoxCollider {
        center: [0.0, 0.0, 0.0],
        yaw: 0.0,
        half_xz: [2.0, 2.0],
        band_y: [-4.0, 6.0],
        underground: false,
        layers: BodyLayers {
            member: 0b10,
            collides: 0b10,
        },
        age_ticks: u64::MAX,
    }];
    let buildings: [BuildingCollider<'_>; 0] = [];
    let mut world_filtered = GridFootWorld::grid_only(&grid);
    world_filtered.buildings = &buildings;
    world_filtered.hull_boxes = &hull_boxes;

    let mut filtered_params = FootParams::REGIA;
    filtered_params.filter = PairFilter {
        layer_mask: 0b01,
        min_age_ticks: 0,
    };
    let mut state = GridFootState::at([0.5, 0.0, 0.0]);
    state.layers = BodyLayers {
        member: 0b01,
        collides: 0b01,
    };
    let mut step = GridFootStep::new();
    let _ = step.step(
        &filtered_params,
        &world_filtered,
        &mut state,
        &GridFootInput::default(),
        1.0 / 60.0,
    );
    assert_eq!(
        state.position[0].to_bits(),
        0.5f32.to_bits(),
        "filtered hull box must not push character"
    );

    // AirlessThrust::Refuse vs Rocket via air hook.
    fn rocket_hook(args: &GridFootAirArgs) -> GridFootAirAction {
        if !args.thrust {
            return GridFootAirAction {
                velocity: args.velocity,
                thrusting: false,
                thrust_refused: false,
            };
        }
        if args.airless && args.airless_thrust == AirlessThrust::Refuse {
            return GridFootAirAction {
                velocity: args.velocity,
                thrusting: false,
                thrust_refused: true,
            };
        }
        let mut v = args.velocity;
        v[1] += 12.0 * args.dt;
        GridFootAirAction {
            velocity: v,
            thrusting: true,
            thrust_refused: false,
        }
    }

    let mut world_vac = GridFootWorld::grid_only(&grid);
    world_vac.airless = true;
    let mut hooked = GridFootStep::new().with_air_hook(GridFootAirHook(rocket_hook));
    let mut st_refuse = GridFootState::at([0.0, 1.0, 0.0]);
    let mut p_refuse = FootParams::REGIA;
    p_refuse.airless_thrust = AirlessThrust::Refuse;
    let rep_refuse = hooked.step(
        &p_refuse,
        &world_vac,
        &mut st_refuse,
        &GridFootInput {
            delta_xz: [0.0, 0.0],
            stick_floor: false,
            thrust: true,
        },
        1.0 / 60.0,
    );
    assert!(rep_refuse.thrust_refused);
    assert!(!rep_refuse.thrusting);
    assert_eq!(st_refuse.velocity[1], 0.0);

    let mut st_rocket = GridFootState::at([0.0, 1.0, 0.0]);
    let mut p_rocket = FootParams::REGIA;
    p_rocket.airless_thrust = AirlessThrust::Rocket;
    let rep_rocket = hooked.step(
        &p_rocket,
        &world_vac,
        &mut st_rocket,
        &GridFootInput {
            delta_xz: [0.0, 0.0],
            stick_floor: false,
            thrust: true,
        },
        1.0 / 60.0,
    );
    assert!(!rep_rocket.thrust_refused);
    assert!(rep_rocket.thrusting);
    assert!(st_rocket.velocity[1] > 0.1);
}

#[test]
fn compat_gallery_floor_keeps_free_spot_inside_passage() {
    // Gallery spanning x in [-4, 4], z in [-10, 10], floor at -12, lid at -6.
    let tunnels = TunnelsState::<()>::with_mesh(true, synthetic_gallery(4.0, 10.0, -12.0, -6.0, false));
    let gallery_floor = CompatGalleryFloor::new(None, &tunnels, FloorBandParams::compat_fixture());
    let rings = FreeSpotRingParams::compat_fixture();
    let radius = FootParams::compat_fixture().radius_m;
    let offsets = rings.ring_offsets(2.5, radius);
    let fallback = rings.fallback_offset(2.5, radius);

    let exit_from = |center: [f32; 3]| {
        free_spot_or_fallback(
            center,
            0.0,
            &offsets,
            fallback,
            radius,
            &[],
            None,
            PairFilter::default(),
            BodyLayers::ALL,
            u64::MAX,
            &gallery_floor,
        )
    };

    // Hull on the center line (0.0, -12.0, 0.0) facing +Z: left (-4.85) and right (+4.85) are past the
    // walls at x = -4 and x = 4, behind (0, -4.85) is inside the gallery.
    let at = exit_from([0.0, -12.0, 0.0]);
    assert!(
        at[0].abs() < 4.0 && at[2].abs() < 10.0,
        "exit point must stay inside gallery: {at:?}"
    );
    assert!(
        (at[2] - (-4.85)).abs() < 1e-4,
        "behind offset inside gallery should win: {at:?}"
    );

    // Hull near the west wall (-2.0, -12.0, 0.0): left (-6.85) is outside, and right (2.85) with its
    // 0.65 m floor margin is inside, so right wins because it comes before behind in the ring order.
    let at = exit_from([-2.0, -12.0, 0.0]);
    assert!(
        (at[0] - 2.85).abs() < 1e-4 && at[2].abs() < 1e-4,
        "right offset inside gallery should win: {at:?}"
    );

    // Unused import guard for Blocker.
    let _b = Blocker {
        min: [0.0; 3],
        max: [1.0; 3],
        force_block: false,
    };
}
