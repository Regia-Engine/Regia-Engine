// SPDX-License-Identifier: MPL-2.0
//! Rest accuracy in awake piles with a known geometric height and different load paths.

#[path = "support/threads.rs"]
mod threads;

use regia_phys_core::constants::LINEAR_SLOP;
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::hash::{Mix, STATE_HASH_TAG};
use regia_phys_core::solver::schedule::SubstepMultiplier;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, ExecConfig, Mode, PinnedLibm, Quaternion, Shape, ShapeDef, SimdWidth,
    StateHash, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;
const UNIT: Vec3 = Vec3::new(0.5, 0.5, 0.5);

struct Pile {
    world: World,
    floor: BodyId,
    tops: Vec<(BodyId, f32)>,
}

impl Pile {
    fn new(mode: Mode, hertz: f32) -> Self {
        threads::register();
        let mut world = World::new(WorldDef {
            mode,
            contact_hertz: hertz,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let floor = world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::new(0.0, -0.5, 0.0),
                ShapeDef::new(Shape::cuboid(30.0, 0.5, 30.0)),
            ))
            .expect("floor");
        Self {
            world,
            floor,
            tops: Vec::new(),
        }
    }

    fn cuboid(&mut self, at: Vec3, half: Vec3, kg: f32) -> BodyId {
        self.rotated_cuboid(at, half, kg, 0.0)
    }

    fn rotated_cuboid(&mut self, at: Vec3, half: Vec3, kg: f32, yaw: f32) -> BodyId {
        let mut shape = ShapeDef::new(Shape::cuboid(half.x, half.y, half.z));
        shape.density = kg / (8.0 * half.x * half.y * half.z);
        shape.material.friction = 0.6;
        let mut body = BodyDef::new(BodyType::Dynamic, at, shape);
        body.rotation = Quaternion::from_axis_angle(Vec3::Y, yaw, &PinnedLibm);
        self.world.create_body(&body).expect("body")
    }

    fn settle(&mut self, steps: usize) {
        for _ in 0..steps {
            self.world.step(DT);
        }
    }

    fn errors(&self) -> (f32, f32) {
        let mut deepest = 0.0;
        let mut point_count = 0;
        for contact in self.world.contacts().filter(|c| c.touching) {
            for m in contact.manifolds {
                for p in m.points() {
                    point_count += 1;
                    assert!(p.separation.is_finite());
                    deepest = det_max(deepest, -p.separation);
                }
            }
        }
        assert!(point_count > 0, "a settled pile must have contacts");
        assert!(!self.tops.is_empty(), "the fixture must have a summit");
        let mut height_error = 0.0;
        for &(id, design_y) in &self.tops {
            let y = self.world.position(id).y;
            assert!(y.is_finite());
            height_error = det_max(height_error, (y - design_y).abs());
            let Shape::Hull(hull) = self.world.shape(id) else {
                panic!("the pile summits are cuboids");
            };
            let q = self.world.rotation(id);
            let actual_top = hull
                .points
                .iter()
                .map(|&v| y + q.rotate(v).y)
                .fold(f32::NEG_INFINITY, det_max);
            let design_top = design_y + hull.aabb.upper.y;
            height_error = det_max(height_error, (actual_top - design_top).abs());
        }
        (deepest, height_error)
    }
}

#[derive(Debug, Clone, Copy)]
enum Layout {
    Columns(usize),
    Pyramid,
    Heap,
    Beam,
    Heavy(usize),
    FourSupports,
    Landing,
    Incline,
}

