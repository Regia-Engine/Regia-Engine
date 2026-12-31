// SPDX-License-Identifier: Apache-2.0
// Portions ported from Rapier (https://github.com/dimforge/rapier,
// upstream commit 475caa3ff4646fd9a796b67d14116256f4962bc7), crates/rapier3d,
// src/dynamics/joint/multibody_joint/multibody.rs and multibody_link.rs (forward
// kinematics, the per-link Jacobians and the link velocity recursion).
// Copyright (c) Sébastien Crozet and the Rapier contributors, Apache License 2.0.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use this file
// except in compliance with the License. You may obtain a copy of the License at
// http://www.apache.org/licenses/LICENSE-2.0. Unless required by applicable law or agreed to in
// writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.
//! The link tree: its canonical order, its state and its kinematics.

use super::factor::Factor;
use super::joint::{self, ArticulationError, AxisDef, JointKind, LinkDef};
use crate::det_math::DetMath;
use crate::linalg::{Mat3, Quaternion, Transform, Vec3};
use core::ops::Range;

/// Marks a degree of freedom without a scalar coordinate in [`Articulation::dof_coord`].
pub(super) const NO_COORDINATE: u32 = u32::MAX;

/// One link in canonical order, with the kinematic quantities derived from the state.
#[derive(Clone, Debug)]
pub(super) struct Link {
    /// The link's description, with unit frame rotations.
    pub def: LinkDef,
    /// Index of the parent link; `None` for the root.
    pub parent: Option<usize>,
    /// First generalized velocity of the link's joint.
    pub dof: usize,
    /// Number of generalized velocities of the joint.
    pub ndof: usize,
    /// First generalized coordinate of the joint.
    pub coord: usize,
    /// Start of the link's dof list in [`Articulation::anc`].
    pub anc_start: usize,
    /// Length of that list: the dofs of every joint from the root down to this link.
    pub anc_len: usize,
    /// World pose of the link frame.
    pub pose: Transform,
    /// World center of mass.
    pub com: Vec3,
    /// World origin of joint frame B.
    pub anchor: Vec3,
    /// World inertia tensor about the center of mass.
    pub inertia: Mat3,
    /// World linear velocity of the center of mass.
    pub vel: Vec3,
    /// World angular velocity.
    pub omega: Vec3,
    /// Linear velocity the joint adds to frame B's origin, in the world.
    pub joint_lin: Vec3,
    /// Angular velocity the joint adds, in the world.
    pub joint_ang: Vec3,
    /// Scratch: linear acceleration of the center of mass in the bias recursion.
    pub acc_lin: Vec3,
    /// Scratch: angular acceleration in the bias recursion.
    pub acc_ang: Vec3,
    /// External force at the center of mass, in the world.
    pub force: Vec3,
    /// External torque, in the world.
    pub torque: Vec3,
}

/// Accumulated impulses of one degree of freedom's rows, kept between solves to warm start them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct AxisImpulses {
    pub motor: f64,
    pub friction: f64,
    pub lower: f64,
    pub upper: f64,
}

