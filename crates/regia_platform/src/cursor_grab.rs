// SPDX-License-Identifier: MPL-2.0
//! Cursor-grab fallback planning, typed errors, and effective state (`docs/specs/11-platform-and-input.md`
//! § 1, ADR-11565).
//!
//! Each OS backend lives behind the `platform/<os>.rs` seam (`docs/04-conventions.md` § 8). This
//! module holds the platform-independent types and fallback table so headless builds and unit tests
//! on any host can exercise every desktop and mobile backend without a live window.

use regia_app::prelude::*;

use crate::window::CursorGrab;

/// Fallback reason code: `Locked` was applied as `Confined` (X11/Xwayland, or a backend whose
/// toolkit returned `NotSupported` for `Locked`).
pub const CURSOR_GRAB_LOCKED_FALLBACK_CONFINED: &str = "locked_fallback_confined";

/// Fallback reason code: `Confined` was applied as `Locked` (macOS, where AppKit has no confine).
pub const CURSOR_GRAB_CONFINED_FALLBACK_LOCKED: &str = "confined_fallback_locked";

/// Error code: the backend does not support cursor grabbing (or any mode in the fallback chain).
pub const CURSOR_GRAB_NOT_SUPPORTED: &str = "cursor_grab_not_supported";

/// Error code: the OS or display server rejected the grab (for example, the window is unfocused or
/// occluded).
pub const CURSOR_GRAB_OS_ERROR: &str = "cursor_grab_os_error";

/// Error code: the windowing backend ignored the grab request (for example, the window is closing).
pub const CURSOR_GRAB_IGNORED: &str = "cursor_grab_ignored";

/// Which windowing backend is applying a [`CursorGrab`] request (ADR-11565).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum CursorGrabBackend {
    /// Win32: `Locked` and `Confined` both apply natively (`ClipCursor`).
    Windows,
    /// X11 or Xwayland: `Locked` falls back to `Confined`.
    X11,
    /// Wayland: `Locked` is tried first and falls back to `Confined` only if the toolkit returns
    /// `NotSupported` for `Locked`.
    Wayland,
    /// AppKit on macOS: `Confined` falls back to `Locked`.
    MacOs,
    /// Android: OS cursor grab is not supported.
    Android,
    /// Any other or unknown backend (for example before an OS window exists).
    #[default]
    Other,
}

impl CursorGrabBackend {
    /// Stable lowercase backend name used in errors, logs and the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::X11 => "x11",
            Self::Wayland => "wayland",
            Self::MacOs => "macos",
            Self::Android => "android",
            Self::Other => "other",
        }
    }
}

/// Structured category for a failed OS cursor-grab request (ADR-11565).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CursorGrabErrorKind {
    /// The backend or compositor does not support cursor grabbing (or any mode in the fallback
    /// chain).
    NotSupported,
    /// The OS or windowing server rejected the grab (for example, the window is unfocused or
    /// occluded).
    Os,
    /// The windowing backend ignored the request (for example, the window is closing).
    Ignored,
}

impl CursorGrabErrorKind {
    /// Stable lowercase protocol error code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotSupported => CURSOR_GRAB_NOT_SUPPORTED,
            Self::Os => CURSOR_GRAB_OS_ERROR,
            Self::Ignored => CURSOR_GRAB_IGNORED,
        }
    }

    /// `true` when retrying the same request on a later frame will not succeed on this platform.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::NotSupported)
    }
}

/// Typed error returned when applying a [`CursorGrab`] request to an OS window fails: a transient
/// refusal of a mode, or `NotSupported` from every mode in the platform plan (ADR-11565).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "cursor grab {requested:?} failed on {backend} (attempted {attempted:?}, {code}): {message}",
    backend = backend.name(),
    code = kind.code(),
)]
#[non_exhaustive]
pub struct CursorGrabError {
    /// The grab mode requested (after [`CursorRelease`](crate::CursorRelease)).
    pub requested: CursorGrab,
    /// The last grab mode attempted with the OS backend.
    pub attempted: CursorGrab,
    /// The windowing backend that refused the grab.
    pub backend: CursorGrabBackend,
    /// Structured error category.
    pub kind: CursorGrabErrorKind,
    /// Human-readable OS or toolkit error detail.
    pub message: String,
}

