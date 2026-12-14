// SPDX-License-Identifier: MPL-2.0
//! Browser page lifecycle (`docs/specs/141-web-games.md` § 8, ADR-11335): the Android suspend
//! model applied to hidden tabs, page freeze, `pagehide` and the back/forward cache.
//!
//! A browser page sends overlapping signals: `visibilitychange`, `freeze`/`resume`,
//! `pagehide`/`pageshow` (with `persisted` set when the page enters or leaves the back/forward
//! cache), `blur`, and GPU device or context loss. Their order differs between browsers, and
//! any of them may repeat. [`WebLifecycleCoordinator`] folds them into one "runnable" bit:
//!
//! - runnable → not runnable emits one suspend: release held input, suspend audio, stop ticks,
//!   ask for an asynchronous save checkpoint while the page can still run, park a network
//!   session (the native authority times it out; nothing keeps simulating on a busy timer);
//! - not runnable → runnable emits one resume: reset the clock origin first (so no wall-time
//!   backlog is simulated), resume audio and ticks, ask for a fresh network snapshot, and
//!   request a frame on the retained GPU device;
//! - GPU loss is separate from visibility: cancel outstanding GPU work, recover (once visible),
//!   and request a new frame when recovery finishes, so a frame pending at the loss is redrawn.
//!
//! Unload and `beforeunload` are not save opportunities and are not handled here.
//!
//! [`apply_web_page_event`] drives an [`App`] with the same transitions a native suspend uses
//! ([`apply_transition`]): gameplay [`Time`] pauses, [`RealTime`]'s clock
//! restarts on resume, the [`Lifecycle`] schedule runs (the save plugin's suspend autosave is the
//! checkpoint) and the windowed runner closes the GPU gate while hidden. Every command is also written as a
//! [`WebLifecycleCommand`] message for the audio, input, network and render owners.

use std::collections::VecDeque;

use regia_app::prelude::*;

use crate::lifecycle::{LifecycleEvent, LifecycleState, LifecycleTracker, apply_transition};

/// A browser page signal, as the page's event listeners report it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebPageEvent {
    /// `visibilitychange` with `document.visibilityState == "hidden"`.
    Hidden,
    /// `visibilitychange` with `document.visibilityState == "visible"`.
    Visible,
    /// Page Lifecycle `freeze`: the page's tasks stop until `resume`.
    Freeze,
    /// Page Lifecycle `resume`.
    Resume,
    /// `pagehide`; `persisted` when the page may enter the back/forward cache.
    PageHide {
        /// The page may be kept in the back/forward cache.
        persisted: bool,
    },
    /// `pageshow`; `persisted` when the page came back from the back/forward cache, and `hidden`
    /// from `document.visibilityState == "hidden"` when the event fired (a background tab gets its
    /// initial non-persisted `pageshow` while still hidden).
    PageShow {
        /// The page was restored from the back/forward cache.
        persisted: bool,
        /// `document.visibilityState == "hidden"` when `pageshow` fired.
        hidden: bool,
    },
    /// The window lost focus (held keys and buttons never see their release).
    Blur,
    /// WebGPU `device.lost` or WebGL `webglcontextlost`; `frame_pending` when a frame was
    /// submitted or requested and not yet presented.
    GpuLost {
        /// A frame was in flight.
        frame_pending: bool,
    },
    /// The renderer finished recovering the device or context and re-uploading resources.
    GpuRecovered,
    /// The renderer's recovery attempt failed.
    GpuRecoveryFailed,
}

/// What the page's subsystems must do, in order.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebLifecycleCommand {
    /// Release every held action, key, button and pointer capture.
    ReleaseInput,
    /// Suspend the audio context.
    SuspendAudio,
    /// Stop frame and fixed-tick submission.
    StopTicks,
    /// Start an incremental asynchronous save checkpoint now, while the page still runs.
    SaveCheckpoint,
    /// Tell the network session the client is hidden; the native authority parks or times it out.
    ParkNetwork,
    /// Reset the frame clock origin so the time spent hidden is not simulated.
    ResetClock,
    /// Resume the audio context.
    ResumeAudio,
    /// Resume frame and fixed-tick submission.
    ResumeTicks,
    /// Ask the network authority for a fresh snapshot (or reconnect) after a parked session.
    RequestSnapshot,
    /// Request a new frame (after resume, or a frame lost with the device).
    RequestFrame,
    /// Cancel outstanding GPU work: the device or context is gone.
    CancelGpuWork,
    /// Reacquire the device or context and re-upload from verified CPU or cache copies.
    RecoverGpu,
    /// Recovery failed repeatedly: show the readable no-GPU state.
    GpuUnavailable,
}