/// A tree of rigid links in reduced coordinates.
///
/// The state is the generalized position ([`Articulation::positions`]) and velocity
/// ([`Articulation::velocities`]) of the joints, so the links cannot come apart at a joint. Links
/// are held in a canonical order that depends only on their keys: the root first, then depth first
/// with siblings by ascending key. Indices, coordinate layout and every sum follow that order,
/// whatever order the links were passed in.
///
/// The derived kinematics (poses, Jacobians, link velocities) always match the state: every call
/// that changes the state refreshes them.
#[derive(Clone, Debug)]
pub struct Articulation {
    pub(super) links: Vec<Link>,
    /// `(key, link index)` sorted by key.
    pub(super) key_index: Vec<(u32, u32)>,
    /// Per link, the ascending dofs of the joints on its path from the root.
    pub(super) anc: Vec<u32>,
    /// Per dof: its settings.
    pub(super) axes: Vec<AxisDef>,
    /// Per dof: its unit axis in the world.
    pub(super) axis_world: Vec<Vec3>,
    /// Per dof: index of the coordinate it integrates directly, or [`NO_COORDINATE`].
    pub(super) dof_coord: Vec<u32>,
    pub(super) q: Vec<f32>,
    pub(super) v: Vec<f32>,
    /// Applied generalized forces.
    pub(super) tau: Vec<f32>,
    /// Per link and dof, the column `[linear at the center of mass, angular]` of the link Jacobian.
    pub(super) jac: Vec<[f32; 6]>,
    /// The generalized mass matrix, row-major, both triangles.
    pub(super) mass: Vec<f64>,
    pub(super) factor: Factor,
    pub(super) impulses: Vec<AxisImpulses>,
    /// Reciprocal of the time one stored impulse covers: impulse times this is a force.
    pub(super) impulse_rate: f64,
    /// Factorization of the 6 × 6 system of an inverse kinematics iteration.
    pub(super) ik_factor: Factor,
    // Scratch, sized at build.
    pub(super) rhs: Vec<f64>,
    pub(super) vel_work: Vec<f64>,
    pub(super) v_half: Vec<f32>,
    pub(super) disp: Vec<f32>,
    /// Coordinates to go back to when a piece of a step is taken back.
    pub(super) q_start: Vec<f32>,
    pub(super) v_start: Vec<f32>,
    pub(super) accel_start: Vec<f64>,
    /// Per dof: whether an inverse kinematics iteration holds it at a limit.
    pub(super) held: Vec<bool>,
    pub(super) row_dofs: Vec<u32>,
    pub(super) row_w: Vec<f64>,
}

fn quat_finite(q: Quaternion) -> bool {
    q.v.is_finite() && q.s.is_finite()
}

fn validate(def: &LinkDef) -> Result<(), ArticulationError> {
    let joint = &def.joint;
    let inertia = def.inertia;
    let finite = def.mass.is_finite()
        && def.center_of_mass.is_finite()
        && inertia.cx.is_finite()
        && inertia.cy.is_finite()
        && inertia.cz.is_finite()
        && joint.parent_frame.p.is_finite()
        && joint.child_frame.p.is_finite()
        && quat_finite(joint.parent_frame.q)
        && quat_finite(joint.child_frame.q);
    if !finite || def.mass < 0.0 {
        return Err(ArticulationError::BadValue(def.key));
    }
    for (k, axis) in joint.axes.iter().enumerate().take(joint.kind.dof_count()) {
        let values = [
            axis.armature,
            axis.damping,
            axis.friction,
            axis.lower,
            axis.upper,
            axis.motor_speed,
            axis.max_motor_force,
        ];
        let negative =
            axis.armature < 0.0 || axis.damping < 0.0 || axis.friction < 0.0 || axis.max_motor_force < 0.0;
        if negative || values.iter().any(|x| !x.is_finite()) {
            return Err(ArticulationError::BadValue(def.key));
        }
        if axis.enable_limit && (joint.kind.scalar_coordinate(k).is_none() || axis.lower > axis.upper) {
            return Err(ArticulationError::BadLimit(def.key));
        }
    }
    Ok(())
}