impl CursorGrabError {
    /// Constructs a typed cursor-grab error.
    #[must_use]
    pub fn new(
        requested: CursorGrab,
        attempted: CursorGrab,
        backend: CursorGrabBackend,
        kind: CursorGrabErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            requested,
            attempted,
            backend,
            kind,
            message: message.into(),
        }
    }

    /// Stable lowercase protocol error code for [`Self::kind`].
    #[must_use]
    pub const fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// `true` when retrying the same request on a later frame will not succeed on this platform.
    #[must_use]
    pub const fn is_final(&self) -> bool {
        self.kind.is_final()
    }
}

/// Ordered sequence of [`CursorGrab`] modes to attempt on a backend for one request (ADR-11565).
///
/// An empty plan means the backend has no working grab mode for the request (for example,
/// `Confined` or `Locked` on Android), so the request fails immediately with
/// [`CursorGrabErrorKind::NotSupported`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorGrabPlan {
    modes: [CursorGrab; 2],
    len: usize,
}

impl CursorGrabPlan {
    /// An empty plan (no supported grab mode).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            modes: [CursorGrab::None, CursorGrab::None],
            len: 0,
        }
    }

    /// A single-mode plan.
    #[must_use]
    pub const fn one(mode: CursorGrab) -> Self {
        Self {
            modes: [mode, CursorGrab::None],
            len: 1,
        }
    }

    /// A two-step plan: try `primary` first, and try `fallback` only if `primary` returns
    /// [`CursorGrabErrorKind::NotSupported`].
    #[must_use]
    pub const fn two(primary: CursorGrab, fallback: CursorGrab) -> Self {
        Self {
            modes: [primary, fallback],
            len: 2,
        }
    }

    /// The ordered candidate modes to try.
    #[must_use]
    pub fn attempts(&self) -> &[CursorGrab] {
        &self.modes[..self.len]
    }

    /// `true` when the backend has no supported mode for the request.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Successful outcome of applying a [`CursorGrab`] request through the platform seam (ADR-11565).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CursorGrabApplied {
    /// The grab mode requested (after [`CursorRelease`](crate::CursorRelease)).
    pub requested: CursorGrab,
    /// The grab mode actually in effect on the OS window.
    pub effective: CursorGrab,
    /// The backend that applied the grab.
    pub backend: CursorGrabBackend,
    /// Fallback code when `effective != requested`, or `None` when the requested mode took effect.
    pub fallback: Option<&'static str>,
}

/// Effective cursor-grab state of a [`Window`](crate::Window) entity (ADR-11565).
///
/// Games write their desired grab mode to [`Window::cursor_grab`](crate::Window::cursor_grab).
/// After `PostUpdate` applies changes through the `platform/<os>.rs` seam, this component reports
/// which mode is actually in effect on the OS window, which backend applied it, whether a fallback
/// occurred, whether [`CursorRelease`](crate::CursorRelease) is holding the cursor free, and any
/// typed [`CursorGrabError`] from the last attempt.
#[derive(Component, Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CursorGrabState {
    /// The grab mode most recently requested from the OS (after [`CursorRelease`](crate::CursorRelease)).
    pub requested: CursorGrab,
    /// The grab mode actually in effect on the OS window.
    pub effective: CursorGrab,
    /// The windowing backend handling this window.
    pub backend: CursorGrabBackend,
    /// Fallback code when the effective mode came from a platform fallback for the current request
    /// (for example [`CURSOR_GRAB_LOCKED_FALLBACK_CONFINED`]), else `None`. `None` also when the
    /// requested mode is in effect, and after a failed request that the earlier fallback no longer
    /// describes: a failed `Locked` after a plain `Confined` leaves `requested` = `Locked`,
    /// `effective` = `Confined`, `fallback` = `None` and `error` set.
    pub fallback: Option<&'static str>,
    /// Typed error from the last grab attempt if it failed; cleared when a subsequent grab succeeds.
    pub error: Option<CursorGrabError>,
    /// `true` while [`CursorRelease`](crate::CursorRelease) holds the cursor free regardless of
    /// [`Window::cursor_grab`](crate::Window::cursor_grab).
    pub held_by_release: bool,
    /// Total grab transitions applied or attempted through the platform seam.
    pub transitions: u64,
}