fn scene(layout: Layout, mode: Mode, hertz: f32) -> Pile {
    let mut pile = Pile::new(mode, hertz);
    match layout {
        Layout::Columns(count) => {
            for k in 0..count {
                for i in 0..20 {
                    let y = 0.5 + i as f32;
                    let id = pile.cuboid(Vec3::new(k as f32 * 2.0, y, 0.0), UNIT, 1000.0);
                    if i == 19 {
                        pile.tops.push((id, y));
                    }
                }
            }
        }
        Layout::Pyramid => {
            for layer in 0..10 {
                for x in 0..10 - layer {
                    let at = Vec3::new(
                        (x as f32 - 0.5 * (9 - layer) as f32) * 1.16,
                        layer as f32 + 0.5,
                        0.0,
                    );
                    let id = pile.cuboid(at, UNIT, 1000.0);
                    if layer == 9 {
                        pile.tops.push((id, at.y));
                    }
                }
            }
        }
        Layout::Heap => {
            // Start from a loose-packed, irregular footprint. The overlapping courses have
            // unequal contact patches, load paths on both horizontal axes and three summit blocks.
            for (layer, count) in [68, 53, 39, 25, 12, 3].into_iter().enumerate() {
                let side = 9 - layer;
                let mut sites: Vec<_> = (0..side).flat_map(|x| (0..side).map(move |z| (x, z))).collect();
                sites.sort_by_key(|&(x, z)| {
                    let dx = 2 * x as i32 - (side as i32 - 1);
                    let dz = 2 * z as i32 - (side as i32 - 1);
                    3 * (dx * dx + dz * dz) + ((x * 73 + z * 37 + layer * 7) % 29) as i32
                });
                for (x, z) in sites.into_iter().take(count) {
                    let offset = |i| (i as f32 - 0.5 * (side - 1) as f32) * 1.24;
                    let jitter = |seed: usize| ((seed % 17) as f32 - 8.0) * 0.005;
                    let at = Vec3::new(
                        offset(x) + jitter(x * 73 + z * 37 + layer * 7),
                        layer as f32 + 0.5,
                        offset(z) + jitter(x * 29 + z * 83 + layer * 11),
                    );
                    let yaw = jitter(x * 31 + z * 19 + layer) * 3.0;
                    let id = pile.rotated_cuboid(at, UNIT, 1000.0, yaw);
                    if layer == 5 {
                        pile.tops.push((id, at.y));
                    }
                }
            }
        }
        Layout::Beam => {
            for x in [-1.0, 1.0] {
                pile.cuboid(Vec3::new(x, 0.5, 0.0), UNIT, 1000.0);
            }
            let id = pile.cuboid(Vec3::new(0.1, 1.25, 0.0), Vec3::new(1.6, 0.25, 0.4), 1000.0);
            pile.tops.push((id, 1.25));
        }
        Layout::Landing => {
            for layer in 0..6 {
                let y = layer as f32 + 0.5;
                let body = pile.cuboid(Vec3::new(0.0, y + 0.03, 0.0), UNIT, 1000.0);
                if layer == 5 {
                    pile.tops.push((body, y));
                }
            }
        }
        Layout::Incline => {
            let rotation = Quaternion::from_axis_angle(Vec3::Z, 0.05, &PinnedLibm);
            let normal = rotation.rotate(Vec3::Y);
            let pose = |height| regia_phys_core::linalg::Transform {
                p: normal.scale(height),
                q: rotation,
            };
            pile.world.set_transform(pile.floor, pose(-0.5));
            for layer in 0..6 {
                let at = pose(layer as f32 + 0.5);
                let body = pile.cuboid(at.p, Vec3::new(1.5, 0.5, 1.5), 1000.0);
                pile.world.set_transform(body, at);
                if layer == 5 {
                    pile.tops.push((body, at.p.y));
                }
            }
        }
        Layout::FourSupports => {
            for x in [-0.32, 0.32] {
                for z in [-0.32, 0.32] {
                    pile.cuboid(Vec3::new(x, 0.5, z), Vec3::new(0.16, 0.5, 0.16), 10.0);
                }
            }
            let id = pile.cuboid(Vec3::new(0.0, 1.5, 0.0), UNIT, 1000.0);
            pile.tops.push((id, 1.5));
        }
        Layout::Heavy(count) => {
            for k in 0..count {
                pile.cuboid(Vec3::new(0.0, k as f32 + 0.5, 0.0), UNIT, 10.0);
            }
            let y = count as f32 + 0.5;
            let id = pile.cuboid(Vec3::new(0.0, y, 0.0), UNIT, 1000.0);
            pile.tops.push((id, y));
        }
    }
    pile
}

fn bounded(layouts: &[Layout]) {
    let mut passed = true;
    for &layout in layouts {
        let mut pile = scene(layout, Mode::Strict, 30.0);
        pile.settle(3600);
        let (depth, height) = pile.errors();
        println!("{layout:?}: deepest {depth:.8} m, top height error {height:.8} m");
        passed &= depth <= LINEAR_SLOP + 0.001 && height <= 0.002;
    }
    assert!(
        passed,
        "a pile exceeded its 1 mm slop allowance or 2 mm height error"
    );
}

#[test]
fn rest_sink_is_bounded_for_every_pile_shape() {
    bounded(&[
        Layout::Columns(1),
        Layout::Columns(3),
        Layout::Pyramid,
        Layout::Heap,
        Layout::Beam,
    ]);
}

