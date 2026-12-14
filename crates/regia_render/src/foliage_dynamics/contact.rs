// SPDX-License-Identifier: MPL-2.0
//! Character and body contact with plants (spec 141 § 6.1-6.3, § 6.8; ADR-11019): pushers, the
//! CPU contact tests, the plant response and the contact budgets.
//!
//! - **Pushers** ([`FoliagePusher`]) are world-space proxy capsules with a velocity, a mass, a
//!   drive ([`PusherDrive`]) and a rank ([`PusherRank`]). Any system may append them to the
//!   frame's [`FoliagePushers`]: the game framework extracts one from every character and every
//!   dynamic or kinematic body with a collider (no component needed), `foliage.push` adds
//!   synthetic ones ([`FoliageSyntheticPushers`]), and a game may add its own. The optional
//!   [`FoliageContact`] component turns an entity's pusher off, replaces its proxy, or scales it.
//! - **The world displacement field** (spec 141 § 5.7) is not a pusher: ground waves reach plants
//!   as ground motion. Contacts are tested against the plant's *displaced* pose (its root frame
//!   rides the field), so a character standing on heaving ground and a bush rooted in the same
//!   wave see the same relative geometry, and both use world positions from the same tick.
//! - **Response** (§ 6.3): a T2 plant holds a per-joint correction `δθ` and its rate while in
//!   contact. Each tick the correction moves freely through the joint springs at the first mode
//!   (so it relaxes toward zero, with inertia), then a compliant position solve in joint space
//!   ([`t2_tick`]: 8 Gauss-Seidel iterations, contact points every 5 cm, at most 32 corrected
//!   joints, each joint weighted by its compliance `1/k`, the modal pose as the
//!   target, a hard `α_max` clamp counted as `pass_through`) restores non-penetration, and what it
//!   moved becomes rate (a position-based velocity update). On release
//!   the correction and its rate are projected into the modes (`q += φᵀ M δθ`, with
//!   `φᵀ M = φᵀ K / ω²` because the kept modes are mass-normalized and `K` is the block-diagonal
//!   joint stiffness); the out-of-basis remainder rings down at the first mode. Driven pushers part
//!   plants geometrically whatever their mass; passive pushers pay the plant's elastic energy
//!   increase out of their kinetic energy, and the solve is scaled back when they cannot pay.
//! - **Over the T2 budget**, a T1 plant takes the modal contact force `F = k_c δ n + c_c (v_rel·n)
//!   n` through the bone's displacement shapes ([`modal_contact_force`]), capped by the momentum
//!   rule `|F| ≤ m_p |v_p| / 0.25 s`; a T0 plant takes an impulse event ([`contact_impulse`]).
//!
//! Original code (spec 141 § 17: extended position-based dynamics in joint space after Macklin,
//! Müller and Chentanez 2016; modal projection after Craig and Kurdila; ADR-11019).

use regia_core::math::Vec3;
use regia_ecs::prelude::*;

use super::runtime::{
    BoneXform, ModalBank, PointForce, RootFrame, SpeciesTable, add3, cross3, dot3, quat_mul, quat_rotate,
    scale3, sub3,
};
use super::{NO_PARENT, PlantCylinder, PlantDynamics};

/// Contact points are sampled along each bone at this spacing, metres (spec 141 § 6.3).
pub const CONTACT_POINT_SPACING_M: f32 = 0.05;

/// Gauss-Seidel iterations of the T2 position solve (spec 141 § 6.3).
pub const T2_ITERATIONS: usize = 8;

/// Joints a T2 solve corrects at most (spec 141 § 6.3).
pub const T2_MAX_JOINTS: usize = 32;

/// The momentum rule's effective time, seconds: `|F| ≤ m_p |v_p| / 0.25 s` (spec 141 § 6.3).
pub const MOMENTUM_DT_EFF_S: f32 = 0.25;

/// Proxy capsules per pusher at most (limb capsules, spec 141 § 6.1).
pub const MAX_PUSHER_CAPSULES: usize = 8;

/// A body slower than this is a pusher only near vegetation, m/s (spec 141 § 6.1).
pub const PUSHER_MIN_SPEED_M_PER_S: f32 = 0.05;

/// A slow body within this distance of a plant still pushes (spec 141 § 6.1), metres.
pub const PUSHER_REST_RANGE_M: f32 = 1.0;

/// Characters within this distance of the camera use their limb capsules (spec 141 § 6.1; the
/// tier table has no limb distance column yet, see ADR-11019), metres.
pub const LIMB_CAPSULE_DISTANCE_M: f32 = 30.0;

/// The camera grid cell pushers are binned into, metres (spec 141 § 6.2).
pub const PUSHER_GRID_CELL_M: f32 = 2.0;

/// A held correction below this (radians, every joint) is cleared and the plant leaves T2.
pub const CORRECTION_EPSILON_RAD: f32 = 1e-4;

/// Synthetic pushers (`foliage.push`) alive at once, at most.
pub const MAX_SYNTHETIC_PUSHERS: usize = 64;

/// One proxy capsule: the segment `a`–`b` swept by `radius` (a sphere when `a == b`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Reflect)]
pub struct PusherCapsule {
    /// First end, metres.
    pub a: Vec3,
    /// Second end, metres.
    pub b: Vec3,
    /// Radius, metres.
    pub radius: f32,
}

impl PusherCapsule {
    /// A capsule from `a` to `b` with radius `radius`.
    pub fn new(a: Vec3, b: Vec3, radius: f32) -> Self {
        Self { a, b, radius }
    }

    /// A sphere at `center`.
    pub fn sphere(center: Vec3, radius: f32) -> Self {
        Self::new(center, center, radius)
    }

    /// This capsule moved by `d`.
    pub fn moved(&self, d: Vec3) -> Self {
        Self::new(self.a + d, self.b + d, self.radius)
    }
}

/// Overrides an entity's automatic pusher (spec 141 § 6.1). Without the component every
/// character and every dynamic or kinematic body with a collider pushes vegetation.
#[derive(Component, Reflect, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
pub enum FoliageContact {
    /// The entity never pushes vegetation.
    Off,
    /// The entity pushes with these capsules (entity-local space) instead of its collider's proxy.
    ProxyOnly(Vec<PusherCapsule>),
    /// The automatic proxy with its contact force scaled (1 is the default behavior).
    Strength(f32),
}

impl Default for FoliageContact {
    fn default() -> Self {
        Self::Strength(1.0)
    }
}

/// How a pusher pays for parting a plant (spec 141 § 6.3 item 2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Reflect)]
pub enum PusherDrive {
    /// Keeps its path (characters, kinematic and powered bodies): parts plants as far as the
    /// geometry needs, whatever its mass.
    #[default]
    Driven,
    /// A free body (a thrown crate, a ball): pays the plant's elastic work out of its kinetic
    /// energy.
    Passive,
}

/// Pusher ranking class (spec 141 § 6.8): players first, then other characters, then bodies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Reflect)]
pub enum PusherRank {
    /// A player's character.
    Player,
    /// Another character (AI, a remote pawn).
    Character,
    /// A body.
    #[default]
    Body,
}

/// One pusher this tick (world space).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FoliagePusher {
    /// A stable key (the entity bits, or a synthetic pusher's id).
    pub key: u64,
    /// Ranking class.
    pub rank: PusherRank,
    /// Driven or passive.
    pub drive: PusherDrive,
    /// Proxy capsules at the current tick (at most [`MAX_PUSHER_CAPSULES`] are used).
    pub capsules: Vec<PusherCapsule>,
    /// Linear velocity, m/s.
    pub velocity: Vec3,
    /// Angular velocity, rad/s (about `center`).
    pub angular_velocity: Vec3,
    /// The body's centre (angular velocity pivot), metres.
    pub center: Vec3,
    /// Mass, kg.
    pub mass_kg: f32,
    /// Contact strength scale ([`FoliageContact::Strength`]), 1 by default.
    pub strength: f32,
    /// Gameplay-relevant (players, AI agents, vehicles): the CPU mirror tests it (§ 6.2).
    pub gameplay: bool,
}

impl FoliagePusher {
    /// The pusher's kinetic energy, J.
    pub fn kinetic_energy_j(&self) -> f32 {
        0.5 * self.mass_kg.max(0.0) * self.velocity.length_squared()
    }

    /// The velocity of the body at world point `p`.
    pub fn point_velocity(&self, p: Vec3) -> Vec3 {
        self.velocity + self.angular_velocity.cross(p - self.center)
    }

    /// The bounding sphere of the capsules swept over the last tick of `dt` seconds.
    pub fn swept_bounds(&self, dt: f32) -> (Vec3, f32) {
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = Vec3::splat(f32::NEG_INFINITY);
        let back = self.velocity * dt;
        for c in self.capsules.iter().take(MAX_PUSHER_CAPSULES) {
            for p in [c.a, c.b, c.a - back, c.b - back] {
                lo = lo.min(p - Vec3::splat(c.radius));
                hi = hi.max(p + Vec3::splat(c.radius));
            }
        }
        if !lo.is_finite() || !hi.is_finite() {
            return (Vec3::ZERO, 0.0);
        }
        ((lo + hi) * 0.5, (hi - lo).length() * 0.5)
    }
}

