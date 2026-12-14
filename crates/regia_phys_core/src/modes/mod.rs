// SPDX-License-Identifier: MPL-2.0
//! Timed mode machines: a body's deploy and transform states, stepped in integer ticks (ADR-14258).
//!
//! A [`MachineDef`] lists a body's states ([`StateDef`]: collider set, mass properties, motion type,
//! collision filter and movement model) and the timed transitions between them ([`TransitionDef`]).
//! [`MachineDef::compile`] checks it once and gives a [`ModeProgram`]; a [`ModeMachine`] runs one
//! body's copy of a program. The machine never touches a body directly: it calls a [`ModeBody`] the
//! world implements (collider swap through the world's shape add and remove, mass, motion, filter,
//! movement model) and asks a [`ModeHooks`] for every rule choice a def leaves to game code.
//!
//! # Time and order
//!
//! Time is the machine tick, a `u64` that goes up by one each time the machine acts. Durations, stage
//! times, commit points and deferral limits are whole ticks; no wall clock or `dt` enters a decision.
//!
//! The machine acts once per physics step, at its [`ApplyPoint`]: the host calls
//! [`ModeMachine::pre_step`] before the solver step and [`ModeMachine::post_step`] after it, and only
//! the call that matches the def's apply point acts (default [`ApplyPoint::BeforeStep`]: a state
//! change is in the shapes and mass the same step solves). A host with many machines steps them in
//! ascending body id; within a machine, at most one state change starts or settles per tick, and the
//! candidate transitions of a settled state are tried in the total order `(from state id, transition
//! index)` with the any-state transitions (`from: None`) after every specific one.
//!
//! # One tick, exactly
//!
//! With `t` the machine tick before the call, one acting call does, in this order:
//!
//! 1. `t ← t + 1`. [`ModeHooks::override_step`] runs first: [`StepOverride::Skip`] ends the tick,
//!    [`StepOverride::ForceSettle`] settles in the named state (step 4's settle) and ends it.
//! 2. **Settled in `s`** (`n` ticks since entering `s`): `n ← min(n + 1, u32::MAX)`. For each
//!    candidate `k` in order: its [`Trigger`] (`Request`: the pending request names `k.to`;
//!    `After(m)`: `n ≥ m`; `Hook`) and its [`Condition`] must pass; then the collider set it selects
//!    at elapsed 0 is probed (§ Collider swaps). Accepted: the transition starts (events
//!    `ExitState(s)`, `TransitionStarted(k)`), elapsed `e = 0`, the pending request is consumed when
//!    it named `k.to`, the selections at `e = 0` are applied, and with `duration = 0` it settles in
//!    `k.to` on the same tick. Deferred: no candidate fires this tick. Refused: the next candidate is
//!    tried. When nothing fired and nothing deferred, a pending request no candidate took is kept or
//!    dropped by [`UnmatchedRequest`].
//! 3. **In transition `k` at elapsed `e`**, direction forward or reverse: a pending request first
//!    meets the interruption rule (§ Interruption). Then the clock moves: forward `e' = e + 1`, reverse
//!    `e' = e − 1` (from `e ≤ 1` the reverse settles at once). The selections at `e'` are applied (a collider change through the probe; a deferred
//!    swap holds the clock at `e` for this tick and changes nothing else), then the mass at `e'`. When
//!    forward `e' = d` the machine settles in `k.to`; a reverse that reaches 0 settles in `k.from`.
//!    A forward swap refused mid-way applies [`RefusedMidRule`] (cancel now, or reverse from the next
//!    tick with the clock held at `e` on this one).
//! 4. **Settle in `x`**: every selection is set to `x`'s own values (exact, no blend), events
//!    `TransitionFinished` (or `Cancelled`) then `EnterState(x)`, `n = 0`.
//!
//! # Selections at elapsed `e` of a transition of duration `d`
//!
//! - Collider set: the set of the last stage with `at ≤ e` in [`TransitionDef::collider_stages`],
//!   else the from state's set; at `e = d`, the to state's set.
//! - Motion, filter and movement model: [`SwitchAt`] gives a switch tick `w` (`Start` 0, `End` `d`,
//!   `Tick(k)` `k`); the value is the to state's when `e ≥ w`, else the from state's.
//! - Mass: [`MassBlend::Switch`] like the discrete ones; [`MassBlend::Curve`] blends every field with
//!   `α = curve(e, d)` and the [`LerpForm`]; [`MassBlend::Hook`] asks the hooks and hands their
//!   answer to the body unchecked. The blend reads only `(e, d)` and the two states' values, so a
//!   machine restored mid-transition sets the same bits a straight run sets. At `e = d` (and at a
//!   settle) the state's own mass is set, never a blend.
//! - Curves: `Linear` `α = e / d`; `Smooth` `t = e / d`, `α = (t · t) · (3 − 2 · t)`; `Step { at }`
//!   `α = 1` when `e ≥ at` else `0`; `Table(v)` `α = v[e]`, every entry in `[0, 1]` or
//!   [`MachineDef::compile`] refuses the def ([`TransitionError::BadAlphaTable`]); `Hook` asks the
//!   hooks, whose weight the lerp uses as it is. `e` and `d` are below 2^24, so `e / d` is one
//!   correctly rounded `f32` division.
//! - Lerp forms, per scalar `x → y`: `Weighted` `((1 − α) · x) + (α · y)`; `Delta` `x + (α · (y − x))`.
//!
//! # Collider swaps
//!
//! A change of the selected collider set asks [`ModeBody::overlap_depth`] for the deepest overlap the
//! incoming set would have with any other shape. At most the def's slop (default
//! [`crate::constants::LINEAR_SLOP`]) the swap happens with [`Separation::None`]. Deeper, the
//! transition's [`OverlapRule`] decides: `Defer { max_ticks }` holds the clock and probes again next
//! tick, refusing after `max_ticks` deferred ticks; `Refuse` refuses; `Accept { push_out_speed }` swaps
//! and hands the world [`Separation::PushOut`], so the contact solve separates the bodies no faster
//! than `push_out_speed`. The machine never writes a position. A refusal before a transition starts
//! skips that candidate; a refusal mid-transition applies [`RefusedMidRule`].
//!
//! A swap back toward the from state (a cancel, a reverse, a refusal's way back) always happens, with
//! [`Separation::PushOut`] at the transition's `return_push_speed`: the set returned to was the body's
//! own a few ticks earlier, and refusing it could leave the body between states with no way out.
//!
//! # Interruption
//!
//! While a transition runs forward, a pending request for its to state is consumed and changes
//! nothing; any other request meets the rule of the phase, [`Interrupts::early`] while
//! `e < commit_at`, [`Interrupts::late`] from then on:
//!
//! - `Cancel`: settle in the from state now; the request stays pending for the next tick.
//! - `Reverse`: the clock runs back from `e`; at 0 the machine settles in the from state. The
//!   request stays pending. A request for the to state while reversing turns it forward again.
//! - `Finish`: the transition runs to its end and the request waits, held, for the next tick.
//! - `Ignore`: the request is dropped.
//! - `Hook`: [`ModeHooks::interrupt`] picks one of the four.
//!
//! While a transition runs in reverse, requests other than its to state wait.
//!
//! # Snapshots
//!
//! [`ModeState`] (the tick, the phase, the pending request, the deferral counter and the applied
//! selections) implements [`crate::Snapshot`] and [`crate::StateHash`]; its hash folds the program's
//! fingerprint so two peers running different defs desync on the first compare.
//! [`ModeMachine::from_state`] refuses a state saved under another program.
//!
//! ```
//! use std::sync::Arc;
//! use regia_phys_core::modes::*;
//!
//! let packed = StateDef::new(ColliderSetId(1), MassProps::point(100.0));
//! let open = StateDef::new(ColliderSetId(2), MassProps::point(120.0));
//! let mut def = MachineDef::new(vec![packed, open], StateId(0));
//! def.transitions.push(TransitionDef::new(Some(StateId(0)), StateId(1), 30));
//! let program = Arc::new(def.compile().expect("valid def"));
//! let mut machine = ModeMachine::new(program);
//! let mut body = RecordingBody::default();
//! let mut events = Vec::new();
//! machine.request(StateId(1));
//! for _ in 0..31 {
//!     machine.pre_step(&mut body, &NoHooks, &mut events);
//! }
//! assert_eq!(machine.report().state, 1);
//! ```

mod def;
mod machine;
mod recording;

#[cfg(test)]
mod tests;

pub use def::{
    ApplyPoint, BlendCurve, ColliderSetId, ColliderStage, Condition, Filter, HookId, InterruptRule,
    Interrupts, LerpForm, MAX_DURATION, MachineDef, MassBlend, MassProps, ModeDefError, ModeProgram,
    MotionType, MovementModelId, OverlapRule, RefusedMidRule, StateDef, StateId, SwitchAt, TransitionDef,
    TransitionError, Trigger, UnmatchedRequest,
};
pub use machine::{
    Direction, HookContext, InterruptAction, ModeBody, ModeEvent, ModeHooks, ModeMachine, ModeReport,
    ModeState, NoHooks, OverlapDecision, OverlapQuery, PhaseReport, Separation, StepOverride,
};
pub use recording::{BodyCall, RecordingBody};
