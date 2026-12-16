// SPDX-License-Identifier: MPL-2.0
//! Ranged clip notifies (ANI-06): begin, tick and end events for notifies with a duration.
//!
//! A ranged notify covers the clip-time window `[time, time + duration]`. Per clip instance each
//! window is idle or active. Playback entering the window (crossing its start edge playing
//! forward, its end edge in reverse, or landing inside it) fires a begin; every evaluation that
//! leaves it active fires one tick with the time spent in the window and the progress through it;
//! leaving fires an end.
//!
//! Pairing rule: every begin gets exactly one end. The end's `interrupted` flag is `false` only
//! when playback passed the window's far edge; every other way out (the clip is no longer
//! evaluated, its weight fell under the notify threshold, the playhead jumped out, the clip asset
//! was replaced, the rig was removed, or the per-rig cap pushed it out) ends it with `true`.
//!
//! [`window_events_in_step`] is the pure per-step rule; [`NotifyWindowTracker`] keeps one rig's
//! active windows across evaluations and applies the pairing rule.

use crate::clip::{AnimationClip, ClipStep, MAX_NOTIFY_REPEATS};

/// Most ranged notifies one rig can have active at once. Beginning one more ends the oldest
/// (interrupted) and counts an overflow; this is a safety bound, not a design target.
pub const MAX_ACTIVE_WINDOWS: usize = 64;

/// What happened to a ranged notify's window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NotifyWindowPhase {
    /// Playback entered the window.
    Begin,
    /// Playback is inside the window after this evaluation.
    Tick {
        /// Seconds of clip time from the window's start to the playhead.
        elapsed: f32,
        /// `elapsed / duration`, in `[0, 1]`: rises playing forward, falls in reverse.
        progress: f32,
    },
    /// The window closed.
    End {
        /// `false` when playback passed the window's far edge; `true` for any other reason.
        interrupted: bool,
    },
}

impl NotifyWindowPhase {
    /// Lowercase phase name (`begin`, `tick`, `end`), as the agent protocol reports it.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Begin => "begin",
            Self::Tick { .. } => "tick",
            Self::End { .. } => "end",
        }
    }
}

/// One window event of one clip, from [`window_events_in_step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowEvent {
    /// Index of the notify in [`AnimationClip::notifies`].
    pub notify: usize,
    /// What happened.
    pub phase: NotifyWindowPhase,
}

/// The ranged window `[start, end]` of notify `index`, or `None` for an instant notify (no
/// duration, a duration of zero, or one below float resolution at its start time). A window
/// running past the clip's end (a validation error) is cut at the end, so the laps of a looping
/// clip never overlap.
fn window(clip: &AnimationClip, index: usize) -> Option<(f32, f32)> {
    let notify = clip.notifies.get(index)?;
    if !notify.is_ranged() || !notify.time.is_finite() {
        return None;
    }
    let mut end = notify.end_time();
    if clip.duration.is_finite() && clip.duration > 0.0 {
        end = end.min(clip.duration);
    }
    (end > notify.time).then_some((notify.time, end))
}