#[test]
fn heavy_on_light_stack_rests() {
    bounded(&[Layout::Heavy(1), Layout::Heavy(4), Layout::FourSupports]);
}

/// All six boxes fall together before the first load-bearing contact exists.
#[test]
fn a_column_acquires_support_after_landing() {
    let mut pile = scene(Layout::Landing, Mode::Strict, 30.0);
    pile.settle(3600);
    let (depth, height) = pile.errors();
    assert!(
        depth <= LINEAR_SLOP + 0.001 && height <= 0.002,
        "after landing, deepest overlap {depth} m and top height error {height} m"
    );
}

/// The friction force on the incline adds a moment about the resting body's center.
#[test]
fn a_stack_on_an_incline_reaches_static_equilibrium() {
    let mut pile = scene(Layout::Incline, Mode::Strict, 30.0);
    let top = pile.tops[0].0;
    let normal = pile.world.rotation(pile.floor).rotate(Vec3::Y);
    pile.settle(3600);
    let at = pile.world.position(top);
    let height_error = (at.dot(normal) - 5.5).abs();
    let speed = pile.world.linear_velocity(top).length();
    pile.settle(300);
    let drift = (pile.world.position(top) - at).length();
    println!("incline: summit error {height_error} m, speed {speed} m/s, drift over 300 steps {drift} m");
    assert!(height_error <= 0.002 && speed <= 0.001 && drift <= 0.001);
}

fn kinetic(world: &World, id: BodyId) -> f32 {
    let w = world.angular_velocity(id);
    0.5 * (world.mass(id) * world.linear_velocity(id).length_squared()
        + w.dot(world.world_inertia(id).mul_v(w)))
}

#[test]
fn rest_bias_is_continuous_in_load() {
    let mut pile = Pile::new(Mode::Strict, 30.0);
    let mut ids = vec![];
    let mut previous = None;
    let mut worst = 0.0;
    for n in 0..20 {
        let y = ids.last().map_or(0.5, |&id| pile.world.position(id).y + 1.0);
        ids.push(pile.cuboid(Vec3::new(0.0, y, 0.0), UNIT, 1000.0));
        pile.settle(3600);
        let separation = pile
            .world
            .manifold(pile.floor, ids[0])
            .expect("floor contact")
            .points()
            .iter()
            .map(|p| p.separation)
            .fold(f32::INFINITY, det_min);
        if let Some(before) = previous {
            worst = det_max(worst, f32::abs(separation - before));
        }
        previous = Some(separation);
        println!("load {} bottom separation {separation:.8} m", n + 1);
    }
    while ids.len() > 1 {
        assert!(pile.world.destroy_body(ids.pop().expect("top")));
        for step in 1..=60 {
            let before: Vec<_> = ids
                .iter()
                .map(|&id| (pile.world.center_of_mass(id), kinetic(&pile.world, id)))
                .collect();
            pile.settle(1);
            for (&id, (p, ke)) in ids.iter().zip(before) {
                let dp = pile.world.center_of_mass(id) - p;
                let work = pile.world.mass(id) * pile.world.def().gravity.dot(dp);
                let gain = kinetic(&pile.world, id) - ke;
                assert!(
                    gain <= det_max(0.0, work),
                    "{} boxes, step {step}, body {id:?}: unloading added {gain:e} J, gravity work {work:e} J",
                    ids.len()
                );
            }
        }
    }
    assert!(worst <= 0.0001, "bottom contact changed {worst:.8} m");
}

fn measured_column(multiplier: SubstepMultiplier) {
    let mut pile = scene(Layout::Columns(1), Mode::Strict, 120.0);
    pile.world
        .set_body_substep_multiplier(pile.tops[0].0, multiplier)
        .expect("schedule");
    pile.settle(3600);
    println!("column {multiplier:?}: depth and top error {:?}", pile.errors());
}

#[test]
#[ignore = "single-column cost control, 3600 steps"]
fn measure_base_column() {
    measured_column(SubstepMultiplier::One);
}

#[test]
#[ignore = "single-column cost at the maximum per-island rate, 3600 steps"]
fn measure_fine_column() {
    measured_column(SubstepMultiplier::Four);
}

