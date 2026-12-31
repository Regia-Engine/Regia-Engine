// SPDX-License-Identifier: MPL-2.0
//! Taking a warming renderer back early ([`RendererWarm::request_handoff`], ADR-17546).
//!
//! A warm is a list of steps. A step that must not be cut short (a rendered frame: its uploads,
//! caches and recorded passes belong together) runs inside a [`whole_step`]. A hand-off is only
//! seen between those steps, through ordinary control flow and never by unwinding, so what the
//! renderer holds when it returns was finished on the worker, and what was not started is dropped.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{JOB_STOP, PipelineWarmQueue, RendererWarm, drop_off_thread, warm_abandoned};
use crate::RenderError;

/// The error a frame warm ends with when its renderer was asked back. The queue does not count a
/// job that ends this way as failed.
pub(super) const HANDED_OFF: &str = "handed back before the warm was complete";

/// How far the warm of a renderer got ([`RendererWarm::handoff`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WarmHandoff {
    /// The job is queued or running: the renderer is not back yet.
    Warming,
    /// The warm ran to its end before the hand-off could shorten it.
    Complete,
    /// The warm ended early, after it had drawn its frame completely, its window-size frame
    /// included. Drawing that frame builds no pipeline; variants for later play were dropped and
    /// build on first use.
    FrameReady,
    /// A custom warm closure ended early at its own [`super::warm_cancelled`] check, before a
    /// frame warm had drawn its frame. The renderer is whole, but its first frames can still
    /// compile: queue another warm before drawing with it.
    Partial,
    /// No worker had started the job. The renderer is as it was given, with nothing warmed: queue
    /// another warm before drawing with it.
    Unwarmed,
    /// The warm returned an error or panicked, or its queue shut down during the hand-off.
    /// [`super::WarmedRenderer::error`] says why, and a renderer that may be mid-frame is not
    /// returned.
    Failed,
}

impl WarmHandoff {
    /// Every value, in declaration order.
    const ALL: [Self; 6] = [
        Self::Warming,
        Self::Complete,
        Self::FrameReady,
        Self::Partial,
        Self::Unwarmed,
        Self::Failed,
    ];

    /// Whether the renderer can draw the frame it was warmed for without building a pipeline.
    #[must_use]
    pub fn is_frame_warm(self) -> bool {
        matches!(self, Self::Complete | Self::FrameReady)
    }

    /// Stable lower-case name (agent protocol).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warming => "warming",
            Self::Complete => "complete",
            Self::FrameReady => "frame_ready",
            Self::Partial => "partial",
            Self::Unwarmed => "unwarmed",
            Self::Failed => "failed",
        }
    }
}

/// What [`RendererWarm::take_into`] put back.
#[derive(Clone, Debug, PartialEq)]
pub struct RendererHandoff {
    /// How far the warm got.
    pub state: WarmHandoff,
    /// Whether the warmed renderer was put in place. `false`: it was lost, and the stand-in stays.
    pub installed: bool,
    /// The warm's error, if any.
    pub error: Option<String>,
    /// Wall time of the warm on the worker, ms.
    pub ms: f32,
    /// Pipelines the warm created.
    pub pipelines: u64,
}

/// Hand-offs asked of a queue's jobs so far, by how they ended ([`PipelineWarmQueue::handoffs`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmHandoffStats {
    /// Warms asked back, each once.
    pub requested: u32,
    /// Of those, still finishing the step in flight.
    pub warming: u32,
    /// Ended [`WarmHandoff::Complete`].
    pub complete: u32,
    /// Ended [`WarmHandoff::FrameReady`].
    pub frame_ready: u32,
    /// Ended [`WarmHandoff::Partial`].
    pub partial: u32,
    /// Ended [`WarmHandoff::Unwarmed`].
    pub unwarmed: u32,
    /// Ended [`WarmHandoff::Failed`].
    pub failed: u32,
}

/// A queue's hand-offs by [`WarmHandoff`], in declaration order. A job counts under one value: the
/// one it is in now.
#[derive(Default)]
pub(super) struct HandoffCounts([AtomicU32; 6]);

impl HandoffCounts {
    fn cell(&self, state: WarmHandoff) -> &AtomicU32 {
        &self.0[state as usize]
    }

    fn stats(&self) -> WarmHandoffStats {
        let [warming, complete, frame_ready, partial, unwarmed, failed] =
            WarmHandoff::ALL.map(|state| self.cell(state).load(Ordering::Relaxed));
        WarmHandoffStats {
            requested: warming + complete + frame_ready + partial + unwarmed + failed,
            warming,
            complete,
            frame_ready,
            partial,
            unwarmed,
            failed,
        }
    }
}