/// The kept pushers' swept bounds binned for the per-plant reach test (spec 141 § 6.2): a plant
/// at `point` with reach `reach` is near pusher `i` when `|cᵢ − point|² ≤ (rᵢ + reach)²`.
/// [`PusherCull::near`] gives exactly the pushers that test passes, in index order (for finite
/// inputs the same set and order as testing every pusher; a non-finite plant position or reach
/// matches none), but tests only the pushers binned in the grid cells
/// around the plant, after rejecting plants outside the box of every pusher's reach: a field of
/// 32,768 plants with 64 pushers is otherwise 2 million tests a tick.
#[derive(Clone, Debug, Default)]
pub struct PusherCull {
    bounds: Vec<(Vec3, f32)>,
    lo: Vec3,
    hi: Vec3,
    r_max: f32,
    cell_m: f32,
    dims: [usize; 2],
    starts: Vec<u32>,
    items: Vec<u32>,
}

impl PusherCull {
    /// The grid's cell edge in x and z, meters, while the pushers' box needs at most
    /// [`Self::MAX_CELLS`] cells; larger boxes get larger cells.
    pub const CELL_M: f32 = 4.0;
    /// The most cells the grid allocates.
    pub const MAX_CELLS: usize = 4096;

    /// Bins `bounds` (each pusher's swept bounding sphere: centre, radius).
    pub fn new(bounds: &[(Vec3, f32)]) -> Self {
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = Vec3::splat(f32::NEG_INFINITY);
        let mut r_max = 0.0f32;
        for &(c, r) in bounds {
            lo = lo.min(c);
            hi = hi.max(c);
            r_max = r_max.max(r);
        }
        if bounds.is_empty() || !lo.is_finite() || !hi.is_finite() || !r_max.is_finite() {
            return Self {
                bounds: bounds.to_vec(),
                ..Self::default()
            };
        }
        let (wx, wz) = (hi.x - lo.x, hi.z - lo.z);
        let mut cell_m = Self::CELL_M;
        let dims = loop {
            let nx = (wx / cell_m) as usize + 1;
            let nz = (wz / cell_m) as usize + 1;
            if nx.saturating_mul(nz) <= Self::MAX_CELLS {
                break [nx, nz];
            }
            cell_m *= 2.0;
        };
        let cell_of = |c: Vec3| -> usize {
            let ix = (((c.x - lo.x) / cell_m) as usize).min(dims[0] - 1);
            let iz = (((c.z - lo.z) / cell_m) as usize).min(dims[1] - 1);
            iz * dims[0] + ix
        };
        let mut starts = vec![0u32; dims[0] * dims[1] + 1];
        for &(c, _) in bounds {
            starts[cell_of(c) + 1] += 1;
        }
        let mut acc = 0u32;
        for start in &mut starts {
            acc += *start;
            *start = acc;
        }
        let mut fill = starts.clone();
        let mut items = vec![0u32; bounds.len()];
        for (i, &(c, _)) in bounds.iter().enumerate() {
            let k = cell_of(c);
            items[fill[k] as usize] = i as u32;
            fill[k] += 1;
        }
        Self {
            bounds: bounds.to_vec(),
            lo,
            hi,
            r_max,
            cell_m,
            dims,
            starts,
            items,
        }
    }

    /// The number of binned pushers.
    pub fn len(&self) -> usize {
        self.bounds.len()
    }

    /// Whether no pusher is binned.
    pub fn is_empty(&self) -> bool {
        self.bounds.is_empty()
    }

    /// Fills `out` with the indices of the pushers whose bounds pass the reach test against a
    /// plant at `point` with reach `reach`, in increasing order.
    pub fn near(&self, point: Vec3, reach: f32, out: &mut Vec<u32>) {
        out.clear();
        if self.starts.is_empty() {
            return;
        }
        // A margin above the exact bound, so float rounding never drops a pusher the exact test
        // keeps (the exact test below decides).
        let m = (self.r_max + reach) * (1.0 + 1e-4) + 1e-3;
        if point.cmplt(self.lo - Vec3::splat(m)).any() || point.cmpgt(self.hi + Vec3::splat(m)).any() {
            return;
        }
        let range = |v: f32, lo: f32, n: usize| -> (usize, usize) {
            let a = ((v - m - lo) / self.cell_m).floor().max(0.0) as usize;
            let b = ((v + m - lo) / self.cell_m).floor().max(0.0) as usize;
            (a.min(n - 1), b.min(n - 1))
        };
        let (x0, x1) = range(point.x, self.lo.x, self.dims[0]);
        let (z0, z1) = range(point.z, self.lo.z, self.dims[1]);
        for iz in z0..=z1 {
            let row = iz * self.dims[0];
            let (a, b) = (self.starts[row + x0] as usize, self.starts[row + x1 + 1] as usize);
            for &i in &self.items[a..b] {
                let (c, r) = self.bounds[i as usize];
                let limit = r + reach;
                if c.distance_squared(point) <= limit * limit {
                    out.push(i);
                }
            }
        }
        out.sort_unstable();
    }
}

/// The frame's pushers. Sources append before `update_foliage_dynamics` runs; the run time
/// clears the list after it has used it.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct FoliagePushers {
    /// Pushers offered this frame.
    pub pushers: Vec<FoliagePusher>,
}

/// One synthetic pusher (`foliage.push`, spec 141 § 12): a sphere or capsule moving at a fixed
/// velocity for a number of ticks.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntheticPusher {
    /// The pusher (its key is the id).
    pub pusher: FoliagePusher,
    /// Ticks left.
    pub ticks_left: u32,
}

/// Synthetic pushers alive (`foliage.push`); the run time moves and retires them.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct FoliageSyntheticPushers {
    /// Alive pushers.
    pub active: Vec<SyntheticPusher>,
    /// The next id.
    pub next_id: u64,
}

impl FoliageSyntheticPushers {
    /// The first synthetic id (high bit set so ids never collide with entity bits).
    pub const ID_BASE: u64 = 1 << 63;

    /// Adds a pusher alive for `ticks` ticks; `None` when [`MAX_SYNTHETIC_PUSHERS`] are alive.
    pub fn add(&mut self, mut pusher: FoliagePusher, ticks: u32) -> Option<u64> {
        if self.active.len() >= MAX_SYNTHETIC_PUSHERS {
            return None;
        }
        let id = Self::ID_BASE | self.next_id;
        self.next_id += 1;
        pusher.key = id;
        self.active.push(SyntheticPusher {
            pusher,
            ticks_left: ticks.max(1),
        });
        Some(id)
    }

    /// Advances every synthetic pusher by `ticks` ticks of `dt` seconds and drops the expired.
    pub fn advance(&mut self, ticks: u32, dt: f32) {
        for s in &mut self.active {
            let run = ticks.min(s.ticks_left);
            let d = s.pusher.velocity * (dt * run as f32);
            for c in &mut s.pusher.capsules {
                *c = c.moved(d);
            }
            s.pusher.center += d;
            s.ticks_left -= run;
        }
        self.active.retain(|s| s.ticks_left > 0);
    }
}

/// The frame's ranked pushers (spec 141 § 6.8): the kept ones, in rank order, and how many were
/// dropped over the tier's budget.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RankedPushers {
    /// Indices into the offered list, players first, then characters, then bodies, nearest the
    /// camera first, ties by key.
    pub kept: Vec<usize>,
    /// Pushers over the budget.
    pub dropped: u32,
}

/// Ranks `pushers` (spec 141 § 6.8) and keeps at most `budget`.
pub fn rank_pushers(pushers: &[FoliagePusher], eye: Vec3, budget: u32) -> RankedPushers {
    let mut order: Vec<usize> = (0..pushers.len()).collect();
    let dist = |i: usize| pushers[i].center.distance_squared(eye);
    order.sort_by(|&a, &b| {
        pushers[a]
            .rank
            .cmp(&pushers[b].rank)
            .then(dist(a).total_cmp(&dist(b)))
            .then(pushers[a].key.cmp(&pushers[b].key))
    });
    let keep = (budget as usize).min(order.len());
    let dropped = (order.len() - keep) as u32;
    order.truncate(keep);
    RankedPushers { kept: order, dropped }
}

/// A pusher mapped into a plant's object space for one tick.
#[derive(Clone, Debug, PartialEq)]
pub struct LocalPusher {
    /// Index of the pusher in the caller's list (reported back).
    pub index: usize,
    /// Capsules, object space.
    pub capsules: Vec<PusherCapsule>,
    /// Velocity, object space, m/s.
    pub velocity: [f32; 3],
    /// Driven or passive.
    pub drive: PusherDrive,
    /// Mass, kg.
    pub mass_kg: f32,
    /// Kinetic energy available this tick, J (passive pushers pay out of it).
    pub kinetic_j: f32,
    /// Contact strength scale.
    pub strength: f32,
}