/// The canonical link order: `(index into defs, parent link index)` with the root first, then depth
/// first with siblings by ascending key.
fn canonical_order(defs: &[LinkDef]) -> Result<Vec<(usize, Option<usize>)>, ArticulationError> {
    let mut by_key: Vec<usize> = (0..defs.len()).collect();
    by_key.sort_unstable_by_key(|&i| defs[i].key);
    for pair in by_key.windows(2) {
        if let [a, b] = *pair
            && defs[a].key == defs[b].key
        {
            return Err(ArticulationError::DuplicateKey(defs[a].key));
        }
    }
    let slot_of = |key: u32| by_key.binary_search_by_key(&key, |&i| defs[i].key).ok();
    let mut root = None;
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); defs.len()];
    for &i in &by_key {
        let def = &defs[i];
        match def.parent {
            None => {
                if root.is_some() {
                    return Err(ArticulationError::SecondRoot(def.key));
                }
                root = Some(i);
            }
            Some(parent) => {
                let Some(slot) = slot_of(parent) else {
                    return Err(ArticulationError::MissingParent {
                        link: def.key,
                        parent,
                    });
                };
                if def.joint.kind == JointKind::Free {
                    return Err(ArticulationError::FreeJointOffRoot(def.key));
                }
                children[slot].push(i);
            }
        }
    }
    let Some(root) = root else {
        return Err(ArticulationError::NoRoot);
    };
    let mut order = Vec::with_capacity(defs.len());
    let mut stack = vec![(root, None)];
    while let Some((i, parent)) = stack.pop() {
        let link = order.len();
        order.push((i, parent));
        if let Some(slot) = slot_of(defs[i].key) {
            for &child in children[slot].iter().rev() {
                stack.push((child, Some(link)));
            }
        }
    }
    if order.len() != defs.len() {
        let mut seen = vec![false; defs.len()];
        for &(i, _) in &order {
            seen[i] = true;
        }
        for &i in &by_key {
            if !seen[i] {
                return Err(ArticulationError::Unreachable(defs[i].key));
            }
        }
    }
    Ok(order)
}

impl Articulation {
    /// Builds an articulation from its links, in any order, at the rest pose (every coordinate zero,
    /// every held rotation the identity) and at rest.
    ///
    /// `math` supplies the sines and cosines of the first kinematics pass; pass the provider the
    /// steps will use.
    ///
    /// # Errors
    ///
    /// An [`ArticulationError`] when the links do not form one tree or a link holds a bad value.
    pub fn new(defs: &[LinkDef], math: &dyn DetMath) -> Result<Self, ArticulationError> {
        if defs.is_empty() {
            return Err(ArticulationError::Empty);
        }
        for def in defs {
            validate(def)?;
        }
        let order = canonical_order(defs)?;

        let mut links = Vec::with_capacity(order.len());
        let mut anc: Vec<u32> = Vec::new();
        let mut axes = Vec::new();
        let mut dof_coord = Vec::new();
        let mut nv = 0usize;
        let mut nq = 0usize;
        for &(i, parent) in &order {
            let mut def = defs[i];
            def.joint.parent_frame.q = def.joint.parent_frame.q.normalize();
            def.joint.child_frame.q = def.joint.child_frame.q.normalize();
            let kind = def.joint.kind;
            let ndof = kind.dof_count();
            let anc_start = anc.len();
            if let Some(p) = parent {
                let parent_link: &Link = &links[p];
                anc.extend_from_within(parent_link.anc_start..parent_link.anc_start + parent_link.anc_len);
            }
            for k in 0..ndof {
                anc.push((nv + k) as u32);
                axes.push(def.joint.axes[k]);
                dof_coord.push(
                    kind.scalar_coordinate(k)
                        .map_or(NO_COORDINATE, |c| (nq + c) as u32),
                );
            }
            links.push(Link {
                def,
                parent,
                dof: nv,
                ndof,
                coord: nq,
                anc_start,
                anc_len: anc.len() - anc_start,
                pose: Transform::IDENTITY,
                com: Vec3::ZERO,
                anchor: Vec3::ZERO,
                inertia: Mat3::ZERO,
                vel: Vec3::ZERO,
                omega: Vec3::ZERO,
                joint_lin: Vec3::ZERO,
                joint_ang: Vec3::ZERO,
                acc_lin: Vec3::ZERO,
                acc_ang: Vec3::ZERO,
                force: Vec3::ZERO,
                torque: Vec3::ZERO,
            });
            nv += ndof;
            nq += kind.coordinate_count();
        }
        let mut key_index: Vec<(u32, u32)> = links
            .iter()
            .enumerate()
            .map(|(i, link)| (link.def.key, i as u32))
            .collect();
        key_index.sort_unstable_by_key(|&(key, _)| key);

        let mut q = vec![0.0; nq];
        for link in &links {
            let range = link.coord..link.coord + link.def.joint.kind.coordinate_count();
            joint::rest_coordinates(link.def.joint.kind, &mut q[range]);
        }
        let link_count = links.len();
        let mut articulation = Self {
            links,
            key_index,
            anc,
            axes,
            axis_world: vec![Vec3::ZERO; nv],
            dof_coord,
            q,
            v: vec![0.0; nv],
            tau: vec![0.0; nv],
            jac: vec![[0.0; 6]; link_count * nv],
            mass: vec![0.0; nv * nv],
            factor: Factor::new(nv),
            impulses: vec![AxisImpulses::default(); nv],
            impulse_rate: 0.0,
            ik_factor: Factor::new(6),
            rhs: vec![0.0; nv],
            vel_work: vec![0.0; nv],
            v_half: vec![0.0; nv],
            disp: vec![0.0; nv],
            q_start: vec![0.0; nq],
            v_start: vec![0.0; nv],
            accel_start: vec![0.0; nv],
            held: vec![false; nv],
            row_dofs: Vec::with_capacity(nv),
            row_w: vec![0.0; nv * nv],
        };
        articulation.update_kinematics(math);
        Ok(articulation)
    }

