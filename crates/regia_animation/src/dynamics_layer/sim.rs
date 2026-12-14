// SPDX-License-Identifier: MPL-2.0
//! Per-layer deterministic physics world built on `regia_phys_core` (ADR-14316).
//!
//! Each enabled dynamics layer owns one independent `regia_phys_core::World` stepped in
//! `Mode::Strict` with [`PinnedLibm`]. A disabled layer holds no `World` (`None`) and incurs
//! zero evaluation cost.

use std::collections::BTreeMap;

use regia_core::math::Rng;
use regia_phys_core::body::{BodyDef, BodyType, Material, ShapeDef};
use regia_phys_core::constants::PI;
use regia_phys_core::det_math::{Mode, PinnedLibm};
use regia_phys_core::field::gradient_noise_1d;
use regia_phys_core::float::{det_clamp, det_max};
use regia_phys_core::geom::shape::{MassData, Shape};
use regia_phys_core::joint::{
    JointDef, JointId, MotorSettings, MotorState, SixDofAxis, SixDofJointDef, SpringSettings,
    SwingTwistJointDef, SwingType,
};
use regia_phys_core::linalg::{Mat3, Quaternion, Transform, Vec3, sqrt};
use regia_phys_core::ragdoll::inertia::{decompose_principal_moments, recompose_inertia};
use regia_phys_core::world::{BodyId, World, WorldDef};

use crate::pose::Pose;
use crate::skeleton::Skeleton;

use super::shape_guess::{
    anim_quat, anim_vec3, frame_to_transform, inv_mul_transform, inv_transform, mul_transform, phys_vec3,
    quat_from_xyzw, quat_to_xyzw, strict_lerp, strict_rig_transforms, strict_slerp, vec3_from_array,
};
use super::types::{
    ArticulationSpec, AxisMotion, DynamicsBodyKind, DynamicsBodyProps, DynamicsBodyRef, DynamicsGizmo,
    DynamicsLayerError, DynamicsLayerSpec, DynamicsShape, DynamicsSwingType, DynamicsWindSpec,
    JointAxisLimits, JointDriveConfig, LayerBlendMode,
};

/// Active runtime handle for a standalone body inside a dynamics layer's world.
#[derive(Clone, Debug)]
struct RuntimeBody {
    name: String,
    joint_index: usize,
    kind: DynamicsBodyKind,
    body_id: BodyId,
    anchor_id: Option<BodyId>,
    shape_offset_scaled: Transform,
}

/// Active runtime handle for one link of an articulation.
#[derive(Clone, Debug)]
struct RuntimeLink {
    joint_index: usize,
    body_id: BodyId,
    shape_offset_scaled: Transform,
    /// Initial rig transform of this link's joint when the world was built.
    init_joint_xf: Transform,
    /// Joint connecting this link to its parent link (or to the root anchor for link 0).
    joint_id: Option<JointId>,
}

/// Active runtime handle for an articulation chain.
#[derive(Clone, Debug)]
struct RuntimeArticulation {
    name: String,
    root_anchor_id: Option<BodyId>,
    root_parent_joint: Option<usize>,
    init_root_parent_xf: Transform,
    links: Vec<RuntimeLink>,
}

/// Precomputed deterministic turbulence table for one wind field.
#[derive(Clone, Debug)]
struct RuntimeWind {
    enabled: bool,
    direction: Vec3,
    strength: f32,
    turbulence_strength: f32,
    turbulence_frequency: f32,
    turbulence_speed: f32,
    perm: [u8; 256],
}

/// Active runtime handle for an explicit joint (or world-space attractor).
#[derive(Clone, Debug)]
struct RuntimeJoint {
    name: String,
    body_a: BodyId,
    body_b: BodyId,
    local_frame_a: Transform,
    local_frame_b: Transform,
    is_attractor: bool,
}

/// Independent `regia_phys_core::World` instance owned by one enabled dynamics layer.
#[derive(Clone, Debug)]
pub struct DynamicsWorldState {
    // Keep layer enum values compact while retaining one owned simulation world.
    world: Box<World>,
    scale: f32,
    dt: f32,
    step_index: u64,
    bodies: Vec<RuntimeBody>,
    articulations: Vec<RuntimeArticulation>,
    winds: Vec<RuntimeWind>,
    joints: Vec<RuntimeJoint>,
    /// All dynamic bodies in creation order, paired with their per-body velocity caps.
    dynamic_bodies: Vec<(BodyId, f32, f32)>,
}

