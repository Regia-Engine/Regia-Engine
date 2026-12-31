// SPDX-License-Identifier: MPL-2.0
//! Zero, tiny, huge and malformed inputs to public physics functions give finite, truthful answers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::float::{det_clamp, det_min};
use regia_phys_core::linalg::Transform;
use regia_phys_core::{BodyDef, BodyType, DetMath, PinnedLibm, Shape, ShapeDef, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn points_apart(
    b: &[Vec3],
    offset: Vec3,
    use_radii: bool,
) -> regia_phys_core::narrow::distance::DistanceOutput {
    use regia_phys_core::narrow::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
    let a = [Vec3::ZERO];
    let input = DistanceInput {
        proxy_a: ShapeProxy::new(&a, 0.0),
        proxy_b: ShapeProxy::new(b, 0.0),
        transform: Transform::from_translation(offset),
        use_radii,
    };
    shape_distance(&input, &mut SimplexCache::default(), None)
}

#[test]
fn distance_to_an_edge_of_subnormal_squared_length_is_finite() {
    let edge = [Vec3::new(-1e-20, 1.0, 0.0), Vec3::new(1e-20, 1.0, 0.0)];
    let out = points_apart(&edge, Vec3::ZERO, false);
    assert!(out.point_a.is_finite() && out.point_b.is_finite(), "{out:?}");
    assert!((out.distance - 1.0).abs() < 1e-5, "{out:?}");
}

#[test]
fn distance_between_very_far_shapes_is_not_an_overlap() {
    let out = points_apart(&[Vec3::ZERO], Vec3::new(1e20, 0.0, 0.0), false);
    assert!((out.distance / 1e20 - 1.0).abs() < 1e-5, "{out:?}");
    assert!((out.normal - Vec3::X).length() < 1e-5, "{out:?}");
    let square = [
        Vec3::new(0.0, 1.0, 1.0),
        Vec3::new(0.0, -1.0, 1.0),
        Vec3::new(0.0, -1.0, -1.0),
        Vec3::new(0.0, 1.0, -1.0),
    ];
    let out = points_apart(&square, Vec3::new(-3e25, 4e25, 0.0), true);
    assert!((out.distance / 5e25 - 1.0).abs() < 1e-5, "{out:?}");
    assert!(
        (out.normal - Vec3::new(-0.6, 0.8, 0.0)).length() < 1e-5,
        "{out:?}"
    );
}

#[test]
fn distance_to_a_tiny_edge_or_triangle_is_not_an_overlap() {
    let edge = [Vec3::new(-5e-8, 1e-4, 0.0), Vec3::new(5e-8, 1e-4, 0.0)];
    let out = points_apart(&edge, Vec3::ZERO, false);
    assert!((out.distance - 1e-4).abs() < 1e-7, "{out:?}");
    assert!((out.normal - Vec3::Y).length() < 1e-3, "{out:?}");
    let triangle = [
        Vec3::new(-1e-5, 1e-3, -1e-5),
        Vec3::new(1e-5, 1e-3, -1e-5),
        Vec3::new(0.0, 1e-3, 1e-5),
    ];
    let out = points_apart(&triangle, Vec3::ZERO, false);
    assert!((out.distance - 1e-3).abs() < 1e-6, "{out:?}");
    assert!((out.normal - Vec3::Y).length() < 1e-2, "{out:?}");
    // A tiny shape that does hold the origin still overlaps.
    let across = [Vec3::new(-5e-8, 0.0, 0.0), Vec3::new(5e-8, 0.0, 0.0)];
    assert_eq!(points_apart(&across, Vec3::ZERO, false).distance, 0.0);
}

#[test]
fn closest_point_on_a_collapsed_triangle_is_finite() {
    use regia_phys_core::narrow::hull::Sphere;
    use regia_phys_core::narrow::manifold::LocalManifold;
    use regia_phys_core::narrow::triangle::{closest_point_on_triangle, collide_triangle_and_sphere};
    let (o, x, z) = (Vec3::ZERO, Vec3::X, Vec3::Z);
    for tri in [[o, o, z], [o, z, o], [z, o, o], [o, o, o], [o, x, x.scale(2.0)]] {
        for p in [
            Vec3::new(0.0, 0.5, 1.0),
            Vec3::new(0.5, 0.25, 0.0),
            Vec3::new(-1.0, 0.0, -1.0),
            o,
        ] {
            let near = closest_point_on_triangle(tri[0], tri[1], tri[2], p).point;
            assert!(near.is_finite(), "{tri:?} from {p:?}: {near:?}");
            // The closest point of a collapsed triangle is the closest one on its three edges.
            let on_edges = [(0, 1), (1, 2), (2, 0)].map(|(i, j)| {
                let (a, d) = (tri[i], tri[j] - tri[i]);
                let len2 = d.dot(d);
                let t = if len2 > 0.0 {
                    det_clamp((p - a).dot(d) / len2, 0.0, 1.0)
                } else {
                    0.0
                };
                (p - (a + d.scale(t))).length()
            });
            let best = on_edges.into_iter().fold(f32::INFINITY, det_min);
            assert!(
                ((p - near).length() - best).abs() < 1e-6,
                "{tri:?} from {p:?}: {near:?}"
            );
            let mut manifold = LocalManifold::default();
            collide_triangle_and_sphere(
                &mut manifold,
                4,
                &tri,
                &Sphere {
                    center: p,
                    radius: 0.5,
                },
            );
            assert_eq!(manifold.point_count, 0, "{tri:?} from {p:?}");
        }
    }
}

#[test]
fn a_triangle_clips_against_a_face_with_the_most_edges_a_hull_can_have() {
    use regia_phys_core::narrow::hull::Hull;
    use regia_phys_core::narrow::manifold::{LocalManifold, SatCache, SeparatingFeature};
    use regia_phys_core::narrow::triangle::collide_triangle_and_hull;
    // A pyramid on a 63-gon: 62 short edges on a 110 degree arc and one chord.
    let rim = 63u32;
    let mut points: Vec<Vec3> = (0..rim)
        .map(|i| {
            let angle = (110.0 * i as f32 / 62.0 - 55.0).to_radians();
            Vec3::new(10.0 * PinnedLibm.cos(angle), 0.0, -10.0 * PinnedLibm.sin(angle))
        })
        .collect();
    points.push(Vec3::new(8.0, 5.0, 0.0));
    let mut triangles: Vec<[u32; 3]> = (0..rim).map(|i| [i, (i + 1) % rim, rim]).collect();
    triangles.extend((1..rim - 1).map(|i| [0, i + 1, i]));
    let hull = Hull::from_triangles(&points, &triangles).expect("63-gon pyramid");
    assert!(hull.faces.len() >= 64, "faces {}", hull.faces.len());
    let base = hull
        .planes
        .iter()
        .position(|p| p.normal.y < -0.9)
        .expect("base face");
    // Corners of a triangle holding the whole face but its two arc ends: 63 sides and two cuts.
    let at = |degrees: f32, y: f32| {
        let a = degrees.to_radians();
        Vec3::new(19.9 * PinnedLibm.cos(a), y, 19.9 * PinnedLibm.sin(a))
    };
    let mut touched = 0;
    for turn in -2..=2 {
        let turn = 0.02 * turn as f32;
        let mut manifold = LocalManifold::default();
        // The last step's contact was on the base face.
        let mut cache = SatCache {
            separation: -0.005,
            kind: SeparatingFeature::FaceAxisB as u8,
            index_b: base as u8,
            ..SatCache::default()
        };
        collide_triangle_and_hull(
            &mut manifold,
            64,
            at(turn, 0.005),
            at(turn + 240.0, 0.005),
            at(turn + 120.0, 0.005),
            &hull,
            &mut cache,
            true,
        );
        touched += usize::from(manifold.point_count >= 3);
        for p in &manifold.points[..manifold.point_count] {
            assert!(p.point.is_finite() && p.separation.is_finite());
        }
    }
    assert!(touched > 0, "the triangle must meet the base face");
}

#[test]
fn a_crushed_beam_stops_at_the_crush_floor_and_reloads() {
    use regia_phys_core::node_beam::{BeamDef, FrameDef, NodeBeamFrame, NodeDef, SolverConfig, StepInput};
    use regia_phys_core::state::{DetReadLimits, from_bytes, to_bytes};
    let node = |x: f32, speed: f32, pinned: bool| NodeDef {
        position: Vec3::new(x, 0.0, 0.0),
        velocity: Vec3::new(speed, 0.0, 0.0),
        mass: 1.0,
        pinned,
    };
    let def = FrameDef {
        nodes: vec![node(0.0, 0.0, true), node(1.0, -30.0, false)],
        beams: vec![BeamDef {
            a: 0,
            b: 1,
            rest_length: 1.0,
            stiffness: 1.0e4,
            damping: 0.0,
            yield_strain: 0.0015,
            hardening: 0.0,
            break_strain: f32::INFINITY,
        }],
    };
    let config = SolverConfig {
        substeps: 1,
        iterations: 1,
    };
    let mut frame = NodeBeamFrame::new(&def, config).unwrap();
    frame.add_force(1, Vec3::new(-1.0e5, 0.0, 0.0)).unwrap();
    frame.step(&StepInput {
        dt: DT,
        gravity: Vec3::ZERO,
        planes: &[],
    });
    let rest = frame.beam(0).unwrap().rest_length;
    assert!(rest >= 0.25 - 1e-6, "rest length {rest}");
    let bytes = to_bytes(&frame).unwrap();
    assert!(from_bytes::<NodeBeamFrame>(&bytes, DetReadLimits::DEFAULT).is_ok());
}

#[test]
fn a_frame_past_the_anchor_range_stays_where_it_is() {
    use regia_phys_core::node_beam::{FrameDef, NodeBeamFrame, SolverConfig, StepInput};
    for x in [3.0e9f32, -3.0e9] {
        let mut def = FrameDef::default();
        def.add_node(Vec3::new(x, 0.0, 0.0), 1.0);
        let mut frame = NodeBeamFrame::new(&def, SolverConfig::default()).unwrap();
        for _ in 0..3 {
            frame.step(&StepInput {
                dt: DT,
                gravity: Vec3::ZERO,
                planes: &[],
            });
            let world = f64::from(frame.anchor()[0]) + f64::from(frame.positions()[0].x);
            assert!((world - f64::from(x)).abs() <= 64.0, "{x} became {world}");
        }
    }
}

#[test]
fn a_ground_march_whose_step_no_longer_advances_ends() {
    use regia_phys_core::query::closed_form::{GroundHitParams, ground_hit};
    use regia_phys_core::query::floor::{FloorQuery, FloorRule, FloorSample, GroundRule};
    /// No floor anywhere. It counts its queries so that a march that never ends fails.
    struct Void(std::cell::Cell<u32>);
    impl FloorQuery for Void {
        fn floor_under(&self, _xz: [f32; 2], _y: f32) -> Option<FloorSample> {
            self.0.set(self.0.get() + 1);
            assert!(self.0.get() < 1000, "the march does not end");
            None
        }
        fn raw_ground(&self, _xz: [f32; 2]) -> Option<FloorSample> {
            self.floor_under([0.0; 2], 0.0)
        }
        fn nearest_floor(&self, _xz: [f32; 2], _y: f32) -> Option<FloorSample> {
            None
        }
        fn rest_floor(&self, _xz: [f32; 2], _y: f32, _c: f32) -> Option<FloorSample> {
            None
        }
        fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
            None
        }
        fn layer_of_point(&self, _p: [f32; 3]) -> u32 {
            0
        }
    }
    let _ = FloorRule::TerrainOnly;
    for (first_t_m, step_m, range) in [
        (33_554_432.0, 2.0, 33_554_440.0),
        (2.0, 0.0, 50.0),
        (2.0, -1.0, 50.0),
    ] {
        let params = GroundHitParams {
            first_t_m,
            step_m,
            ..GroundHitParams::compat_fixture()
        };
        let floor = Void(std::cell::Cell::new(0));
        let out = ground_hit(
            &floor,
            GroundRule::RawGrid,
            [0.0, 10.0, 0.0],
            [1.0, 0.0, 0.0],
            range,
            &params,
        );
        assert!(!out.hit);
        assert_eq!(out.point, [range, 10.0, 0.0]);
    }
}

