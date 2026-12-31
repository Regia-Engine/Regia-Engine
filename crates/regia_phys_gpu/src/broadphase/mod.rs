// SPDX-License-Identifier: MPL-2.0
//! Tier-1 GPU LBVH broadphase and static BVH upload (spec 146 § 3, § 4 item 2, § 10; ADR-15690).
//!
//! Reimplements the 30-bit Morton + Karras 2012 binary radix tree + level-by-level refit + pair
//! traversal directly over [`crate::layout::SoaHostBuffers`] and `GpuBodyBuffers` with a
//! direct-dispatched 4-bit LSD radix sort, plus on-edit static BVH upload from
//! `regia_phys_core::World`.

#[cfg(feature = "experimental_gpu_physics")]
pub mod gpu;
pub mod oracle;
pub mod static_bvh;

use crate::error::GpuPhysicsError;

/// Names of the five broadphase stages, matching [`BroadphaseStageTimes::ms`].
pub const BROADPHASE_STAGE_NAMES: [&str; 5] = ["morton", "sort", "build", "refit", "pairs"];

/// Default level-by-level refit round budget (one tree level per compute dispatch).
pub const DEFAULT_REFIT_ROUNDS: u32 = 64;

/// Fixed private DFS traversal stack depth in the broadphase shaders. Overflow sets
/// [`FLAG_STACK_OVERFLOW`]; do not silently enlarge.
pub const TRAVERSAL_STACK_DEPTH: u32 = 128;

/// Bit encoding a leaf child in the Karras 2012 LBVH node array.
pub const LEAF_BIT: i32 = 0x4000_0000;

/// Broadphase flag bit 0: traversal exceeded the fixed 128-entry stack.
pub const FLAG_STACK_OVERFLOW: u32 = 1 << 0;
/// Broadphase flag bit 1: dynamic or static pair output exceeded its capacity (`16 * N`, min `64`).
pub const FLAG_PAIR_OVERFLOW: u32 = 1 << 1;
/// Broadphase flag bit 2: LBVH root ready flag remained `0` after the configured refit level budget.
pub const FLAG_REFIT_INCOMPLETE: u32 = 1 << 2;

/// Static proxy kind code for a world-space triangle from a static mesh or heightfield.
pub const STATIC_PROXY_TRIANGLE: u32 = 0;
/// Static proxy kind code for a static solid body (`Sphere`, `Capsule`, `Hull`, or `HalfSpace`).
pub const STATIC_PROXY_BODY: u32 = 1;

/// Byte stride of [`static_bvh::GpuStaticBvhNode`].
pub const STATIC_NODE_STRIDE: usize = 32;
/// Byte stride of [`static_bvh::GpuStaticProxy`].
pub const STATIC_PROXY_STRIDE: usize = 48;
/// Byte stride of [`static_bvh::GpuStaticTriangle`].
pub const STATIC_TRIANGLE_STRIDE: usize = 48;

/// Maximum bodies whose `5 * n - 3` node buffer word count fits in `u32`.
pub const MAX_LBVH_BODIES: u32 = u32::MAX / 5;

/// Broadphase status flags emitted by the GPU traversal shaders and checked before any solver use.
///
/// When any flag bit (`FLAG_STACK_OVERFLOW`, `FLAG_PAIR_OVERFLOW`, `FLAG_REFIT_INCOMPLETE`) is
/// set, the pair lists are untrusted and must not be consumed by narrowphase or the XPBD solver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BroadphaseFlags(pub u32);

impl BroadphaseFlags {
    /// All flags clear (trusted pair output).
    pub const EMPTY: Self = Self(0);

    /// Raw bitmask (`bit 0` stack overflow, `bit 1` pair overflow, `bit 2` refit incomplete).
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// True if bit 0 (private stack depth 128 overflow) was set.
    #[must_use]
    pub const fn stack_overflow(self) -> bool {
        (self.0 & FLAG_STACK_OVERFLOW) != 0
    }

    /// True if bit 1 (pair output buffer overflow) was set.
    #[must_use]
    pub const fn pair_overflow(self) -> bool {
        (self.0 & FLAG_PAIR_OVERFLOW) != 0
    }

    /// True if bit 2 (root ready flag still unset after refit rounds) was set.
    #[must_use]
    pub const fn refit_incomplete(self) -> bool {
        (self.0 & FLAG_REFIT_INCOMPLETE) != 0
    }

    /// True if any error flag bit is set.
    #[must_use]
    pub const fn any_set(self) -> bool {
        self.0 != 0
    }

    /// True if all error flags are clear and the pair lists may be consumed by narrowphase/solver.
    #[must_use]
    pub const fn is_trusted(self) -> bool {
        self.0 == 0
    }

    /// Validate that broadphase completed cleanly before handing pairs to narrowphase/solver.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] (`"body_cap"`, never `"bad_params"`) when any
    /// broadphase limit flag (stack overflow, pair overflow, or refit incomplete) is set.
    pub const fn validate_for_solver(self) -> Result<(), GpuPhysicsError> {
        if self.0 == 0 {
            Ok(())
        } else {
            Err(GpuPhysicsError::BodyCap)
        }
    }
}

/// Configuration for one broadphase dispatch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BroadphaseConfig {
    /// Number of level-by-level refit compute dispatches (`DEFAULT_REFIT_ROUNDS = 64`).
    pub refit_rounds: u32,
    /// Optional explicit dynamic-dynamic pair buffer cap (defaults to `max(16 * n, 64)`).
    pub max_pairs_override: Option<u32>,
    /// Optional explicit dynamic-static pair buffer cap (defaults to `max(16 * n, 64)`).
    pub max_static_pairs_override: Option<u32>,
    /// Optional precomputed CPU scene bounds `(min, max)`; computed from finite body centers when `None`.
    pub scene_bounds_override: Option<([f32; 3], [f32; 3])>,
}

