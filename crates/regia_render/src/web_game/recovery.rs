// SPDX-License-Identifier: MPL-2.0
//! Transactional recovery from WebGPU device loss and WebGL context loss (spec 141 § 8,
//! ADR-11410).
//!
//! Browser visibility does not destroy the GPU device, but a device can be lost (driver reset,
//! GPU process crash, `webglcontextlost`). After a loss every GPU object of the old device is
//! dead. [`WebGpuRecovery`] keeps the committed scene description (CPU side, built from
//! verified CPU/cache assets) and the resource set built from it, and enforces three rules:
//!
//! 1. While lost, no frame is submitted and outstanding GPU work is counted as cancelled.
//! 2. Recovery builds a **complete** new resource set before committing it. A failed build
//!    leaves the recovery in the lost state with nothing half-installed; it can be retried.
//! 3. A committed recovery always requests a new frame (the canvas was cleared), and reports
//!    whether a frame was pending when the loss hit, so the pending frame is never dropped
//!    silently.
//!
//! Scene replacement follows the same transaction: the replacement's resources are built in
//! full first, and a refused replacement leaves the prior scene and its resources in place.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// What was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LossKind {
    /// The WebGPU `GPUDevice.lost` promise resolved (or wgpu reported device loss).
    WebGpuDeviceLost,
    /// The canvas fired `webglcontextlost`.
    WebGlContextLost,
}

impl LossKind {
    /// Stable name: `webgpu_device_lost` or `webgl_context_lost`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::WebGpuDeviceLost => "webgpu_device_lost",
            Self::WebGlContextLost => "webgl_context_lost",
        }
    }
}

/// Where the renderer is in the loss/recovery cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSurfaceState {
    /// The device is valid; frames may be submitted.
    Running,
    /// The device was lost; no frame is submitted until [`WebGpuRecovery::recover`] commits.
    Lost {
        /// What was lost.
        kind: LossKind,
        /// A frame had begun and not presented when the loss arrived.
        pending_frame: bool,
    },
}

/// Builds a complete GPU resource set for a scene on the current device, from verified CPU or
/// cache assets (never by re-reading half-written GPU state).
pub trait ResourceRebuild {
    /// The scene description kept on the CPU across a loss.
    type Scene;
    /// The full set of GPU resources for one scene.
    type Resources;

    /// Build every resource of `scene`, or fail without leaving anything installed.
    ///
    /// # Errors
    ///
    /// A readable reason (device refused an allocation, an asset failed verification, …).
    fn build(&mut self, scene: &Self::Scene) -> Result<Self::Resources, String>;
}

/// A recovery or replacement that did not commit. `code` is part of the agent protocol.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct RecoveryError {
    /// `web_recovery_failed`, `web_scene_replace_refused`, `web_device_lost` or
    /// `web_not_lost`.
    pub code: &'static str,
    /// Detail, including the builder's reason.
    pub message: String,
}

/// A committed recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecoveryOutcome {
    /// Resource generation now live (increments on every commit).
    pub generation: u64,
    /// A frame was pending when the loss hit; the requested frame replaces it.
    pub pending_frame_reissued: bool,
    /// GPU work units that were outstanding at the loss and were cancelled.
    pub cancelled_work: u64,
}

/// The loss/recovery state machine for one browser canvas renderer.
pub struct WebGpuRecovery<R: ResourceRebuild> {
    scene: R::Scene,
    resources: R::Resources,
    state: WebSurfaceState,
    generation: u64,
    frame_open: bool,
    frame_requested: bool,
    frame_requests: u64,
    cancelled_work: u64,
    losses: u64,
}

