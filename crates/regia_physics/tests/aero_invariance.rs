// SPDX-License-Identifier: MPL-2.0
//! The shape of a body decides its air loads, not how the shape was put together (ADR-16960, ADR-17001).
//!
//! Seeded random bodies of 1 to 40 convex parts in random flows go through changes that must leave the
//! loads alone or change them in a known way. A failing case prints its seed and the smallest body that
//! still fails.
//!
//! A deviation is a share of the body's own reference load: the dynamic pressure at its fastest point on a
//! quarter of its outer area, which is the mean silhouette of a convex body. Torques are compared with that
//! force at half the body's diagonal.

#[path = "aero_invariance_shapes/mod.rs"]
mod shapes;
#[path = "aero_shell_support/mod.rs"]
mod support;

use regia_app::FixedTime;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::prelude::*;
use regia_physics::aero::shell::{AeroShell, ShellCache, ShellLoads, ShellSource, shell_loads};
use regia_physics::aero::shell_body::{
    AeroShapes, AeroShellBody, AeroShellState, ShellShape, drive_shell_bodies,
};
use regia_physics::aero::{AeroEnvironment, Kinematics, isa_density};
use regia_physics::{BodyDescriptor, ColliderDescriptor, PhysicsWorld};

use shapes::{Body, Solid, between, pick, split};
use support::Random;

/// Cases per check in the default run.
const CASES: u64 = 48;
/// The first seed of the long run, away from the default run's seeds.
const LONG_RUN_SEED: u64 = 1_000_000;
/// Cases per check in the long run.
const LONG_RUN_CASES: u64 = 1500;

/// How a body moves through the air.
#[derive(Debug, Clone, Copy)]
struct Flow {
    motion: Kinematics,
    air: AeroEnvironment,
    /// Center of mass in the body's frame.
    center_of_mass: Vec3,
}

impl Flow {
    fn random(random: &mut Random, body: &Body) -> Self {
        let (low, high) = body.bounds();
        let rotation = random.rotation();
        let speed = between(random, 5.0, 80.0);
        // Half of the flows come nearly along an axis of the body, where thin parts carry attached flow.
        let direction = if pick(random, 2) == 0 {
            Vec3::AXES[pick(random, 3)] + random.vector() * 0.25
        } else {
            random.vector()
        };
        let turning = random.vector() * (0.3 * speed / (high - low).length());
        Self {
            motion: support::moving(
                rotation,
                rotation * (direction.normalize_or(Vec3::Z) * speed),
                rotation * turning,
            ),
            air: AeroEnvironment {
                wind: random.vector() * 6.0,
                ..AeroEnvironment::default()
            },
            center_of_mass: (low + high) * 0.5 + random.vector() * (high - low) * 0.2,
        }
    }

    fn loads(&self, shell: &AeroShell) -> ShellLoads {
        shell_loads(shell, &self.motion, &self.air, self.center_of_mass)
    }
}

/// How far two loads are apart, as shares of the reference load.
#[derive(Debug, Clone, Copy, Default)]
struct Deviation {
    force: f32,
    torque: f32,
}

impl Deviation {
    fn between(body: &Body, flow: &Flow, shell: &AeroShell, got: ShellLoads, want: ShellLoads) -> Self {
        let (low, high) = body.bounds();
        let reach = 0.5 * (high - low).length();
        let speed = (flow.motion.linear_velocity - flow.air.wind).length()
            + flow.motion.angular_velocity.length() * reach;
        let force = 0.5 * isa_density(0.0) * speed * speed * shell.area() * 0.25;
        Self {
            force: (got.force - want.force).length() / force,
            torque: (got.torque - want.torque).length() / (force * reach),
        }
    }

    fn within(self, bound: Self) -> bool {
        self.force <= bound.force && self.torque <= bound.torque
    }
}

/// A change that must not matter: the deviation it causes on a body in a flow.
type Measure<'a> = &'a (dyn Fn(&Body, &Flow) -> Deviation + Sync);