/// The contact data of one species (spec 141 § 3.4): joint stiffness, contact capsules and the
/// sample points along each bone.
#[derive(Clone, Debug, PartialEq)]
pub struct ContactTable {
    /// Joint bending stiffness per bone, N·m/rad.
    pub stiffness: Vec<f32>,
    /// Contact capsule radius per bone, metres.
    pub capsule_radius: Vec<f32>,
    /// Contact points per bone (along the bone, the pivot excluded).
    pub points: Vec<u16>,
    /// Children per bone: a bone with more than one is a branch point, where a T2 correction's
    /// chain stops (the contacted subtree is the branch the contact is on).
    pub children: Vec<u16>,
    /// The branch segment of each bone: the lowest joint of the run of single-child links it is
    /// on (a T2 chain covers exactly one segment). A segment no pusher touches this tick lets go
    /// of its correction into the modes, whatever the rest of the plant does.
    pub segment: Vec<u16>,
    /// The plant's bounding cylinder, object space.
    pub cylinder: PlantCylinder,
    /// The largest capsule radius.
    pub max_capsule_radius: f32,
    /// The fraction of a correction at rest the joint springs keep over one free tick (the first
    /// mode's `A₀₀`): the static contact force is the solve's per-tick force over `1 − relax`.
    pub relax: f32,
}

impl ContactTable {
    /// The table of `model` for the tick and modes of `sp`.
    pub fn new(model: &PlantDynamics, sp: &SpeciesTable) -> Self {
        let points = model
            .bones
            .iter()
            .map(|b| {
                let l = b.length() as f32;
                ((l / CONTACT_POINT_SPACING_M).ceil() as u16).max(1)
            })
            .collect();
        let capsule_radius: Vec<f32> = model.bones.iter().map(|b| b.capsule_radius_m.max(0.0)).collect();
        let mut children = vec![0u16; model.bones.len()];
        for b in &model.bones {
            if let Some(c) = children.get_mut(usize::from(b.parent)) {
                *c = c.saturating_add(1);
            }
        }
        let segment = (0..model.bones.len())
            .map(|b| {
                let mut s = b;
                for _ in 0..model.bones.len() {
                    let parent = usize::from(model.bones[s].parent);
                    if parent >= model.bones.len() || children[parent] > 1 {
                        break;
                    }
                    s = parent;
                }
                s as u16
            })
            .collect();
        let omega1 = sp.omega.first().copied().unwrap_or(10.0).max(1e-3);
        Self {
            stiffness: model.bones.iter().map(|b| b.stiffness.max(1e-6)).collect(),
            max_capsule_radius: capsule_radius.iter().copied().fold(0.0, f32::max),
            capsule_radius,
            points,
            children,
            segment,
            cylinder: model.cylinder,
            relax: sp
                .transitions
                .first()
                .map_or((-omega1 * sp.dt).exp(), |t| t.a[0])
                .clamp(0.0, 0.999),
        }
    }
}

/// A T2 plant's held state (spec 141 § 6.3 items 3-4).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct T2State {
    /// The held correction per joint (the two bending angles), radians.
    pub delta: Vec<[f32; 2]>,
    /// The correction after the previous tick's solve.
    pub delta_prev: Vec<[f32; 2]>,
    /// The correction's rate, rad/s: it moves freely at the first mode between solves, and release
    /// hands it to the modes.
    pub rate: Vec<[f32; 2]>,
    /// The out-of-basis remainder after a release, radians.
    pub remainder: Vec<[f32; 2]>,
    /// Its rate, rad/s.
    pub remainder_rate: Vec<[f32; 2]>,
    /// In contact on the last tick.
    pub in_contact: bool,
    /// Joints at `α_max` after the last solve.
    pub saturated: Vec<bool>,
    /// The elastic energy after the last tick, J (passive pushers pay its increase).
    pub energy_j: f32,
}

impl T2State {
    /// A state at rest for `bones` joints.
    pub fn new(bones: usize) -> Self {
        Self {
            delta: vec![[0.0; 2]; bones],
            delta_prev: vec![[0.0; 2]; bones],
            rate: vec![[0.0; 2]; bones],
            remainder: vec![[0.0; 2]; bones],
            remainder_rate: vec![[0.0; 2]; bones],
            in_contact: false,
            saturated: vec![false; bones],
            energy_j: 0.0,
        }
    }

    /// Whether the plant still holds a correction or a ringing remainder (it keeps its T2 slot).
    pub fn is_active(&self) -> bool {
        self.in_contact
            || self
                .delta
                .iter()
                .chain(&self.remainder)
                .any(|d| d[0].abs() > CORRECTION_EPSILON_RAD || d[1].abs() > CORRECTION_EPSILON_RAD)
    }

    /// The extra joint angles the pose adds to the modal pose this tick (correction plus
    /// remainder).
    pub fn extra(&self) -> Vec<[f32; 2]> {
        self.delta
            .iter()
            .zip(&self.remainder)
            .map(|(d, r)| [d[0] + r[0], d[1] + r[1]])
            .collect()
    }
}

/// One pusher's share of a T2 tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PusherShare {
    /// Index of the pusher ([`LocalPusher::index`]).
    pub index: usize,
    /// The force the pusher exerts on the plant, object space, newtons (capped by the momentum
    /// rule); the plant's reaction on the pusher is its negative.
    pub force: [f32; 3],
    /// Kinetic energy the pusher paid this tick (passive pushers), J.
    pub energy_j: f32,
    /// The deepest contact: bone.
    pub bone: u16,
    /// The deepest contact's penetration before the solve, metres.
    pub depth_m: f32,
    /// The deepest contact point, object space.
    pub point: [f32; 3],
}

/// What one T2 tick did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct T2Outcome {
    /// A pusher overlapped the plant this tick.
    pub touched: bool,
    /// The contact ended this tick and the correction went into the modes.
    pub released: bool,
    /// Joints at `α_max` after the solve.
    pub pass_through: u32,
    /// The deepest penetration left after the solve, metres (0 when none).
    pub residual_m: f32,
    /// Per pusher that touched the plant.
    pub shares: Vec<PusherShare>,
}

/// The displayed (soft-clamped) modal joint angles of every bone, in each bone's two bending axes:
/// `α(b) = Σ φ_k(b) q_k + Σ_s R_b,s F_s`, scaled by `α_max tanh(|α| / α_max) / |α|` (spec 141
/// § 4.3), the same values [`super::runtime::local_rotation`] turns into a rotation.
pub fn modal_angles(sp: &SpeciesTable, q: &[f32], forces: &[[f32; 3]]) -> Vec<[f32; 2]> {
    (0..sp.bones)
        .map(|b| {
            let mut a0 = 0.0f32;
            let mut a1 = 0.0f32;
            for k in 0..sp.modes {
                let phi = sp.angle_shapes[k * sp.bones + b];
                let qk = q.get(k).copied().unwrap_or(0.0);
                a0 += phi[0] * qk;
                a1 += phi[1] * qk;
            }
            for s in 0..sp.samples {
                let r = sp.residual[b * sp.samples + s];
                let f = forces.get(s).copied().unwrap_or([0.0; 3]);
                a0 += dot3(r[0], f);
                a1 += dot3(r[1], f);
            }
            let m = (a0 * a0 + a1 * a1).sqrt();
            if m > 0.0 {
                let s = sp.alpha_max * (m / sp.alpha_max).tanh() / m;
                [a0 * s, a1 * s]
            } else {
                [0.0, 0.0]
            }
        })
        .collect()
}

fn joint_rotation(sp: &SpeciesTable, b: usize, a: [f32; 2]) -> [f32; 4] {
    let x0 = sp.axis0[b];
    let x1 = sp.axis1[b];
    let v = [
        a[0] * x0[0] + a[1] * x1[0],
        a[0] * x0[1] + a[1] * x1[1],
        a[0] * x0[2] + a[1] * x1[2],
    ];
    let m = dot3(v, v).sqrt();
    if m > 0.0 {
        let h = 0.5 * m;
        let k = h.sin() / m;
        [v[0] * k, v[1] * k, v[2] * k, h.cos()]
    } else {
        [0.0, 0.0, 0.0, 1.0]
    }
}

/// Every bone's posed transform for the joint angles `angles` (already clamped) under the root
/// frame `root`, parent first (bones are stored parent before child).
pub fn pose_from_angles(sp: &SpeciesTable, angles: &[[f32; 2]], root: &RootFrame) -> Vec<BoneXform> {
    let mut out: Vec<BoneXform> = Vec::with_capacity(sp.bones);
    for b in 0..sp.bones {
        let local = joint_rotation(sp, b, angles.get(b).copied().unwrap_or([0.0; 2]));
        let parent = sp.parent[b];
        let xf = match out.get(usize::from(parent)).copied() {
            Some(p) if parent != NO_PARENT => BoneXform {
                rotation: quat_mul(p.rotation, local),
                pivot: add3(
                    p.pivot,
                    quat_rotate(
                        p.rotation,
                        sub3(sp.rest_pivot[b], sp.rest_pivot[usize::from(parent)]),
                    ),
                ),
            },
            _ => BoneXform {
                rotation: quat_mul(root.tilt, local),
                pivot: add3(sp.rest_pivot[b], root.translation),
            },
        };
        out.push(xf);
    }
    out
}

