// SPDX-License-Identifier: MPL-2.0
//! Typed failures for bounded debris evaluation.

/// Invalid input, unsupported geometry, or exhausted deterministic work budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebrisError {
    /// A parameter, origin, callback result, or floor sample is outside its documented domain.
    InvalidInput,
    /// Finite inputs overflowed an intermediate or output operation.
    Overflow,
    /// Requested age exceeds the caller's maximum replay ticks.
    TickBudget,
    /// The number of impacts or visited triangles exceeds the caller's work budget.
    CollisionBudget,
    /// The floor has no complete swept-segment implementation for its geometry.
    UnsupportedSweep,
}

impl DebrisError {
    /// Stable lowercase agent protocol error code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidInput => "debris_invalid_input",
            Self::Overflow => "debris_overflow",
            Self::TickBudget => "debris_tick_budget",
            Self::CollisionBudget => "debris_collision_budget",
            Self::UnsupportedSweep => "debris_unsupported_sweep",
        }
    }
}
impl core::fmt::Display for DebrisError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for DebrisError {}