fn case(seed: u64) -> (Body, Flow) {
    let mut random = Random(seed);
    // Every fourth body is a single part, where a cut or a cavity weighs most.
    let count = if seed.is_multiple_of(4) {
        1
    } else {
        1 + pick(&mut random, 40)
    };
    let body = Body::random(&mut random, count);
    let flow = Flow::random(&mut random, &body);
    (body, flow)
}

/// Removes parts for as long as the rest still breaks the bound.
fn shrink(mut body: Body, flow: &Flow, bound: Deviation, measure: Measure) -> Body {
    let mut chunk = body.parts.len().div_ceil(2);
    loop {
        let mut start = 0;
        while start < body.parts.len() && body.parts.len() > 1 {
            let mut smaller = body.clone();
            let end = (start + chunk).min(smaller.parts.len());
            smaller.parts.drain(start..end);
            if !smaller.parts.is_empty() && !measure(&smaller, flow).within(bound) {
                body = smaller;
            } else {
                start = end;
            }
        }
        if chunk == 1 {
            return body;
        }
        chunk = chunk.div_ceil(2);
    }
}

/// Measures every seed. The error names each seed over the bound and shows the smallest body that still
/// fails for the worst of them.
fn examine(
    name: &str,
    seeds: std::ops::Range<u64>,
    bound: Deviation,
    measure: Measure,
) -> Result<(), String> {
    let mut most = Deviation::default();
    let mut failed: Vec<(u64, Deviation)> = Vec::new();
    let count = seeds.end - seeds.start;
    for seed in seeds {
        let (body, flow) = case(seed);
        let found = measure(&body, &flow);
        most.force = most.force.max(found.force);
        most.torque = most.torque.max(found.torque);
        if !found.within(bound) {
            failed.push((seed, found));
        }
    }
    println!(
        "{name}: {count} cases, largest deviation force {:.3e} torque {:.3e}, over the bound {}",
        most.force,
        most.torque,
        failed.len()
    );
    let Some((seed, found)) = failed
        .iter()
        .max_by(|a, b| (a.1.force + a.1.torque).total_cmp(&(b.1.force + b.1.torque)))
    else {
        return Ok(());
    };
    let (body, flow) = case(*seed);
    let small = shrink(body, &flow, bound, measure);
    let seeds: Vec<u64> = failed.iter().map(|(seed, _)| *seed).collect();
    Err(format!(
        "{name}: {} of {count} cases are over {bound:?}: seeds {seeds:?}\nworst seed {seed}: {found:?}\n\
         smallest body that still fails, {:?}, in {flow:?}:\n{}",
        failed.len(),
        measure(&small, &flow),
        small.describe()
    ))
}

fn hold(name: &str, bound: Deviation, measure: Measure) {
    if let Err(report) = examine(name, 0..CASES, bound, measure) {
        panic!("{report}");
    }
}

fn scan(source: &ShellSource) -> AeroShell {
    AeroShell::scan(source).expect("scan")
}

// ---------------------------------------------------------------------------
// The changes
// ---------------------------------------------------------------------------

/// Every part cut into up to four touching pieces.
fn split_source(body: &Body) -> ShellSource {
    let mut source = ShellSource::new();
    for part in &body.parts {
        let mut random = Random(part.salt);
        let cuts = 1 + pick(&mut random, 3);
        for piece in split(&part.solid, &mut random, cuts) {
            piece.add_to(&mut source);
        }
    }
    source
}

fn split_deviation(body: &Body, flow: &Flow) -> Deviation {
    let whole = scan(&body.source());
    let cut = scan(&split_source(body));
    Deviation::between(body, flow, &whole, flow.loads(&cut), flow.loads(&whole))
}

fn hollow_deviation(body: &Body, flow: &Flow) -> Deviation {
    let mut source = ShellSource::new();
    for part in &body.parts {
        let share = between(&mut Random(part.salt), 0.2, 0.9);
        part.solid.add_hollow_to(share, &mut source);
    }
    let solid = scan(&body.source());
    let hollow = scan(&source);
    Deviation::between(body, flow, &solid, flow.loads(&hollow), flow.loads(&solid))
}

