// SPDX-License-Identifier: MPL-2.0
//! Browser audio activation (spec 141 § 6, ADR-11330): the platform-neutral state machine behind
//! the WebAudio unlock, and the bounded hold that keeps one-shots queued while the output is
//! locked from playing as a burst once it unlocks.
//!
//! A browser starts an `AudioContext` suspended until the page receives a *trusted* user gesture
//! (a real key press or pointer press; `Event.isTrusted`). The browser glue in `platform/web.rs`
//! feeds [`AudioUnlock`] what it observes (gestures, the settled `resume()` promise, visibility,
//! and context state changes) and performs the action it returns. Everything here is plain Rust so
//! the rules are tested on every platform with deterministic inputs; native builds report
//! [`AudioUnlockStatus::native`] and never lock.
//!
//! Rules (spec 141 § 6):
//! - only [`ActivationKind::Trusted`] can request a resume; a synthetic (script- or agent-made)
//!   event is refused and counted, never treated as activation;
//! - a resume attempt is identified by a number; a settled result for an older attempt is stale
//!   and ignored, so a slow denial can never undo a later success;
//! - a denied resume stays visible ([`UnlockPhase::Denied`]) and the next trusted gesture retries;
//! - a hidden page suspends; a page shown again resumes on its own only when the user already
//!   enabled sound, otherwise it waits for another gesture;
//! - while locked, one-shots go into a [`OneShotHold`] bounded by capacity, age (in drain frames)
//!   and release count; stale ones are discarded and counted, not played late.

use std::collections::VecDeque;

use regia_ecs::prelude::*;
use serde::Serialize;

/// Where an activation attempt came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationKind {
    /// A browser-trusted user gesture (`isTrusted` key or pointer press) handled inside its own
    /// event callback, so `resume()` runs in that gesture's activation scope.
    Trusted,
    /// A script-dispatched or agent-injected event. Never unlocks audio.
    Synthetic,
}

/// The unlock state of the browser output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlockPhase {
    /// Suspended; waiting for a trusted gesture (the start state).
    Locked,
    /// A `resume()` promise is outstanding.
    Resuming,
    /// The context reports running. This alone is not proof of audible output.
    Running,
    /// The last resume was refused or rejected; the next trusted gesture retries.
    Denied,
    /// The page is hidden or frozen; output is suspended until it is visible again.
    Hidden,
}

impl UnlockPhase {
    /// The lowercase name used in agent replies.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            UnlockPhase::Locked => "locked",
            UnlockPhase::Resuming => "resuming",
            UnlockPhase::Running => "running",
            UnlockPhase::Denied => "denied",
            UnlockPhase::Hidden => "hidden",
        }
    }
}

/// What the browser glue must do after feeding [`AudioUnlock`] an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlockAction {
    /// Nothing to do.
    None,
    /// Call `AudioContext.resume()` now (inside the current event callback for a gesture) and
    /// report its settlement with [`AudioUnlock::on_resume_settled`] and this attempt number.
    RequestResume {
        /// The attempt number to pass back with the settled result.
        attempt: u64,
    },
    /// Call `AudioContext.suspend()` now.
    RequestSuspend,
    /// Show the enable-sound control again: only a new trusted gesture can resume.
    NeedGesture,
}

/// Why a gesture did not start a resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivationRefusal {
    /// The event was not trusted; it can never claim activation.
    Synthetic,
    /// Output is already running.
    AlreadyRunning,
    /// A resume is already outstanding; its result decides.
    ResumeInFlight,
    /// The page is hidden; activation waits until it is visible.
    Hidden,
}

/// Serializable snapshot of the activation state, for runtime UI and the agent protocol
/// (`web.lifecycle_status`'s audio part, spec 141 § 10). [`AudioPlugin`](crate::AudioPlugin) inserts the
/// native default; the browser glue keeps it current.
#[derive(Debug, Clone, PartialEq, Serialize, Resource)]
pub struct AudioUnlockStatus {
    /// `"web"` for the browser output, `"native"` elsewhere (never locked).
    pub backend: &'static str,
    /// True while one-shots are held and the enable-sound control should be offered.
    pub audio_locked: bool,
    /// The current phase.
    pub phase: UnlockPhase,
    /// Resume requests started by trusted gestures or by a permitted visible-again resume.
    pub resume_attempts: u64,
    /// Resume attempts that settled not running.
    pub denials: u64,
    /// Synthetic events refused as activation.
    pub synthetic_refusals: u64,
    /// Settled results that arrived for an attempt that was no longer current.
    pub stale_results: u64,
    /// Times a running context was suspended by the browser while the page stayed visible.
    pub interruptions: u64,
    /// The output's sample rate as the browser reports it (Hz), when known.
    pub sample_rate_hz: Option<u32>,
    /// One-shots waiting in the hold right now.
    pub held_one_shots: usize,
    /// One-shots dropped by the hold's capacity, age or release bounds.
    pub discarded_one_shots: u64,
}