#[test]
fn a_very_long_sweep_through_a_bound_is_not_rejected() {
    use regia_phys_core::query::sphere_entry::swept_sphere_misses_bound;
    for reach in [2.0e20, 3.0e38] {
        assert!(!swept_sphere_misses_bound(
            Vec3::new(-10.0, 0.0, 0.0),
            Vec3::new(reach, 0.0, 0.0),
            0.0,
            Vec3::ZERO,
            1.0,
        ));
    }
}

#[test]
fn shortening_a_correction_to_nothing_forgets_it() {
    use regia_phys_core::smoothing::{CorrectionSmoother, SmoothingSettings};
    let at = |x: f32| Transform::from_translation(Vec3::new(x, 0.0, 0.0));
    let mut smoother = CorrectionSmoother::new(SmoothingSettings {
        blend_seconds: 0.0,
        ..SmoothingSettings::default()
    })
    .unwrap();
    smoother.correct_with_blend(1, at(0.6), at(0.0), 0.6);
    smoother.shorten(1, 1.0);
    assert_eq!(smoother.offset(1), Vec3::ZERO);
    assert_eq!(smoother.display(1, at(0.0)).p, Vec3::ZERO);
}

#[test]
fn a_linearly_locked_body_holds_its_joint_partner_on_every_worker_count() {
    use regia_phys_core::body::MotionLocks;
    use regia_phys_core::joint::DistanceJointDef;
    use regia_phys_core::{ExecConfig, Mode, StateHash};
    let run = |mode: Mode, workers: usize| {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        world.set_exec_config(ExecConfig {
            worker_count: workers,
            min_parallel_contacts: 1,
            ..ExecConfig::default()
        });
        let ball = |x: f32, y: f32| {
            BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, y, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.25)),
            )
        };
        let held = ball(0.0, 0.0);
        let a = world.create_body(&held).unwrap();
        world.set_motion_locks(
            a,
            MotionLocks {
                linear_x: true,
                linear_y: true,
                linear_z: true,
                ..MotionLocks::default()
            },
        );
        let b = world.create_body(&ball(0.0, -1.0)).unwrap();
        // Enough contacts for the solver to split its work.
        let floor = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -5.0, 0.0), floor))
            .unwrap();
        for i in 0..200 {
            world.create_body(&ball(10.0 + 2.0 * i as f32, -4.75)).unwrap();
        }
        let def = DistanceJointDef {
            length: 1.0,
            ..DistanceJointDef::default()
        };
        world.create_distance_joint(a, b, &def).unwrap();
        struct Threads;
        impl regia_phys_core::TaskExecutor for Threads {
            fn max_concurrency(&self) -> usize {
                4
            }
            fn run_workers(&self, workers: usize, f: &(dyn Fn(usize) + Sync)) {
                std::thread::scope(|scope| {
                    for worker in 1..workers.clamp(1, 4) {
                        scope.spawn(move || f(worker));
                    }
                    f(0);
                });
            }
        }
        for _ in 0..30 {
            world.step_with(DT, &Threads);
        }
        (world.position(a), world.position(b), world.state_hash())
    };
    let one = run(Mode::Fast, 1);
    let many = run(Mode::Fast, 4);
    assert_eq!(one.0, Vec3::ZERO);
    assert_eq!(many.0, Vec3::ZERO);
    assert_eq!(one, many);
}

