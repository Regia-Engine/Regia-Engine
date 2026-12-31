// SPDX-License-Identifier: MPL-2.0
//! What reduced coordinates promise and what the joint rows add: joints that cannot separate under
//! a heavy end load, motors that deliver the torque asked of them, dry friction that holds and
//! slides, and limits that stop a joint without letting it through.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{Articulation, JointKind, LinkDef, LinkJoint, StepInput};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{PinnedLibm, Quaternion, Vec3};

#[path = "support/rng.rs"]
mod rng;

const G: f32 = 9.81;
const GRAVITY: Vec3 = Vec3::new(0.0, -G, 0.0);
const DT: f32 = 1.0 / 60.0;
/// A tenth of a degree, in radians.
const TENTH_DEGREE: f32 = 1.745_329_3e-3;
const HALF_LINK: f32 = 0.125;

/// A chain of 32 links of 0.25 m along +x from the world origin, 1 kg each with a 100 kg last link.
/// Each joint axis is turned a quarter turn about the chain from the one before, so the chain
/// bends both ways.
fn chain(kind: JointKind, math: &PinnedLibm) -> Articulation {
    let quarter = Quaternion::from_axis_angle(Vec3::X, core::f32::consts::FRAC_PI_2, math);
    let mut links = Vec::new();
    for i in 0..32_u32 {
        let last = i == 31;
        let parent_frame = if i == 0 {
            Transform::IDENTITY
        } else {
            Transform::new(Vec3::new(HALF_LINK, 0.0, 0.0), quarter)
        };
        let child_frame = Transform::from_translation(Vec3::new(-HALF_LINK, 0.0, 0.0));
        links.push(LinkDef {
            key: i,
            parent: i.checked_sub(1),
            joint: LinkJoint::new(kind, parent_frame, child_frame),
            mass: if last { 100.0 } else { 1.0 },
            center_of_mass: Vec3::ZERO,
            inertia: if last {
                Mat3::diagonal(0.4, 0.4, 0.4)
            } else {
                Mat3::diagonal(5.0e-4, 5.3e-3, 5.3e-3)
            },
        });
    }
    Articulation::new(&links, math).unwrap()
}

/// The largest distance between the two halves of a joint: the anchor carried by the parent link
/// and the same anchor carried by the child.
fn anchor_error(chain: &Articulation) -> f32 {
    let mut worst = 0.0;
    for link in 0..chain.link_count() {
        let joint = chain.link_def(link).joint;
        let parent = chain
            .link_parent(link)
            .map_or(Transform::IDENTITY, |p| chain.link_pose(p));
        let on_parent = parent.apply(joint.parent_frame.p);
        let on_child = chain.link_pose(link).apply(joint.child_frame.p);
        let error = (on_parent - on_child).length();
        assert!(error.is_finite(), "link {link} left the finite numbers");
        if error > worst {
            worst = error;
        }
    }
    worst
}

fn energy(chain: &Articulation) -> f64 {
    chain.kinetic_energy() + chain.potential_energy(GRAVITY)
}

/// Releases the chain from horizontal with small seeded joint speeds and returns the largest
/// anchor error, the lowest height of the end load and the largest relative energy error seen in
/// `steps` steps at 60 Hz with 4 substeps.
fn swing_chain(kind: JointKind, steps: u32) -> (f32, f32, f64) {
    let math = PinnedLibm;
    let mut chain = chain(kind, &math);
    let mut rng = rng::Rng::new(32);
    let speeds: Vec<f32> = (0..chain.dof_count()).map(|_| (rng.f32() - 0.5) * 0.1).collect();
    chain.set_velocities(&speeds).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    let start = energy(&chain);
    // The energy the chain can turn into motion: every link dropping the length of the chain.
    let span = f64::from(G) * 131.0 * 8.0;
    let mut worst_anchor = anchor_error(&chain);
    let mut lowest = 0.0_f32;
    let mut worst_energy = 0.0_f64;
    for _ in 0..steps {
        chain.step(&input, &math);
        let error = anchor_error(&chain);
        if error > worst_anchor {
            worst_anchor = error;
        }
        let height = chain.link_center_of_mass(31).y;
        if height < lowest {
            lowest = height;
        }
        let drift = (energy(&chain) - start).abs() / span;
        if drift > worst_energy {
            worst_energy = drift;
        }
    }
    (worst_anchor, lowest, worst_energy)
}