#[test]
#[ignore = "measures equilibrium and energy at the finer rate"]
fn measure_column() {
    for multiplier in [SubstepMultiplier::One, SubstepMultiplier::Four] {
        threads::register();
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            contact_hertz: 120.0,
            ..WorldDef::default()
        });
        world
            .create_body(&BodyDef::new(
                BodyType::Static,
                Vec3::ZERO,
                ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
            ))
            .expect("floor");
        let ids: Vec<_> = (0..30)
            .map(|i| {
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(0.0, 0.2 + 0.4 * i as f32, 0.0),
                        ShapeDef::new(Shape::cuboid(0.5, 0.2, 0.5)),
                    ))
                    .expect("chunk")
            })
            .collect();
        world
            .set_body_substep_multiplier(ids[0], multiplier)
            .expect("schedule");
        let energy = |world: &World| {
            ids.iter()
                .map(|&id| {
                    let w = world.angular_velocity(id);
                    let m = f64::from(world.mass(id));
                    0.5 * m * f64::from(world.linear_velocity(id).length_squared())
                        + 0.5 * f64::from(w.dot(world.world_inertia(id).mul_v(w)))
                        - m * f64::from(world.def().gravity.y) * f64::from(world.center_of_mass(id).y)
                })
                .sum::<f64>()
        };
        let start = energy(&world);
        let mut prev = start;
        let mut step = 0.0;
        let mut rise = 0.0;
        for _ in 0..3600 {
            world.step(DT);
            let e = energy(&world);
            step = regia_phys_core::float::det_max_f64(step, e - prev);
            rise = regia_phys_core::float::det_max_f64(rise, e - start);
            prev = e;
        }
        println!("chunks {multiplier:?}: peak step {step:.8} J over start {rise:.8} J");
    }
}

/// Compare every intermediate state, including the contact histories, during loading and after rest.
#[test]
#[ignore = "full 3600-step parallel worker/width matrix"]
fn strict_and_fast_match_at_each_pile_step() {
    for layout in [
        Layout::Columns(1),
        Layout::Columns(3),
        Layout::Pyramid,
        Layout::Heap,
        Layout::Beam,
        Layout::Heavy(1),
        Layout::Heavy(4),
        Layout::FourSupports,
        Layout::Landing,
        Layout::Incline,
    ] {
        let mut reference = scene(layout, Mode::Strict, 30.0);
        let hashes: Vec<_> = (0..3600)
            .map(|_| {
                reference.world.step(DT);
                reference.world.state_hash()
            })
            .collect();
        let mut trace = Mix::new(STATE_HASH_TAG);
        for &hash in &hashes {
            trace.u64(hash);
        }
        println!("checking {layout:?} at 3,600 consecutive steps per configuration");
        for width in [
            SimdWidth::Auto,
            SimdWidth::Scalar4,
            SimdWidth::Scalar8,
            SimdWidth::W4,
            SimdWidth::W8,
        ] {
            for workers in [1, 2, 4, 8, 16] {
                let mut fast = scene(layout, Mode::Fast, 30.0);
                fast.world.set_exec_config(ExecConfig {
                    simd_width: width,
                    worker_count: workers,
                    ..ExecConfig::default()
                });
                for (step, &hash) in hashes.iter().enumerate() {
                    fast.world.step(DT);
                    assert_eq!(
                        fast.world.state_hash(),
                        hash,
                        "{layout:?} {width:?} {workers} workers at step {}",
                        step + 1
                    );
                }
            }
            println!("{layout:?} {width:?} matched at 1, 2, 4, 8 and 16 workers");
        }
        println!(
            "REST_PILE {layout:?} steps={} trace={:#018x}",
            hashes.len(),
            trace.finish()
        );
    }
}

#[test]
fn a_gap_beyond_the_speculative_velocity_bound_has_a_ballistic_trajectory() {
    let mut with_floor = Pile::new(Mode::Strict, 30.0);
    let mut free = Pile::new(Mode::Strict, 30.0);
    assert!(free.world.destroy_body(free.floor));
    let position = Vec3::new(0.0, 0.504, 0.0);
    let on = with_floor.cuboid(position, UNIT, 1000.0);
    let off = free.cuboid(position, UNIT, 1000.0);
    with_floor.settle(1);
    free.settle(1);
    assert!(
        free.world.position(off).y > 0.5,
        "the free trajectory must still clear the floor"
    );
    assert_eq!(with_floor.world.position(on), free.world.position(off));
    assert_eq!(
        with_floor.world.linear_velocity(on),
        free.world.linear_velocity(off)
    );
    assert_eq!(
        with_floor.world.angular_velocity(on),
        free.world.angular_velocity(off)
    );
}