impl DynamicsWorldState {
    /// Build a fresh `regia_phys_core::World` in [`Mode::Strict`] initialized from `initial_pose`.
    pub fn build(
        spec: &DynamicsLayerSpec,
        skeleton: &Skeleton,
        initial_pose: &Pose,
    ) -> Result<Self, DynamicsLayerError> {
        spec.validate()?;
        let scale = spec.settings.scale;
        let dt = spec.settings.fixed_dt();
        let gravity = if spec.settings.gravity_enabled {
            vec3_from_array(spec.settings.gravity).scale(scale)
        } else {
            Vec3::ZERO
        };

        let world_def = WorldDef {
            gravity,
            substeps: spec.settings.substeps as usize,
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        };
        let mut world = World::new(world_def);
        let init_globals = strict_rig_transforms(skeleton, initial_pose);

        let mut bodies = Vec::with_capacity(spec.bodies.len());
        let mut dynamic_bodies = Vec::new();
        let mut named_bodies: BTreeMap<String, (BodyId, Transform)> = BTreeMap::new();
        let mut colliding_bodies: Vec<BodyId> = Vec::new();
        let mut non_colliding: Vec<BodyId> = Vec::new();
        let mut hidden_anchors: Vec<BodyId> = Vec::new();

        // 1. Standalone bodies (Dynamic, Kinematic, Anchored).
        for body_spec in &spec.bodies {
            let Some(j_u32) = skeleton.joint_index(&body_spec.joint) else {
                return Err(DynamicsLayerError::new(
                    "unknown_body",
                    format!("skeleton has no joint {:?}", body_spec.joint),
                ));
            };
            let joint_index = j_u32 as usize;
            let joint_xf = scale_transform(init_globals[joint_index], scale);
            let shape_offset_scaled = frame_to_transform(&body_spec.shape_offset, scale);
            let body_xf = mul_transform(joint_xf, shape_offset_scaled);

            let phys_type = match body_spec.kind {
                DynamicsBodyKind::Dynamic | DynamicsBodyKind::Anchored => BodyType::Dynamic,
                DynamicsBodyKind::Kinematic => BodyType::Kinematic,
            };
            let body_def = make_body_def(phys_type, body_xf, body_spec.shape, &body_spec.props, scale);
            let body_id = world.create_body(&body_def).map_err(|e| {
                DynamicsLayerError::new(
                    "bad_setting",
                    format!("failed to create body {:?}: {e}", body_spec.name),
                )
            })?;

            if phys_type == BodyType::Dynamic {
                if let Some(com_offset) = body_spec.center_of_mass_offset {
                    let mass = world.mass(body_id);
                    let inertia = world.local_inertia(body_id);
                    let com = world.local_center(body_id) + vec3_from_array(com_offset).scale(scale);
                    let _ = world.set_body_mass_data(
                        body_id,
                        MassData {
                            mass,
                            center: com,
                            inertia,
                        },
                    );
                }
                dynamic_bodies.push((
                    body_id,
                    body_spec.props.max_linear_velocity * scale,
                    body_spec.props.max_angular_velocity,
                ));
            }
            if body_spec.props.enable_collisions {
                colliding_bodies.push(body_id);
            } else {
                non_colliding.push(body_id);
            }

            let anchor_id = if body_spec.kind == DynamicsBodyKind::Anchored {
                let anchor_def = make_anchor_body_def(joint_xf, scale);
                let aid = world.create_body(&anchor_def).map_err(|e| {
                    DynamicsLayerError::new(
                        "bad_setting",
                        format!("failed to create anchor for {:?}: {e}", body_spec.name),
                    )
                })?;
                hidden_anchors.push(aid);

                let frame_a = frame_to_transform(&body_spec.anchor_local_pose0, scale);
                let frame_b_joint = frame_to_transform(&body_spec.anchor_local_pose1, scale);
                let frame_b = inv_mul_transform(shape_offset_scaled, frame_b_joint);
                let six_def = build_six_dof_def(frame_a, frame_b, &body_spec.anchor_joint, false, scale);
                world.create_six_dof_joint(aid, body_id, &six_def).map_err(|e| {
                    DynamicsLayerError::new(
                        "bad_setting",
                        format!("failed to create anchor joint for {:?}: {e:?}", body_spec.name),
                    )
                })?;
                Some(aid)
            } else {
                None
            };

            named_bodies.insert(body_spec.name.clone(), (body_id, shape_offset_scaled));
            bodies.push(RuntimeBody {
                name: body_spec.name.clone(),
                joint_index,
                kind: body_spec.kind,
                body_id,
                anchor_id,
                shape_offset_scaled,
            });
        }

        // 2. Articulations (FK chains of rigid bodies joined by SwingTwist joints).
        let mut articulations = Vec::with_capacity(spec.articulations.len());
        let mut art_link_map: BTreeMap<(String, usize), (BodyId, Transform)> = BTreeMap::new();

        for art in &spec.articulations {
            let runtime_art = build_articulation(
                &mut world,
                art,
                skeleton,
                &init_globals,
                scale,
                &mut dynamic_bodies,
                &mut colliding_bodies,
                &mut non_colliding,
                &mut hidden_anchors,
            )?;
            for (idx, link) in runtime_art.links.iter().enumerate() {
                art_link_map.insert((art.name.clone(), idx), (link.body_id, link.shape_offset_scaled));
            }
            articulations.push(runtime_art);
        }

        // 3. Explicit D6 joints (body-to-body or single-body world attractors).
        let mut joints = Vec::with_capacity(spec.joints.len());
        for joint_spec in &spec.joints {
            let (body_b, shape_off_b) = resolve_body_ref(&joint_spec.actor1, &named_bodies, &art_link_map)?;
            let frame_b_joint = frame_to_transform(&joint_spec.local_pose1, scale);
            let frame_b = inv_mul_transform(shape_off_b, frame_b_joint);

            let (body_a, frame_a, is_attractor) = match &joint_spec.actor0 {
                Some(ref_a) => {
                    let (id_a, shape_off_a) = resolve_body_ref(ref_a, &named_bodies, &art_link_map)?;
                    let frame_a_joint = frame_to_transform(&joint_spec.local_pose0, scale);
                    let frame_a = inv_mul_transform(shape_off_a, frame_a_joint);
                    (id_a, frame_a, false)
                }
                None => {
                    let world_anchor_xf = frame_to_transform(&joint_spec.local_pose0, scale);
                    let aid = world
                        .create_body(&make_anchor_body_def(world_anchor_xf, scale))
                        .map_err(|e| {
                            DynamicsLayerError::new(
                                "bad_setting",
                                format!("failed to create attractor anchor for {:?}: {e}", joint_spec.name),
                            )
                        })?;
                    hidden_anchors.push(aid);
                    (aid, Transform::IDENTITY, true)
                }
            };

            let collide = if is_attractor {
                false
            } else {
                joint_spec.collide_connected
            };
            let six_def = build_six_dof_def(frame_a, frame_b, &joint_spec.limits, collide, scale);
            world
                .create_six_dof_joint(body_a, body_b, &six_def)
                .map_err(|e| {
                    DynamicsLayerError::new(
                        "bad_setting",
                        format!("failed to create joint {:?}: {e:?}", joint_spec.name),
                    )
                })?;

            joints.push(RuntimeJoint {
                name: joint_spec.name.clone(),
                body_a,
                body_b,
                local_frame_a: frame_a,
                local_frame_b: frame_b,
                is_attractor,
            });
        }

        // 4. Suppress collisions for hidden anchors and bodies with `enable_collisions = false`.
        // Placing all non-colliding bodies and hidden anchors in negative collision group `-1`
        // suppresses all pairwise collisions among them in O(1) without filter joints; filter
        // joints are only needed against colliding (group 0) bodies.
        const NO_COLLIDE_GROUP: i32 = -1;
        let filter_def = JointDef::default();
        for &id in hidden_anchors.iter().chain(non_colliding.iter()) {
            world.set_collision_group(id, NO_COLLIDE_GROUP);
            for &other in &colliding_bodies {
                if id != other {
                    let _ = world.create_filter_joint(id, other, &filter_def);
                }
            }
        }

        // 5. Wind fields with deterministic seeded permutation tables.
        let mut winds = Vec::with_capacity(spec.winds.len());
        for (i, w) in spec.winds.iter().enumerate() {
            winds.push(build_runtime_wind(w, spec.settings.seed, i as u64));
        }

        Ok(Self {
            world: Box::new(world),
            scale,
            dt,
            step_index: 0,
            bodies,
            articulations,
            winds,
            joints,
            dynamic_bodies,
        })
    }