    /// Number of links.
    #[must_use]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// Number of generalized velocities (degrees of freedom).
    #[must_use]
    pub fn dof_count(&self) -> usize {
        self.v.len()
    }

    /// Number of generalized coordinates. It exceeds [`Articulation::dof_count`] by one for each
    /// rotation held as a quaternion.
    #[must_use]
    pub fn coordinate_count(&self) -> usize {
        self.q.len()
    }

    /// Canonical index of the link with `key`.
    #[must_use]
    pub fn link_index(&self, key: u32) -> Option<usize> {
        let slot = self.key_index.binary_search_by_key(&key, |&(k, _)| k).ok()?;
        self.key_index.get(slot).map(|&(_, index)| index as usize)
    }

    /// The description of link `link`, with its frame rotations normalized.
    ///
    /// # Panics
    ///
    /// When `link` is not below [`Articulation::link_count`]; so do the other per-link accessors.
    #[must_use]
    pub fn link_def(&self, link: usize) -> &LinkDef {
        &self.links[link].def
    }

    /// Canonical index of the parent of `link`; `None` for the root.
    #[must_use]
    pub fn link_parent(&self, link: usize) -> Option<usize> {
        self.links[link].parent
    }

    /// The generalized velocities of the joint of `link`.
    #[must_use]
    pub fn dof_range(&self, link: usize) -> Range<usize> {
        let l = &self.links[link];
        l.dof..l.dof + l.ndof
    }

    /// The generalized coordinates of the joint of `link`.
    #[must_use]
    pub fn coordinate_range(&self, link: usize) -> Range<usize> {
        let l = &self.links[link];
        l.coord..l.coord + l.def.joint.kind.coordinate_count()
    }

    /// The generalized position: each joint's coordinates in canonical link order
    /// (see [`JointKind`] for the layout per joint).
    #[must_use]
    pub fn positions(&self) -> &[f32] {
        &self.q
    }

    /// The generalized velocity, in canonical link order.
    #[must_use]
    pub fn velocities(&self) -> &[f32] {
        &self.v
    }

    /// Replaces the generalized position. Quaternions are renormalized.
    ///
    /// # Errors
    ///
    /// [`ArticulationError::LengthMismatch`] or [`ArticulationError::NotFinite`]; the state is then
    /// unchanged.
    pub fn set_positions(&mut self, q: &[f32], math: &dyn DetMath) -> Result<(), ArticulationError> {
        check_slice(q, self.q.len())?;
        self.q.copy_from_slice(q);
        for link in &self.links {
            let kind = link.def.joint.kind;
            let range = link.coord..link.coord + kind.coordinate_count();
            joint::normalize_coordinates(kind, &mut self.q[range]);
        }
        self.update_kinematics(math);
        Ok(())
    }

    /// Replaces the generalized velocity.
    ///
    /// # Errors
    ///
    /// [`ArticulationError::LengthMismatch`] or [`ArticulationError::NotFinite`]; the state is then
    /// unchanged.
    pub fn set_velocities(&mut self, v: &[f32]) -> Result<(), ArticulationError> {
        check_slice(v, self.v.len())?;
        self.v.copy_from_slice(v);
        link_velocities(&mut self.links, &self.axis_world, &self.v);
        Ok(())
    }

