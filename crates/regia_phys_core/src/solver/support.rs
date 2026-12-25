// SPDX-License-Identifier: MPL-2.0
//! Compressive contact reactions to gravity and applied forces (ADR-15554, ADR-15702, ADR-15730).

use super::{BODY_STATE_DYNAMIC, BodyState, StepContext};
use crate::body::{Body, NULL};
use crate::constants::{LINEAR_SLOP, TOI_RIGID_SEPARATION, TOI_RIGID_SEPARATION_LIMIT};
use crate::contact::Contact;
use crate::contact::sim::ManifoldPoint;
use crate::det_math::DetMath;
use crate::float::{det_max, det_max_f64, det_min, det_min_f64};
use crate::island::{AWAKE_SET, Island};
use crate::joint::{JointBody, JointContext, JointSet};
use crate::linalg::{Quaternion, Vec3};
use crate::world::World;

type Motion = [f64; 6];
type V3 = [f64; 3];

/// Islands with at most this many support rows use the skyline active-set direct solver.
const DENSE_ROWS: usize = 96;

/// Largest residual of a free row, and smallest residual that admits a bound row, at the optimum.
const SUPPORT_TOLERANCE: f64 = 2.0e-10;

/// Proximal weight of the direct face solve, relative to each row's diagonal.
const PROXIMAL: f64 = 1.0e-6;

/// Proximal refinement cap on intermediate active-set faces (rows still dropping).
const REFINE_INTER: usize = 16;

/// Proximal refinement cap on accepted active-set faces.
const REFINE_FINAL: usize = 32;

/// Residual ratio between refinement steps above which refinement stops.
const STAGNATION: f64 = 0.9;

/// Diagonal shift of the rest-position projection, relative to each row's diagonal.
const REST_SHIFT: f64 = 3.0e-5;

/// Gap (m) up to which a loaded point at rest keeps part of its reaction, so the micro-tilt of a
/// settled face does not drop its support. Unloaded points use the rounding bound of the gap alone.
/// Outside a stack the point also has to close its gap within the substep before it pushes, so a
/// light body does not come to rest above the surface.
const LOADED_GAP_FLOOR: f32 = 2.0e-4;

/// Relative speed (m/s) at which [`LOADED_GAP_FLOOR`] has faded out. A point that still moves is in a
/// collision, not at rest: its gap must close before it can carry a resting load.
const LOADED_GAP_SPEED: f32 = 0.1;

/// Symmetric matrix-free PGS sweeps for the velocity support of a stack, and the largest row
/// residual (m/s per substep) at which its reactions stay as they are. PGS stops next to the
/// previous reactions, so the load split over a face and the friction it feeds settle; solving the
/// rows exactly follows every micro-tilt and keeps a settled stack rocking.
const APPLY_PGS_SWEEPS: usize = 8;
const APPLY_KKT_TOL: f64 = 1.0e-4;

/// Most rows of a stack that tries PGS before the direct solve: six four-point faces on top of each
/// other. The sweeps a column needs grow with the square of its height, so in a taller one they
/// rarely finish and only add to the cost of the direct solve.
const APPLY_PGS_ROWS: usize = 24;

/// Net motion (m/s per substep, spin included at the body's extent) up to which a body is in static
/// balance: gravity, its support reactions and the stored friction cancel. While every body of a
/// stack is in balance, a row residual of the same size is accepted instead of [`APPLY_KKT_TOL`],
/// and each body gets exactly the motion its friction takes away. The stack therefore has no net
/// motion, and the residual cannot lift, turn or creep it.
const BALANCE_TOL: f64 = 1.0e-3;

/// KKT threshold and skip floor for incoming projection.
const INCOMING_TOL: f64 = 1.0e-4;
const INCOMING_THRESH: f64 = 3.0e-4;

/// Matrix-free PGS sweeps, depth ceiling, KKT threshold and skip floor for rest-position projection.
const REST_PGS_SWEEPS: usize = 8;
const REST_PGS_MAX: f64 = 1.5e-4;
const REST_TOL: f64 = 5.0e-5;
const REST_THRESH: f64 = 5.0e-5;

/// Fewest bodies of a stack: smaller islands always use the exact tolerances.
pub(crate) const STACK_MIN_BODIES: usize = 4;
/// Islands with at least this many contacts use intra-island parallel gather stages.
pub(crate) const GIANT_ISLAND_CONTACTS: usize = 2048;
/// Squared speed (m²/s²), spin included at the body's extent, above which an island is not held.
const HOLD_SPEED_SQ: f32 = 2.5e-5;
/// Ceiling (m/s) on the per-body speed at which a statically balanced stack island is captured to
/// rest; the active bound is `min(REST_CAPTURE_SPEED, mu_min * |g| * dt)` (ADR-15842).
const REST_CAPTURE_SPEED: f32 = 0.05;
const REST_CAPTURE_SPEED_SQ: f32 = REST_CAPTURE_SPEED * REST_CAPTURE_SPEED;

#[inline(always)]
fn v3(v: Vec3) -> V3 {
    [f64::from(v.x), f64::from(v.y), f64::from(v.z)]
}

#[inline(always)]
fn dot3(a: V3, b: V3) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[inline(always)]
fn cross3(a: V3, b: V3) -> V3 {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[inline(always)]
fn add_scaled(to: &mut V3, scale: f64, v: V3) {
    to[0] += scale * v[0];
    to[1] += scale * v[1];
    to[2] += scale * v[2];
}

/// `m * v` for the columns of `m`.
#[inline(always)]
fn mul3(m: &[V3; 3], v: V3) -> V3 {
    [
        m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2],
        m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2],
        m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2],
    ]
}

/// `free + support`, or zero where the sum is only the rounding of the cancelled terms.
#[inline(always)]
fn cancel(free: f64, support: f64, magnitude: f64) -> f32 {
    let v = free + support;
    if v.abs() <= 4.0 * f64::from(f32::EPSILON) * (free.abs() + magnitude) {
        0.0
    } else {
        v as f32
    }
}

#[inline(always)]
fn motion(linear: Vec3, angular: Vec3) -> Motion {
    [linear.x, linear.y, linear.z, angular.x, angular.y, angular.z].map(f64::from)
}

#[derive(Clone, Copy)]
pub(crate) struct ManifoldBlock {
    contact_id: u32,
    manifold_index: u8,
    row_start: u32,
    row_count: u8,
    idx_a: u32,
    idx_b: u32,
    normal: V3,
    resp_a_lin: V3,
    resp_b_lin: V3,
}

#[derive(Clone, Copy)]
pub(crate) struct PointRow {
    point_index: u8,
    ra_n: V3,
    rb_n: V3,
    resp_a_ang: V3,
    resp_b_ang: V3,
    rhs: f64,
    diagonal: f64,
    /// Reciprocal of the shifted diagonal, set by [`IslandScratch::run_matrix_free_pgs`].
    inv_diagonal: f64,
    compliance: f64,
    impulse: f64,
    sustained: f64,
    incoming: f64,
}

/// Wrenches on one body about its center of mass, and the motion per substep they leave it with.
#[derive(Clone, Copy, Default)]
struct HeldBody {
    free: V3,
    inv_mass: f64,
    inertia: [V3; 3],
    force: V3,
    torque: V3,
    /// Component-wise magnitudes summed into `force` and `torque`, for the rounding bound.
    force_mag: V3,
    torque_mag: V3,
    drag: V3,
    drag_torque: V3,
    linear: V3,
    angular: V3,
}

/// One manifold of a held island; its rows follow in `IslandScratch::held_rows`.
#[derive(Clone, Copy)]
struct HeldBlock {
    normal: V3,
    idx_a: u32,
    idx_b: u32,
    row_count: u32,
}

/// One supporting or possibly supporting point of a held island.
#[derive(Clone, Copy)]
struct HeldRow {
    ra: V3,
    rb: V3,
    /// Separating speed the support must not cancel.
    leaving: f64,
    loaded: bool,
}

/// Per-block gathered rows for an intra-island parallel giant-island support solve.
#[derive(Default)]
pub(crate) struct GiantRowChunk {
    blocks: Vec<ManifoldBlock>,
    rows: Vec<PointRow>,
    has_bouncing_or_speculative: bool,
}

/// Access to per-island contacts and per-body support outputs, abstracting serial vs parallel runs.
pub(crate) trait SupportTarget {
    fn contact(&self, id: usize) -> &Contact;
    fn contact_mut(&mut self, id: usize) -> &mut Contact;
    fn set_external(&mut self, local_index: usize, value: (Vec3, Vec3));
    fn set_initial_velocity(&mut self, local_index: usize, value: (Vec3, Vec3));
    fn set_correction(&mut self, local_index: usize, value: (Vec3, Vec3));
}

struct SerialTarget<'a> {
    contacts: &'a mut [Contact],
    external: &'a mut [Option<(Vec3, Vec3)>],
    initial_velocity: &'a mut Vec<Option<(Vec3, Vec3)>>,
    corrections: &'a mut Vec<(Vec3, Vec3)>,
    has_initial: &'a mut bool,
    has_corrections: &'a mut bool,
    initial_dirty: &'a mut bool,
    corrections_dirty: &'a mut bool,
}

impl SupportTarget for SerialTarget<'_> {
    #[inline(always)]
    fn contact(&self, id: usize) -> &Contact {
        &self.contacts[id]
    }

    #[inline(always)]
    fn contact_mut(&mut self, id: usize) -> &mut Contact {
        &mut self.contacts[id]
    }

    #[inline(always)]
    fn set_external(&mut self, local_index: usize, value: (Vec3, Vec3)) {
        self.external[local_index] = Some(value);
    }

    #[inline(always)]
    fn set_initial_velocity(&mut self, local_index: usize, value: (Vec3, Vec3)) {
        if !*self.has_initial {
            self.initial_velocity.clear();
            self.initial_velocity.resize(self.external.len(), None);
            *self.has_initial = true;
            *self.initial_dirty = true;
        }
        self.initial_velocity[local_index] = Some(value);
    }

    #[inline(always)]
    fn set_correction(&mut self, local_index: usize, value: (Vec3, Vec3)) {
        if !*self.has_corrections {
            self.corrections.clear();
            self.corrections
                .resize(self.external.len(), (Vec3::ZERO, Vec3::ZERO));
            *self.has_corrections = true;
            *self.corrections_dirty = true;
        }
        self.corrections[local_index] = value;
    }
}

/// Per-worker reusable scratch for solving one island's compressive support problem.
#[derive(Default)]
pub(crate) struct IslandScratch {
    held_bodies: Vec<HeldBody>,
    held_blocks: Vec<HeldBlock>,
    held_rows: Vec<HeldRow>,
    blocks: Vec<ManifoldBlock>,
    rows: Vec<PointRow>,
    vel_lin: Vec<V3>,
    vel_ang: Vec<V3>,
    pub(crate) free: Vec<Motion>,
    /// Motion without friction and extent of each body of a stack, for [`IslandScratch::balanced`].
    pub(crate) gravity: Vec<(Motion, f64)>,
    mag_lin: Vec<V3>,
    mag_ang: Vec<V3>,
    joint_states: Vec<BodyState>,
    // PCG fallback scratch (used when rows > DENSE_ROWS or a pivot fails)
    pcg_residual: Vec<f64>,
    pcg_direction: Vec<f64>,
    pcg_product: Vec<f64>,
    // Direct skyline solver scratch
    dense: Vec<f64>,
    row_first: Vec<usize>,
    row_last: Vec<usize>,
    dense_ready: bool,
    free_rows: Vec<bool>,
    active: Vec<usize>,
    face: Vec<f64>,
    face_first: Vec<usize>,
    face_last: Vec<usize>,
    factor: Vec<f64>,
    pivots: Vec<f64>,
    inv_pivots: Vec<f64>,
    factored: Vec<bool>,
    factor_ready: bool,
    factor_proximal: bool,
    had_singular_pivot: bool,
    /// The island is a stack at rest under gravity alone: see [`STACK_MIN_BODIES`].
    pub(crate) stack: bool,
    /// Whether the current island was captured to rest in [`IslandScratch::apply_support`].
    pub(crate) captured: bool,
    /// Whether any contact point of the current island was bouncing or TOI-speculative this step.
    has_bouncing_or_speculative: bool,
    shift: f64,
    iterate: Vec<f64>,
    correction: Vec<f64>,
    direction: Vec<f64>,
    entering: Vec<usize>,
    next_free: Vec<bool>,
}

/// World-level reusable support solver scratch and per-body outputs across steps.
#[derive(Default)]
pub(crate) struct Scratch {
    pub(crate) island: IslandScratch,
    pub(crate) worker_scratches: Vec<IslandScratch>,
    pub(crate) small_islands: Vec<i32>,
    pub(crate) giant_islands: Vec<i32>,
    pub(crate) giant_free_chunks: Vec<Vec<(u32, Motion)>>,
    pub(crate) giant_row_chunks: Vec<GiantRowChunk>,
    pub(crate) initial_velocity: Vec<Option<(Vec3, Vec3)>>,
    pub(crate) corrections: Vec<(Vec3, Vec3)>,
    pub(crate) external: Vec<Option<(Vec3, Vec3)>>,
    pub(crate) has_initial: bool,
    pub(crate) has_corrections: bool,
    pub(crate) initial_dirty: bool,
    pub(crate) corrections_dirty: bool,
    /// Non-state counter of islands served by [`IslandScratch::try_hold_support`] in the last step.
    pub(crate) held_islands: usize,
}

impl Scratch {
    pub(crate) fn body_state(&self, body: &Body) -> BodyState {
        Self::body_state_from(
            self.has_initial,
            &self.initial_velocity,
            self.has_corrections,
            &self.corrections,
            body,
        )
    }

