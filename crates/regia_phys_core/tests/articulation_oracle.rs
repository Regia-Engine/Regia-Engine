// SPDX-License-Identifier: MPL-2.0
//! The articulation's kinematics, mass matrix and dynamics against an independent `f64` oracle.
//!
//! The oracle rebuilds every link pose from the link definitions and the generalized positions with
//! its own quaternion arithmetic, then forms the mass matrix by the composite-rigid-body method on
//! 6-D spatial inertias taken about the world origin. It shares no code with the crate.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::articulation::{Articulation, JointKind, LinkDef, LinkJoint};
use regia_phys_core::linalg::{Mat3, Transform};
use regia_phys_core::{PinnedLibm, Quaternion, Vec3};

#[path = "support/rng.rs"]
mod rng;
#[path = "support/articulation_trees.rs"]
mod trees;

use rng::Rng;

type V3 = [f64; 3];
/// A quaternion as `[x, y, z, w]`.
type Quat = [f64; 4];
type Spatial = [f64; 6];
type Matrix6 = [[f64; 6]; 6];

const IDENTITY: Quat = [0.0, 0.0, 0.0, 1.0];

fn v3(v: Vec3) -> V3 {
    v.to_array().map(f64::from)
}

fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: V3, b: V3) -> V3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn unit(q: Quat) -> Quat {
    let len = libm::sqrt(q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3]);
    q.map(|c| c / len)
}

fn quat(q: Quaternion) -> Quat {
    unit([
        f64::from(q.v.x),
        f64::from(q.v.y),
        f64::from(q.v.z),
        f64::from(q.s),
    ])
}

/// The Hamilton product `a b`: the rotation `b` followed by `a`.
fn qmul(a: Quat, b: Quat) -> Quat {
    let (av, bv) = ([a[0], a[1], a[2]], [b[0], b[1], b[2]]);
    let c = cross(av, bv);
    [
        a[3] * b[0] + b[3] * a[0] + c[0],
        a[3] * b[1] + b[3] * a[1] + c[1],
        a[3] * b[2] + b[3] * a[2] + c[2],
        a[3] * b[3] - dot(av, bv),
    ]
}

fn qconj(q: Quat) -> Quat {
    [-q[0], -q[1], -q[2], q[3]]
}

fn qrot(q: Quat, v: V3) -> V3 {
    let u = [q[0], q[1], q[2]];
    let t = cross(u, v);
    let tt = cross(u, t);
    [
        v[0] + 2.0 * (q[3] * t[0] + tt[0]),
        v[1] + 2.0 * (q[3] * t[1] + tt[1]),
        v[2] + 2.0 * (q[3] * t[2] + tt[2]),
    ]
}

/// The spatial inertia about the world origin of a body of `mass` with center of mass `c` and
/// world inertia tensor `inertia` about it, acting on motion vectors `[angular, linear at origin]`.
fn spatial_inertia(mass: f64, c: V3, inertia: [[f64; 3]; 3]) -> Matrix6 {
    let skew = [[0.0, -c[2], c[1]], [c[2], 0.0, -c[0]], [-c[1], c[0], 0.0]];
    let cc = dot(c, c);
    let mut out = [[0.0; 6]; 6];
    for r in 0..3 {
        for col in 0..3 {
            let parallel = if r == col { cc } else { 0.0 };
            out[r][col] = inertia[r][col] + mass * (parallel - c[r] * c[col]);
            out[r][col + 3] = mass * skew[r][col];
            out[r + 3][col] = -mass * skew[r][col];
            out[r + 3][col + 3] = if r == col { mass } else { 0.0 };
        }
    }
    out
}

fn mul6(m: &Matrix6, v: Spatial) -> Spatial {
    let mut out = [0.0; 6];
    for (o, row) in out.iter_mut().zip(m) {
        *o = row.iter().zip(&v).map(|(a, b)| a * b).sum();
    }
    out
}

fn dot6(a: Spatial, b: Spatial) -> f64 {
    a.iter().zip(&b).map(|(x, y)| x * y).sum()
}