/// The posed transforms of a plant with modal state `q`, `forces` and the held extra angles
/// `extra` (a T2 plant's correction and remainder): the joint angles are the modal angles plus
/// `extra`, hard-clamped to `α_max` (spec 141 § 6.3 item 3).
pub fn posed_with_correction(
    sp: &SpeciesTable,
    q: &[f32],
    forces: &[[f32; 3]],
    extra: &[[f32; 2]],
    root: &RootFrame,
) -> Vec<BoneXform> {
    let modal = modal_angles(sp, q, forces);
    let angles: Vec<[f32; 2]> = modal
        .iter()
        .enumerate()
        .map(|(b, m)| clamp_angle([m[0] + at(extra, b)[0], m[1] + at(extra, b)[1]], sp.alpha_max).0)
        .collect();
    pose_from_angles(sp, &angles, root)
}

fn at(v: &[[f32; 2]], i: usize) -> [f32; 2] {
    v.get(i).copied().unwrap_or([0.0; 2])
}

fn clamp_angle(a: [f32; 2], alpha_max: f32) -> ([f32; 2], bool) {
    let m = (a[0] * a[0] + a[1] * a[1]).sqrt();
    if m > alpha_max && m > 0.0 {
        let s = alpha_max / m;
        ([a[0] * s, a[1] * s], true)
    } else {
        (a, false)
    }
}

/// The bone's `i`-th contact point (of `n`), object space, under the pose `xf`.
pub(super) fn contact_point(sp: &SpeciesTable, xf: &BoneXform, b: usize, i: u16, n: u16) -> [f32; 3] {
    let t = f32::from(i) / f32::from(n.max(1));
    let rest = sub3(sp.tips[b], sp.rest_pivot[b]);
    add3(xf.pivot, quat_rotate(xf.rotation, scale3(rest, t)))
}

/// A contact found by a test: `(bone, penetration depth in metres, contact point)`.
pub type BoneContact = (u16, f32, [f32; 3]);

/// The closest point of segment `a`–`b` to `p`.
pub fn closest_on_segment(p: [f32; 3], a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    let ab = sub3(b, a);
    let l = dot3(ab, ab);
    let t = if l > 0.0 {
        (dot3(sub3(p, a), ab) / l).clamp(0.0, 1.0)
    } else {
        0.0
    };
    add3(a, scale3(ab, t))
}

/// The penetration of a sphere of radius `r` at `p` into capsule `c`: `(depth, normal from the
/// capsule axis to p)`; depth ≤ 0 is no contact.
pub fn capsule_penetration(p: [f32; 3], r: f32, c: &PusherCapsule) -> (f32, [f32; 3]) {
    let s = closest_on_segment(p, c.a.to_array(), c.b.to_array());
    let d = sub3(p, s);
    let dist = dot3(d, d).sqrt();
    let n = if dist > 1e-9 {
        scale3(d, 1.0 / dist)
    } else {
        // On the axis: push out sideways (+x of the capsule's frame), deterministic.
        [1.0, 0.0, 0.0]
    };
    (c.radius + r - dist, n)
}

/// The deepest penetration of the bone's contact points into any of `capsules` under `pose`:
/// `(depth, point, normal, capsule index)`.
fn deepest(
    sp: &SpeciesTable,
    table: &ContactTable,
    pose: &[BoneXform],
    b: usize,
    capsules: &[PusherCapsule],
) -> Option<(f32, [f32; 3], [f32; 3])> {
    let n = table.points[b];
    let r = table.capsule_radius[b];
    let mut best: Option<(f32, [f32; 3], [f32; 3])> = None;
    for i in 1..=n {
        let p = contact_point(sp, &pose[b], b, i, n);
        for c in capsules {
            let (depth, nrm) = capsule_penetration(p, r, c);
            if depth > 0.0 && best.is_none_or(|x| depth > x.0) {
                best = Some((depth, p, nrm));
            }
        }
    }
    best
}

/// The elastic energy `½ Σ_b k_b |θ_b|²` of the joint angles `angles`, J.
pub fn elastic_energy(table: &ContactTable, angles: &[[f32; 2]]) -> f32 {
    let mut e = 0.0f64;
    for (k, a) in table.stiffness.iter().zip(angles) {
        e += 0.5 * f64::from(*k) * (f64::from(a[0]).powi(2) + f64::from(a[1]).powi(2));
    }
    e as f32
}

/// The modal increments of a correction: `Δq_k = φ_kᵀ M δθ = (1/ω_k²) Σ_b k_b φ_k(b) · δθ_b`
/// (exact for the kept modes: `K φ = ω² M φ` with `K` the block-diagonal joint stiffness).
pub fn project_into_modes(sp: &SpeciesTable, table: &ContactTable, delta: &[[f32; 2]]) -> Vec<f32> {
    (0..sp.modes)
        .map(|k| {
            let w2 = f64::from(sp.omega[k]).powi(2).max(1e-12);
            let mut s = 0.0f64;
            for b in 0..sp.bones {
                let phi = sp.angle_shapes[k * sp.bones + b];
                let d = at(delta, b);
                s += f64::from(table.stiffness[b])
                    * (f64::from(phi[0]) * f64::from(d[0]) + f64::from(phi[1]) * f64::from(d[1]));
            }
            (s / w2) as f32
        })
        .collect()
}

/// The part of `delta` the modal increments `dq` carry, per joint: `Σ_k φ_k(b) Δq_k`.
pub fn modal_part(sp: &SpeciesTable, dq: &[f32]) -> Vec<[f32; 2]> {
    (0..sp.bones)
        .map(|b| {
            let mut a = [0.0f32; 2];
            for (k, d) in dq.iter().enumerate().take(sp.modes) {
                let phi = sp.angle_shapes[k * sp.bones + b];
                a[0] += phi[0] * d;
                a[1] += phi[1] * d;
            }
            a
        })
        .collect()
}

/// The modal energy `½ Σ (q̇_k² + ω_k² q_k²)` of a state, J (modes are mass-normalized).
pub fn modal_energy(sp: &SpeciesTable, q: &[f32], qd: &[f32]) -> f64 {
    (0..sp.modes)
        .map(|k| {
            let w = f64::from(sp.omega[k]);
            let a = f64::from(q.get(k).copied().unwrap_or(0.0));
            let v = f64::from(qd.get(k).copied().unwrap_or(0.0));
            0.5 * (v * v + w * w * a * a)
        })
        .sum()
}