/// The body turned in its own frame, scanned again, in the same flow.
fn turned_deviation(body: &Body, flow: &Flow) -> Deviation {
    let turn = Random(body.parts[0].salt).rotation();
    let turned = body.moved(|p| turn * p, false);
    // The turned body takes the same place in the world, so world loads must agree as they are.
    let turned_flow = Flow {
        motion: Kinematics {
            rotation: (flow.motion.rotation * turn.conjugate()).normalize(),
            ..flow.motion
        },
        center_of_mass: turn * flow.center_of_mass,
        ..*flow
    };
    let (shell, turned) = (scan(&body.source()), scan(&turned.source()));
    Deviation::between(body, flow, &shell, turned_flow.loads(&turned), flow.loads(&shell))
}

/// A vector in a mirror across the plane x = 0.
fn mirrored(v: Vec3) -> Vec3 {
    Vec3::new(-v.x, v.y, v.z)
}

/// A turn rate or torque in the same mirror: these follow the right-hand rule, which a mirror reverses.
fn mirrored_turn(v: Vec3) -> Vec3 {
    -mirrored(v)
}

fn mirror_deviation(body: &Body, flow: &Flow) -> Deviation {
    let r = flow.motion.rotation;
    let reflected = Flow {
        motion: Kinematics {
            center_of_mass: mirrored(flow.motion.center_of_mass),
            rotation: Quat::from_xyzw(r.x, -r.y, -r.z, r.w),
            linear_velocity: mirrored(flow.motion.linear_velocity),
            angular_velocity: mirrored_turn(flow.motion.angular_velocity),
        },
        air: AeroEnvironment {
            wind: mirrored(flow.air.wind),
            ..flow.air
        },
        center_of_mass: mirrored(flow.center_of_mass),
    };
    let (shell, twin) = (scan(&body.source()), scan(&body.moved(mirrored, true).source()));
    let (loads, seen) = (flow.loads(&shell), reflected.loads(&twin));
    let back = ShellLoads {
        force: mirrored(seen.force),
        torque: mirrored_turn(seen.torque),
    };
    Deviation::between(body, flow, &shell, back, loads)
}

/// The body `scale` times as large in the same air speed, its turn rate slowed so that every point keeps
/// its speed.
fn scale_deviation(body: &Body, flow: &Flow, scale: f32) -> Deviation {
    let grown_flow = Flow {
        motion: Kinematics {
            angular_velocity: flow.motion.angular_velocity / scale,
            ..flow.motion
        },
        center_of_mass: flow.center_of_mass * scale,
        ..*flow
    };
    let (shell, grown) = (
        scan(&body.source()),
        scan(&body.moved(|p| p * scale, false).source()),
    );
    let seen = grown_flow.loads(&grown);
    let back = ShellLoads {
        force: seen.force / (scale * scale),
        torque: seen.torque / (scale * scale * scale),
    };
    Deviation::between(body, flow, &shell, back, flow.loads(&shell))
}

/// The same triangles handed over in another order, in other groups and from other corners.
fn order_deviation(body: &Body, flow: &Flow) -> Deviation {
    let mut random = Random(body.parts[0].salt);
    let mut shuffled: Vec<&Solid> = body.parts.iter().map(|part| &part.solid).collect();
    for i in (1..shuffled.len()).rev() {
        shuffled.swap(i, pick(&mut random, i + 1));
    }
    let mut source = ShellSource::new();
    let mut rest = shuffled.as_slice();
    while !rest.is_empty() {
        let (group, others) = rest.split_at(1 + pick(&mut random, rest.len()));
        let (mut points, mut corners) = (Vec::new(), Vec::new());
        for solid in group {
            let first = points.len() as u32;
            points.extend(&solid.points);
            for triangle in solid.triangles().as_chunks::<3>().0 {
                let mut triangle = triangle.map(|i| i + first);
                triangle.rotate_left(pick(&mut random, 3));
                corners.insert(pick(&mut random, corners.len() + 1), triangle);
            }
        }
        source
            .add_triangles(&points, corners.as_flattened())
            .expect("closed parts");
        rest = others;
    }
    let (shell, other) = (scan(&body.source()), scan(&source));
    if shell.digest() != other.digest() {
        return Deviation {
            force: f32::INFINITY,
            torque: f32::INFINITY,
        };
    }
    Deviation::between(body, flow, &shell, flow.loads(&other), flow.loads(&shell))
}