/// Window events of `clip` for one playback `step`, in playback order.
///
/// `active` lists the notify indices whose windows are active before the step and is updated to
/// those active after it. `include_start` treats a window edge exactly at `step.prev` as crossed
/// (the first evaluation of a clip that just started). Events at the same clip time are ordered
/// ends first, then begins, then ticks; ticks always come last, one per window still active.
///
/// - A window active before the step whose range does not hold `step.prev` was jumped out of
///   (a seek or a section jump): it ends interrupted before anything else.
/// - A step that crosses a whole window fires its begin and its end, and no tick.
/// - A looping step closes a window at its far edge and opens the next lap's copy separately;
///   at most [`MAX_NOTIFY_REPEATS`] laps of one window fire per step.
pub fn window_events_in_step(
    clip: &AnimationClip,
    step: &ClipStep,
    include_start: bool,
    active: &mut Vec<usize>,
    out: &mut Vec<WindowEvent>,
) {
    let first = out.len();
    let duration = clip.duration;
    let looping = step.loops != 0 && duration.is_finite() && duration > 0.0;
    let a = step.prev;
    let b = if looping {
        step.time + step.loops as f32 * duration
    } else {
        step.time
    };
    let forward = b >= a;
    // Mirror reverse playback onto a forward clock: the window `[s, e]` becomes `[-e, -s]`.
    let dir = if forward { 1.0 } else { -1.0 };
    let (a_f, b_f) = (a * dir, b * dir);
    // Ordering keys (forward clock time, rank): end 0, begin 1, tick 2.
    let mut keyed: Vec<(f32, u8, WindowEvent)> = Vec::new();

    // Windows jumped out of before the step.
    active.retain(|&index| {
        let inside = window(clip, index).is_some_and(|(s, e)| a >= s && a <= e);
        if !inside {
            keyed.push((
                f32::NEG_INFINITY,
                0,
                WindowEvent {
                    notify: index,
                    phase: NotifyWindowPhase::End { interrupted: true },
                },
            ));
        }
        inside
    });

    for index in 0..clip.notifies.len() {
        let Some((s, e)) = window(clip, index) else {
            continue;
        };
        let length = e - s;
        let (s_f, e_f) = if forward { (s, e) } else { (-e, -s) };
        let period = if looping { duration } else { 0.0 };
        let mut was_active = active.contains(&index);
        // Laps `j` whose copy `[s_f + j·p, e_f + j·p)` holds `a_f` or meets `(a_f, b_f]`.
        // When `was_active` is true, `active.retain` already verified `a` is inside `[s, e]`,
        // so `a_f` lies in `[s_f, e_f]` and lap 0 is the active copy (including at `a_f == e_f`).
        let (j_lo, j_hi) = if period > 0.0 {
            let lo = if was_active {
                0.0
            } else {
                ((a_f - e_f) / period).floor() + 1.0
            };
            (lo, ((b_f - s_f) / period).floor())
        } else {
            (0.0, 0.0)
        };
        let mut j = j_lo;
        let mut laps = 0;
        let mut active_after = false;
        let mut lap_start = s_f;
        while j <= j_hi && laps < MAX_NOTIFY_REPEATS {
            let start = s_f + j * period;
            let end = e_f + j * period;
            j += 1.0;
            laps += 1;
            if end < a_f || start > b_f || (end == a_f && !was_active) {
                continue;
            }
            let continuing = was_active && start <= a_f && a_f <= end;
            if continuing {
                was_active = false;
            } else if was_active {
                keyed.push((
                    a_f,
                    0,
                    WindowEvent {
                        notify: index,
                        phase: NotifyWindowPhase::End { interrupted: true },
                    },
                ));
                was_active = false;
            }
            if !continuing {
                let crossed = start > a_f || (start == a_f && (include_start || b_f > a_f));
                let landed_inside = start < a_f && a_f < end;
                if !(crossed || landed_inside) {
                    continue;
                }
                keyed.push((
                    start.max(a_f),
                    1,
                    WindowEvent {
                        notify: index,
                        phase: NotifyWindowPhase::Begin,
                    },
                ));
            }
            if end <= b_f {
                keyed.push((
                    end,
                    0,
                    WindowEvent {
                        notify: index,
                        phase: NotifyWindowPhase::End { interrupted: false },
                    },
                ));
            } else {
                active_after = true;
                lap_start = start;
            }
        }
        if was_active {
            keyed.push((
                a_f,
                0,
                WindowEvent {
                    notify: index,
                    phase: NotifyWindowPhase::End { interrupted: true },
                },
            ));
        }
        if active_after {
            let elapsed_f = (b_f - lap_start).clamp(0.0, length);
            // Elapsed is measured from the window's start edge in clip time, so in reverse it is
            // the length minus the distance travelled from the end edge.
            let elapsed = if forward { elapsed_f } else { length - elapsed_f };
            keyed.push((
                f32::INFINITY,
                2,
                WindowEvent {
                    notify: index,
                    phase: NotifyWindowPhase::Tick {
                        elapsed,
                        progress: (elapsed / length).clamp(0.0, 1.0),
                    },
                },
            ));
            if !active.contains(&index) {
                active.push(index);
            }
        } else {
            active.retain(|&i| i != index);
        }
    }
    keyed.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
    out.extend(keyed.into_iter().map(|(_, _, event)| event));
    debug_assert!(out[first..].iter().all(|e| e.notify < clip.notifies.len()));
}