impl<R: ResourceRebuild> WebGpuRecovery<R> {
    /// Build the first resource set for `scene`.
    ///
    /// # Errors
    ///
    /// `web_recovery_failed` when the initial build fails.
    pub fn new(scene: R::Scene, builder: &mut R) -> Result<Self, RecoveryError> {
        let resources = builder.build(&scene).map_err(|reason| RecoveryError {
            code: "web_recovery_failed",
            message: format!("initial resource build failed: {reason}"),
        })?;
        Ok(Self {
            scene,
            resources,
            state: WebSurfaceState::Running,
            generation: 1,
            frame_open: false,
            frame_requested: true,
            frame_requests: 1,
            cancelled_work: 0,
            losses: 0,
        })
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> WebSurfaceState {
        self.state
    }

    /// The committed scene.
    #[must_use]
    pub fn scene(&self) -> &R::Scene {
        &self.scene
    }

    /// The live resource set, or `None` while lost (the set belongs to a dead device).
    #[must_use]
    pub fn resources(&self) -> Option<&R::Resources> {
        matches!(self.state, WebSurfaceState::Running).then_some(&self.resources)
    }

    /// Resource generation (1 after [`Self::new`], +1 per committed recovery or replacement).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Frames requested so far (the browser loop schedules one `requestAnimationFrame` each).
    #[must_use]
    pub fn frame_requests(&self) -> u64 {
        self.frame_requests
    }

    /// Losses seen so far.
    #[must_use]
    pub fn losses(&self) -> u64 {
        self.losses
    }

    /// Take the pending frame request, if any (the browser loop calls this once per callback).
    pub fn take_frame_request(&mut self) -> bool {
        std::mem::take(&mut self.frame_requested)
    }

    fn request_frame(&mut self) {
        if !self.frame_requested {
            self.frame_requested = true;
            self.frame_requests += 1;
        }
    }

    /// Begin a frame. Returns `false` (submit nothing) while lost.
    pub fn begin_frame(&mut self) -> bool {
        if matches!(self.state, WebSurfaceState::Lost { .. }) {
            return false;
        }
        self.frame_open = true;
        true
    }

    /// The frame begun by [`Self::begin_frame`] was presented.
    pub fn present(&mut self) {
        self.frame_open = false;
    }

    /// The device or context was lost with `outstanding_work` GPU work units in flight. A second
    /// loss before recovery keeps the first loss's pending-frame flag (idempotent).
    pub fn on_loss(&mut self, kind: LossKind, outstanding_work: u64) {
        self.cancelled_work += outstanding_work;
        match self.state {
            WebSurfaceState::Running => {
                self.losses += 1;
                self.state = WebSurfaceState::Lost {
                    kind,
                    pending_frame: self.frame_open,
                };
            }
            WebSurfaceState::Lost { pending_frame, .. } => {
                self.state = WebSurfaceState::Lost {
                    kind,
                    pending_frame: pending_frame || self.frame_open,
                };
            }
        }
        self.frame_open = false;
    }

    /// Poll a [`DeviceLossFlag`] once per frame: a newly set loss is recorded with
    /// [`Self::on_loss`] and `true` is returned. A device destroyed on purpose is not a loss.
    ///
    /// Recover with [`Self::recover_with_flag`] so a committed rebuild clears `flag` before the
    /// next frame's `observe`.
    pub fn observe(&mut self, flag: &DeviceLossFlag, kind: LossKind, outstanding_work: u64) -> bool {
        if flag.lost() && matches!(self.state, WebSurfaceState::Running) {
            self.on_loss(kind, outstanding_work);
            true
        } else {
            false
        }
    }

    /// Rebuild every resource of the committed scene on the new device and commit atomically.
    ///
    /// Hosts that poll a [`DeviceLossFlag`] with [`Self::observe`] should call
    /// [`Self::recover_with_flag`] instead so `flag` is cleared on commit.
    ///
    /// # Errors
    ///
    /// `web_not_lost` when nothing was lost; `web_recovery_failed` when the build fails (the
    /// recovery stays lost, nothing is installed, and the call can be retried).
    pub fn recover(&mut self, builder: &mut R) -> Result<RecoveryOutcome, RecoveryError> {
        let WebSurfaceState::Lost { pending_frame, kind } = self.state else {
            return Err(RecoveryError {
                code: "web_not_lost",
                message: "recover called while the device is running".into(),
            });
        };
        let fresh = builder.build(&self.scene).map_err(|reason| RecoveryError {
            code: "web_recovery_failed",
            message: format!("rebuilding after {} failed: {reason}", kind.name()),
        })?;
        // Commit: the dead set is dropped only now, replaced in one step.
        self.resources = fresh;
        self.generation += 1;
        self.state = WebSurfaceState::Running;
        let cancelled = std::mem::take(&mut self.cancelled_work);
        self.request_frame();
        Ok(RecoveryOutcome {
            generation: self.generation,
            pending_frame_reissued: pending_frame,
            cancelled_work: cancelled,
        })
    }

    /// Rebuild every resource of the committed scene on the new device, commit atomically, and
    /// clear `flag` once recovery commits.
    ///
    /// A failed rebuild leaves `flag` set and the surface lost so recovery can be retried. Once
    /// recovery commits, clearing `flag` ensures the next frame's [`Self::observe`] stays
    /// [`WebSurfaceState::Running`] instead of re-entering [`Self::on_loss`].
    ///
    /// # Errors
    ///
    /// Same as [`Self::recover`]: `web_not_lost` when running, or `web_recovery_failed` when the
    /// build fails.
    pub fn recover_with_flag(
        &mut self,
        builder: &mut R,
        flag: &DeviceLossFlag,
    ) -> Result<RecoveryOutcome, RecoveryError> {
        let outcome = self.recover(builder)?;
        flag.clear();
        Ok(outcome)
    }

    /// Replace the scene. Its resources are built in full first; on refusal the prior scene and
    /// its resources stay live and untouched.
    ///
    /// # Errors
    ///
    /// `web_device_lost` while lost (recover first); `web_scene_replace_refused` when the build
    /// fails.
    pub fn replace_scene(&mut self, scene: R::Scene, builder: &mut R) -> Result<u64, RecoveryError> {
        if matches!(self.state, WebSurfaceState::Lost { .. }) {
            return Err(RecoveryError {
                code: "web_device_lost",
                message: "the device is lost; the scene is kept and replaced after recovery".into(),
            });
        }
        let fresh = builder.build(&scene).map_err(|reason| RecoveryError {
            code: "web_scene_replace_refused",
            message: format!("the replacement scene was refused and the prior scene kept: {reason}"),
        })?;
        self.scene = scene;
        self.resources = fresh;
        self.generation += 1;
        self.request_frame();
        Ok(self.generation)
    }
}

/// A loss flag set from wgpu's device-lost callback and read by the frame loop, which then calls
/// [`WebGpuRecovery::on_loss`]. `0` = live, `1` = lost, `2` = destroyed on purpose.
#[derive(Debug, Default)]
pub struct DeviceLossFlag(AtomicU8);

impl DeviceLossFlag {
    /// The device was lost (not destroyed on purpose).
    #[must_use]
    pub fn lost(&self) -> bool {
        self.0.load(Ordering::Acquire) == 1
    }