impl AudioUnlockStatus {
    /// The status of a native output: never locked, no browser counters.
    #[must_use]
    pub fn native() -> Self {
        Self {
            backend: "native",
            audio_locked: false,
            phase: UnlockPhase::Running,
            resume_attempts: 0,
            denials: 0,
            synthetic_refusals: 0,
            stale_results: 0,
            interruptions: 0,
            sample_rate_hz: None,
            held_one_shots: 0,
            discarded_one_shots: 0,
        }
    }
}

impl Default for AudioUnlockStatus {
    fn default() -> Self {
        Self::native()
    }
}

/// The browser output's activation state machine (see the module docs for the rules).
#[derive(Debug, Clone)]
pub struct AudioUnlock {
    phase: UnlockPhase,
    /// The current attempt number; 0 before the first.
    attempt: u64,
    /// The user enabled sound at least once (a resume settled running).
    permitted: bool,
    /// The phase was `Running`, `Resuming` or waiting for a deferred auto-resume when the page
    /// was hidden.
    resume_on_show: bool,
    /// Whether a live (non-closed) mixer output context currently exists.
    output_live: bool,
    /// A permitted auto-resume is waiting for the replacement output context to be built.
    pending_auto_resume: bool,
    resume_attempts: u64,
    denials: u64,
    synthetic_refusals: u64,
    stale_results: u64,
    interruptions: u64,
}

impl Default for AudioUnlock {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioUnlock {
    /// A locked output (the browser start state).
    #[must_use]
    pub fn new() -> Self {
        Self {
            phase: UnlockPhase::Locked,
            attempt: 0,
            permitted: false,
            resume_on_show: false,
            output_live: true,
            pending_auto_resume: false,
            resume_attempts: 0,
            denials: 0,
            synthetic_refusals: 0,
            stale_results: 0,
            interruptions: 0,
        }
    }

    /// The current phase.
    #[must_use]
    pub fn phase(&self) -> UnlockPhase {
        self.phase
    }

    /// True unless the context is running: one-shots are held and the control is offered.
    #[must_use]
    pub fn audio_locked(&self) -> bool {
        self.phase != UnlockPhase::Running
    }

    /// True while a live (non-closed) mixer output context exists.
    #[must_use]
    pub fn output_live(&self) -> bool {
        self.output_live
    }

    /// A user gesture arrived. Only a trusted gesture while locked or denied (with a live output
    /// context) starts a resume.
    pub fn on_activation(&mut self, kind: ActivationKind) -> Result<UnlockAction, ActivationRefusal> {
        if kind == ActivationKind::Synthetic {
            self.synthetic_refusals += 1;
            return Err(ActivationRefusal::Synthetic);
        }
        match self.phase {
            UnlockPhase::Running => Err(ActivationRefusal::AlreadyRunning),
            UnlockPhase::Resuming => Err(ActivationRefusal::ResumeInFlight),
            UnlockPhase::Hidden => Err(ActivationRefusal::Hidden),
            UnlockPhase::Locked | UnlockPhase::Denied => {
                if !self.output_live {
                    return Ok(UnlockAction::None);
                }
                Ok(self.start_attempt())
            }
        }
    }

    fn start_attempt(&mut self) -> UnlockAction {
        self.attempt += 1;
        self.resume_attempts += 1;
        self.phase = UnlockPhase::Resuming;
        UnlockAction::RequestResume {
            attempt: self.attempt,
        }
    }

