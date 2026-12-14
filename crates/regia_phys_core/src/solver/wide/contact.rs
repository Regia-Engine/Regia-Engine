// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/contact_solver_wide.inl, MIT licence.
//! The canonical wide contact solver (`prepare`, `warm_start`, `push`, `relax`, `restitution`,
//! `store`), generic over [`SimdWide`].
//!
//! Colored contacts in both [`crate::Mode::Strict`] and [`crate::Mode::Fast`] execute this kernel:
//! `Mode::Strict` runs it single-threaded on [`super::simd::ScalarW4`]; `Mode::Fast` runs it on
//! hardware SIMD lanes (`Sse2W4`, `Avx2W8`, `NeonW4`) and across worker threads. Overflow contacts
//! stay on the scalar overflow solver ([`crate::solver::contact`]).

use crate::body::{Body, NULL};
use crate::constants::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, MAX_MANIFOLD_POINTS, MIN_FRICTION_WEIGHT, SPECULATIVE_DISTANCE,
    TOI_RIGID_SEPARATION_LIMIT,
};
use crate::contact::Contact;
use crate::island::AWAKE_SET;
use crate::linalg::Vec3;
use crate::solver::sync_buf::SyncSlice;
use crate::solver::wide::lanes::{MAX_SIMD_WIDTH, SimdWide, SymMatrix2W, SymMatrix3W, Vec2W, Vec3W};
use crate::solver::{BodyState, StepContext};

/// One contact point stored in SoA form across `W::LANES` contacts
/// (Box3D's `b3ContactConstraintPointWide`).
#[derive(Clone, Copy)]
pub(crate) struct ContactConstraintPointW<W: SimdWide> {
    pub anchor_a: Vec3W<W>,
    pub anchor_b: Vec3W<W>,
    pub base_separation: W::Float,
    pub normal_impulse: W::Float,
    pub total_normal_impulse: W::Float,
    pub normal_mass: W::Float,
    pub lever_arm: W::Float,
    pub relative_velocity: W::Float,
    pub restitution_impulse: W::Float,
}

impl<W: SimdWide> ContactConstraintPointW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            anchor_a: Vec3W::zero(),
            anchor_b: Vec3W::zero(),
            base_separation: z,
            normal_impulse: z,
            total_normal_impulse: z,
            normal_mass: z,
            lever_arm: z,
            relative_velocity: z,
            restitution_impulse: z,
        }
    }
}

/// One wide group of up to `W::LANES` single-manifold contacts from the same graph color
/// (Box3D's `b3ConvexConstraintWide`).
#[derive(Clone, Copy)]
pub(crate) struct ContactConstraintW<W: SimdWide> {
    /// 1-based awake body indices (0 = static / inactive lane).
    pub index_a: [i32; MAX_SIMD_WIDTH],
    pub index_b: [i32; MAX_SIMD_WIDTH],
    /// Contact ids in `World::contacts` (`NULL` for inactive padding lanes).
    pub contact_ids: [i32; MAX_SIMD_WIDTH],
    pub inv_mass_a: W::Float,
    pub inv_mass_b: W::Float,
    pub inv_i_a: SymMatrix3W<W>,
    pub inv_i_b: SymMatrix3W<W>,
    pub rolling_mass: SymMatrix3W<W>,
    pub friction: W::Float,
    pub rolling_resistance: W::Float,
    pub restitution: W::Float,
    pub normal: Vec3W<W>,
    pub tangent1: Vec3W<W>,
    pub tangent2: Vec3W<W>,
    pub center_a: Vec3W<W>,
    pub center_b: Vec3W<W>,
    pub twist_mass: W::Float,
    pub twist_impulse: W::Float,
    pub tangent_mass: SymMatrix2W<W>,
    pub friction_impulse: Vec2W<W>,
    pub rolling_impulse: Vec3W<W>,
    pub rolling_mask: W::Float,
    pub tangent_velocity1: W::Float,
    pub tangent_velocity2: W::Float,
    pub point_count: usize,
    pub points: [ContactConstraintPointW<W>; MAX_MANIFOLD_POINTS],
}

impl<W: SimdWide> ContactConstraintW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            index_a: [0; MAX_SIMD_WIDTH],
            index_b: [0; MAX_SIMD_WIDTH],
            contact_ids: [NULL; MAX_SIMD_WIDTH],
            inv_mass_a: z,
            inv_mass_b: z,
            inv_i_a: SymMatrix3W::zero(),
            inv_i_b: SymMatrix3W::zero(),
            rolling_mass: SymMatrix3W::zero(),
            friction: z,
            rolling_resistance: z,
            restitution: z,
            normal: Vec3W::zero(),
            tangent1: Vec3W::zero(),
            tangent2: Vec3W::zero(),
            center_a: Vec3W::zero(),
            center_b: Vec3W::zero(),
            twist_mass: z,
            twist_impulse: z,
            tangent_mass: SymMatrix2W::zero(),
            friction_impulse: Vec2W::zero(),
            rolling_impulse: Vec3W::zero(),
            rolling_mask: z,
            tangent_velocity1: z,
            tangent_velocity2: z,
            point_count: 0,
            points: [ContactConstraintPointW::zero(); MAX_MANIFOLD_POINTS],
        }
    }
}