#[test]
fn a_speculative_gap_carries_no_load_before_free_fall_closes_it() {
    // Relax samples the gap after integration and anticipates one more substep. A positive
    // gap can already limit closing speed. A zero-Hertz world uses the same speculative row.
    let mut soft = Pile::new(Mode::Strict, 30.0);
    let mut reference = Pile::new(Mode::Strict, 0.0);
    let position = Vec3::new(0.0, 0.502, 0.0);
    let sample = soft.cuboid(position, UNIT, 1000.0);
    let control = reference.cuboid(position, UNIT, 1000.0);
    soft.settle(1);
    reference.settle(1);
    assert!(soft.world.position(sample).y > 0.5);
    assert_eq!(soft.world.position(sample), reference.world.position(control));
    assert_eq!(
        soft.world.linear_velocity(sample),
        reference.world.linear_velocity(control)
    );
    assert_eq!(
        soft.world.angular_velocity(sample),
        reference.world.angular_velocity(control)
    );
    let manifold = soft
        .world
        .manifold(soft.floor, sample)
        .expect("speculative contact");
    assert!(
        manifold
            .points()
            .iter()
            .all(|p| p.separation > 0.0 && p.support_impulse == 0.0)
    );
}

#[test]
fn a_pair_in_free_fall_has_no_internal_weight_to_support() {
    for dominance in [0, 1] {
        let mut pile = Pile::new(Mode::Strict, 30.0);
        assert!(pile.world.destroy_body(pile.floor));
        let lower = pile.cuboid(Vec3::new(0.0, 12.5, 0.0), UNIT, 10.0);
        let upper = pile.cuboid(Vec3::new(0.0, 13.5, 0.0), UNIT, 1000.0);
        pile.world.set_dominance(lower, dominance);
        pile.settle(1);
        assert_eq!(
            pile.world.linear_velocity(lower),
            pile.world.linear_velocity(upper)
        );
        assert!(pile.world.linear_velocity(upper).y < -0.16);
        assert_eq!(pile.world.angular_velocity(lower), Vec3::ZERO);
        assert_eq!(pile.world.angular_velocity(upper), Vec3::ZERO);
    }
}

/// A contact-packed asymmetric beam needs a net upward impulse and zero moment about its center.
#[test]
fn two_supports_balance_the_beams_weight_and_moment() {
    let mut pile = scene(Layout::Beam, Mode::Strict, 30.0);
    pile.settle(600);
    let id = pile.tops[0].0;
    let mut load = Vec3::ZERO;
    let mut moment = Vec3::ZERO;
    let mut supports = 0;
    for c in pile
        .world
        .contacts()
        .filter(|c| c.touching && (c.body_a == id || c.body_b == id))
    {
        let mut carried = false;
        for m in c.manifolds {
            let direction = if c.body_b == id { m.normal } else { -m.normal };
            for p in m.points() {
                let arm = if c.body_b == id { p.anchor_b } else { p.anchor_a };
                let impulse = direction.scale(p.normal_impulse);
                load += impulse;
                moment += arm.cross(impulse);
                carried |= p.normal_impulse > 0.0;
            }
        }
        supports += usize::from(carried);
    }
    let weight = pile
        .world
        .def()
        .gravity
        .scale(pile.world.mass(id) * DT / pile.world.def().substeps as f32);
    println!(
        "two supports: residual impulse {:?} N·s, moment {:?} N·m·s",
        load + weight,
        moment
    );
    let tolerance = weight.length() * 0.001;
    assert_eq!(supports, 2);
    assert!((load + weight).length() <= tolerance);
    assert!(moment.length() <= 1.6 * tolerance);
}