/// The oracle's link poses (origin and rotation) and mass matrix (row-major) for the articulation's
/// definitions and generalized positions.
fn oracle(tree: &Articulation) -> (Vec<(V3, Quat)>, Vec<f64>) {
    let links = tree.link_count();
    let nv = tree.dof_count();
    let positions = tree.positions();
    let mut poses: Vec<(V3, Quat)> = Vec::with_capacity(links);
    let mut motion = vec![[0.0; 6]; nv];
    let mut composite: Vec<Matrix6> = Vec::with_capacity(links);

    for link in 0..links {
        let def = tree.link_def(link);
        let (parent_p, parent_q) = tree.link_parent(link).map_or(([0.0; 3], IDENTITY), |p| poses[p]);
        let frame_a = def.joint.parent_frame;
        let frame_b = def.joint.child_frame;
        let a_q = qmul(parent_q, quat(frame_a.q));
        let a_p = add(parent_p, qrot(parent_q, v3(frame_a.p)));
        let c: Vec<f64> = positions[tree.coordinate_range(link)]
            .iter()
            .map(|x| f64::from(*x))
            .collect();
        let kind = def.joint.kind;
        let (shift, turn) = match kind {
            JointKind::Fixed => ([0.0; 3], IDENTITY),
            JointKind::Revolute => ([0.0; 3], [0.0, 0.0, libm::sin(0.5 * c[0]), libm::cos(0.5 * c[0])]),
            JointKind::Prismatic => ([c[0], 0.0, 0.0], IDENTITY),
            JointKind::Spherical => ([0.0; 3], unit([c[0], c[1], c[2], c[3]])),
            JointKind::Free => ([c[0], c[1], c[2]], unit([c[3], c[4], c[5], c[6]])),
        };
        let b_p = add(a_p, qrot(a_q, shift));
        let b_q = qmul(a_q, turn);
        let pose_q = qmul(b_q, qconj(quat(frame_b.q)));
        let pose_p = sub(b_p, qrot(pose_q, v3(frame_b.p)));
        poses.push((pose_p, pose_q));

        // Motion subspace about the world origin: a turn about `axis` through the joint point `b_p`
        // moves the origin at `b_p × axis`; a slide moves it along `axis`.
        for (k, dof) in tree.dof_range(link).enumerate() {
            let (angular, local) = match kind {
                JointKind::Revolute => (true, [0.0, 0.0, 1.0]),
                JointKind::Prismatic => (false, [1.0, 0.0, 0.0]),
                JointKind::Fixed | JointKind::Spherical | JointKind::Free => {
                    let mut e = [0.0; 3];
                    e[k % 3] = 1.0;
                    (kind == JointKind::Spherical || k >= 3, e)
                }
            };
            let axis = qrot(a_q, local);
            motion[dof] = if angular {
                let at_origin = cross(b_p, axis);
                [
                    axis[0],
                    axis[1],
                    axis[2],
                    at_origin[0],
                    at_origin[1],
                    at_origin[2],
                ]
            } else {
                [0.0, 0.0, 0.0, axis[0], axis[1], axis[2]]
            };
        }

        // World inertia R I Rᵀ from the rotated columns of the local tensor.
        let columns = [v3(def.inertia.cx), v3(def.inertia.cy), v3(def.inertia.cz)];
        let basis = [
            qrot(pose_q, [1.0, 0.0, 0.0]),
            qrot(pose_q, [0.0, 1.0, 0.0]),
            qrot(pose_q, [0.0, 0.0, 1.0]),
        ];
        let mut world = [[0.0; 3]; 3];
        for (r, row) in world.iter_mut().enumerate() {
            for (col, value) in row.iter_mut().enumerate() {
                for i in 0..3 {
                    for j in 0..3 {
                        *value += basis[i][r] * columns[j][i] * basis[j][col];
                    }
                }
            }
        }
        let com = add(pose_p, qrot(pose_q, v3(def.center_of_mass)));
        composite.push(spatial_inertia(f64::from(def.mass), com, world));
    }

    // Composite inertias: every link's subtree, summed from the leaves toward the root. Links are in
    // preorder, so a link's descendants all come after it.
    for link in (1..links).rev() {
        if let Some(parent) = tree.link_parent(link) {
            let child = composite[link];
            for (row, child_row) in composite[parent].iter_mut().zip(&child) {
                for (value, add) in row.iter_mut().zip(child_row) {
                    *value += add;
                }
            }
        }
    }

    let mut mass = vec![0.0; nv * nv];
    for (link, subtree) in composite.iter().enumerate() {
        for dof in tree.dof_range(link) {
            let force = mul6(subtree, motion[dof]);
            let mut at = Some(link);
            while let Some(l) = at {
                for other in tree.dof_range(l) {
                    let value = dot6(motion[other], force);
                    mass[dof * nv + other] = value;
                    mass[other * nv + dof] = value;
                }
                at = tree.link_parent(l);
            }
        }
    }
    for dof in 0..nv {
        mass[dof * nv + dof] += f64::from(tree.axis(dof).armature);
    }
    (poses, mass)
}