/// Prepare one wide constraint group from `contact_ids[0..W::LANES]` (`NULL` for inactive tail
/// lanes). Returns `true` when any lane in the group has positive restitution
/// (Box3D's `b3PrepareConstraintW`).
#[inline(always)]
pub(crate) fn prepare_group<W: SimdWide>(
    out: &mut ContactConstraintW<W>,
    contact_ids: &[i32; MAX_SIMD_WIDTH],
    bodies: &[Body],
    contacts: &[Contact],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) -> bool {
    let lanes = W::LANES;
    let zero_w = W::zero();
    let one_w = W::splat(1.0);
    let two_w = W::splat(2.0);
    let inv_tau = W::splat(1.0 / SPECULATIVE_DISTANCE);
    let min_friction_weight = W::splat(MIN_FRICTION_WEIGHT);
    let min_det = W::splat(1000.0 * FLT_MIN);
    let separation_limit = W::splat(TOI_RIGID_SEPARATION_LIMIT);
    let warm_start_scale = if ctx.enable_warm_starting { one_w } else { zero_w };

    let mut index_a = [0i32; MAX_SIMD_WIDTH];
    let mut index_b = [0i32; MAX_SIMD_WIDTH];
    let mut m_a_arr = [0.0f32; MAX_SIMD_WIDTH];
    let mut m_b_arr = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_cxx = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_cxy = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_cxz = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_cyy = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_cyz = [0.0f32; MAX_SIMD_WIDTH];
    let mut ia_czz = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_cxx = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_cxy = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_cxz = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_cyy = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_cyz = [0.0f32; MAX_SIMD_WIDTH];
    let mut ib_czz = [0.0f32; MAX_SIMD_WIDTH];

    let mut friction_arr = [0.0f32; MAX_SIMD_WIDTH];
    let mut rolling_arr = [0.0f32; MAX_SIMD_WIDTH];
    let mut restitution_arr = [0.0f32; MAX_SIMD_WIDTH];
    let mut tv_x = [0.0f32; MAX_SIMD_WIDTH];
    let mut tv_y = [0.0f32; MAX_SIMD_WIDTH];
    let mut tv_z = [0.0f32; MAX_SIMD_WIDTH];
    let mut sep_floors = [-FLT_MAX; MAX_SIMD_WIDTH];

    let mut active_lanes = [0i32; MAX_SIMD_WIDTH];
    let mut point_counts = [0i32; MAX_SIMD_WIDTH];
    let mut point_count = 0usize;

    let mut nx = [0.0f32; MAX_SIMD_WIDTH];
    let mut ny = [0.0f32; MAX_SIMD_WIDTH];
    let mut nz = [0.0f32; MAX_SIMD_WIDTH];
    let mut twist_imp = [0.0f32; MAX_SIMD_WIDTH];
    let mut fi_x = [0.0f32; MAX_SIMD_WIDTH];
    let mut fi_y = [0.0f32; MAX_SIMD_WIDTH];
    let mut fi_z = [0.0f32; MAX_SIMD_WIDTH];
    let mut ri_x = [0.0f32; MAX_SIMD_WIDTH];
    let mut ri_y = [0.0f32; MAX_SIMD_WIDTH];
    let mut ri_z = [0.0f32; MAX_SIMD_WIDTH];

    for lane in 0..lanes {
        let cid = contact_ids[lane];
        out.contact_ids[lane] = cid;
        if cid == NULL {
            continue;
        }
        let contact = &contacts[cid as usize];
        let body_a = &bodies[contact.body_a() as usize];
        let body_b = &bodies[contact.body_b() as usize];
        let awake_a = body_a.set_index == AWAKE_SET;
        let awake_b = body_b.set_index == AWAKE_SET;
        index_a[lane] = if awake_a { body_a.local_index + 1 } else { 0 };
        index_b[lane] = if awake_b { body_b.local_index + 1 } else { 0 };
        // Same rule as the scalar overflow path: a higher dominance rank keeps its velocity.
        let (mass_a, inertia_a) = super::super::contact::contact_inverse_mass(body_a, body_b, awake_a);
        m_a_arr[lane] = mass_a;
        ia_cxx[lane] = inertia_a.cx.x;
        ia_cxy[lane] = inertia_a.cx.y;
        ia_cxz[lane] = inertia_a.cx.z;
        ia_cyy[lane] = inertia_a.cy.y;
        ia_cyz[lane] = inertia_a.cy.z;
        ia_czz[lane] = inertia_a.cz.z;
        let (mass_b, inertia_b) = super::super::contact::contact_inverse_mass(body_b, body_a, awake_b);
        m_b_arr[lane] = mass_b;
        ib_cxx[lane] = inertia_b.cx.x;
        ib_cxy[lane] = inertia_b.cx.y;
        ib_cxz[lane] = inertia_b.cx.z;
        ib_cyy[lane] = inertia_b.cy.y;
        ib_cyz[lane] = inertia_b.cy.z;
        ib_czz[lane] = inertia_b.cz.z;
        friction_arr[lane] = contact.sim.friction;
        rolling_arr[lane] = contact.sim.rolling_resistance;
        restitution_arr[lane] = contact.sim.restitution;
        tv_x[lane] = contact.sim.tangent_velocity.x;
        tv_y[lane] = contact.sim.tangent_velocity.y;
        tv_z[lane] = contact.sim.tangent_velocity.z;
        // A contact the continuous stage advanced to its time of impact holds its points at a small
        // rigid separation (the scalar `prepare_from` applies the same floor).
        let had_toi = (awake_a && body_a.had_time_of_impact) || (awake_b && body_b.had_time_of_impact);
        sep_floors[lane] = crate::ccd::separation_floor(had_toi);

        let manifold = &contact.sim.manifold;
        active_lanes[lane] = 1;
        point_counts[lane] = manifold.point_count as i32;
        if manifold.point_count > point_count {
            point_count = manifold.point_count;
        }
        nx[lane] = manifold.normal.x;
        ny[lane] = manifold.normal.y;
        nz[lane] = manifold.normal.z;
        twist_imp[lane] = manifold.twist_impulse;
        fi_x[lane] = manifold.friction_impulse.x;
        fi_y[lane] = manifold.friction_impulse.y;
        fi_z[lane] = manifold.friction_impulse.z;
        ri_x[lane] = manifold.rolling_impulse.x;
        ri_y[lane] = manifold.rolling_impulse.y;
        ri_z[lane] = manifold.rolling_impulse.z;
    }

    out.index_a = index_a;
    out.index_b = index_b;
    out.point_count = point_count;

    let m_a = W::load(&m_a_arr);
    let m_b = W::load(&m_b_arr);
    let inv_i_a = SymMatrix3W {
        cxx: W::load(&ia_cxx),
        cxy: W::load(&ia_cxy),
        cxz: W::load(&ia_cxz),
        cyy: W::load(&ia_cyy),
        cyz: W::load(&ia_cyz),
        czz: W::load(&ia_czz),
    };
    let inv_i_b = SymMatrix3W {
        cxx: W::load(&ib_cxx),
        cxy: W::load(&ib_cxy),
        cxz: W::load(&ib_cxz),
        cyy: W::load(&ib_cyy),
        cyz: W::load(&ib_cyz),
        czz: W::load(&ib_czz),
    };
    out.inv_mass_a = m_a;
    out.inv_mass_b = m_b;
    out.inv_i_a = inv_i_a;
    out.inv_i_b = inv_i_b;

    out.friction = W::load(&friction_arr);
    out.rolling_resistance = W::load(&rolling_arr);
    out.restitution = W::load(&restitution_arr);
    let tangent_velocity = Vec3W {
        x: W::load(&tv_x),
        y: W::load(&tv_y),
        z: W::load(&tv_z),
    };
    let separation_floor = W::load(&sep_floors);

    let inv_i_ab = inv_i_a.add(inv_i_b);
    out.rolling_mass = if !W::all_zero(out.rolling_resistance) {
        inv_i_ab.invert()
    } else {
        SymMatrix3W::zero()
    };

    let rolling_resistance_mask = W::gt(out.rolling_resistance, zero_w);
    out.rolling_mask = W::and(
        rolling_resistance_mask,
        W::gt(W::from_i32_lanes(&active_lanes), zero_w),
    );

    let normal = Vec3W {
        x: W::load(&nx),
        y: W::load(&ny),
        z: W::load(&nz),
    };
    let tangent1 = normal.perp();
    let tangent2 = tangent1.cross(normal);
    out.normal = normal;
    out.tangent1 = tangent1;
    out.tangent2 = tangent2;
    out.tangent_velocity1 = tangent_velocity.dot(tangent1);
    out.tangent_velocity2 = tangent_velocity.dot(tangent2);

    let friction_impulse_3 = Vec3W {
        x: W::load(&fi_x),
        y: W::load(&fi_y),
        z: W::load(&fi_z),
    };
    let rolling_impulse_in: Vec3W<W> = Vec3W {
        x: W::load(&ri_x),
        y: W::load(&ri_y),
        z: W::load(&ri_z),
    };
    out.twist_impulse = W::mul(warm_start_scale, W::load(&twist_imp));
    out.rolling_impulse = Vec3W {
        x: W::blend(
            zero_w,
            W::mul(warm_start_scale, rolling_impulse_in.x),
            out.rolling_mask,
        ),
        y: W::blend(
            zero_w,
            W::mul(warm_start_scale, rolling_impulse_in.y),
            out.rolling_mask,
        ),
        z: W::blend(
            zero_w,
            W::mul(warm_start_scale, rolling_impulse_in.z),
            out.rolling_mask,
        ),
    };
    out.friction_impulse = Vec2W {
        x: W::mul(warm_start_scale, friction_impulse_3.dot(tangent1)),
        y: W::mul(warm_start_scale, friction_impulse_3.dot(tangent2)),
    };

    let point_count_w = W::from_i32_lanes(&point_counts);
    let mut center_a = Vec3W::zero();
    let mut center_b = Vec3W::zero();
    let mut total_friction_weight = zero_w;

    for point_index in 0..point_count {
        let point_mask = W::gt(point_count_w, W::splat(point_index as f32));

        let mut rax = [0.0f32; MAX_SIMD_WIDTH];
        let mut ray = [0.0f32; MAX_SIMD_WIDTH];
        let mut raz = [0.0f32; MAX_SIMD_WIDTH];
        let mut rbx = [0.0f32; MAX_SIMD_WIDTH];
        let mut rby = [0.0f32; MAX_SIMD_WIDTH];
        let mut rbz = [0.0f32; MAX_SIMD_WIDTH];
        let mut sep_arr = [0.0f32; MAX_SIMD_WIDTH];
        let mut nimp_arr = [0.0f32; MAX_SIMD_WIDTH];

        for lane in 0..lanes {
            let cid = contact_ids[lane];
            if cid != NULL && point_index < point_counts[lane] as usize {
                let mp = &contacts[cid as usize].sim.manifold.points[point_index];
                rax[lane] = mp.anchor_a.x;
                ray[lane] = mp.anchor_a.y;
                raz[lane] = mp.anchor_a.z;
                rbx[lane] = mp.anchor_b.x;
                rby[lane] = mp.anchor_b.y;
                rbz[lane] = mp.anchor_b.z;
                sep_arr[lane] = mp.separation;
                nimp_arr[lane] = mp.normal_impulse;
            }
        }

        let r_a = Vec3W {
            x: W::blend(zero_w, W::load(&rax), point_mask),
            y: W::blend(zero_w, W::load(&ray), point_mask),
            z: W::blend(zero_w, W::load(&raz), point_mask),
        };
        let r_b = Vec3W {
            x: W::blend(zero_w, W::load(&rbx), point_mask),
            y: W::blend(zero_w, W::load(&rby), point_mask),
            z: W::blend(zero_w, W::load(&rbz), point_mask),
        };
        let separation = W::blend(zero_w, W::load(&sep_arr), point_mask);
        let normal_impulse = W::blend(zero_w, W::load(&nimp_arr), point_mask);

        let weight = W::min(
            W::max(W::sub(two_w, W::mul(separation, inv_tau)), min_friction_weight),
            one_w,
        );
        let weight = W::blend(zero_w, weight, point_mask);
        center_a = center_a.add_scaled(weight, r_a);
        center_b = center_b.add_scaled(weight, r_b);
        total_friction_weight = W::add(total_friction_weight, weight);

        let lift_mask = W::gt(separation, separation_limit);
        let lifted = W::blend(separation, W::max(separation, separation_floor), lift_mask);
        let base_separation = W::sub(lifted, r_b.sub(r_a).dot(normal));

        let rn_a = r_a.cross(normal);
        let rn_b = r_b.cross(normal);
        let k_normal = W::add(
            W::add(W::add(m_a, m_b), rn_a.dot(inv_i_a.mul_v(rn_a))),
            rn_b.dot(inv_i_b.mul_v(rn_b)),
        );
        let valid = W::and(W::gt(k_normal, zero_w), point_mask);

        let cp = &mut out.points[point_index];
        cp.anchor_a = r_a;
        cp.anchor_b = r_b;
        cp.base_separation = base_separation;
        cp.normal_impulse = W::mul(warm_start_scale, normal_impulse);
        cp.total_normal_impulse = zero_w;
        cp.relative_velocity = zero_w;
        cp.restitution_impulse = zero_w;
        cp.normal_mass = W::blend(zero_w, W::div(one_w, k_normal), valid);
    }

    let friction_valid = W::gt(total_friction_weight, zero_w);
    let inv_weight = W::blend(zero_w, W::div(one_w, total_friction_weight), friction_valid);
    center_a = center_a.scale(inv_weight);
    center_b = center_b.scale(inv_weight);
    out.center_a = center_a;
    out.center_b = center_b;

    for (point_index, cp) in out.points.iter_mut().enumerate().take(point_count) {
        let point_mask = W::gt(point_count_w, W::splat(point_index as f32));
        let d = cp.anchor_a.sub(center_a);
        cp.lever_arm = W::blend(zero_w, W::sqrt(d.dot(d)), point_mask);
    }

    {
        let rt_a1 = center_a.cross(tangent1);
        let rt_a2 = center_a.cross(tangent2);
        let rt_b1 = center_b.cross(tangent1);
        let rt_b2 = center_b.cross(tangent2);
        let ia_rt_a1 = inv_i_a.mul_v(rt_a1);
        let ia_rt_a2 = inv_i_a.mul_v(rt_a2);
        let ib_rt_b1 = inv_i_b.mul_v(rt_b1);
        let ib_rt_b2 = inv_i_b.mul_v(rt_b2);

        let kxx = W::add(W::add(W::add(m_a, m_b), rt_a1.dot(ia_rt_a1)), rt_b1.dot(ib_rt_b1));
        let kyy = W::add(W::add(W::add(m_a, m_b), rt_a2.dot(ia_rt_a2)), rt_b2.dot(ib_rt_b2));
        let kxy = W::add(rt_a1.dot(ia_rt_a2), rt_b1.dot(ib_rt_b2));

        let det = W::sub(W::mul(kxx, kyy), W::mul(kxy, kxy));
        let valid = W::and(W::gt(W::abs(det), min_det), friction_valid);
        let inv_det = W::blend(zero_w, W::div(one_w, det), valid);
        out.tangent_mass = SymMatrix2W {
            cxx: W::mul(inv_det, kyy),
            cxy: W::neg(W::mul(inv_det, kxy)),
            cyy: W::mul(inv_det, kxx),
        };
    }

    {
        let k_twist = normal.dot(inv_i_ab.mul_v(normal));
        out.twist_mass = W::blend(zero_w, W::div(one_w, k_twist), W::gt(k_twist, zero_w));
    }

    let have_restitution = W::any_true(W::gt(out.restitution, zero_w));
    if have_restitution {
        let b_a = W::gather_bodies(states, &out.index_a);
        let b_b = W::gather_bodies(states, &out.index_b);
        for cp in out.points.iter_mut().take(point_count) {
            let vr_a = b_a.v.add(b_a.w.cross(cp.anchor_a));
            let vr_b = b_b.v.add(b_b.w.cross(cp.anchor_b));
            cp.relative_velocity = normal.dot(vr_b.sub(vr_a));
        }
    }

    have_restitution
}