    pub(crate) fn body_state_from(
        has_initial: bool,
        initial_velocity: &[Option<(Vec3, Vec3)>],
        has_corrections: bool,
        corrections: &[(Vec3, Vec3)],
        body: &Body,
    ) -> BodyState {
        let i = body.local_index as usize;
        let (v, w) = if has_initial {
            initial_velocity
                .get(i)
                .copied()
                .flatten()
                .unwrap_or((body.linear_velocity, body.angular_velocity))
        } else {
            (body.linear_velocity, body.angular_velocity)
        };
        let (dp, rotation) = if has_corrections {
            corrections.get(i).copied().unwrap_or((Vec3::ZERO, Vec3::ZERO))
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };
        BodyState {
            v,
            w,
            dp,
            dq: if rotation == Vec3::ZERO {
                Quaternion::IDENTITY
            } else {
                Quaternion::IDENTITY.integrate(rotation)
            },
            flags: if body.is_dynamic() { BODY_STATE_DYNAMIC } else { 0 },
            pad0: 0.0,
            pad1: 0.0,
        }
    }
}

impl IslandScratch {
    fn multiply_impulses_to_vel(&mut self) {
        self.vel_lin.fill([0.0; 3]);
        self.vel_ang.fill([0.0; 3]);
        for blk in &self.blocks {
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let mut sum_imp = 0.0;
            for r in &self.rows[start..end] {
                let x = r.impulse;
                if x != 0.0 {
                    sum_imp += x;
                    if ia != 0 {
                        self.vel_ang[ia][0] -= x * r.resp_a_ang[0];
                        self.vel_ang[ia][1] -= x * r.resp_a_ang[1];
                        self.vel_ang[ia][2] -= x * r.resp_a_ang[2];
                    }
                    if ib != 0 {
                        self.vel_ang[ib][0] += x * r.resp_b_ang[0];
                        self.vel_ang[ib][1] += x * r.resp_b_ang[1];
                        self.vel_ang[ib][2] += x * r.resp_b_ang[2];
                    }
                }
            }
            if sum_imp != 0.0 {
                if ia != 0 {
                    self.vel_lin[ia][0] -= sum_imp * blk.resp_a_lin[0];
                    self.vel_lin[ia][1] -= sum_imp * blk.resp_a_lin[1];
                    self.vel_lin[ia][2] -= sum_imp * blk.resp_a_lin[2];
                }
                if ib != 0 {
                    self.vel_lin[ib][0] += sum_imp * blk.resp_b_lin[0];
                    self.vel_lin[ib][1] += sum_imp * blk.resp_b_lin[1];
                    self.vel_lin[ib][2] += sum_imp * blk.resp_b_lin[2];
                }
            }
        }
    }

    fn multiply_vec(&mut self, use_dir: bool) {
        self.vel_lin.fill([0.0; 3]);
        self.vel_ang.fill([0.0; 3]);
        for blk in &self.blocks {
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let mut sum_x = 0.0;
            for i in start..end {
                let x = if use_dir {
                    self.pcg_direction[i]
                } else {
                    self.rows[i].impulse
                };
                if x != 0.0 {
                    let r = &self.rows[i];
                    sum_x += x;
                    if ia != 0 {
                        self.vel_ang[ia][0] -= x * r.resp_a_ang[0];
                        self.vel_ang[ia][1] -= x * r.resp_a_ang[1];
                        self.vel_ang[ia][2] -= x * r.resp_a_ang[2];
                    }
                    if ib != 0 {
                        self.vel_ang[ib][0] += x * r.resp_b_ang[0];
                        self.vel_ang[ib][1] += x * r.resp_b_ang[1];
                        self.vel_ang[ib][2] += x * r.resp_b_ang[2];
                    }
                }
            }
            if sum_x != 0.0 {
                if ia != 0 {
                    self.vel_lin[ia][0] -= sum_x * blk.resp_a_lin[0];
                    self.vel_lin[ia][1] -= sum_x * blk.resp_a_lin[1];
                    self.vel_lin[ia][2] -= sum_x * blk.resp_a_lin[2];
                }
                if ib != 0 {
                    self.vel_lin[ib][0] += sum_x * blk.resp_b_lin[0];
                    self.vel_lin[ib][1] += sum_x * blk.resp_b_lin[1];
                    self.vel_lin[ib][2] += sum_x * blk.resp_b_lin[2];
                }
            }
        }
        for blk in &self.blocks {
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let va_lin = self.vel_lin[ia];
            let vb_lin = self.vel_lin[ib];
            let vn_lin = dot3(
                blk.normal,
                [
                    vb_lin[0] - va_lin[0],
                    vb_lin[1] - va_lin[1],
                    vb_lin[2] - va_lin[2],
                ],
            );
            let wa = self.vel_ang[ia];
            let wb = self.vel_ang[ib];
            for i in start..end {
                let r = &self.rows[i];
                let x = if use_dir { self.pcg_direction[i] } else { r.impulse };
                self.pcg_product[i] = vn_lin + dot3(r.rb_n, wb) - dot3(r.ra_n, wa) + r.compliance * x;
            }
        }
    }

    /// O(n) warm-start segment scaling before dense assembly. Returns the largest KKT residual left.
    /// Leaves `self.vel_lin`/`self.vel_ang` synchronized with the scaled `r.impulse` values.
    fn scale_warm_start(&mut self, shift: f64) -> f64 {
        let any_nonzero = self.rows.iter().any(|r| r.impulse > 0.0);
        if !any_nonzero {
            self.vel_lin.fill([0.0; 3]);
            self.vel_ang.fill([0.0; 3]);
            let mut max_rhs = 0.0_f64;
            for r in &self.rows {
                max_rhs = det_max_f64(max_rhs, r.rhs);
            }
            return max_rhs;
        }
        self.multiply_impulses_to_vel();
        let mut curvature = 0.0;
        let mut driving = 0.0;
        for blk in &self.blocks {
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let va_lin = self.vel_lin[ia];
            let vb_lin = self.vel_lin[ib];
            let vn_lin = dot3(
                blk.normal,
                [
                    vb_lin[0] - va_lin[0],
                    vb_lin[1] - va_lin[1],
                    vb_lin[2] - va_lin[2],
                ],
            );
            let wa = self.vel_ang[ia];
            let wb = self.vel_ang[ib];
            for r in &self.rows[start..end] {
                let x = r.impulse;
                if x == 0.0 {
                    continue;
                }
                let ap =
                    vn_lin + dot3(r.rb_n, wb) - dot3(r.ra_n, wa) + (r.compliance + shift * r.diagonal) * x;
                curvature += x * ap;
                driving += x * r.rhs;
            }
        }
        let scale = if curvature > 0.0 {
            det_max_f64(0.0, det_min_f64(1.0, driving / curvature))
        } else {
            1.0
        };
        if scale != 1.0 {
            for r in &mut self.rows {
                r.impulse *= scale;
            }
            for v in &mut self.vel_lin {
                v[0] *= scale;
                v[1] *= scale;
                v[2] *= scale;
            }
            for v in &mut self.vel_ang {
                v[0] *= scale;
                v[1] *= scale;
                v[2] *= scale;
            }
        }
        let mut max_kkt = 0.0_f64;
        for blk in &self.blocks {
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let va_lin = self.vel_lin[ia];
            let vb_lin = self.vel_lin[ib];
            let vn_lin = dot3(
                blk.normal,
                [
                    vb_lin[0] - va_lin[0],
                    vb_lin[1] - va_lin[1],
                    vb_lin[2] - va_lin[2],
                ],
            );
            let wa = self.vel_ang[ia];
            let wb = self.vel_ang[ib];
            for r in &self.rows[start..end] {
                let ap = vn_lin + dot3(r.rb_n, wb) - dot3(r.ra_n, wa)
                    + (r.compliance + shift * r.diagonal) * r.impulse;
                let res = r.rhs - ap;
                let viol = if r.impulse > 0.0 {
                    res.abs()
                } else {
                    det_max_f64(0.0, res)
                };
                max_kkt = det_max_f64(max_kkt, viol);
            }
        }
        max_kkt
    }

    /// Symmetric matrix-free Projected Gauss-Seidel sweeps directly over `self.blocks` and
    /// `self.rows`, updating `self.vel_lin`/`self.vel_ang` incrementally in O(rows) per sweep.
    /// Returns `true` iff the exact KKT residual is at most `tol`.
    fn run_matrix_free_pgs(&mut self, shift: f64, sweeps: usize, tol: f64, vel_already_ready: bool) -> bool {
        if sweeps == 0 || self.rows.is_empty() {
            return false;
        }
        if !vel_already_ready {
            self.multiply_impulses_to_vel();
        }
        for r in &mut self.rows {
            let diag = r.diagonal + shift * r.diagonal;
            r.inv_diagonal = if diag > 0.0 { 1.0 / diag } else { 0.0 };
        }
        let nb = self.blocks.len();
        let mut converged = false;
        for sw in 0..sweeps {
            let mut max_kkt = 0.0_f64;
            let rev = (sw & 1) == 1;
            for step_bi in 0..nb {
                let bi = if rev { nb - 1 - step_bi } else { step_bi };
                let blk = &self.blocks[bi];
                let start = blk.row_start as usize;
                let end = start + blk.row_count as usize;
                let ia = blk.idx_a as usize;
                let ib = blk.idx_b as usize;
                let n = blk.normal;
                let rla = blk.resp_a_lin;
                let rlb = blk.resp_b_lin;
                let mut va_l = self.vel_lin[ia];
                let mut vb_l = self.vel_lin[ib];
                let mut va_a = self.vel_ang[ia];
                let mut vb_a = self.vel_ang[ib];
                for r in &mut self.rows[start..end] {
                    let reg = shift * r.diagonal;
                    let vn = dot3(n, [vb_l[0] - va_l[0], vb_l[1] - va_l[1], vb_l[2] - va_l[2]])
                        + dot3(r.rb_n, vb_a)
                        - dot3(r.ra_n, va_a)
                        + (r.compliance + reg) * r.impulse;
                    let res = r.rhs - vn;
                    let old = r.impulse;
                    let next = det_max_f64(0.0, old + res * r.inv_diagonal);
                    let delta = next - old;
                    if delta != 0.0 {
                        r.impulse = next;
                        if ia != 0 {
                            va_l[0] -= delta * rla[0];
                            va_l[1] -= delta * rla[1];
                            va_l[2] -= delta * rla[2];
                            va_a[0] -= delta * r.resp_a_ang[0];
                            va_a[1] -= delta * r.resp_a_ang[1];
                            va_a[2] -= delta * r.resp_a_ang[2];
                        }
                        if ib != 0 {
                            vb_l[0] += delta * rlb[0];
                            vb_l[1] += delta * rlb[1];
                            vb_l[2] += delta * rlb[2];
                            vb_a[0] += delta * r.resp_b_ang[0];
                            vb_a[1] += delta * r.resp_b_ang[1];
                            vb_a[2] += delta * r.resp_b_ang[2];
                        }
                    }
                    let viol = if old > 0.0 {
                        res.abs()
                    } else {
                        det_max_f64(0.0, res)
                    };
                    max_kkt = det_max_f64(max_kkt, viol);
                }
                if ia != 0 {
                    self.vel_lin[ia] = va_l;
                    self.vel_ang[ia] = va_a;
                }
                if ib != 0 {
                    self.vel_lin[ib] = vb_l;
                    self.vel_ang[ib] = vb_a;
                }
            }
            if max_kkt <= tol {
                converged = true;
                break;
            }
            if sw + 1 == sweeps && max_kkt <= 4.0 * tol {
                let mut post_kkt = 0.0_f64;
                for blk in &self.blocks {
                    let start = blk.row_start as usize;
                    let end = start + blk.row_count as usize;
                    let ia = blk.idx_a as usize;
                    let ib = blk.idx_b as usize;
                    let va_l = self.vel_lin[ia];
                    let vb_l = self.vel_lin[ib];
                    let vn_lin = dot3(
                        blk.normal,
                        [vb_l[0] - va_l[0], vb_l[1] - va_l[1], vb_l[2] - va_l[2]],
                    );
                    let va_a = self.vel_ang[ia];
                    let vb_a = self.vel_ang[ib];
                    for r in &self.rows[start..end] {
                        let ap = vn_lin + dot3(r.rb_n, vb_a) - dot3(r.ra_n, va_a)
                            + (r.compliance + shift * r.diagonal) * r.impulse;
                        let res = r.rhs - ap;
                        let viol = if r.impulse > 0.0 {
                            res.abs()
                        } else {
                            det_max_f64(0.0, res)
                        };
                        post_kkt = det_max_f64(post_kkt, viol);
                    }
                }
                converged = post_kkt <= tol;
            }
        }
        converged
    }

    /// Whether the projections try PGS before the direct solve: see [`APPLY_PGS_ROWS`].
    fn allow_pgs(&self) -> bool {
        self.stack && self.rows.len() <= APPLY_PGS_ROWS
    }

    /// Whether `free` (gravity and friction) and the reactions in `vel_lin`/`vel_ang` cancel on every
    /// body.
    fn balanced(&self) -> bool {
        self.gravity
            .iter()
            .zip(&self.free[1..])
            .zip(self.vel_lin[1..].iter().zip(&self.vel_ang[1..]))
            .all(|((&(_, extent), f), (l, w))| {
                in_balance(
                    [f[0] + l[0], f[1] + l[1], f[2] + l[2]],
                    [f[3] + w[0], f[4] + w[1], f[5] + w[2]],
                    extent,
                )
            })
    }

    fn project(&mut self, shift: f64, tol: f64, warm_already_scaled: bool, allow_bpp: bool) {
        if self.rows.is_empty() {
            return;
        }
        let allow_pgs_apply = !warm_already_scaled && self.allow_pgs();
        let (wide, tight) = if self.stack && !warm_already_scaled {
            (BALANCE_TOL, APPLY_KKT_TOL)
        } else {
            (tol, tol)
        };
        if !warm_already_scaled {
            let residual = self.scale_warm_start(shift);
            if residual <= tight || (residual <= wide && self.balanced()) {
                return;
            }
        }
        if allow_pgs_apply {
            for r in &mut self.rows {
                r.sustained = r.impulse;
            }
            if self.run_matrix_free_pgs(shift, APPLY_PGS_SWEEPS, wide, true)
                && (self.balanced() || self.run_matrix_free_pgs(shift, APPLY_PGS_SWEEPS, tight, true))
            {
                return;
            }
            for r in &mut self.rows {
                r.impulse = r.sustained;
            }
        }
        let need_proximal = shift == 0.0;
        if self.shift != shift || self.factor_proximal != need_proximal {
            self.shift = shift;
            self.factor_proximal = need_proximal;
            self.factor_ready = false;
        }
        if self.rows.len() <= DENSE_ROWS && self.project_skyline(tol, allow_bpp, need_proximal) {
            return;
        }
        self.project_iterative();
    }

