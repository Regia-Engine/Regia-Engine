//! Regia patch (ADR-11342, ADR-11635): a few initial drawable attempts can bootstrap a hidden window.
//! Original Regia code; no upstream patch copied.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Occluded attempts a surface may make before its first drawable exists. A window created hidden
/// is shown only after its first present, so an occluded window with no drawable yet must be
/// allowed to try; the bound keeps a covered window from calling `nextDrawable` in a loop.
pub(crate) const HIDDEN_ATTEMPTS: u32 = 3;

/// Per-surface permission for the initial hidden drawable attempts.
#[derive(Debug, Default)]
pub(crate) struct InitialAcquire {
    /// A drawable was returned for this surface (visible or not): the bootstrap is over.
    drawn: AtomicBool,
    /// Occluded attempts granted before the first drawable.
    hidden_attempts: AtomicU32,
}

impl InitialAcquire {
    /// Allows visible windows always. An occluded window is allowed up to [`HIDDEN_ATTEMPTS`]
    /// attempts while no drawable has been returned, and none after the first drawable (the
    /// occlusion short-circuit). An attempt that returned no drawable does not end the bootstrap.
    pub(crate) fn permits(&self, visible: bool) -> bool {
        if visible {
            return true;
        }
        if self.drawn.load(Ordering::Acquire) {
            return false;
        }
        self.hidden_attempts
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < HIDDEN_ATTEMPTS).then_some(n + 1)
            })
            .is_ok()
    }

    /// Records that `nextDrawable` returned a drawable: the hidden allowance is spent.
    pub(crate) fn drawn(&self) {
        self.drawn.store(true, Ordering::Release);
    }
}
