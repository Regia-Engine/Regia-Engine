// SPDX-License-Identifier: MPL-2.0
//! Lockstep refusal guard, mode definitions, picker configuration, and status payload
//! (spec 146 § 1, § 7.1, § 8).

use regia_phys_core::{Mode, World};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::GpuPhysicsError;

/// Solver identifier reported in `gpu_physics.status` (spec 146 § 8).
pub const SOLVER_NAME: &str = "xpbd_colored_gs";

/// Reason string when a lockstep world refuses GPU physics.
pub const REASON_LOCKSTEP_REFUSED: &str = "lockstep_refused";
/// Reason string when no compute device is available or enabled.
pub const REASON_COMPUTE_UNAVAILABLE: &str = "compute_unavailable";
/// Reason string when a platform exceeds its frame budget and falls back to CPU.
pub const REASON_OVER_BUDGET: &str = "over_budget";
/// Reason string when the platform picker default selected the current mode.
pub const REASON_PLATFORM_DEFAULT: &str = "platform_default";
/// Reason string when the caller explicitly forced the current mode.
pub const REASON_FORCED: &str = "forced";

/// Optional world-level flags identifying lockstep worlds that sit outside `WorldDef::mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorldAuthorityFlags {
    /// True when the world is owned or stepped by `regia_detsim`.
    pub is_detsim: bool,
    /// True when the world is flagged as a partner-game authoritative simulation.
    pub is_partner_game_sim: bool,
}

/// Authority classification of a physics world (spec 146 § 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WorldAuthority {
    /// Non-authoritative `Mode::Fast` world eligible for tier-1 GPU physics.
    Fast,
    /// `Mode::Strict` physics world: lockstep, GPU refused.
    Strict,
    /// `regia_detsim` lockstep simulation world: GPU refused.
    DetSim,
    /// Partner-game authoritative simulation world: GPU refused.
    PartnerGameSim,
}

impl WorldAuthority {
    /// Classify `world` using both its `Mode` and caller-provided lockstep flags.
    #[must_use]
    pub fn from_core_world(world: &World, flags: WorldAuthorityFlags) -> Self {
        if flags.is_detsim {
            Self::DetSim
        } else if flags.is_partner_game_sim {
            Self::PartnerGameSim
        } else if world.def().mode == Mode::Strict {
            Self::Strict
        } else {
            Self::Fast
        }
    }

    /// Classify a standalone `regia_phys_core::World` by its `Mode`.
    #[must_use]
    pub fn for_core_world(world: &World) -> Self {
        Self::from_core_world(world, WorldAuthorityFlags::default())
    }

    /// Authority tag for a `regia_detsim` lockstep world.
    #[must_use]
    pub const fn detsim() -> Self {
        Self::DetSim
    }

    /// Authority tag for a partner-game authoritative simulation world.
    #[must_use]
    pub const fn partner_game_sim() -> Self {
        Self::PartnerGameSim
    }

    /// Returns `true` when this world is on a lockstep path and must never allocate GPU buffers.
    #[must_use]
    pub const fn is_lockstep(self) -> bool {
        !matches!(self, Self::Fast)
    }

    /// Returns `Err(GpuPhysicsError::LockstepRefused)` when this world is on a lockstep path.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::LockstepRefused`] for `Strict`, `DetSim`, and `PartnerGameSim`.
    pub const fn check_gpu_allowed(self) -> Result<(), GpuPhysicsError> {
        if self.is_lockstep() {
            Err(GpuPhysicsError::LockstepRefused)
        } else {
            Ok(())
        }
    }

    /// Returns `true` when batched non-authoritative GPU queries and kinematic impulse coupling
    /// are permitted for this world (strictly `false` on `Strict`, `DetSim`, and `PartnerGameSim`).
    #[must_use]
    pub const fn allows_gpu_coupling_and_queries(self) -> bool {
        !self.is_lockstep()
    }
}