    /// The `resume()` promise of `attempt` settled; `running` is the context state read after it
    /// (a fulfilled promise with a still-suspended context counts as a denial). A result for an
    /// attempt that is no longer current is stale and changes nothing.
    pub fn on_resume_settled(&mut self, attempt: u64, running: bool) -> UnlockAction {
        if attempt != self.attempt || self.phase != UnlockPhase::Resuming {
            self.stale_results += 1;
            return UnlockAction::None;
        }
        if running {
            self.phase = UnlockPhase::Running;
            self.permitted = true;
            UnlockAction::None
        } else {
            self.phase = UnlockPhase::Denied;
            self.denials += 1;
            UnlockAction::NeedGesture
        }
    }

    /// The browser changed the context state on its own (`statechange`): a running context
    /// suspended while visible is an interruption (another app took the output, a device
    /// change); it needs a new gesture. A context that starts running by itself is accepted.
    pub fn on_context_state(&mut self, running: bool) -> UnlockAction {
        match (self.phase, running) {
            (UnlockPhase::Running, false) => {
                self.interruptions += 1;
                self.phase = UnlockPhase::Locked;
                UnlockAction::NeedGesture
            }
            (UnlockPhase::Locked | UnlockPhase::Denied, true) => {
                self.phase = UnlockPhase::Running;
                self.permitted = true;
                self.pending_auto_resume = false;
                UnlockAction::None
            }
            _ => UnlockAction::None,
        }
    }

    /// The mixer output stream was torn down or closed (e.g. `audio_output_gate` suspended the
    /// output on hide/throttle). Any in-flight resume belonged to that dead context, so its
    /// attempt is superseded and its late rejection counts as stale rather than a denial.
    /// While hidden, `Hidden` and its `resume_on_show` intent are preserved; while visible, the
    /// phase moves to `Locked` (never left at `Running` or `Resuming`) and defers a permitted
    /// auto-resume until [`Self::on_output_replaced`] delivers the replacement context.
    pub fn on_output_lost(&mut self) -> UnlockAction {
        let was_live = self.output_live;
        self.output_live = false;
        if !was_live {
            return UnlockAction::None;
        }
        match self.phase {
            UnlockPhase::Hidden => UnlockAction::None,
            UnlockPhase::Running => {
                self.pending_auto_resume = self.permitted;
                self.phase = UnlockPhase::Locked;
                UnlockAction::None
            }
            UnlockPhase::Resuming => {
                self.attempt += 1;
                self.phase = UnlockPhase::Locked;
                if self.permitted {
                    self.pending_auto_resume = true;
                    UnlockAction::None
                } else {
                    self.pending_auto_resume = false;
                    UnlockAction::NeedGesture
                }
            }
            UnlockPhase::Locked | UnlockPhase::Denied => UnlockAction::None,
        }
    }

    /// A replacement mixer output context is now live (`running` is its observed browser state).
    /// Any in-flight attempt belonged to the previous context and is superseded so its late
    /// settlement cannot clobber the new phase. A deferred permitted auto-resume starts now; a
    /// suspended replacement without prior permission starts at `Locked` (or stays `Hidden`) with
    /// `NeedGesture` when visible, never left at `Running` or `Resuming`.
    pub fn on_output_replaced(&mut self, running: bool) -> UnlockAction {
        self.output_live = true;
        let was_running_or_resuming = matches!(self.phase, UnlockPhase::Running | UnlockPhase::Resuming);
        if self.phase == UnlockPhase::Resuming {
            self.attempt += 1;
        }
        if self.phase == UnlockPhase::Hidden {
            return if running {
                UnlockAction::RequestSuspend
            } else {
                UnlockAction::None
            };
        }
        if running {
            self.pending_auto_resume = false;
            self.phase = UnlockPhase::Running;
            self.permitted = true;
            return UnlockAction::None;
        }
        let auto_resume = self.pending_auto_resume || (self.permitted && was_running_or_resuming);
        self.pending_auto_resume = false;
        if auto_resume {
            self.start_attempt()
        } else {
            self.phase = UnlockPhase::Locked;
            UnlockAction::NeedGesture
        }
    }

