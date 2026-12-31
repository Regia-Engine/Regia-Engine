// SPDX-License-Identifier: MPL-2.0
//! Whether the app still draws frames, as seen from a connection thread (ADR-16903).
//!
//! Requests are answered by the app thread between frames, and a capture waits for a later frame.
//! When no frames come (a minimized or occluded window, a blocked present, a stalled app thread) such
//! a request used to hold its caller until the request timeout. The app thread marks its progress on a
//! [`FrameClock`]; the connection that waits for a frame-bound request (`needs_frame`) gives up after
//! [`NO_FRAME_AFTER`] without progress, answers `no_frame`, and withdraws the request, so it does not
//! run when frames come back.
//!
//! Three states are not a stall: the app has not drawn its first frames yet (start-up has its own,
//! longer waits), the app thread is answering requests right now, and a frame is in progress for a
//! caller that asked for more time with `params.timeout_ms`.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::protocol::{self, RpcError};

/// How long a frame-bound request waits without any frame progress. Below 2 s, so the answer is with
/// the caller within 2 s.
pub const NO_FRAME_AFTER: Duration = Duration::from_millis(1800);

/// How often a waiting connection looks again while the clock says "not a stall" (see the module docs).
const RECHECK: Duration = Duration::from_millis(100);

/// Frames an app draws before a missing frame counts as a stall.
const STARTED_AFTER: u64 = 2;

/// Methods whose answer waits for a frame the app has yet to draw.
const FRAME_BOUND: [&str; 8] = [
    "demo.screenshot_at",
    "feedback.capture",
    "play.frame",
    "seeing.capture_sequence",
    "seeing.contact_sheet",
    "seeing.flash_check",
    "seeing.screenshot",
    "telemetry.screenshot_mark",
];

/// Whether a call of `method` waits for a drawn frame; `agent.call_tool` counts as its target.
pub(crate) fn needs_frame(method: &str, params: &Value) -> bool {
    if method == "agent.call_tool" {
        return crate::agent_tools::resolve_call_target(params)
            .is_ok_and(|(target, _)| FRAME_BOUND.contains(&target.as_str()));
    }
    FRAME_BOUND.contains(&method)
}

/// The app thread's frame progress, shared with the connection threads. Cloning shares the clock.
#[derive(Clone, Default)]
pub struct FrameClock(Arc<Mutex<Progress>>);

#[derive(Clone, Copy, Default)]
struct Progress {
    /// Counts every mark; a waiter compares it to see that nothing moved.
    marks: u64,
    /// When the last mark was made.
    marked_at: Option<Instant>,
    /// Frames that reached request dispatch.
    frames: u64,
    /// The app thread is between request dispatch and the end of the frame's `Last` schedule.
    in_app_frame: bool,
    /// Open [`HostFrame`] guards.
    host_frames: u32,
    /// The app thread is inside a request drain ([`DispatchGuard`]).
    dispatching: u32,
}

impl Progress {
    fn in_frame(&self) -> bool {
        self.in_app_frame || self.host_frames > 0
    }

    fn mark(&mut self, now: Instant) {
        self.marks = self.marks.wrapping_add(1);
        self.marked_at = Some(now);
    }
}

impl FrameClock {
    fn read(&self) -> Progress {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut Progress)) {
        let mut progress = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut progress);
        progress.mark(Instant::now());
    }

    /// A frame reached request dispatch.
    pub(crate) fn frame_started(&self) {
        self.update(|p| {
            p.frames = p.frames.saturating_add(1);
            p.in_app_frame = true;
        });
    }

    /// The frame's schedules ran to the end.
    pub(crate) fn frame_ended(&self) {
        self.update(|p| p.in_app_frame = false);
    }

    /// Marks the app thread as answering requests until the guard drops.
    #[must_use]
    pub fn dispatching(&self) -> DispatchGuard {
        self.update(|p| p.dispatching = p.dispatching.saturating_add(1));
        DispatchGuard(self.clone())
    }

    /// [`FrameClock::dispatching`] for a host that drains its own inbox once per frame outside the
    /// app's schedules: the drain counts as a drawn frame's dispatch.
    #[must_use]
    pub fn host_drain(&self) -> DispatchGuard {
        self.update(|p| p.frames = p.frames.saturating_add(1));
        self.dispatching()
    }

    /// Marks a whole host frame, for a host that draws or presents outside `App::update` (the editor):
    /// a caller that passed a longer `timeout_ms` waits while the guard lives.
    #[must_use]
    pub fn host_frame(&self) -> HostFrame {
        self.update(|p| p.host_frames = p.host_frames.saturating_add(1));
        HostFrame(self.clone())
    }
}