#[test]
fn articulation_joints_never_separate() {
    for (kind, steps) in [(JointKind::Revolute, 600), (JointKind::Spherical, 240)] {
        let (anchor, lowest, drift) = swing_chain(kind, steps);
        println!("{kind:?} chain, {steps} steps: anchor error {anchor:.3e} m");
        println!(
            "  end load fell to {lowest:.2} m, energy error {:.3} %",
            drift * 100.0
        );
        assert!(anchor < 1.0e-5, "{kind:?}: joints separated by {anchor} m");
        assert!(lowest < -5.0, "{kind:?}: the end load only fell to {lowest} m");
        assert!(drift < 0.01, "{kind:?}: energy moved by {} %", drift * 100.0);
    }
}

/// A link hinged about the world z axis at the origin, with its center of mass `arm` along x, a
/// mass of 2 kg and 0.1 kg·m² about its center: 0.6 kg·m² about the hinge when `arm` is 0.5 m.
fn hinge(arm: f32) -> LinkDef {
    LinkDef {
        key: 0,
        parent: None,
        joint: LinkJoint::new(JointKind::Revolute, Transform::IDENTITY, Transform::IDENTITY),
        mass: 2.0,
        center_of_mass: Vec3::new(arm, 0.0, 0.0),
        inertia: Mat3::diagonal(0.1, 0.1, 0.1),
    }
}

/// A 2 kg slider along the world x axis.
fn slider() -> LinkDef {
    LinkDef {
        key: 0,
        parent: None,
        joint: LinkJoint::new(JointKind::Prismatic, Transform::IDENTITY, Transform::IDENTITY),
        mass: 2.0,
        center_of_mass: Vec3::ZERO,
        inertia: Mat3::diagonal(0.1, 0.1, 0.1),
    }
}

/// A uniform rod hinged at its top about z, hanging along -y at angle zero.
fn rod(key: u32, parent: Option<u32>, at: Vec3, length: f32, mass: f32) -> LinkDef {
    let about_center = mass * length * length / 12.0;
    LinkDef {
        key,
        parent,
        joint: LinkJoint::new(
            JointKind::Revolute,
            Transform::from_translation(at),
            Transform::IDENTITY,
        ),
        mass,
        center_of_mass: Vec3::new(0.0, -0.5 * length, 0.0),
        inertia: Mat3::diagonal(about_center, 1.0e-3, about_center),
    }
}

fn close(got: f32, want: f32, relative: f32) -> bool {
    (got - want).abs() <= relative * want.abs()
}

fn motor_holds_a_load() {
    // A horizontal arm: gravity turns it with −m g d = −9.81 N·m. A motor asked for zero speed
    // holds it there with +9.81 N·m.
    let math = PinnedLibm;
    let mut def = hinge(0.5);
    def.joint.axes[0].enable_motor = true;
    def.joint.axes[0].max_motor_force = 50.0;
    let mut arm = Articulation::new(&[def], &math).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    for _ in 0..120 {
        arm.step(&input, &math);
    }
    assert!(
        arm.positions()[0].abs() < 1.0e-4,
        "the held arm moved to {}",
        arm.positions()[0]
    );
    assert!(
        close(arm.motor_force(0), G, 0.005),
        "holding torque {}",
        arm.motor_force(0)
    );
}