    /// Page visibility changed (`visibilitychange`, `freeze`/`resume`, `pagehide`/`pageshow`).
    /// Repeated reports of the same visibility are idempotent.
    pub fn on_visibility(&mut self, hidden: bool) -> UnlockAction {
        if hidden {
            if self.phase == UnlockPhase::Hidden {
                return UnlockAction::None;
            }
            let was_live = matches!(self.phase, UnlockPhase::Running | UnlockPhase::Resuming)
                || self.pending_auto_resume;
            self.resume_on_show = was_live;
            self.pending_auto_resume = false;
            // An outstanding resume is superseded: its settlement becomes stale.
            if self.phase == UnlockPhase::Resuming {
                self.attempt += 1;
            }
            self.phase = UnlockPhase::Hidden;
            if was_live && self.output_live {
                UnlockAction::RequestSuspend
            } else {
                UnlockAction::None
            }
        } else {
            if self.phase != UnlockPhase::Hidden {
                return UnlockAction::None;
            }
            if self.resume_on_show && self.permitted {
                self.resume_on_show = false;
                if self.output_live {
                    self.start_attempt()
                } else {
                    self.pending_auto_resume = true;
                    self.phase = UnlockPhase::Locked;
                    UnlockAction::None
                }
            } else {
                self.resume_on_show = false;
                self.pending_auto_resume = false;
                self.phase = UnlockPhase::Locked;
                UnlockAction::NeedGesture
            }
        }
    }

    /// The status for UI and the agent protocol.
    #[must_use]
    pub fn status(&self, sample_rate_hz: Option<u32>, held: usize, discarded: u64) -> AudioUnlockStatus {
        AudioUnlockStatus {
            backend: "web",
            audio_locked: self.audio_locked(),
            phase: self.phase,
            resume_attempts: self.resume_attempts,
            denials: self.denials,
            synthetic_refusals: self.synthetic_refusals,
            stale_results: self.stale_results,
            interruptions: self.interruptions,
            sample_rate_hz,
            held_one_shots: held,
            discarded_one_shots: discarded,
        }
    }
}

/// Bounds of the [`OneShotHold`] (spec 141 § 6: "bound/discard stale queued one-shots instead of
/// playing a startup burst").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OneShotHoldBounds {
    /// At most this many one-shots wait; a new one beyond it drops the oldest.
    pub capacity: usize,
    /// A one-shot queued more than this many drain frames before the release is stale.
    pub max_age_frames: u64,
    /// At most this many (the newest) one-shots start on release; older extras are dropped.
    pub max_release: usize,
}

impl Default for OneShotHoldBounds {
    /// 32 waiting, 12 drain frames old at most (0.2 s at 60 Hz), 8 started on release.
    fn default() -> Self {
        Self {
            capacity: 32,
            max_age_frames: 12,
            max_release: 8,
        }
    }
}

/// One-shots held while the output is locked, tagged with the drain frame they were queued in.
#[derive(Debug, Clone)]
pub struct OneShotHold<T> {
    bounds: OneShotHoldBounds,
    items: VecDeque<(u64, T)>,
    discarded: u64,
}

impl<T> Default for OneShotHold<T> {
    fn default() -> Self {
        Self::new(OneShotHoldBounds::default())
    }
}

impl<T> OneShotHold<T> {
    /// An empty hold with `bounds`.
    #[must_use]
    pub fn new(bounds: OneShotHoldBounds) -> Self {
        Self {
            bounds,
            items: VecDeque::new(),
            discarded: 0,
        }
    }

    /// The bounds in force.
    #[must_use]
    pub fn bounds(&self) -> OneShotHoldBounds {
        self.bounds
    }

    /// Replaces the bounds; a smaller capacity drops the oldest waiting entries now.
    pub fn set_bounds(&mut self, bounds: OneShotHoldBounds) {
        self.bounds = bounds;
        while self.items.len() > self.bounds.capacity {
            self.items.pop_front();
            self.discarded += 1;
        }
    }

    /// Entries waiting.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when nothing waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Entries dropped by any bound so far.
    #[must_use]
    pub fn discarded(&self) -> u64 {
        self.discarded
    }

    /// Holds `item`, queued in drain frame `frame`. A full hold drops its oldest entry.
    pub fn push(&mut self, frame: u64, item: T) {
        if self.bounds.capacity == 0 {
            self.discarded += 1;
            return;
        }
        if self.items.len() == self.bounds.capacity {
            self.items.pop_front();
            self.discarded += 1;
        }
        self.items.push_back((frame, item));
    }

