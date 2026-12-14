// SPDX-License-Identifier: MPL-2.0
//! Public API integration tests for cursor-grab fallback planning, typed errors and effective
//! grab state (FI-23, ADR-11565).

use regia_platform::{
    CURSOR_GRAB_CONFINED_FALLBACK_LOCKED, CURSOR_GRAB_IGNORED, CURSOR_GRAB_LOCKED_FALLBACK_CONFINED,
    CURSOR_GRAB_NOT_SUPPORTED, CURSOR_GRAB_OS_ERROR, CursorGrab, CursorGrabBackend, CursorGrabError,
    CursorGrabErrorKind, CursorGrabState, cursor_grab_fallback_code, plan_cursor_grab, resolve_cursor_grab,
};

#[test]
fn cursor_grab_fallback_table_covers_all_desktop_and_android_backends() {
    // Windows: Locked is a native Win32 lock; X11: Locked falls back to Confined.
    let windows_locked = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Windows, |mode| {
        assert_eq!(mode, CursorGrab::Locked);
        Ok(())
    })
    .expect("Win32 Locked succeeds natively");
    assert_eq!(windows_locked.effective, CursorGrab::Locked);
    assert_eq!(windows_locked.fallback, None);

    let x11_locked = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::X11, |mode| {
        assert_eq!(mode, CursorGrab::Confined);
        Ok(())
    })
    .expect("X11 Locked falls back to Confined");
    assert_eq!(x11_locked.effective, CursorGrab::Confined);
    assert_eq!(x11_locked.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));

    // Confined stays Confined on Windows and X11.
    for backend in [CursorGrabBackend::Windows, CursorGrabBackend::X11] {
        let confined = resolve_cursor_grab(CursorGrab::Confined, backend, |mode| {
            assert_eq!(mode, CursorGrab::Confined);
            Ok(())
        })
        .expect("Confined succeeds directly");
        assert_eq!(confined.effective, CursorGrab::Confined);
        assert_eq!(confined.fallback, None);
    }

    // Wayland: Locked succeeds natively when accepted, or falls back to Confined when refused.
    let native = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
        assert_eq!(mode, CursorGrab::Locked);
        Ok(())
    })
    .expect("Wayland accepts Locked");
    assert_eq!(native.effective, CursorGrab::Locked);
    assert_eq!(native.fallback, None);

    let fallback = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |mode| {
        if mode == CursorGrab::Locked {
            Err((CursorGrabErrorKind::NotSupported, "lock refused".into()))
        } else {
            assert_eq!(mode, CursorGrab::Confined);
            Ok(())
        }
    })
    .expect("Wayland falls back to Confined when Locked is refused");
    assert_eq!(fallback.effective, CursorGrab::Confined);
    assert_eq!(fallback.fallback, Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED));

    // macOS: Confined falls back to Locked; Locked succeeds directly.
    let macos_confined = resolve_cursor_grab(CursorGrab::Confined, CursorGrabBackend::MacOs, |mode| {
        assert_eq!(mode, CursorGrab::Locked);
        Ok(())
    })
    .expect("macOS Confined falls back to Locked");
    assert_eq!(macos_confined.effective, CursorGrab::Locked);
    assert_eq!(
        macos_confined.fallback,
        Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED)
    );

    let macos_locked = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::MacOs, |mode| {
        assert_eq!(mode, CursorGrab::Locked);
        Ok(())
    })
    .expect("macOS Locked succeeds directly");
    assert_eq!(macos_locked.effective, CursorGrab::Locked);
    assert_eq!(macos_locked.fallback, None);

    // Android: non-None requests end in typed NotSupported (never a silent no-op).
    for req in [CursorGrab::Confined, CursorGrab::Locked] {
        let err = resolve_cursor_grab(req, CursorGrabBackend::Android, |_| Ok(()))
            .expect_err("Android refuses grab with typed error");
        assert_eq!(err.kind, CursorGrabErrorKind::NotSupported);
        assert_eq!(err.code(), CURSOR_GRAB_NOT_SUPPORTED);
        assert!(err.is_final());
    }
}

#[test]
fn cursor_grab_refusal_never_produces_silent_noop_and_preserves_effective_state() {
    let mut state = CursorGrabState::for_backend(CursorGrabBackend::Wayland);
    let err = resolve_cursor_grab(CursorGrab::Locked, CursorGrabBackend::Wayland, |_| {
        Err((CursorGrabErrorKind::Os, "window unfocused".into()))
    })
    .expect_err("unfocused window fails with typed Os error");
    assert_eq!(err.code(), CURSOR_GRAB_OS_ERROR);
    assert!(!err.is_final());

    state.record_error(err.clone(), false);
    assert_eq!(state.effective, CursorGrab::None);
    assert_eq!(state.error, Some(err));

    // Ignored error has its own typed code and is non-final.
    let ignored = CursorGrabError::new(
        CursorGrab::Confined,
        CursorGrab::Confined,
        CursorGrabBackend::Windows,
        CursorGrabErrorKind::Ignored,
        "window closing",
    );
    assert_eq!(ignored.code(), CURSOR_GRAB_IGNORED);
    assert!(!ignored.is_final());

    // Helper checks.
    assert_eq!(
        cursor_grab_fallback_code(CursorGrab::Locked, CursorGrab::Confined),
        Some(CURSOR_GRAB_LOCKED_FALLBACK_CONFINED)
    );
    assert_eq!(
        cursor_grab_fallback_code(CursorGrab::Confined, CursorGrab::Locked),
        Some(CURSOR_GRAB_CONFINED_FALLBACK_LOCKED)
    );
    assert_eq!(
        cursor_grab_fallback_code(CursorGrab::Locked, CursorGrab::Locked),
        None
    );
    assert_eq!(
        plan_cursor_grab(CursorGrab::None, CursorGrabBackend::Windows).attempts(),
        &[CursorGrab::None]
    );
}