    /// Block-sparse assembly of `J M⁻¹ Jᵀ + C` and per-row non-zero spans `[row_first..=row_last]`.
    fn assemble(&mut self) {
        let n = self.rows.len();
        self.dense.clear();
        self.dense.resize(n * n, 0.0);
        self.row_first.clear();
        self.row_first.extend(0..n);
        self.row_last.clear();
        self.row_last.extend(0..n);
        if self.face.len() < n * n {
            self.face.resize(n * n, 0.0);
            self.factor.resize(n * n, 0.0);
        }
        for buffer in [
            &mut self.pivots,
            &mut self.inv_pivots,
            &mut self.iterate,
            &mut self.correction,
            &mut self.direction,
        ] {
            buffer.clear();
            buffer.reserve(n);
        }
        for buffer in [
            &mut self.active,
            &mut self.entering,
            &mut self.face_first,
            &mut self.face_last,
        ] {
            buffer.clear();
            buffer.reserve(n);
        }
        for buffer in [&mut self.free_rows, &mut self.factored, &mut self.next_free] {
            buffer.clear();
            buffer.reserve(n);
        }
        let nb = self.blocks.len();
        for bi in 0..nb {
            let ba = &self.blocks[bi];
            let s_i = ba.row_start as usize;
            let e_i = s_i + ba.row_count as usize;
            for bj in bi..nb {
                let bb = &self.blocks[bj];
                let aa = ba.idx_a != 0 && ba.idx_a == bb.idx_a;
                let ab = ba.idx_a != 0 && ba.idx_a == bb.idx_b;
                let ba_m = ba.idx_b != 0 && ba.idx_b == bb.idx_a;
                let bb_m = ba.idx_b != 0 && ba.idx_b == bb.idx_b;
                if !(aa || ab || ba_m || bb_m) {
                    continue;
                }
                let mut lin_sum = 0.0;
                if aa {
                    lin_sum += 0.5 * (dot3(ba.normal, bb.resp_a_lin) + dot3(bb.normal, ba.resp_a_lin));
                }
                if ab {
                    lin_sum -= 0.5 * (dot3(ba.normal, bb.resp_b_lin) + dot3(bb.normal, ba.resp_a_lin));
                }
                if ba_m {
                    lin_sum -= 0.5 * (dot3(ba.normal, bb.resp_a_lin) + dot3(bb.normal, ba.resp_b_lin));
                }
                if bb_m {
                    lin_sum += 0.5 * (dot3(ba.normal, bb.resp_b_lin) + dot3(bb.normal, ba.resp_b_lin));
                }

                let s_j = bb.row_start as usize;
                let e_j = s_j + bb.row_count as usize;
                for i in s_i..e_i {
                    let ri = &self.rows[i];
                    let j_start = if bi == bj { i } else { s_j };
                    if self.row_last[i] < e_j - 1 {
                        self.row_last[i] = e_j - 1;
                    }
                    for j in j_start..e_j {
                        let rj = &self.rows[j];
                        let mut sum = lin_sum;
                        if aa {
                            sum += 0.5 * (dot3(ri.ra_n, rj.resp_a_ang) + dot3(rj.ra_n, ri.resp_a_ang));
                        }
                        if ab {
                            sum -= 0.5 * (dot3(ri.ra_n, rj.resp_b_ang) + dot3(rj.rb_n, ri.resp_a_ang));
                        }
                        if ba_m {
                            sum -= 0.5 * (dot3(ri.rb_n, rj.resp_a_ang) + dot3(rj.ra_n, ri.resp_b_ang));
                        }
                        if bb_m {
                            sum += 0.5 * (dot3(ri.rb_n, rj.resp_b_ang) + dot3(rj.rb_n, ri.resp_b_ang));
                        }
                        if i == j {
                            sum += ri.compliance;
                        }
                        self.dense[i * n + j] = sum;
                        self.dense[j * n + i] = sum;
                        if self.row_first[j] > i {
                            self.row_first[j] = i;
                        }
                    }
                }
            }
        }
        self.dense_ready = true;
    }

    /// Factor `A_FF (+ shift·D + proximal·D)` using row-oriented skyline LDLᵀ. Row `i` of the factor
    /// depends only on rows up to `i`, so the rows before the first one that entered or left the face
    /// since the last factorization are kept.
    fn ensure_factor(&mut self, proximal: bool) -> bool {
        if self.factor_ready && self.factored == self.free_rows {
            return true;
        }
        let n = self.rows.len();
        let same = if self.factor_ready {
            let same_rows = self
                .factored
                .iter()
                .zip(&self.free_rows)
                .take_while(|(a, b)| a == b);
            same_rows.filter(|&(_, &free)| free).count()
        } else {
            0
        };
        self.factor_ready = false;
        self.active.clear();
        // `face_index[i]` counts the free rows before row `i`.
        let mut face_index = [0_usize; DENSE_ROWS + 1];
        for (i, (&free, index)) in self.free_rows.iter().zip(&mut face_index).enumerate() {
            *index = self.active.len();
            if free {
                self.active.push(i);
            }
        }
        let m = self.active.len();
        face_index[n] = m;
        // `assemble` sized `face` and `factor`. Only the span of each row is read, and the loops
        // below write all of it, so they need no clearing.
        self.face_first.clear();
        self.face_first.resize(m, 0);
        self.face_last.clear();
        self.face_last.resize(m, 0);
        self.pivots.resize(m, 0.0);
        self.inv_pivots.resize(m, 0.0);

        let prox = if proximal { PROXIMAL } else { 0.0 };
        for fi in 0..m {
            let i = self.active[fi];
            let source = &self.dense[i * n..(i + 1) * n];
            let rf = self.row_first[i];
            let rl = self.row_last[i];
            let mut first = fi;
            let mut last = fi;
            let face_row = &mut self.face[fi * n..(fi + 1) * n];
            for fj in face_index[rf]..face_index[rl + 1] {
                let v = source[self.active[fj]];
                face_row[fj] = v;
                if v != 0.0 {
                    first = first.min(fj);
                    last = last.max(fj);
                }
            }
            face_row[fi] += self.shift * self.rows[i].diagonal;
            self.face_first[fi] = first;
            self.face_last[fi] = last;
        }

        // Row-oriented skyline LDLᵀ factorization (envelope property).
        let mut v_buf = [0.0_f64; DENSE_ROWS];
        self.had_singular_pivot = false;
        for i in 0..same {
            if self.pivots[i] < 1e-2 * self.rows[self.active[i]].diagonal {
                self.had_singular_pivot = true;
            }
        }
        for i in same..m {
            let s_i = self.face_first[i];
            let face_i = &self.face[i * n..(i + 1) * n];
            for j in s_i..i {
                let mut sum = face_i[j];
                let k_start = s_i.max(self.face_first[j]);
                let l_j = &self.factor[j * n..j * n + j];
                for k in k_start..j {
                    sum -= v_buf[k] * l_j[k];
                }
                v_buf[j] = sum;
                self.factor[i * n + j] = sum * self.inv_pivots[j];
            }
            let mut pivot = face_i[i] + prox * self.rows[self.active[i]].diagonal;
            let l_i = &self.factor[i * n..i * n + i];
            for j in s_i..i {
                pivot -= v_buf[j] * l_i[j];
            }
            if pivot.is_nan() || pivot <= 0.0 {
                return false;
            }
            if pivot < 1e-2 * self.rows[self.active[i]].diagonal {
                self.had_singular_pivot = true;
            }
            self.pivots[i] = pivot;
            self.inv_pivots[i] = 1.0 / pivot;
        }
        self.factored.clone_from(&self.free_rows);
        self.factor_ready = true;
        true
    }

    /// Solve `L D Lᵀ c = c` in place using the cached skyline factor.
    #[inline]
    fn skyline_solve_in_place(&mut self) {
        let n = self.rows.len();
        let m = self.active.len();
        for i in 0..m {
            let s_i = self.face_first[i];
            if s_i < i {
                let mut y = self.correction[i];
                let l_i = &self.factor[i * n + s_i..i * n + i];
                for (&l, &c) in l_i.iter().zip(&self.correction[s_i..i]) {
                    y -= l * c;
                }
                self.correction[i] = y;
            }
        }
        for (c, &inv_p) in self.correction.iter_mut().zip(&self.inv_pivots) {
            *c *= inv_p;
        }
        for k in (0..m).rev() {
            let xk = self.correction[k];
            let s_k = self.face_first[k];
            if s_k < k && xk != 0.0 {
                let l_k = &self.factor[k * n + s_k..k * n + k];
                for (c, &l) in self.correction[s_k..k].iter_mut().zip(l_k) {
                    *c -= l * xk;
                }
            }
        }
    }

    /// Direct one-step SPD solve on the active face (used for shifted systems).
    fn solve_free_direct(&mut self) -> bool {
        if !self.ensure_factor(false) {
            return false;
        }
        self.correction.clear();
        self.correction
            .extend(self.active.iter().map(|&i| self.rows[i].rhs));
        self.skyline_solve_in_place();
        self.direction.clear();
        self.direction.resize(self.rows.len(), 0.0);
        for (&i, &x) in self.active.iter().zip(&self.correction) {
            self.direction[i] = x;
        }
        true
    }

    /// Proximal refinement solve on the active face (for unshifted PSD `apply_support`/`incoming`).
    fn solve_free_proximal(&mut self, refine_limit: usize, tol: f64) -> bool {
        if !self.ensure_factor(true) {
            return false;
        }
        let n = self.rows.len();
        let m = self.active.len();
        if !self.factor_proximal || !self.had_singular_pivot {
            self.correction.clear();
            self.correction
                .extend(self.active.iter().map(|&i| self.rows[i].rhs));
            self.skyline_solve_in_place();
            self.direction.clear();
            self.direction.resize(self.rows.len(), 0.0);
            for (&i, &x) in self.active.iter().zip(&self.correction) {
                self.direction[i] = x;
            }
            return true;
        }
        self.iterate.clear();
        self.iterate
            .extend(self.active.iter().map(|&i| self.rows[i].impulse));
        self.correction.clear();
        self.correction.resize(m, 0.0);
        let mut steps = 0;
        let mut previous = f64::INFINITY;
        loop {
            for (c, &i) in self.correction.iter_mut().zip(&self.active) {
                *c = self.rows[i].rhs;
            }
            // The face is symmetric, so subtracting its columns in order is the row product with the
            // terms of every row in the same order.
            for (fj, &x) in self.iterate.iter().enumerate() {
                let s = self.face_first[fj];
                let e = self.face_last[fj] + 1;
                let column = &self.face[fj * n + s..fj * n + e];
                for (c, &a) in self.correction[s..e].iter_mut().zip(column) {
                    *c -= a * x;
                }
            }
            let mut worst = 0.0_f64;
            for &res in &self.correction {
                worst = det_max_f64(worst, res.abs());
            }
            if worst <= tol || worst > STAGNATION * previous || steps == refine_limit {
                break;
            }
            previous = worst;
            steps += 1;
            self.skyline_solve_in_place();
            for (x, &c) in self.iterate.iter_mut().zip(&self.correction) {
                *x += c;
            }
        }
        self.direction.clear();
        self.direction.resize(self.rows.len(), 0.0);
        for (&i, &x) in self.active.iter().zip(&self.iterate) {
            self.direction[i] = x;
        }
        true
    }

    /// Reuses `apply_support`'s cached skyline factor for `project_incoming_motion` when active
    /// impulses stay non-negative and inactive residuals remain within `tol`.
    fn try_reuse_factor_incoming(&mut self, tol: f64) -> bool {
        if !self.factor_ready || self.shift != 0.0 || self.active.is_empty() {
            return false;
        }
        let n = self.rows.len();
        if !self.had_singular_pivot {
            self.correction.clear();
            self.correction
                .extend(self.active.iter().map(|&i| self.rows[i].rhs));
            self.skyline_solve_in_place();
            if self.correction.iter().any(|&x| x < 0.0) {
                return false;
            }
            for (&i, &x) in self.active.iter().zip(&self.correction) {
                self.rows[i].impulse = x;
            }
        } else {
            if !self.solve_free_proximal(REFINE_FINAL, tol) {
                return false;
            }
            if self.active.iter().any(|&i| self.direction[i] < 0.0) {
                return false;
            }
            for &i in &self.active {
                self.rows[i].impulse = self.direction[i];
            }
        }
        if self.dense_ready {
            for i in 0..n {
                if self.factored[i] {
                    continue;
                }
                let rf = self.row_first[i];
                let rl = self.row_last[i] + 1;
                let row_a = &self.dense[i * n + rf..i * n + rl];
                let mut res = self.rows[i].rhs;
                for &j in &self.active {
                    if j >= rf && j < rl {
                        res -= row_a[j - rf] * self.rows[j].impulse;
                    }
                }
                if res > tol {
                    for r in &mut self.rows {
                        r.impulse = r.sustained;
                    }
                    return false;
                }
            }
        }
        true
    }