/// One T2 tick of plant `plant` in `bank` (spec 141 § 6.3 items 3-5), after the bank's modal step
/// for the tick: relax the held correction, solve non-penetration against `pushers` (object
/// space), clamp at `α_max`, charge passive pushers, and on release project the correction into
/// the modes. `root` is the plant's root frame on the displaced ground (§ 5.7).
pub fn t2_tick(
    sp: &SpeciesTable,
    table: &ContactTable,
    bank: &mut ModalBank,
    plant: usize,
    state: &mut T2State,
    pushers: &[LocalPusher],
    root: &RootFrame,
) -> T2Outcome {
    let nb = sp.bones;
    if state.delta.len() != nb {
        *state = T2State::new(nb);
    }
    let q = bank.q(plant, false);
    let forces = bank.forces(plant, false);
    let modal = modal_angles(sp, &q, &forces);
    let mut out = T2Outcome::default();
    // The remainder of an earlier release decays through the bone's own spring at the first-mode
    // frequency, critically damped: the out-of-basis part is the plant's high-frequency content, so
    // it decays without ringing; the ring-down with the whole plant comes from the modes.
    if let Some(omega) = sp.omega.first() {
        let t = super::runtime::zoh_transition(f64::from(*omega), 1.0, f64::from(sp.dt));
        for (r, rd) in state.remainder.iter_mut().zip(state.remainder_rate.iter_mut()) {
            for c in 0..2 {
                let (x, v) = (r[c], rd[c]);
                r[c] = t.a[0] * x + t.a[1] * v;
                rd[c] = t.a[2] * x + t.a[3] * v;
            }
        }
    }
    // A plant only passive pushers touch is resolved quasi-statically (no correction rate), so it
    // takes exactly the elastic work they pay (spec 141 § 6.3 item 2).
    let passive_only = !pushers.is_empty() && pushers.iter().all(|p| p.drive == PusherDrive::Passive);
    if passive_only {
        for (d, v) in state.delta.iter_mut().zip(state.rate.iter_mut()) {
            *d = [d[0] * table.relax, d[1] * table.relax];
            *v = [0.0; 2];
        }
    }
    // The held correction moves freely through the joint springs at the first mode (it keeps its
    // rate, so a stem the pusher lets go springs back with inertia), then the solve constrains it.
    if state.rate.len() != nb {
        state.rate = vec![[0.0; 2]; nb];
    }
    match sp.transitions.first() {
        _ if passive_only => {}
        Some(t) => {
            for (d, v) in state.delta.iter_mut().zip(state.rate.iter_mut()) {
                for c in 0..2 {
                    let (x, w) = (d[c], v[c]);
                    d[c] = t.a[0] * x + t.a[1] * w;
                    v[c] = t.a[2] * x + t.a[3] * w;
                }
            }
        }
        None => {
            for d in &mut state.delta {
                d[0] *= table.relax;
                d[1] *= table.relax;
            }
        }
    }
    let relaxed = state.delta.clone();
    let angles_of = |delta: &[[f32; 2]], rem: &[[f32; 2]], sat: &mut [bool]| -> Vec<[f32; 2]> {
        (0..nb)
            .map(|b| {
                let (a, s) = clamp_angle(
                    [
                        modal[b][0] + delta[b][0] + rem[b][0],
                        modal[b][1] + delta[b][1] + rem[b][1],
                    ],
                    sp.alpha_max,
                );
                sat[b] |= s;
                a
            })
            .collect()
    };
    let mut saturated = vec![false; nb];
    let mut angles = angles_of(&state.delta, &state.remainder, &mut saturated);
    let mut pose = pose_from_angles(sp, &angles, root);
    // Bones near any pusher (a cheap reject before the point tests).
    let all_capsules: Vec<(usize, PusherCapsule)> = pushers
        .iter()
        .enumerate()
        .flat_map(|(i, p)| p.capsules.iter().take(MAX_PUSHER_CAPSULES).map(move |c| (i, *c)))
        .collect();
    let mut near: Vec<usize> = Vec::new();
    for (b, xf) in pose.iter().enumerate().take(nb) {
        let tip = contact_point(sp, xf, b, table.points[b], table.points[b]);
        let len = dot3(
            sub3(sp.tips[b], sp.rest_pivot[b]),
            sub3(sp.tips[b], sp.rest_pivot[b]),
        )
        .sqrt();
        let reach = table.capsule_radius[b] + len + 0.5;
        if all_capsules.iter().any(|(_, c)| {
            let s = closest_on_segment(xf.pivot, c.a.to_array(), c.b.to_array());
            let s2 = closest_on_segment(tip, c.a.to_array(), c.b.to_array());
            let d1 = sub3(xf.pivot, s);
            let d2 = sub3(tip, s2);
            dot3(d1, d1).sqrt().min(dot3(d2, d2).sqrt()) < c.radius + reach
        }) {
            near.push(b);
        }
    }
    let mut shares: Vec<PusherShare> = pushers
        .iter()
        .map(|p| PusherShare {
            index: p.index,
            ..PusherShare::default()
        })
        .collect();
    let mut lambda = vec![[0.0f32; 3]; pushers.len()];
    let mut touched_by = vec![false; pushers.len()];
    // The branch segments a pusher touched this tick (indexed by the segment's lowest joint).
    let mut held = vec![false; nb];
    let mut joints: Vec<usize> = Vec::new();
    let mut chain: Vec<usize> = Vec::new();
    for iteration in 0..T2_ITERATIONS {
        for &b in &near {
            for (pi, p) in pushers.iter().enumerate() {
                let caps = &p.capsules[..p.capsules.len().min(MAX_PUSHER_CAPSULES)];
                let Some((depth, point, n)) = deepest(sp, table, &pose, b, caps) else {
                    continue;
                };
                touched_by[pi] = true;
                if let Some(h) = table.segment.get(b).and_then(|s| held.get_mut(usize::from(*s))) {
                    *h = true;
                }
                if iteration == 0 && depth > shares[pi].depth_m {
                    shares[pi].depth_m = depth;
                    shares[pi].bone = b as u16;
                    shares[pi].point = point;
                }
                // The chain from b to the root, within the joint budget.
                chain.clear();
                let mut j = b;
                let mut guard = 0;
                loop {
                    if joints.contains(&j) || joints.len() < T2_MAX_JOINTS {
                        if !joints.contains(&j) {
                            joints.push(j);
                        }
                        chain.push(j);
                    }
                    let parent = sp.parent[j];
                    guard += 1;
                    // The contacted subtree: stop at the branch point the branch grows from (the
                    // parent and the siblings answer through the coupled modes on release).
                    if parent == NO_PARENT
                        || guard > nb
                        || table.children.get(usize::from(parent)).is_none_or(|c| *c > 1)
                    {
                        break;
                    }
                    j = usize::from(parent);
                }
                // Gradient of the penetration depth along -n: moving the point along n reduces it.
                let mut grads: Vec<(usize, [f32; 2], f32)> = Vec::with_capacity(chain.len());
                let mut denom = 0.0f32;
                for &j in &chain {
                    let parent_rot = match sp.parent[j] {
                        NO_PARENT => root.tilt,
                        p => pose[usize::from(p)].rotation,
                    };
                    let lever = sub3(point, pose[j].pivot);
                    let mut g = [0.0f32; 2];
                    for (axis, gi) in [sp.axis0[j], sp.axis1[j]].into_iter().zip(g.iter_mut()) {
                        let u = quat_rotate(parent_rot, axis);
                        *gi = dot3(n, cross3(u, lever));
                    }
                    let w = 1.0 / table.stiffness[j];
                    if saturated[j] {
                        // A clamped joint only moves back toward rest.
                        let a = angles[j];
                        if a[0] * g[0] + a[1] * g[1] >= 0.0 {
                            continue;
                        }
                    }
                    denom += w * (g[0] * g[0] + g[1] * g[1]);
                    grads.push((j, g, w));
                }
                if denom <= 1e-12 {
                    continue;
                }
                let dl = depth / denom;
                for (j, g, w) in grads {
                    state.delta[j][0] += w * g[0] * dl;
                    state.delta[j][1] += w * g[1] * dl;
                }
                // λ is the force the pusher puts on the plant along n (N): K δθ = Σ g λ.
                lambda[pi] = add3(lambda[pi], scale3(n, dl));
                angles = angles_of(&state.delta, &state.remainder, &mut saturated);
                // Keep the correction consistent with the clamp.
                for jj in 0..nb {
                    if saturated[jj] {
                        let r = state.remainder[jj];
                        state.delta[jj] = [
                            angles[jj][0] - modal[jj][0] - r[0],
                            angles[jj][1] - modal[jj][1] - r[1],
                        ];
                    }
                }
                pose = pose_from_angles(sp, &angles, root);
            }
        }
    }
    out.touched = touched_by.iter().any(|t| *t);
    // Passive pushers pay the elastic energy increase; scale the solve back when they cannot.
    // The plant's energy for a correction: the elastic energy of the pose plus the kinetic energy of
    // the correction's rate after the position-based velocity update (what the solve moved the
    // correction by becomes rate), the rate measured in the kept modes (`½ Σ (φᵀ M δθ̇)²`).
    let dt = sp.dt.max(1e-6);
    let predicted_rate = state.rate.clone();
    let rate_for = |delta: &[[f32; 2]]| -> Vec<[f32; 2]> {
        predicted_rate
            .iter()
            .zip(delta)
            .zip(&relaxed)
            .map(|((v, d), r)| [v[0] + (d[0] - r[0]) / dt, v[1] + (d[1] - r[1]) / dt])
            .collect()
    };
    let kinetic = |rate: &[[f32; 2]]| -> f32 {
        if passive_only {
            return 0.0;
        }
        let qd = project_into_modes(sp, table, rate);
        (0.5 * qd.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>()) as f32
    };
    let correction_angles = |delta: &[[f32; 2]], rem: &[[f32; 2]]| -> Vec<[f32; 2]> {
        (0..nb)
            .map(|b| [delta[b][0] + rem[b][0], delta[b][1] + rem[b][1]])
            .collect()
    };
    let mut energy = elastic_energy(table, &correction_angles(&state.delta, &state.remainder))
        + kinetic(&rate_for(&state.delta));
    let driven_touch = pushers
        .iter()
        .zip(&touched_by)
        .any(|(p, t)| *t && p.drive == PusherDrive::Driven);
    let passive: Vec<usize> = (0..pushers.len())
        .filter(|&i| touched_by[i] && pushers[i].drive == PusherDrive::Passive)
        .collect();
    if out.touched && !driven_touch && !passive.is_empty() {
        let available: f32 = passive.iter().map(|&i| pushers[i].kinetic_j.max(0.0)).sum();
        let gain = energy - state.energy_j;
        if gain > available {
            // E(s) for δ = predicted + s (solved − predicted); bisection on s ∈ [0, 1].
            let solved = state.delta.clone();
            let target = state.energy_j + available;
            let mix = |s: f32| -> Vec<[f32; 2]> {
                relaxed
                    .iter()
                    .zip(&solved)
                    .map(|(r, d)| [r[0] + s * (d[0] - r[0]), r[1] + s * (d[1] - r[1])])
                    .collect()
            };
            let (mut lo, mut hi) = (0.0f32, 1.0f32);
            for _ in 0..24 {
                let mid = 0.5 * (lo + hi);
                let m = mix(mid);
                let e =
                    elastic_energy(table, &correction_angles(&m, &state.remainder)) + kinetic(&rate_for(&m));
                if e > target {
                    hi = mid;
                } else {
                    lo = mid;
                }
            }
            state.delta = mix(lo);
            saturated = vec![false; nb];
            angles = angles_of(&state.delta, &state.remainder, &mut saturated);
            pose = pose_from_angles(sp, &angles, root);
            energy = elastic_energy(table, &correction_angles(&state.delta, &state.remainder))
                + kinetic(&rate_for(&state.delta));
            for l in &mut lambda {
                *l = scale3(*l, lo);
            }
        }
        let paid = (energy - state.energy_j).clamp(0.0, available);
        for &i in &passive {
            let share = if available > 0.0 {
                pushers[i].kinetic_j.max(0.0) / available
            } else {
                0.0
            };
            if let Some(s) = shares.iter_mut().find(|s| s.index == pushers[i].index) {
                s.energy_j = paid * share;
            }
        }
    }
    state.energy_j = energy;
    state.rate = if passive_only {
        vec![[0.0; 2]; nb]
    } else {
        rate_for(&state.delta)
    };
    // The residual penetration and the counters.
    for &b in &near {
        for p in pushers {
            let caps = &p.capsules[..p.capsules.len().min(MAX_PUSHER_CAPSULES)];
            if let Some((depth, ..)) = deepest(sp, table, &pose, b, caps) {
                out.residual_m = out.residual_m.max(depth);
            }
        }
    }
    out.pass_through = if out.touched {
        saturated.iter().filter(|s| **s).count() as u32
    } else {
        0
    };
    state.saturated = saturated;
    // The contact force per pusher: the held correction's static force, `λ_tick / (1 − relax)`
    // (the solve restores each tick what the springs take back),
    // capped by the momentum rule `|F| ≤ m |v| / 0.25 s`.
    let hold = 1.0 / (1.0 - table.relax).max(1e-3);
    for (pi, p) in pushers.iter().enumerate() {
        if !touched_by[pi] {
            continue;
        }
        let f = scale3(lambda[pi], hold * p.strength.max(0.0));
        let cap = p.mass_kg.max(0.0) * dot3(p.velocity, p.velocity).sqrt() / MOMENTUM_DT_EFF_S;
        let m = dot3(f, f).sqrt();
        shares[pi].force = if m > cap && m > 0.0 { scale3(f, cap / m) } else { f };
    }
    out.shares = shares
        .into_iter()
        .zip(&touched_by)
        .filter(|(_, t)| **t)
        .map(|(s, _)| s)
        .collect();
    // Release (spec 141 § 6.3 item 4), per branch segment: a segment no pusher touched this tick
    // hands its correction and its rate to the modes (where the plant's own damping and the
    // aerodynamic damping act); the out-of-basis rest rings down through the bone's own spring. A
    // stem the pusher has left therefore springs back freely while the pusher still holds its
    // neighbours; when nothing touches the plant, every segment lets go.
    let free: Vec<bool> = (0..nb)
        .map(|b| {
            !out.touched
                || !table
                    .segment
                    .get(b)
                    .and_then(|s| held.get(usize::from(*s)))
                    .copied()
                    .unwrap_or(false)
        })
        .collect();
    let lets_go = (0..nb).any(|b| {
        free[b] && {
            let (d, v) = (at(&state.delta, b), at(&state.rate, b));
            d != [0.0; 2] || v != [0.0; 2]
        }
    });
    if lets_go || (!out.touched && state.in_contact) {
        let part = |v: &[[f32; 2]]| -> Vec<[f32; 2]> {
            (0..nb)
                .map(|b| if free[b] { at(v, b) } else { [0.0; 2] })
                .collect()
        };
        let (delta, rate) = (part(&state.delta), part(&state.rate));
        let dq = project_into_modes(sp, table, &delta);
        let dqd = project_into_modes(sp, table, &rate);
        bank.add_plant_state(plant, &dq, &dqd);
        let carried = modal_part(sp, &dq);
        let carried_rate = modal_part(sp, &dqd);
        for b in 0..nb {
            for c in 0..2 {
                state.remainder[b][c] += delta[b][c] - carried[b][c];
                state.remainder_rate[b][c] += rate[b][c] - carried_rate[b][c];
            }
            if free[b] {
                state.delta[b] = [0.0; 2];
                state.rate[b] = [0.0; 2];
            }
        }
        // The held part's energy: the released kinetic energy is the modes' now.
        state.energy_j =
            elastic_energy(table, &correction_angles(&state.delta, &state.remainder)) + kinetic(&state.rate);
    }
    if out.touched {
        state.delta_prev = state.delta.clone();
        state.in_contact = true;
    } else if state.in_contact || lets_go {
        state.delta = vec![[0.0; 2]; nb];
        state.delta_prev = vec![[0.0; 2]; nb];
        state.rate = vec![[0.0; 2]; nb];
        state.in_contact = false;
        out.released = true;
    }
    if !state.in_contact
        && state
            .remainder
            .iter()
            .all(|r| r[0].abs() < CORRECTION_EPSILON_RAD && r[1].abs() < CORRECTION_EPSILON_RAD)
    {
        state.remainder = vec![[0.0; 2]; nb];
        state.remainder_rate = vec![[0.0; 2]; nb];
    }
    out
}