#[test]
fn pressure_balances_an_off_center_external_force_and_releases_it() {
    let mut pile = Pile::new(Mode::Strict, 30.0);
    pile.world.set_gravity(Vec3::ZERO);
    let center = Vec3::new(0.0, 0.5, 0.0);
    let id = pile.cuboid(center, UNIT, 1000.0);
    let force = Vec3::new(0.0, -10_000.0, 0.0);
    let arm = Vec3::new(0.17, 0.0, -0.09);
    for _ in 0..60 {
        pile.world.apply_force(id, force, center + arm, true);
        pile.settle(1);
    }
    let mut impulse = Vec3::ZERO;
    let mut torque = Vec3::ZERO;
    for contact in pile.world.contacts().filter(|c| c.touching) {
        for m in contact.manifolds {
            let direction = if contact.body_b == id { m.normal } else { -m.normal };
            for p in m.points() {
                let anchor = if contact.body_b == id {
                    p.anchor_b
                } else {
                    p.anchor_a
                };
                let reaction = direction.scale(p.support_impulse);
                impulse += reaction;
                torque += anchor.cross(reaction);
            }
        }
    }
    let applied = force.scale(DT / pile.world.def().substeps as f32);
    assert!((impulse + applied).length() < 0.001 * applied.length());
    assert!((torque + arm.cross(applied)).length() < 0.001 * applied.length());
    let energy = kinetic(&pile.world, id);
    pile.settle(1);
    assert!(kinetic(&pile.world, id) <= energy);
    assert!(
        pile.world
            .manifold(pile.floor, id)
            .expect("resting contact")
            .points()
            .iter()
            .all(|p| p.support_impulse == 0.0)
    );
}

/// The ballast has no contact with the foot. Its entire weight reaches the floor through the weld.
#[test]
fn contact_pressure_carries_a_joint_transmitted_load() {
    let mut pile = Pile::new(Mode::Strict, 30.0);
    let foot = pile.cuboid(Vec3::new(0.0, 0.5, 0.0), UNIT, 100.0);
    let ballast = pile.cuboid(Vec3::new(0.0, 2.0, 0.0), UNIT, 250.0);
    let mut weld = regia_phys_core::joint::WeldJointDef::default();
    weld.base.local_frame_a.p.y = 0.75;
    weld.base.local_frame_b.p.y = -0.75;
    pile.world.create_weld_joint(foot, ballast, &weld).expect("weld");
    pile.settle(600);
    let pressure: f32 = pile
        .world
        .manifold(pile.floor, foot)
        .expect("floor contact")
        .points()
        .iter()
        .map(|p| p.support_impulse)
        .sum();
    let weight = (pile.world.mass(foot) + pile.world.mass(ballast)) * -pile.world.def().gravity.y;
    let force = pressure * (pile.world.def().substeps as f32 / DT);
    println!(
        "joint-transmitted load {force} N vs {weight} N, foot at {:?}",
        pile.world.position(foot)
    );
    assert!((pile.world.position(foot).y - 0.5).abs() <= 0.001);
    assert!((force - weight).abs() <= 0.001 * weight);
}

/// Two frictionless planes have a known reaction as gravity rotates from one face to the other.
#[test]
fn sustained_load_transfers_between_perpendicular_supports() {
    let mut pile = Pile::new(Mode::Strict, 30.0);
    let wall = pile
        .world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-0.5, 1.0, 0.0),
            ShapeDef::new(Shape::cuboid(0.5, 2.0, 3.0)),
        ))
        .expect("wall");
    let mut cube = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
    cube.material.friction = 0.0;
    cube.density = 1000.0;
    let center = Vec3::new(0.5, 0.5, 0.0);
    let id = pile
        .world
        .create_body(&BodyDef::new(BodyType::Dynamic, center, cube))
        .expect("cube");
    let h = DT / pile.world.def().substeps as f32;
    let mass = pile.world.mass(id);
    let mut max_impulse_error = 0.0;
    let mut max_displacement = 0.0;
    for load in (0..=20).chain((0..20).rev()) {
        let fraction = load as f32 / 20.0;
        let gravity = Vec3::new(-10.0 * fraction, -10.0 * (1.0 - fraction), 0.0);
        pile.world.set_gravity(gravity);
        pile.settle(1);
        for (support, acceleration) in [(wall, gravity.x), (pile.floor, gravity.y)] {
            let impulse: f32 = pile
                .world
                .manifold(support, id)
                .expect("cube touching both planes")
                .points()
                .iter()
                .map(|p| p.support_impulse)
                .sum();
            let expected = -acceleration * mass * h;
            max_impulse_error = det_max(max_impulse_error, (impulse - expected).abs());
            assert!(
                (impulse - expected).abs() <= 0.001,
                "load {load}, {impulse} vs {expected} N·s"
            );
        }
        max_displacement = det_max(max_displacement, (pile.world.position(id) - center).length());
    }
    println!("corner load transfer: peak impulse error {max_impulse_error} N·s, drift {max_displacement} m");
    assert!(max_displacement <= 0.0001);
}