    /// Number of fixed simulation steps executed by this world so far.
    #[must_use]
    pub fn step_count(&self) -> u64 {
        self.step_index
    }

    /// Number of rigid bodies currently owned by this layer's world.
    #[must_use]
    pub fn body_count(&self) -> usize {
        self.world.body_count()
    }

    /// Number of joints currently owned by this layer's world.
    #[must_use]
    pub fn joint_count(&self) -> usize {
        self.world.joint_count()
    }

    /// Advance the layer's physics world by one fixed step (`self.dt`) in [`Mode::Strict`]
    /// driven by `input_pose`, then blend the simulated joint transforms onto `out_pose`.
    pub fn step_once(
        &mut self,
        skeleton: &Skeleton,
        input_pose: &Pose,
        out_pose: &mut Pose,
        weight: f32,
        blend_mode: LayerBlendMode,
    ) {
        let _span = tracing::debug_span!("dynamics_layer_step").entered();
        let anim_globals = strict_rig_transforms(skeleton, input_pose);
        let dt = self.dt;
        let scale = self.scale;

        // 1. Drive kinematic bodies and anchored body anchors from incoming animation.
        for body in &self.bodies {
            let joint_xf = scale_transform(anim_globals[body.joint_index], scale);
            match body.kind {
                DynamicsBodyKind::Kinematic => {
                    let target = mul_transform(joint_xf, body.shape_offset_scaled);
                    self.world.set_target_transform(body.body_id, target, dt, true);
                }
                DynamicsBodyKind::Anchored => {
                    if let Some(aid) = body.anchor_id {
                        self.world.set_target_transform(aid, joint_xf, dt, true);
                    }
                }
                DynamicsBodyKind::Dynamic => {}
            }
        }

        // 2. Drive articulation kinematic root anchors and per-link animated target orientations.
        for art in &self.articulations {
            let root_parent_xf = art
                .root_parent_joint
                .map_or(Transform::IDENTITY, |p| anim_globals[p]);
            if let Some(aid) = art.root_anchor_id {
                self.world
                    .set_target_transform(aid, scale_transform(root_parent_xf, scale), dt, true);
            }
            for (i, link) in art.links.iter().enumerate() {
                let Some(jid) = link.joint_id else {
                    continue;
                };
                let (parent_t_q, parent_0_q) = if i == 0 {
                    (root_parent_xf.q, art.init_root_parent_xf.q)
                } else {
                    let prev = &art.links[i - 1];
                    (anim_globals[prev.joint_index].q, prev.init_joint_xf.q)
                };
                let child_t_q = anim_globals[link.joint_index].q;
                let child_0_q = link.init_joint_xf.q;
                // Expected orientation of frame A at time t if parent follows animation.
                let q_frame_a_t = parent_t_q.mul_quat(parent_0_q.inv_mul(child_0_q)).normalize();
                let q_target = q_frame_a_t.inv_mul(child_t_q).normalize();
                let _ = self.world.set_swing_twist_target_orientation(jid, q_target);
            }
        }

        // 3. Apply wind and deterministic gradient-noise turbulence before the step.
        if !self.winds.is_empty() {
            let sim_time = (self.step_index as f64) * f64::from(dt);
            let inv_scale = 1.0 / scale;
            for &(body_id, _, _) in &self.dynamic_bodies {
                let world_com = self.world.center_of_mass(body_id).scale(inv_scale);
                let mut total_force = Vec3::ZERO;
                for wind in &self.winds {
                    if !wind.enabled {
                        continue;
                    }
                    total_force += wind.force_at(world_com, sim_time, scale);
                }
                if total_force.length_squared() > 0.0 {
                    self.world.apply_linear_impulse(body_id, total_force.scale(dt));
                }
            }
        }

        // 4. Step the world in Strict mode with PinnedLibm.
        self.world.step_with_math(dt, &PinnedLibm);
        self.step_index = self.step_index.wrapping_add(1);

        // 5. Enforce per-body linear and angular velocity caps deterministically.
        for &(body_id, max_lin, max_ang) in &self.dynamic_bodies {
            if max_lin > 0.0 {
                let v = self.world.linear_velocity(body_id);
                let len_sq = v.length_squared();
                if len_sq > max_lin * max_lin {
                    let len = sqrt(len_sq);
                    if len > 0.0 {
                        self.world.set_linear_velocity(body_id, v.scale(max_lin / len));
                    }
                }
            }
            if max_ang > 0.0 {
                let w = self.world.angular_velocity(body_id);
                let len_sq = w.length_squared();
                if len_sq > max_ang * max_ang {
                    let len = sqrt(len_sq);
                    if len > 0.0 {
                        self.world.set_angular_velocity(body_id, w.scale(max_ang / len));
                    }
                }
            }
        }

        // 6. Write simulated joint poses back onto `out_pose`.
        self.write_pose(skeleton, input_pose, &anim_globals, out_pose, weight, blend_mode);
    }