/// The modal contact force of a pusher on a T1 plant over the T2 budget (spec 141 § 6.3 item 1):
/// at the deepest contact of each bone, `F = k_c δ n + c_c ((v_p − v_b) · n) n` with `k_c` and
/// `c_c` chosen from the bone's effective modal mass so the contact settles within two ticks,
/// capped by `|F| ≤ m_p |v_p| / 0.25 s`. Returns the point forces (object space) and the deepest
/// contact `(bone, depth, point)`.
pub fn modal_contact_force(
    sp: &SpeciesTable,
    table: &ContactTable,
    bank: &ModalBank,
    plant: usize,
    pusher: &LocalPusher,
    root: &RootFrame,
) -> (Vec<PointForce>, Option<BoneContact>) {
    let q = bank.q(plant, false);
    let forces = bank.forces(plant, false);
    let pose = posed_with_correction(sp, &q, &forces, &[], root);
    let caps = &pusher.capsules[..pusher.capsules.len().min(MAX_PUSHER_CAPSULES)];
    let dt = sp.dt.max(1e-6);
    let omega_c = std::f32::consts::PI / (2.0 * dt);
    let mut out = Vec::new();
    let mut worst: Option<BoneContact> = None;
    let mut total = [0.0f32; 3];
    for b in 0..sp.bones {
        let Some((depth, point, n)) = deepest(sp, table, &pose, b, caps) else {
            continue;
        };
        if worst.is_none_or(|w| depth > w.1) {
            worst = Some((b as u16, depth, point));
        }
        // Effective modal mass of the bone tip along n, and the tip's modal velocity.
        let mut mobility = 0.0f32;
        let mut vb = [0.0f32; 3];
        for k in 0..sp.modes {
            let d = sp.displacement_shapes[k * sp.bones + b];
            let dn = dot3(d, n);
            mobility += dn * dn;
            vb = add3(vb, scale3(d, bank.mode_state(plant, k, false)[1]));
        }
        if mobility <= 1e-12 {
            continue;
        }
        let m_eff = 1.0 / mobility;
        let k_c = m_eff * omega_c * omega_c;
        let c_c = 2.0 * m_eff * omega_c;
        let vrel = dot3(sub3(pusher.velocity, vb), n);
        let mag = (k_c * depth + c_c * vrel.max(0.0)) * pusher.strength.max(0.0);
        let f = scale3(n, mag);
        total = add3(total, f);
        out.push(PointForce {
            plant: plant as u32,
            bone: b as u16,
            force: f,
        });
    }
    // The momentum cap over the pusher's total force on this plant.
    let cap = pusher.mass_kg.max(0.0) * dot3(pusher.velocity, pusher.velocity).sqrt() / MOMENTUM_DT_EFF_S;
    let m = dot3(total, total).sqrt();
    if m > cap && m > 0.0 {
        let s = cap / m;
        for f in &mut out {
            f.force = scale3(f.force, s);
        }
    }
    (out, worst)
}

/// The impulse of a contact on a T0 plant (spec 141 § 4.5 part 3), world space, N·s: the
/// pusher's horizontal momentum scaled to one tick `dt` under the momentum rule
/// (`min(m_p, m_crown) |v_p| · (dt / 0.25)`), capped by `m_p |v_p| · (dt / 0.25)` so the
/// equivalent one-tick force stays within `m_p |v_p| / 0.25`.
pub fn contact_impulse(pusher: &FoliagePusher, crown_mass_kg: f32, dt: f32) -> [f32; 3] {
    let v = Vec3::new(pusher.velocity.x, 0.0, pusher.velocity.z);
    let speed = v.length();
    if speed <= 0.0 || !speed.is_finite() || !dt.is_finite() || dt <= 0.0 {
        return [0.0; 3];
    }
    let tick_scale = (dt / MOMENTUM_DT_EFF_S).min(1.0);
    let mp = pusher.mass_kg.max(0.0);
    let m = mp.min(crown_mass_kg.max(0.0));
    let strength = if pusher.strength.is_finite() {
        pusher.strength.max(0.0)
    } else {
        1.0
    };
    let raw = m * strength * tick_scale;
    let cap = mp * tick_scale;
    (v * raw.min(cap)).to_array()
}