/// See [`FrameClock::dispatching`].
pub struct DispatchGuard(FrameClock);

impl Drop for DispatchGuard {
    fn drop(&mut self) {
        self.0.update(|p| p.dispatching = p.dispatching.saturating_sub(1));
    }
}

/// See [`FrameClock::host_frame`].
pub struct HostFrame(FrameClock);

impl Drop for HostFrame {
    fn drop(&mut self) {
        self.0.update(|p| p.host_frames = p.host_frames.saturating_sub(1));
    }
}

/// One connection's wait for a frame-bound request.
pub(crate) struct FrameWatch {
    clock: FrameClock,
    since: Instant,
    /// The caller asked for more than [`NO_FRAME_AFTER`]: a frame in progress is waited out.
    patient: bool,
}

/// What a [`FrameWatch`] says at one moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Look {
    /// Not a stall yet; look again after this long.
    Wait(Duration),
    /// No progress for [`NO_FRAME_AFTER`].
    Stalled(Stall),
}

/// A stall a [`FrameWatch`] saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stall {
    marks: u64,
    in_frame: bool,
    waited: Duration,
}

impl FrameWatch {
    /// The watch for a request that arrived at `since`, or `None` when the method needs no frame.
    /// `patient` is set when an enclosing list already asked for more time.
    pub(crate) fn new(
        clock: Option<&FrameClock>,
        method: &str,
        params: &Value,
        patient: bool,
        since: Instant,
    ) -> Option<Self> {
        let clock = clock.filter(|_| needs_frame(method, params))?.clone();
        Some(Self {
            clock,
            since,
            patient: patient || asks_for_more_time(params),
        })
    }

    pub(crate) fn look(&self, now: Instant) -> Look {
        let progress = self.clock.read();
        if progress.frames < STARTED_AFTER
            || progress.dispatching > 0
            || (self.patient && progress.in_frame())
        {
            return Look::Wait(RECHECK);
        }
        let from = progress.marked_at.map_or(self.since, |at| at.max(self.since));
        let waited = now.saturating_duration_since(from);
        if waited < NO_FRAME_AFTER {
            return Look::Wait(NO_FRAME_AFTER - waited);
        }
        Look::Stalled(Stall {
            marks: progress.marks,
            in_frame: progress.in_frame(),
            waited,
        })
    }

    /// Whether the app thread has still not moved since `stall`. Called under the lock that request
    /// dispatch takes after it marks the clock, so a "yes" means dispatch will see the withdrawal.
    pub(crate) fn still_stalled(&self, stall: Stall) -> bool {
        let progress = self.clock.read();
        progress.marks == stall.marks && progress.dispatching == 0
    }
}

/// Whether `params.timeout_ms` asks for more than [`NO_FRAME_AFTER`].
pub(crate) fn asks_for_more_time(params: &Value) -> bool {
    crate::params::opt_u64(params, "timeout_ms")
        .ok()
        .flatten()
        .is_some_and(|ms| u128::from(ms) > NO_FRAME_AFTER.as_millis())
}