    /// The settings of degree of freedom `dof`.
    ///
    /// # Panics
    ///
    /// When `dof` is not below [`Articulation::dof_count`]; so do the other per-dof accessors.
    #[must_use]
    pub fn axis(&self, dof: usize) -> &AxisDef {
        &self.axes[dof]
    }

    /// The settings of degree of freedom `dof`, to change between steps. Values are used as written:
    /// keep them finite, and non-negative where [`AxisDef`] says a magnitude. A limit on an axis
    /// without a scalar coordinate is ignored.
    pub fn axis_mut(&mut self, dof: usize) -> &mut AxisDef {
        &mut self.axes[dof]
    }

    /// The applied generalized forces, one per degree of freedom. They stay until changed.
    #[must_use]
    pub fn joint_forces(&self) -> &[f32] {
        &self.tau
    }

    /// The applied generalized forces, to change between steps.
    pub fn joint_forces_mut(&mut self) -> &mut [f32] {
        &mut self.tau
    }

    /// Sets the external wrench on `link`: a world force through its center of mass and a world
    /// torque. It stays until changed.
    pub fn set_link_wrench(&mut self, link: usize, force: Vec3, torque: Vec3) {
        let l = &mut self.links[link];
        l.force = force;
        l.torque = torque;
    }

    /// Adds a world force acting at the world point `point` to the external wrench on `link`, using
    /// the link's current pose.
    pub fn add_link_force_at_point(&mut self, link: usize, force: Vec3, point: Vec3) {
        let l = &mut self.links[link];
        l.force += force;
        l.torque += (point - l.com).cross(force);
    }

    /// Removes every external wrench.
    pub fn clear_link_wrenches(&mut self) {
        for link in &mut self.links {
            link.force = Vec3::ZERO;
            link.torque = Vec3::ZERO;
        }
    }

    /// World pose of the frame of `link`.
    #[must_use]
    pub fn link_pose(&self, link: usize) -> Transform {
        self.links[link].pose
    }

    /// World center of mass of `link`.
    #[must_use]
    pub fn link_center_of_mass(&self, link: usize) -> Vec3 {
        self.links[link].com
    }

    /// World linear velocity of the center of mass of `link`.
    #[must_use]
    pub fn link_linear_velocity(&self, link: usize) -> Vec3 {
        self.links[link].vel
    }

    /// World angular velocity of `link`.
    #[must_use]
    pub fn link_angular_velocity(&self, link: usize) -> Vec3 {
        self.links[link].omega
    }

    /// The Jacobian of `link`: one column per degree of freedom, each
    /// `[linear x, y, z, angular x, y, z]` in the world, so that the columns times the generalized
    /// velocity give the velocity of the link's center of mass and its angular velocity. Columns of
    /// joints that are not between the root and the link are zero.
    #[must_use]
    pub fn link_jacobian(&self, link: usize) -> &[[f32; 6]] {
        let nv = self.v.len();
        &self.jac[link * nv..(link + 1) * nv]
    }

    /// Recomputes every derived kinematic quantity from the state.
    pub(super) fn update_kinematics(&mut self, math: &dyn DetMath) {
        self.update_poses(math);
        link_velocities(&mut self.links, &self.axis_world, &self.v);
    }