/// Active execution mode reported by `gpu_physics.status` (spec 146 § 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuPhysicsMode {
    /// Stepping tagged bodies on the GPU tier.
    Gpu,
    /// Stepping tagged bodies on the CPU `regia_phys_core` Fast fallback.
    Cpu,
    /// Disabled (for example, on a lockstep world).
    Off,
}

impl GpuPhysicsMode {
    /// Returns the wire string used in `gpu_physics.status`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
            Self::Off => "off",
        }
    }
}

/// Requested execution mode accepted by `gpu_physics.set_mode` (spec 146 § 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestedMode {
    /// Let the platform picker choose `gpu` or `cpu`.
    Auto,
    /// Force GPU execution; fails with `compute_unavailable` when no compute device exists.
    Gpu,
    /// Force CPU Fast execution.
    Cpu,
}

impl RequestedMode {
    /// Parse a wire string (`"auto"`, `"gpu"`, or `"cpu"`).
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::BadParams`] for any other value.
    pub fn parse(value: &str) -> Result<Self, GpuPhysicsError> {
        match value {
            "auto" => Ok(Self::Auto),
            "gpu" => Ok(Self::Gpu),
            "cpu" => Ok(Self::Cpu),
            _ => Err(GpuPhysicsError::BadParams),
        }
    }

    /// Returns the wire string for this request.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Gpu => "gpu",
            Self::Cpu => "cpu",
        }
    }
}

/// Platform picker configuration fields stored by the core runtime and consumed by the solver
/// and platform selector (spec 146 § 2, § 7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PickerConfig {
    /// Substeps per frame: `2` on discrete GPUs, `1` on Mali and Adreno.
    pub substeps: u32,
    /// Maximum colored Gauss-Seidel dispatches before Jacobi fallback (`32` discrete, `8` mobile).
    pub max_gs_colors: u32,
    /// Requested body cap before device storage-buffer limits clamp it further.
    pub body_cap: u32,
}

impl PickerConfig {
    /// Discrete GPU defaults (`substeps = 2`, `max_gs_colors = 32`, `body_cap = 100_000`).
    #[must_use]
    pub const fn discrete_default() -> Self {
        Self {
            substeps: 2,
            max_gs_colors: 32,
            body_cap: 100_000,
        }
    }

    /// Mobile GPU defaults for Mali and Adreno (`substeps = 1`, `max_gs_colors = 8`, `body_cap = 2_000`).
    #[must_use]
    pub const fn mobile_default() -> Self {
        Self {
            substeps: 1,
            max_gs_colors: 8,
            body_cap: 2_000,
        }
    }
}

impl Default for PickerConfig {
    fn default() -> Self {
        Self::discrete_default()
    }
}

/// Status snapshot returned by `gpu_physics.status` and `gpu_physics.set_mode` (spec 146 § 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuPhysicsStatus {
    /// Effective mode (`gpu`, `cpu`, or `off`).
    pub mode: GpuPhysicsMode,
    /// Short snake_case reason string (`lockstep_refused`, `compute_unavailable`, `platform_default`, `forced`, `over_budget`).
    pub reason: &'static str,
    /// Effective maximum number of bodies allowed on the GPU tier (`0` when `off`).
    pub body_cap: u32,
    /// Solver name (`"xpbd_colored_gs"`).
    pub solver: &'static str,
}

impl GpuPhysicsStatus {
    /// Status object returned for any lockstep world.
    #[must_use]
    pub const fn lockstep_refused() -> Self {
        Self {
            mode: GpuPhysicsMode::Off,
            reason: REASON_LOCKSTEP_REFUSED,
            body_cap: 0,
            solver: SOLVER_NAME,
        }
    }

    /// Serializes this status to the JSON object shape in spec 146 § 8.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "reason": self.reason,
            "body_cap": self.body_cap,
            "solver": self.solver,
        })
    }
}