fn motor_saturates_at_its_limit() {
    // 10 N·m against a 4 N·m motor on 0.6 kg·m²: the motor gives all 4, and the joint accelerates
    // at −6 / 0.6 = −10 rad/s².
    let math = PinnedLibm;
    let mut def = hinge(0.5);
    def.joint.axes[0].enable_motor = true;
    def.joint.axes[0].max_motor_force = 4.0;
    let mut arm = Articulation::new(&[def], &math).unwrap();
    arm.joint_forces_mut()[0] = -10.0;
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    for _ in 0..30 {
        arm.step(&input, &math);
    }
    assert!(
        close(arm.motor_force(0), 4.0, 1.0e-4),
        "saturated torque {}",
        arm.motor_force(0)
    );
    assert!(
        close(arm.velocities()[0], -5.0, 1.0e-3),
        "speed after 0.5 s {}",
        arm.velocities()[0]
    );
}

fn motor_reaches_its_speed() {
    // A motor asked for 2 rad/s against a 3 N·m load settles at that speed giving +3 N·m.
    let math = PinnedLibm;
    let mut def = hinge(0.5);
    def.joint.axes[0].enable_motor = true;
    def.joint.axes[0].motor_speed = 2.0;
    def.joint.axes[0].max_motor_force = 30.0;
    let mut arm = Articulation::new(&[def], &math).unwrap();
    arm.joint_forces_mut()[0] = -3.0;
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    for _ in 0..30 {
        arm.step(&input, &math);
    }
    assert!(
        close(arm.velocities()[0], 2.0, 1.0e-4),
        "motor speed {}",
        arm.velocities()[0]
    );
    assert!(
        close(arm.motor_force(0), 3.0, 0.005),
        "motor torque at speed {}",
        arm.motor_force(0)
    );

    // Switched off, the motor lets go and reports nothing.
    arm.axis_mut(0).enable_motor = false;
    arm.step(&input, &math);
    assert!(arm.motor_force(0) == 0.0);
    assert!(arm.velocities()[0] < 2.0);
}

fn friction_holds_then_slides() {
    let math = PinnedLibm;
    let mut def = slider();
    def.joint.axes[0].friction = 5.0;
    let input = StepInput::new(DT, 4, GRAVITY);

    // 3 N against 5 N of dry friction: nothing moves and friction answers with −3 N.
    let mut held = Articulation::new(&[def], &math).unwrap();
    held.joint_forces_mut()[0] = 3.0;
    for _ in 0..60 {
        held.step(&input, &math);
    }
    assert!(
        held.positions()[0].abs() < 1.0e-6,
        "the held slider crept to {}",
        held.positions()[0]
    );
    assert!(
        close(held.friction_force(0), -3.0, 0.005),
        "holding friction {}",
        held.friction_force(0)
    );

    // 8 N: friction gives all 5 and the 2 kg slider accelerates at 1.5 m/s².
    let mut pushed = Articulation::new(&[def], &math).unwrap();
    pushed.joint_forces_mut()[0] = 8.0;
    for _ in 0..60 {
        pushed.step(&input, &math);
    }
    assert!(
        close(pushed.velocities()[0], 1.5, 0.005),
        "pushed speed {}",
        pushed.velocities()[0]
    );
    assert!(
        close(pushed.friction_force(0), -5.0, 1.0e-4),
        "sliding friction {}",
        pushed.friction_force(0)
    );

    // Sliding at 2 m/s with no push: it stops after 0.8 s and 0.8 m, and stays stopped.
    let mut coasting = Articulation::new(&[def], &math).unwrap();
    coasting.set_velocities(&[2.0]).unwrap();
    for _ in 0..90 {
        coasting.step(&input, &math);
    }
    assert!(
        coasting.velocities()[0].abs() < 1.0e-6,
        "coasting speed {}",
        coasting.velocities()[0]
    );
    assert!(
        close(coasting.positions()[0], 0.8, 0.01),
        "stopping distance {}",
        coasting.positions()[0]
    );
}