/// Body, air and motion turned together in the world: the loads turn with them.
fn world_turn_deviation(body: &Body, flow: &Flow) -> Deviation {
    let turn = Random(body.parts[0].salt ^ 1).rotation();
    let turned = Flow {
        motion: Kinematics {
            center_of_mass: flow.motion.center_of_mass,
            rotation: (turn * flow.motion.rotation).normalize(),
            linear_velocity: turn * flow.motion.linear_velocity,
            angular_velocity: turn * flow.motion.angular_velocity,
        },
        air: AeroEnvironment {
            wind: turn * flow.air.wind,
            ..flow.air
        },
        ..*flow
    };
    let shell = scan(&body.source());
    let (loads, seen) = (flow.loads(&shell), turned.loads(&shell));
    let back = ShellLoads {
        force: turn.conjugate() * seen.force,
        torque: turn.conjugate() * seen.torque,
    };
    Deviation::between(body, flow, &shell, back, loads)
}

// ---------------------------------------------------------------------------
// The bounds
// ---------------------------------------------------------------------------

// Shares of the reference load. `EXACT` holds where a check hands the scan the same triangles, which it
// sorts before use, and where it scales a body by a power of two, which rounds nothing.
//
// The others are targets that were set before any run. ADR-17001 holds what the scan measures against them.
// - A cut, a cavity and a mirror keep the lattice, so what is left is the rounding of the new corners and
//   the choice between triangles of one face. Both move single samples, each a small part of the surface.
// - Scale rounds every corner again, as a mirror does.
// - A turn of the body within its own axes lays the lattice differently over every slanted face, so the
//   whole sampling error shows. The choice of thin sections follows the lattice too, and that moves the
//   load of some bodies past the bound: the check is red for them until the sections come from the shape.
// - A turn in the world leaves the shell alone and rounds only the flow and the sums.
const EXACT: Deviation = Deviation {
    force: 0.0,
    torque: 0.0,
};
const SPLIT: Deviation = Deviation {
    force: 1e-3,
    torque: 1e-3,
};
const HOLLOW: Deviation = SPLIT;
const TURNED: Deviation = Deviation {
    force: 0.05,
    torque: 0.05,
};
const MIRROR: Deviation = SPLIT;
const SCALE: Deviation = SPLIT;
const WORLD_TURN: Deviation = Deviation {
    force: 1e-5,
    torque: 1e-5,
};

#[test]
fn split_parts_keep_force_and_torque() {
    hold("split", SPLIT, &split_deviation);
}

#[test]
fn hollow_equals_solid() {
    hold("hollow", HOLLOW, &hollow_deviation);
}