    /// Releases the hold at drain frame `now`: entries older than `max_age_frames` are dropped,
    /// then only the newest `max_release` are returned (oldest first); the rest are dropped.
    pub fn release(&mut self, now: u64) -> Vec<T> {
        let max_age = self.bounds.max_age_frames;
        let mut fresh: Vec<T> = Vec::with_capacity(self.items.len());
        for (frame, item) in self.items.drain(..) {
            if now.saturating_sub(frame) > max_age {
                self.discarded += 1;
            } else {
                fresh.push(item);
            }
        }
        let extra = fresh.len().saturating_sub(self.bounds.max_release);
        if extra == 0 {
            return fresh;
        }
        self.discarded += extra as u64;
        fresh.split_off(extra)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_locked_and_only_trusted_gestures_resume() {
        let mut unlock = AudioUnlock::new();
        assert!(unlock.audio_locked());
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(
            unlock.on_activation(ActivationKind::Synthetic),
            Err(ActivationRefusal::Synthetic)
        );
        assert_eq!(
            unlock.phase(),
            UnlockPhase::Locked,
            "synthetic never moves the state"
        );
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Ok(UnlockAction::RequestResume { attempt: 1 })
        );
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Err(ActivationRefusal::ResumeInFlight)
        );
        assert_eq!(unlock.on_resume_settled(1, true), UnlockAction::None);
        assert!(!unlock.audio_locked());
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Err(ActivationRefusal::AlreadyRunning)
        );
        let status = unlock.status(Some(44_100), 0, 0);
        assert_eq!(status.synthetic_refusals, 1);
        assert_eq!(status.resume_attempts, 1);
        assert_eq!(status.sample_rate_hz, Some(44_100));
        assert_eq!(status.backend, "web");
    }

    #[test]
    fn denial_is_visible_and_the_next_gesture_retries() {
        let mut unlock = AudioUnlock::new();
        assert!(matches!(
            unlock.on_activation(ActivationKind::Trusted),
            Ok(UnlockAction::RequestResume { attempt: 1 })
        ));
        assert_eq!(unlock.on_resume_settled(1, false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Denied);
        assert!(unlock.audio_locked());
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Ok(UnlockAction::RequestResume { attempt: 2 })
        );
        assert_eq!(unlock.on_resume_settled(2, true), UnlockAction::None);
        let status = unlock.status(None, 0, 0);
        assert_eq!((status.denials, status.resume_attempts), (1, 2));
    }

    #[test]
    fn a_stale_settlement_cannot_undo_a_newer_state() {
        let mut unlock = AudioUnlock::new();
        let _ = unlock.on_activation(ActivationKind::Trusted);
        // Hidden before attempt 1 settles: the attempt is superseded.
        assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
        assert_eq!(unlock.on_resume_settled(1, true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Hidden, "stale success ignored");
        // Never permitted (attempt 1 never counted): visible again asks for a gesture.
        assert_eq!(unlock.on_visibility(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        // A late denial for attempt 1 after attempt 3 succeeded changes nothing.
        let action = unlock.on_activation(ActivationKind::Trusted);
        let Ok(UnlockAction::RequestResume { attempt }) = action else {
            panic!("expected a resume, got {action:?}");
        };
        assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
        assert_eq!(unlock.on_resume_settled(1, false), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);
        assert_eq!(unlock.status(None, 0, 0).stale_results, 2);
    }

    #[test]
    fn hidden_suspends_and_visible_resumes_only_when_permitted() {
        let mut unlock = AudioUnlock::new();
        let _ = unlock.on_activation(ActivationKind::Trusted);
        let _ = unlock.on_resume_settled(1, true);
        assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
        assert_eq!(unlock.on_visibility(true), UnlockAction::None, "idempotent hide");
        assert!(unlock.audio_locked());
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Err(ActivationRefusal::Hidden)
        );
        assert_eq!(
            unlock.on_visibility(false),
            UnlockAction::RequestResume { attempt: 2 }
        );
        assert_eq!(unlock.on_visibility(false), UnlockAction::None, "idempotent show");
        // The browser refuses the gestureless resume: back to needing a gesture.
        assert_eq!(unlock.on_resume_settled(2, false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Denied);
    }

    #[test]
    fn a_locked_page_hidden_and_shown_still_needs_a_gesture() {
        let mut unlock = AudioUnlock::new();
        assert_eq!(unlock.on_visibility(true), UnlockAction::None);
        assert_eq!(unlock.on_visibility(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(unlock.status(None, 0, 0).resume_attempts, 0);
    }

    #[test]
    fn a_browser_interruption_relocks_and_counts() {
        let mut unlock = AudioUnlock::new();
        let _ = unlock.on_activation(ActivationKind::Trusted);
        let _ = unlock.on_resume_settled(1, true);
        assert_eq!(unlock.on_context_state(false), UnlockAction::NeedGesture);
        assert!(unlock.audio_locked());
        assert_eq!(unlock.on_context_state(false), UnlockAction::None);
        assert_eq!(unlock.status(None, 0, 0).interruptions, 1);
        assert_eq!(unlock.on_context_state(true), UnlockAction::None);
        assert!(!unlock.audio_locked());
    }

    #[test]
    fn the_hold_drops_stale_and_bursting_one_shots() {
        let mut hold = OneShotHold::new(OneShotHoldBounds {
            capacity: 4,
            max_age_frames: 3,
            max_release: 2,
        });
        for frame in 0..6u64 {
            hold.push(frame, frame);
        }
        assert_eq!(hold.len(), 4, "capacity bound");
        assert_eq!(hold.discarded(), 2);
        // At frame 7: entries 2 and 3 are older than 3 frames; 4 and 5 remain and fit the release.
        assert_eq!(hold.release(7), vec![4, 5]);
        assert_eq!(hold.discarded(), 4);
        assert!(hold.is_empty());
        for frame in 10..14u64 {
            hold.push(frame, frame);
        }
        // All fresh at 13, but only the newest two start.
        assert_eq!(hold.release(13), vec![12, 13]);
        assert_eq!(hold.discarded(), 6);
    }

    #[test]
    fn a_zero_capacity_hold_discards_everything() {
        let mut hold = OneShotHold::new(OneShotHoldBounds {
            capacity: 0,
            max_age_frames: 10,
            max_release: 10,
        });
        hold.push(0, ());
        assert!(hold.is_empty());
        assert_eq!(hold.discarded(), 1);
        let mut hold: OneShotHold<u8> = OneShotHold::default();
        for i in 0..10 {
            hold.push(0, i);
        }
        hold.set_bounds(OneShotHoldBounds {
            capacity: 3,
            ..OneShotHoldBounds::default()
        });
        assert_eq!(hold.len(), 3);
        assert_eq!(hold.release(0), vec![7, 8, 9]);
    }

    #[test]
    fn hide_closes_output_and_show_defers_auto_resume_until_rebuilt() {
        let mut unlock = AudioUnlock::new();
        let Ok(UnlockAction::RequestResume { attempt }) = unlock.on_activation(ActivationKind::Trusted)
        else {
            panic!("first trusted gesture resumes");
        };
        assert_eq!(unlock.on_resume_settled(attempt, true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);

        // Tab hide suspends; then the output gate drops and closes the context.
        assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
        assert_eq!(unlock.on_output_lost(), UnlockAction::None);
        assert!(!unlock.output_live());
        assert_eq!(unlock.phase(), UnlockPhase::Hidden);

        // Tab show runs BEFORE the output gate rebuilds the stream: do not call resume() on a
        // closed context and do not record a denial.
        assert_eq!(unlock.on_visibility(false), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert!(unlock.audio_locked());
        assert_eq!(unlock.status(None, 0, 0).denials, 0);

        // The output gate rebuilds a suspended replacement context: the deferred permitted
        // auto-resume now runs with no extra gesture.
        assert_eq!(
            unlock.on_output_replaced(false),
            UnlockAction::RequestResume { attempt: 2 }
        );
        assert!(unlock.output_live());
        assert_eq!(unlock.phase(), UnlockPhase::Resuming);
        assert_eq!(unlock.on_resume_settled(2, true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);
        assert_eq!(unlock.status(None, 0, 0).denials, 0);

        // A following browser interruption on the replacement context still relocks.
        assert_eq!(unlock.on_context_state(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(unlock.status(None, 0, 0).interruptions, 1);
    }

    #[test]
    fn in_flight_resume_on_closed_output_is_stale_not_a_denial() {
        let mut unlock = AudioUnlock::new();
        let Ok(UnlockAction::RequestResume { attempt: 1 }) = unlock.on_activation(ActivationKind::Trusted)
        else {
            panic!("first resume");
        };
        assert_eq!(unlock.on_resume_settled(1, true), UnlockAction::None);
        // Hide then show while context is still open, starting attempt 2; then the context closes
        // before attempt 2 settles.
        assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
        assert_eq!(
            unlock.on_visibility(false),
            UnlockAction::RequestResume { attempt: 2 }
        );
        assert_eq!(unlock.on_output_lost(), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        // The closed context's rejected promise settles late: stale, never a denial.
        assert_eq!(unlock.on_resume_settled(2, false), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        let status = unlock.status(None, 0, 0);
        assert_eq!(status.denials, 0);
        assert_eq!(status.stale_results, 1);
        // When the replacement context arrives suspended, auto-resume fires on a fresh attempt.
        assert_eq!(
            unlock.on_output_replaced(false),
            UnlockAction::RequestResume { attempt: 4 }
        );
        assert_eq!(unlock.on_resume_settled(4, true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);
        assert_eq!(unlock.status(None, 0, 0).denials, 0);
    }

    #[test]
    fn unpermitted_replacement_context_starts_locked_with_need_gesture() {
        // Case 1: never unlocked, hidden, closed, shown, rebuilt suspended.
        let mut unlock = AudioUnlock::new();
        assert_eq!(unlock.on_visibility(true), UnlockAction::None);
        assert_eq!(unlock.on_output_lost(), UnlockAction::None);
        assert_eq!(unlock.on_visibility(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.on_output_replaced(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(unlock.status(None, 0, 0).resume_attempts, 0);

        // Case 2: first unpermitted gesture in flight when the context is replaced directly.
        let mut unlock = AudioUnlock::new();
        assert_eq!(
            unlock.on_activation(ActivationKind::Trusted),
            Ok(UnlockAction::RequestResume { attempt: 1 })
        );
        assert_eq!(unlock.on_output_replaced(false), UnlockAction::NeedGesture);
        assert_eq!(
            unlock.phase(),
            UnlockPhase::Locked,
            "suspended replacement never left at Running or Resuming"
        );
        assert_eq!(unlock.on_resume_settled(1, false), UnlockAction::None);
        let status = unlock.status(None, 0, 0);
        assert_eq!(status.denials, 0);
        assert_eq!(status.stale_results, 1);
    }

    #[test]
    fn already_running_replacement_context_resumes_without_extra_gesture() {
        let mut unlock = AudioUnlock::new();
        let _ = unlock.on_activation(ActivationKind::Trusted);
        let _ = unlock.on_resume_settled(1, true);
        assert_eq!(unlock.on_visibility(true), UnlockAction::RequestSuspend);
        assert_eq!(unlock.on_output_lost(), UnlockAction::None);
        assert_eq!(unlock.on_visibility(false), UnlockAction::None);
        // Chrome with sticky user activation may start the replacement context already running.
        assert_eq!(unlock.on_output_replaced(true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);
        assert_eq!(unlock.status(None, 0, 0).denials, 0);
        // Still relocks on a subsequent interruption.
        assert_eq!(unlock.on_context_state(false), UnlockAction::NeedGesture);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(unlock.status(None, 0, 0).interruptions, 1);
    }

    #[test]
    fn visible_output_drop_and_rebuild_auto_resumes_and_handles_rehide_before_rebuild() {
        let mut unlock = AudioUnlock::new();
        let _ = unlock.on_activation(ActivationKind::Trusted);
        let _ = unlock.on_resume_settled(1, true);
        // Output dropped while visible (e.g. AudioThrottle), then page hides before rebuild.
        assert_eq!(unlock.on_output_lost(), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Locked);
        assert_eq!(
            unlock.on_visibility(true),
            UnlockAction::None,
            "do not suspend a dead context"
        );
        // Replacement arrives while still hidden and already running -> suspend it.
        assert_eq!(unlock.on_output_replaced(true), UnlockAction::RequestSuspend);
        assert_eq!(unlock.phase(), UnlockPhase::Hidden);
        // Show again now that the live replacement exists -> auto-resumes without a gesture.
        assert_eq!(
            unlock.on_visibility(false),
            UnlockAction::RequestResume { attempt: 2 }
        );
        assert_eq!(unlock.on_resume_settled(2, true), UnlockAction::None);
        assert_eq!(unlock.phase(), UnlockPhase::Running);
        assert_eq!(unlock.status(None, 0, 0).denials, 0);
    }
}