    /// Warm-started Projected Gauss-Seidel polish for small `project_rest_positions` right-hand
    /// sides using `apply_support`'s cached active face and verified against `REST_TOL`.
    fn try_fast_rest_gs(&mut self) -> bool {
        if !self.factor_ready || self.active.is_empty() {
            return false;
        }
        let n = self.rows.len();
        let m = self.active.len();
        self.correction.clear();
        self.correction.resize(m, 0.0);
        if !self.had_singular_pivot {
            self.correction.clear();
            self.correction
                .extend(self.active.iter().map(|&i| self.rows[i].rhs));
            self.skyline_solve_in_place();
            for x in &mut self.correction {
                if !x.is_finite() || *x < 0.0 {
                    *x = 0.0;
                }
            }
        }
        let sweeps = if !self.had_singular_pivot { 4 } else { 8 };
        for _ in 0..sweeps {
            for fi in 0..m {
                let i = self.active[fi];
                let s = self.face_first[fi];
                let e = self.face_last[fi] + 1;
                let face_row = &self.face[fi * n + s..fi * n + e];
                let reg = REST_SHIFT * self.rows[i].diagonal;
                let diag = self.face[fi * n + fi] + reg;
                if diag <= 0.0 {
                    continue;
                }
                let mut res = self.rows[i].rhs - reg * self.correction[fi];
                for (off, &a) in face_row.iter().enumerate() {
                    res -= a * self.correction[s + off];
                }
                self.correction[fi] = det_max_f64(0.0, self.correction[fi] + res / diag);
            }
        }
        for fi in 0..m {
            let i = self.active[fi];
            let s = self.face_first[fi];
            let e = self.face_last[fi] + 1;
            let face_row = &self.face[fi * n + s..fi * n + e];
            let reg = REST_SHIFT * self.rows[i].diagonal;
            let mut res = self.rows[i].rhs - reg * self.correction[fi];
            for (off, &a) in face_row.iter().enumerate() {
                res -= a * self.correction[s + off];
            }
            let viol = if self.correction[fi] > 0.0 {
                res.abs()
            } else {
                det_max_f64(0.0, res)
            };
            if viol > REST_TOL {
                return false;
            }
        }
        if self.dense_ready {
            for i in 0..n {
                if self.factored[i] || self.rows[i].rhs <= REST_TOL {
                    continue;
                }
                let rf = self.row_first[i];
                let rl = self.row_last[i] + 1;
                let row_a = &self.dense[i * n + rf..i * n + rl];
                let mut res = self.rows[i].rhs;
                for (&j, &x) in self.active.iter().zip(&self.correction) {
                    if j >= rf && j < rl {
                        res -= row_a[j - rf] * x;
                    }
                }
                if res > REST_TOL {
                    return false;
                }
            }
        }
        for r in &mut self.rows {
            r.impulse = 0.0;
        }
        for (&i, &x) in self.active.iter().zip(&self.correction) {
            self.rows[i].impulse = x;
        }
        true
    }

    fn project_skyline(&mut self, tol: f64, allow_bpp: bool, proximal: bool) -> bool {
        if !self.dense_ready {
            self.assemble();
        }
        let n = self.rows.len();

        // Block principal pivoting for strictly positive-definite shifted systems.
        if allow_bpp && !proximal {
            self.free_rows.clear();
            let any_warm = self.rows.iter().any(|r| r.impulse > 0.0);
            if any_warm {
                self.free_rows.extend(self.rows.iter().map(|r| r.impulse > 0.0));
            } else {
                self.free_rows.extend(self.rows.iter().map(|r| r.rhs > tol));
            }
            for _ in 0..2 {
                if !self.solve_free_direct() {
                    return false;
                }
                self.next_free.clear();
                self.next_free.resize(n, false);
                let mut changed = false;
                for i in 0..n {
                    if self.free_rows[i] {
                        let keep = self.direction[i] > 0.0;
                        self.next_free[i] = keep;
                        if !keep {
                            changed = true;
                        }
                    } else {
                        let mut res = self.rows[i].rhs;
                        let rf = self.row_first[i];
                        let rl = self.row_last[i] + 1;
                        let row_a = &self.dense[i * n + rf..i * n + rl];
                        for (off, &a) in row_a.iter().enumerate() {
                            let j = rf + off;
                            if self.free_rows[j] {
                                res -= a * self.direction[j];
                            }
                        }
                        let enter = res > tol;
                        self.next_free[i] = enter;
                        if enter {
                            changed = true;
                        }
                    }
                }
                if !changed {
                    for i in 0..n {
                        self.rows[i].impulse = if self.free_rows[i] { self.direction[i] } else { 0.0 };
                    }
                    return true;
                }
                core::mem::swap(&mut self.free_rows, &mut self.next_free);
            }
            for r in &mut self.rows {
                r.impulse = 0.0;
            }
        }

        // Guaranteed-monotone primal active-set solver.
        self.entering.clear();
        self.free_rows.clear();
        self.free_rows.extend(self.rows.iter().map(|r| r.impulse > 0.0));
        let mut single = false;
        for _ in 0..4 * n + 8 {
            let mut inner_ok = false;
            for _ in 0..=n {
                let ok = if proximal {
                    self.solve_free_proximal(REFINE_INTER, tol)
                } else {
                    self.solve_free_direct()
                };
                if !ok {
                    return false;
                }
                let mut step = 1.0;
                for (i, (r, &free)) in self.rows.iter().zip(&self.free_rows).enumerate() {
                    let dir = self.direction[i];
                    if free && dir <= 0.0 {
                        let ratio = if r.impulse <= 0.0 {
                            0.0
                        } else {
                            r.impulse / (r.impulse - dir)
                        };
                        step = det_min_f64(step, ratio);
                    }
                }
                if step >= 1.0 {
                    if proximal && self.had_singular_pivot && REFINE_INTER < REFINE_FINAL {
                        for (i, (r, &free)) in self.rows.iter_mut().zip(&self.free_rows).enumerate() {
                            if free {
                                r.impulse = self.direction[i];
                            }
                        }
                        if !self.solve_free_proximal(REFINE_FINAL - REFINE_INTER, tol) {
                            return false;
                        }
                        let mut step2 = 1.0;
                        for (i, (r, &free)) in self.rows.iter().zip(&self.free_rows).enumerate() {
                            let dir = self.direction[i];
                            if free && dir <= 0.0 {
                                let ratio = if r.impulse <= 0.0 {
                                    0.0
                                } else {
                                    r.impulse / (r.impulse - dir)
                                };
                                step2 = det_min_f64(step2, ratio);
                            }
                        }
                        if step2 < 1.0 {
                            for (i, (r, free)) in self.rows.iter_mut().zip(&mut self.free_rows).enumerate() {
                                if !*free {
                                    continue;
                                }
                                let dir = self.direction[i];
                                if dir <= 0.0 && (r.impulse <= 0.0 || step2 >= r.impulse / (r.impulse - dir))
                                {
                                    r.impulse = 0.0;
                                    *free = false;
                                } else {
                                    r.impulse += step2 * (dir - r.impulse);
                                }
                            }
                            continue;
                        }
                    }
                    for (i, (r, &free)) in self.rows.iter_mut().zip(&self.free_rows).enumerate() {
                        if free {
                            r.impulse = self.direction[i];
                        }
                    }
                    inner_ok = true;
                    break;
                }
                for (i, (r, free)) in self.rows.iter_mut().zip(&mut self.free_rows).enumerate() {
                    if !*free {
                        continue;
                    }
                    let dir = self.direction[i];
                    if dir <= 0.0 && (r.impulse <= 0.0 || step >= r.impulse / (r.impulse - dir)) {
                        r.impulse = 0.0;
                        *free = false;
                    } else {
                        r.impulse += step * (dir - r.impulse);
                    }
                }
            }
            if !inner_ok {
                return false;
            }
            if !self.entering.is_empty() && !self.entering.iter().any(|&i| self.free_rows[i]) {
                if single || self.entering.len() == 1 {
                    break;
                }
                single = true;
            }
            self.entering.clear();
            let mut worst = tol;
            let mut worst_row = usize::MAX;
            for i in 0..n {
                if self.free_rows[i] {
                    continue;
                }
                let mut residual = self.rows[i].rhs;
                let rf = self.row_first[i];
                let rl = self.row_last[i] + 1;
                let row_a = &self.dense[i * n + rf..i * n + rl];
                for (off, &a) in row_a.iter().enumerate() {
                    let j = rf + off;
                    if self.free_rows[j] {
                        residual -= a * self.rows[j].impulse;
                    }
                }
                if residual > tol {
                    if !single {
                        self.entering.push(i);
                    }
                    if residual > worst {
                        worst = residual;
                        worst_row = i;
                    }
                }
            }
            if worst_row == usize::MAX {
                break;
            }
            if single {
                self.entering.push(worst_row);
            }
            for &i in &self.entering {
                self.free_rows[i] = true;
            }
        }
        self.entering.clear();
        true
    }

    fn project_iterative(&mut self) {
        let n = self.rows.len();
        self.pcg_residual.clear();
        self.pcg_residual.resize(n, 0.0);
        self.pcg_direction.clear();
        self.pcg_direction.resize(n, 0.0);
        self.pcg_product.clear();
        self.pcg_product.resize(n, 0.0);
        self.multiply_vec(false);
        let mut curvature = 0.0;
        let mut driving = 0.0;
        for (r, &ap) in self.rows.iter().zip(&self.pcg_product) {
            curvature += r.impulse * ap;
            driving += r.impulse * r.rhs;
        }
        let scale = if curvature > 0.0 {
            det_max_f64(0.0, det_min_f64(1.0, driving / curvature))
        } else {
            1.0
        };
        for i in 0..n {
            self.rows[i].impulse *= scale;
            self.pcg_product[i] *= scale;
            self.pcg_residual[i] = self.rows[i].rhs - self.pcg_product[i];
            self.pcg_direction[i] = 0.0;
        }
        let mut last_norm = 0.0;
        for _ in 0..(6 * self.vel_lin.len()).clamp(96, 512) {
            let mut norm = 0.0;
            let mut max_residual = 0.0_f64;
            for (r, &res) in self.rows.iter().zip(&self.pcg_residual) {
                if r.impulse > 0.0 || res > 0.0 {
                    norm += res * res / r.diagonal;
                    max_residual = det_max_f64(max_residual, res.abs());
                }
            }
            if max_residual <= SUPPORT_TOLERANCE || norm <= 0.0 {
                break;
            }
            let beta = if last_norm > 0.0 { norm / last_norm } else { 0.0 };
            let mut slope = 0.0;
            for i in 0..n {
                let res = self.pcg_residual[i];
                let conjugate = res / self.rows[i].diagonal + beta * self.pcg_direction[i];
                let dir = if self.rows[i].impulse > 0.0 {
                    conjugate
                } else if res > 0.0 {
                    det_max_f64(0.0, conjugate)
                } else {
                    0.0
                };
                self.pcg_direction[i] = dir;
                slope += res * dir;
            }
            if slope <= 0.0 {
                if last_norm == 0.0 {
                    break;
                }
                last_norm = 0.0;
                continue;
            }
            self.multiply_vec(true);
            let mut curvature = 0.0;
            for (&d, &ap) in self.pcg_direction.iter().zip(&self.pcg_product) {
                curvature += d * ap;
            }
            if curvature <= 0.0 {
                break;
            }
            let full = slope / curvature;
            let mut step = full;
            for (r, &dir) in self.rows.iter().zip(&self.pcg_direction) {
                if dir < 0.0 {
                    step = det_min_f64(step, r.impulse / -dir);
                }
            }
            let mut changed = false;
            for i in 0..n {
                let free = self.rows[i].impulse > 0.0 || self.pcg_residual[i] > 0.0;
                let dir = self.pcg_direction[i];
                self.rows[i].impulse = if dir < 0.0 && step >= self.rows[i].impulse / -dir {
                    0.0
                } else {
                    self.rows[i].impulse + step * dir
                };
                self.pcg_residual[i] -= step * self.pcg_product[i];
                changed |= free != (self.rows[i].impulse > 0.0 || self.pcg_residual[i] > 0.0);
            }
            last_norm = if changed || step < full { 0.0 } else { norm };
        }
    }