/// Six touching wall plates around a cavity fly as the full box; without the wall that meets the air, the
/// cavity's inside is outer surface too.
#[test]
fn a_box_of_walls_is_a_full_box_until_it_opens() {
    let size = Vec3::new(2.0, 1.0, 3.0);
    let wall = 0.05;
    let (outer, inner) = (size * 0.5, size * 0.5 - Vec3::splat(wall));
    let walls = |count: usize| {
        let mut source = ShellSource::new();
        // Top and bottom cover the whole box, the sides fit between them, the ends between the sides.
        for (center, half) in [
            (
                Vec3::Y * (outer.y - wall * 0.5),
                Vec3::new(outer.x, wall * 0.5, outer.z),
            ),
            (
                Vec3::NEG_Y * (outer.y - wall * 0.5),
                Vec3::new(outer.x, wall * 0.5, outer.z),
            ),
            (
                Vec3::X * (outer.x - wall * 0.5),
                Vec3::new(wall * 0.5, inner.y, outer.z),
            ),
            (
                Vec3::NEG_X * (outer.x - wall * 0.5),
                Vec3::new(wall * 0.5, inner.y, outer.z),
            ),
            (
                Vec3::Z * (outer.z - wall * 0.5),
                Vec3::new(inner.x, inner.y, wall * 0.5),
            ),
            (
                Vec3::NEG_Z * (outer.z - wall * 0.5),
                Vec3::new(inner.x, inner.y, wall * 0.5),
            ),
        ]
        .into_iter()
        .take(count)
        {
            source.add_box(center, half, Quat::IDENTITY).expect("wall");
        }
        scan(&source)
    };
    let full = Body {
        parts: vec![shapes::Part {
            kind: "box",
            solid: Solid::cuboid(outer),
            salt: 0,
        }],
    };
    let shell = scan(&full.source());
    for seed in 0..16 {
        let flow = Flow::random(&mut Random(seed), &full);
        let found = Deviation::between(&full, &flow, &shell, flow.loads(&walls(6)), flow.loads(&shell));
        assert!(found.within(HOLLOW), "seed {seed}: {found:?}");
    }
    let open = walls(5);
    let lining = 2.0 * inner.z * 2.0 * 2.0 * (inner.x + inner.y);
    assert!(
        open.area() > shell.area() + 0.4 * lining,
        "{} m² closed, {} m² open",
        shell.area(),
        open.area()
    );
}

#[test]
fn part_order_is_irrelevant() {
    hold("part order", EXACT, &order_deviation);
}

#[test]
fn rigid_motion_turns_the_load() {
    hold("turned in the world", WORLD_TURN, &world_turn_deviation);
    hold("turned and scanned again", TURNED, &turned_deviation);
}

#[test]
fn mirror_gives_mirrored_load() {
    hold("mirror", MIRROR, &mirror_deviation);
}

#[test]
fn force_scales_with_area() {
    // Powers of two change no digit of any coordinate, so the scan takes the same steps.
    hold("scale 2", EXACT, &|body, flow| scale_deviation(body, flow, 2.0));
    hold("scale 1/8", EXACT, &|body, flow| {
        scale_deviation(body, flow, 0.125)
    });
    hold("any scale", SCALE, &|body, flow| {
        let scale = between(&mut Random(body.parts[0].salt), 0.2, 9.0);
        scale_deviation(body, flow, scale)
    });
}

/// Force on the body and the change of its velocities over one step without gravity.
fn step_with_density(body: &Body, flow: &Flow, density: f32) -> (ShellLoads, Vec3, Vec3) {
    let mut world = World::new();
    world.insert_resource(FixedTime::default());
    world.insert_resource(PhysicsWorld::default());
    world.insert_resource(ShellCache::default());
    world.insert_resource(flow.air);
    let mut shapes = AeroShapes::default();
    shapes.insert("body", body.source());
    world.insert_resource(shapes);
    let handle = {
        let mut physics = world.resource_mut::<PhysicsWorld>();
        let handle = physics.spawn_body(
            &BodyDescriptor::dynamic()
                .with_rotation(flow.motion.rotation)
                .with_linear_velocity(flow.motion.linear_velocity),
        );
        // The mass comes from a cube of its own; the outer shape is the body's.
        physics.spawn_collider(
            &ColliderDescriptor::cuboid(0.5, 0.5, 0.5).with_density(density),
            Some(handle),
        );
        handle
    };
    let shell = AeroShellBody {
        shape: ShellShape::Named("body".into()),
        ..AeroShellBody::default()
    };
    let entity = world.spawn((handle, shell)).id();
    world.run_system_once(drive_shell_bodies).expect("drive");
    let state = world.get::<AeroShellState>(entity).expect("state");
    assert_eq!(state.last_error(), None);
    let loads = *state.loads();
    let mut physics = world.resource_mut::<PhysicsWorld>();
    let before = physics.body_velocity(handle).expect("body");
    physics.step_simulation(Vec3::ZERO, 1.0 / 60.0);
    let after = physics.body_velocity(handle).expect("body");
    (loads, after.0 - before.0, after.1 - before.1)
}

