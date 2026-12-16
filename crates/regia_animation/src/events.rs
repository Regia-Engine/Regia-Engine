// SPDX-License-Identifier: MPL-2.0
//! Animation ECS messages: notifies and state events.
//!
//! Specification: `docs/specs/17-animation.md` § 3. A clip notify is an [`AnimNotify`] message.
//! A state enter or exit is an [`AnimStateEvent`] message. Neither is a `ScriptEvent`.
//! `ScriptEvent` (`regia_framework` scripts) is collision and trigger volumes only. Footsteps
//! read [`AnimNotify`] directly.

use regia_ecs::prelude::*;

/// An animation notify fired while an animator played across a notify key.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct AnimNotify {
    /// The rig entity whose animator fired the notify.
    pub entity: Entity,
    /// Notify name (for example `"Footstep_L"`).
    pub name: String,
    /// Optional RON payload authored with the notify.
    pub payload: Option<String>,
}

/// A state-machine state change: fires on enter (including the initial state, `from: None`)
/// and on the frame a transition is decided (`from: Some(..)`); a completed transition emits
/// a second enter event with `from: None`.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct AnimStateEvent {
    /// The rig entity whose animator changed state.
    pub entity: Entity,
    /// State exited (`None` for enter-without-exit events).
    pub from: Option<String>,
    /// State entered.
    pub to: String,
}

/// A ranged clip notify's window opened, is still open, or closed (ANI-06, ADR-14932).
///
/// Every `Begin` is followed by exactly one `End` for the same `(entity, clip, index)` window;
/// `Tick`s come in between, one per evaluation the window stays open. An `End` with
/// `interrupted: false` means playback passed the window's far edge; `true` means it closed for
/// any other reason (the clip stopped being heard, the playhead jumped out, the clip was
/// replaced, or the animator was removed). A ranged notify also fires an [`AnimNotify`] at its
/// start time, as an instant notify does.
#[derive(Message, Clone, Debug, PartialEq)]
pub struct AnimNotifyWindow {
    /// The rig entity whose animator played the clip.
    pub entity: Entity,
    /// Name of the clip that holds the notify.
    pub clip: String,
    /// Index of the notify in the clip's notify list.
    pub index: u32,
    /// Notify name.
    pub name: String,
    /// Optional RON payload authored with the notify.
    pub payload: Option<String>,
    /// What happened to the window.
    pub phase: crate::notify_window::NotifyWindowPhase,
}

impl AnimNotifyWindow {
    /// The message for one tracked window event of `entity`.
    #[must_use]
    pub fn from_fired(entity: Entity, fired: crate::notify_window::FiredWindow) -> Self {
        AnimNotifyWindow {
            entity,
            clip: fired.clip,
            index: fired.index,
            name: fired.name,
            payload: fired.payload,
            phase: fired.phase,
        }
    }
}