    /// Keep the previous support reactions when they still solve this step's projections.
    ///
    /// The three projections of a stack accept a residual of [`APPLY_KKT_TOL`] (in balance
    /// [`BALANCE_TOL`]), [`INCOMING_THRESH`] and [`REST_THRESH`]. This pass evaluates the same row
    /// residuals for the stored reactions without assembling the rows: forces and moments are summed
    /// per manifold, one inertia product per body turns them into motion, and each point is checked
    /// against it. If all points pass, the reactions stay and only `external` is written. Only
    /// serialized contact and body state is read, so a restored world takes the same branch.
    fn try_hold_support(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) -> bool {
        self.held_bodies.clear();
        self.held_bodies.push(HeldBody::default());
        for &id in &island.bodies {
            let b = &bodies[id as usize];
            let spin = b.angular_velocity.length_squared() * b.max_extent.length_squared();
            let speed_sq = b.linear_velocity.length_squared() + spin;
            if b.had_time_of_impact
                || !b.motion_locks.is_empty()
                || speed_sq.is_nan()
                || speed_sq > HOLD_SPEED_SQ
            {
                return false;
            }
            let free = free_motion(b, ctx);
            let i = &b.inv_inertia_world;
            self.held_bodies.push(HeldBody {
                free: [free[0], free[1], free[2]],
                inv_mass: f64::from(b.inv_mass),
                inertia: [v3(i.cx), v3(i.cy), v3(i.cz)],
                ..HeldBody::default()
            });
        }

        self.held_blocks.clear();
        self.held_rows.clear();
        let margin = 0.5 * TOI_RIGID_SEPARATION;
        let mut raise_total = false;
        for link in &island.contacts {
            let a = &bodies[link.body_a as usize];
            let b = &bodies[link.body_b as usize];
            let (mass_a, _) = super::contact::contact_inverse_mass(a, b, a.set_index == AWAKE_SET);
            let (mass_b, _) = super::contact::contact_inverse_mass(b, a, b.set_index == AWAKE_SET);
            // A side that this contact cannot move must not be part of the balance at all.
            if (mass_a == 0.0) != (a.island_index == NULL) || (mass_b == 0.0) != (b.island_index == NULL) {
                return false;
            }
            let ia = (a.island_index + 1) as usize;
            let ib = (b.island_index + 1) as usize;
            let dv = b.linear_velocity - a.linear_velocity;
            let sim = &target.contact(link.contact_id as usize).sim;
            for m in sim.manifolds() {
                let n = m.normal;
                let vn_lin = dv.dot(n);
                let n_wa = n.cross(a.angular_velocity);
                let n_wb = n.cross(b.angular_velocity);
                let first_row = self.held_rows.len();
                let mut load = 0.0_f64;
                let mut arm_a = [0.0_f64; 3];
                let mut arm_b = [0.0_f64; 3];
                let mut mag_a = [0.0_f64; 3];
                let mut mag_b = [0.0_f64; 3];
                let mut centroid_a = Vec3::ZERO;
                let mut centroid_b = Vec3::ZERO;
                let mut centroid_weight = 0.0_f32;
                for p in m.points() {
                    let friction_weight = friction_weight(p.separation);
                    centroid_a += p.anchor_a.scale(friction_weight);
                    centroid_b += p.anchor_b.scale(friction_weight);
                    centroid_weight += friction_weight;

                    let support = p.support_impulse;
                    let separation = rest_separation(p.separation, p.triangle_index);
                    let loaded = support > 0.0;
                    if loaded {
                        // Beyond half the floor the reaction starts to fade out with the gap.
                        if separation > 0.5 * LOADED_GAP_FLOOR {
                            return false;
                        }
                        let excess = -separation - TOI_RIGID_SEPARATION;
                        if excess > 0.0
                            && f64::from(excess + margin * (excess / (margin + excess))) > REST_THRESH
                        {
                            return false;
                        }
                    } else if separation > 0.0 {
                        let floor = if p.normal_impulse > 0.0 {
                            LOADED_GAP_FLOOR
                        } else {
                            gap_rounding(a, b, p, n.abs())
                        };
                        if separation >= floor {
                            continue;
                        }
                    }
                    let vn = vn_lin + p.anchor_b.dot(n_wb) - p.anchor_a.dot(n_wa);
                    if loaded && f64::from(-vn) > INCOMING_THRESH {
                        return false;
                    }
                    raise_total |= p.normal_impulse < support;
                    let ra = v3(p.anchor_a);
                    let rb = v3(p.anchor_b);
                    if loaded {
                        let s = f64::from(support);
                        load += s;
                        add_scaled(&mut arm_a, s, ra);
                        add_scaled(&mut arm_b, s, rb);
                        add_scaled(&mut mag_a, s, ra.map(f64::abs));
                        add_scaled(&mut mag_b, s, rb.map(f64::abs));
                    }
                    self.held_rows.push(HeldRow {
                        ra,
                        rb,
                        leaving: f64::from(det_max(0.0, vn)),
                        loaded,
                    });
                }
                let normal = v3(n);
                let row_count = (self.held_rows.len() - first_row) as u32;
                if row_count > 0 {
                    self.held_blocks.push(HeldBlock {
                        normal,
                        idx_a: ia as u32,
                        idx_b: ib as u32,
                        row_count,
                    });
                }
                let drag = m.friction_impulse - n.scale(m.friction_impulse.dot(n));
                let mut spin = n.scale(m.twist_impulse);
                if sim.rolling_resistance > 0.0 {
                    spin += m.rolling_impulse;
                }
                let inv = if centroid_weight > 0.0 {
                    1.0 / centroid_weight
                } else {
                    0.0
                };
                let n_abs = normal.map(f64::abs);
                for (index, sign, arm, mag, centroid) in [
                    (ia, -1.0, arm_a, mag_a, centroid_a),
                    (ib, 1.0, arm_b, mag_b, centroid_b),
                ] {
                    if index == 0 {
                        continue;
                    }
                    let body = &mut self.held_bodies[index];
                    add_scaled(&mut body.force, sign * load, normal);
                    add_scaled(&mut body.torque, sign, cross3(arm, normal));
                    add_scaled(&mut body.force_mag, load, n_abs);
                    body.torque_mag[0] += mag[1] * n_abs[2] + mag[2] * n_abs[1];
                    body.torque_mag[1] += mag[2] * n_abs[0] + mag[0] * n_abs[2];
                    body.torque_mag[2] += mag[0] * n_abs[1] + mag[1] * n_abs[0];
                    add_scaled(&mut body.drag, sign, v3(drag));
                    add_scaled(
                        &mut body.drag_torque,
                        sign,
                        v3(centroid.scale(inv).cross(drag) + spin),
                    );
                }
            }
        }

        for body in &mut self.held_bodies[1..] {
            let mut force = body.force;
            add_scaled(&mut force, 1.0, body.drag);
            let mut torque = body.torque;
            add_scaled(&mut torque, 1.0, body.drag_torque);
            body.linear = body.free;
            add_scaled(&mut body.linear, body.inv_mass, force);
            body.angular = mul3(&body.inertia, torque);
        }
        let balanced = island
            .bodies
            .iter()
            .zip(&self.held_bodies[1..])
            .all(|(&id, body)| in_balance(body.linear, body.angular, largest_extent(&bodies[id as usize])));
        let tol = if balanced { BALANCE_TOL } else { APPLY_KKT_TOL };
        let mut rows = self.held_rows.iter();
        for block in &self.held_blocks {
            let a = &self.held_bodies[block.idx_a as usize];
            let b = &self.held_bodies[block.idx_b as usize];
            let n = block.normal;
            let vn_lin = dot3(
                n,
                [
                    b.linear[0] - a.linear[0],
                    b.linear[1] - a.linear[1],
                    b.linear[2] - a.linear[2],
                ],
            );
            let n_wa = cross3(n, a.angular);
            let n_wb = cross3(n, b.angular);
            for row in rows.by_ref().take(block.row_count as usize) {
                let residual = -(vn_lin + dot3(row.rb, n_wb) - dot3(row.ra, n_wa)) - row.leaving;
                if residual > tol || (row.loaded && residual < -tol) {
                    return false;
                }
            }
        }

        for (&id, body) in island.bodies.iter().zip(&self.held_bodies[1..]) {
            if body.force_mag == [0.0; 3] && body.torque_mag == [0.0; 3] {
                continue;
            }
            if balanced {
                let l = body.drag.map(|f| -(body.inv_mass * f));
                let w = mul3(&body.inertia, body.drag_torque).map(|t| -t);
                target.set_external(bodies[id as usize].local_index as usize, (to_vec3(l), to_vec3(w)));
                continue;
            }
            let spin = mul3(&body.inertia, body.torque);
            let spin_mag = mul3(&body.inertia.map(|c| c.map(f64::abs)), body.torque_mag);
            let linear = |k: usize| {
                cancel(
                    body.free[k],
                    body.inv_mass * body.force[k],
                    body.inv_mass * body.force_mag[k],
                )
            };
            let angular = |k: usize| cancel(0.0, spin[k], spin_mag[k]);
            target.set_external(
                bodies[id as usize].local_index as usize,
                (
                    Vec3::new(linear(0), linear(1), linear(2)),
                    Vec3::new(angular(0), angular(1), angular(2)),
                ),
            );
        }
        if raise_total {
            for link in &island.contacts {
                for m in target.contact_mut(link.contact_id as usize).sim.manifolds_mut() {
                    for p in &mut m.points[..m.point_count] {
                        p.normal_impulse = det_max(p.normal_impulse, p.support_impulse);
                    }
                }
            }
        }
        true
    }

    fn gather_free_motion(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &impl SupportTarget,
        ctx: &StepContext,
    ) {
        self.blocks.clear();
        self.rows.clear();
        self.dense_ready = false;
        self.factor_ready = false;
        let nb = island.bodies.len() + 1;
        self.vel_lin.resize(nb, [0.0; 3]);
        self.vel_ang.resize(nb, [0.0; 3]);
        self.free.clear();
        self.free.push([0.0; 6]);
        for &id in &island.bodies {
            let b = &bodies[id as usize];
            self.free.push(free_motion(b, ctx));
        }
        self.gravity.clear();
        if self.stack {
            self.gravity.extend(
                island
                    .bodies
                    .iter()
                    .zip(&self.free[1..])
                    .map(|(&id, free)| (*free, largest_extent(&bodies[id as usize]))),
            );
        }
        for link in &island.contacts {
            let contact = target.contact(link.contact_id as usize);
            gather_contact_free_deltas(link, bodies, contact, |idx, delta| {
                for (u, du) in self.free[idx as usize].iter_mut().zip(delta) {
                    *u += du;
                }
            });
        }
    }

    fn gather_joint_motion(
        &mut self,
        island: &Island,
        bodies: &[Body],
        joints: &JointSet,
        ctx: &StepContext,
        math: &dyn DetMath,
    ) {
        if island.joints.is_empty() {
            return;
        }
        self.joint_states.clear();
        self.joint_states.resize(island.bodies.len(), BodyState::IDENTITY);
        let jctx = JointContext {
            h: ctx.h,
            inv_h: ctx.inv_h,
            enable_warm_starting: true,
            math,
        };
        let joint_body = |id: i32| {
            let b = &bodies[id as usize];
            JointBody {
                transform: b.transform,
                center: b.center,
                local_center: b.local_center,
                inv_mass: if b.motion_locks.all_linear() {
                    0.0
                } else {
                    b.inv_mass
                },
                inv_inertia_world: b.inv_inertia_world,
                state_index: if b.set_index == AWAKE_SET {
                    b.island_index
                } else {
                    NULL
                },
            }
        };
        for link in &island.joints {
            if let Some(joint) = joints.joints[link.joint_id as usize].as_ref() {
                joint.preview_warm_start(
                    &joint_body(link.body_a),
                    &joint_body(link.body_b),
                    &jctx,
                    &mut self.joint_states,
                );
            }
        }
        for (free, state) in self.free.iter_mut().skip(1).zip(&self.joint_states) {
            for (u, du) in free.iter_mut().zip(motion(state.v, state.w)) {
                *u += du;
            }
        }
    }

    fn gather_contact_rows(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) {
        self.has_bouncing_or_speculative = false;
        let params = ContactRowParams::new(bodies, &self.free, self.stack, ctx);
        for link in &island.contacts {
            let cid = link.contact_id as usize;
            let contact = target.contact_mut(cid);
            gather_one_contact_rows(
                link,
                &params,
                contact,
                &mut self.blocks,
                &mut self.rows,
                &mut self.has_bouncing_or_speculative,
            );
        }
    }

    /// Capture a statically balanced, grounded, slow stack island to rest (ADR-15842).
    ///
    /// Coulomb friction stops any slide slower than `mu_min * |g| * dt` within a single step, so
    /// motion below `min(REST_CAPTURE_SPEED, mu_min * |g| * dt)` on a balanced grounded stack is
    /// solver noise rather than sustained motion. Guards prevent capture when the island lacks a
    /// positive grounded reaction, touches a moving non-dynamic body or conveyor, has a bouncing
    /// or TOI-speculative contact point, or has any body with TOI, motion locks, or higher speed.
    fn try_capture_rest(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) -> bool {
        if self.has_bouncing_or_speculative {
            return false;
        }
        let mut has_grounded_reaction = false;
        for blk in &self.blocks {
            let contact = target.contact(blk.contact_id as usize);
            let a = &bodies[contact.body_a() as usize];
            let b = &bodies[contact.body_b() as usize];
            if !a.is_dynamic() || !b.is_dynamic() {
                let start = blk.row_start as usize;
                let end = start + blk.row_count as usize;
                if self.rows[start..end].iter().any(|r| r.impulse > 0.0) {
                    has_grounded_reaction = true;
                    break;
                }
            }
        }
        if !has_grounded_reaction {
            return false;
        }
        let mut mu_min = f32::INFINITY;
        for link in &island.contacts {
            let contact = target.contact(link.contact_id as usize);
            if contact.sim.manifold_count == 0 {
                continue;
            }
            if contact.sim.tangent_velocity != Vec3::ZERO {
                return false;
            }
            let a = &bodies[link.body_a as usize];
            let b = &bodies[link.body_b as usize];
            if (!a.is_dynamic() && (a.linear_velocity != Vec3::ZERO || a.angular_velocity != Vec3::ZERO))
                || (!b.is_dynamic() && (b.linear_velocity != Vec3::ZERO || b.angular_velocity != Vec3::ZERO))
            {
                return false;
            }
            let friction = contact.sim.friction;
            if friction.is_nan() || friction <= 0.0 {
                return false;
            }
            mu_min = det_min(mu_min, friction);
        }
        if !mu_min.is_finite() {
            return false;
        }
        let gravity_sq = ctx.gravity.length_squared();
        if !gravity_sq.is_finite() || gravity_sq <= 0.0 {
            return false;
        }
        let friction_dt = mu_min * ctx.dt;
        let friction_stop_sq = (friction_dt * friction_dt) * gravity_sq;
        let capture_speed_sq = det_min(REST_CAPTURE_SPEED_SQ, friction_stop_sq);
        if !capture_speed_sq.is_finite() || capture_speed_sq <= 0.0 {
            return false;
        }
        let all_slow = island.bodies.iter().all(|&id| {
            let b = &bodies[id as usize];
            let spin = b.angular_velocity.length_squared() * b.max_extent.length_squared();
            let speed_sq = b.linear_velocity.length_squared() + spin;
            !b.had_time_of_impact && b.motion_locks.is_empty() && speed_sq <= capture_speed_sq
        });
        if !all_slow {
            return false;
        }
        for &id in &island.bodies {
            let b = &bodies[id as usize];
            target.set_initial_velocity(b.local_index as usize, (Vec3::ZERO, Vec3::ZERO));
        }
        true
    }