/// A job's stop flags, shared by its handle, its queue entry, the worker that runs it and the
/// worker's fork helpers.
pub(super) struct JobStop {
    /// [`RendererWarm::stop`]: nobody draws with the renderer again, so stop anywhere.
    pub(super) cancel: AtomicBool,
    /// [`RendererWarm::request_handoff`]: stop between two whole steps.
    asked: AtomicBool,
    /// Open [`whole_step`]s of the job.
    whole: AtomicU32,
    /// A check of the job saw the hand-off, so the job is ending because of it.
    seen: AtomicBool,
    /// A frame warm of the job ended by the hand-off had drawn its frame completely.
    frame_ready: AtomicBool,
    /// How the job ended. The lock also orders a request against the end, so each job is counted
    /// once.
    ended: Mutex<Option<WarmHandoff>>,
    counts: Arc<HandoffCounts>,
}

impl JobStop {
    pub(super) fn new(counts: &Arc<HandoffCounts>) -> Self {
        Self {
            cancel: AtomicBool::new(false),
            asked: AtomicBool::new(false),
            whole: AtomicU32::new(0),
            seen: AtomicBool::new(false),
            frame_ready: AtomicBool::new(false),
            ended: Mutex::new(None),
            counts: Arc::clone(counts),
        }
    }

