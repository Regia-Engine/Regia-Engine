// SPDX-License-Identifier: MPL-2.0
//! Typed errors and stable agent error codes for tier-1 GPU physics (spec 146 § 8, ADR-15690).

/// Every error returned by tier-1 GPU physics operations and agent methods.
///
/// The eight variants match `docs/specs/146-gpu-physics.md` § 8. All tier-1 GPU physics stages
/// share this error enum and its snake_case error codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
pub enum GpuPhysicsError {
    /// A lockstep world (`Mode::Strict`, `regia_detsim`, or a partner-game authoritative sim)
    /// refused GPU physics and allocated no GPU buffer.
    #[error("lockstep world refused GPU physics")]
    LockstepRefused,
    /// No compute-capable GPU device is available, or device/pipeline creation failed.
    #[error("GPU compute device unavailable")]
    ComputeUnavailable,
    /// Batched query results were requested on the same frame they were submitted.
    #[error("GPU query results are not ready yet")]
    ResultsNotReady,
    /// The query token is unknown or already consumed.
    #[error("unknown GPU query token")]
    UnknownToken,
    /// Tagging a body or uploading convex vertices would exceed the body or storage-buffer cap.
    #[error("GPU physics body or storage-buffer cap exceeded")]
    BodyCap,
    /// Invalid parameters were supplied to an API or agent method.
    #[error("invalid GPU physics parameters")]
    BadParams,
    /// The body's shape is not supported on tier-1 GPU physics (for example, static-only shapes or
    /// convex hulls with more than 64 vertices).
    #[error("shape is unsupported on tier-1 GPU physics")]
    ShapeUnsupported,
    /// The referenced `(BodyId, generation)` does not match a live or tagged body.
    #[error("unknown or stale body id")]
    UnknownBody,
}

/// Every snake_case error code defined by spec 146 § 8.
pub const ALL_ERROR_CODES: [&str; 8] = [
    "lockstep_refused",
    "compute_unavailable",
    "results_not_ready",
    "unknown_token",
    "body_cap",
    "bad_params",
    "shape_unsupported",
    "unknown_body",
];

impl GpuPhysicsError {
    /// Returns the lowercase ASCII agent-protocol error code for this error (spec 146 § 8).
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::LockstepRefused => "lockstep_refused",
            Self::ComputeUnavailable => "compute_unavailable",
            Self::ResultsNotReady => "results_not_ready",
            Self::UnknownToken => "unknown_token",
            Self::BodyCap => "body_cap",
            Self::BadParams => "bad_params",
            Self::ShapeUnsupported => "shape_unsupported",
            Self::UnknownBody => "unknown_body",
        }
    }
}