/// Warm-start a slice of wide contact constraints (Box3D's `b3WarmStartContactsW`).
#[inline(always)]
pub(crate) fn warm_start_slice<W: SimdWide>(
    constraints: &[ContactConstraintW<W>],
    states: SyncSlice<'_, BodyState>,
) {
    let zero_w = W::zero();
    for c in constraints {
        let any_rolling = !W::all_zero(c.rolling_resistance);
        let mut total_normal_impulse = zero_w;
        let mut moment_a = Vec3W::zero();
        let mut moment_b = Vec3W::zero();
        for cp in c.points.iter().take(c.point_count) {
            let ni = cp.normal_impulse;
            total_normal_impulse = W::add(total_normal_impulse, ni);
            moment_a = moment_a.add_scaled(ni, cp.anchor_a);
            moment_b = moment_b.add_scaled(ni, cp.anchor_b);
        }

        let normal = c.normal;
        let friction_impulse = c
            .tangent1
            .scale(c.friction_impulse.x)
            .add_scaled(c.friction_impulse.y, c.tangent2);
        let linear = friction_impulse.add_scaled(total_normal_impulse, normal);

        let twist = normal.scale(c.twist_impulse);
        let mut angular_a = moment_a
            .cross(normal)
            .add(c.center_a.cross(friction_impulse))
            .add(twist);
        let mut angular_b = moment_b
            .cross(normal)
            .add(c.center_b.cross(friction_impulse))
            .add(twist);
        if any_rolling {
            angular_a = angular_a.add(c.rolling_impulse);
            angular_b = angular_b.add(c.rolling_impulse);
        }

        let mut b_a = W::gather_bodies(states, &c.index_a);
        let mut b_b = W::gather_bodies(states, &c.index_b);

        b_a.w = c.inv_i_a.mul_sub_v(b_a.w, angular_a);
        b_a.v = b_a.v.sub_scaled(c.inv_mass_a, linear);
        b_b.w = c.inv_i_b.mul_add_v(b_b.w, angular_b);
        b_b.v = b_b.v.add_scaled(c.inv_mass_b, linear);

        W::scatter_bodies(states, &c.index_a, &b_a);
        W::scatter_bodies(states, &c.index_b, &b_b);
    }
}

