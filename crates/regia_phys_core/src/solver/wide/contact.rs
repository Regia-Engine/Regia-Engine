// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/contact_solver_wide.inl, MIT licence.
//! The canonical contact row arithmetic (`prepare`, `warm_start`, `push`, `recover`, `relax`,
//! `restitution`, `store`), generic over [`SimdWide`].
//!
//! Contact rows use the scalar-canonical expressions in scalar or hardware SIMD lane groups.
//! Per-axis masses preserve motion locks, including planar worlds. Lanes never read one another.
//! Active lanes in each group share their point count and group-level branches so padding and
//! group width cannot change signed-zero behavior. Multi-manifold and hit-event contacts use the
//! scalar stages in the same graph color.

use crate::body::{Body, BodyType, NULL};
use crate::constants::{
    FLT_EPSILON, FLT_MAX, FLT_MIN, LINEAR_SLOP, MAX_MANIFOLD_POINTS, MIN_FRICTION_WEIGHT,
    SPECULATIVE_DISTANCE, TOI_RIGID_SEPARATION_LIMIT,
};
use crate::contact::Contact;
use crate::island::AWAKE_SET;
use crate::linalg::Vec3;
use crate::solver::sync_buf::SyncSlice;
use crate::solver::wide::lanes::{
    BodyStateW, BodyVelW, MAX_SIMD_WIDTH, QuatW, SimdWide, SymMatrix2W, Vec2W, Vec3W,
};

const FLAG_ANY_RECOVERY: u8 = 1 << 0;
const FLAG_HAS_BODY_A: u8 = 1 << 1;
const FLAG_HAS_BODY_B: u8 = 1 << 2;
const FLAG_ANY_ROLLING: u8 = 1 << 3;
const FLAG_NONZERO_RESTITUTION: u8 = 1 << 4;
const FLAG_ALL_DYNAMIC: u8 = 1 << 5;
const FLAG_ALL_STATIC: u8 = 1 << 6;
const FLAG_LINEAR_LOCKED: u8 = 1 << 7;
use crate::solver::{BodyState, StepContext};

/// Full column-major matrix; off-diagonal entries need not have identical rounded bits.
#[derive(Clone, Copy)]
pub(crate) struct Matrix3W<W: SimdWide> {
    cxx: W::Float,
    cxy: W::Float,
    cxz: W::Float,
    cyx: W::Float,
    cyy: W::Float,
    cyz: W::Float,
    czx: W::Float,
    czy: W::Float,
    czz: W::Float,
}
impl<W: SimdWide> Matrix3W<W> {
    fn zero() -> Self {
        let z = W::zero();
        Self {
            cxx: z,
            cxy: z,
            cxz: z,
            cyx: z,
            cyy: z,
            cyz: z,
            czx: z,
            czy: z,
            czz: z,
        }
    }
    #[inline(always)]
    fn mul_v(self, v: Vec3W<W>) -> Vec3W<W> {
        Vec3W {
            x: W::add(
                W::add(W::mul(self.cxx, v.x), W::mul(self.cyx, v.y)),
                W::mul(self.czx, v.z),
            ),
            y: W::add(
                W::add(W::mul(self.cxy, v.x), W::mul(self.cyy, v.y)),
                W::mul(self.czy, v.z),
            ),
            z: W::add(
                W::add(W::mul(self.cxz, v.x), W::mul(self.cyz, v.y)),
                W::mul(self.czz, v.z),
            ),
        }
    }
    #[inline(always)]
    fn mul_sub_v(self, a: Vec3W<W>, b: Vec3W<W>) -> Vec3W<W> {
        a.sub(self.mul_v(b))
    }
    #[inline(always)]
    fn mul_add_v(self, a: Vec3W<W>, b: Vec3W<W>) -> Vec3W<W> {
        a.add(self.mul_v(b))
    }
    fn add(self, b: Self) -> Self {
        Self {
            cxx: W::add(self.cxx, b.cxx),
            cxy: W::add(self.cxy, b.cxy),
            cxz: W::add(self.cxz, b.cxz),
            cyx: W::add(self.cyx, b.cyx),
            cyy: W::add(self.cyy, b.cyy),
            cyz: W::add(self.cyz, b.cyz),
            czx: W::add(self.czx, b.czx),
            czy: W::add(self.czy, b.czy),
            czz: W::add(self.czz, b.czz),
        }
    }
    fn invert(self) -> Self {
        let cx: Vec3W<W> = Vec3W {
            x: self.cxx,
            y: self.cxy,
            z: self.cxz,
        };
        let cy: Vec3W<W> = Vec3W {
            x: self.cyx,
            y: self.cyy,
            z: self.cyz,
        };
        let cz: Vec3W<W> = Vec3W {
            x: self.czx,
            y: self.czy,
            z: self.czz,
        };
        let r0 = cy.cross(cz);
        let det = cx.dot(r0);
        let valid = W::gt(W::abs(det), W::splat(1000.0 * FLT_MIN));
        let inv = W::div(W::splat(1.0), det);
        let r0 = blend_v(Vec3W::zero(), r0.scale(inv), valid);
        let r1 = blend_v(Vec3W::zero(), cz.cross(cx).scale(inv), valid);
        let r2 = blend_v(Vec3W::zero(), cx.cross(cy).scale(inv), valid);
        Self {
            cxx: r0.x,
            cxy: r1.x,
            cxz: r2.x,
            cyx: r0.y,
            cyy: r1.y,
            cyz: r2.y,
            czx: r0.z,
            czy: r1.z,
            czz: r2.z,
        }
    }
}

#[inline(always)]
fn canonical_w<W: SimdWide>(v: W::Float) -> W::Float {
    W::blend(
        W::splat(f32::from_bits(crate::float::CANONICAL_NAN_BITS)),
        W::add(v, W::zero()),
        W::gt(W::abs(v), W::splat(-1.0)),
    )
}
#[inline(always)]
fn det_max_w<W: SimdWide>(a: W::Float, b: W::Float) -> W::Float {
    let valid_a = W::gt(W::abs(a), W::splat(-1.0));
    canonical_w::<W>(W::blend(b, W::blend(a, b, W::lt(a, b)), valid_a))
}
// Projection onto the nonnegative half-line selects the positive input, or literal +0 for a
// negative value, either zero or a NaN. This is the canonical maximum against +0 in one compare.
#[inline(always)]
fn nonnegative<W: SimdWide>(value: W::Float) -> W::Float {
    W::max(value, W::zero())
}
#[inline(always)]
fn det_min_w<W: SimdWide>(a: W::Float, b: W::Float) -> W::Float {
    let valid_a = W::gt(W::abs(a), W::splat(-1.0));
    canonical_w::<W>(W::blend(b, W::blend(a, b, W::gt(a, b)), valid_a))
}
/// Only the nonnegative impulse in excess of the support reference is compliant.
#[inline(always)]
pub(crate) fn excess_impulse<W: SimdWide>(impulse: W::Float, support: W::Float) -> W::Float {
    nonnegative::<W>(W::sub(impulse, support))
}

/// Positional projection leaves a roundoff margin for a compressive reaction.
#[inline(always)]
pub(crate) fn supported_overlap<W: SimdWide>(
    s: W::Float,
    support: W::Float,
    mass: W::Float,
    h: f32,
) -> W::Float {
    let zero = W::zero();
    let has_support = W::gt(support, zero);
    if !W::any_true(has_support) {
        return s;
    }
    let denominator = W::blend(W::splat(1.0), mass, W::gt(mass, zero));
    let slack = W::min(
        W::mul(W::splat(h), W::div(support, denominator)),
        W::splat(crate::constants::TOI_RIGID_SEPARATION),
    );
    W::blend(s, W::min(W::add(s, slack), zero), has_support)
}

#[inline(always)]
fn clamp_w<W: SimdWide>(value: W::Float, lo: W::Float, hi: W::Float) -> W::Float {
    let value = W::blend(value, lo, W::lt(value, lo));
    canonical_w::<W>(W::blend(value, hi, W::gt(value, hi)))
}
#[inline(always)]
fn rotate<W: SimdWide>(q: super::lanes::QuatW<W>, v: Vec3W<W>) -> Vec3W<W> {
    let t1 = q.v.cross(v);
    let t2 = t1.add_scaled(q.s, v);
    v.add_scaled(W::splat(2.0), q.v.cross(t2))
}
#[inline(always)]
fn separation_with_dp<W: SimdWide>(
    anchor_a: Vec3W<W>,
    anchor_b: Vec3W<W>,
    base_separation: W::Float,
    normal: Vec3W<W>,
    dp_ab: Vec3W<W>,
    dq_a: QuatW<W>,
    dq_b: QuatW<W>,
) -> W::Float {
    W::add(
        dp_ab
            .add(rotate(dq_b, anchor_b).sub(rotate(dq_a, anchor_a)))
            .dot(normal),
        base_separation,
    )
}
#[inline(always)]
fn apply_unlocked<W: SimdWide>(
    a: &mut BodyVelW<W>,
    b: &mut BodyVelW<W>,
    inv_mass: (W::Float, W::Float),
    inertia: (Matrix3W<W>, Matrix3W<W>),
    p: Vec3W<W>,
    anchors: (Vec3W<W>, Vec3W<W>),
) {
    a.v = a.v.sub(p.scale(inv_mass.0));
    b.v = b.v.add(p.scale(inv_mass.1));
    a.w = a.w.sub(inertia.0.mul_v(anchors.0.cross(p)));
    b.w = b.w.add(inertia.1.mul_v(anchors.1.cross(p)));
}
#[inline(always)]
fn apply_locked<W: SimdWide>(
    a: &mut BodyVelW<W>,
    b: &mut BodyVelW<W>,
    mass: (Vec3W<W>, Vec3W<W>),
    inertia: (Matrix3W<W>, Matrix3W<W>),
    p: Vec3W<W>,
    anchors: (Vec3W<W>, Vec3W<W>),
) {
    a.v = a.v.sub(component_product(mass.0, p));
    b.v = b.v.add(component_product(mass.1, p));
    a.w = a.w.sub(inertia.0.mul_v(anchors.0.cross(p)));
    b.w = b.w.add(inertia.1.mul_v(anchors.1.cross(p)));
}

#[inline(always)]
fn component_product<W: SimdWide>(a: Vec3W<W>, b: Vec3W<W>) -> Vec3W<W> {
    Vec3W {
        x: W::mul(a.x, b.x),
        y: W::mul(a.y, b.y),
        z: W::mul(a.z, b.z),
    }
}
#[inline(always)]
fn masked_mass<W: SimdWide>(a: Vec3W<W>, b: Vec3W<W>, mass: Vec3W<W>) -> W::Float {
    let v = component_product(component_product(a, b), mass);
    W::add(W::add(v.x, v.y), v.z)
}

/// Hot per-point fields read and updated on every normal push pass.
#[derive(Clone, Copy)]
pub(crate) struct ContactHotPointW<W: SimdWide> {
    pub anchor_a: Vec3W<W>,
    pub anchor_b: Vec3W<W>,
    // Separation at the most recent push or relax pose, shared by adjacent velocity-only visits.
    pub pose_separation: W::Float,
    pub normal_impulse: W::Float,
    pub support_impulse: W::Float,
    pub normal_mass: W::Float,
}

impl<W: SimdWide> ContactHotPointW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            anchor_a: Vec3W::zero(),
            anchor_b: Vec3W::zero(),
            pose_separation: z,
            normal_impulse: z,
            support_impulse: z,
            normal_mass: z,
        }
    }
}

/// Hot group fields streamed by the normal push and recovery loops (~1 KB on 4-wide).
#[repr(align(16))]
#[derive(Clone, Copy)]
pub(crate) struct ContactHotW<W: SimdWide> {
    /// 1-based awake body indices (0 = static / inactive lane).
    pub index_a: W::Indices,
    pub index_b: W::Indices,
    /// Packed group-uniform branch flags (`FLAG_*`).
    pub flags: u8,
    pub point_count: u8,
    /// Scalar inverse masses used directly when `FLAG_LINEAR_LOCKED == 0`.
    pub inv_mass_a: W::Float,
    pub inv_mass_b: W::Float,
    pub inv_i_a: Matrix3W<W>,
    pub inv_i_b: Matrix3W<W>,
    pub normal: Vec3W<W>,
    pub static_mask: W::Float,
    pub points: [ContactHotPointW<W>; MAX_MANIFOLD_POINTS],
}