/// One rig's window event, with what a listener needs to tell windows apart.
#[derive(Clone, Debug, PartialEq)]
pub struct FiredWindow {
    /// Name of the clip the notify belongs to.
    pub clip: String,
    /// Index of the notify in the clip's notify list.
    pub index: u32,
    /// Notify name.
    pub name: String,
    /// Notify payload.
    pub payload: Option<String>,
    /// Begin time of the window in clip seconds.
    pub start: f32,
    /// Window length in clip seconds.
    pub duration: f32,
    /// What happened.
    pub phase: NotifyWindowPhase,
}

#[derive(Clone, Debug)]
struct ActiveWindow {
    /// Clip instance slot ([`crate::eval::ClipState::window_slot`]).
    slot: u32,
    /// Address of the clip evaluated, so a replaced (hot-reloaded) clip ends its old windows.
    clip_key: usize,
    /// Copy of the event fields an interrupted end must still report.
    fired: FiredWindow,
    /// Whether the window's clip instance was evaluated in the current rig evaluation.
    seen: bool,
}

/// One rig's active ranged-notify windows across evaluations (see the module docs).
#[derive(Clone, Debug, Default)]
pub struct NotifyWindowTracker {
    active: Vec<ActiveWindow>,
    next_slot: u32,
    overflows: u32,
    eval_start: Option<usize>,
    scratch_indices: Vec<usize>,
    scratch_events: Vec<WindowEvent>,
}

impl NotifyWindowTracker {
    /// Windows active now.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// How many windows the [`MAX_ACTIVE_WINDOWS`] cap has ended early so far.
    #[must_use]
    pub fn overflows(&self) -> u32 {
        self.overflows
    }

    /// The `(clip, index, name)` of every active window, oldest first.
    pub fn active_windows(&self) -> impl Iterator<Item = (&str, u32, &str)> {
        self.active
            .iter()
            .map(|w| (w.fired.clip.as_str(), w.fired.index, w.fired.name.as_str()))
    }