#[test]
fn articulation_mass_matrix_matches_dense_oracle() {
    let math = PinnedLibm;
    let mut worst_entry = 0.0_f64;
    let mut worst_pose = 0.0_f64;
    let mut dofs = 0;
    for seed in 0..200_u64 {
        let mut rng = Rng::new(0xa57_1c00 + seed);
        let defs = trees::random_tree(&mut rng, 12);
        let mut tree = Articulation::new(&defs, &math).unwrap();
        trees::randomize_state(&mut rng, &mut tree, 1.0, &math);
        let (poses, expected) = oracle(&tree);

        for (link, (p, q)) in poses.iter().enumerate() {
            let pose = tree.link_pose(link);
            let miss = sub(v3(pose.p), *p);
            let distance = libm::sqrt(dot(miss, miss));
            // q and −q are the same rotation.
            let got = quat(pose.q);
            let overlap = (got[0] * q[0] + got[1] * q[1] + got[2] * q[2] + got[3] * q[3]).abs();
            let turn = 1.0 - overlap;
            if distance > worst_pose {
                worst_pose = distance;
            }
            assert!(
                distance < 1.0e-4,
                "seed {seed} link {link}: origin off by {distance} m"
            );
            assert!(
                turn < 1.0e-9,
                "seed {seed} link {link}: rotation off, 1 - |dot| = {turn}"
            );
        }

        let nv = tree.dof_count();
        dofs += nv;
        let mass = tree.mass_matrix();
        assert_eq!(mass.len(), nv * nv);
        for r in 0..nv {
            for c in 0..nv {
                let want = expected[r * nv + c];
                let got = mass[r * nv + c];
                assert_eq!(
                    got.to_bits(),
                    mass[c * nv + r].to_bits(),
                    "seed {seed}: not symmetric"
                );
                let scale = libm::sqrt(expected[r * nv + r] * expected[c * nv + c]);
                let error = (got - want).abs() / (scale + 1.0e-2);
                if error > worst_entry {
                    worst_entry = error;
                }
                assert!(
                    error < 1.0e-4,
                    "seed {seed} entry ({r}, {c}): {got} against {want}, scale {scale}"
                );
            }
        }
    }
    println!("200 trees, {dofs} dofs: worst scaled mass-matrix error {worst_entry:.2e}");
    println!("  worst origin error {worst_pose:.2e} m");
    assert!(dofs > 1000, "the seeded trees must exercise the matrix");
}

/// The largest absolute value in a slice.
fn peak(values: &[f32]) -> f64 {
    values.iter().fold(0.0, |m, v| {
        let a = f64::from(v.abs());
        if a > m { a } else { m }
    })
}

#[test]
fn articulation_inverse_dynamics_round_trip() {
    // Forward dynamics solves `M a = τ − b` with the matrix built from the link Jacobians; inverse
    // dynamics finds `M a + b` by the Newton-Euler recursion. Feeding one to the other returns the
    // applied joint forces only when the two agree on every inertial and velocity term.
    let math = PinnedLibm;
    let gravity = Vec3::new(0.4, -9.81, 0.3);
    let mut worst = 0.0_f64;
    for seed in 0..100_u64 {
        let mut rng = Rng::new(0x1d_0000 + seed);
        let mut defs = trees::random_tree(&mut rng, 10);
        for def in &mut defs {
            for axis in &mut def.joint.axes {
                if rng.chance(0.5) {
                    axis.damping = rng.f32();
                }
            }
        }
        let mut tree = Articulation::new(&defs, &math).unwrap();
        trees::randomize_state(&mut rng, &mut tree, 2.0, &math);
        let nv = tree.dof_count();
        for link in 0..tree.link_count() {
            if rng.chance(0.5) {
                tree.set_link_wrench(link, trees::vector(&mut rng, 5.0), trees::vector(&mut rng, 2.0));
            }
        }
        let applied: Vec<f32> = (0..nv).map(|_| trees::signed(&mut rng, 10.0)).collect();
        tree.joint_forces_mut().copy_from_slice(&applied);

        let mut accel = vec![0.0; nv];
        tree.forward_dynamics(gravity, &mut accel).unwrap();
        let mut back = vec![0.0; nv];
        tree.inverse_dynamics(gravity, &accel, &mut back).unwrap();
        let mut bias = vec![0.0; nv];
        tree.inverse_dynamics(gravity, &vec![0.0; nv], &mut bias).unwrap();

        // The size of the terms that cancel: the applied forces, the bias, and the inertial forces.
        let mass = tree.mass_matrix().to_vec();
        let mut inertial = 0.0_f64;
        for r in 0..nv {
            let row: f64 = (0..nv)
                .map(|c| (mass[r * nv + c] * f64::from(accel[c])).abs())
                .sum();
            if row > inertial {
                inertial = row;
            }
        }
        let scale = 1.0 + peak(&applied) + peak(&bias) + inertial;
        for (k, (got, want)) in back.iter().zip(&applied).enumerate() {
            let error = f64::from((got - want).abs()) / scale;
            if error > worst {
                worst = error;
            }
            assert!(
                error < 1.0e-4,
                "seed {seed} dof {k}: {got} against {want}, scale {scale}"
            );
        }
    }
    println!("inverse(forward) worst scaled error {worst:.2e}");

    // The other way round on a well-conditioned arm: the forces inverse dynamics asks for produce
    // the acceleration it was given.
    let link = |key: u32, parent: Option<u32>, kind: JointKind| {
        let mut joint = LinkJoint::new(
            kind,
            Transform::new(
                Vec3::new(0.4, 0.1, 0.0),
                Quaternion::from_axis_angle(Vec3::X, 0.7, &math),
            ),
            Transform::IDENTITY,
        );
        joint.axes[0].armature = 0.1;
        joint.axes[0].damping = 0.3;
        LinkDef {
            key,
            parent,
            joint,
            mass: 1.5,
            center_of_mass: Vec3::new(0.2, 0.0, 0.05),
            inertia: Mat3::diagonal(0.05, 0.08, 0.06),
        }
    };
    let arm = [
        link(0, None, JointKind::Revolute),
        link(1, Some(0), JointKind::Revolute),
        link(2, Some(1), JointKind::Prismatic),
        link(3, Some(2), JointKind::Spherical),
    ];
    let mut tree = Articulation::new(&arm, &math).unwrap();
    let mut rng = Rng::new(77);
    trees::randomize_state(&mut rng, &mut tree, 1.5, &math);
    tree.set_link_wrench(3, Vec3::new(1.0, -2.0, 0.5), Vec3::new(0.2, 0.1, -0.3));
    let wanted = [1.0_f32, -2.0, 0.5, 3.0, -1.0, 2.0];
    let mut forces = [0.0; 6];
    tree.inverse_dynamics(gravity, &wanted, &mut forces).unwrap();
    tree.joint_forces_mut().copy_from_slice(&forces);
    let mut accel = [0.0; 6];
    tree.forward_dynamics(gravity, &mut accel).unwrap();
    for (got, want) in accel.iter().zip(wanted) {
        assert!(
            (got - want).abs() < 2.0e-3,
            "forward(inverse): {accel:?} against {wanted:?}"
        );
    }
}