#[test]
fn material_changes_mass_only() {
    for seed in 0..CASES / 2 {
        let (body, mut flow) = case(seed);
        flow.motion.angular_velocity = Vec3::ZERO;
        let ratio = between(&mut Random(body.parts[0].salt), 2.0, 12.0);
        // Light enough that a step changes the velocity by several m/s.
        let light = scan(&body.source()).area() * flow.motion.linear_velocity.length() * 0.1;
        let (loads, speed, turn) = step_with_density(&body, &flow, light);
        let (heavy_loads, heavy_speed, heavy_turn) = step_with_density(&body, &flow, light * ratio);
        assert_eq!(loads, heavy_loads, "seed {seed}: the density changed the load");
        // A velocity near 100 m/s is rounded to about 1e-5 m/s, times the ratio.
        let error = (speed - heavy_speed * ratio).length();
        assert!(
            error < 1e-3 * speed.length() + 2e-4,
            "seed {seed}: {speed} against {heavy_speed} × {ratio}"
        );
        let error = (turn - heavy_turn * ratio).length();
        assert!(
            error < 1e-3 * turn.length() + 2e-4,
            "seed {seed}: {turn} against {heavy_turn} × {ratio}"
        );
        assert!(speed.length() > 0.0, "seed {seed}: no load");
    }
}

/// The loads of a body whose parts are each scanned alone, so that surfaces buried between touching parts
/// count as outer surface.
fn loads_with_buried_faces<'a>(solids: impl Iterator<Item = &'a Solid>, flow: &Flow) -> ShellLoads {
    let mut sum = ShellLoads::default();
    for solid in solids {
        let mut source = ShellSource::new();
        solid.add_to(&mut source);
        let loads = flow.loads(&scan(&source));
        sum.force += loads.force;
        sum.torque += loads.torque;
    }
    sum
}

/// The split check catches a scan that counts buried faces, names the seed and reduces the body to the one
/// part it takes to see the error.
#[test]
fn a_scan_that_counts_buried_faces_fails_the_split_check() {
    let measure = |body: &Body, flow: &Flow| {
        let whole = loads_with_buried_faces(body.parts.iter().map(|part| &part.solid), flow);
        let pieces: Vec<Solid> = body
            .parts
            .iter()
            .flat_map(|part| {
                let mut random = Random(part.salt);
                let cuts = 1 + pick(&mut random, 3);
                split(&part.solid, &mut random, cuts)
            })
            .collect();
        let cut = loads_with_buried_faces(pieces.iter(), flow);
        Deviation::between(body, flow, &scan(&body.source()), cut, whole)
    };
    let report = examine("buried faces", 0..8, SPLIT, &measure).expect_err("an error the suite must see");
    assert!(report.contains("worst seed"), "{report}");
    let parts = report.lines().filter(|line| line.starts_with("  ")).count();
    assert_eq!(parts, 1, "{report}");
}

/// Every check over many more bodies. Run it after a change to the scan:
/// `cargo test --release -p regia_physics --test aero_invariance -- --ignored --nocapture`.
#[test]
#[ignore = "a long run over thousands of bodies"]
fn long_run() {
    let seeds = LONG_RUN_SEED..LONG_RUN_SEED + LONG_RUN_CASES;
    let checks: [(&str, Deviation, Measure); 6] = [
        ("split", SPLIT, &split_deviation),
        ("hollow", HOLLOW, &hollow_deviation),
        ("part order", EXACT, &order_deviation),
        ("turned and scanned again", TURNED, &turned_deviation),
        ("mirror", MIRROR, &mirror_deviation),
        ("scale 3", SCALE, &|body, flow| scale_deviation(body, flow, 3.0)),
    ];
    let reports: Vec<String> = std::thread::scope(|scope| {
        let runs = checks.map(|(name, bound, measure)| {
            let seeds = seeds.clone();
            scope.spawn(move || examine(name, seeds, bound, measure).err())
        });
        runs.into_iter()
            .filter_map(|run| run.join().expect("a finished check"))
            .collect()
    });
    assert!(reports.is_empty(), "{}", reports.join("\n"));
}