fn pendulum_stops_on_its_lower_limit() -> f32 {
    // A rod released at 1.5 rad swings down onto a lower limit at 0.5 rad and rests there, where
    // the limit carries the gravity torque m g d sin θ.
    let math = PinnedLibm;
    let mut def = rod(0, None, Vec3::ZERO, 1.5, 2.0);
    def.joint.axes[0].enable_limit = true;
    def.joint.axes[0].lower = 0.5;
    def.joint.axes[0].upper = 2.0;
    let mut pendulum = Articulation::new(&[def], &math).unwrap();
    pendulum.set_positions(&[1.5], &math).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    let mut overshoot = 0.0_f32;
    for _ in 0..180 {
        pendulum.step(&input, &math);
        let past = 0.5 - pendulum.positions()[0];
        if past > overshoot {
            overshoot = past;
        }
    }
    assert!(
        (pendulum.positions()[0] - 0.5).abs() < TENTH_DEGREE,
        "rest angle {}",
        pendulum.positions()[0]
    );
    assert!(
        pendulum.velocities()[0].abs() < 1.0e-3,
        "rest speed {}",
        pendulum.velocities()[0]
    );
    let torque = 2.0 * G * 0.75 * libm::sinf(0.5);
    assert!(
        close(pendulum.limit_force(0), torque, 0.01),
        "limit torque {}",
        pendulum.limit_force(0)
    );
    overshoot
}

fn motor_drives_into_its_upper_limit() -> f32 {
    // A 20 N·m motor runs the joint at 3 rad/s into an upper limit at 0.8 rad, then keeps pushing:
    // the limit answers with −20 N·m.
    let math = PinnedLibm;
    let mut def = hinge(0.5);
    let axis = &mut def.joint.axes[0];
    axis.enable_motor = true;
    axis.motor_speed = 3.0;
    axis.max_motor_force = 20.0;
    axis.enable_limit = true;
    axis.lower = -0.8;
    axis.upper = 0.8;
    let mut arm = Articulation::new(&[def], &math).unwrap();
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    let mut overshoot = 0.0_f32;
    for _ in 0..120 {
        arm.step(&input, &math);
        let past = arm.positions()[0] - 0.8;
        if past > overshoot {
            overshoot = past;
        }
    }
    assert!(
        (arm.positions()[0] - 0.8).abs() < TENTH_DEGREE,
        "rest angle {}",
        arm.positions()[0]
    );
    assert!(
        close(arm.motor_force(0), 20.0, 1.0e-3),
        "motor torque on the limit {}",
        arm.motor_force(0)
    );
    assert!(
        close(arm.limit_force(0), -20.0, 0.01),
        "limit torque {}",
        arm.limit_force(0)
    );
    overshoot
}

fn slider_lands_on_its_limit() {
    // A slider on a vertical axis falls 1 m onto its upper limit, arriving at 4.4 m/s. It stops
    // within 0.01 mm of the limit, which then carries its weight.
    let math = PinnedLibm;
    let down = Quaternion::from_axis_angle(Vec3::Z, -core::f32::consts::FRAC_PI_2, &math);
    let mut def = slider();
    def.joint.parent_frame = Transform::new(Vec3::ZERO, down);
    def.joint.axes[0].enable_limit = true;
    def.joint.axes[0].lower = -1.0;
    def.joint.axes[0].upper = 1.0;
    let mut weight = Articulation::new(&[def], &math).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    let mut deepest = 0.0_f32;
    for _ in 0..90 {
        weight.step(&input, &math);
        if weight.positions()[0] > deepest {
            deepest = weight.positions()[0];
        }
    }
    assert!(
        deepest < 1.0 + 1.0e-5,
        "the slider went {} m past its limit",
        deepest - 1.0
    );
    assert!(
        (weight.positions()[0] - 1.0).abs() < 1.0e-5,
        "rest position {}",
        weight.positions()[0]
    );
    assert!(
        close(weight.limit_force(0), -2.0 * G, 0.01),
        "limit force {}",
        weight.limit_force(0)
    );
}