impl<W: SimdWide> ContactHotW<W> {
    /// Whether any lane in this group requires static-slop recovery passes.
    #[inline(always)]
    pub fn any_recovery(&self) -> bool {
        (self.flags & FLAG_ANY_RECOVERY) != 0
    }

    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            index_a: W::zero_indices(),
            index_b: W::zero_indices(),
            flags: 0,
            point_count: 0,
            inv_mass_a: z,
            inv_mass_b: z,
            inv_i_a: Matrix3W::zero(),
            inv_i_b: Matrix3W::zero(),
            normal: Vec3W::zero(),
            static_mask: z,
            points: [ContactHotPointW::zero(); MAX_MANIFOLD_POINTS],
        }
    }
}

/// Per-point fields needed only during pose recomputation, relax and impulse store.
#[derive(Clone, Copy)]
pub(crate) struct ContactFrictionPointW<W: SimdWide> {
    pub base_separation: W::Float,
    pub lever_arm: W::Float,
    pub total_normal_impulse: W::Float,
}

impl<W: SimdWide> ContactFrictionPointW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            base_separation: z,
            lever_arm: z,
            total_normal_impulse: z,
        }
    }
}

/// Friction and twist fields touched by warm-start, relax and store, untouched by reused-pose push.
#[repr(align(16))]
#[derive(Clone, Copy)]
pub(crate) struct ContactFrictionW<W: SimdWide> {
    pub tangent1: Vec3W<W>,
    pub tangent2: Vec3W<W>,
    pub center_a: Vec3W<W>,
    pub center_b: Vec3W<W>,
    pub tangent_mass: SymMatrix2W<W>,
    pub friction_impulse: Vec2W<W>,
    pub friction: W::Float,
    pub twist_mass: W::Float,
    pub twist_impulse: W::Float,
    pub tangent_velocity1: W::Float,
    pub tangent_velocity2: W::Float,
    pub points: [ContactFrictionPointW<W>; MAX_MANIFOLD_POINTS],
}

impl<W: SimdWide> ContactFrictionW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            tangent1: Vec3W::zero(),
            tangent2: Vec3W::zero(),
            center_a: Vec3W::zero(),
            center_b: Vec3W::zero(),
            tangent_mass: SymMatrix2W::zero(),
            friction_impulse: Vec2W::zero(),
            friction: z,
            twist_mass: z,
            twist_impulse: z,
            tangent_velocity1: z,
            tangent_velocity2: z,
            points: [ContactFrictionPointW::zero(); MAX_MANIFOLD_POINTS],
        }
    }
}

/// Cold fields touched only for rolling resistance, restitution, recovery, or linear locks.
#[repr(align(16))]
#[derive(Clone, Copy)]
pub(crate) struct ContactColdW<W: SimdWide> {
    pub inv_mass_vec_a: Vec3W<W>,
    pub inv_mass_vec_b: Vec3W<W>,
    pub rolling_mass: Matrix3W<W>,
    pub rolling_impulse: Vec3W<W>,
    pub rolling_resistance: W::Float,
    pub rolling_mask: W::Float,
    pub restitution: W::Float,
    /// Lanes whose row takes the static-slop recovery passes: two or more points against a static
    /// body made of finite convex shapes.
    pub recovery_mask: W::Float,
    pub relative_velocity: [W::Float; MAX_MANIFOLD_POINTS],
    pub restitution_impulse: [W::Float; MAX_MANIFOLD_POINTS],
}

impl<W: SimdWide> ContactColdW<W> {
    #[inline(always)]
    pub fn zero() -> Self {
        let z = W::zero();
        Self {
            inv_mass_vec_a: Vec3W::zero(),
            inv_mass_vec_b: Vec3W::zero(),
            rolling_mass: Matrix3W::zero(),
            rolling_impulse: Vec3W::zero(),
            rolling_resistance: z,
            rolling_mask: z,
            restitution: z,
            recovery_mask: z,
            relative_velocity: [z; MAX_MANIFOLD_POINTS],
            restitution_impulse: [z; MAX_MANIFOLD_POINTS],
        }
    }
}

/// Mutable references to the hot, friction and cold slots of one wide group.
pub(crate) struct WideGroupMut<'a, W: SimdWide> {
    pub hot: &'a mut ContactHotW<W>,
    pub friction: &'a mut ContactFrictionW<W>,
    pub cold: &'a mut ContactColdW<W>,
}

/// Shared references to the hot, friction and cold slots of one wide group.
pub(crate) struct WideGroupRef<'a, W: SimdWide> {
    pub hot: &'a ContactHotW<W>,
    pub friction: &'a ContactFrictionW<W>,
    pub cold: &'a ContactColdW<W>,
}

/// Parallel SoA buffers for wide contact groups, split into hot, friction and cold arrays.
pub(crate) struct WideGroups<W: SimdWide> {
    pub hot: Vec<ContactHotW<W>>,
    pub friction: Vec<ContactFrictionW<W>>,
    pub cold: Vec<ContactColdW<W>>,
}