    /// Write current simulated transforms onto `out_pose` without stepping.
    pub fn write_pose(
        &self,
        skeleton: &Skeleton,
        input_pose: &Pose,
        anim_globals: &[Transform],
        out_pose: &mut Pose,
        weight: f32,
        blend_mode: LayerBlendMode,
    ) {
        let w = det_clamp(weight, 0.0, 1.0);
        out_pose.clone_from(input_pose);
        if w <= 0.0 {
            return;
        }
        let n = skeleton.len().min(out_pose.len()).min(anim_globals.len());
        let inv_scale = 1.0 / self.scale;

        // Map joint_index -> (simulated rig transform, apply_translation).
        let mut simulated: Vec<Option<(Transform, bool)>> = vec![None; n];
        for body in &self.bodies {
            if body.kind == DynamicsBodyKind::Kinematic || body.joint_index >= n {
                continue;
            }
            let xf = self.read_joint_transform(body.body_id, body.shape_offset_scaled, inv_scale);
            simulated[body.joint_index] = Some((xf, true));
        }
        for art in &self.articulations {
            for (i, link) in art.links.iter().enumerate() {
                if link.joint_index >= n {
                    continue;
                }
                let xf = self.read_joint_transform(link.body_id, link.shape_offset_scaled, inv_scale);
                // Keep exact bone lengths for interior articulation links; allow root translation
                // when the articulation root is unpinned.
                let apply_trans = i == 0 && art.root_anchor_id.is_none();
                simulated[link.joint_index] = Some((xf, apply_trans));
            }
        }

        let mut blended_globals = vec![Transform::IDENTITY; n];
        let mut global_scales = vec![Vec3::new(1.0, 1.0, 1.0); n];
        let mut global_linear = out_pose
            .scales
            .iter()
            .any(|s| s.x != s.y || s.y != s.z)
            .then(|| vec![Mat3::IDENTITY; n]);
        for i in 0..n {
            let parent = skeleton.parent_of(i).filter(|&p| p < i);
            let parent_global = parent.map_or(Transform::IDENTITY, |p| blended_globals[p]);
            let parent_scale = parent.map_or(Vec3::new(1.0, 1.0, 1.0), |p| global_scales[p]);
            let local_scale = phys_vec3(out_pose.scales[i]);
            global_scales[i] = Vec3::new(
                parent_scale.x * local_scale.x,
                parent_scale.y * local_scale.y,
                parent_scale.z * local_scale.z,
            );

            if let Some((sim_xf, apply_trans)) = simulated[i] {
                let anim_xf = anim_globals[i];
                let final_q = match blend_mode {
                    LayerBlendMode::Blend => strict_slerp(anim_xf.q, sim_xf.q, w),
                    LayerBlendMode::Additive => {
                        let delta = anim_xf.q.inv_mul(sim_xf.q).normalize();
                        let scaled = strict_slerp(Quaternion::IDENTITY, delta, w);
                        anim_xf.q.mul_quat(scaled).normalize()
                    }
                    LayerBlendMode::Subtractive => {
                        let delta = sim_xf.q.inv_mul(anim_xf.q).normalize();
                        let scaled = strict_slerp(Quaternion::IDENTITY, delta, w);
                        anim_xf.q.mul_quat(scaled).normalize()
                    }
                };
                let local_q = parent_global.q.inv_mul(final_q).normalize();
                out_pose.rotations[i] = anim_quat(local_q);

                if apply_trans {
                    let final_p = match blend_mode {
                        LayerBlendMode::Blend => strict_lerp(anim_xf.p, sim_xf.p, w),
                        LayerBlendMode::Additive => anim_xf.p + (sim_xf.p - anim_xf.p).scale(w),
                        LayerBlendMode::Subtractive => anim_xf.p - (sim_xf.p - anim_xf.p).scale(w),
                    };
                    let unscaled_local = parent_global.q.inv_rotate(final_p - parent_global.p);
                    let local_p = Vec3::new(
                        safe_div(unscaled_local.x, parent_scale.x),
                        safe_div(unscaled_local.y, parent_scale.y),
                        safe_div(unscaled_local.z, parent_scale.z),
                    );
                    let local_p = if let Some(linear) = &global_linear {
                        let matrix = parent.map_or(Mat3::IDENTITY, |p| linear[p]);
                        if matrix.determinant().abs() > regia_phys_core::linalg::TINY_SQ {
                            matrix.inverse().mul_v(final_p - parent_global.p)
                        } else {
                            // A singular parent cannot represent an arbitrary rig-space displacement.
                            phys_vec3(input_pose.translations[i])
                        }
                    } else {
                        local_p
                    };
                    out_pose.translations[i] = anim_vec3(local_p);
                }
            }

            let lt = phys_vec3(out_pose.translations[i]);
            let lq = Quaternion::new(
                Vec3::new(
                    out_pose.rotations[i].x,
                    out_pose.rotations[i].y,
                    out_pose.rotations[i].z,
                ),
                out_pose.rotations[i].w,
            )
            .normalize();
            let scaled_t = Vec3::new(
                lt.x * parent_scale.x,
                lt.y * parent_scale.y,
                lt.z * parent_scale.z,
            );
            let translated = if let Some(linear) = &mut global_linear {
                let matrix = parent.map_or(Mat3::IDENTITY, |p| linear[p]);
                linear[i] = matrix.mul_m(lq.to_matrix().mul_m(Mat3::diagonal(
                    local_scale.x,
                    local_scale.y,
                    local_scale.z,
                )));
                matrix.mul_v(lt)
            } else {
                parent_global.q.rotate(scaled_t)
            };
            blended_globals[i] = Transform::new(
                parent_global.p + translated,
                parent_global.q.mul_quat(lq).normalize(),
            );
        }
    }