/// Recovery attempts before the coordinator reports [`WebLifecycleCommand::GpuUnavailable`].
pub const MAX_GPU_RECOVERY_ATTEMPTS: u32 = 3;

/// The GPU side of the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WebGpuState {
    /// The device (or context) is valid and retained across hide/show.
    #[default]
    Ready,
    /// Lost while the page was not runnable (or a recovery attempt failed while hidden); recovery
    /// waits for the resume.
    LostWaiting {
        /// Failed recovery attempts already spent on this loss.
        attempts: u32,
        /// A frame was in flight at the loss.
        frame_pending: bool,
    },
    /// The renderer is recovering.
    Recovering {
        /// Attempts so far, including the running one.
        attempts: u32,
        /// A frame was in flight at the loss.
        frame_pending: bool,
    },
    /// Recovery failed [`MAX_GPU_RECOVERY_ATTEMPTS`] times.
    Unavailable,
}

/// Counters for tests, the agent and lifecycle reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WebLifecycleCounters {
    /// Suspends emitted.
    pub suspends: u64,
    /// Resumes emitted.
    pub resumes: u64,
    /// Back/forward-cache restores (`pageshow` with `persisted`).
    pub bfcache_restores: u64,
    /// Resumes that reused the retained GPU device.
    pub device_reuses: u64,
    /// GPU losses seen (repeats of one loss count once).
    pub gpu_losses: u64,
    /// Recoveries finished.
    pub gpu_recoveries: u64,
    /// Frames requested.
    pub frames_requested: u64,
    /// Input releases emitted.
    pub input_releases: u64,
}

/// Folds browser page signals into suspend, resume and GPU recovery commands. Repeated or
/// reordered signals produce each transition once.
#[derive(Resource, Debug, Clone, Default)]
pub struct WebLifecycleCoordinator {
    hidden: bool,
    frozen: bool,
    page_hidden: bool,
    network_session: bool,
    network_parked: bool,
    gpu: WebGpuState,
    counters: WebLifecycleCounters,
}

impl WebLifecycleCoordinator {
    /// A coordinator for a page that starts visible (`hidden == false`) or prerendered/hidden.
    pub fn new(hidden: bool) -> Self {
        Self {
            hidden,
            ..Self::default()
        }
    }

    /// Whether the page may run frames and ticks.
    pub fn runnable(&self) -> bool {
        !(self.hidden || self.frozen || self.page_hidden)
    }

    /// The GPU state.
    pub fn gpu(&self) -> WebGpuState {
        self.gpu
    }

    /// The counters.
    pub fn counters(&self) -> WebLifecycleCounters {
        self.counters
    }

    /// Tells the coordinator whether a network session is active (a hidden client parks it).
    pub fn set_network_session(&mut self, active: bool) {
        self.network_session = active;
        if !active {
            self.network_parked = false;
        }
    }