#[test]
fn link_jacobian_maps_generalized_velocity_to_link_velocity() {
    let math = PinnedLibm;
    for seed in 0..40_u64 {
        let mut rng = Rng::new(0x7ac0 + seed);
        let defs = trees::random_tree(&mut rng, 8);
        let mut tree = Articulation::new(&defs, &math).unwrap();
        trees::randomize_state(&mut rng, &mut tree, 2.0, &math);
        let v = tree.velocities().to_vec();
        for link in 0..tree.link_count() {
            let mut twist = [0.0_f64; 6];
            for (column, speed) in tree.link_jacobian(link).iter().zip(&v) {
                for (t, c) in twist.iter_mut().zip(column) {
                    *t += f64::from(*c) * f64::from(*speed);
                }
            }
            let linear = v3(tree.link_linear_velocity(link));
            let angular = v3(tree.link_angular_velocity(link));
            for i in 0..3 {
                assert!(
                    (twist[i] - linear[i]).abs() < 1.0e-4,
                    "seed {seed} link {link}: linear"
                );
                assert!(
                    (twist[i + 3] - angular[i]).abs() < 1.0e-4,
                    "seed {seed} link {link}: angular"
                );
            }
        }
    }
}

#[test]
fn link_velocity_matches_a_finite_difference_of_the_pose() {
    // Advance a copy by a short step with gravity off and compare the motion of each center of mass
    // with the velocity the Jacobian reports: this ties the velocity convention of every joint kind
    // to the position convention.
    use regia_phys_core::articulation::StepInput;
    let math = PinnedLibm;
    for seed in 0..40_u64 {
        let mut rng = Rng::new(0xfd00 + seed);
        let defs = trees::random_tree(&mut rng, 6);
        let mut tree = Articulation::new(&defs, &math).unwrap();
        trees::randomize_state(&mut rng, &mut tree, 0.1, &math);
        let h = 5.0e-3_f32;
        let before: Vec<Vec3> = (0..tree.link_count())
            .map(|l| tree.link_center_of_mass(l))
            .collect();
        let velocity: Vec<Vec3> = (0..tree.link_count())
            .map(|l| tree.link_linear_velocity(l))
            .collect();
        tree.step(&StepInput::new(h, 1, Vec3::ZERO), &math);
        for link in 0..tree.link_count() {
            let moved = (tree.link_center_of_mass(link) - before[link]).scale(1.0 / h);
            let miss = (moved - velocity[link]).length();
            // The difference also holds the velocity-product acceleration over half a step and the
            // f32 cancellation of the two positions, both small beside the speeds compared.
            let bound = 2.0e-3 + 0.02 * velocity[link].length();
            assert!(
                miss < bound,
                "seed {seed} link {link}: moved {moved:?}, velocity {:?}",
                velocity[link]
            );
        }
    }
}