    fn ended(&self) -> MutexGuard<'_, Option<WarmHandoff>> {
        self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ask(&self) {
        let ended = self.ended();
        if !self.asked.swap(true, Ordering::AcqRel) {
            let state = ended.unwrap_or(WarmHandoff::Warming);
            self.counts.cell(state).fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Whether a check at this point of the job ends it for a hand-off.
    pub(super) fn hand_off_now(&self) -> bool {
        let now = self.asked.load(Ordering::Acquire) && self.whole.load(Ordering::Acquire) == 0;
        if now {
            self.seen.store(true, Ordering::Release);
        }
        now
    }

    /// Whether the job ended because its renderer was asked back.
    pub(super) fn ended_by_handoff(&self) -> bool {
        self.seen.load(Ordering::Acquire)
    }

    /// How the job ends: `ran` is `None` for a job dropped unrun, else whether its closure
    /// returned `Ok`. Called on the thread that ran it.
    pub(super) fn outcome(&self, ran: Option<bool>, panicked: bool) -> WarmHandoff {
        match ran {
            _ if panicked => WarmHandoff::Failed,
            None => WarmHandoff::Unwarmed,
            Some(false) if warm_abandoned() => WarmHandoff::Failed,
            // Before the closure's own result: one that saw the hand-off may still return `Ok`.
            Some(_) if self.ended_by_handoff() => {
                if self.frame_ready.load(Ordering::Acquire) {
                    WarmHandoff::FrameReady
                } else {
                    WarmHandoff::Partial
                }
            }
            Some(true) => WarmHandoff::Complete,
            Some(false) => WarmHandoff::Failed,
        }
    }

    /// Whether the job was given up (a shutdown, [`RendererWarm::stop`]) while its owner waited
    /// for the renderer: that stop can land inside a frame.
    pub(super) fn was_abandoned_mid_handoff(&self, outcome: WarmHandoff) -> bool {
        outcome == WarmHandoff::Failed && self.asked.load(Ordering::Acquire) && warm_abandoned()
    }

    pub(super) fn settle(&self, outcome: WarmHandoff) {
        let mut ended = self.ended();
        *ended = Some(outcome);
        if self.asked.load(Ordering::Acquire) {
            self.counts
                .cell(WarmHandoff::Warming)
                .fetch_sub(1, Ordering::Relaxed);
            self.counts.cell(outcome).fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// While it lives, a hand-off does not end the warm job on this thread ([`whole_step`]).
pub(crate) struct WholeStep(Option<Arc<JobStop>>);

/// Opens a step of a warm that a hand-off must not cut short. It nests, covers the job's fork
/// helpers, and does nothing off warm workers. A shutdown still stops the job inside it.
pub(super) fn whole_step() -> WholeStep {
    let stop = JOB_STOP.with(|s| s.borrow().clone());
    if let Some(stop) = &stop {
        stop.whole.fetch_add(1, Ordering::AcqRel);
    }
    WholeStep(stop)
}

/// [`super::warm_checkpoint`], then [`whole_step`]: a warm that was asked back starts no new frame,
/// and finishes the one it is drawing.
pub(crate) fn begin_whole_step() -> Result<WholeStep, RenderError> {
    super::warm_checkpoint()?;
    Ok(whole_step())
}

impl Drop for WholeStep {
    fn drop(&mut self) {
        if let Some(stop) = &self.0 {
            stop.whole.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Whether `err` is a frame warm's early end for a hand-off.
pub(super) fn is_handed_off(err: &RenderError) -> bool {
    matches!(err, RenderError::Encode(text) if text == HANDED_OFF)
}

/// Whether a frame warm's optional part `rest` was ended by a hand-off. Other errors pass.
pub(super) fn split(rest: Result<(), RenderError>) -> Result<bool, RenderError> {
    match rest {
        Ok(()) => Ok(false),
        Err(err) if is_handed_off(&err) => Ok(true),
        Err(err) => Err(err),
    }
}

/// The result of a frame warm whose frame is drawn completely: when `handed`, notes that the
/// renderer is ready for the frame and ends the job.
pub(super) fn finish(handed: bool) -> Result<(), RenderError> {
    if !handed {
        return Ok(());
    }
    JOB_STOP.with(|s| {
        if let Some(stop) = s.borrow().as_ref() {
            stop.frame_ready.store(true, Ordering::Release);
        }
    });
    Err(RenderError::Encode(HANDED_OFF.into()))
}

/// Ends a frame warm that starts after an earlier one of the same job was handed off.
pub(super) fn not_served_yet() -> Result<(), RenderError> {
    let served = JOB_STOP.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|stop| stop.frame_ready.load(Ordering::Acquire))
    });
    if served {
        return Err(RenderError::Encode(HANDED_OFF.into()));
    }
    Ok(())
}

impl RendererWarm {
    /// Asks for the renderer back before its warm is complete, for example when the player enters
    /// the scene while its later variants still build. `queue` is the queue the job was given to.
    /// Never blocks.
    ///
    /// Work is finished whole on `queue` or dropped whole:
    ///
    /// - A job no worker has started is removed. The renderer is back at once, untouched
    ///   ([`WarmHandoff::Unwarmed`]).
    /// - A running frame warm ([`crate::FrameRenderer::warm_scene`], `warm_extracted` and its
    ///   variants) finishes the frame it was given, with the window-size frame, on its worker.
    ///   What it has not started of the later variants is dropped
    ///   ([`WarmHandoff::FrameReady`]).
    /// - A custom warm closure ends at its next [`super::warm_cancelled`] check outside a frame.
    ///
    /// Keep presenting the stand-in and poll [`Self::take_into`] (or [`Self::take`]) once per
    /// frame: the wait is the compiles the scene needs, on the worker instead of the frame thread.
    /// Asking again, or after the job ended, changes nothing. Returns [`Self::handoff`].
    pub fn request_handoff(&self, queue: &PipelineWarmQueue) -> WarmHandoff {
        self.stop.ask();
        queue.cancel_queued(self.job);
        self.handoff()
    }

    /// How far the warm got: [`WarmHandoff::Warming`] until the renderer is back. It keeps its
    /// value after [`Self::take`].
    #[must_use]
    pub fn handoff(&self) -> WarmHandoff {
        self.stop.ended().unwrap_or(WarmHandoff::Warming)
    }

    /// [`Self::take`], putting the renderer in the place of `runtime`, the stand-in the host drew
    /// with meanwhile. Effect layers, terrain and lighting installed on the stand-in move over, and
    /// the stand-in is freed on another thread: freeing its targets on the frame that swaps is a
    /// hitch. `None` while the warm runs and after the renderer was taken.
    ///
    /// ```no_run
    /// use regia_render::{FrameRenderer, RendererWarm};
    ///
    /// /// Each frame after `request_handoff`: true once the scene can be drawn without a compile.
    /// fn poll(warm: &RendererWarm, runtime: &mut FrameRenderer) -> bool {
    ///     warm.take_into(runtime)
    ///         .is_some_and(|back| back.installed && back.state.is_frame_warm())
    /// }
    /// ```
    #[tracing::instrument(skip_all)]
    pub fn take_into(&self, runtime: &mut crate::FrameRenderer) -> Option<RendererHandoff> {
        let warmed = self.take()?;
        let installed = warmed.renderer.is_some();
        if let Some(renderer) = warmed.renderer {
            let mut stand_in = std::mem::replace(runtime, renderer);
            runtime.absorb_stand_in(&mut stand_in);
            drop_off_thread(stand_in);
        }
        Some(RendererHandoff {
            state: self.handoff(),
            installed,
            error: warmed.error,
            ms: warmed.ms,
            pipelines: warmed.pipelines,
        })
    }
}

impl PipelineWarmQueue {
    /// The hand-offs asked of this queue's renderer warms so far
    /// ([`RendererWarm::request_handoff`]).
    #[must_use]
    pub fn handoffs(&self) -> WarmHandoffStats {
        self.shared.handoffs.stats()
    }
}

#[cfg(test)]
mod tests;