    fn apply_support(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) {
        self.captured = false;
        if self.rows.is_empty() {
            return;
        }
        self.project(0.0, SUPPORT_TOLERANCE, false, false);
        let nb = self.vel_lin.len();
        self.vel_lin.fill([0.0; 3]);
        self.vel_ang.fill([0.0; 3]);
        self.mag_lin.clear();
        self.mag_lin.resize(nb, [0.0; 3]);
        self.mag_ang.clear();
        self.mag_ang.resize(nb, [0.0; 3]);
        for blk in &self.blocks {
            let cid = blk.contact_id as usize;
            let mi = blk.manifold_index as usize;
            let ia = blk.idx_a as usize;
            let ib = blk.idx_b as usize;
            let m = target.contact_mut(cid).sim.manifold_mut(mi);
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            for r in &self.rows[start..end] {
                let p = &mut m.points[r.point_index as usize];
                let next = r.impulse as f32;
                let residual = det_max(0.0, p.normal_impulse - det_max(p.support_impulse, next));
                p.normal_impulse = residual + next;
                p.support_impulse = next;
                let n64 = f64::from(next);
                if n64 == 0.0 {
                    continue;
                }
                if ia != 0 {
                    for k in 0..3 {
                        let dvl = -blk.resp_a_lin[k] * n64;
                        self.vel_lin[ia][k] += dvl;
                        self.mag_lin[ia][k] += dvl.abs();
                        let dva = -r.resp_a_ang[k] * n64;
                        self.vel_ang[ia][k] += dva;
                        self.mag_ang[ia][k] += dva.abs();
                    }
                }
                if ib != 0 {
                    for k in 0..3 {
                        let dvl = blk.resp_b_lin[k] * n64;
                        self.vel_lin[ib][k] += dvl;
                        self.mag_lin[ib][k] += dvl.abs();
                        let dva = r.resp_b_ang[k] * n64;
                        self.vel_ang[ib][k] += dva;
                        self.mag_ang[ib][k] += dva.abs();
                    }
                }
            }
        }
        let balanced = self.stack && self.balanced();
        if balanced {
            self.captured = self.try_capture_rest(island, bodies, target, ctx);
        }
        for &id in &island.bodies {
            let body = &bodies[id as usize];
            let idx = body.island_index as usize + 1;
            let ml = self.mag_lin[idx];
            let ma = self.mag_ang[idx];
            if ml[0] == 0.0 && ml[1] == 0.0 && ml[2] == 0.0 && ma[0] == 0.0 && ma[1] == 0.0 && ma[2] == 0.0 {
                continue;
            }
            if balanced {
                let (g, f) = (self.gravity[idx - 1].0, self.free[idx]);
                target.set_external(
                    body.local_index as usize,
                    (
                        to_vec3([g[0] - f[0], g[1] - f[1], g[2] - f[2]]),
                        to_vec3([g[3] - f[3], g[4] - f[4], g[5] - f[5]]),
                    ),
                );
                continue;
            }
            let free = free_motion(body, ctx);
            let sl = self.vel_lin[idx];
            let sa = self.vel_ang[idx];
            target.set_external(
                body.local_index as usize,
                (
                    Vec3::new(
                        cancel(free[0], sl[0], ml[0]),
                        cancel(free[1], sl[1], ml[1]),
                        cancel(free[2], sl[2], ml[2]),
                    ),
                    Vec3::new(
                        cancel(free[3], sa[0], ma[0]),
                        cancel(free[4], sa[1], ma[1]),
                        cancel(free[5], sa[2], ma[2]),
                    ),
                ),
            );
        }
    }

    fn project_incoming_motion(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) {
        if self.rows.is_empty() {
            return;
        }
        let mut max_in = 0.0_f64;
        for row in &mut self.rows {
            row.sustained = row.impulse;
            if row.impulse > 0.0 && row.incoming < 0.0 {
                row.rhs -= row.incoming;
                max_in = det_max_f64(max_in, -row.incoming);
            }
        }
        let in_thresh = if self.stack { INCOMING_THRESH } else { 0.0 };
        let tol_in = if self.stack {
            INCOMING_TOL
        } else {
            SUPPORT_TOLERANCE
        };
        if max_in > in_thresh {
            if !self.try_reuse_factor_incoming(tol_in) {
                self.project(0.0, tol_in, true, false);
            }
            self.vel_lin.fill([0.0; 3]);
            self.vel_ang.fill([0.0; 3]);
            for blk in &self.blocks {
                let cid = blk.contact_id as usize;
                let mi = blk.manifold_index as usize;
                let ia = blk.idx_a as usize;
                let ib = blk.idx_b as usize;
                let m = target.contact_mut(cid).sim.manifold_mut(mi);
                let start = blk.row_start as usize;
                let end = start + blk.row_count as usize;
                let mut sum_delta = 0.0;
                for r in &mut self.rows[start..end] {
                    let share = det_min_f64(
                        1.0,
                        r.sustained * (r.diagonal - r.compliance) * f64::from(ctx.h)
                            / f64::from(TOI_RIGID_SEPARATION),
                    );
                    let delta = share * (r.impulse - r.sustained);
                    sum_delta += delta;
                    if ia != 0 {
                        for k in 0..3 {
                            self.vel_ang[ia][k] -= delta * r.resp_a_ang[k];
                        }
                    }
                    if ib != 0 {
                        for k in 0..3 {
                            self.vel_ang[ib][k] += delta * r.resp_b_ang[k];
                        }
                    }
                    let p = &mut m.points[r.point_index as usize];
                    p.normal_impulse =
                        p.support_impulse + (p.normal_impulse - p.support_impulse) * (1.0 - share as f32);
                    r.impulse = r.sustained;
                }
                if sum_delta != 0.0 {
                    if ia != 0 {
                        for k in 0..3 {
                            self.vel_lin[ia][k] -= sum_delta * blk.resp_a_lin[k];
                        }
                    }
                    if ib != 0 {
                        for k in 0..3 {
                            self.vel_lin[ib][k] += sum_delta * blk.resp_b_lin[k];
                        }
                    }
                }
            }
            for &id in &island.bodies {
                let body = &bodies[id as usize];
                let idx = body.island_index as usize + 1;
                let vl = self.vel_lin[idx];
                let va = self.vel_ang[idx];
                if vl[0] != 0.0
                    || vl[1] != 0.0
                    || vl[2] != 0.0
                    || va[0] != 0.0
                    || va[1] != 0.0
                    || va[2] != 0.0
                {
                    target.set_initial_velocity(
                        body.local_index as usize,
                        (
                            body.linear_velocity + Vec3::new(vl[0] as f32, vl[1] as f32, vl[2] as f32),
                            body.angular_velocity + Vec3::new(va[0] as f32, va[1] as f32, va[2] as f32),
                        ),
                    );
                }
            }
        }
    }

    fn project_rest_positions(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) {
        if self.rows.is_empty() {
            return;
        }
        let mut max_rhs = 0.0_f64;
        let max_step = ctx.dt * ctx.contact_speed;
        let margin = 0.5 * TOI_RIGID_SEPARATION;
        for blk in &self.blocks {
            let m = &target.contact(blk.contact_id as usize).sim.manifolds()[blk.manifold_index as usize];
            let start = blk.row_start as usize;
            let end = start + blk.row_count as usize;
            for r in &mut self.rows[start..end] {
                let p = &m.points[r.point_index as usize];
                let depth = -rest_separation(p.separation, p.triangle_index);
                let excess = depth - TOI_RIGID_SEPARATION;
                if excess <= 0.0 {
                    r.rhs = 0.0;
                    r.impulse = 0.0;
                    continue;
                }
                let fade = f64::from(det_min(1.0, det_max(0.0, 2.0 - depth / LINEAR_SLOP)));
                let travel = r.impulse * (r.diagonal - r.compliance) * f64::from(ctx.h);
                let load = det_min_f64(1.0, travel / f64::from(TOI_RIGID_SEPARATION));
                let gap = excess + margin * (excess / (margin + excess));
                r.rhs = fade * load * f64::from(det_min(max_step, gap));
                max_rhs = det_max_f64(max_rhs, r.rhs);
                r.impulse = 0.0;
            }
        }
        let rest_thresh = if self.stack { REST_THRESH } else { 0.0 };
        let tol_rest = if self.stack { REST_TOL } else { SUPPORT_TOLERANCE };
        if max_rhs > rest_thresh {
            let solved_fast = self.allow_pgs()
                && max_rhs <= REST_PGS_MAX
                && (self.try_fast_rest_gs()
                    || self.run_matrix_free_pgs(REST_SHIFT, REST_PGS_SWEEPS, tol_rest, false));
            if !solved_fast {
                for r in &mut self.rows {
                    r.impulse = 0.0;
                }
                self.project(REST_SHIFT, tol_rest, true, true);
            }
            self.multiply_impulses_to_vel();
            for &id in &island.bodies {
                let body = &bodies[id as usize];
                let idx = body.island_index as usize + 1;
                let vl = self.vel_lin[idx];
                let va = self.vel_ang[idx];
                target.set_correction(
                    body.local_index as usize,
                    (
                        Vec3::new(vl[0] as f32, vl[1] as f32, vl[2] as f32),
                        Vec3::new(va[0] as f32, va[1] as f32, va[2] as f32),
                    ),
                );
            }
        }
    }

    /// Solve one complete awake island's support reactions; returns `true` when served by hold.
    pub(crate) fn solve_island(
        &mut self,
        island: &Island,
        bodies: &[Body],
        joints: &JointSet,
        target: &mut impl SupportTarget,
        ctx: &StepContext,
        math: &dyn DetMath,
    ) -> bool {
        self.stack = island_is_stack(island, bodies);
        if self.stack && self.try_hold_support(island, bodies, target, ctx) {
            return true;
        }
        self.gather_free_motion(island, bodies, target, ctx);
        self.gather_joint_motion(island, bodies, joints, ctx, math);
        self.gather_contact_rows(island, bodies, target, ctx);
        self.apply_support(island, bodies, target, ctx);
        if !self.captured {
            self.project_incoming_motion(island, bodies, target, ctx);
        }
        self.project_rest_positions(island, bodies, target, ctx);
        false
    }

    /// Check hold path for a giant island before launching intra-island parallel gather stages.
    pub(crate) fn try_hold_giant(
        &mut self,
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) -> bool {
        self.stack = island_is_stack(island, bodies);
        self.stack && self.try_hold_support(island, bodies, target, ctx)
    }

    /// Prepare scratch buffers for parallel `gather_free_motion` on a giant island.
    pub(crate) fn begin_giant_free(&mut self, island: &Island) {
        self.blocks.clear();
        self.rows.clear();
        self.dense_ready = false;
        self.factor_ready = false;
        let nb = island.bodies.len() + 1;
        self.vel_lin.resize(nb, [0.0; 3]);
        self.vel_ang.resize(nb, [0.0; 3]);
        self.free.resize(nb, [0.0; 6]);
        self.free[0] = [0.0; 6];
        if self.stack {
            self.gravity.resize(island.bodies.len(), ([0.0; 6], 0.0));
        } else {
            self.gravity.clear();
        }
    }

    /// Parallel slice kernel: fill `free[1 + start..1 + end]` (and `gravity[start..end]` if stack).
    pub(crate) fn giant_free_bodies_range(
        island: &Island,
        bodies: &[Body],
        ctx: &StepContext,
        stack: bool,
        start: usize,
        free_out: &mut [Motion],
        gravity_out: &mut [(Motion, f64)],
    ) {
        let end = start + free_out.len();
        for (k, &id) in island.bodies[start..end].iter().enumerate() {
            let b = &bodies[id as usize];
            let fm = free_motion(b, ctx);
            free_out[k] = fm;
            if stack {
                gravity_out[k] = (fm, largest_extent(b));
            }
        }
    }

    /// Parallel slice kernel: collect stored-friction free-motion deltas for `island.contacts[start..end]`.
    pub(crate) fn giant_free_contacts_range(
        island: &Island,
        bodies: &[Body],
        contacts: &[Contact],
        start: usize,
        end: usize,
        out: &mut Vec<(u32, Motion)>,
    ) {
        out.clear();
        for link in &island.contacts[start..end] {
            let contact = &contacts[link.contact_id as usize];
            gather_contact_free_deltas(link, bodies, contact, |idx, delta| {
                out.push((idx, delta));
            });
        }
    }

    /// Deterministically fold per-block contact deltas in ascending order and add joint warm-start motion.
    pub(crate) fn finish_giant_free(
        &mut self,
        chunks: &[Vec<(u32, Motion)>],
        island: &Island,
        bodies: &[Body],
        joints: &JointSet,
        ctx: &StepContext,
        math: &dyn DetMath,
    ) {
        for chunk in chunks {
            for &(idx, delta) in chunk {
                for (u, du) in self.free[idx as usize].iter_mut().zip(delta) {
                    *u += du;
                }
            }
        }
        self.gather_joint_motion(island, bodies, joints, ctx, math);
    }

    /// Parallel slice kernel: gather contact rows for `island.contacts[start..end]` into a block chunk.
    pub(crate) fn giant_contact_rows_range(
        island: &Island,
        params: &ContactRowParams<'_>,
        range: core::ops::Range<usize>,
        target: &mut impl SupportTarget,
        out: &mut GiantRowChunk,
    ) {
        out.blocks.clear();
        out.rows.clear();
        out.has_bouncing_or_speculative = false;
        for link in &island.contacts[range] {
            let contact = target.contact_mut(link.contact_id as usize);
            gather_one_contact_rows(
                link,
                params,
                contact,
                &mut out.blocks,
                &mut out.rows,
                &mut out.has_bouncing_or_speculative,
            );
        }
    }

    /// Merge block row chunks in ascending order and solve support/incoming/rest projections.
    pub(crate) fn finish_giant_rows_and_solve(
        &mut self,
        chunks: &[GiantRowChunk],
        island: &Island,
        bodies: &[Body],
        target: &mut impl SupportTarget,
        ctx: &StepContext,
    ) {
        self.blocks.clear();
        self.rows.clear();
        self.has_bouncing_or_speculative = false;
        let total_blocks: usize = chunks.iter().map(|c| c.blocks.len()).sum();
        let total_rows: usize = chunks.iter().map(|c| c.rows.len()).sum();
        self.blocks.reserve(total_blocks);
        self.rows.reserve(total_rows);
        for chunk in chunks {
            self.has_bouncing_or_speculative |= chunk.has_bouncing_or_speculative;
            let row_offset = self.rows.len() as u32;
            self.rows.extend_from_slice(&chunk.rows);
            for &blk in &chunk.blocks {
                self.blocks.push(ManifoldBlock {
                    row_start: blk.row_start + row_offset,
                    ..blk
                });
            }
        }
        self.apply_support(island, bodies, target, ctx);
        if !self.captured {
            self.project_incoming_motion(island, bodies, target, ctx);
        }
        self.project_rest_positions(island, bodies, target, ctx);
    }
}