#[test]
fn a_speed_whose_square_overflows_is_clamped_to_the_cap() {
    let mut world = World::new(WorldDef {
        gravity: Vec3::ZERO,
        ..WorldDef::default()
    });
    let mut def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::ZERO,
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
    );
    def.linear_velocity = Vec3::new(3.0e20, 0.0, -4.0e20);
    def.angular_velocity = Vec3::new(0.0, 1.0e20, 0.0);
    let id = world.create_body(&def).unwrap();
    def.position.z = 1.0e4;
    def.linear_velocity = Vec3::new(3.0e10, 0.0, -4.0e10);
    def.angular_velocity = Vec3::new(0.0, 1.0e10, 0.0);
    let plain = world.create_body(&def).unwrap();
    world.step(DT);
    let cap = world.def().max_linear_speed;
    let v = world.linear_velocity(id);
    assert!(
        (v - Vec3::new(0.6 * cap, 0.0, -0.8 * cap)).length() < 1e-3 * cap,
        "{v:?}"
    );
    let (w, limit) = (world.angular_velocity(id), world.angular_velocity(plain));
    assert!(limit.y > 0.0);
    assert!((w - limit).length() < 1e-3 * limit.y, "{w:?} against {limit:?}");
}

#[test]
fn elimination_reports_a_nan_pivot_as_singular() {
    use regia_phys_core::vehicle::drivetrain::gaussian_elimination;
    assert!(!gaussian_elimination(
        2,
        &mut [f32::NAN, 0.0, 0.0, 1.0],
        &mut [1.0, 2.0]
    ));
    assert!(!gaussian_elimination(
        2,
        &mut [1.0, 0.0, 0.0, f32::NAN],
        &mut [1.0, 2.0]
    ));
    assert!(gaussian_elimination(
        2,
        &mut [2.0, 0.0, 0.0, 1.0],
        &mut [1.0, 2.0]
    ));
}