    /// The device was destroyed on purpose (`Device::destroy`), which needs no recovery.
    #[must_use]
    pub fn destroyed(&self) -> bool {
        self.0.load(Ordering::Acquire) == 2
    }

    /// Clear after a committed recovery on a new device.
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }

    /// Mark the device lost from outside wgpu: the browser host's `webglcontextlost` listener
    /// calls this (wgpu's GL backend does not report a lost WebGL context as device loss).
    pub fn signal_lost(&self) {
        self.0.store(1, Ordering::Release);
    }
}

/// Install a [`DeviceLossFlag`] as `device`'s lost callback.
#[must_use]
pub fn install_loss_flag(device: &wgpu::Device) -> Arc<DeviceLossFlag> {
    let flag = Arc::new(DeviceLossFlag::default());
    let hook = Arc::clone(&flag);
    device.set_device_lost_callback(move |reason, _message| {
        let value = if matches!(reason, wgpu::DeviceLostReason::Destroyed) {
            2
        } else {
            1
        };
        hook.0.store(value, Ordering::Release);
    });
    flag
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A builder over a counter "device": every successful build is a distinct resource set; a
    /// scheduled failure refuses one build. Counts builds so tests can prove nothing partial
    /// was installed.
    #[derive(Default)]
    struct Builder {
        next_id: u64,
        fail_next: Option<&'static str>,
        builds: u64,
        refusals: u64,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Set {
        id: u64,
        scene: &'static str,
    }

    impl ResourceRebuild for Builder {
        type Scene = &'static str;
        type Resources = Set;

        fn build(&mut self, scene: &Self::Scene) -> Result<Set, String> {
            if let Some(reason) = self.fail_next.take() {
                self.refusals += 1;
                return Err(reason.to_string());
            }
            self.builds += 1;
            self.next_id += 1;
            Ok(Set {
                id: self.next_id,
                scene,
            })
        }
    }

    /// `web_device_loss_requests_new_frame`: lose the device with a frame pending, fail the
    /// first recovery (nothing installed, still lost), recover, and see a new frame requested
    /// and the pending frame reported; then a refused scene replacement keeps the prior scene.
    #[test]
    fn web_device_loss_requests_new_frame() {
        let mut b = Builder::default();
        let mut r = WebGpuRecovery::new("arena", &mut b).expect("initial");
        assert!(r.take_frame_request());
        assert!(r.begin_frame());
        // Loss arrives mid-frame with three submissions outstanding.
        r.on_loss(LossKind::WebGpuDeviceLost, 3);
        assert_eq!(
            r.state(),
            WebSurfaceState::Lost {
                kind: LossKind::WebGpuDeviceLost,
                pending_frame: true
            }
        );
        assert!(r.resources().is_none(), "dead resources are not handed out");
        assert!(!r.begin_frame(), "no submission while lost");
        let requests_before = r.frame_requests();
        // First rebuild is refused: still lost, generation unchanged, nothing new installed.
        b.fail_next = Some("allocation refused");
        let err = r.recover(&mut b).expect_err("refused");
        assert_eq!(err.code, "web_recovery_failed");
        assert!(err.message.contains("webgpu_device_lost") && err.message.contains("allocation refused"));
        assert!(matches!(
            r.state(),
            WebSurfaceState::Lost {
                pending_frame: true,
                ..
            }
        ));
        assert_eq!(r.generation(), 1);
        assert_eq!(r.frame_requests(), requests_before);
        assert_eq!(
            (b.builds, b.refusals),
            (1, 1),
            "the refused build installed nothing"
        );
        // Retry commits a complete new set and requests exactly one new frame.
        let out = r.recover(&mut b).expect("recovered");
        assert_eq!(out.generation, 2);
        assert!(out.pending_frame_reissued);
        assert_eq!(out.cancelled_work, 3);
        assert_eq!(r.frame_requests(), requests_before + 1);
        assert!(r.take_frame_request());
        assert!(!r.take_frame_request());
        assert_eq!(
            r.resources(),
            Some(&Set {
                id: 2,
                scene: "arena"
            })
        );
        assert_eq!(b.builds, 2);
        // A refused replacement keeps the prior scene and its live resources.
        b.fail_next = Some("pack hash mismatch");
        let err = r.replace_scene("forest", &mut b).expect_err("refused");
        assert_eq!(err.code, "web_scene_replace_refused");
        assert_eq!(*r.scene(), "arena");
        assert_eq!(
            r.resources(),
            Some(&Set {
                id: 2,
                scene: "arena"
            })
        );
        assert_eq!(r.generation(), 2);
        // An accepted replacement swaps both and requests a frame.
        assert_eq!(r.replace_scene("forest", &mut b), Ok(3));
        assert_eq!(
            r.resources(),
            Some(&Set {
                id: 3,
                scene: "forest"
            })
        );
        assert!(r.take_frame_request());
    }

    #[test]
    fn loss_without_a_pending_frame_still_requests_one_and_repeated_losses_are_idempotent() {
        let mut b = Builder::default();
        let mut r = WebGpuRecovery::new("arena", &mut b).expect("initial");
        let _ = r.take_frame_request();
        assert!(r.begin_frame());
        r.present();
        r.on_loss(LossKind::WebGlContextLost, 0);
        r.on_loss(LossKind::WebGlContextLost, 2);
        assert_eq!(r.losses(), 1);
        assert!(matches!(
            r.state(),
            WebSurfaceState::Lost {
                pending_frame: false,
                ..
            }
        ));
        // Replacement while lost is refused and keeps the scene.
        let err = r.replace_scene("forest", &mut b).expect_err("lost");
        assert_eq!(err.code, "web_device_lost");
        assert_eq!(*r.scene(), "arena");
        let out = r.recover(&mut b).expect("recovered");
        assert!(!out.pending_frame_reissued);
        assert_eq!(out.cancelled_work, 2);
        assert!(r.take_frame_request(), "the cleared canvas gets a new frame");
        assert_eq!(r.recover(&mut b).expect_err("running").code, "web_not_lost");
    }

    #[test]
    fn a_context_loss_signal_is_observed_once_and_cleared_after_recovery() {
        let mut b = Builder::default();
        let mut r = WebGpuRecovery::new("arena", &mut b).expect("initial");
        let flag = DeviceLossFlag::default();
        assert!(!r.observe(&flag, LossKind::WebGlContextLost, 0));
        assert!(r.begin_frame());
        flag.signal_lost();
        assert!(flag.lost() && !flag.destroyed());
        assert!(r.observe(&flag, LossKind::WebGlContextLost, 1));
        assert!(
            !r.observe(&flag, LossKind::WebGlContextLost, 1),
            "one loss per signal"
        );
        assert_eq!(r.losses(), 1);
        let out = r.recover(&mut b).expect("recovered");
        assert!(out.pending_frame_reissued);
        flag.clear();
        assert!(!r.observe(&flag, LossKind::WebGlContextLost, 0));
        assert_eq!(r.state(), WebSurfaceState::Running);
    }

    #[test]
    fn fifty_loss_cycles_leave_one_live_set_and_one_request_each() {
        let mut b = Builder::default();
        let mut r = WebGpuRecovery::new("arena", &mut b).expect("initial");
        let _ = r.take_frame_request();
        for cycle in 0..50u64 {
            assert!(r.begin_frame());
            r.on_loss(LossKind::WebGpuDeviceLost, 1);
            let out = r.recover(&mut b).expect("recovered");
            assert_eq!(out.generation, cycle + 2);
            assert!(r.take_frame_request());
            assert!(!r.take_frame_request());
        }
        assert_eq!(r.losses(), 50);
        assert_eq!(b.builds, 51);
        assert_eq!(r.resources().map(|s| s.id), Some(51));
    }

    #[test]
    fn observe_after_recovery_does_not_reenter_on_loss() {
        let mut b = Builder::default();
        let mut r = WebGpuRecovery::new("arena", &mut b).expect("initial");
        let flag = DeviceLossFlag::default();
        assert!(r.begin_frame());
        flag.signal_lost();
        assert!(r.observe(&flag, LossKind::WebGlContextLost, 1));
        assert_eq!(r.losses(), 1);
        // A failed rebuild must leave the flag set so recovery can be retried.
        b.fail_next = Some("temporary OOM");
        let err = r.recover_with_flag(&mut b, &flag).expect_err("failed rebuild");
        assert_eq!(err.code, "web_recovery_failed");
        assert!(flag.lost(), "failed recovery must not clear the loss flag");
        // A duplicate loss signal while still lost is also cleared once recovery commits.
        flag.signal_lost();
        let out = r.recover_with_flag(&mut b, &flag).expect("recovered");
        assert!(out.pending_frame_reissued);
        assert!(!flag.lost(), "committed recovery must clear the loss flag");
        assert!(
            !r.observe(&flag, LossKind::WebGlContextLost, 0),
            "next frame observe must not re-enter on_loss after a committed recovery"
        );
        assert_eq!(r.state(), WebSurfaceState::Running);
        assert_eq!(r.losses(), 1);
        assert!(r.begin_frame());
    }
}