    /// Handles one page signal; returns the commands to run, in order (empty for a repeat).
    pub fn handle(&mut self, event: WebPageEvent) -> Vec<WebLifecycleCommand> {
        use WebLifecycleCommand as C;
        let was_runnable = self.runnable();
        let mut out = Vec::new();
        match event {
            WebPageEvent::Hidden => self.hidden = true,
            WebPageEvent::Visible => self.hidden = false,
            WebPageEvent::Freeze => self.frozen = true,
            WebPageEvent::Resume => self.frozen = false,
            WebPageEvent::PageHide { .. } => self.page_hidden = true,
            WebPageEvent::PageShow { persisted, hidden } => {
                // `pageshow` clears `page_hidden` and `frozen`; `hidden` comes from the document's
                // live `visibilityState` so a foreground back/forward-cache restore resumes even
                // without a separate `visibilitychange`, while an initially hidden background tab
                // stays suspended across its first non-persisted `pageshow`.
                if persisted && self.page_hidden {
                    self.counters.bfcache_restores += 1;
                }
                self.page_hidden = false;
                self.hidden = hidden;
                self.frozen = false;
            }
            WebPageEvent::Blur => {
                if was_runnable {
                    out.push(C::ReleaseInput);
                }
            }
            WebPageEvent::GpuLost { frame_pending } => self.gpu_lost(frame_pending, was_runnable, &mut out),
            WebPageEvent::GpuRecovered => {
                if let WebGpuState::Recovering { .. } = self.gpu {
                    self.gpu = WebGpuState::Ready;
                    self.counters.gpu_recoveries += 1;
                    // The frame lost with the device is redrawn; a hidden page asks on resume.
                    if was_runnable {
                        out.push(C::RequestFrame);
                    }
                }
            }
            WebPageEvent::GpuRecoveryFailed => {
                if let WebGpuState::Recovering {
                    attempts,
                    frame_pending,
                } = self.gpu
                {
                    if attempts >= MAX_GPU_RECOVERY_ATTEMPTS {
                        self.gpu = WebGpuState::Unavailable;
                        out.push(C::GpuUnavailable);
                    } else if was_runnable {
                        self.gpu = WebGpuState::Recovering {
                            attempts: attempts + 1,
                            frame_pending,
                        };
                        out.push(C::RecoverGpu);
                    } else {
                        self.gpu = WebGpuState::LostWaiting {
                            attempts,
                            frame_pending,
                        };
                    }
                }
            }
        }
        let runnable = self.runnable();
        if was_runnable && !runnable {
            self.suspend(&mut out);
        } else if !was_runnable && runnable {
            self.resume(&mut out);
        }
        self.counters.frames_requested += out.iter().filter(|c| **c == C::RequestFrame).count() as u64;
        self.counters.input_releases += out.iter().filter(|c| **c == C::ReleaseInput).count() as u64;
        out
    }

    fn gpu_lost(&mut self, frame_pending: bool, runnable: bool, out: &mut Vec<WebLifecycleCommand>) {
        match self.gpu {
            WebGpuState::Ready => {
                self.counters.gpu_losses += 1;
                out.push(WebLifecycleCommand::CancelGpuWork);
                if runnable {
                    self.gpu = WebGpuState::Recovering {
                        attempts: 1,
                        frame_pending,
                    };
                    out.push(WebLifecycleCommand::RecoverGpu);
                } else {
                    self.gpu = WebGpuState::LostWaiting {
                        attempts: 0,
                        frame_pending,
                    };
                }
            }
            // A repeat of the same loss (device and context both report it): remember the
            // pending frame, start nothing new.
            WebGpuState::LostWaiting {
                attempts,
                frame_pending: p,
            } => {
                self.gpu = WebGpuState::LostWaiting {
                    attempts,
                    frame_pending: p || frame_pending,
                };
            }
            WebGpuState::Recovering {
                attempts,
                frame_pending: p,
            } => {
                self.gpu = WebGpuState::Recovering {
                    attempts,
                    frame_pending: p || frame_pending,
                };
            }
            WebGpuState::Unavailable => {}
        }
    }

    fn suspend(&mut self, out: &mut Vec<WebLifecycleCommand>) {
        use WebLifecycleCommand as C;
        self.counters.suspends += 1;
        if !out.contains(&C::ReleaseInput) {
            out.push(C::ReleaseInput);
        }
        out.extend([C::SuspendAudio, C::StopTicks, C::SaveCheckpoint]);
        if self.network_session && !self.network_parked {
            self.network_parked = true;
            out.push(C::ParkNetwork);
        }
    }

    fn resume(&mut self, out: &mut Vec<WebLifecycleCommand>) {
        use WebLifecycleCommand as C;
        self.counters.resumes += 1;
        out.extend([C::ResetClock, C::ResumeAudio, C::ResumeTicks]);
        if self.network_parked {
            self.network_parked = false;
            out.push(C::RequestSnapshot);
        }
        match self.gpu {
            WebGpuState::Ready => {
                self.counters.device_reuses += 1;
                out.push(C::RequestFrame);
            }
            WebGpuState::LostWaiting {
                attempts,
                frame_pending,
            } => {
                self.gpu = WebGpuState::Recovering {
                    attempts: attempts + 1,
                    frame_pending,
                };
                out.push(C::RecoverGpu);
            }
            // Recovery finishes with its own frame request.
            WebGpuState::Recovering { .. } | WebGpuState::Unavailable => {}
        }
    }
}