#[inline]
fn island_is_stack(island: &Island, bodies: &[Body]) -> bool {
    island.bodies.len() >= STACK_MIN_BODIES
        && island.joints.is_empty()
        && island.bodies.iter().all(|&id| {
            let b = &bodies[id as usize];
            b.force == Vec3::ZERO && b.torque == Vec3::ZERO
        })
}

#[inline]
fn gather_contact_free_deltas(
    link: &crate::island::ContactLink,
    bodies: &[Body],
    contact: &Contact,
    mut emit: impl FnMut(u32, Motion),
) {
    let a = &bodies[link.body_a as usize];
    let b = &bodies[link.body_b as usize];
    for m in contact.sim.manifolds() {
        if m.friction_impulse == Vec3::ZERO && m.twist_impulse == 0.0 && m.rolling_impulse == Vec3::ZERO {
            continue;
        }
        let t1 = m.normal.perp();
        let t2 = m.normal.cross(t1);
        let tangent = Vec3::blend2(m.friction_impulse.dot(t1), t1, m.friction_impulse.dot(t2), t2);
        let mut spin = m.normal.scale(m.twist_impulse);
        if contact.sim.rolling_resistance > 0.0 {
            spin += m.rolling_impulse;
        }
        let mut ra = Vec3::ZERO;
        let mut rb = Vec3::ZERO;
        let mut total = 0.0;
        for p in m.points() {
            let weight = friction_weight(p.separation);
            ra = crate::linalg::mul_add(ra, weight, p.anchor_a);
            rb = crate::linalg::mul_add(rb, weight, p.anchor_b);
            total += weight;
        }
        if total > 0.0 {
            let inv = 1.0 / total;
            ra = ra.scale(inv);
            rb = rb.scale(inv);
        }
        for (body, other, arm, sign) in [(a, b, ra, -1.0), (b, a, rb, 1.0)] {
            if body.island_index == NULL {
                continue;
            }
            let (mass, inertia) =
                super::contact::contact_inverse_mass(body, other, body.set_index == AWAKE_SET);
            let delta = motion(
                body.motion_locks.mask_linear(tangent.scale(sign * mass)),
                inertia.mul_v((arm.cross(tangent) + spin).scale(sign)),
            );
            emit((body.island_index + 1) as u32, delta);
        }
    }
}

/// Shared read-only parameters for gathering support contact rows.
pub(crate) struct ContactRowParams<'a> {
    bodies: &'a [Body],
    free: &'a [Motion],
    gap_rate: f32,
    inv_speed_limit_sq: f32,
    ctx: &'a StepContext,
}

impl<'a> ContactRowParams<'a> {
    pub(crate) fn new(bodies: &'a [Body], free: &'a [Motion], stack: bool, ctx: &'a StepContext) -> Self {
        let gap_rate = if stack { 0.0 } else { ctx.inv_h };
        let speed_limit = LINEAR_SLOP * ctx.inv_dt;
        Self {
            bodies,
            free,
            gap_rate,
            inv_speed_limit_sq: 1.0 / (speed_limit * speed_limit),
            ctx,
        }
    }
}

#[inline]
fn gather_one_contact_rows(
    link: &crate::island::ContactLink,
    params: &ContactRowParams<'_>,
    contact: &mut Contact,
    blocks: &mut Vec<ManifoldBlock>,
    rows: &mut Vec<PointRow>,
    has_bouncing_or_speculative: &mut bool,
) {
    let bodies = params.bodies;
    let free = params.free;
    let gap_rate = params.gap_rate;
    let inv_speed_limit_sq = params.inv_speed_limit_sq;
    let ctx = params.ctx;
    let cid = link.contact_id as usize;
    let a = &bodies[link.body_a as usize];
    let b = &bodies[link.body_b as usize];
    let awake_a = a.set_index == AWAKE_SET;
    let awake_b = b.set_index == AWAKE_SET;
    let (mass_a, inertia_a) = super::contact::contact_inverse_mass(a, b, awake_a);
    let (mass_b, inertia_b) = super::contact::contact_inverse_mass(b, a, awake_b);
    let idx_a = if mass_a == 0.0 || a.island_index == NULL {
        0
    } else {
        (a.island_index + 1) as u32
    };
    let idx_b = if mass_b == 0.0 || b.island_index == NULL {
        0
    } else {
        (b.island_index + 1) as u32
    };
    let free_a = free[(a.island_index + 1) as usize];
    let free_b = free[(b.island_index + 1) as usize];
    let dfree_lin = [
        free_b[0] - free_a[0],
        free_b[1] - free_a[1],
        free_b[2] - free_a[2],
    ];
    let free_a_ang = [free_a[3], free_a[4], free_a[5]];
    let free_b_ang = [free_b[3], free_b[4], free_b[5]];
    let w_diff_sq = (b.angular_velocity - a.angular_velocity).length_squared();
    let had_toi = (awake_a && a.had_time_of_impact) || (awake_b && b.had_time_of_impact);
    let restitution = contact.sim.restitution;
    let locks_a = !a.motion_locks.is_empty();
    let locks_b = !b.motion_locks.is_empty();
    for mi in 0..contact.sim.manifold_count {
        let m = contact.sim.manifold_mut(mi);
        let n = m.normal;
        let n64 = v3(n);
        let n_abs = n.abs();
        let resp_a_lin = if idx_a == 0 {
            [0.0; 3]
        } else {
            let s = n.scale(mass_a);
            v3(if locks_a { a.motion_locks.mask_linear(s) } else { s })
        };
        let resp_b_lin = if idx_b == 0 {
            [0.0; 3]
        } else {
            let s = n.scale(mass_b);
            v3(if locks_b { b.motion_locks.mask_linear(s) } else { s })
        };
        let k_lin = dot3(n64, resp_a_lin) + dot3(n64, resp_b_lin);
        let rhs_lin = -dot3(n64, dfree_lin);
        let row_start = rows.len() as u32;
        for (pi, p) in m.points[..m.point_count].iter_mut().enumerate() {
            let va = a.linear_velocity + a.angular_velocity.cross(p.anchor_a);
            let vb = b.linear_velocity + b.angular_velocity.cross(p.anchor_b);
            let relative = vb - va;
            let lever_sq = det_min(p.anchor_a.length_squared(), p.anchor_b.length_squared());
            let speed_sq = relative.length_squared() + w_diff_sq * lever_sq;
            let transition = det_min(1.0, speed_sq * inv_speed_limit_sq);
            let vn_rel = relative.dot(n);
            let bouncing = restitution > 0.0 && vn_rel < -ctx.restitution_threshold;
            let separation = rest_separation(p.separation, p.triangle_index);
            let gap_mix = if separation <= 0.0 {
                0.0
            } else {
                let rounding = gap_rounding(a, b, p, n_abs);
                let uncertainty = if p.normal_impulse > 0.0 || p.support_impulse > 0.0 {
                    det_max(rounding, loaded_gap_floor(speed_sq))
                } else {
                    rounding
                };
                if uncertainty > 0.0 {
                    det_min(1.0, det_max(0.0, 2.0 * separation / uncertainty - 1.0))
                } else {
                    1.0
                }
            };
            let speculative = had_toi && p.separation > TOI_RIGID_SEPARATION_LIMIT;
            *has_bouncing_or_speculative |= bouncing || speculative;
            let weight = if speculative || bouncing {
                0.0
            } else if gap_mix == 0.0 && transition == 0.0 {
                1.0
            } else {
                (1.0 - gap_mix * gap_mix * (3.0 - 2.0 * gap_mix))
                    * (1.0 - transition * transition * (3.0 - 2.0 * transition))
            };
            if weight <= 0.0 {
                p.normal_impulse = det_max(0.0, p.normal_impulse - p.support_impulse);
                p.support_impulse = 0.0;
                continue;
            }
            let ra_n_f = p.anchor_a.cross(n);
            let rb_n_f = p.anchor_b.cross(n);
            let ra_n = v3(ra_n_f);
            let rb_n = v3(rb_n_f);
            let resp_a_ang = if idx_a == 0 {
                [0.0; 3]
            } else {
                v3(inertia_a.mul_v(ra_n_f))
            };
            let resp_b_ang = if idx_b == 0 {
                [0.0; 3]
            } else {
                v3(inertia_b.mul_v(rb_n_f))
            };
            let d = k_lin + dot3(ra_n, resp_a_ang) + dot3(rb_n, resp_b_ang);
            if d <= 0.0 {
                p.normal_impulse = det_max(0.0, p.normal_impulse - p.support_impulse);
                p.support_impulse = 0.0;
                continue;
            }
            let compliance = if weight == 1.0 {
                d * 1.0e-12
            } else {
                d * (1.0 / f64::from(weight) - 1.0 + 1.0e-12)
            };
            let rhs = rhs_lin + dot3(ra_n, free_a_ang)
                - dot3(rb_n, free_b_ang)
                - f64::from(det_max(0.0, vn_rel + gap_rate * det_max(0.0, separation)));
            rows.push(PointRow {
                point_index: pi as u8,
                ra_n,
                rb_n,
                resp_a_ang,
                resp_b_ang,
                rhs,
                diagonal: d + compliance,
                inv_diagonal: 0.0,
                compliance,
                impulse: f64::from(p.support_impulse),
                sustained: 0.0,
                incoming: f64::from(det_min(0.0, vn_rel)),
            });
        }
        let row_count = (rows.len() - row_start as usize) as u8;
        if row_count > 0 {
            blocks.push(ManifoldBlock {
                contact_id: cid as u32,
                manifold_index: mi as u8,
                row_start,
                row_count,
                idx_a,
                idx_b,
                normal: n64,
                resp_a_lin,
                resp_b_lin,
            });
        }
    }
}

fn rest_separation(separation: f32, triangle_index: i32) -> f32 {
    if triangle_index == NULL {
        separation
    } else {
        separation + TOI_RIGID_SEPARATION
    }
}

/// Whether a body whose reactions leave it this net motion per substep is in static equilibrium.
#[inline]
fn in_balance(linear: V3, angular: V3, extent: f64) -> bool {
    linear.iter().all(|v| v.abs() <= BALANCE_TOL) && angular.iter().all(|w| w.abs() * extent <= BALANCE_TOL)
}

#[inline]
fn to_vec3(v: V3) -> Vec3 {
    Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32)
}

/// Largest half extent (m) of the body's bounds.
#[inline]
fn largest_extent(body: &Body) -> f64 {
    let e = body.max_extent;
    f64::from(det_max(e.x, det_max(e.y, e.z)))
}

/// Friction-centroid weight of a point, fading out beyond the speculative distance.
#[inline(always)]
fn friction_weight(separation: f32) -> f32 {
    det_min(
        1.0,
        det_max(
            crate::constants::MIN_FRICTION_WEIGHT,
            2.0 - separation * (1.0 / crate::constants::SPECULATIVE_DISTANCE),
        ),
    )
}

/// Rounding bound (m) of a separation computed from the body centers and anchors.
#[inline]
fn gap_rounding(a: &Body, b: &Body, p: &ManifoldPoint, n_abs: Vec3) -> f32 {
    let center_abs = a.center.abs() + b.center.abs();
    let magnitude = (center_abs + p.anchor_a.abs() + p.anchor_b.abs()).dot(n_abs);
    det_min(TOI_RIGID_SEPARATION, 2.0 * f32::EPSILON * magnitude)
}

/// [`LOADED_GAP_FLOOR`] for a point with squared relative speed `speed_sq`.
#[inline]
fn loaded_gap_floor(speed_sq: f32) -> f32 {
    let fade = det_min(1.0, speed_sq / (LOADED_GAP_SPEED * LOADED_GAP_SPEED));
    LOADED_GAP_FLOOR * (1.0 - fade)
}

#[inline]
fn free_motion(body: &Body, ctx: &StepContext) -> Motion {
    if !body.is_dynamic() {
        return [0.0; 6];
    }
    let dv = if body.force == Vec3::ZERO {
        ctx.gravity.scale(ctx.h * body.gravity_scale)
    } else {
        Vec3::blend2(
            ctx.h * body.inv_mass,
            body.force,
            ctx.h * body.gravity_scale,
            ctx.gravity,
        )
    };
    let dv = if body.motion_locks.any_linear() {
        body.motion_locks.mask_linear(dv)
    } else {
        dv
    };
    let dw = if body.torque == Vec3::ZERO {
        Vec3::ZERO
    } else {
        body.inv_inertia_world.mul_v(body.torque).scale(ctx.h)
    };
    motion(dv, dw)
}

#[inline]
pub(super) fn resolved_gap(separation: f32, impulse: f32, inverse_mass: f32, h: f32) -> f32 {
    if separation > 0.0 && impulse > 0.0 {
        det_max(0.0, separation - h * (inverse_mass * impulse))
    } else {
        separation
    }
}