/// Push stage (soft non-penetration with position bias, Box3D's `b3PushContactsW`).
#[inline(always)]
pub(crate) fn push_slice<W: SimdWide>(
    constraints: &mut [ContactConstraintW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let inv_h = W::splat(ctx.inv_h);
    let contact_speed = W::splat(-ctx.contact_speed);
    let one_w = W::splat(1.0);
    let zero_w = W::zero();

    let dynamic_bias_rate = W::splat(ctx.contact_softness.mass_scale * ctx.contact_softness.bias_rate);
    let dynamic_mass_scale = W::splat(ctx.contact_softness.mass_scale);
    let dynamic_impulse_scale = W::splat(ctx.contact_softness.impulse_scale);
    let static_bias_rate = W::splat(ctx.static_softness.mass_scale * ctx.static_softness.bias_rate);
    let static_mass_scale = W::splat(ctx.static_softness.mass_scale);
    let static_impulse_scale = W::splat(ctx.static_softness.impulse_scale);

    for c in constraints {
        let mut b_a = W::gather_bodies(states, &c.index_a);
        let mut b_b = W::gather_bodies(states, &c.index_b);

        let soft_mask = W::soft_mask(&c.index_a, &c.index_b);
        let bias_rate = W::blend(dynamic_bias_rate, static_bias_rate, soft_mask);
        let mass_scale = W::blend(dynamic_mass_scale, static_mass_scale, soft_mask);
        let impulse_scale = W::blend(dynamic_impulse_scale, static_impulse_scale, soft_mask);

        let dp = b_b.dp.sub(b_a.dp);
        let inv_mass = W::add(c.inv_mass_a, c.inv_mass_b);

        let normal = c.normal;
        let normal_separation = normal.dot(dp);
        let normal_a = b_a.dq.inv_rotate(normal);
        let normal_b = b_b.dq.inv_rotate(normal);

        let mut linear_normal_velocity = normal.dot(b_b.v.sub(b_a.v));
        let mut manifold_impulse = zero_w;

        for cp in c.points.iter_mut().take(c.point_count) {
            let r_a = cp.anchor_a;
            let r_b = cp.anchor_b;

            let s = W::add(
                W::add(normal_separation, W::sub(normal_b.dot(r_b), normal_a.dot(r_a))),
                cp.base_separation,
            );

            let separated = W::gt(s, zero_w);
            let spec_bias = W::mul(s, inv_h);
            let overlap_bias = W::max(W::mul(bias_rate, s), contact_speed);
            let velocity_bias = W::blend(overlap_bias, spec_bias, separated);

            let point_mass_scale = W::blend(mass_scale, one_w, separated);
            let point_impulse_scale = W::blend(impulse_scale, zero_w, separated);

            let u_a = r_a.cross(normal);
            let u_b = r_b.cross(normal);
            let g_a = c.inv_i_a.mul_v(u_a);
            let g_b = c.inv_i_b.mul_v(u_b);

            let vn = W::add(linear_normal_velocity, W::sub(u_b.dot(b_b.w), u_a.dot(b_a.w)));

            let neg_impulse = W::add(
                W::mul(
                    cp.normal_mass,
                    W::add(W::mul(point_mass_scale, vn), velocity_bias),
                ),
                W::mul(point_impulse_scale, cp.normal_impulse),
            );
            let impulse = W::max(W::neg(neg_impulse), W::neg(cp.normal_impulse));
            cp.normal_impulse = W::add(cp.normal_impulse, impulse);

            linear_normal_velocity = W::add_mul(linear_normal_velocity, inv_mass, impulse);
            manifold_impulse = W::add(manifold_impulse, impulse);
            b_a.w = b_a.w.sub_scaled(impulse, g_a);
            b_b.w = b_b.w.add_scaled(impulse, g_b);
        }

        let p = normal.scale(manifold_impulse);
        b_a.v = b_a.v.sub_scaled(c.inv_mass_a, p);
        b_b.v = b_b.v.add_scaled(c.inv_mass_b, p);

        W::scatter_bodies(states, &c.index_a, &b_a);
        W::scatter_bodies(states, &c.index_b, &b_b);
    }
}

/// Relax stage: rigid normal constraints, rolling resistance, twist friction and central friction
/// (Box3D's `b3SolveContactsW`).
#[inline(always)]
pub(crate) fn relax_slice<W: SimdWide>(
    constraints: &mut [ContactConstraintW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let inv_h = W::splat(ctx.inv_h);
    let one_w = W::splat(1.0);
    let zero_w = W::zero();
    let epsilon_w = W::splat(FLT_EPSILON);

    for c in constraints {
        let mut b_a = W::gather_bodies(states, &c.index_a);
        let mut b_b = W::gather_bodies(states, &c.index_b);

        let any_rolling = !W::all_zero(c.rolling_resistance);
        let dp = b_b.dp.sub(b_a.dp);
        let inv_mass = W::add(c.inv_mass_a, c.inv_mass_b);

        let normal = c.normal;
        let normal_separation = normal.dot(dp);
        let normal_a = b_a.dq.inv_rotate(normal);
        let normal_b = b_b.dq.inv_rotate(normal);

        let dv = b_b.v.sub(b_a.v);
        let mut linear_normal_velocity = normal.dot(dv);
        let linear_tangent_velocity1 = W::sub(c.tangent1.dot(dv), c.tangent_velocity1);
        let linear_tangent_velocity2 = W::sub(c.tangent2.dot(dv), c.tangent_velocity2);
        let mut manifold_impulse = zero_w;

        let mut total_normal_impulse = zero_w;
        let mut total_twist_limit = zero_w;

        // Normal constraints.
        for cp in c.points.iter_mut().take(c.point_count) {
            let r_a = cp.anchor_a;
            let r_b = cp.anchor_b;

            let s = W::add(
                W::add(normal_separation, W::sub(normal_b.dot(r_b), normal_a.dot(r_a))),
                cp.base_separation,
            );
            let velocity_bias = W::max(zero_w, W::mul(s, inv_h));

            let u_a = r_a.cross(normal);
            let u_b = r_b.cross(normal);
            let g_a = c.inv_i_a.mul_v(u_a);
            let g_b = c.inv_i_b.mul_v(u_b);

            let vn = W::add(linear_normal_velocity, W::sub(u_b.dot(b_b.w), u_a.dot(b_a.w)));

            let neg_impulse = W::mul(cp.normal_mass, W::add(vn, velocity_bias));
            let impulse = W::max(W::neg(neg_impulse), W::neg(cp.normal_impulse));
            let new_impulse = W::add(cp.normal_impulse, impulse);
            cp.normal_impulse = new_impulse;
            cp.total_normal_impulse = W::add(cp.total_normal_impulse, new_impulse);
            total_normal_impulse = W::add(total_normal_impulse, new_impulse);
            total_twist_limit = W::add(total_twist_limit, W::mul(cp.lever_arm, new_impulse));

            linear_normal_velocity = W::add_mul(linear_normal_velocity, inv_mass, impulse);
            manifold_impulse = W::add(manifold_impulse, impulse);
            b_a.w = b_a.w.sub_scaled(impulse, g_a);
            b_b.w = b_b.w.add_scaled(impulse, g_b);
        }

        // Rolling resistance.
        if any_rolling {
            let delta_impulse = c.rolling_mass.mul_v(b_a.w.sub(b_b.w));
            let old_impulse = c.rolling_impulse;
            let acc = old_impulse.add(delta_impulse);

            let max_impulse = W::mul(c.rolling_resistance, total_normal_impulse);
            let length_sq = acc.dot(acc);
            let mask = W::gt(length_sq, W::add_mul(epsilon_w, max_impulse, max_impulse));
            let normalize = W::div(max_impulse, W::add(W::sqrt(length_sq), epsilon_w));
            let scale = W::blend(one_w, normalize, mask);

            let scaled = acc.scale(scale);
            c.rolling_impulse = Vec3W {
                x: W::blend(zero_w, scaled.x, c.rolling_mask),
                y: W::blend(zero_w, scaled.y, c.rolling_mask),
                z: W::blend(zero_w, scaled.z, c.rolling_mask),
            };

            let delta = c.rolling_impulse.sub(old_impulse);
            b_a.w = c.inv_i_a.mul_sub_v(b_a.w, delta);
            b_b.w = c.inv_i_b.mul_add_v(b_b.w, delta);
        }

        // Central twist friction.
        {
            let twist_speed = normal.dot(b_b.w.sub(b_a.w));
            let max_lambda = W::mul(c.friction, total_twist_limit);
            let old_impulse = c.twist_impulse;
            let impulse = W::neg(W::mul(c.twist_mass, twist_speed));
            let impulse = W::max(
                W::sub(W::neg(max_lambda), old_impulse),
                W::min(impulse, W::sub(max_lambda, old_impulse)),
            );
            c.twist_impulse = W::add(old_impulse, impulse);

            b_a.w = b_a.w.sub_scaled(impulse, c.inv_i_a.mul_v(normal));
            b_b.w = b_b.w.add_scaled(impulse, c.inv_i_b.mul_v(normal));
        }

        // Central friction.
        {
            let tangent1 = c.tangent1;
            let tangent2 = c.tangent2;
            let r_a = c.center_a;
            let r_b = c.center_b;

            let angular_rel_vel = b_b.w.cross(r_b).sub(b_a.w.cross(r_a));
            let vt = Vec2W {
                x: W::add(linear_tangent_velocity1, angular_rel_vel.dot(tangent1)),
                y: W::add(linear_tangent_velocity2, angular_rel_vel.dot(tangent2)),
            };

            let delta = c.tangent_mass.mul_v(vt);
            let neg_delta = Vec2W {
                x: W::neg(delta.x),
                y: W::neg(delta.y),
            };
            let new_impulse = c.friction_impulse.add(neg_delta);

            let max_impulse = W::mul(c.friction, total_normal_impulse);
            let length_sq = W::add(
                W::mul(new_impulse.x, new_impulse.x),
                W::mul(new_impulse.y, new_impulse.y),
            );
            let mask = W::gt(length_sq, W::mul(max_impulse, max_impulse));
            let normalize = W::div(max_impulse, W::add(W::sqrt(length_sq), epsilon_w));
            let scale = W::blend(one_w, normalize, mask);
            let new_impulse = Vec2W {
                x: W::mul(scale, new_impulse.x),
                y: W::mul(scale, new_impulse.y),
            };

            let delta_impulse: Vec2W<W> = Vec2W {
                x: W::sub(new_impulse.x, c.friction_impulse.x),
                y: W::sub(new_impulse.y, c.friction_impulse.y),
            };
            c.friction_impulse = new_impulse;

            let mut p = tangent1
                .scale(delta_impulse.x)
                .add(tangent2.scale(delta_impulse.y));
            b_a.w = c.inv_i_a.mul_sub_v(b_a.w, r_a.cross(p));
            b_b.w = c.inv_i_b.mul_add_v(b_b.w, r_b.cross(p));

            p = p.add_scaled(manifold_impulse, normal);
            b_a.v = b_a.v.sub_scaled(c.inv_mass_a, p);
            b_b.v = b_b.v.add_scaled(c.inv_mass_b, p);
        }

        W::scatter_bodies(states, &c.index_a, &b_a);
        W::scatter_bodies(states, &c.index_b, &b_b);
    }
}

/// Restitution stage (Box3D's `b3ApplyRestitutionW`).
#[inline(always)]
pub(crate) fn restitution_slice<W: SimdWide>(
    constraints: &mut [ContactConstraintW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let inv_h = W::splat(ctx.inv_h);
    let neg_restitution_threshold = W::splat(-ctx.restitution_threshold);
    let zero_w = W::zero();

    for c in constraints {
        if W::all_zero(c.restitution) {
            continue;
        }
        let mut b_a = W::gather_bodies(states, &c.index_a);
        let mut b_b = W::gather_bodies(states, &c.index_b);

        let restitution_mask = W::gt(c.restitution, zero_w);
        let dp = b_b.dp.sub(b_a.dp);

        let normal = c.normal;
        let normal_separation = normal.dot(dp);
        let normal_a = b_a.dq.inv_rotate(normal);
        let normal_b = b_b.dq.inv_rotate(normal);

        for cp in c.points.iter_mut().take(c.point_count) {
            let r_a = cp.anchor_a;
            let r_b = cp.anchor_b;

            let s = W::add(
                W::add(normal_separation, W::sub(normal_b.dot(r_b), normal_a.dot(r_a))),
                cp.base_separation,
            );
            let normal_mass = W::blend(zero_w, cp.normal_mass, restitution_mask);

            let compression_impulse = W::sub(cp.total_normal_impulse, cp.restitution_impulse);
            let armed = W::and(
                W::and(
                    restitution_mask,
                    W::lt(cp.relative_velocity, neg_restitution_threshold),
                ),
                W::gt(compression_impulse, zero_w),
            );

            let spec_bias = W::max(zero_w, W::mul(s, inv_h));
            let velocity_bias = W::blend(spec_bias, W::mul(c.restitution, cp.relative_velocity), armed);

            let vr_a = b_a.v.add(b_a.w.cross(r_a));
            let vr_b = b_b.v.add(b_b.w.cross(r_b));
            let vn = vr_b.sub(vr_a).dot(normal);

            let neg_impulse = W::mul(normal_mass, W::add(vn, velocity_bias));
            let new_impulse = W::max(W::sub(cp.normal_impulse, neg_impulse), zero_w);
            let impulse = W::sub(new_impulse, cp.normal_impulse);

            let approach_impulse = W::min(
                W::max(W::neg(W::mul(normal_mass, vn)), zero_w),
                W::max(impulse, zero_w),
            );
            let allowance = W::sub(
                W::mul(c.restitution, W::add(compression_impulse, approach_impulse)),
                cp.restitution_impulse,
            );
            let max_impulse = W::add(approach_impulse, W::max(allowance, zero_w));
            let impulse = W::blend(impulse, W::min(impulse, max_impulse), armed);

            cp.normal_impulse = W::add(cp.normal_impulse, impulse);
            cp.restitution_impulse = W::add(cp.restitution_impulse, W::sub(impulse, approach_impulse));
            cp.total_normal_impulse = W::add(cp.total_normal_impulse, impulse);

            let p = normal.scale(impulse);
            b_a.w = c.inv_i_a.mul_sub_v(b_a.w, r_a.cross(p));
            b_a.v = b_a.v.sub_scaled(c.inv_mass_a, p);
            b_b.w = c.inv_i_b.mul_add_v(b_b.w, r_b.cross(p));
            b_b.v = b_b.v.add_scaled(c.inv_mass_b, p);
        }

        W::scatter_bodies(states, &c.index_a, &b_a);
        W::scatter_bodies(states, &c.index_b, &b_b);
    }
}

/// Store accumulated impulses from one wide constraint group back to `contacts`
/// (Box3D's `b3StoreImpulsesW`).
#[inline(always)]
pub(crate) fn store_group<W: SimdWide>(c: &ContactConstraintW<W>, contacts: SyncSlice<'_, Contact>) {
    let lanes = W::LANES;
    let mut f1 = [0.0f32; MAX_SIMD_WIDTH];
    let mut f2 = [0.0f32; MAX_SIMD_WIDTH];
    let mut t1x = [0.0f32; MAX_SIMD_WIDTH];
    let mut t1y = [0.0f32; MAX_SIMD_WIDTH];
    let mut t1z = [0.0f32; MAX_SIMD_WIDTH];
    let mut t2x = [0.0f32; MAX_SIMD_WIDTH];
    let mut t2y = [0.0f32; MAX_SIMD_WIDTH];
    let mut t2z = [0.0f32; MAX_SIMD_WIDTH];
    let mut tw = [0.0f32; MAX_SIMD_WIDTH];
    let mut rx = [0.0f32; MAX_SIMD_WIDTH];
    let mut ry = [0.0f32; MAX_SIMD_WIDTH];
    let mut rz = [0.0f32; MAX_SIMD_WIDTH];

    W::store(&mut f1, c.friction_impulse.x);
    W::store(&mut f2, c.friction_impulse.y);
    W::store(&mut t1x, c.tangent1.x);
    W::store(&mut t1y, c.tangent1.y);
    W::store(&mut t1z, c.tangent1.z);
    W::store(&mut t2x, c.tangent2.x);
    W::store(&mut t2y, c.tangent2.y);
    W::store(&mut t2z, c.tangent2.z);
    W::store(&mut tw, c.twist_impulse);
    W::store(&mut rx, c.rolling_impulse.x);
    W::store(&mut ry, c.rolling_impulse.y);
    W::store(&mut rz, c.rolling_impulse.z);

    let mut p_ni = [[0.0f32; MAX_SIMD_WIDTH]; MAX_MANIFOLD_POINTS];
    let mut p_tni = [[0.0f32; MAX_SIMD_WIDTH]; MAX_MANIFOLD_POINTS];
    for j in 0..c.point_count {
        W::store(&mut p_ni[j], c.points[j].normal_impulse);
        W::store(&mut p_tni[j], c.points[j].total_normal_impulse);
    }

    for lane in 0..lanes {
        let cid = c.contact_ids[lane];
        if cid == NULL {
            continue;
        }
        let mut ni_lane = [0.0f32; MAX_MANIFOLD_POINTS];
        let mut tni_lane = [0.0f32; MAX_MANIFOLD_POINTS];
        for j in 0..c.point_count {
            ni_lane[j] = p_ni[j][lane];
            tni_lane[j] = p_tni[j][lane];
        }
        contacts.store_manifold_impulses(
            cid,
            Vec3::new(
                f1[lane] * t1x[lane] + f2[lane] * t2x[lane],
                f1[lane] * t1y[lane] + f2[lane] * t2y[lane],
                f1[lane] * t1z[lane] + f2[lane] * t2z[lane],
            ),
            tw[lane],
            Vec3::new(rx[lane], ry[lane], rz[lane]),
            &ni_lane,
            &tni_lane,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::{BodyDef, BodyType, ShapeDef};
    use crate::contact::ManifoldPoint;
    use crate::geom::shape::Shape;
    use crate::linalg::{Quaternion, Vec3};
    use crate::solver::BODY_STATE_DYNAMIC;
    use crate::solver::wide::lanes::{ScalarW4, ScalarW8};

    struct Lcg(u64);
    impl Lcg {
        fn next_u32(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 32) as u32
        }
        fn unit(&mut self) -> f32 {
            (self.next_u32() >> 8) as f32 / ((1u32 << 24) as f32)
        }
        fn range(&mut self, lo: f32, hi: f32) -> f32 {
            lo + (hi - lo) * self.unit()
        }
    }

    fn make_random_batch(row_count: usize) -> (Vec<Body>, Vec<Contact>, Vec<BodyState>, StepContext) {
        let mut rng = Lcg(0x5EED_C0DE_4242_1337);
        let mut bodies = Vec::with_capacity(row_count * 2);
        let mut contacts = Vec::with_capacity(row_count);
        let mut states = Vec::with_capacity(row_count * 2);

        for row in 0..row_count {
            let kind = rng.next_u32() % 5;
            let (type_a, type_b) = match kind {
                0 | 1 => (BodyType::Dynamic, BodyType::Dynamic),
                2 => (BodyType::Static, BodyType::Dynamic),
                3 => (BodyType::Dynamic, BodyType::Static),
                _ => (BodyType::Kinematic, BodyType::Dynamic),
            };
            let id_a = (row * 2) as i32;
            let id_b = (row * 2 + 1) as i32;

            for &(bt, _) in &[(type_a, id_a), (type_b, id_b)] {
                let mut b = Body::new(
                    &BodyDef::new(
                        bt,
                        Vec3::new(rng.range(-5.0, 5.0), rng.range(-5.0, 5.0), rng.range(-5.0, 5.0)),
                        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
                    ),
                    0,
                );
                if bt == BodyType::Static {
                    b.set_index = crate::island::STATIC_SET;
                    b.local_index = 0;
                } else {
                    b.set_index = AWAKE_SET;
                    b.local_index = states.len() as i32;
                    let mut dq = Quaternion::new(
                        Vec3::new(rng.range(-0.1, 0.1), rng.range(-0.1, 0.1), rng.range(-0.1, 0.1)),
                        1.0,
                    );
                    dq = dq.normalize();
                    states.push(BodyState {
                        v: Vec3::new(rng.range(-4.0, 4.0), rng.range(-4.0, 4.0), rng.range(-4.0, 4.0)),
                        pad0: 0.0,
                        w: Vec3::new(rng.range(-3.0, 3.0), rng.range(-3.0, 3.0), rng.range(-3.0, 3.0)),
                        pad1: 0.0,
                        dp: Vec3::new(
                            rng.range(-0.05, 0.05),
                            rng.range(-0.05, 0.05),
                            rng.range(-0.05, 0.05),
                        ),
                        flags: if bt == BodyType::Dynamic {
                            BODY_STATE_DYNAMIC
                        } else {
                            0
                        },
                        dq,
                    });
                }
                bodies.push(b);
            }

            let mut c = Contact::new(id_a, id_b);
            let n = Vec3::new(rng.range(-1.0, 1.0), rng.range(0.1, 1.0), rng.range(-1.0, 1.0)).normalize();
            let point_count = 1 + (rng.next_u32() as usize % MAX_MANIFOLD_POINTS);
            c.sim.friction = rng.range(0.0, 1.2);
            c.sim.rolling_resistance = if rng.next_u32().is_multiple_of(3) {
                rng.range(0.05, 0.5)
            } else {
                0.0
            };
            c.sim.restitution = if rng.next_u32().is_multiple_of(3) {
                rng.range(0.1, 0.9)
            } else {
                0.0
            };
            c.sim.tangent_velocity =
                Vec3::new(rng.range(-0.5, 0.5), rng.range(-0.5, 0.5), rng.range(-0.5, 0.5));
            c.sim.manifold.normal = n;
            c.sim.manifold.point_count = point_count;
            c.sim.manifold.twist_impulse = rng.range(-0.2, 0.2);
            c.sim.manifold.friction_impulse =
                Vec3::new(rng.range(-0.5, 0.5), rng.range(-0.5, 0.5), rng.range(-0.5, 0.5));
            c.sim.manifold.rolling_impulse =
                Vec3::new(rng.range(-0.2, 0.2), rng.range(-0.2, 0.2), rng.range(-0.2, 0.2));
            for j in 0..point_count {
                c.sim.manifold.points[j] = ManifoldPoint {
                    anchor_a: Vec3::new(rng.range(-0.6, 0.6), rng.range(-0.6, 0.6), rng.range(-0.6, 0.6)),
                    anchor_b: Vec3::new(rng.range(-0.6, 0.6), rng.range(-0.6, 0.6), rng.range(-0.6, 0.6)),
                    separation: rng.range(-0.08, 0.04),
                    normal_impulse: rng.range(0.0, 2.0),
                    total_normal_impulse: 0.0,
                    feature_id: j as u32,
                    persisted: true,
                    ..ManifoldPoint::default()
                };
            }
            contacts.push(c);
        }

        let dt = 1.0 / 60.0;
        let h = dt / 4.0;
        let ctx = StepContext {
            dt,
            inv_dt: 60.0,
            h,
            inv_h: 240.0,
            substeps: 4,
            gravity: Vec3::new(0.0, -10.0, 0.0),
            contact_softness: crate::solver::make_soft(30.0, 10.0, h),
            static_softness: crate::solver::make_soft(60.0, 5.0, h),
            restitution_threshold: 1.0,
            restitution_iterations: 2,
            contact_speed: 3.0,
            max_linear_speed: 400.0,
            enable_warm_starting: true,
        };
        (bodies, contacts, states, ctx)
    }

    fn run_wide_pipeline<W: SimdWide>(
        bodies: &[Body],
        contacts_in: &[Contact],
        states_in: &[BodyState],
        ctx: &StepContext,
    ) -> (Vec<BodyState>, Vec<Contact>) {
        let mut contacts = contacts_in.to_vec();
        let mut states = states_in.to_vec();
        let lanes = W::LANES;
        let group_count = contacts.len().div_ceil(lanes);
        let mut groups = vec![ContactConstraintW::<W>::zero(); group_count];
        let states_sync = SyncSlice::from_slice(&mut states);

        for (g, slot) in groups.iter_mut().enumerate() {
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            let base = g * lanes;
            for (lane, dst) in ids.iter_mut().take(lanes).enumerate() {
                if base + lane < contacts.len() {
                    *dst = (base + lane) as i32;
                }
            }
            prepare_group::<W>(slot, &ids, bodies, &contacts, states_sync, ctx);
        }
        warm_start_slice::<W>(&groups, states_sync);
        push_slice::<W>(&mut groups, states_sync, ctx);
        relax_slice::<W>(&mut groups, states_sync, ctx);
        restitution_slice::<W>(&mut groups, states_sync, ctx);

        let contacts_sync = SyncSlice::from_slice(&mut contacts);
        for g in &groups {
            store_group::<W>(g, contacts_sync);
        }
        (states, contacts)
    }

    fn assert_results_bit_equal(
        label: &str,
        expected_states: &[BodyState],
        expected_contacts: &[Contact],
        got_states: &[BodyState],
        got_contacts: &[Contact],
    ) {
        use crate::hash::StateHash;
        assert_eq!(expected_states.len(), got_states.len());
        for (i, (a, b)) in expected_states.iter().zip(got_states.iter()).enumerate() {
            let va = [a.v.x, a.v.y, a.v.z, a.w.x, a.w.y, a.w.z];
            let vb = [b.v.x, b.v.y, b.v.z, b.w.x, b.w.y, b.w.z];
            for k in 0..6 {
                assert_eq!(
                    crate::float::canonical(va[k]).to_bits(),
                    crate::float::canonical(vb[k]).to_bits(),
                    "{label}: body state {i} field {k} diverged: {} vs {}",
                    va[k],
                    vb[k]
                );
            }
        }
        assert_eq!(expected_contacts.len(), got_contacts.len());
        for (i, (a, b)) in expected_contacts.iter().zip(got_contacts.iter()).enumerate() {
            assert_eq!(
                a.state_hash(),
                b.state_hash(),
                "{label}: contact {i} hash diverged"
            );
        }
    }

    #[test]
    fn ten_thousand_random_contact_rows_match_across_all_wide_backends() {
        let (bodies, contacts, states, ctx) = make_random_batch(10_000);
        let (ref_s4, ref_c4) = run_wide_pipeline::<ScalarW4>(&bodies, &contacts, &states, &ctx);
        let (s8, c8) = run_wide_pipeline::<ScalarW8>(&bodies, &contacts, &states, &ctx);
        assert_results_bit_equal("ScalarW8 vs ScalarW4", &ref_s4, &ref_c4, &s8, &c8);

        // det-scan: allow(arch_cfg): test SSE2 and AVX2 backends on x86_64
        #[cfg(target_arch = "x86_64")]
        {
            use crate::solver::wide::lanes::sse2::Sse2W4;
            let (sse_s, sse_c) = run_wide_pipeline::<Sse2W4>(&bodies, &contacts, &states, &ctx);
            assert_results_bit_equal("Sse2W4 vs ScalarW4", &ref_s4, &ref_c4, &sse_s, &sse_c);

            if crate::solver::wide::lanes::is_avx2_available() {
                use crate::solver::wide::lanes::avx2::Avx2W8;
                #[target_feature(enable = "avx2")]
                #[allow(unsafe_code)]
                // SAFETY: this function is defined inside the `is_avx2_available()` branch, so AVX2 is legal.
                unsafe fn run_avx2(
                    bodies: &[Body],
                    contacts: &[Contact],
                    states: &[BodyState],
                    ctx: &StepContext,
                ) -> (Vec<BodyState>, Vec<Contact>) {
                    run_wide_pipeline::<Avx2W8>(bodies, contacts, states, ctx)
                }
                // SAFETY: guarded by `is_avx2_available()`.
                #[allow(unsafe_code)]
                let (avx_s, avx_c) = unsafe { run_avx2(&bodies, &contacts, &states, &ctx) };
                assert_results_bit_equal("Avx2W8 vs ScalarW4", &ref_s4, &ref_c4, &avx_s, &avx_c);
            }
        }

        // det-scan: allow(arch_cfg): test NEON backend on aarch64
        #[cfg(target_arch = "aarch64")]
        {
            use crate::solver::wide::lanes::neon::NeonW4;
            let (neon_s, neon_c) = run_wide_pipeline::<NeonW4>(&bodies, &contacts, &states, &ctx);
            assert_results_bit_equal("NeonW4 vs ScalarW4", &ref_s4, &ref_c4, &neon_s, &neon_c);
        }
    }
}