fn whipping_chain_stays_inside_its_limits() -> f32 {
    // Six rods released from horizontal with opposed joint speeds: every joint past the first has
    // limits of ±0.3 rad, several are on a limit at once, and each one's stop pushes on the others
    // through the mass matrix.
    let math = PinnedLibm;
    let mut links = Vec::new();
    for i in 0..6_u32 {
        let at = if i == 0 {
            Vec3::ZERO
        } else {
            Vec3::new(0.0, -0.5, 0.0)
        };
        let mut def = rod(i, i.checked_sub(1), at, 0.5, 1.0);
        if i > 0 {
            def.joint.axes[0].enable_limit = true;
            def.joint.axes[0].lower = -0.3;
            def.joint.axes[0].upper = 0.3;
        }
        links.push(def);
    }
    let mut chain = Articulation::new(&links, &math).unwrap();
    chain
        .set_positions(&[1.570_796_4, 0.0, 0.0, 0.0, 0.0, 0.0], &math)
        .unwrap();
    chain.set_velocities(&[0.0, 6.0, -8.0, 7.0, -9.0, 10.0]).unwrap();
    let input = StepInput::new(DT, 4, GRAVITY);
    let mut overshoot = 0.0_f32;
    for _ in 0..300 {
        chain.step(&input, &math);
        for angle in &chain.positions()[1..] {
            let past = angle.abs() - 0.3;
            if past > overshoot {
                overshoot = past;
            }
        }
    }
    overshoot
}

fn joint_outside_its_limits_comes_back_without_momentum() {
    // Set 0.2 rad below its lower limit, the joint is brought back a fraction per substep: it never
    // moves away, never passes the limit, and gains no speed on the way.
    let math = PinnedLibm;
    let mut def = hinge(0.5);
    def.joint.axes[0].enable_limit = true;
    def.joint.axes[0].lower = 0.0;
    def.joint.axes[0].upper = 1.0;
    let mut arm = Articulation::new(&[def], &math).unwrap();
    arm.set_positions(&[-0.2], &math).unwrap();
    let input = StepInput::new(DT, 4, Vec3::ZERO);
    let mut before = arm.positions()[0];
    for _ in 0..60 {
        arm.step(&input, &math);
        let now = arm.positions()[0];
        assert!(
            now >= before && now <= 0.0,
            "recovery went from {before} to {now}"
        );
        assert!(
            arm.velocities()[0] == 0.0,
            "recovery added speed {}",
            arm.velocities()[0]
        );
        before = now;
    }
    assert!(before == 0.0, "after 1 s the joint is at {before}");
}

#[test]
fn articulation_limits_and_motors_hold() {
    motor_holds_a_load();
    motor_saturates_at_its_limit();
    motor_reaches_its_speed();
    friction_holds_then_slides();
    slider_lands_on_its_limit();
    joint_outside_its_limits_comes_back_without_momentum();
    let falling = pendulum_stops_on_its_lower_limit();
    let driven = motor_drives_into_its_upper_limit();
    let whipping = whipping_chain_stays_inside_its_limits();
    println!("limit overshoot in radians: falling pendulum {falling:.3e}, motor {driven:.3e}");
    println!("  whipping chain {whipping:.3e}");
    for (name, overshoot) in [
        ("falling pendulum", falling),
        ("motor", driven),
        ("whipping chain", whipping),
    ] {
        assert!(
            overshoot < TENTH_DEGREE,
            "{name}: the limit was passed by {overshoot} rad"
        );
    }
}

#[test]
fn limits_are_refused_where_no_coordinate_can_take_one() {
    use regia_phys_core::articulation::ArticulationError;
    let math = PinnedLibm;
    let mut ball = hinge(0.5);
    ball.joint.kind = JointKind::Spherical;
    ball.joint.axes[1].enable_limit = true;
    ball.joint.axes[1].upper = 1.0;
    assert_eq!(
        Articulation::new(&[ball], &math).err(),
        Some(ArticulationError::BadLimit(0))
    );

    let mut crossed = hinge(0.5);
    crossed.joint.axes[0].enable_limit = true;
    crossed.joint.axes[0].lower = 1.0;
    crossed.joint.axes[0].upper = -1.0;
    assert_eq!(
        Articulation::new(&[crossed], &math).err(),
        Some(ArticulationError::BadLimit(0))
    );
}