/// Page signals queued by the browser's event listeners, waiting for the runner.
#[derive(Resource, Debug, Clone, Default)]
pub struct WebPageEventQueue(pub VecDeque<WebPageEvent>);

/// The result of one page signal: commands for the subsystems, and the native lifecycle
/// transitions the runner applies (its own transition path also closes the GPU gate).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WebPageStep {
    /// The commands, in order (also written as [`WebLifecycleCommand`] messages).
    pub commands: Vec<WebLifecycleCommand>,
    /// `Suspended` or `Resumed` from `tracker`, or nothing.
    pub transitions: Vec<LifecycleEvent>,
}

/// Handles one page signal against `world`: runs the [`WebLifecycleCoordinator`] resource
/// (inserted on first use), writes each command as a [`WebLifecycleCommand`] message when the
/// message type is registered, drops banked fixed-step time on resume, and returns the native
/// transitions for the runner to apply.
pub fn web_page_step(world: &mut World, tracker: &mut LifecycleTracker, event: WebPageEvent) -> WebPageStep {
    let commands = world
        .get_resource_or_insert_with(WebLifecycleCoordinator::default)
        .handle(event);
    let mut transitions = Vec::new();
    for command in &commands {
        match command {
            WebLifecycleCommand::StopTicks if tracker.state() == LifecycleState::Running => {
                transitions.extend(tracker.suspended());
            }
            WebLifecycleCommand::ResetClock if tracker.state() != LifecycleState::Running => {
                transitions.extend(tracker.resumed());
                if let Some(mut fixed) = world.get_resource_mut::<regia_app::FixedTime>() {
                    fixed.clear_accumulator();
                }
            }
            _ => {}
        }
    }
    if world.contains_resource::<Messages<WebLifecycleCommand>>() {
        for command in &commands {
            world.write_message(*command);
        }
    }
    WebPageStep {
        commands,
        transitions,
    }
}

/// Synchronizes `tracker` with an initially non-runnable [`WebLifecycleCoordinator`] right after
/// the runner's first `resumed` callback (a background or prerendered tab starts hidden and
/// receives no `visibilitychange` until shown). Applies the same suspend transition `StopTicks`
/// uses so frames and ticks do not run while the document is hidden.
pub fn sync_initial_web_lifecycle(world: &mut World, tracker: &mut LifecycleTracker) -> WebPageStep {
    let not_runnable = world
        .get_resource::<WebLifecycleCoordinator>()
        .is_some_and(|c| !c.runnable());
    if !not_runnable || tracker.state() != LifecycleState::Running {
        return WebPageStep::default();
    }
    let transitions = tracker.suspended();
    let commands = vec![WebLifecycleCommand::StopTicks];
    if world.contains_resource::<Messages<WebLifecycleCommand>>() {
        for command in &commands {
            world.write_message(*command);
        }
    }
    WebPageStep {
        commands,
        transitions,
    }
}

/// Handles one page signal against `app` with the native lifecycle transitions
/// ([`apply_transition`]: gameplay time pauses on suspend, the real-time clock restarts on
/// resume, the [`Lifecycle`] schedule runs, so the save plugin's suspend autosave is the
/// checkpoint). Headless path: the process GPU gate is left to the windowed runner.
pub fn apply_web_page_event(
    app: &mut App,
    tracker: &mut LifecycleTracker,
    event: WebPageEvent,
) -> Vec<WebLifecycleCommand> {
    let step = web_page_step(app.world_mut(), tracker, event);
    for transition in step.transitions {
        apply_transition(app, transition);
    }
    step.commands
}

/// Drains the [`WebPageEventQueue`] through [`apply_web_page_event`]; returns how many signals
/// were handled. For headless hosts and tests; the browser runner drains its listener queue
/// through [`web_page_step`] and its own transition path before deciding whether to run a frame.
pub fn drain_web_page_events(app: &mut App, tracker: &mut LifecycleTracker) -> usize {
    let mut handled = 0;
    loop {
        let next = app
            .world_mut()
            .get_resource_mut::<WebPageEventQueue>()
            .and_then(|mut q| q.0.pop_front());
        let Some(event) = next else { return handled };
        apply_web_page_event(app, tracker, event);
        handled += 1;
    }
}

#[cfg(test)]
mod tests;