impl CursorGrabState {
    /// Initial state for a freshly created OS window on `backend` (free cursor, no error).
    #[must_use]
    pub const fn for_backend(backend: CursorGrabBackend) -> Self {
        Self {
            requested: CursorGrab::None,
            effective: CursorGrab::None,
            backend,
            fallback: None,
            error: None,
            held_by_release: false,
            transitions: 0,
        }
    }

    /// Records a successful grab transition and clears any prior error.
    pub fn record_applied(&mut self, applied: CursorGrabApplied, held_by_release: bool) {
        self.requested = applied.requested;
        self.effective = applied.effective;
        self.backend = applied.backend;
        self.fallback = applied.fallback;
        self.error = None;
        self.held_by_release = held_by_release;
        self.transitions += 1;
    }

    /// Records a failed grab attempt without clobbering [`Self::effective`], because the OS window
    /// keeps whatever grab mode was already in effect.
    ///
    /// [`Self::fallback`] is kept only while it still describes the new request against the
    /// unchanged effective mode (`cursor_grab_fallback_code(requested, effective)`); otherwise it
    /// is cleared, so a refused request whose mode equals the effective mode reports no fallback.
    pub fn record_error(&mut self, error: CursorGrabError, held_by_release: bool) {
        self.requested = error.requested;
        self.backend = error.backend;
        let still_describes = cursor_grab_fallback_code(self.requested, self.effective);
        self.fallback = self.fallback.filter(|code| Some(*code) == still_describes);
        self.error = Some(error);
        self.held_by_release = held_by_release;
        self.transitions += 1;
    }

    /// Clears a stale failure when the request returns to [`CursorGrab::None`] (for example when
    /// [`CursorRelease`](crate::CursorRelease) engages or the game cancels a grab that never
    /// succeeded) and no OS grab is active.
    pub fn clear_abandoned_error(&mut self, held_by_release: bool) {
        self.requested = CursorGrab::None;
        self.held_by_release = held_by_release;
        if self.effective == CursorGrab::None {
            self.fallback = None;
            self.error = None;
        }
    }

    /// `true` when the active effective mode came from a platform fallback.
    #[must_use]
    pub const fn is_fallback(&self) -> bool {
        self.fallback.is_some()
    }
}

/// Returns the fallback code when `effective` differs from `requested`, or `None` otherwise.
#[must_use]
pub const fn cursor_grab_fallback_code(requested: CursorGrab, effective: CursorGrab) -> Option<&'static str> {
    match (requested, effective) {
        (CursorGrab::Locked, CursorGrab::Confined) => Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED),
        (CursorGrab::Confined, CursorGrab::Locked) => Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED),
        _ => None,
    }
}

/// Plans the ordered candidate modes to try for `requested` on `backend` (ADR-11565).
///
/// - `None`: releases the grab (`[None]`) on every backend.
/// - `Windows`: `Locked` tries `Locked` (winit 0.30.13 clips the Win32 cursor to a 1x1 rect),
///   then `Confined` only if `Locked` returns `NotSupported`; `Confined` tries `Confined`.
/// - `X11`: `Locked` goes directly to `Confined` (winit 0.30.13 returns `NotSupported` for
///   `Locked` on X11/Xwayland before any grab); `Confined` tries `Confined`.
/// - `Wayland`: `Locked` tries `Locked`, then `Confined` only if `Locked` returns `NotSupported`;
///   `Confined` tries `Confined`. winit 0.30.13 answers both modes alike on Wayland (both
///   `NotSupported` without `zwp_pointer_constraints_v1`, both `Ok` with it) and does not wait for
///   the compositor to accept a lock, so a lock-only refusal is not observable through it.
/// - `MacOs`: `Confined` falls back directly to `Locked` (AppKit has no confine); `Locked` tries
///   `Locked`.
/// - `Android`: `Confined` and `Locked` yield an empty plan and fail with
///   [`CursorGrabErrorKind::NotSupported`].
/// - `Other`: `Confined` tries `Confined`; `Locked` tries `Locked` then `Confined`.
#[must_use]
pub const fn plan_cursor_grab(requested: CursorGrab, backend: CursorGrabBackend) -> CursorGrabPlan {
    match (requested, backend) {
        (CursorGrab::None, _) => CursorGrabPlan::one(CursorGrab::None),
        (_, CursorGrabBackend::Android) => CursorGrabPlan::empty(),
        (CursorGrab::Confined, CursorGrabBackend::MacOs) => CursorGrabPlan::one(CursorGrab::Locked),
        (CursorGrab::Confined, _) => CursorGrabPlan::one(CursorGrab::Confined),
        (CursorGrab::Locked, CursorGrabBackend::X11) => CursorGrabPlan::one(CursorGrab::Confined),
        (CursorGrab::Locked, CursorGrabBackend::MacOs) => CursorGrabPlan::one(CursorGrab::Locked),
        (
            CursorGrab::Locked,
            CursorGrabBackend::Windows | CursorGrabBackend::Wayland | CursorGrabBackend::Other,
        ) => CursorGrabPlan::two(CursorGrab::Locked, CursorGrab::Confined),
    }
}