pub(crate) fn prepare(
    world: &mut World,
    ctx: &StepContext,
    math: &dyn DetMath,
    hooked: bool,
    active_filter: Option<&[bool]>,
) {
    world.solver_scratch.support.external.clear();
    world.solver_scratch.support.has_initial = false;
    world.solver_scratch.support.has_corrections = false;
    world.solver_scratch.support.island.captured = false;
    world.solver_scratch.support.held_islands = 0;
    if ctx.contact_softness.bias_rate == 0.0 || !ctx.enable_warm_starting {
        return;
    }
    let _span = tracing::trace_span!("phys_core.support").entered();
    let mut scratch = core::mem::take(&mut world.solver_scratch.support);
    scratch
        .external
        .resize(world.sets[AWAKE_SET as usize].bodies.len(), None);
    let mut multipliers = core::mem::take(&mut world.schedule_scratch.island_multipliers);
    if !world.schedule.is_default() && !hooked {
        world.fill_island_multipliers(&mut multipliers);
    }
    for &island_id in &world.sets[AWAKE_SET as usize].islands {
        let island = &world.islands[island_id as usize];
        if island.contacts.is_empty() {
            continue;
        }
        if let Some(mask) = active_filter
            && !island.bodies.iter().all(|&b| {
                world.bodies[b as usize].body_type != crate::body::BodyType::Dynamic
                    || mask.get(b as usize).copied().unwrap_or(false)
            })
        {
            continue;
        }
        let ctx = if world.schedule.is_default() || hooked {
            *ctx
        } else {
            StepContext::with_substeps(
                world,
                ctx.dt,
                ctx.substeps
                    .saturating_mul(multipliers[island_id as usize].factor()),
                ctx.bullet_speed,
            )
        };
        let mut target = SerialTarget {
            contacts: &mut world.contacts,
            external: &mut scratch.external,
            initial_velocity: &mut scratch.initial_velocity,
            corrections: &mut scratch.corrections,
            has_initial: &mut scratch.has_initial,
            has_corrections: &mut scratch.has_corrections,
            initial_dirty: &mut scratch.initial_dirty,
            corrections_dirty: &mut scratch.corrections_dirty,
        };
        if scratch
            .island
            .solve_island(island, &world.bodies, &world.joints, &mut target, &ctx, math)
        {
            scratch.held_islands += 1;
        }
    }
    world.schedule_scratch.island_multipliers = multipliers;
    world.solver_scratch.support = scratch;
}

#[cfg(test)]
mod tests {
    use crate::hash::StateHash;
    use crate::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

    fn build_staggered_column(mode: Mode, height: usize) -> World {
        let mut world = World::new(WorldDef {
            mode,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        ground.material.friction = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");
        for y in 0..height {
            let shift = if y.is_multiple_of(2) { 0.0 } else { 0.25 };
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(shift, 1.0 + y as f32 * 1.5, shift),
                    shape,
                ))
                .expect("box");
        }
        world
    }

    #[test]
    fn staggered_columns_strict_equals_fast_and_snapshot_round_trips_bit_exact() {
        for height in [5, 8] {
            let mut strict = build_staggered_column(Mode::Strict, height);
            let mut fast = build_staggered_column(Mode::Fast, height);
            for step in 0..240 {
                strict.step(1.0 / 60.0);
                fast.step(1.0 / 60.0);
                assert_eq!(
                    strict.state_hash(),
                    fast.state_hash(),
                    "height={height} Strict != Fast at step {step}"
                );
            }
            // Mid-run snapshot restore must remain bit-exact: the held reactions come from serialized
            // state alone.
            let snap = strict.save_snapshot().expect("save");
            let mut restored = World::new(WorldDef::default());
            restored.restore_snapshot(&snap).expect("restore");
            for step in 240..360 {
                strict.step(1.0 / 60.0);
                restored.step(1.0 / 60.0);
                assert_eq!(
                    strict.state_hash(),
                    restored.state_hash(),
                    "height={height} snapshot divergence at step {step}"
                );
            }
        }
    }

    /// Every support reaction of the world, as bits.
    fn reactions(world: &World) -> Vec<u32> {
        world
            .contacts
            .iter()
            .flat_map(|c| c.sim.manifolds())
            .flat_map(|m| m.points())
            .map(|p| p.support_impulse.to_bits())
            .collect()
    }

    /// A settled stack must keep its reactions: a solver that picks a new load split every step feeds
    /// the friction rows a new torque and the stack never comes to rest.
    #[test]
    fn settled_column_holds_its_reactions() {
        for (height, settle_steps) in [(5, 300), (8, 300)] {
            let mut world = build_staggered_column(Mode::Strict, height);
            for _ in 0..settle_steps {
                world.step(1.0 / 60.0);
            }
            let before = reactions(&world);
            assert!(
                before.iter().any(|&bits| bits != 0),
                "height={height}: no support"
            );
            for step in 0..60 {
                world.step(1.0 / 60.0);
                assert_eq!(before, reactions(&world), "height={height} step {step}");
            }
        }
    }

    #[test]
    fn staggered_eight_box_grid_holds_and_settles_within_three_hundred_steps() {
        const NX: usize = 6;
        const NY: usize = 8;
        const NZ: usize = 6;
        const COLS: usize = NX * NZ;
        let pitch = 1.5f32;
        let half_x = NX as f32 * pitch * 0.5;
        let half_z = NZ as f32 * pitch * 0.5;
        let plate_half = crate::float::det_max(half_x, half_z) + 20.0;

        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(plate_half, 0.5, plate_half));
        ground.material.friction = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");

        let mut tops = Vec::with_capacity(COLS);
        for y in 0..NY {
            let shift = if y.is_multiple_of(2) { 0.0 } else { 0.25 };
            for z in 0..NZ {
                for x in 0..NX {
                    let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
                    shape.material.friction = 0.6;
                    let id = world
                        .create_body(&BodyDef::new(
                            BodyType::Dynamic,
                            Vec3::new(
                                x as f32 * pitch - half_x + shift,
                                1.0 + y as f32 * pitch,
                                z as f32 * pitch - half_z + shift,
                            ),
                            shape,
                        ))
                        .expect("box");
                    if y + 1 == NY {
                        tops.push(id);
                    }
                }
            }
        }

        for _ in 0..240 {
            world.step(1.0 / 60.0);
        }
        let held = world.last_solve_stats().held_islands;
        assert!(
            held * 100 >= COLS * 95,
            "expected >= 95% held islands at step 240, got {held}/{COLS}"
        );

        for _ in 240..300 {
            world.step(1.0 / 60.0);
        }
        for (i, &id) in tops.iter().enumerate() {
            let v = world.linear_velocity(id);
            let w = world.angular_velocity(id);
            let speed_sq = v.length_squared() + w.length_squared() * (0.5 * 0.5 * 3.0);
            assert!(
                speed_sq < 1.0e-6,
                "column {i} top box speed_sq={speed_sq} >= 1e-6 (1 mm/s) at step 300"
            );
        }
    }

    #[test]
    fn overhanging_column_past_balance_still_topples() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        ground.material.friction = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");

        let mut top = None;
        for y in 0..5 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            let x = if y == 4 { 0.65 } else { 0.0 };
            let id = world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.5 + y as f32, 0.0),
                    shape,
                ))
                .expect("box");
            top = Some(id);
        }
        let top = top.expect("top box");
        for _ in 0..180 {
            world.step(1.0 / 60.0);
        }
        assert!(
            world.position(top).y < 2.0,
            "overhanging top box failed to topple: y={}",
            world.position(top).y
        );
    }

    #[test]
    fn stack_on_moving_kinematic_platform_keeps_platform_velocity() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let platform_v = Vec3::new(0.03, 0.0, 0.0);
        let mut plat_shape = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        plat_shape.material.friction = 0.8;
        let mut plat_def = BodyDef::new(BodyType::Kinematic, Vec3::new(0.0, -0.5, 0.0), plat_shape);
        plat_def.linear_velocity = platform_v;
        world.create_body(&plat_def).expect("platform");

        let mut boxes = Vec::new();
        for y in 0..5 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, 0.5 + y as f32, 0.0), shape);
            def.linear_velocity = platform_v;
            boxes.push(world.create_body(&def).expect("box"));
        }

        for _ in 0..180 {
            world.step(1.0 / 60.0);
        }
        for (i, &id) in boxes.iter().enumerate() {
            let v = world.linear_velocity(id);
            assert!(
                (v.x - platform_v.x).abs() < 0.005,
                "box {i} lost kinematic platform velocity: vx={} expected ~{}",
                v.x,
                platform_v.x
            );
            assert!(
                world.position(id).x > 0.07,
                "box {i} failed to ride platform: x={}",
                world.position(id).x
            );
        }
    }

    #[test]
    fn stack_on_conveyor_keeps_moving() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut belt = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        belt.material.friction = 0.8;
        belt.material.tangent_velocity = Vec3::new(0.03, 0.0, 0.0);
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), belt))
            .expect("conveyor");

        let mut boxes = Vec::new();
        for y in 0..5 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            boxes.push(
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(0.0, 0.5 + y as f32, 0.0),
                        shape,
                    ))
                    .expect("box"),
            );
        }

        for _ in 0..180 {
            world.step(1.0 / 60.0);
        }
        let bottom = boxes[0];
        assert!(
            world.position(bottom).x.abs() > 0.03,
            "stack stalled on conveyor: x={} vx={}",
            world.position(bottom).x,
            world.linear_velocity(bottom).x
        );
    }

    #[test]
    fn zero_gravity_drifting_cluster_keeps_drifting() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let drift = Vec3::new(0.01, 0.0, 0.0);
        let mut boxes = Vec::new();
        for y in 0..4 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(0.0, y as f32 * 0.999, 0.0), shape);
            def.linear_velocity = drift;
            boxes.push(world.create_body(&def).expect("box"));
        }

        for _ in 0..120 {
            world.step(1.0 / 60.0);
        }
        for (i, &id) in boxes.iter().enumerate() {
            assert!(
                world.linear_velocity(id).x > 0.009,
                "zero-g box {i} stopped drifting: vx={}",
                world.linear_velocity(id).x
            );
            assert!(
                world.position(id).x > 0.018,
                "zero-g box {i} displacement too small: x={}",
                world.position(id).x
            );
        }
    }

    #[test]
    fn rest_capture_never_raises_kinetic_energy() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        ground.material.friction = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");

        let mut boxes = Vec::new();
        for y in 0..5usize {
            let shift = if y.is_multiple_of(2) { 0.0 } else { 0.25 };
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            boxes.push(
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(shift, 1.0 + y as f32 * 1.5, shift),
                        shape,
                    ))
                    .expect("box"),
            );
        }

        let island_ke = |w: &World| -> f64 {
            boxes
                .iter()
                .map(|&id| {
                    let v = w.linear_velocity(id);
                    let ang = w.angular_velocity(id);
                    let iw = w.world_inertia(id).mul_v(ang);
                    0.5 * f64::from(w.mass(id)) * f64::from(v.dot(v)) + 0.5 * f64::from(ang.dot(iw))
                })
                .sum()
        };

        let mut saw_capture_step = false;
        for step in 0..300 {
            let ke_before = island_ke(&world);
            world.step(1.0 / 60.0);
            let ke_after = island_ke(&world);
            if world.solver_scratch.support.island.captured {
                saw_capture_step = true;
                assert!(
                    ke_after <= ke_before + 1.0e-12,
                    "step {step}: capture raised kinetic energy {ke_before} -> {ke_after}"
                );
            }
        }
        assert!(saw_capture_step, "expected rest capture to fire within 300 steps");
    }

    #[test]
    fn public_velocity_write_below_and_above_capture_bound() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        ground.material.friction = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");

        let mut top = None;
        for y in 0..5usize {
            let shift = if y.is_multiple_of(2) { 0.0 } else { 0.25 };
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            top = Some(
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(shift, 1.0 + y as f32 * 1.5, shift),
                        shape,
                    ))
                    .expect("box"),
            );
        }
        let top = top.expect("top box");
        for _ in 0..240 {
            world.step(1.0 / 60.0);
        }
        assert_eq!(world.last_solve_stats().held_islands, 1);

        // Below `min(REST_CAPTURE_SPEED, mu_min * |g| * dt)` = 0.05 m/s: Coulomb friction would
        // arrest the slide within one step, and rest capture absorbs it cleanly.
        world.set_linear_velocity(top, Vec3::new(0.02, 0.0, 0.0));
        for _ in 0..2 {
            world.step(1.0 / 60.0);
        }
        assert!(
            world.linear_velocity(top).length() < 1.0e-3,
            "sub-bound nudge was not absorbed: {:?}",
            world.linear_velocity(top)
        );

        // Above the capture bound: breaks out of rest capture and moves.
        let x_before = world.position(top).x;
        world.set_linear_velocity(top, Vec3::new(0.5, 0.0, 0.0));
        for _ in 0..4 {
            world.step(1.0 / 60.0);
        }
        assert!(
            world.linear_velocity(top).x > 0.1 && (world.position(top).x - x_before) > 0.005,
            "super-bound velocity did not move top box: vx={} dx={}",
            world.linear_velocity(top).x,
            world.position(top).x - x_before
        );
    }

    #[test]
    fn bouncing_contact_blocks_rest_capture() {
        let mut world = World::new(WorldDef {
            mode: Mode::Strict,
            enable_sleep: false,
            restitution_threshold: 0.01,
            ..WorldDef::default()
        });
        let mut ground = ShapeDef::new(Shape::cuboid(20.0, 0.5, 20.0));
        ground.material.friction = 0.8;
        ground.material.restitution = 0.0;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, -0.5, 0.0), ground))
            .expect("ground");

        let mut top = None;
        for y in 0..5usize {
            let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            shape.material.friction = 0.6;
            shape.material.restitution = 0.0;
            top = Some(
                world
                    .create_body(&BodyDef::new(
                        BodyType::Dynamic,
                        Vec3::new(0.0, 0.5 + y as f32, 0.0),
                        shape,
                    ))
                    .expect("box"),
            );
        }
        let top = top.expect("top box");

        // Static bouncy wall touching the top box's +X face; vertical contacts stay non-bouncing
        // so the column remains statically balanced while the wall contact triggers restitution.
        let mut wall = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        wall.material.friction = 0.6;
        wall.material.restitution = 0.8;
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::new(1.0, 4.5, 0.0), wall))
            .expect("wall");

        for _ in 0..60 {
            world.step(1.0 / 60.0);
        }
        assert_eq!(world.last_solve_stats().held_islands, 1);

        // Nudge below REST_CAPTURE_SPEED (0.05 m/s) and above restitution_threshold (0.01 m/s).
        world.set_linear_velocity(top, Vec3::new(0.025, 0.0, 0.0));
        world.step(1.0 / 60.0);
        assert!(
            world.solver_scratch.support.island.has_bouncing_or_speculative,
            "expected bouncy wall contact to set has_bouncing_or_speculative"
        );
        assert!(
            !world.solver_scratch.support.island.captured,
            "bouncing contact must block rest capture"
        );
    }
}