    /// Forward kinematics and the link Jacobians, root to leaves.
    fn update_poses(&mut self, math: &dyn DetMath) {
        let nv = self.v.len();
        for i in 0..self.links.len() {
            let (done, rest) = self.links.split_at_mut(i);
            let Some(link) = rest.first_mut() else {
                break;
            };
            let parent = link.parent.and_then(|p| done.get(p).map(|l| (p, l)));
            let (parent_pose, parent_com) =
                parent.map_or((Transform::IDENTITY, Vec3::ZERO), |(_, l)| (l.pose, l.com));
            let joint = &link.def.joint;
            let kind = joint.kind;

            // Frame A in the world, then frame B through the joint, then the link frame.
            let a_q = parent_pose.q.mul_quat(joint.parent_frame.q);
            let a_p = parent_pose.apply(joint.parent_frame.p);
            let coords = &self.q[link.coord..link.coord + kind.coordinate_count()];
            let (translation, rotation) = joint::joint_transform(kind, coords, math);
            let b_p = a_p + a_q.rotate(translation);
            let b_q = a_q.mul_quat(rotation);
            let pose_q = b_q.mul_quat(joint.child_frame.q.conjugate());
            let pose_p = b_p - pose_q.rotate(joint.child_frame.p);
            link.pose = Transform::new(pose_p, pose_q);
            link.anchor = b_p;
            link.com = link.pose.apply(link.def.center_of_mass);
            link.inertia = link.def.inertia.rotate_tensor(pose_q.to_matrix());

            // The parent's columns, moved from its center of mass to this one.
            let base = i * nv;
            if let Some((p, parent_link)) = parent {
                let shift = link.com - parent_com;
                let parent_base = p * nv;
                let dofs = &self.anc[parent_link.anc_start..parent_link.anc_start + parent_link.anc_len];
                for &c in dofs {
                    let c = c as usize;
                    let [lx, ly, lz, wx, wy, wz] = self.jac[parent_base + c];
                    let w = Vec3::new(wx, wy, wz);
                    let lin = Vec3::new(lx, ly, lz) + w.cross(shift);
                    self.jac[base + c] = [lin.x, lin.y, lin.z, wx, wy, wz];
                }
            }
            // The joint's own columns: a turn about an axis through frame B's origin, or a slide.
            let arm = link.com - link.anchor;
            for k in 0..link.ndof {
                let c = link.dof + k;
                let axis = a_q.rotate(kind.local_axis(k));
                self.axis_world[c] = axis;
                self.jac[base + c] = if kind.is_angular(k) {
                    let lin = axis.cross(arm);
                    [lin.x, lin.y, lin.z, axis.x, axis.y, axis.z]
                } else {
                    [axis.x, axis.y, axis.z, 0.0, 0.0, 0.0]
                };
            }
        }
    }
}

fn check_slice(values: &[f32], expected: usize) -> Result<(), ArticulationError> {
    if values.len() != expected {
        return Err(ArticulationError::LengthMismatch {
            expected,
            got: values.len(),
        });
    }
    if values.iter().any(|x| !x.is_finite()) {
        return Err(ArticulationError::NotFinite);
    }
    Ok(())
}

/// The link velocities for the generalized velocity `v`, root to leaves.
///
/// With `ω_J` and `v_J` the angular and linear velocity the joint adds, a link turns at
/// `ω_parent + ω_J` and its center of mass moves at
/// `v_parent + ω_parent × (c − c_parent) + v_J + ω_J × (c − anchor)`.
pub(super) fn link_velocities(links: &mut [Link], axis_world: &[Vec3], v: &[f32]) {
    for i in 0..links.len() {
        let (done, rest) = links.split_at_mut(i);
        let Some(link) = rest.first_mut() else {
            break;
        };
        let (parent_vel, parent_omega, parent_com) = link
            .parent
            .and_then(|p| done.get(p))
            .map_or((Vec3::ZERO, Vec3::ZERO, Vec3::ZERO), |l| (l.vel, l.omega, l.com));
        let kind = link.def.joint.kind;
        let mut joint_lin = Vec3::ZERO;
        let mut joint_ang = Vec3::ZERO;
        let dofs = link.dof..link.dof + link.ndof;
        for (k, (axis, speed)) in axis_world[dofs.clone()].iter().zip(&v[dofs]).enumerate() {
            if kind.is_angular(k) {
                joint_ang += axis.scale(*speed);
            } else {
                joint_lin += axis.scale(*speed);
            }
        }
        link.joint_lin = joint_lin;
        link.joint_ang = joint_ang;
        link.omega = parent_omega + joint_ang;
        link.vel = parent_vel
            + parent_omega.cross(link.com - parent_com)
            + joint_lin
            + joint_ang.cross(link.com - link.anchor);
    }
}