impl Stall {
    /// The caller's answer.
    pub(crate) fn error(self, method: &str) -> RpcError {
        let waited = self.waited.as_millis();
        let (what, hint) = if self.in_frame {
            (
                format!("the frame in progress has not finished after {waited} ms"),
                "the app thread is blocked or the frame is very long; pass params.timeout_ms to wait it out",
            )
        } else {
            (
                format!("the app drew no frame for {waited} ms"),
                "the window may be minimized, covered or suspended; bring it back, then send the request again",
            )
        };
        crate::error_codes::with_code(
            RpcError::new(
                protocol::TIMEOUT,
                "F0006",
                format!("{method} needs a frame, but {what}; the request was withdrawn and will not run"),
                hint,
            ),
            "no_frame",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn started() -> FrameClock {
        let clock = FrameClock::default();
        for _ in 0..STARTED_AFTER {
            clock.frame_started();
            clock.frame_ended();
        }
        clock
    }

    fn watch(clock: &FrameClock, params: &Value) -> FrameWatch {
        FrameWatch::new(Some(clock), "seeing.screenshot", params, false, Instant::now()).expect("frame-bound")
    }

    /// A moment past the limit, whatever was marked before.
    fn later() -> Instant {
        Instant::now() + NO_FRAME_AFTER
    }

    #[test]
    fn only_methods_that_wait_for_a_frame_are_watched() {
        assert!(needs_frame("seeing.screenshot", &json!({})));
        assert!(!needs_frame("agent.hello", &json!({})));
        assert!(needs_frame(
            "agent.call_tool",
            &json!({ "name": "seeing.screenshot" })
        ));
        assert!(!needs_frame("agent.call_tool", &json!({ "name": "agent.hello" })));
        assert!(!needs_frame("agent.call_tool", &json!({})));
        // `telemetry.screenshot_mark` is an extension method the plugin installs.
        let extensions = crate::builtin_extension_methods();
        for method in FRAME_BOUND {
            assert!(
                crate::schema::method(method).is_some() || extensions.contains(&method),
                "{method} is not a method"
            );
        }
    }

    #[test]
    fn stopped_frames_are_a_stall_after_the_limit_and_not_before() {
        let clock = started();
        let watch = watch(&clock, &json!({}));
        assert!(matches!(watch.look(Instant::now()), Look::Wait(left) if left <= NO_FRAME_AFTER));
        let Look::Stalled(stall) = watch.look(later()) else {
            panic!("no frame since the limit");
        };
        assert!(watch.still_stalled(stall));
        clock.frame_started();
        assert!(!watch.still_stalled(stall), "a frame came back");
    }

    #[test]
    fn an_app_that_is_starting_or_answering_is_not_stalled() {
        let new = FrameClock::default();
        new.frame_started();
        new.frame_ended();
        assert_eq!(watch(&new, &json!({})).look(later()), Look::Wait(RECHECK));

        let clock = started();
        let watch = watch(&clock, &json!({}));
        let Look::Stalled(before) = watch.look(later()) else {
            panic!("stalled");
        };
        let guard = clock.dispatching();
        assert_eq!(watch.look(later()), Look::Wait(RECHECK));
        assert!(!watch.still_stalled(before), "dispatch may be taking the request");
        drop(guard);
        assert!(matches!(watch.look(later()), Look::Stalled(_)));
    }

    #[test]
    fn a_long_frame_is_waited_out_only_when_the_caller_asked() {
        let clock = started();
        let impatient = watch(&clock, &json!({ "timeout_ms": 1000 }));
        let patient = watch(&clock, &json!({ "timeout_ms": 60_000 }));
        let frame = clock.host_frame();
        assert!(matches!(impatient.look(later()), Look::Stalled(stall) if stall.in_frame));
        assert_eq!(patient.look(later()), Look::Wait(RECHECK));
        drop(frame);
        assert!(matches!(patient.look(later()), Look::Stalled(stall) if !stall.in_frame));
    }

    #[test]
    fn the_answer_names_its_code() {
        let clock = started();
        let Look::Stalled(stall) = watch(&clock, &json!({})).look(later()) else {
            panic!("stalled");
        };
        let error = stall.error("seeing.screenshot");
        assert_eq!(error.code, protocol::TIMEOUT);
        assert_eq!(error.data.expect("data")["error_code"], json!("no_frame"));
    }
}