    /// Generate live viewport gizmos from the simulated physics world.
    #[must_use]
    pub fn gizmos(&self, spec: &DynamicsLayerSpec) -> Vec<DynamicsGizmo> {
        if !spec.settings.show_gizmos {
            return Vec::new();
        }
        let inv_scale = 1.0 / self.scale;
        let mut out = Vec::new();

        for (rt, bspec) in self.bodies.iter().zip(&spec.bodies) {
            let xf = self.world.transform(rt.body_id);
            out.push(DynamicsGizmo::Shape {
                id: format!("body:{}", rt.name),
                label: rt.name.clone(),
                joint: bspec.joint.clone(),
                kind: rt.kind,
                shape: bspec.shape,
                position: xf.p.scale(inv_scale).to_array(),
                rotation: quat_to_xyzw(xf.q),
            });
            if let Some(aid) = rt.anchor_id {
                let a_xf = self.world.transform(aid);
                out.push(DynamicsGizmo::Joint {
                    id: format!("anchor:{}", rt.name),
                    label: format!("{} anchor", rt.name),
                    position_a: a_xf
                        .apply(frame_to_transform(&bspec.anchor_local_pose0, self.scale).p)
                        .scale(inv_scale)
                        .to_array(),
                    position_b: xf
                        .apply(
                            inv_mul_transform(
                                rt.shape_offset_scaled,
                                frame_to_transform(&bspec.anchor_local_pose1, self.scale),
                            )
                            .p,
                        )
                        .scale(inv_scale)
                        .to_array(),
                    is_attractor: false,
                });
            }
        }

        for (rt_art, aspec) in self.articulations.iter().zip(&spec.articulations) {
            for (idx, (rt_link, lspec)) in rt_art.links.iter().zip(&aspec.links).enumerate() {
                let xf = self.world.transform(rt_link.body_id);
                out.push(DynamicsGizmo::Shape {
                    id: format!("articulation:{}:{idx}", rt_art.name),
                    label: format!("{}[{idx}] ({})", rt_art.name, lspec.joint),
                    joint: lspec.joint.clone(),
                    kind: DynamicsBodyKind::Dynamic,
                    shape: lspec.shape,
                    position: xf.p.scale(inv_scale).to_array(),
                    rotation: quat_to_xyzw(xf.q),
                });
            }
        }

        for w in &spec.winds {
            if !w.enabled {
                continue;
            }
            let dir = quat_from_xyzw(w.frame.rotation).rotate(Vec3::Z).normalize();
            out.push(DynamicsGizmo::Wind {
                id: format!("wind:{}", w.name),
                label: w.name.clone(),
                origin: w.frame.position,
                direction: dir.to_array(),
                strength: w.strength,
                turbulence_strength: w.turbulence_strength,
            });
        }

        for j in &self.joints {
            let pa = self
                .world
                .transform(j.body_a)
                .apply(j.local_frame_a.p)
                .scale(inv_scale);
            let pb = self
                .world
                .transform(j.body_b)
                .apply(j.local_frame_b.p)
                .scale(inv_scale);
            out.push(DynamicsGizmo::Joint {
                id: format!("joint:{}", j.name),
                label: j.name.clone(),
                position_a: pa.to_array(),
                position_b: pb.to_array(),
                is_attractor: j.is_attractor,
            });
        }

        out
    }

    fn read_joint_transform(
        &self,
        body_id: BodyId,
        shape_offset_scaled: Transform,
        inv_scale: f32,
    ) -> Transform {
        let body_xf = self.world.transform(body_id);
        let joint_scaled = mul_transform(body_xf, inv_transform(shape_offset_scaled));
        Transform::new(joint_scaled.p.scale(inv_scale), joint_scaled.q.normalize())
    }
}

/// Generate viewport gizmos directly from `spec` and a `pose` without instantiating a `World`.
#[must_use]
pub fn preview_gizmos(spec: &DynamicsLayerSpec, skeleton: &Skeleton, pose: &Pose) -> Vec<DynamicsGizmo> {
    if !spec.settings.show_gizmos {
        return Vec::new();
    }
    let globals = strict_rig_transforms(skeleton, pose);
    let mut out = Vec::new();
    let mut body_positions: BTreeMap<String, Transform> = BTreeMap::new();
    let mut art_positions: BTreeMap<(String, usize), Transform> = BTreeMap::new();

    for b in &spec.bodies {
        if let Some(j) = skeleton.joint_index(&b.joint).map(|i| i as usize)
            && j < globals.len()
        {
            let shape_xf = mul_transform(globals[j], frame_to_transform(&b.shape_offset, 1.0));
            body_positions.insert(b.name.clone(), globals[j]);
            out.push(DynamicsGizmo::Shape {
                id: format!("body:{}", b.name),
                label: b.name.clone(),
                joint: b.joint.clone(),
                kind: b.kind,
                shape: b.shape,
                position: shape_xf.p.to_array(),
                rotation: quat_to_xyzw(shape_xf.q),
            });
            if b.kind == DynamicsBodyKind::Anchored {
                out.push(DynamicsGizmo::Joint {
                    id: format!("anchor:{}", b.name),
                    label: format!("{} anchor", b.name),
                    position_a: globals[j]
                        .apply(vec3_from_array(b.anchor_local_pose0.position))
                        .to_array(),
                    position_b: globals[j]
                        .apply(vec3_from_array(b.anchor_local_pose1.position))
                        .to_array(),
                    is_attractor: false,
                });
            }
        }
    }

    for art in &spec.articulations {
        for (idx, link) in art.links.iter().enumerate() {
            if let Some(j) = skeleton.joint_index(&link.joint).map(|i| i as usize)
                && j < globals.len()
            {
                let shape_xf = mul_transform(globals[j], frame_to_transform(&link.shape_offset, 1.0));
                art_positions.insert((art.name.clone(), idx), globals[j]);
                out.push(DynamicsGizmo::Shape {
                    id: format!("articulation:{}:{idx}", art.name),
                    label: format!("{}[{idx}] ({})", art.name, link.joint),
                    joint: link.joint.clone(),
                    kind: DynamicsBodyKind::Dynamic,
                    shape: link.shape,
                    position: shape_xf.p.to_array(),
                    rotation: quat_to_xyzw(shape_xf.q),
                });
            }
        }
    }

    for w in &spec.winds {
        if !w.enabled {
            continue;
        }
        let dir = quat_from_xyzw(w.frame.rotation).rotate(Vec3::Z).normalize();
        out.push(DynamicsGizmo::Wind {
            id: format!("wind:{}", w.name),
            label: w.name.clone(),
            origin: w.frame.position,
            direction: dir.to_array(),
            strength: w.strength,
            turbulence_strength: w.turbulence_strength,
        });
    }

    let joint_frame = |body: &DynamicsBodyRef| match body {
        DynamicsBodyRef::Body(name) => body_positions.get(name).copied(),
        DynamicsBodyRef::ArticulationLink {
            articulation,
            link_index,
        } => art_positions.get(&(articulation.clone(), *link_index)).copied(),
    };
    for j in &spec.joints {
        let Some(frame_b) = joint_frame(&j.actor1) else {
            continue;
        };
        let pb = frame_b.apply(vec3_from_array(j.local_pose1.position));
        let pa = match &j.actor0 {
            Some(actor) => {
                let Some(frame_a) = joint_frame(actor) else {
                    continue;
                };
                frame_a.apply(vec3_from_array(j.local_pose0.position))
            }
            None => vec3_from_array(j.local_pose0.position),
        };
        out.push(DynamicsGizmo::Joint {
            id: format!("joint:{}", j.name),
            label: j.name.clone(),
            position_a: pa.to_array(),
            position_b: pb.to_array(),
            is_attractor: j.actor0.is_none(),
        });
    }

    out
}