/// The rest-pose contact test of the CPU mirror (spec 141 § 6.2): the deepest overlap of the
/// pusher's capsules (object space) with the plant's bounding cylinder and then its bone capsules
/// in the rest pose grown by `envelope_m` (the T0 motion envelope): `(bone, depth, point)`.
pub fn rest_contact(
    sp: &SpeciesTable,
    table: &ContactTable,
    capsules: &[PusherCapsule],
    envelope_m: f32,
) -> Option<BoneContact> {
    let cyl = table.cylinder;
    let grow = envelope_m.max(0.0) + table.max_capsule_radius;
    let base = cyl.base;
    let top = [base[0], base[1] + cyl.height, base[2]];
    let hit_cylinder = capsules.iter().take(MAX_PUSHER_CAPSULES).any(|c| {
        // Treat the cylinder as a capsule along its axis (a conservative test).
        let (pa, pb) = (c.a.to_array(), c.b.to_array());
        segment_distance(pa, pb, base, top) < c.radius + cyl.radius + grow
    });
    if !hit_cylinder {
        return None;
    }
    let rest = vec![[0.0f32; 2]; sp.bones];
    let pose = pose_from_angles(sp, &rest, &RootFrame::IDENTITY);
    let mut best: Option<BoneContact> = None;
    let caps: Vec<PusherCapsule> = capsules
        .iter()
        .take(MAX_PUSHER_CAPSULES)
        .map(|c| PusherCapsule::new(c.a, c.b, c.radius + envelope_m.max(0.0)))
        .collect();
    for b in 0..sp.bones {
        if let Some((depth, point, _)) = deepest(sp, table, &pose, b, &caps)
            && best.is_none_or(|x| depth > x.1)
        {
            best = Some((b as u16, depth, point));
        }
    }
    best
}

/// The shortest distance between segments `p0`–`p1` and `q0`–`q1`.
pub fn segment_distance(p0: [f32; 3], p1: [f32; 3], q0: [f32; 3], q1: [f32; 3]) -> f32 {
    // Closest points of two segments (clamped parameters, then one refinement each way).
    let d1 = sub3(p1, p0);
    let d2 = sub3(q1, q0);
    let r = sub3(p0, q0);
    let a = dot3(d1, d1);
    let e = dot3(d2, d2);
    let f = dot3(d2, r);
    let (s, t) = if a <= 1e-12 && e <= 1e-12 {
        (0.0, 0.0)
    } else if a <= 1e-12 {
        (0.0, (f / e).clamp(0.0, 1.0))
    } else {
        let c = dot3(d1, r);
        if e <= 1e-12 {
            ((-c / a).clamp(0.0, 1.0), 0.0)
        } else {
            let b = dot3(d1, d2);
            let denom = a * e - b * b;
            let mut s = if denom > 1e-12 {
                ((b * f - c * e) / denom).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut t = (b * s + f) / e;
            if t < 0.0 {
                t = 0.0;
                s = (-c / a).clamp(0.0, 1.0);
            } else if t > 1.0 {
                t = 1.0;
                s = ((b - c) / a).clamp(0.0, 1.0);
            }
            (s, t)
        }
    };
    let c1 = add3(p0, scale3(d1, s));
    let c2 = add3(q0, scale3(d2, t));
    let d = sub3(c1, c2);
    dot3(d, d).sqrt()
}

/// One contact the run time handled on the last fixed tick, or a T0 contact start this frame
/// (`foliage.contacts`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FoliageContactRecord {
    /// The pusher's key.
    pub pusher: u64,
    /// The plant (entity bits).
    pub plant: u64,
    /// The deepest contacted bone.
    pub bone: u16,
    /// Its penetration before the solve, metres.
    pub depth_m: f32,
    /// The pusher's force on the plant, world space, newtons.
    pub force_n: [f32; 3],
    /// The deepest contact point, world space.
    pub point: [f32; 3],
    /// How the contact was applied: 2 (T2 solve), 1 (T1 modal force), 0 (T0 impulse event).
    pub tier: u8,
}

/// The plant's reaction on one pusher this frame (spec 141 § 6.3 item 5).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PusherReaction {
    /// The pusher's key.
    pub pusher: u64,
    /// The reaction force on the pusher (the sum over plants of `−F`), world space, newtons.
    pub force_n: [f32; 3],
    /// Kinetic energy the plants took from a passive pusher, J.
    pub energy_j: f32,
    /// The velocity change a passive pusher takes for that energy, world space, m/s.
    pub velocity_change: [f32; 3],
}

/// One T2 plant's contact debug data (`foliage.contacts { debug: true }`, the `contact` view).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct T2Debug {
    /// The plant (entity bits).
    pub plant: u64,
    /// Per corrected joint: `(bone, |δθ| rad, at α_max)`.
    pub joints: Vec<(u16, f32, bool)>,
    /// Residual penetration after the solve, metres.
    pub residual_m: f32,
}

/// The frame's contact results (`foliage.contacts`).
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct FoliageContactState {
    /// The simulation tick of the last integrated tick.
    pub tick: u64,
    /// Contacts handled on the last tick, sorted by (plant, pusher).
    pub contacts: Vec<FoliageContactRecord>,
    /// The CPU mirror's rest-pose contact list for gameplay pushers (deterministic), sorted by
    /// (plant, pusher).
    pub cpu_contacts: Vec<FoliageContactRecord>,
    /// Reactions per pusher, sorted by key.
    pub reactions: Vec<PusherReaction>,
    /// The kept pushers' keys, in rank order.
    pub ranked: Vec<u64>,
    /// T2 debug data, sorted by plant.
    pub debug: Vec<T2Debug>,
}

/// A bundle of what a test or a tool needs to drive one plant through contact ticks without the
/// ECS: the species tables, the contact table, the bank and the T2 state.
#[derive(Clone, Debug)]
pub struct ContactPlant {
    /// The species tables.
    pub species: SpeciesTable,
    /// The contact table.
    pub table: ContactTable,
    /// The modal state (one plant).
    pub bank: ModalBank,
    /// The T2 state.
    pub t2: T2State,
}

impl ContactPlant {
    /// A plant of `model` at rest, with ticks of `dt` seconds and up to `modes` modes.
    pub fn new(model: &PlantDynamics, dt: f32, modes: usize) -> Self {
        let species = SpeciesTable::new(model, dt, modes);
        let table = ContactTable::new(model, &species);
        let bank = ModalBank::new(vec![species.clone()], vec![0]);
        let t2 = T2State::new(species.bones);
        Self {
            species,
            table,
            bank,
            t2,
        }
    }

    /// One tick in still air: the modal step, then the T2 contact tick against `pushers`.
    pub fn tick(&mut self, pushers: &[LocalPusher]) -> T2Outcome {
        self.bank.step(&[], &[]);
        t2_tick(
            &self.species,
            &self.table,
            &mut self.bank,
            0,
            &mut self.t2,
            pushers,
            &RootFrame::IDENTITY,
        )
    }

    /// The posed bones now (modal pose plus the held correction and remainder).
    pub fn pose(&self) -> Vec<BoneXform> {
        posed_with_correction(
            &self.species,
            &self.bank.q(0, false),
            &self.bank.forces(0, false),
            &self.t2.extra(),
            &RootFrame::IDENTITY,
        )
    }

    /// The posed tip of every bone now.
    pub fn tips(&self) -> Vec<[f32; 3]> {
        let pose = self.pose();
        (0..self.species.bones)
            .map(|b| contact_point(&self.species, &pose[b], b, 1, 1))
            .collect()
    }

    /// Every bone's contact points now, with the bone's capsule radius.
    pub fn contact_points(&self) -> Vec<([f32; 3], f32)> {
        let pose = self.pose();
        let mut out = Vec::new();
        for (b, xf) in pose.iter().enumerate().take(self.species.bones) {
            let n = self.table.points[b];
            for i in 1..=n {
                out.push((
                    contact_point(&self.species, xf, b, i, n),
                    self.table.capsule_radius[b],
                ));
            }
        }
        out
    }
}

/// One stem of [`rigid_stem_plant`]: a rigid rod hinged at its root by a bending spring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RigidStem {
    /// The hinge, object space.
    pub root: [f32; 3],
    /// The stem's end, object space.
    pub tip: [f32; 3],
    /// Section radius (and contact capsule radius), metres.
    pub radius_m: f32,
    /// Mass, lumped at the midpoint, kg.
    pub mass_kg: f32,
    /// Joint bending stiffness, N·m/rad.
    pub stiffness: f32,
}

