// SPDX-License-Identifier: MPL-2.0
//! Deterministic legged walker gait on `regia_phys_core` (ADR-15581).
//!
//! Unlike [`crate::character::CapsuleStep`] (a single-capsule character controller), this module
//! provides a lockstep multi-legged gait simulation for six-leg and general `1..=16`-leg walkers:
//!
//! - **Gait patterns ([`pattern`]):** six-leg alternating tripod, ripple, metachronal wave,
//!   quadruped walk/trot/pace/bound, biped walk, custom diagrams, and speed-switched pattern sets
//!   with hysteresis.
//! - **Floor and layered ground queries ([`ground`]):** [`FloorQueryGround`] wraps any
//!   [`crate::query::floor::FloorQuery`] and [`LayeredGaitGround`] queries
//!   [`crate::query::layered::LayeredGround`] directly (terrain, bridges, ramps, tunnels, caves,
//!   and optional obstacle bodies), preserving per-foot floor layers and surface metadata.
//! - **Slopes and obstacle step-over ([`stepper`]):** surface-normal and step-slope validation,
//!   explicit `max_step_height`, ring foothold search, forced out-of-phase reach recovery,
//!   overhead headroom checks, and chord obstacle probing that lifts swinging arcs cleanly over
//!   curbs and obstacles.
//! - **Body height and tilt from the feet ([`posture`]):** weighted foot-plane elevation with
//!   exponential ease and slew clamping, centered 2×2 least-squares foot-plane pitch and roll with
//!   collinear fallback, optional locomotion lean offsets (`pitch_thrust`, `pitch_aim`,
//!   `roll_strafe`), and selectable first-order exponential or second-order spring-damper attitude
//!   tracking.
//! - **Stomp and foot contacts ([`stomp`]):** projects every leg into a
//!   [`crate::collide::response::DiscBody`] with [`crate::collide::response::DiscRole::Foot`]
//!   (respecting planted/airborne state and floor layers), resolves pushes and hull crushes
//!   through [`crate::collide::response::DiscPushSolver`] (ADR-14454), classifies touchdown stomp
//!   impacts ([`StompContact`]), and feeds [`crate::event::TickEvents`].
//! - **Strict lockstep determinism:** plain `f32` state, no `mul_add`, all transcendentals and
//!   square roots through [`crate::DetMath`], sign-safe min/max/clamp through [`crate::float`],
//!   full [`crate::Snapshot`] (`DetState`) and [`crate::StateHash`], bit-identical in
//!   [`crate::Mode::Strict`] and [`crate::Mode::Fast`] across `x86_64` and `aarch64`.
//!
//! ```
//! use regia_phys_core::gait::{
//!     FlatGround, WalkerGaitParams, WalkerGaitStepper, WalkerInput,
//! };
//! use regia_phys_core::{PinnedLibm, StateHash};
//!
//! let params = WalkerGaitParams::regia_hexapod();
//! let stepper = WalkerGaitStepper::strict(PinnedLibm);
//! let ground = FlatGround::ZERO;
//! let mut state = stepper.at_rest(&params, [0.0, 1.4, 0.0], 0.0, &ground).unwrap();
//! let input = WalkerInput { forward: 1.0, ..WalkerInput::default() };
//! for _ in 0..60 {
//!     let _report = stepper.step(&params, &mut state, input, 1.0 / 60.0, &ground).unwrap();
//! }
//! assert!(state.position[2] < -4.0);
//! assert!(state.state_hash() != 0);
//! ```

pub mod ground;
pub mod pattern;
pub mod posture;
pub mod stability;
pub mod stepper;
pub mod stomp;

pub use ground::{
    ClosureGround, FlatGround, FloorQueryGround, FloorQueryMode, FootholdCheckArgs, FootholdHook, GaitGround,
    GaitGroundHit, HeightFnGround, LayeredGaitGround, UP,
};
pub use pattern::{
    GaitPattern, GaitPatternSet, MAX_DUTY_STEP, MAX_LEGS, MAX_PATTERNS, TRIPOD_LEGS, leg_array,
};
pub use posture::{GaitPosture, IDENTITY_QUAT, LeanInput, attitude_quat_array, quat_from_xyzw};
pub use stability::{NO_SUPPORT_MARGIN, support_margin};
pub use stepper::{
    DEFAULT_HEXAPOD_LEGS, FootMode, FootTarget, ForwardAxis, GaitError, GaitMode, IntegrationRule,
    MAX_FOOTHOLD_CANDIDATES, MAX_OBSTACLE_PROBE_SAMPLES, MAX_STEP_EVENTS, StepReport, WalkerBody,
    WalkerGaitParams, WalkerGaitState, WalkerGaitStepper, WalkerInput, WalkerMotionParams,
};
pub use stomp::{
    DISC_FEATURE_FOOT_CONTACT, DISC_FEATURE_FOOT_STOMP, FootContactParams, FootContactResult, FootDiscMode,
    FootEventKind, FootPushFeedback, FootStepEvent, StompContact, build_foot_discs, foot_disc_id,
    push_gait_disc_events, resolve_foot_contacts,
};