/// Runs the fallback table for `(requested, backend)` against `try_grab` (ADR-11565).
///
/// Returns [`CursorGrabApplied`] with the mode that succeeded and any fallback code, or a typed
/// [`CursorGrabError`] (never a silent no-op). The plan steps to its next mode only after
/// [`CursorGrabErrorKind::NotSupported`]: that refusal is permanent for the mode on this backend.
/// A transient refusal (`Os`, `Ignored`; for example an unfocused window) is returned at once
/// with the mode that was refused, so the caller retries the original mode on a later frame
/// instead of storing a fallback as final.
pub fn resolve_cursor_grab<F>(
    requested: CursorGrab,
    backend: CursorGrabBackend,
    mut try_grab: F,
) -> Result<CursorGrabApplied, CursorGrabError>
where
    F: FnMut(CursorGrab) -> Result<(), (CursorGrabErrorKind, String)>,
{
    let plan = plan_cursor_grab(requested, backend);
    if plan.is_empty() {
        return Err(CursorGrabError::new(
            requested,
            requested,
            backend,
            CursorGrabErrorKind::NotSupported,
            format!(
                "cursor grab `{}` is not supported on {}",
                requested.name(),
                backend.name()
            ),
        ));
    }

    let mut last_error: Option<CursorGrabError> = None;
    for &candidate in plan.attempts() {
        match try_grab(candidate) {
            Ok(()) => {
                return Ok(CursorGrabApplied {
                    requested,
                    effective: candidate,
                    backend,
                    fallback: cursor_grab_fallback_code(requested, candidate),
                });
            }
            Err((kind, message)) => {
                let err = CursorGrabError::new(requested, candidate, backend, kind, message);
                if !err.is_final() {
                    return Err(err);
                }
                last_error = Some(err);
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        CursorGrabError::new(
            requested,
            requested,
            backend,
            CursorGrabErrorKind::NotSupported,
            format!("cursor grab `{}` failed on {}", requested.name(), backend.name()),
        )
    }))
}

/// Applies `requested` to an OS window through the `platform/<os>.rs` seam (ADR-11565).
///
/// Returns the effective grab mode (including any platform fallback) or a typed
/// [`CursorGrabError`].
#[cfg(has_window)]
pub fn apply_cursor_grab(
    window: &crate::OsWindow,
    requested: CursorGrab,
) -> Result<CursorGrabApplied, CursorGrabError> {
    crate::platform::apply_cursor_grab(window, requested)
}

/// Shared winit caller used by desktop `platform/<os>.rs` implementations.
#[cfg(all(has_window, not(target_os = "android")))]
pub(crate) fn apply_winit_cursor_grab(
    window: &winit::window::Window,
    requested: CursorGrab,
    backend: CursorGrabBackend,
) -> Result<CursorGrabApplied, CursorGrabError> {
    resolve_cursor_grab(requested, backend, |candidate| {
        let mode = match candidate {
            CursorGrab::None => winit::window::CursorGrabMode::None,
            CursorGrab::Confined => winit::window::CursorGrabMode::Confined,
            CursorGrab::Locked => winit::window::CursorGrabMode::Locked,
        };
        window.set_cursor_grab(mode).map_err(classify_winit_error)
    })
}