impl RuntimeWind {
    fn force_at(&self, pos: Vec3, sim_time: f64, scale: f32) -> Vec3 {
        let base = self.direction.scale(self.strength * scale);
        if self.turbulence_strength <= 0.0 || self.turbulence_frequency <= 0.0 {
            return base;
        }
        let freq = f64::from(self.turbulence_frequency);
        let adv = sim_time * f64::from(self.turbulence_speed);
        let nx = gradient_noise_1d(f64::from(pos.x) * freq + adv + 11.3, &self.perm);
        let ny = gradient_noise_1d(f64::from(pos.y) * freq + adv + 53.7, &self.perm);
        let nz = gradient_noise_1d(f64::from(pos.z) * freq + adv + 97.1, &self.perm);
        let turb = Vec3::new(nx, ny, nz).scale(self.turbulence_strength * scale);
        base + turb
    }
}

fn build_runtime_wind(spec: &DynamicsWindSpec, layer_seed: u64, index: u64) -> RuntimeWind {
    let mixed_seed = layer_seed
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(spec.seed.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ (spec.seed.rotate_left(17));
    let mut rng = Rng::with_stream(
        mixed_seed,
        Rng::DEFAULT_STREAM.wrapping_add(index.wrapping_mul(0x9e37_79b9_7f4a_7c15)),
    );
    let mut perm = [0u8; 256];
    for (i, slot) in perm.iter_mut().enumerate() {
        *slot = i as u8;
    }
    for i in (1..256).rev() {
        let j = rng.range(0..=i);
        perm.swap(i, j);
    }
    let direction = quat_from_xyzw(spec.frame.rotation).rotate(Vec3::Z).normalize();
    RuntimeWind {
        enabled: spec.enabled,
        direction,
        strength: spec.strength,
        turbulence_strength: spec.turbulence_strength,
        turbulence_frequency: spec.turbulence_frequency,
        turbulence_speed: spec.turbulence_speed,
        perm,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_articulation(
    world: &mut World,
    art: &ArticulationSpec,
    skeleton: &Skeleton,
    init_globals: &[Transform],
    scale: f32,
    dynamic_bodies: &mut Vec<(BodyId, f32, f32)>,
    colliding_bodies: &mut Vec<BodyId>,
    non_colliding: &mut Vec<BodyId>,
    hidden_anchors: &mut Vec<BodyId>,
) -> Result<RuntimeArticulation, DynamicsLayerError> {
    let mut joint_indices = Vec::with_capacity(art.links.len());
    for link in &art.links {
        let Some(j) = skeleton.joint_index(&link.joint) else {
            return Err(DynamicsLayerError::new(
                "bad_chain",
                format!(
                    "articulation {:?} references unknown joint {:?}",
                    art.name, link.joint
                ),
            ));
        };
        joint_indices.push(j as usize);
    }

    let root_parent_joint = skeleton.parent_of(joint_indices[0]);
    let init_root_parent_xf = root_parent_joint.map_or(Transform::IDENTITY, |p| init_globals[p]);
    let root_anchor_id = if art.pin_root {
        let aid = world
            .create_body(&make_anchor_body_def(
                scale_transform(init_root_parent_xf, scale),
                scale,
            ))
            .map_err(|e| {
                DynamicsLayerError::new(
                    "bad_setting",
                    format!("failed to create root anchor for {:?}: {e}", art.name),
                )
            })?;
        hidden_anchors.push(aid);
        Some(aid)
    } else {
        None
    };

    let mut links = Vec::with_capacity(art.links.len());
    for (i, link) in art.links.iter().enumerate() {
        let joint_index = joint_indices[i];
        let init_joint_xf = init_globals[joint_index];
        let joint_xf_scaled = scale_transform(init_joint_xf, scale);
        let shape_offset_scaled = frame_to_transform(&link.shape_offset, scale);
        let body_xf = mul_transform(joint_xf_scaled, shape_offset_scaled);

        let body_def = make_body_def(BodyType::Dynamic, body_xf, link.shape, &link.props, scale);
        let body_id = world.create_body(&body_def).map_err(|e| {
            DynamicsLayerError::new(
                "bad_setting",
                format!("failed to create link {i} of articulation {:?}: {e}", art.name),
            )
        })?;
        dynamic_bodies.push((
            body_id,
            link.props.max_linear_velocity * scale,
            link.props.max_angular_velocity,
        ));
        if link.props.enable_collisions {
            colliding_bodies.push(body_id);
        } else {
            non_colliding.push(body_id);
        }

        links.push(RuntimeLink {
            joint_index,
            body_id,
            shape_offset_scaled,
            init_joint_xf,
            joint_id: None,
        });
    }

    // Condition principal inertia tensors bottom-up so thin chains stay numerically stable.
    if art.stabilize_inertia {
        condition_chain_inertia(world, &links);
    }

    // Connect root link to kinematic root anchor (if pinned) and each child link to its parent.
    let swing_type = map_swing_type(art.swing_type);
    for i in 0..links.len() {
        let link_spec = &art.links[i];
        let joint_xf_scaled = scale_transform(links[i].init_joint_xf, scale);
        let frame_b = inv_transform(links[i].shape_offset_scaled);

        let parent_body_and_frame = if i == 0 {
            root_anchor_id.map(|aid| {
                let anchor_xf = scale_transform(init_root_parent_xf, scale);
                (aid, inv_mul_transform(anchor_xf, joint_xf_scaled))
            })
        } else {
            let prev = &links[i - 1];
            let prev_body_xf = mul_transform(
                scale_transform(prev.init_joint_xf, scale),
                prev.shape_offset_scaled,
            );
            Some((prev.body_id, inv_mul_transform(prev_body_xf, joint_xf_scaled)))
        };

        if let Some((parent_id, frame_a)) = parent_body_and_frame {
            let st_def = build_swing_twist_def(
                frame_a,
                frame_b,
                link_spec.twist,
                link_spec.swing1,
                link_spec.swing2,
                swing_type,
                art.angular_drive,
            );
            let jid = world
                .create_swing_twist_joint(parent_id, links[i].body_id, &st_def)
                .map_err(|e| {
                    DynamicsLayerError::new(
                        "bad_setting",
                        format!(
                            "failed to create link {i} joint of articulation {:?}: {e:?}",
                            art.name
                        ),
                    )
                })?;
            links[i].joint_id = Some(jid);
        }
    }

    Ok(RuntimeArticulation {
        name: art.name.clone(),
        root_anchor_id,
        root_parent_joint,
        init_root_parent_xf,
        links,
    })
}

/// Condition link inertia tensors bottom-up using principal-moment eigendecomposition so thin
/// or high-aspect-ratio chains remain stable under soft-step constraints.
fn condition_chain_inertia(world: &mut World, links: &[RuntimeLink]) {
    if links.is_empty() {
        return;
    }
    const MAX_ASPECT_RATIO: f32 = 10.0;
    const CHILD_MOMENT_FLOOR_RATIO: f32 = 0.25;

    let mut child_max_moment = 0.0_f32;
    for link in links.iter().rev() {
        let inertia = world.local_inertia(link.body_id);
        let Some((rot, diag)) = decompose_principal_moments(inertia) else {
            continue;
        };
        let min_floor = det_max(diag.x / MAX_ASPECT_RATIO, 1e-6);
        let child_floor = child_max_moment * CHILD_MOMENT_FLOOR_RATIO;
        let floor = det_max(min_floor, child_floor);
        let conditioned = Vec3::new(
            det_max(diag.x, floor),
            det_max(diag.y, floor),
            det_max(diag.z, floor),
        );
        child_max_moment = conditioned.x;

        if conditioned != diag {
            let mass_data = MassData {
                mass: world.mass(link.body_id),
                center: world.local_center(link.body_id),
                inertia: recompose_inertia(rot, conditioned),
            };
            let _ = world.set_body_mass_data(link.body_id, mass_data);
        }
    }
}

fn build_phys_shape(shape: DynamicsShape, scale: f32) -> Shape {
    match shape {
        DynamicsShape::Sphere { radius } => Shape::sphere(Vec3::ZERO, radius * scale),
        DynamicsShape::Box {
            half_width,
            half_height,
            half_depth,
        } => Shape::cuboid(half_width * scale, half_height * scale, half_depth * scale),
        DynamicsShape::Capsule { radius, half_height } => Shape::capsule(
            Vec3::new(0.0, -half_height * scale, 0.0),
            Vec3::new(0.0, half_height * scale, 0.0),
            radius * scale,
        ),
    }
}

fn make_body_def(
    body_type: BodyType,
    xf: Transform,
    shape: DynamicsShape,
    props: &DynamicsBodyProps,
    scale: f32,
) -> BodyDef {
    let mut shape_def = ShapeDef::new(build_phys_shape(shape, scale));
    shape_def.density = props.density;
    shape_def.material = Material {
        friction: props.friction,
        restitution: props.restitution,
        rolling_resistance: 0.0,
        tangent_velocity: Vec3::ZERO,
    };
    let mut def = BodyDef::new(body_type, xf.p, shape_def);
    def.rotation = xf.q.normalize();
    def.linear_damping = props.linear_damping;
    def.angular_damping = props.angular_damping;
    def.gravity_scale = if props.disable_gravity { 0.0 } else { 1.0 };
    def.enable_sleep = false;
    def.continuous = false;
    def
}

fn make_anchor_body_def(xf: Transform, scale: f32) -> BodyDef {
    let shape_def = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.02 * scale));
    let mut def = BodyDef::new(BodyType::Kinematic, xf.p, shape_def);
    def.rotation = xf.q.normalize();
    def.enable_sleep = false;
    def.continuous = false;
    def
}

fn map_swing_type(st: DynamicsSwingType) -> SwingType {
    match st {
        DynamicsSwingType::Cone => SwingType::Cone,
        DynamicsSwingType::Pyramid => SwingType::Pyramid,
    }
}

fn build_motor_settings(drive: JointDriveConfig, is_angular: bool) -> MotorSettings {
    let spring = SpringSettings::stiffness_and_damping(drive.stiffness, drive.damping);
    let mut ms = MotorSettings {
        spring,
        ..MotorSettings::default()
    };
    if is_angular {
        ms.set_torque_limit(drive.max_force);
    } else {
        ms.set_force_limit(drive.max_force);
    }
    ms
}

fn build_six_dof_def(
    frame_a: Transform,
    frame_b: Transform,
    limits: &JointAxisLimits,
    collide_connected: bool,
    scale: f32,
) -> SixDofJointDef {
    let mut def = SixDofJointDef {
        base: JointDef {
            local_frame_a: frame_a,
            local_frame_b: frame_b,
            collide_connected,
            ..JointDef::default()
        },
        swing_type: map_swing_type(limits.swing_type),
        target_position: vec3_from_array(limits.drive_target_position).scale(scale),
        target_orientation: quat_from_xyzw(limits.drive_target_rotation),
        ..SixDofJointDef::default()
    };

    let lin_motor = build_motor_settings(limits.linear_drive, false);
    let ang_motor = build_motor_settings(limits.angular_drive, true);

    let axes = [
        (SixDofAxis::TranslationX, limits.translate_x, false),
        (SixDofAxis::TranslationY, limits.translate_y, false),
        (SixDofAxis::TranslationZ, limits.translate_z, false),
        (SixDofAxis::RotationX, limits.twist, true),
        (SixDofAxis::RotationY, limits.swing1, true),
        (SixDofAxis::RotationZ, limits.swing2, true),
    ];

    for (axis, motion, is_rot) in axes {
        match motion {
            AxisMotion::Locked => def.make_fixed_axis(axis),
            AxisMotion::Free => def.make_free_axis(axis),
            AxisMotion::Limited { low, high } => {
                if is_rot {
                    def.set_limited_axis(axis, low, high);
                } else {
                    def.set_limited_axis(axis, low * scale, high * scale);
                }
            }
        }
        let idx = axis.index();
        if is_rot {
            def.motor_settings[idx] = ang_motor;
            if motion != AxisMotion::Locked && limits.angular_drive.is_active() {
                def.motor_state[idx] = MotorState::Position;
            }
        } else {
            def.motor_settings[idx] = lin_motor;
            if motion != AxisMotion::Locked && limits.linear_drive.is_active() {
                def.motor_state[idx] = MotorState::Position;
            }
        }
    }

    def
}

fn build_swing_twist_def(
    frame_a: Transform,
    frame_b: Transform,
    twist: AxisMotion,
    swing1: AxisMotion,
    swing2: AxisMotion,
    swing_type: SwingType,
    angular_drive: JointDriveConfig,
) -> SwingTwistJointDef {
    let (twist_min, twist_max) = match twist {
        AxisMotion::Locked => (0.0, 0.0),
        AxisMotion::Free => (-PI, PI),
        AxisMotion::Limited { low, high } => (det_clamp(low, -PI, PI), det_clamp(high, -PI, PI)),
    };
    let plane_half = match swing1 {
        AxisMotion::Locked => 0.0,
        AxisMotion::Free => PI,
        AxisMotion::Limited { low, high } => det_clamp(det_max(low.abs(), high.abs()), 0.0, PI),
    };
    let normal_half = match swing2 {
        AxisMotion::Locked => 0.0,
        AxisMotion::Free => PI,
        AxisMotion::Limited { low, high } => det_clamp(det_max(low.abs(), high.abs()), 0.0, PI),
    };

    let motor = build_motor_settings(angular_drive, true);
    let active = angular_drive.is_active();
    let swing_state = if active && (swing1 != AxisMotion::Locked || swing2 != AxisMotion::Locked) {
        MotorState::Position
    } else {
        MotorState::Off
    };
    let twist_state = if active && twist != AxisMotion::Locked {
        MotorState::Position
    } else {
        MotorState::Off
    };

    SwingTwistJointDef {
        base: JointDef {
            local_frame_a: frame_a,
            local_frame_b: frame_b,
            collide_connected: false,
            ..JointDef::default()
        },
        swing_type,
        normal_half_cone_angle: normal_half,
        plane_half_cone_angle: plane_half,
        twist_min_angle: twist_min,
        twist_max_angle: twist_max,
        max_friction_torque: 0.0,
        swing_motor_settings: motor,
        twist_motor_settings: motor,
        swing_motor_state: swing_state,
        twist_motor_state: twist_state,
        target_angular_velocity: Vec3::ZERO,
        target_orientation: Quaternion::IDENTITY,
    }
}

fn resolve_body_ref(
    body_ref: &DynamicsBodyRef,
    named_bodies: &BTreeMap<String, (BodyId, Transform)>,
    art_links: &BTreeMap<(String, usize), (BodyId, Transform)>,
) -> Result<(BodyId, Transform), DynamicsLayerError> {
    match body_ref {
        DynamicsBodyRef::Body(name) => named_bodies
            .get(name)
            .copied()
            .ok_or_else(|| DynamicsLayerError::new("unknown_body", format!("layer has no body {name:?}"))),
        DynamicsBodyRef::ArticulationLink {
            articulation,
            link_index,
        } => art_links
            .get(&(articulation.clone(), *link_index))
            .copied()
            .ok_or_else(|| {
                DynamicsLayerError::new(
                    "unknown_articulation",
                    format!("articulation {articulation:?} has no link {link_index}"),
                )
            }),
    }
}

#[inline]
fn scale_transform(xf: Transform, scale: f32) -> Transform {
    Transform::new(xf.p.scale(scale), xf.q.normalize())
}

#[inline]
fn safe_div(num: f32, denom: f32) -> f32 {
    if denom.abs() > 1e-6 { num / denom } else { num }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dynamics_layer::{DynamicsBodySpec, DynamicsWindSpec};
    use crate::skeleton::LocalBind;

    #[test]
    fn world_snapshot_restore_preserves_wind_and_continuation() {
        let sk = Skeleton::from_local_bind(vec!["tip".into()], vec![None], vec![LocalBind::default()])
            .expect("skeleton");
        let pose = sk.bind_pose_pose();
        let mut spec = DynamicsLayerSpec::default();
        spec.bodies.push(DynamicsBodySpec::dynamic(
            "tip",
            "tip",
            DynamicsShape::Sphere { radius: 0.1 },
        ));
        spec.winds.push(DynamicsWindSpec::default());
        let mut state = DynamicsWorldState::build(&spec, &sk, &pose).expect("state");
        let mut output = pose.clone();
        for _ in 0..7 {
            state.step_once(&sk, &pose, &mut output, 1.0, LayerBlendMode::Blend);
        }
        let bytes =
            regia_phys_core::state::snapshot(state.world.as_ref(), state.step_index).expect("snapshot");
        let (tick, restored) = regia_phys_core::state::restore(&bytes).expect("restore");
        assert_eq!(tick, state.step_index);
        let mut resumed = state.clone();
        *resumed.world = restored;
        assert_eq!(
            regia_phys_core::state::snapshot(resumed.world.as_ref(), tick).expect("snapshot"),
            bytes
        );
        for _ in 0..23 {
            let mut other = pose.clone();
            state.step_once(&sk, &pose, &mut output, 1.0, LayerBlendMode::Blend);
            resumed.step_once(&sk, &pose, &mut other, 1.0, LayerBlendMode::Blend);
            assert_eq!(output, other);
            assert_eq!(
                regia_phys_core::state::snapshot(state.world.as_ref(), state.step_index)
                    .expect("original snapshot"),
                regia_phys_core::state::snapshot(resumed.world.as_ref(), resumed.step_index)
                    .expect("resumed snapshot")
            );
        }
    }
}