impl<W: SimdWide> WideGroups<W> {
    pub fn new() -> Self {
        Self {
            hot: Vec::new(),
            friction: Vec::new(),
            cold: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.hot.len()
    }

    pub fn resize(&mut self, len: usize) {
        self.hot.resize_with(len, ContactHotW::zero);
        self.friction.resize_with(len, ContactFrictionW::zero);
        self.cold.resize_with(len, ContactColdW::zero);
    }
}

/// Point inputs transposed while each source manifold is in cache. A missing point or padding
/// lane supplies positive zeros; the point mask still gates its mass and friction weight.
#[derive(Clone, Copy)]
struct PointLanes<W: SimdWide> {
    anchor_a: [W::Lanes; 3],
    anchor_b: [W::Lanes; 3],
    separation: W::Lanes,
    normal_impulse: W::Lanes,
    support_impulse: W::Lanes,
}

impl<W: SimdWide> Default for PointLanes<W> {
    #[inline(always)]
    fn default() -> Self {
        Self {
            anchor_a: [W::Lanes::default(); 3],
            anchor_b: [W::Lanes::default(); 3],
            separation: W::Lanes::default(),
            normal_impulse: W::Lanes::default(),
            support_impulse: W::Lanes::default(),
        }
    }
}

impl<W: SimdWide> PointLanes<W> {
    #[inline(always)]
    fn load_anchor(axes: &[W::Lanes; 3]) -> Vec3W<W> {
        Vec3W {
            x: W::load(axes[0].as_ref()),
            y: W::load(axes[1].as_ref()),
            z: W::load(axes[2].as_ref()),
        }
    }
}

/// Prepare one wide constraint group from manifold `manifold_index` of `contact_ids[0..W::LANES]`
/// (`NULL` for inactive lanes). Returns `true` when any lane in the group has positive restitution
/// (Box3D's `b3PrepareConstraintW`).
#[inline(always)]
pub(crate) fn prepare_group<W: SimdWide>(
    slot: WideGroupMut<'_, W>,
    contact_ids: &[i32; MAX_SIMD_WIDTH],
    manifold_index: usize,
    bodies: &[Body],
    contacts: &[Contact],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) -> bool {
    let WideGroupMut { hot, friction, cold } = slot;
    let lanes = W::LANES;
    let zero_w = W::zero();
    let one_w = W::splat(1.0);
    let two_w = W::splat(2.0);
    let inv_tau = W::splat(1.0 / SPECULATIVE_DISTANCE);
    let min_friction_weight = W::splat(MIN_FRICTION_WEIGHT);
    let min_det = W::splat(1000.0 * FLT_MIN);
    let separation_limit = W::splat(TOI_RIGID_SEPARATION_LIMIT);
    let warm_start_scale = if ctx.enable_warm_starting { one_w } else { zero_w };

    let mut index_a = W::zero_indices();
    let mut index_b = W::zero_indices();
    let mut m_a_arr = W::Lanes::default();
    let mut m_b_arr = W::Lanes::default();
    let mut linear_locks = W::Lanes::default();
    let mut ia_cyx = W::Lanes::default();
    let mut ia_czx = W::Lanes::default();
    let mut ia_czy = W::Lanes::default();
    let mut ia_cxx = W::Lanes::default();
    let mut ia_cxy = W::Lanes::default();
    let mut ia_cxz = W::Lanes::default();
    let mut ia_cyy = W::Lanes::default();
    let mut ia_cyz = W::Lanes::default();
    let mut ia_czz = W::Lanes::default();
    let mut ib_cyx = W::Lanes::default();
    let mut ib_czx = W::Lanes::default();
    let mut ib_czy = W::Lanes::default();
    let mut ib_cxx = W::Lanes::default();
    let mut ib_cxy = W::Lanes::default();
    let mut ib_cxz = W::Lanes::default();
    let mut ib_cyy = W::Lanes::default();
    let mut ib_cyz = W::Lanes::default();
    let mut ib_czz = W::Lanes::default();

    let mut friction_arr = W::Lanes::default();
    let mut rolling_arr = W::Lanes::default();
    let mut restitution_arr = W::Lanes::default();
    let mut tv_x = W::Lanes::default();
    let mut tv_y = W::Lanes::default();
    let mut tv_z = W::Lanes::default();
    let mut sep_floors = W::splat_lanes(-FLT_MAX);

    let mut point_inputs = [PointLanes::<W>::default(); MAX_MANIFOLD_POINTS];
    let mut point_counts = W::zero_indices();
    let mut point_count = 0usize;

    let mut nx = W::Lanes::default();
    let mut ny = W::Lanes::default();
    let mut nz = W::Lanes::default();
    let mut twist_imp = W::Lanes::default();
    let mut fi_x = W::Lanes::default();
    let mut fi_y = W::Lanes::default();
    let mut fi_z = W::Lanes::default();
    let mut ri_x = W::Lanes::default();
    let mut ri_y = W::Lanes::default();
    let mut ri_z = W::Lanes::default();
    let mut static_arr = W::Lanes::default();
    let mut recovery_arr = W::Lanes::default();
    let mut any_recovery = false;
    let mut any_rolling_nonzero = false;
    let mut any_rolling_pos = false;
    let mut any_restitution_nonzero = false;
    let mut any_restitution_pos = false;
    let mut any_a = 0i32;
    let mut any_b = 0i32;
    let mut any_linear_locked = false;
    let mut any_had_toi = false;
    let mut any_static = false;
    let mut all_static = true;

    for (lane, &cid) in contact_ids.iter().enumerate().take(lanes) {
        if cid == NULL {
            all_static = false;
            continue;
        }
        let contact = &contacts[cid as usize];
        let body_a = &bodies[contact.body_a() as usize];
        let body_b = &bodies[contact.body_b() as usize];
        let awake_a = body_a.set_index == AWAKE_SET;
        let awake_b = body_b.set_index == AWAKE_SET;
        let ia = if awake_a { body_a.local_index + 1 } else { 0 };
        let ib = if awake_b { body_b.local_index + 1 } else { 0 };
        index_a.as_mut()[lane] = ia;
        index_b.as_mut()[lane] = ib;
        any_a |= ia;
        any_b |= ib;
        // A higher dominance rank keeps its velocity.
        let (mass_a, inertia_a) = super::super::contact::contact_inverse_mass(body_a, body_b, awake_a);
        m_a_arr.as_mut()[lane] = mass_a;
        if awake_a && body_a.is_dynamic() {
            ia_cyx.as_mut()[lane] = inertia_a.cy.x;
            ia_czx.as_mut()[lane] = inertia_a.cz.x;
            ia_czy.as_mut()[lane] = inertia_a.cz.y;
            ia_cxx.as_mut()[lane] = inertia_a.cx.x;
            ia_cxy.as_mut()[lane] = inertia_a.cx.y;
            ia_cxz.as_mut()[lane] = inertia_a.cx.z;
            ia_cyy.as_mut()[lane] = inertia_a.cy.y;
            ia_cyz.as_mut()[lane] = inertia_a.cy.z;
            ia_czz.as_mut()[lane] = inertia_a.cz.z;
        }
        let (mass_b, inertia_b) = super::super::contact::contact_inverse_mass(body_b, body_a, awake_b);
        m_b_arr.as_mut()[lane] = mass_b;
        if awake_b && body_b.is_dynamic() {
            ib_cyx.as_mut()[lane] = inertia_b.cy.x;
            ib_czx.as_mut()[lane] = inertia_b.cz.x;
            ib_czy.as_mut()[lane] = inertia_b.cz.y;
            ib_cxx.as_mut()[lane] = inertia_b.cx.x;
            ib_cxy.as_mut()[lane] = inertia_b.cx.y;
            ib_cxz.as_mut()[lane] = inertia_b.cx.z;
            ib_cyy.as_mut()[lane] = inertia_b.cy.y;
            ib_cyz.as_mut()[lane] = inertia_b.cy.z;
            ib_czz.as_mut()[lane] = inertia_b.cz.z;
        }
        let linear_locked =
            (awake_a && body_a.motion_locks.any_linear()) || (awake_b && body_b.motion_locks.any_linear());
        if linear_locked {
            linear_locks.as_mut()[lane] = 1.0;
            any_linear_locked = true;
        }
        let is_static = body_a.body_type == BodyType::Static || body_b.body_type == BodyType::Static;
        if is_static {
            static_arr.as_mut()[lane] = 1.0;
            any_static = true;
        } else {
            all_static = false;
        }
        friction_arr.as_mut()[lane] = contact.sim.friction;
        let rolling = contact.sim.rolling_resistance;
        if rolling.to_bits() != 0 {
            any_rolling_nonzero = true;
            rolling_arr.as_mut()[lane] = rolling;
            if rolling > 0.0 {
                any_rolling_pos = true;
            }
        }
        let rest = contact.sim.restitution;
        if rest.to_bits() != 0 {
            any_restitution_nonzero = true;
            restitution_arr.as_mut()[lane] = rest;
            if rest > 0.0 {
                any_restitution_pos = true;
            }
        }
        tv_x.as_mut()[lane] = contact.sim.tangent_velocity.x;
        tv_y.as_mut()[lane] = contact.sim.tangent_velocity.y;
        tv_z.as_mut()[lane] = contact.sim.tangent_velocity.z;
        // A contact the continuous stage advanced to its time of impact holds its points at a small
        // rigid separation.
        let had_toi = (awake_a && body_a.had_time_of_impact) || (awake_b && body_b.had_time_of_impact);
        if had_toi {
            any_had_toi = true;
            sep_floors.as_mut()[lane] = crate::ccd::separation_floor(true);
        }

        let manifold = if manifold_index == 0 {
            &contact.sim.manifold
        } else {
            &contact.sim.manifolds()[manifold_index]
        };
        let inv_mass_sum = mass_a + mass_b;
        for (input, point) in point_inputs
            .iter_mut()
            .zip(&manifold.points[..manifold.point_count])
        {
            input.anchor_a[0].as_mut()[lane] = point.anchor_a.x;
            input.anchor_a[1].as_mut()[lane] = point.anchor_a.y;
            input.anchor_a[2].as_mut()[lane] = point.anchor_a.z;
            input.anchor_b[0].as_mut()[lane] = point.anchor_b.x;
            input.anchor_b[1].as_mut()[lane] = point.anchor_b.y;
            input.anchor_b[2].as_mut()[lane] = point.anchor_b.z;
            input.separation.as_mut()[lane] = super::super::support::resolved_gap(
                point.separation,
                point.support_impulse,
                inv_mass_sum,
                ctx.h,
            );
            input.support_impulse.as_mut()[lane] = point.support_impulse;
            input.normal_impulse.as_mut()[lane] = point.normal_impulse;
        }
        point_counts.as_mut()[lane] = manifold.point_count as i32;
        if manifold.point_count > point_count {
            point_count = manifold.point_count;
        }
        if is_recovery_row(manifold.point_count, body_a, body_b) {
            recovery_arr.as_mut()[lane] = 1.0;
            any_recovery = true;
        }
        nx.as_mut()[lane] = manifold.normal.x;
        ny.as_mut()[lane] = manifold.normal.y;
        nz.as_mut()[lane] = manifold.normal.z;
        twist_imp.as_mut()[lane] = manifold.twist_impulse;
        fi_x.as_mut()[lane] = manifold.friction_impulse.x;
        fi_y.as_mut()[lane] = manifold.friction_impulse.y;
        fi_z.as_mut()[lane] = manifold.friction_impulse.z;
        if rolling > 0.0 {
            ri_x.as_mut()[lane] = manifold.rolling_impulse.x;
            ri_y.as_mut()[lane] = manifold.rolling_impulse.y;
            ri_z.as_mut()[lane] = manifold.rolling_impulse.z;
        }
    }

    hot.index_a = index_a;
    hot.index_b = index_b;
    hot.point_count = point_count as u8;
    hot.static_mask = W::gt(W::load(static_arr.as_ref()), zero_w);
    if any_recovery {
        cold.recovery_mask = W::gt(W::load(recovery_arr.as_ref()), zero_w);
    }

    let m_a = W::load(m_a_arr.as_ref());
    let m_b = W::load(m_b_arr.as_ref());
    hot.inv_mass_a = m_a;
    hot.inv_mass_b = m_b;
    let inv_i_a = if any_a != 0 {
        Matrix3W {
            cyx: W::load(ia_cyx.as_ref()),
            czx: W::load(ia_czx.as_ref()),
            czy: W::load(ia_czy.as_ref()),
            cxx: W::load(ia_cxx.as_ref()),
            cxy: W::load(ia_cxy.as_ref()),
            cxz: W::load(ia_cxz.as_ref()),
            cyy: W::load(ia_cyy.as_ref()),
            cyz: W::load(ia_cyz.as_ref()),
            czz: W::load(ia_czz.as_ref()),
        }
    } else {
        Matrix3W::zero()
    };
    let inv_i_b = if any_b != 0 {
        Matrix3W {
            cyx: W::load(ib_cyx.as_ref()),
            czx: W::load(ib_czx.as_ref()),
            czy: W::load(ib_czy.as_ref()),
            cxx: W::load(ib_cxx.as_ref()),
            cxy: W::load(ib_cxy.as_ref()),
            cxz: W::load(ib_cxz.as_ref()),
            cyy: W::load(ib_cyy.as_ref()),
            cyz: W::load(ib_cyz.as_ref()),
            czz: W::load(ib_czz.as_ref()),
        }
    } else {
        Matrix3W::zero()
    };
    hot.inv_i_a = inv_i_a;
    hot.inv_i_b = inv_i_b;

    if any_linear_locked {
        let mut mass_axes_a = [W::Lanes::default(); 3];
        let mut mass_axes_b = [W::Lanes::default(); 3];
        for (lane, &cid) in contact_ids.iter().enumerate().take(lanes) {
            if cid == NULL {
                continue;
            }
            let contact = &contacts[cid as usize];
            let body_a = &bodies[contact.body_a() as usize];
            let body_b = &bodies[contact.body_b() as usize];
            let va = body_a
                .motion_locks
                .inv_mass_vec(m_a_arr.as_ref()[lane])
                .to_array();
            let vb = body_b
                .motion_locks
                .inv_mass_vec(m_b_arr.as_ref()[lane])
                .to_array();
            for axis in 0..3 {
                mass_axes_a[axis].as_mut()[lane] = va[axis];
                mass_axes_b[axis].as_mut()[lane] = vb[axis];
            }
        }
        cold.inv_mass_vec_a = Vec3W {
            x: W::load(mass_axes_a[0].as_ref()),
            y: W::load(mass_axes_a[1].as_ref()),
            z: W::load(mass_axes_a[2].as_ref()),
        };
        cold.inv_mass_vec_b = Vec3W {
            x: W::load(mass_axes_b[0].as_ref()),
            y: W::load(mass_axes_b[1].as_ref()),
            z: W::load(mass_axes_b[2].as_ref()),
        };
    }

    friction.friction = W::load(friction_arr.as_ref());
    let tangent_velocity = Vec3W {
        x: W::load(tv_x.as_ref()),
        y: W::load(tv_y.as_ref()),
        z: W::load(tv_z.as_ref()),
    };

    let inv_i_ab = inv_i_a.add(inv_i_b);
    let mut has_nonzero_restitution = false;
    if any_restitution_nonzero {
        cold.restitution = W::load(restitution_arr.as_ref());
        has_nonzero_restitution = !W::all_zero(cold.restitution);
    }
    if any_rolling_nonzero {
        cold.rolling_resistance = W::load(rolling_arr.as_ref());
        cold.rolling_mask = W::gt(cold.rolling_resistance, zero_w);
        if any_rolling_pos {
            cold.rolling_mass = inv_i_ab.invert();
            let rolling_impulse_in: Vec3W<W> = Vec3W {
                x: W::load(ri_x.as_ref()),
                y: W::load(ri_y.as_ref()),
                z: W::load(ri_z.as_ref()),
            };
            cold.rolling_impulse = Vec3W {
                x: W::blend(
                    zero_w,
                    W::mul(warm_start_scale, rolling_impulse_in.x),
                    cold.rolling_mask,
                ),
                y: W::blend(
                    zero_w,
                    W::mul(warm_start_scale, rolling_impulse_in.y),
                    cold.rolling_mask,
                ),
                z: W::blend(
                    zero_w,
                    W::mul(warm_start_scale, rolling_impulse_in.z),
                    cold.rolling_mask,
                ),
            };
        } else {
            cold.rolling_mass = Matrix3W::zero();
            cold.rolling_impulse = Vec3W::zero();
        }
    }
    let mut flags = 0u8;
    if any_recovery {
        flags |= FLAG_ANY_RECOVERY;
    }
    if any_a != 0 {
        flags |= FLAG_HAS_BODY_A;
    }
    if any_b != 0 {
        flags |= FLAG_HAS_BODY_B;
    }
    if any_rolling_pos {
        flags |= FLAG_ANY_ROLLING;
    }
    if has_nonzero_restitution {
        flags |= FLAG_NONZERO_RESTITUTION;
    }
    if !any_static {
        flags |= FLAG_ALL_DYNAMIC;
    } else if all_static {
        flags |= FLAG_ALL_STATIC;
    }
    if any_linear_locked {
        flags |= FLAG_LINEAR_LOCKED;
    }
    hot.flags = flags;

    let normal = Vec3W {
        x: W::load(nx.as_ref()),
        y: W::load(ny.as_ref()),
        z: W::load(nz.as_ref()),
    };
    let tangent1 = normal.perp();
    let tangent2 = tangent1.cross(normal);
    hot.normal = normal;
    friction.tangent1 = tangent1;
    friction.tangent2 = tangent2;
    friction.tangent_velocity1 = tangent_velocity.dot(tangent1);
    friction.tangent_velocity2 = tangent_velocity.dot(tangent2);

    let friction_impulse_3 = Vec3W {
        x: W::load(fi_x.as_ref()),
        y: W::load(fi_y.as_ref()),
        z: W::load(fi_z.as_ref()),
    };
    friction.twist_impulse = W::mul(warm_start_scale, W::load(twist_imp.as_ref()));
    friction.friction_impulse = Vec2W {
        x: W::mul(warm_start_scale, friction_impulse_3.dot(tangent1)),
        y: W::mul(warm_start_scale, friction_impulse_3.dot(tangent2)),
    };

    let point_count_w = W::from_i32_lanes(point_counts.as_ref());
    let mut center_a = Vec3W::zero();
    let mut center_b = Vec3W::zero();
    let mut total_friction_weight = zero_w;

    let m_ab = W::add(m_a, m_b);
    let (mass_sum, linear_mask, linear_normal_mass) = if any_linear_locked {
        let mass_sum = cold.inv_mass_vec_a.add(cold.inv_mass_vec_b);
        let linear_mask = W::gt(W::load(linear_locks.as_ref()), zero_w);
        let linear_normal_mass = W::blend(m_ab, masked_mass(normal, normal, mass_sum), linear_mask);
        (mass_sum, linear_mask, linear_normal_mass)
    } else {
        (Vec3W::zero(), zero_w, m_ab)
    };
    let separation_floor = if any_had_toi {
        W::load(sep_floors.as_ref())
    } else {
        zero_w
    };
    for (point_index, input) in point_inputs[..point_count].iter().enumerate() {
        let point_mask = W::gt(point_count_w, W::splat(point_index as f32));
        let r_a = PointLanes::<W>::load_anchor(&input.anchor_a);
        let r_b = PointLanes::<W>::load_anchor(&input.anchor_b);
        let separation = W::load(input.separation.as_ref());
        let normal_impulse = W::load(input.normal_impulse.as_ref());

        let lift_mask = W::gt(separation, separation_limit);
        let lifted = if any_had_toi {
            W::blend(
                separation,
                det_max_w::<W>(separation, separation_floor),
                lift_mask,
            )
        } else {
            // Without TOI the floor is `-FLT_MAX`, which is below `TOI_RIGID_SEPARATION_LIMIT`;
            // adding `+0.0` canonicalizes `-0.0` identically to `det_max`.
            W::blend(separation, W::add(separation, zero_w), lift_mask)
        };
        let delta_r = r_b.sub(r_a);
        let base_separation = W::sub(lifted, delta_r.dot(normal));
        let pose_separation = W::add(Vec3W::zero().add(delta_r).dot(normal), base_separation);
        let weight = clamp_w::<W>(W::sub(two_w, W::mul(lifted, inv_tau)), min_friction_weight, one_w);
        let weight = W::blend(zero_w, weight, point_mask);
        center_a = center_a.add_scaled(weight, r_a);
        center_b = center_b.add_scaled(weight, r_b);
        total_friction_weight = W::add(total_friction_weight, weight);

        let rn_a = r_a.cross(normal);
        let rn_b = r_b.cross(normal);
        let k_normal = W::add(
            W::add(linear_normal_mass, rn_a.dot(inv_i_a.mul_v(rn_a))),
            rn_b.dot(inv_i_b.mul_v(rn_b)),
        );
        let valid = W::and(W::gt(k_normal, zero_w), point_mask);

        let hp = &mut hot.points[point_index];
        hp.anchor_a = r_a;
        hp.anchor_b = r_b;
        hp.pose_separation = pose_separation;
        hp.normal_impulse = W::mul(warm_start_scale, normal_impulse);
        hp.support_impulse = W::mul(warm_start_scale, W::load(input.support_impulse.as_ref()));
        hp.normal_mass = W::blend(zero_w, W::div(one_w, k_normal), valid);

        let fp = &mut friction.points[point_index];
        fp.base_separation = base_separation;
        fp.total_normal_impulse = zero_w;

        if has_nonzero_restitution {
            cold.relative_velocity[point_index] = zero_w;
            cold.restitution_impulse[point_index] = zero_w;
        }
    }

    let friction_valid = W::gt(total_friction_weight, zero_w);
    let inv_weight = W::blend(zero_w, W::div(one_w, total_friction_weight), friction_valid);
    center_a = center_a.scale(inv_weight);
    center_b = center_b.scale(inv_weight);
    friction.center_a = center_a;
    friction.center_b = center_b;

    for point_index in 0..point_count {
        let point_mask = W::gt(point_count_w, W::splat(point_index as f32));
        let d = hot.points[point_index].anchor_a.sub(center_a);
        friction.points[point_index].lever_arm = W::blend(zero_w, W::sqrt(d.dot(d)), point_mask);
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

        let (lxx, lyy, lxy) = if any_linear_locked {
            (
                W::blend(m_ab, masked_mass(tangent1, tangent1, mass_sum), linear_mask),
                W::blend(m_ab, masked_mass(tangent2, tangent2, mass_sum), linear_mask),
                W::blend(zero_w, masked_mass(tangent1, tangent2, mass_sum), linear_mask),
            )
        } else {
            (m_ab, m_ab, zero_w)
        };
        let kxx = W::add(W::add(lxx, rt_a1.dot(ia_rt_a1)), rt_b1.dot(ib_rt_b1));
        let kyy = W::add(W::add(lyy, rt_a2.dot(ia_rt_a2)), rt_b2.dot(ib_rt_b2));
        let kxy = W::add(W::add(lxy, rt_a1.dot(ia_rt_a2)), rt_b1.dot(ib_rt_b2));

        let det = W::sub(W::mul(kxx, kyy), W::mul(kxy, kxy));
        let valid = W::and(W::gt(W::abs(det), min_det), friction_valid);
        let inv_det = W::blend(zero_w, W::div(one_w, det), valid);
        friction.tangent_mass = SymMatrix2W {
            cxx: W::blend(zero_w, W::mul(inv_det, kyy), valid),
            cxy: W::blend(zero_w, W::mul(W::neg(inv_det), kxy), valid),
            cyy: W::blend(zero_w, W::mul(inv_det, kxx), valid),
        };
    }

    {
        let k_twist = normal.dot(inv_i_ab.mul_v(normal));
        friction.twist_mass = W::blend(zero_w, W::div(one_w, k_twist), W::gt(k_twist, zero_w));
    }

    if any_restitution_pos {
        let b_a = if any_a != 0 {
            W::gather_vel(states, &hot.index_a)
        } else {
            BodyVelW::zero()
        };
        let b_b = if any_b != 0 {
            W::gather_vel(states, &hot.index_b)
        } else {
            BodyVelW::zero()
        };
        let rest_mask = W::gt(cold.restitution, zero_w);
        for point_index in 0..point_count {
            let hp = &hot.points[point_index];
            let vr_a = b_a.v.add(b_a.w.cross(hp.anchor_a));
            let vr_b = b_b.v.add(b_b.w.cross(hp.anchor_b));
            cold.relative_velocity[point_index] = W::blend(zero_w, normal.dot(vr_b.sub(vr_a)), rest_mask);
        }
    }

    any_restitution_pos
}

/// Warm-start a slice of wide contact constraints (Box3D's `b3WarmStartContactsW`).
#[inline(always)]
pub(crate) fn warm_start_slice<W: SimdWide>(
    hot: &[ContactHotW<W>],
    friction: &[ContactFrictionW<W>],
    cold: &[ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
) {
    let zero_w = W::zero();
    for (idx, (h, f)) in hot.iter().zip(friction.iter()).enumerate() {
        let point_count = usize::from(h.point_count);
        let mut total_normal_impulse = zero_w;
        let mut moment_a = Vec3W::zero();
        let mut moment_b = Vec3W::zero();
        for hp in h.points.iter().take(point_count) {
            let ni = W::sub(hp.normal_impulse, hp.support_impulse);
            total_normal_impulse = W::add(total_normal_impulse, ni);
            moment_a = moment_a.add_scaled(ni, hp.anchor_a);
            moment_b = moment_b.add_scaled(ni, hp.anchor_b);
        }

        let normal = h.normal;
        let friction_impulse = f
            .tangent1
            .scale(f.friction_impulse.x)
            .add_scaled(f.friction_impulse.y, f.tangent2);
        let linear = friction_impulse.add_scaled(total_normal_impulse, normal);

        let rolling = if (h.flags & FLAG_ANY_ROLLING) != 0 {
            cold[idx].rolling_impulse
        } else {
            Vec3W::zero()
        };
        let twist = normal.scale(f.twist_impulse);
        let linear_locked = (h.flags & FLAG_LINEAR_LOCKED) != 0;
        if (h.flags & FLAG_HAS_BODY_A) != 0 {
            let angular_a = moment_a
                .cross(normal)
                .add(f.center_a.cross(friction_impulse))
                .add(twist)
                .add(rolling);
            let mut b_a = W::gather_vel(states, &h.index_a);
            b_a.w = h.inv_i_a.mul_sub_v(b_a.w, angular_a);
            b_a.v = if linear_locked {
                b_a.v.sub(component_product(cold[idx].inv_mass_vec_a, linear))
            } else {
                b_a.v.sub(linear.scale(h.inv_mass_a))
            };
            W::scatter_vel(states, &h.index_a, &b_a);
        }
        if (h.flags & FLAG_HAS_BODY_B) != 0 {
            let angular_b = moment_b
                .cross(normal)
                .add(f.center_b.cross(friction_impulse))
                .add(twist)
                .add(rolling);
            let mut b_b = W::gather_vel(states, &h.index_b);
            b_b.w = h.inv_i_b.mul_add_v(b_b.w, angular_b);
            b_b.v = if linear_locked {
                b_b.v.add(component_product(cold[idx].inv_mass_vec_b, linear))
            } else {
                b_b.v.add(linear.scale(h.inv_mass_b))
            };
            W::scatter_vel(states, &h.index_b, &b_b);
        }
    }
}

/// Push stage when the pose has not moved since `prepare_group` or the prior `relax_slice`.
///
/// Streams only `hot` (~1 KB per 4-wide group) unless a group has linear motion locks.
#[inline(always)]
pub(crate) fn push_reused_slice<W: SimdWide>(
    hot: &mut [ContactHotW<W>],
    cold: &[ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let zero = W::zero();
    let one = W::splat(1.0);
    let inv_h = W::splat(ctx.inv_h);
    let nonneg_speed = ctx.contact_speed >= 0.0;
    let neg_contact_speed = W::splat(if ctx.contact_speed == 0.0 {
        0.0
    } else {
        -ctx.contact_speed
    });
    let contact_bias_rate = W::splat(ctx.contact_softness.mass_scale * ctx.contact_softness.bias_rate);
    let static_bias_rate = W::splat(ctx.static_softness.mass_scale * ctx.static_softness.bias_rate);
    let contact_mass_scale = W::splat(ctx.contact_softness.mass_scale);
    let static_mass_scale = W::splat(ctx.static_softness.mass_scale);
    let contact_impulse_scale = W::splat(ctx.contact_softness.impulse_scale);
    let static_impulse_scale = W::splat(ctx.static_softness.impulse_scale);
    for (idx, h) in hot.iter_mut().enumerate() {
        let (bias_rate, mass_scale, impulse_scale) = if (h.flags & FLAG_ALL_DYNAMIC) != 0 {
            (contact_bias_rate, contact_mass_scale, contact_impulse_scale)
        } else if (h.flags & FLAG_ALL_STATIC) != 0 {
            (static_bias_rate, static_mass_scale, static_impulse_scale)
        } else {
            (
                W::blend(contact_bias_rate, static_bias_rate, h.static_mask),
                W::blend(contact_mass_scale, static_mass_scale, h.static_mask),
                W::blend(contact_impulse_scale, static_impulse_scale, h.static_mask),
            )
        };
        let has_a = (h.flags & FLAG_HAS_BODY_A) != 0;
        let has_b = (h.flags & FLAG_HAS_BODY_B) != 0;
        let mut a = if has_a {
            W::gather_vel(states, &h.index_a)
        } else {
            BodyVelW::zero()
        };
        let mut b = if has_b {
            W::gather_vel(states, &h.index_b)
        } else {
            BodyVelW::zero()
        };
        let locked_mass = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            let c = &cold[idx];
            Some((c.inv_mass_vec_a, c.inv_mass_vec_b))
        } else {
            None
        };
        let point_count = usize::from(h.point_count);
        for hp in h.points.iter_mut().take(point_count) {
            let s = hp.pose_separation;
            let separated = W::gt(s, zero);
            let raw_bias = W::mul(
                bias_rate,
                supported_overlap::<W>(s, hp.support_impulse, hp.normal_mass, ctx.h),
            );
            let clamped_bias = if nonneg_speed {
                // With a non-NaN floor `<= +0.0`, `W::max(a, floor)` picks `floor` on NaN or `<= floor`,
                // and adding `+0.0` folds `-0.0` to `+0.0`, matching `det_max` for every f32 bit pattern.
                W::add(W::max(raw_bias, neg_contact_speed), zero)
            } else {
                det_max_w::<W>(raw_bias, W::splat(-ctx.contact_speed))
            };
            let bias = W::blend(clamped_bias, W::mul(s, inv_h), separated);
            let ms = W::blend(mass_scale, one, separated);
            let is = W::blend(impulse_scale, zero, separated);
            let vr_a = a.v.add(a.w.cross(hp.anchor_a));
            let vr_b = b.v.add(b.w.cross(hp.anchor_b));
            let vn = vr_b.sub(vr_a).dot(h.normal);
            let impulse = W::sub(
                W::mul(W::neg(hp.normal_mass), W::add(W::mul(ms, vn), bias)),
                W::mul(is, excess_impulse::<W>(hp.normal_impulse, hp.support_impulse)),
            );
            let new_impulse = nonnegative::<W>(W::add(hp.normal_impulse, impulse));
            let applied = W::sub(new_impulse, hp.normal_impulse);
            hp.normal_impulse = new_impulse;
            let p = h.normal.scale(applied);
            if let Some(mass) = locked_mass {
                apply_locked(
                    &mut a,
                    &mut b,
                    mass,
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            } else {
                apply_unlocked(
                    &mut a,
                    &mut b,
                    (h.inv_mass_a, h.inv_mass_b),
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            }
        }
        if has_a {
            W::scatter_vel(states, &h.index_a, &a);
        }
        if has_b {
            W::scatter_vel(states, &h.index_b, &b);
        }
    }
}

/// Push stage when pose deltas must be recomputed from `BodyState::{dp, dq}`.
#[inline(always)]
pub(crate) fn push_recompute_slice<W: SimdWide>(
    hot: &mut [ContactHotW<W>],
    friction: &[ContactFrictionW<W>],
    cold: &[ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let zero = W::zero();
    let one = W::splat(1.0);
    let inv_h = W::splat(ctx.inv_h);
    let nonneg_speed = ctx.contact_speed >= 0.0;
    let neg_contact_speed = W::splat(if ctx.contact_speed == 0.0 {
        0.0
    } else {
        -ctx.contact_speed
    });
    let contact_bias_rate = W::splat(ctx.contact_softness.mass_scale * ctx.contact_softness.bias_rate);
    let static_bias_rate = W::splat(ctx.static_softness.mass_scale * ctx.static_softness.bias_rate);
    let contact_mass_scale = W::splat(ctx.contact_softness.mass_scale);
    let static_mass_scale = W::splat(ctx.static_softness.mass_scale);
    let contact_impulse_scale = W::splat(ctx.contact_softness.impulse_scale);
    let static_impulse_scale = W::splat(ctx.static_softness.impulse_scale);
    for (idx, (h, f)) in hot.iter_mut().zip(friction.iter()).enumerate() {
        let (bias_rate, mass_scale, impulse_scale) = if (h.flags & FLAG_ALL_DYNAMIC) != 0 {
            (contact_bias_rate, contact_mass_scale, contact_impulse_scale)
        } else if (h.flags & FLAG_ALL_STATIC) != 0 {
            (static_bias_rate, static_mass_scale, static_impulse_scale)
        } else {
            (
                W::blend(contact_bias_rate, static_bias_rate, h.static_mask),
                W::blend(contact_mass_scale, static_mass_scale, h.static_mask),
                W::blend(contact_impulse_scale, static_impulse_scale, h.static_mask),
            )
        };
        let has_a = (h.flags & FLAG_HAS_BODY_A) != 0;
        let has_b = (h.flags & FLAG_HAS_BODY_B) != 0;
        let mut a = if has_a {
            W::gather_bodies(states, &h.index_a)
        } else {
            BodyStateW::identity()
        };
        let mut b = if has_b {
            W::gather_bodies(states, &h.index_b)
        } else {
            BodyStateW::identity()
        };
        let dp_ab = b.dp.sub(a.dp);
        let locked_mass = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            let c = &cold[idx];
            Some((c.inv_mass_vec_a, c.inv_mass_vec_b))
        } else {
            None
        };
        let point_count = usize::from(h.point_count);
        for j in 0..point_count {
            let hp = &mut h.points[j];
            let s = separation_with_dp(
                hp.anchor_a,
                hp.anchor_b,
                f.points[j].base_separation,
                h.normal,
                dp_ab,
                a.dq,
                b.dq,
            );
            hp.pose_separation = s;
            let separated = W::gt(s, zero);
            let raw_bias = W::mul(
                bias_rate,
                supported_overlap::<W>(s, hp.support_impulse, hp.normal_mass, ctx.h),
            );
            let clamped_bias = if nonneg_speed {
                W::add(W::max(raw_bias, neg_contact_speed), zero)
            } else {
                det_max_w::<W>(raw_bias, W::splat(-ctx.contact_speed))
            };
            let bias = W::blend(clamped_bias, W::mul(s, inv_h), separated);
            let ms = W::blend(mass_scale, one, separated);
            let is = W::blend(impulse_scale, zero, separated);
            let vr_a = a.vel.v.add(a.vel.w.cross(hp.anchor_a));
            let vr_b = b.vel.v.add(b.vel.w.cross(hp.anchor_b));
            let vn = vr_b.sub(vr_a).dot(h.normal);
            let impulse = W::sub(
                W::mul(W::neg(hp.normal_mass), W::add(W::mul(ms, vn), bias)),
                W::mul(is, excess_impulse::<W>(hp.normal_impulse, hp.support_impulse)),
            );
            let new_impulse = nonnegative::<W>(W::add(hp.normal_impulse, impulse));
            let applied = W::sub(new_impulse, hp.normal_impulse);
            hp.normal_impulse = new_impulse;
            let p = h.normal.scale(applied);
            if let Some(mass) = locked_mass {
                apply_locked(
                    &mut a.vel,
                    &mut b.vel,
                    mass,
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            } else {
                apply_unlocked(
                    &mut a.vel,
                    &mut b.vel,
                    (h.inv_mass_a, h.inv_mass_b),
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            }
        }
        if has_a {
            W::scatter_vel(states, &h.index_a, &a.vel);
        }
        if has_b {
            W::scatter_vel(states, &h.index_b, &b.vel);
        }
    }
}

/// Whether a row of `point_count` points between `body_a` and `body_b` takes the static-slop recovery
/// passes: two or more points against a static body made of finite convex shapes.
///
/// One Gauss-Seidel visit solves each point with the velocity the previous point just wrote, so a
/// manifold of several points on a finite face finishes short of the soft target. A one-point manifold
/// has no earlier point to disturb it. A half-space, triangle mesh or height field keeps the single
/// push visit: those manifolds are built by a different routine.
#[inline(always)]
pub(crate) fn is_recovery_row(point_count: usize, body_a: &Body, body_b: &Body) -> bool {
    point_count >= 2
        && (super::super::contact::static_side_is_finite_convex(body_a)
            || super::super::contact::static_side_is_finite_convex(body_b))
}

#[inline(always)]
fn blend_v<W: SimdWide>(a: Vec3W<W>, b: Vec3W<W>, mask: W::Float) -> Vec3W<W> {
    Vec3W {
        x: W::blend(a.x, b.x, mask),
        y: W::blend(a.y, b.y, mask),
        z: W::blend(a.z, b.z, mask),
    }
}

/// One static-slop recovery pass over a slice of wide contact constraints. Returns whether any
/// velocity was written. Recovery runs immediately after push and reads its stored separation.
///
/// A point of a recovery row gets one more soft push when it is past `LINEAR_SLOP`, its spring is not
/// already capped at `contact_speed`, and its separation plus `h` times its normal speed would still
/// be past the slop after this substep's position integrate. Every other point, and every lane that
/// is not a recovery row, keeps its impulse and its bodies' velocities bit for bit: each write is a
/// blend on the mask of points that moved.
#[inline(always)]
pub(crate) fn recover_slice<W: SimdWide>(
    hot: &mut [ContactHotW<W>],
    cold: &[ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) -> bool {
    let zero = W::zero();
    let slop = W::splat(-LINEAR_SLOP);
    let h_w = W::splat(ctx.h);
    let neg_contact_speed = W::splat(-ctx.contact_speed);
    let contact_bias_rate = W::splat(ctx.contact_softness.mass_scale * ctx.contact_softness.bias_rate);
    let static_bias_rate = W::splat(ctx.static_softness.mass_scale * ctx.static_softness.bias_rate);
    let contact_mass_scale = W::splat(ctx.contact_softness.mass_scale);
    let static_mass_scale = W::splat(ctx.static_softness.mass_scale);
    let contact_impulse_scale = W::splat(ctx.contact_softness.impulse_scale);
    let static_impulse_scale = W::splat(ctx.static_softness.impulse_scale);
    let mut changed = false;
    for (idx, h) in hot.iter_mut().enumerate() {
        if !h.any_recovery() {
            continue;
        }
        let point_count = usize::from(h.point_count);
        let mut any_deep = zero;
        for hp in h.points.iter().take(point_count) {
            any_deep = W::or(any_deep, W::lt(hp.pose_separation, slop));
        }
        if !W::any_true(any_deep) {
            continue;
        }
        let c = &cold[idx];
        let has_a = (h.flags & FLAG_HAS_BODY_A) != 0;
        let has_b = (h.flags & FLAG_HAS_BODY_B) != 0;
        let mut a = if has_a {
            W::gather_vel(states, &h.index_a)
        } else {
            BodyVelW::zero()
        };
        let mut b = if has_b {
            W::gather_vel(states, &h.index_b)
        } else {
            BodyVelW::zero()
        };
        let (bias_rate, mass_scale, impulse_scale) = if (h.flags & FLAG_ALL_STATIC) != 0 {
            (static_bias_rate, static_mass_scale, static_impulse_scale)
        } else {
            (
                W::blend(contact_bias_rate, static_bias_rate, h.static_mask),
                W::blend(contact_mass_scale, static_mass_scale, h.static_mask),
                W::blend(contact_impulse_scale, static_impulse_scale, h.static_mask),
            )
        };
        let locked_mass = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            Some((c.inv_mass_vec_a, c.inv_mass_vec_b))
        } else {
            None
        };
        let mut group_moved = zero;
        for hp in h.points.iter_mut().take(point_count) {
            let s = hp.pose_separation;
            let raw_bias = W::mul(
                bias_rate,
                supported_overlap::<W>(s, hp.support_impulse, hp.normal_mass, ctx.h),
            );
            let eligible = W::and(
                W::and(c.recovery_mask, W::lt(s, slop)),
                W::gt(raw_bias, neg_contact_speed),
            );
            if !W::any_true(eligible) {
                continue;
            }
            let vr_a = a.v.add(a.w.cross(hp.anchor_a));
            let vr_b = b.v.add(b.w.cross(hp.anchor_b));
            let vn = vr_b.sub(vr_a).dot(h.normal);
            let impulse = W::sub(
                W::mul(W::neg(hp.normal_mass), W::add(W::mul(mass_scale, vn), raw_bias)),
                W::mul(
                    impulse_scale,
                    excess_impulse::<W>(hp.normal_impulse, hp.support_impulse),
                ),
            );
            let new_impulse = nonnegative::<W>(W::add(hp.normal_impulse, impulse));
            let applied = W::sub(new_impulse, hp.normal_impulse);
            let moved = W::and(
                eligible,
                W::and(
                    W::lt(W::add(s, W::mul(h_w, vn)), slop),
                    W::gt(W::abs(applied), zero),
                ),
            );
            if !W::any_true(moved) {
                continue;
            }
            hp.normal_impulse = W::blend(hp.normal_impulse, new_impulse, moved);
            let mut next_a = a;
            let mut next_b = b;
            let p = h.normal.scale(applied);
            if let Some(mass) = locked_mass {
                apply_locked(
                    &mut next_a,
                    &mut next_b,
                    mass,
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            } else {
                apply_unlocked(
                    &mut next_a,
                    &mut next_b,
                    (h.inv_mass_a, h.inv_mass_b),
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            }
            a.v = blend_v(a.v, next_a.v, moved);
            a.w = blend_v(a.w, next_a.w, moved);
            b.v = blend_v(b.v, next_b.v, moved);
            b.w = blend_v(b.w, next_b.w, moved);
            group_moved = W::or(group_moved, moved);
        }
        if W::any_true(group_moved) {
            if has_a {
                W::scatter_vel(states, &h.index_a, &a);
            }
            if has_b {
                W::scatter_vel(states, &h.index_b, &b);
            }
            changed = true;
        }
    }
    changed
}

/// Relax stage: rigid normal constraints, twist friction, rolling resistance and central friction.
#[inline(always)]
pub(crate) fn relax_slice<W: SimdWide>(
    hot: &mut [ContactHotW<W>],
    friction: &mut [ContactFrictionW<W>],
    cold: &mut [ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let zero = W::zero();
    let inv_h = W::splat(ctx.inv_h);
    let eps = W::splat(FLT_EPSILON);
    for (idx, (h, f)) in hot.iter_mut().zip(friction.iter_mut()).enumerate() {
        let has_a = (h.flags & FLAG_HAS_BODY_A) != 0;
        let has_b = (h.flags & FLAG_HAS_BODY_B) != 0;
        let mut a = if has_a {
            W::gather_bodies(states, &h.index_a)
        } else {
            BodyStateW::identity()
        };
        let mut b = if has_b {
            W::gather_bodies(states, &h.index_b)
        } else {
            BodyStateW::identity()
        };
        let dp_ab = b.dp.sub(a.dp);
        let locked_mass = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            let c = &cold[idx];
            Some((c.inv_mass_vec_a, c.inv_mass_vec_b))
        } else {
            None
        };
        let mut total = zero;
        let mut twist_limit = zero;
        let point_count = usize::from(h.point_count);
        for j in 0..point_count {
            let hp = &mut h.points[j];
            let fp = &mut f.points[j];
            let s = separation_with_dp(
                hp.anchor_a,
                hp.anchor_b,
                fp.base_separation,
                h.normal,
                dp_ab,
                a.dq,
                b.dq,
            );
            hp.pose_separation = s;
            let bias = W::blend(zero, W::mul(s, inv_h), W::gt(s, zero));
            let vr_a = a.vel.v.add(a.vel.w.cross(hp.anchor_a));
            let vr_b = b.vel.v.add(b.vel.w.cross(hp.anchor_b));
            let vn = vr_b.sub(vr_a).dot(h.normal);
            let impulse = W::mul(W::neg(hp.normal_mass), W::add(vn, bias));
            let new_impulse = nonnegative::<W>(W::add(hp.normal_impulse, impulse));
            let applied = W::sub(new_impulse, hp.normal_impulse);
            hp.normal_impulse = new_impulse;
            fp.total_normal_impulse = W::add(fp.total_normal_impulse, new_impulse);
            total = W::add(total, new_impulse);
            twist_limit = W::add(twist_limit, W::mul(fp.lever_arm, new_impulse));
            let p = h.normal.scale(applied);
            if let Some(mass) = locked_mass {
                apply_locked(
                    &mut a.vel,
                    &mut b.vel,
                    mass,
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            } else {
                apply_unlocked(
                    &mut a.vel,
                    &mut b.vel,
                    (h.inv_mass_a, h.inv_mass_b),
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            }
        }
        let speed = h.normal.dot(b.vel.w.sub(a.vel.w));
        let impulse = W::mul(W::neg(f.twist_mass), speed);
        let max_impulse = W::mul(f.friction, twist_limit);
        let old = f.twist_impulse;
        f.twist_impulse = clamp_w::<W>(W::add(old, impulse), W::neg(max_impulse), max_impulse);
        let delta = h.normal.scale(W::sub(f.twist_impulse, old));
        a.vel.w = a.vel.w.sub(h.inv_i_a.mul_v(delta));
        b.vel.w = b.vel.w.add(h.inv_i_b.mul_v(delta));

        if (h.flags & FLAG_ANY_ROLLING) != 0 {
            let c = &mut cold[idx];
            let delta = c.rolling_mass.mul_v(b.vel.w.sub(a.vel.w));
            let delta = Vec3W {
                x: W::neg(delta.x),
                y: W::neg(delta.y),
                z: W::neg(delta.z),
            };
            let old = c.rolling_impulse;
            let acc = old.add(delta);
            let max_impulse = W::mul(c.rolling_resistance, total);
            let length_sq = acc.dot(acc);
            let clamp = W::gt(length_sq, W::add(W::mul(max_impulse, max_impulse), eps));
            let acc = if W::any_true(clamp) {
                blend_v(acc, acc.scale(W::div(max_impulse, W::sqrt(length_sq))), clamp)
            } else {
                acc
            };
            c.rolling_impulse = blend_v(old, acc, c.rolling_mask);
            let delta = c.rolling_impulse.sub(old);
            a.vel.w = blend_v(a.vel.w, a.vel.w.sub(h.inv_i_a.mul_v(delta)), c.rolling_mask);
            b.vel.w = blend_v(b.vel.w, b.vel.w.add(h.inv_i_b.mul_v(delta)), c.rolling_mask);
        }
        let vr_a = a.vel.v.add(a.vel.w.cross(f.center_a));
        let vr_b = b.vel.v.add(b.vel.w.cross(f.center_b));
        let dv = vr_b.sub(vr_a);
        let vt = Vec2W {
            x: W::sub(dv.dot(f.tangent1), f.tangent_velocity1),
            y: W::sub(dv.dot(f.tangent2), f.tangent_velocity2),
        };
        let delta = f.tangent_mass.mul_v(vt);
        let old = f.friction_impulse;
        let new_x = W::sub(old.x, delta.x);
        let new_y = W::sub(old.y, delta.y);
        let max_impulse = W::mul(f.friction, total);
        let length_sq = W::add(W::mul(new_x, new_x), W::mul(new_y, new_y));
        let clamp = W::gt(length_sq, W::mul(max_impulse, max_impulse));
        f.friction_impulse = if W::any_true(clamp) {
            let scale = W::div(max_impulse, W::sqrt(length_sq));
            Vec2W {
                x: W::blend(new_x, W::mul(scale, new_x), clamp),
                y: W::blend(new_y, W::mul(scale, new_y), clamp),
            }
        } else {
            Vec2W { x: new_x, y: new_y }
        };
        let p = f
            .tangent1
            .scale(W::sub(f.friction_impulse.x, old.x))
            .add(f.tangent2.scale(W::sub(f.friction_impulse.y, old.y)));
        if let Some(mass) = locked_mass {
            apply_locked(
                &mut a.vel,
                &mut b.vel,
                mass,
                (h.inv_i_a, h.inv_i_b),
                p,
                (f.center_a, f.center_b),
            );
        } else {
            apply_unlocked(
                &mut a.vel,
                &mut b.vel,
                (h.inv_mass_a, h.inv_mass_b),
                (h.inv_i_a, h.inv_i_b),
                p,
                (f.center_a, f.center_b),
            );
        }
        if has_a {
            W::scatter_vel(states, &h.index_a, &a.vel);
        }
        if has_b {
            W::scatter_vel(states, &h.index_b, &b.vel);
        }
    }
}

/// Restitution stage (Box3D's `b3ApplyRestitutionW`).
#[inline(always)]
pub(crate) fn restitution_slice<W: SimdWide>(
    hot: &mut [ContactHotW<W>],
    friction: &mut [ContactFrictionW<W>],
    cold: &mut [ContactColdW<W>],
    states: SyncSlice<'_, BodyState>,
    ctx: &StepContext,
) {
    let zero = W::zero();
    let inv_h = W::splat(ctx.inv_h);
    let neg_threshold = W::splat(-ctx.restitution_threshold);
    for (idx, h) in hot.iter_mut().enumerate() {
        if (h.flags & FLAG_NONZERO_RESTITUTION) == 0 {
            continue;
        }
        let f = &mut friction[idx];
        let c = &mut cold[idx];
        let has_a = (h.flags & FLAG_HAS_BODY_A) != 0;
        let has_b = (h.flags & FLAG_HAS_BODY_B) != 0;
        let mut a = if has_a {
            W::gather_bodies(states, &h.index_a)
        } else {
            BodyStateW::identity()
        };
        let mut b = if has_b {
            W::gather_bodies(states, &h.index_b)
        } else {
            BodyStateW::identity()
        };
        let dp_ab = b.dp.sub(a.dp);
        let locked_mass = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            Some((c.inv_mass_vec_a, c.inv_mass_vec_b))
        } else {
            None
        };
        let active = W::gt(W::abs(c.restitution), zero);
        let pos_rest = W::gt(c.restitution, zero);
        let point_count = usize::from(h.point_count);
        for j in 0..point_count {
            let hp = &mut h.points[j];
            let fp = &mut f.points[j];
            let compression = W::sub(fp.total_normal_impulse, c.restitution_impulse[j]);
            let armed = W::and(
                pos_rest,
                W::and(
                    W::lt(c.relative_velocity[j], neg_threshold),
                    W::gt(compression, zero),
                ),
            );
            let s = separation_with_dp(
                hp.anchor_a,
                hp.anchor_b,
                fp.base_separation,
                h.normal,
                dp_ab,
                a.dq,
                b.dq,
            );
            let bias = W::blend(
                W::blend(zero, W::mul(s, inv_h), W::gt(s, zero)),
                W::mul(c.restitution, c.relative_velocity[j]),
                armed,
            );
            let vr_a = a.vel.v.add(a.vel.w.cross(hp.anchor_a));
            let vr_b = b.vel.v.add(b.vel.w.cross(hp.anchor_b));
            let vn = vr_b.sub(vr_a).dot(h.normal);
            let impulse = W::mul(W::neg(hp.normal_mass), W::add(vn, bias));
            let new_impulse = nonnegative::<W>(W::add(hp.normal_impulse, impulse));
            let impulse = W::sub(new_impulse, hp.normal_impulse);
            let approach = det_min_w::<W>(
                nonnegative::<W>(W::mul(W::neg(hp.normal_mass), vn)),
                nonnegative::<W>(impulse),
            );
            let allowance = W::sub(
                W::mul(c.restitution, W::add(compression, approach)),
                c.restitution_impulse[j],
            );
            let impulse = W::blend(
                impulse,
                det_min_w::<W>(impulse, W::add(approach, nonnegative::<W>(allowance))),
                armed,
            );
            hp.normal_impulse = W::blend(hp.normal_impulse, W::add(hp.normal_impulse, impulse), active);
            c.restitution_impulse[j] = W::blend(
                c.restitution_impulse[j],
                W::add(c.restitution_impulse[j], W::sub(impulse, approach)),
                active,
            );
            fp.total_normal_impulse = W::blend(
                fp.total_normal_impulse,
                W::add(fp.total_normal_impulse, impulse),
                active,
            );
            let mut next_a = a.vel;
            let mut next_b = b.vel;
            let p = h.normal.scale(impulse);
            if let Some(mass) = locked_mass {
                apply_locked(
                    &mut next_a,
                    &mut next_b,
                    mass,
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            } else {
                apply_unlocked(
                    &mut next_a,
                    &mut next_b,
                    (h.inv_mass_a, h.inv_mass_b),
                    (h.inv_i_a, h.inv_i_b),
                    p,
                    (hp.anchor_a, hp.anchor_b),
                );
            }
            a.vel.v = blend_v(a.vel.v, next_a.v, active);
            a.vel.w = blend_v(a.vel.w, next_a.w, active);
            b.vel.v = blend_v(b.vel.v, next_b.v, active);
            b.vel.w = blend_v(b.vel.w, next_b.w, active);
        }
        if has_a {
            W::scatter_vel(states, &h.index_a, &a.vel);
        }
        if has_b {
            W::scatter_vel(states, &h.index_b, &b.vel);
        }
    }
}

/// Store accumulated impulses from one wide constraint group back to manifold `manifold_index` of
/// its contacts (Box3D's `b3StoreImpulsesW`).
#[inline(always)]
pub(crate) fn store_group<W: SimdWide>(
    slot: WideGroupRef<'_, W>,
    contact_ids: &[i32; MAX_SIMD_WIDTH],
    manifold_index: usize,
    contacts: SyncSlice<'_, Contact>,
) {
    let WideGroupRef {
        hot: h,
        friction: f,
        cold: c,
    } = slot;
    let lanes = W::LANES;
    let point_count = usize::from(h.point_count);
    let friction_3 = f
        .tangent1
        .scale(f.friction_impulse.x)
        .add(f.tangent2.scale(f.friction_impulse.y));
    let mut fx = W::Lanes::default();
    let mut fy = W::Lanes::default();
    let mut fz = W::Lanes::default();
    let mut tw = W::Lanes::default();
    let mut rx = W::Lanes::default();
    let mut ry = W::Lanes::default();
    let mut rz = W::Lanes::default();

    W::store(fx.as_mut(), friction_3.x);
    W::store(fy.as_mut(), friction_3.y);
    W::store(fz.as_mut(), friction_3.z);
    W::store(tw.as_mut(), f.twist_impulse);
    let any_rolling = (h.flags & FLAG_ANY_ROLLING) != 0;
    if any_rolling {
        W::store(rx.as_mut(), c.rolling_impulse.x);
        W::store(ry.as_mut(), c.rolling_impulse.y);
        W::store(rz.as_mut(), c.rolling_impulse.z);
    }

    let mut p_ni = [W::Lanes::default(); MAX_MANIFOLD_POINTS];
    let mut support = [W::Lanes::default(); MAX_MANIFOLD_POINTS];
    let mut p_tni = [W::Lanes::default(); MAX_MANIFOLD_POINTS];
    for j in 0..point_count {
        W::store(support[j].as_mut(), h.points[j].support_impulse);
        W::store(p_ni[j].as_mut(), h.points[j].normal_impulse);
        W::store(p_tni[j].as_mut(), f.points[j].total_normal_impulse);
    }

    let fx_s = fx.as_ref();
    let fy_s = fy.as_ref();
    let fz_s = fz.as_ref();
    let tw_s = tw.as_ref();
    let rx_s = rx.as_ref();
    let ry_s = ry.as_ref();
    let rz_s = rz.as_ref();
    for (lane, &cid) in contact_ids.iter().enumerate().take(lanes) {
        if cid == NULL {
            continue;
        }
        let impulses: [[f32; 3]; MAX_MANIFOLD_POINTS] = core::array::from_fn(|j| {
            [
                p_ni[j].as_ref()[lane],
                support[j].as_ref()[lane],
                p_tni[j].as_ref()[lane],
            ]
        });
        let rolling = if any_rolling {
            Vec3::new(rx_s[lane], ry_s[lane], rz_s[lane])
        } else {
            Vec3::ZERO
        };
        contacts.store_manifold_impulses(
            (cid, manifold_index),
            Vec3::new(fx_s[lane], fy_s[lane], fz_s[lane]),
            tw_s[lane],
            rolling,
            &impulses,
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
                if b.is_dynamic() {
                    b.inv_mass = rng.range(0.2, 3.0);
                    b.mass = 1.0 / b.inv_mass;
                    let rotation = Quaternion::new(
                        Vec3::new(rng.range(-0.7, 0.7), rng.range(-0.7, 0.7), rng.range(-0.7, 0.7)),
                        rng.range(0.1, 1.0),
                    )
                    .normalize();
                    b.inv_inertia_world = crate::linalg::Mat3::diagonal(
                        rng.range(0.2, 2.0),
                        rng.range(0.2, 2.0),
                        rng.range(0.2, 2.0),
                    )
                    .rotate_tensor(rotation.to_matrix());
                }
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
            c.sim.manifold_count = 1;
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
                    support_impulse: rng.range(0.0, 1.0),
                    total_normal_impulse: 0.0,
                    normal_velocity: -1.0,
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
            bullet_speed: crate::solver::BulletSpeed::WorldLimit,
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
        let mut classes = vec![Vec::new(); 90];
        for (id, contact) in contacts.iter().enumerate() {
            classes[crate::solver::wide::dispatch::row_class(contact, bodies)].push(id as i32);
        }
        let mut groups = WideGroups::<W>::new();
        let mut sources = Vec::new();
        let states_sync = SyncSlice::from_slice(&mut states);
        for class in classes {
            for chunk in class.chunks(lanes) {
                let mut ids = [NULL; MAX_SIMD_WIDTH];
                ids[..chunk.len()].copy_from_slice(chunk);
                let mut hot = ContactHotW::<W>::zero();
                let mut friction = ContactFrictionW::<W>::zero();
                let mut cold = ContactColdW::<W>::zero();
                prepare_group::<W>(
                    WideGroupMut {
                        hot: &mut hot,
                        friction: &mut friction,
                        cold: &mut cold,
                    },
                    &ids,
                    0,
                    bodies,
                    &contacts,
                    states_sync,
                    ctx,
                );
                groups.hot.push(hot);
                groups.friction.push(friction);
                groups.cold.push(cold);
                sources.push(ids);
            }
        }
        warm_start_slice::<W>(&groups.hot, &groups.friction, &groups.cold, states_sync);
        push_recompute_slice::<W>(&mut groups.hot, &groups.friction, &groups.cold, states_sync, ctx);
        recover_slice::<W>(&mut groups.hot, &groups.cold, states_sync, ctx);
        relax_slice::<W>(
            &mut groups.hot,
            &mut groups.friction,
            &mut groups.cold,
            states_sync,
            ctx,
        );
        restitution_slice::<W>(
            &mut groups.hot,
            &mut groups.friction,
            &mut groups.cold,
            states_sync,
            ctx,
        );

        let contacts_sync = SyncSlice::from_slice(&mut contacts);
        for (((h, f), c), ids) in groups
            .hot
            .iter()
            .zip(groups.friction.iter())
            .zip(groups.cold.iter())
            .zip(sources.iter())
        {
            store_group::<W>(
                WideGroupRef {
                    hot: h,
                    friction: f,
                    cold: c,
                },
                ids,
                0,
                contacts_sync,
            );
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
                    va[k].to_bits(),
                    vb[k].to_bits(),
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
            let raw_impulses = |contact: &Contact| {
                let m = &contact.sim.manifold;
                let mut words = m.friction_impulse.to_array().map(f32::to_bits).to_vec();
                words.push(m.twist_impulse.to_bits());
                words.extend(m.rolling_impulse.to_array().map(f32::to_bits));
                for point in m.points() {
                    words.extend([
                        point.normal_impulse.to_bits(),
                        point.support_impulse.to_bits(),
                        point.total_normal_impulse.to_bits(),
                        point.normal_velocity.to_bits(),
                    ]);
                }
                words
            };
            assert_eq!(
                raw_impulses(a),
                raw_impulses(b),
                "{label}: contact {i} raw impulses"
            );
        }
    }

    /// Raw bits of everything the six stages write for one row: both bodies' velocities and the
    /// manifold's stored impulses. Nothing is canonicalised, so the sign of a zero counts.
    fn raw_row_bits(
        bodies: &[Body],
        states: &[BodyState],
        contacts: &[Contact],
        row: usize,
        manifold_index: usize,
    ) -> Vec<u32> {
        let contact = &contacts[row];
        let mut out = Vec::new();
        for id in [contact.body_a(), contact.body_b()] {
            let body = &bodies[id as usize];
            if body.set_index == AWAKE_SET {
                let s = &states[body.local_index as usize];
                out.extend([s.v.x, s.v.y, s.v.z, s.w.x, s.w.y, s.w.z].map(f32::to_bits));
            }
        }
        let m = &contact.sim.manifolds()[manifold_index];
        out.extend(
            [
                m.twist_impulse,
                m.friction_impulse.x,
                m.friction_impulse.y,
                m.friction_impulse.z,
                m.rolling_impulse.x,
                m.rolling_impulse.y,
                m.rolling_impulse.z,
            ]
            .map(f32::to_bits),
        );
        for mp in m.points.iter().take(m.point_count) {
            out.push(mp.normal_impulse.to_bits());
            out.push(mp.support_impulse.to_bits());
            out.push(mp.total_normal_impulse.to_bits());
            out.push(mp.normal_velocity.to_bits());
        }
        out
    }

    fn assert_constraint_bits(
        c: &crate::solver::contact::ContactConstraint,
        h: &ContactHotW<ScalarW4>,
        f: &ContactFrictionW<ScalarW4>,
        cold: &ContactColdW<ScalarW4>,
        row: usize,
        stage: &str,
    ) {
        macro_rules! pair {
            ($scalar:expr, $wide:expr) => {
                assert_eq!(
                    ($scalar).to_bits(),
                    ($wide).to_bits(),
                    "row {row}, stage {stage}, {}",
                    stringify!($scalar)
                );
            };
        }
        macro_rules! vector {
            ($scalar:expr, $wide:expr) => {
                pair!($scalar.x, $wide.x[0]);
                pair!($scalar.y, $wide.y[0]);
                pair!($scalar.z, $wide.z[0]);
            };
        }
        macro_rules! matrix {
            ($scalar:expr, $wide:expr) => {
                pair!($scalar.cx.x, $wide.cxx[0]);
                pair!($scalar.cx.y, $wide.cxy[0]);
                pair!($scalar.cx.z, $wide.cxz[0]);
                pair!($scalar.cy.x, $wide.cyx[0]);
                pair!($scalar.cy.y, $wide.cyy[0]);
                pair!($scalar.cy.z, $wide.cyz[0]);
                pair!($scalar.cz.x, $wide.czx[0]);
                pair!($scalar.cz.y, $wide.czy[0]);
                pair!($scalar.cz.z, $wide.czz[0]);
            };
        }
        assert_eq!(c.point_count, usize::from(h.point_count));
        assert_eq!(c.index_a + 1, h.index_a[0]);
        assert_eq!(c.index_b + 1, h.index_b[0]);
        pair!(c.friction, f.friction[0]);
        pair!(c.restitution, cold.restitution[0]);
        pair!(c.rolling_resistance, cold.rolling_resistance[0]);
        pair!(c.twist_mass, f.twist_mass[0]);
        pair!(c.twist_impulse, f.twist_impulse[0]);
        pair!(c.tangent_velocity1, f.tangent_velocity1[0]);
        pair!(c.tangent_velocity2, f.tangent_velocity2[0]);
        let (inv_mass_a, inv_mass_b) = if (h.flags & FLAG_LINEAR_LOCKED) != 0 {
            (cold.inv_mass_vec_a, cold.inv_mass_vec_b)
        } else {
            (
                Vec3W {
                    x: h.inv_mass_a,
                    y: h.inv_mass_a,
                    z: h.inv_mass_a,
                },
                Vec3W {
                    x: h.inv_mass_b,
                    y: h.inv_mass_b,
                    z: h.inv_mass_b,
                },
            )
        };
        vector!(c.inv_mass_vec_a, inv_mass_a);
        vector!(c.inv_mass_vec_b, inv_mass_b);
        vector!(c.normal, h.normal);
        vector!(c.tangent1, f.tangent1);
        vector!(c.tangent2, f.tangent2);
        vector!(c.center_a, f.center_a);
        vector!(c.center_b, f.center_b);
        vector!(c.rolling_impulse, cold.rolling_impulse);
        matrix!(c.inv_i_a, h.inv_i_a);
        matrix!(c.inv_i_b, h.inv_i_b);
        matrix!(c.rolling_mass, cold.rolling_mass);
        pair!(c.friction_impulse.x, f.friction_impulse.x[0]);
        pair!(c.friction_impulse.y, f.friction_impulse.y[0]);
        pair!(c.tangent_mass.cx.x, f.tangent_mass.cxx[0]);
        pair!(c.tangent_mass.cx.y, f.tangent_mass.cxy[0]);
        pair!(c.tangent_mass.cy.x, f.tangent_mass.cxy[0]);
        pair!(c.tangent_mass.cy.y, f.tangent_mass.cyy[0]);
        for j in 0..c.point_count {
            let cp = &c.points[j];
            let hp = &h.points[j];
            let fp = &f.points[j];
            vector!(cp.anchor_a, hp.anchor_a);
            vector!(cp.anchor_b, hp.anchor_b);
            pair!(cp.base_separation, fp.base_separation[0]);
            pair!(cp.relative_velocity, cold.relative_velocity[j][0]);
            pair!(cp.normal_impulse, hp.normal_impulse[0]);
            pair!(cp.support_impulse, hp.support_impulse[0]);
            pair!(cp.total_normal_impulse, fp.total_normal_impulse[0]);
            pair!(cp.restitution_impulse, cold.restitution_impulse[j][0]);
            pair!(cp.normal_mass, hp.normal_mass[0]);
            pair!(cp.lever_arm, fp.lever_arm[0]);
        }
    }

    /// Compare the scalar oracle with lane zero after every stage, including raw signed zeros.
    #[test]
    fn scalar_row_matches_wide_lane_bit_for_bit() {
        use crate::solver::contact as scalar;
        let (mut bodies, contacts, states, mut ctx) = make_random_batch(10_000);
        for (i, body) in bodies.iter_mut().enumerate() {
            if body.is_dynamic() {
                body.had_time_of_impact = i.is_multiple_of(7);
                if i.is_multiple_of(3) {
                    body.motion_locks = crate::MotionLocks {
                        linear_z: true,
                        angular_x: true,
                        angular_y: true,
                        ..crate::MotionLocks::NONE
                    };
                    body.inv_inertia_world = body.motion_locks.mask_inv_inertia(body.inv_inertia_world);
                }
            }
        }
        let mut scalar_states = states.clone();
        let mut lane_states = states;
        let mut scalar_contacts = contacts.clone();
        let mut lane_contacts = contacts;
        for row in 0..scalar_contacts.len() {
            ctx.enable_warm_starting = !row.is_multiple_of(5);
            let mut c = scalar::prepare_from(&bodies, &scalar_contacts, &scalar_states, row as i32, 0, &ctx);
            let mut hot = ContactHotW::<ScalarW4>::zero();
            let mut friction = ContactFrictionW::<ScalarW4>::zero();
            let mut cold = ContactColdW::<ScalarW4>::zero();
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            ids[0] = row as i32;
            prepare_group(
                WideGroupMut {
                    hot: &mut hot,
                    friction: &mut friction,
                    cold: &mut cold,
                },
                &ids,
                0,
                &bodies,
                &lane_contacts,
                SyncSlice::from_slice(&mut lane_states),
                &ctx,
            );
            macro_rules! check {
                ($stage:literal) => {{
                    assert_constraint_bits(&c, &hot, &friction, &cold, row, $stage);
                    scalar::store(&c, &mut scalar_contacts, f32::NEG_INFINITY);
                    store_group(
                        WideGroupRef {
                            hot: &hot,
                            friction: &friction,
                            cold: &cold,
                        },
                        &ids,
                        0,
                        SyncSlice::from_slice(&mut lane_contacts),
                    );
                    assert_eq!(
                        raw_row_bits(&bodies, &scalar_states, &scalar_contacts, row, 0),
                        raw_row_bits(&bodies, &lane_states, &lane_contacts, row, 0),
                        "row {row}, stage {}",
                        $stage
                    );
                }};
            }
            check!("prepare");
            scalar::warm_start(&c, &mut scalar_states);
            warm_start_slice(
                core::slice::from_ref(&hot),
                core::slice::from_ref(&friction),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut lane_states),
            );
            check!("warm_start");
            scalar::push(&mut c, &mut scalar_states, &ctx);
            push_recompute_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_ref(&friction),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut lane_states),
                &ctx,
            );
            check!("push");
            scalar::recover_static_slop(&mut c, &mut scalar_states, &ctx);
            recover_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut lane_states),
                &ctx,
            );
            check!("recover");
            scalar::relax(&mut c, &mut scalar_states, &ctx);
            relax_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_mut(&mut friction),
                core::slice::from_mut(&mut cold),
                SyncSlice::from_slice(&mut lane_states),
                &ctx,
            );
            check!("relax");
            scalar::restitution(&mut c, &mut scalar_states, &ctx);
            restitution_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_mut(&mut friction),
                core::slice::from_mut(&mut cold),
                SyncSlice::from_slice(&mut lane_states),
                &ctx,
            );
            check!("restitution/store");
        }
    }

    #[test]
    fn push_reuses_relax_separation_until_the_pose_changes() {
        let (bodies, contacts, states, ctx) = make_random_batch(64);
        for row in 0..contacts.len() {
            let mut states = states.clone();
            let mut hot = ContactHotW::<ScalarW4>::zero();
            let mut friction = ContactFrictionW::<ScalarW4>::zero();
            let mut cold = ContactColdW::<ScalarW4>::zero();
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            ids[0] = row as i32;
            prepare_group(
                WideGroupMut {
                    hot: &mut hot,
                    friction: &mut friction,
                    cold: &mut cold,
                },
                &ids,
                0,
                &bodies,
                &contacts,
                SyncSlice::from_slice(&mut states),
                &ctx,
            );
            relax_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_mut(&mut friction),
                core::slice::from_mut(&mut cold),
                SyncSlice::from_slice(&mut states),
                &ctx,
            );
            let mut recomputed = hot;
            let mut reference_states = states.clone();
            push_reused_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut states),
                &ctx,
            );
            push_recompute_slice(
                core::slice::from_mut(&mut recomputed),
                core::slice::from_ref(&friction),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut reference_states),
                &ctx,
            );
            for (a, b) in hot
                .points
                .iter()
                .zip(recomputed.points.iter())
                .take(usize::from(hot.point_count))
            {
                assert_eq!(
                    a.normal_impulse.map(f32::to_bits),
                    b.normal_impulse.map(f32::to_bits)
                );
            }
            assert_eq!(
                raw_row_bits(&bodies, &states, &contacts, row, 0),
                raw_row_bits(&bodies, &reference_states, &contacts, row, 0)
            );
        }
    }