/// Classifies a winit [`winit::error::ExternalError`] into a structured kind and message.
#[cfg(all(has_window, not(target_os = "android")))]
fn classify_winit_error(err: winit::error::ExternalError) -> (CursorGrabErrorKind, String) {
    match err {
        winit::error::ExternalError::NotSupported(inner) => {
            (CursorGrabErrorKind::NotSupported, inner.to_string())
        }
        winit::error::ExternalError::Os(inner) => (CursorGrabErrorKind::Os, inner.to_string()),
        winit::error::ExternalError::Ignored => (
            CursorGrabErrorKind::Ignored,
            "window ignored cursor grab request".to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_table_matches_every_platform_contract() {
        // None always maps to [None] on every backend.
        for backend in [
            CursorGrabBackend::Windows,
            CursorGrabBackend::X11,
            CursorGrabBackend::Wayland,
            CursorGrabBackend::MacOs,
            CursorGrabBackend::Android,
            CursorGrabBackend::Other,
        ] {
            assert_eq!(
                plan_cursor_grab(CursorGrab::None, backend).attempts(),
                &[CursorGrab::None],
                "{backend:?}"
            );
        }

        // Windows: winit 0.30.13 implements Locked on Win32 (a 1x1 `ClipCursor` rect), so Locked
        // is tried first; Confined is the step after a `NotSupported` refusal only.
        assert_eq!(
            plan_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Windows).attempts(),
            &[CursorGrab::Locked, CursorGrab::Confined]
        );
        // X11: winit 0.30.13 returns `NotSupported` for Locked before any grab, so Locked goes
        // straight to Confined.
        assert_eq!(
            plan_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11).attempts(),
            &[CursorGrab::Confined]
        );
        for backend in [CursorGrabBackend::Windows, CursorGrabBackend::X11] {
            assert_eq!(
                plan_cursor_grab(CursorGrab::Confined, backend).attempts(),
                &[CursorGrab::Confined],
                "{backend:?} Confined stays Confined"
            );
        }

        // Wayland: Locked tries Locked first, then Confined; Confined stays Confined.
        assert_eq!(
            plan_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland).attempts(),
            &[CursorGrab::Locked, CursorGrab::Confined]
        );
        assert_eq!(
            plan_cursor_grab(CursorGrab::Confined, CursorGrabBackend::Wayland).attempts(),
            &[CursorGrab::Confined]
        );

        // macOS: Confined -> Locked; Locked -> Locked.
        assert_eq!(
            plan_cursor_grab(CursorGrab::Confined, CursorGrabBackend::MacOs).attempts(),
            &[CursorGrab::Locked]
        );
        assert_eq!(
            plan_cursor_grab(CursorGrab::Locked, CursorGrabBackend::MacOs).attempts(),
            &[CursorGrab::Locked]
        );

        // Android: Confined and Locked have empty plans (typed NotSupported).
        assert!(plan_cursor_grab(CursorGrab::Confined, CursorGrabBackend::Android).is_empty());
        assert!(plan_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Android).is_empty());
    }

    #[test]
    fn resolve_wayland_locked_falls_back_to_confined_when_toolkit_refuses_locked() {
        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            tried.push(mode);
            if mode == CursorGrab::Locked {
                Err((
                    CursorGrabErrorKind::NotSupported,
                    "compositor lacks zwp_pointer_constraints lock".into(),
                ))
            } else {
                Ok(())
            }
        })
        .expect("Wayland Locked must fall back to Confined instead of failing");

        assert_eq!(tried, [CursorGrab::Locked, CursorGrab::Confined]);
        assert_eq!(applied.requested, CursorGrab::Locked);
        assert_eq!(applied.effective, CursorGrab::Confined);
        assert_eq!(applied.backend, CursorGrabBackend::Wayland);
        assert_eq!(applied.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));
    }

    #[test]
    fn resolve_wayland_locked_keeps_locked_when_supported() {
        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            tried.push(mode);
            Ok(())
        })
        .expect("Wayland Locked succeeds natively");

        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(applied.effective, CursorGrab::Locked);
        assert_eq!(applied.fallback, None);
    }

    #[test]
    fn resolve_windows_x11_and_macos_report_effective_mode_and_fallback_reason() {
        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |mode| {
            tried.push(mode);
            Ok(())
        })
        .expect("X11 Locked -> Confined");
        assert_eq!(tried, [CursorGrab::Confined]);
        assert_eq!(applied.requested, CursorGrab::Locked);
        assert_eq!(applied.effective, CursorGrab::Confined);
        assert_eq!(applied.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));

        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Confined, CursorGrabBackend::MacOs, |mode| {
            tried.push(mode);
            Ok(())
        })
        .expect("macOS Confined -> Locked");
        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(applied.requested, CursorGrab::Confined);
        assert_eq!(applied.effective, CursorGrab::Locked);
        assert_eq!(applied.fallback, Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED));
    }

    #[test]
    fn resolve_returns_typed_error_and_never_silent_noop_on_refusal() {
        // Android refuses non-None requests with typed NotSupported without invoking callback.
        let mut calls = 0;
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Android, |_| {
            calls += 1;
            Ok(())
        })
        .expect_err("Android must return typed NotSupported");
        assert_eq!(calls, 0);
        assert_eq!(err.kind, CursorGrabErrorKind::NotSupported);
        assert_eq!(err.code(), CURSOR_GRAB_NOT_SUPPORTED);
        assert!(err.is_final());

        // Android releasing (None) succeeds with effective None.
        let released = resolve_cursor_grab(CursorGrab::None, CursorGrabBackend::Android, |_| Ok(()))
            .expect("Android None succeeds");
        assert_eq!(released.effective, CursorGrab::None);
        assert_eq!(released.fallback, None);

        // Wayland: Locked fails with Os (unfocused) -> the non-final Os error is returned without
        // trying Confined, so the caller retries Locked on focus gain.
        let mut tried = Vec::new();
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            tried.push(mode);
            if mode == CursorGrab::Locked {
                Err((CursorGrabErrorKind::Os, "surface unfocused".into()))
            } else {
                Err((CursorGrabErrorKind::NotSupported, "no confine".into()))
            }
        })
        .expect_err("Locked failed");
        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(err.kind, CursorGrabErrorKind::Os);
        assert_eq!(err.attempted, CursorGrab::Locked);
        assert!(!err.is_final());
        assert_eq!(err.code(), CURSOR_GRAB_OS_ERROR);

        // Wayland: both NotSupported -> final NotSupported error.
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |_| {
            Err((CursorGrabErrorKind::NotSupported, "no pointer constraints".into()))
        })
        .expect_err("both unsupported");
        assert_eq!(err.kind, CursorGrabErrorKind::NotSupported);
        assert!(err.is_final());
    }

    #[test]
    fn resolve_windows_locked_applies_win32_lock_without_fallback() {
        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Windows, |mode| {
            tried.push(mode);
            Ok(())
        })
        .expect("Win32 Locked succeeds natively");
        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(applied.requested, CursorGrab::Locked);
        assert_eq!(applied.effective, CursorGrab::Locked);
        assert_eq!(applied.backend, CursorGrabBackend::Windows);
        assert_eq!(applied.fallback, None);

        // An unfocused or denied Win32 lock (`ClipCursor` fails, winit returns `Os`) stays a
        // retryable Locked error; it is not turned into a Confined grab.
        let mut tried = Vec::new();
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Windows, |mode| {
            tried.push(mode);
            if mode == CursorGrab::Locked {
                Err((CursorGrabErrorKind::Os, "Access is denied. (os error 5)".into()))
            } else {
                Ok(())
            }
        })
        .expect_err("denied lock is an error");
        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(err.kind, CursorGrabErrorKind::Os);
        assert_eq!(err.attempted, CursorGrab::Locked);
    }

    #[test]
    fn resolve_steps_to_fallback_only_after_not_supported() {
        for (backend, requested, transient) in [
            (
                CursorGrabBackend::Wayland,
                CursorGrab::Locked,
                CursorGrabErrorKind::Os,
            ),
            (
                CursorGrabBackend::Wayland,
                CursorGrab::Locked,
                CursorGrabErrorKind::Ignored,
            ),
            (
                CursorGrabBackend::Windows,
                CursorGrab::Locked,
                CursorGrabErrorKind::Os,
            ),
            (
                CursorGrabBackend::Other,
                CursorGrab::Locked,
                CursorGrabErrorKind::Ignored,
            ),
        ] {
            let mut tried = Vec::new();
            let err = resolve_cursor_grab(requested, backend, |mode| {
                tried.push(mode);
                if mode == requested {
                    Err((transient, "transient refusal".into()))
                } else {
                    Ok(())
                }
            })
            .expect_err("a transient refusal of the requested mode is returned, not stepped past");
            assert_eq!(tried, [requested], "{backend:?} {transient:?}");
            assert_eq!(err.kind, transient);
            assert!(!err.is_final());
        }

        // NotSupported on the first step does continue to the next mode.
        for backend in [
            CursorGrabBackend::Wayland,
            CursorGrabBackend::Windows,
            CursorGrabBackend::Other,
        ] {
            let mut tried = Vec::new();
            let applied = resolve_cursor_grab(CursorGrab::Locked, backend, |mode| {
                tried.push(mode);
                if mode == CursorGrab::Locked {
                    Err((CursorGrabErrorKind::NotSupported, "no lock".into()))
                } else {
                    Ok(())
                }
            })
            .expect("NotSupported Locked steps to Confined");
            assert_eq!(tried, [CursorGrab::Locked, CursorGrab::Confined], "{backend:?}");
            assert_eq!(applied.effective, CursorGrab::Confined);
            assert_eq!(applied.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));
        }

        // NotSupported then a transient error on the fallback: the transient error is returned.
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            if mode == CursorGrab::Locked {
                Err((CursorGrabErrorKind::NotSupported, "no lock".into()))
            } else {
                Err((CursorGrabErrorKind::Os, "pointer not over surface".into()))
            }
        })
        .expect_err("both failed");
        assert_eq!(err.kind, CursorGrabErrorKind::Os);
        assert_eq!(err.attempted, CursorGrab::Confined);
    }

    #[test]
    fn resolve_wayland_matches_winit_0_30_13_paired_results() {
        // winit 0.30.13 answers Locked and Confined alike on Wayland: both `NotSupported` when
        // the compositor has no `zwp_pointer_constraints_v1`, both `Ok` when it has one.
        let mut tried = Vec::new();
        let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            tried.push(mode);
            Err((CursorGrabErrorKind::NotSupported, "no pointer constraints".into()))
        })
        .expect_err("no pointer constraints global");
        assert_eq!(tried, [CursorGrab::Locked, CursorGrab::Confined]);
        assert_eq!(err.kind, CursorGrabErrorKind::NotSupported);
        assert_eq!(err.code(), CURSOR_GRAB_NOT_SUPPORTED);
        assert_eq!(err.attempted, CursorGrab::Confined);
        assert!(err.is_final());

        let mut tried = Vec::new();
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
            tried.push(mode);
            Ok(())
        })
        .expect("pointer constraints global present");
        assert_eq!(tried, [CursorGrab::Locked]);
        assert_eq!(applied.effective, CursorGrab::Locked);
        assert_eq!(applied.fallback, None);
    }

    #[test]
    fn record_error_drops_fallback_that_no_longer_describes_the_request() {
        // X11: Locked applied as Confined, then a Confined request refused with Os.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::X11);
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |_| Ok(()))
            .expect("x11 fallback");
        state.record_applied(applied, false);
        assert_eq!(state.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));
        state.record_error(
            CursorGrabError::new(
                CursorGrab::Confined,
                CursorGrab::Confined,
                CursorGrabBackend::X11,
                CursorGrabErrorKind::Os,
                "confine location not viewable",
            ),
            false,
        );
        assert_eq!(state.requested, CursorGrab::Confined);
        assert_eq!(state.effective, CursorGrab::Confined);
        assert_eq!(state.fallback, None);
        assert!(!state.is_fallback());
        assert!(state.error.is_some());

        // macOS: Confined applied as Locked, then a Locked request refused with Os.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::MacOs);
        let applied = resolve_cursor_grab(CursorGrab::Confined, CursorGrabBackend::MacOs, |_| Ok(()))
            .expect("macos fallback");
        state.record_applied(applied, false);
        assert_eq!(state.fallback, Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED));
        state.record_error(
            CursorGrabError::new(
                CursorGrab::Locked,
                CursorGrab::Locked,
                CursorGrabBackend::MacOs,
                CursorGrabErrorKind::Os,
                "CGAssociateMouseAndMouseCursorPosition failed",
            ),
            false,
        );
        assert_eq!(state.effective, CursorGrab::Locked);
        assert_eq!(state.fallback, None);

        // A retried request that still matches the active fallback keeps its code.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::X11);
        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |_| Ok(()))
            .expect("x11 fallback");
        state.record_applied(applied, false);
        state.record_error(
            CursorGrabError::new(
                CursorGrab::Locked,
                CursorGrab::Confined,
                CursorGrabBackend::X11,
                CursorGrabErrorKind::Os,
                "GrabNotViewable",
            ),
            false,
        );
        assert_eq!(state.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));

        // A failed request that differs from the effective mode, where the effective mode did not
        // come from a fallback, does not invent one.
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::Wayland);
        let applied = resolve_cursor_grab(CursorGrab::Confined, CursorGrabBackend::Wayland, |_| Ok(()))
            .expect("confine");
        state.record_applied(applied, false);
        state.record_error(
            CursorGrabError::new(
                CursorGrab::Locked,
                CursorGrab::Locked,
                CursorGrabBackend::Wayland,
                CursorGrabErrorKind::Os,
                "unfocused",
            ),
            false,
        );
        assert_eq!(state.effective, CursorGrab::Confined);
        assert_eq!(state.fallback, None);
    }

    #[test]
    fn cursor_grab_state_tracks_effective_mode_fallback_and_errors() {
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::X11);
        assert_eq!(state.effective, CursorGrab::None);
        assert_eq!(state.backend, CursorGrabBackend::X11);
        assert!(!state.is_fallback());
        assert!(state.error.is_none());

        let applied = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |_| Ok(()))
            .expect("x11 fallback");
        state.record_applied(applied, false);
        assert_eq!(state.requested, CursorGrab::Locked);
        assert_eq!(state.effective, CursorGrab::Confined);
        assert_eq!(state.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));
        assert!(state.is_fallback());
        assert!(state.error.is_none());
        assert_eq!(state.transitions, 1);

        // A failed grab attempt records the typed error without clobbering the active effective mode.
        let err = CursorGrabError::new(
            CursorGrab::Locked,
            CursorGrab::Confined,
            CursorGrabBackend::X11,
            CursorGrabErrorKind::Os,
            "GrabNotViewable",
        );
        state.record_error(err.clone(), false);
        assert_eq!(state.effective, CursorGrab::Confined);
        assert_eq!(state.error, Some(err));
        assert_eq!(state.transitions, 2);

        // Release hold applies None and clears the error.
        let released =
            resolve_cursor_grab(CursorGrab::None, CursorGrabBackend::X11, |_| Ok(())).expect("release");
        state.record_applied(released, true);
        assert_eq!(state.effective, CursorGrab::None);
        assert!(state.held_by_release);
        assert!(state.error.is_none());
        assert!(!state.is_fallback());
        assert_eq!(state.transitions, 3);
    }

    #[test]
    fn abandoned_grab_error_clears_when_returning_to_none() {
        let mut state = CursorGrabState::for_backend(CursorGrabBackend::Windows);
        let err = CursorGrabError::new(
            CursorGrab::Locked,
            CursorGrab::Confined,
            CursorGrabBackend::Windows,
            CursorGrabErrorKind::Os,
            "Access is denied. (os error 5)",
        );
        state.record_error(err, false);
        assert_eq!(state.effective, CursorGrab::None);
        assert!(state.error.is_some());

        state.clear_abandoned_error(true);
        assert_eq!(state.requested, CursorGrab::None);
        assert_eq!(state.effective, CursorGrab::None);
        assert!(state.held_by_release);
        assert!(state.error.is_none());
        assert!(state.fallback.is_none());
    }

    #[test]
    fn cursor_grab_codes_and_names_are_protocol_safe() {
        for code in [
            CURSOR_GRAB_LOCKED_FALLBACK_CONFINED,
            CURSOR_GRAB_CONFINED_FALLBACK_LOCKED,
            CURSOR_GRAB_NOT_SUPPORTED,
            CURSOR_GRAB_OS_ERROR,
            CURSOR_GRAB_IGNORED,
            CursorGrabBackend::Windows.name(),
            CursorGrabBackend::X11.name(),
            CursorGrabBackend::Wayland.name(),
            CursorGrabBackend::MacOs.name(),
            CursorGrabBackend::Android.name(),
            CursorGrabBackend::Other.name(),
            CursorGrab::None.name(),
            CursorGrab::Confined.name(),
            CursorGrab::Locked.name(),
        ] {
            assert!(
                !code.is_empty()
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "bad protocol code: {code}"
            );
        }
    }
}