/// An exact modal model of independent rigid stems (one bone each, hinged at its root): what a
/// test or a tool needs when a physical plant is wanted without the asset pipeline's cook. Each
/// stem has two modes (one per bending axis), `ω = √(k / I)` with `I = m (L/2)²` and the
/// mass-normalized shape `φ = 1/√I`; one wind sample point at the stems' mean centre of pressure.
/// At most 8 stems (16 modes) are kept.
pub fn rigid_stem_plant(stems: &[RigidStem], damping_ratio: f32, alpha_max_rad: f32) -> PlantDynamics {
    use super::{ClusterGroupBounds, PlantBone, PlantMode, PlantRuntimeParams};
    let stems = &stems[..stems.len().min(8)];
    let mut bones = Vec::with_capacity(stems.len());
    let mut area_total = 0.0f32;
    let mut cop_sum = [0.0f32; 3];
    for s in stems {
        let d = sub3(s.tip, s.root);
        let l = dot3(d, d).sqrt().max(1e-3);
        let dir = scale3(d, 1.0 / l);
        let (a0, _) = super::perpendicular_axes(dir.map(f64::from));
        let area = 2.0 * s.radius_m * l;
        let mid = add3(s.root, scale3(d, 0.5));
        area_total += area;
        cop_sum = add3(cop_sum, scale3(mid, area));
        bones.push(PlantBone {
            parent: NO_PARENT,
            pivot: s.root,
            tip: s.tip,
            axis0: a0.map(|c| c as f32),
            radius_m: s.radius_m,
            capsule_radius_m: s.radius_m,
            mass_kg: s.mass_kg.max(1e-4),
            stiffness: s.stiffness.max(1e-4),
            drag_area_m2: area,
            center_of_pressure: mid,
            section_modulus_m3: std::f32::consts::PI * s.radius_m.powi(3) / 4.0,
            sample: 0,
            depth: 0,
        });
    }
    let nb = bones.len();
    let sample = if area_total > 0.0 {
        scale3(cop_sum, 1.0 / area_total)
    } else {
        [0.0; 3]
    };
    // Modes: (ω, bone, axis), lowest first, ties by bone then axis.
    let mut modes: Vec<(f32, usize, usize)> = Vec::new();
    for (b, bone) in bones.iter().enumerate() {
        let l = bone.length() as f32;
        let inertia = bone.mass_kg * (0.5 * l).powi(2);
        let w = (bone.stiffness / inertia.max(1e-9)).sqrt();
        modes.push((w, b, 0));
        modes.push((w, b, 1));
    }
    modes.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let nk = modes.len();
    let mut angle_shapes = vec![[0.0f32; 2]; nk * nb];
    let mut displacement_shapes = vec![[0.0f32; 3]; nk * nb];
    let mut wind_projections = vec![[0.0f32; 3]; nk];
    let mut plant_modes = Vec::with_capacity(nk);
    for (k, &(w, b, axis)) in modes.iter().enumerate() {
        let bone = &bones[b];
        let l = bone.length() as f32;
        let inertia = bone.mass_kg * (0.5 * l).powi(2);
        let phi = 1.0 / inertia.max(1e-9).sqrt();
        let u = if axis == 0 {
            bone.axis0
        } else {
            bone.axis1().map(|c| c as f32)
        };
        let mut a = [0.0f32; 2];
        a[axis] = phi;
        angle_shapes[k * nb + b] = a;
        displacement_shapes[k * nb + b] = scale3(cross3(u, sub3(bone.tip, bone.pivot)), phi);
        let share = if area_total > 0.0 {
            bone.drag_area_m2 / area_total
        } else {
            0.0
        };
        let lever = sub3(bone.center_of_pressure, bone.pivot);
        wind_projections[k] = scale3(cross3(u, lever), phi * share);
        let cm = scale3(sub3(bone.tip, bone.pivot), 0.5);
        plant_modes.push(PlantMode {
            omega: w,
            zeta: damping_ratio.clamp(0.0, 0.95),
            participation: scale3(cross3(u, cm), phi * bone.mass_kg),
        });
    }
    let (mut lo, mut hi) = ([f32::INFINITY; 3], [f32::NEG_INFINITY; 3]);
    for b in &bones {
        for p in [b.pivot, b.tip] {
            for c in 0..3 {
                lo[c] = lo[c].min(p[c]);
                hi[c] = hi[c].max(p[c]);
            }
        }
    }
    if nb == 0 {
        lo = [0.0; 3];
        hi = [0.0; 3];
    }
    let center = [0.5 * (lo[0] + hi[0]), lo[1], 0.5 * (lo[2] + hi[2])];
    let radius = bones
        .iter()
        .flat_map(|b| [b.pivot, b.tip])
        .map(|p| ((p[0] - center[0]).powi(2) + (p[2] - center[2]).powi(2)).sqrt())
        .fold(0.0, f32::max);
    PlantDynamics {
        preset: "rigid_stems".into(),
        params: PlantRuntimeParams {
            drag_coefficient: 0.8,
            reconfiguration_exponent: -0.5,
            leaf_width_m: 0.04,
            alpha_max_rad: alpha_max_rad.max(1e-3),
            modulus_of_rupture_pa: 40.0e6,
            breakable: false,
        },
        total_mass_kg: bones.iter().map(|b| b.mass_kg).sum(),
        cylinder: PlantCylinder {
            base: center,
            radius,
            height: (hi[1] - lo[1]).max(0.0),
        },
        sample_points: vec![sample],
        modes: plant_modes,
        angle_shapes,
        displacement_shapes,
        wind_projections,
        residual: vec![[[0.0; 3]; 2]; nb],
        cluster_groups: ClusterGroupBounds::default(),
        binding: Vec::new(),
        bones,
    }
}

#[cfg(test)]
mod cull_tests {
    use super::*;

    /// A deterministic generator in [0, 1).
    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (*state >> 40) as f32 / (1u64 << 24) as f32
    }

    fn brute(bounds: &[(Vec3, f32)], point: Vec3, reach: f32) -> Vec<u32> {
        (0..bounds.len() as u32)
            .filter(|&i| {
                let (c, r) = bounds[i as usize];
                let limit = r + reach;
                c.distance_squared(point) <= limit * limit
            })
            .collect()
    }

    #[test]
    fn the_cull_finds_exactly_the_pushers_the_brute_force_test_keeps() {
        // Clustered walkers, pushers spread over 20 km (the grid coarsens), one pusher, none, and
        // plants placed on the exact reach boundary.
        let mut st = 7u64;
        let walkers: Vec<(Vec3, f32)> = (0..64)
            .map(|i| {
                (
                    Vec3::new(100.0, 0.9, 50.0 + i as f32),
                    0.32 + 0.01 * (i % 3) as f32,
                )
            })
            .collect();
        let spread: Vec<(Vec3, f32)> = (0..200)
            .map(|_| {
                (
                    Vec3::new(
                        20_000.0 * lcg(&mut st),
                        3.0 * lcg(&mut st),
                        20_000.0 * lcg(&mut st),
                    ),
                    2.0 * lcg(&mut st),
                )
            })
            .collect();
        let cases = [
            walkers,
            spread,
            vec![(Vec3::new(-5.0, 0.0, 7.0), 0.5)],
            Vec::new(),
        ];
        for bounds in &cases {
            let cull = PusherCull::new(bounds);
            assert_eq!(cull.len(), bounds.len());
            let mut found = 0usize;
            let mut out = Vec::new();
            let span = bounds.iter().fold(Vec3::ZERO, |m, (c, _)| m.max(c.abs())) + Vec3::splat(10.0);
            for k in 0..4000 {
                let reach = 0.5 + 2.0 * lcg(&mut st);
                let point = if k % 4 == 0 && !bounds.is_empty() {
                    // On the boundary of one pusher's reach.
                    let (c, r) = bounds[k % bounds.len()];
                    let a = std::f32::consts::TAU * lcg(&mut st);
                    c + Vec3::new(a.cos(), 0.0, a.sin()) * (r + reach)
                } else if k % 4 == 1 && !bounds.is_empty() {
                    let (c, _) = bounds[k % bounds.len()];
                    c + Vec3::new(lcg(&mut st) - 0.5, 0.0, lcg(&mut st) - 0.5) * 6.0
                } else {
                    Vec3::new(span.x * lcg(&mut st), 0.0, span.z * lcg(&mut st))
                };
                cull.near(point, reach, &mut out);
                let want = brute(bounds, point, reach);
                assert_eq!(out, want, "point {point:?}, reach {reach}");
                found += want.len();
            }
            if !bounds.is_empty() {
                assert!(found > 0, "the case finds near pushers");
            }
        }
    }

    #[test]
    fn ff_contact_impulse_scales_by_tick_and_caps_momentum() {
        let mut p = FoliagePusher {
            mass_kg: 70.0,
            velocity: Vec3::new(2.0, 0.0, 0.0),
            strength: 1.0,
            ..FoliagePusher::default()
        };
        let dt = 1.0 / 60.0;
        let j_heavy = contact_impulse(&p, 1000.0, dt);
        let want_heavy = 70.0 * 2.0 * (dt / MOMENTUM_DT_EFF_S);
        assert!(
            (j_heavy[0] - want_heavy).abs() < 1e-4 && j_heavy[1] == 0.0 && j_heavy[2] == 0.0,
            "heavy crown one-tick impulse must match m_p * v * dt / 0.25 ({want_heavy}), got {j_heavy:?}"
        );
        let j_mid = contact_impulse(&p, 20.0, dt);
        let want_mid = 20.0 * 2.0 * (dt / MOMENTUM_DT_EFF_S);
        assert!(
            (j_mid[0] - want_mid).abs() < 1e-4,
            "20 kg crown impulse must scale by dt / 0.25 ({want_mid}), got {j_mid:?}"
        );
        p.strength = 10.0;
        let j_capped = contact_impulse(&p, 20.0, dt);
        assert!(
            (j_capped[0] - want_heavy).abs() < 1e-4,
            "high strength must remain capped by momentum rule ({want_heavy}), got {j_capped:?}"
        );
    }
}