    #[test]
    fn push_reuses_initial_identity_pose_separation() {
        let (bodies, mut contacts, mut states, ctx) = make_random_batch(64);
        for s in &mut states {
            s.dp = Vec3::ZERO;
            s.dq = Quaternion::IDENTITY;
        }
        // Inject signed zeros in anchors to verify zero-sign agreement with identity rotation.
        contacts[0].sim.manifold.points[0].anchor_a = Vec3::new(-0.0, 0.0, -0.5);
        contacts[0].sim.manifold.points[0].anchor_b = Vec3::new(0.0, -0.0, -0.5);
        for row in 0..contacts.len() {
            let mut reused_states = states.clone();
            let mut reference_states = states.clone();
            let mut hot = ContactHotW::<ScalarW4>::zero();
            let mut friction = ContactFrictionW::<ScalarW4>::zero();
            let mut cold = ContactColdW::<ScalarW4>::zero();
            let mut ids = [NULL; MAX_SIMD_WIDTH];
            ids[0] = row as i32;
            prepare_group(
                WideGroupMut {
                    hot: &mut hot,
                    friction: &mut friction,
                    cold: &mut cold,
                },
                &ids,
                0,
                &bodies,
                &contacts,
                SyncSlice::from_slice(&mut reused_states),
                &ctx,
            );
            let mut recomputed = hot;
            push_reused_slice(
                core::slice::from_mut(&mut hot),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut reused_states),
                &ctx,
            );
            push_recompute_slice(
                core::slice::from_mut(&mut recomputed),
                core::slice::from_ref(&friction),
                core::slice::from_ref(&cold),
                SyncSlice::from_slice(&mut reference_states),
                &ctx,
            );
            for (a, b) in hot
                .points
                .iter()
                .zip(recomputed.points.iter())
                .take(usize::from(hot.point_count))
            {
                assert_eq!(
                    a.normal_impulse.map(f32::to_bits),
                    b.normal_impulse.map(f32::to_bits),
                    "row {row} normal_impulse"
                );
            }
            assert_eq!(
                raw_row_bits(&bodies, &reused_states, &contacts, row, 0),
                raw_row_bits(&bodies, &reference_states, &contacts, row, 0),
                "row {row} raw bits"
            );
        }
    }

    #[test]
    fn nonnegative_projection_matches_canonical_maximum_bits() {
        for values in [
            [-0.0, 0.0, f32::NEG_INFINITY, f32::INFINITY],
            [f32::from_bits(1), f32::from_bits(0x8000_0001), -2.0, 2.0],
            [0x7f80_0001, 0xff80_0001, 0x7fc1_2345, 0xffc1_2345].map(f32::from_bits),
        ] {
            assert_eq!(
                nonnegative::<ScalarW4>(values).map(f32::to_bits),
                values.map(|v| crate::float::det_max(v, 0.0).to_bits())
            );
        }
    }

    #[test]
    fn nonpositive_bias_floor_matches_canonical_maximum_bits() {
        for speed in [0.0f32, 3.0, f32::MIN_POSITIVE, f32::INFINITY] {
            let floor = if speed == 0.0 { 0.0 } else { -speed };
            for values in [
                [-0.0, 0.0, f32::NEG_INFINITY, f32::INFINITY],
                [-3.0, -3.0001, -2.9999, f32::from_bits(0x8000_0001)],
                [0x7f80_0001, 0xff80_0001, 0x7fc1_2345, 0xffc1_2345].map(f32::from_bits),
            ] {
                let got = ScalarW4::add(ScalarW4::max(values, ScalarW4::splat(floor)), ScalarW4::zero());
                assert_eq!(
                    got.map(f32::to_bits),
                    values.map(|v| crate::float::det_max(v, -speed).to_bits()),
                    "speed={speed} values={values:?}"
                );
            }
        }
    }

    #[test]
    fn supported_overlap_and_excess_impulse_match_canonical_bits() {
        let samples = [
            -0.0f32,
            0.0,
            -0.05,
            -0.0001,
            0.0001,
            0.25,
            f32::MIN_POSITIVE,
            f32::from_bits(0x8000_0001),
            f32::NEG_INFINITY,
            f32::INFINITY,
            f32::from_bits(0x7fc1_2345),
        ];
        for &imp in &samples {
            for &sup in &samples {
                let got = excess_impulse::<ScalarW4>([imp; 4], [sup; 4])[0];
                let expected = crate::float::det_max(0.0, imp - sup);
                assert_eq!(got.to_bits(), expected.to_bits(), "excess({imp:?}, {sup:?})");
            }
        }
        for h in [0.0f32, 1.0 / 240.0, 1.0 / 60.0] {
            for &s in &samples {
                for &sup in &[-0.0f32, 0.0, 1e-6, 1.0, 100.0, f32::INFINITY, f32::NAN] {
                    for &mass in &[-1.0f32, -0.0, 0.0, 0.25, 2.0, f32::INFINITY, f32::NAN] {
                        let got = supported_overlap::<ScalarW4>([s; 4], [sup; 4], [mass; 4], h)[0];
                        let denom = if mass > 0.0 { mass } else { 1.0 };
                        let slack =
                            crate::float::det_min(crate::constants::TOI_RIGID_SEPARATION, h * (sup / denom));
                        let expected = if sup > 0.0 {
                            crate::float::det_min(0.0, s + slack)
                        } else {
                            s
                        };
                        assert_eq!(
                            got.to_bits(),
                            expected.to_bits(),
                            "supported_overlap(s={s:?}, sup={sup:?}, mass={mass:?}, h={h:?})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn zero_rolling_resistance_discards_stale_impulse() {
        use crate::solver::contact as scalar;
        let (bodies, mut contacts, states, ctx) = make_random_batch(1);
        contacts[0].sim.rolling_resistance = 0.0;
        contacts[0].sim.manifold.rolling_impulse = Vec3::new(0.25, -0.5, 0.75);
        let mut clean = contacts.clone();
        clean[0].sim.manifold.rolling_impulse = Vec3::ZERO;
        let mut with_stale = states.clone();
        let row = scalar::prepare_from(&bodies, &contacts, &with_stale, 0, 0, &ctx);
        scalar::warm_start(&row, &mut with_stale);
        scalar::store(&row, &mut contacts, f32::NEG_INFINITY);
        assert_eq!(contacts[0].sim.manifold.rolling_impulse, Vec3::ZERO);
        let mut without_stale = states;
        let row = scalar::prepare_from(&bodies, &clean, &without_stale, 0, 0, &ctx);
        scalar::warm_start(&row, &mut without_stale);
        assert_eq!(
            raw_row_bits(&bodies, &with_stale, &contacts, 0, 0),
            raw_row_bits(&bodies, &without_stale, &contacts, 0, 0)
        );
    }

    #[test]
    fn ten_thousand_random_contact_rows_match_across_all_wide_backends() {
        let (bodies, contacts, states, ctx) = make_random_batch(10_000);
        let (ref_s4, ref_c4) = run_wide_pipeline::<ScalarW4>(&bodies, &contacts, &states, &ctx);
        let mut isolated_states = states.clone();
        let mut isolated_contacts = contacts.clone();
        for row in 0..isolated_contacts.len() {
            use crate::solver::contact as scalar;
            let mut c =
                scalar::prepare_from(&bodies, &isolated_contacts, &isolated_states, row as i32, 0, &ctx);
            scalar::warm_start(&c, &mut isolated_states);
            scalar::push(&mut c, &mut isolated_states, &ctx);
            scalar::recover_static_slop(&mut c, &mut isolated_states, &ctx);
            scalar::relax(&mut c, &mut isolated_states, &ctx);
            scalar::restitution(&mut c, &mut isolated_states, &ctx);
            scalar::store(&c, &mut isolated_contacts, f32::NEG_INFINITY);
        }
        assert_results_bit_equal(
            "groups vs isolated rows",
            &isolated_states,
            &isolated_contacts,
            &ref_s4,
            &ref_c4,
        );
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