#[test]
fn an_edge_axis_whose_root_search_runs_out_gives_way_to_a_fixed_axis() {
    use regia_phys_core::linalg::Quaternion;
    use regia_phys_core::narrow::distance::{ShapeProxy, Sweep, ToiInput, ToiState, time_of_impact};
    // Two crossing edges, so long that the separation is coarser than the search tolerance.
    let half = 25_635.883;
    let edge = [Vec3::new(-half, 0.0, 0.0), Vec3::new(half, 0.0, 0.0)];
    let turn = |x: f32, y: f32, z: f32, s: f32| Quaternion::new(Vec3::new(x, y, z), s);
    let out = time_of_impact(&ToiInput {
        proxy_a: ShapeProxy::new(&edge, 0.0),
        proxy_b: ShapeProxy::new(&edge, 0.0),
        sweep_a: Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::ZERO,
            c2: Vec3::ZERO,
            q1: turn(0.2173115, -0.24654424, -0.1957294, 0.92394894),
            q2: turn(0.17025806, 0.09636376, -0.2766059, 0.94085884),
        },
        sweep_b: Sweep {
            local_center: Vec3::ZERO,
            c1: Vec3::new(4241.753, -4601.9946, -1086.0222),
            c2: Vec3::new(-1741.5199, 5251.208, 2851.284),
            q1: turn(0.3975368, 0.09245389, -0.17989986, 0.89501554),
            q2: turn(-0.109927356, 0.2574855, -0.2801944, 0.9182093),
        },
        max_fraction: 1.0,
    });
    assert_eq!(out.state, ToiState::Hit, "{out:?}");
    assert!(out.distance < 0.01, "{out:?}");
}