impl Default for BroadphaseConfig {
    fn default() -> Self {
        Self {
            refit_rounds: DEFAULT_REFIT_ROUNDS,
            max_pairs_override: None,
            max_static_pairs_override: None,
            scene_bounds_override: None,
        }
    }
}

impl BroadphaseConfig {
    /// Dynamic-dynamic pair buffer capacity for `n` bodies (`16 * n`, at least `64`, unless overridden).
    #[must_use]
    pub fn effective_max_pairs(self, n: u32) -> u32 {
        self.max_pairs_override
            .unwrap_or_else(|| n.saturating_mul(16).max(64))
            .max(1)
    }

    /// Dynamic-static pair buffer capacity for `n` bodies (`16 * n`, at least `64`, unless overridden).
    #[must_use]
    pub fn effective_max_static_pairs(self, n: u32) -> u32 {
        self.max_static_pairs_override
            .unwrap_or_else(|| n.saturating_mul(16).max(64))
            .max(1)
    }
}

/// Clock source for [`BroadphaseStageTimes`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BroadphaseTimingSource {
    /// Hardware or ICD GPU compute-pass timestamp queries.
    GpuTimestamp,
    /// Host wall clock around submit + poll when timestamp queries are unsupported.
    CpuElapsed,
}

/// Per-stage milliseconds for one broadphase execution (readback excluded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BroadphaseStageTimes {
    /// Stage times in milliseconds: `[morton, sort, build, refit, pairs]`.
    pub ms: [f32; 5],
    /// Clock that produced [`Self::ms`].
    pub source: BroadphaseTimingSource,
}

impl BroadphaseStageTimes {
    /// Zeroed timing record.
    #[must_use]
    pub const fn zero(source: BroadphaseTimingSource) -> Self {
        Self { ms: [0.0; 5], source }
    }

    /// Sum of all five stage times in milliseconds.
    #[must_use]
    pub fn total_ms(self) -> f32 {
        self.ms.iter().sum()
    }
}

/// One overlapping `(gpu_body_slot, static_proxy_index)` pair emitted by static BVH traversal.
#[repr(C)]
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, bytemuck::Pod, bytemuck::Zeroable,
)]
pub struct StaticPair {
    /// Dense GPU body slot index in `0..n`.
    pub body_slot: u32,
    /// Index into [`static_bvh::StaticBvhHostData::proxies`] (and `static_proxies` GPU buffer).
    pub static_proxy: u32,
}

/// Output of a no-readback GPU broadphase dispatch (pairs and flags remain resident on the GPU).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BroadphaseStepOutput {
    /// Per-stage milliseconds (readback excluded).
    pub stages: BroadphaseStageTimes,
    /// Active GPU body count dispatched.
    pub active_bodies: u32,
    /// Active static BVH node count traversed (`0` if no static world is uploaded).
    pub static_nodes: u32,
    /// Number of refit rounds dispatched.
    pub refit_rounds: u32,
}

/// Readback result of one broadphase step.
///
/// When [`Self::flags`] has any bit set (`!self.is_trusted()`), [`Self::pairs`] and
/// [`Self::static_pairs`] are cleared empty so callers cannot silently consume untrusted pairs.
#[derive(Clone, Debug, PartialEq)]
pub struct BroadphaseResult {
    /// Sorted dynamic-dynamic / dynamic-kinematic overlapping body slot pairs `(a, b)` with `a < b`.
    /// Empty whenever `!flags.is_trusted()`.
    pub pairs: Vec<(u32, u32)>,
    /// Sorted dynamic-static proxy hits `(body_slot, static_proxy)`. Empty whenever `!flags.is_trusted()`.
    pub static_pairs: Vec<StaticPair>,
    /// Overflow and refit-completeness flags from the GPU or CPU broadphase.
    pub flags: BroadphaseFlags,
    /// Raw dynamic pair counter emitted before clamping or untrusted clearing.
    pub raw_pair_count: u32,
    /// Raw static pair counter emitted before clamping or untrusted clearing.
    pub raw_static_pair_count: u32,
    /// True if `n < 2` (no tree required) or the LBVH root's refit ready flag is nonzero.
    pub root_ready: bool,
    /// Per-stage timings (readback excluded).
    pub stages: BroadphaseStageTimes,
}

impl BroadphaseResult {
    /// True if all broadphase flags are clear and the pair lists are complete and trusted.
    #[must_use]
    pub const fn is_trusted(&self) -> bool {
        self.flags.is_trusted()
    }

    /// Returns `Ok(())` when trusted or `Err(GpuPhysicsError::BodyCap)` when any flag is set.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if stack overflow, pair overflow, or refit incomplete fired.
    pub const fn validate_for_solver(&self) -> Result<(), GpuPhysicsError> {
        self.flags.validate_for_solver()
    }

    /// Returns the trusted dynamic pair slice or `Err(GpuPhysicsError::BodyCap)` when untrusted.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if any broadphase flag is set.
    pub fn trusted_pairs(&self) -> Result<&[(u32, u32)], GpuPhysicsError> {
        self.validate_for_solver()?;
        Ok(&self.pairs)
    }

    /// Returns the trusted dynamic-static pair slice or `Err(GpuPhysicsError::BodyCap)` when untrusted.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BodyCap`] if any broadphase flag is set.
    pub fn trusted_static_pairs(&self) -> Result<&[StaticPair], GpuPhysicsError> {
        self.validate_for_solver()?;
        Ok(&self.static_pairs)
    }
}