    /// Advance the windows of one evaluated clip instance by `step`. `slot` is the instance's
    /// [`crate::eval::ClipState::window_slot`] (0 = not yet assigned; one is assigned here).
    /// `audible` is `false` when the clip's effective weight is under the notify threshold, which
    /// ends its active windows interrupted and begins none.
    pub fn step_clip(
        &mut self,
        clip: &AnimationClip,
        slot: &mut u32,
        step: &ClipStep,
        include_start: bool,
        audible: bool,
        out: &mut Vec<FiredWindow>,
    ) {
        if self.eval_start.is_none() {
            self.eval_start = Some(out.len());
        }
        if *slot == 0 {
            self.next_slot = self.next_slot.wrapping_add(1).max(1);
            *slot = self.next_slot;
        }
        let slot = *slot;
        let clip_key = std::ptr::from_ref(clip) as usize;
        // If this clip slot was hot-reloaded or swapped to a different clip asset, end the old
        // clip's active windows before beginning any windows on the replacement clip.
        self.end_where(out, |w| w.slot == slot && w.clip_key != clip_key);
        let mut indices = std::mem::take(&mut self.scratch_indices);
        indices.clear();
        for w in &mut self.active {
            if w.slot == slot && w.clip_key == clip_key {
                w.seen = true;
                indices.push(w.fired.index as usize);
            }
        }
        if !audible {
            self.end_where(out, |w| w.slot == slot && w.clip_key == clip_key);
            self.scratch_indices = indices;
            return;
        }
        if indices.is_empty() && !clip.notifies.iter().any(crate::clip::Notify::is_ranged) {
            self.scratch_indices = indices;
            return;
        }
        let mut events = std::mem::take(&mut self.scratch_events);
        events.clear();
        window_events_in_step(clip, step, include_start, &mut indices, &mut events);
        for event in &events {
            let Some(notify) = clip.notifies.get(event.notify) else {
                continue;
            };
            let fired = FiredWindow {
                clip: clip.name.clone(),
                index: event.notify as u32,
                name: notify.name.clone(),
                payload: notify.payload.clone(),
                start: notify.time,
                duration: notify.end_time() - notify.time,
                phase: event.phase,
            };
            match event.phase {
                NotifyWindowPhase::Begin => {
                    if self.active.len() >= MAX_ACTIVE_WINDOWS {
                        let oldest = self.active.remove(0);
                        self.overflows = self.overflows.saturating_add(1);
                        tracing::debug!(
                            target: "regia_animation",
                            "ranged notify cap ({MAX_ACTIVE_WINDOWS}) reached: ending {:?}",
                            oldest.fired.name
                        );
                        out.push(FiredWindow {
                            phase: NotifyWindowPhase::End { interrupted: true },
                            ..oldest.fired
                        });
                    }
                    self.active.push(ActiveWindow {
                        slot,
                        clip_key,
                        fired: fired.clone(),
                        seen: true,
                    });
                    out.push(fired);
                }
                NotifyWindowPhase::End { .. } => {
                    let position = self.active.iter().position(|w| {
                        w.slot == slot && w.clip_key == clip_key && w.fired.index as usize == event.notify
                    });
                    // A window the cap already ended has had its end; never send a second one.
                    if let Some(position) = position {
                        self.active.remove(position);
                        out.push(fired);
                    }
                }
                NotifyWindowPhase::Tick { .. } => {
                    let open = self.active.iter().any(|w| {
                        w.slot == slot && w.clip_key == clip_key && w.fired.index as usize == event.notify
                    });
                    if open {
                        out.push(fired);
                    }
                }
            }
        }
        self.scratch_events = events;
        self.scratch_indices = indices;
    }

    /// Close the rig evaluation: every window whose clip instance was not evaluated (a state
    /// left, a transition finished, a node removed, a clip replaced) ends interrupted, ordered
    /// before any events emitted by newly evaluated clips in this evaluation so a re-entered clip
    /// sees its old window close before the new one opens.
    pub fn finish(&mut self, out: &mut Vec<FiredWindow>) {
        let mark = self
            .eval_start
            .take()
            .filter(|&m| m <= out.len())
            .unwrap_or(out.len());
        let before_ends = out.len();
        self.end_where(out, |w| !w.seen);
        let added = out.len() - before_ends;
        if added > 0 && mark < before_ends {
            out[mark..].rotate_right(added);
        }
        for w in &mut self.active {
            w.seen = false;
        }
    }

    /// End every active window interrupted (the rig or its animator is going away, or playback
    /// was reset).
    pub fn end_all(&mut self, out: &mut Vec<FiredWindow>) {
        self.eval_start = None;
        self.end_where(out, |_| true);
    }

    fn end_where(&mut self, out: &mut Vec<FiredWindow>, mut pred: impl FnMut(&ActiveWindow) -> bool) {
        let mut kept = Vec::with_capacity(self.active.len());
        for w in self.active.drain(..) {
            if pred(&w) {
                out.push(FiredWindow {
                    phase: NotifyWindowPhase::End { interrupted: true },
                    ..w.fired
                });
            } else {
                kept.push(w);
            }
        }
        self.active = kept;
    }
}
