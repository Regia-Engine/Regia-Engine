// SPDX-License-Identifier: MPL-2.0
//! Background-work helpers: run a worker thread only on what the game leaves over.

/// Lowers the calling thread's priority for background work (a pak integrity check) so it
/// neither takes the frame thread's core nor competes much with asset streaming for the disk.
///
/// - Linux: nice 19 and the idle IO class (per thread). The IO class only matters under the BFQ
///   scheduler; NVMe's default (`none`) and mq-deadline ignore it, so callers still throttle.
/// - Android: nice 19.
/// - Windows: `THREAD_MODE_BACKGROUND_BEGIN` (low CPU, IO and memory priority).
///
/// Best effort: returns `false` when nothing could be lowered (other platforms).
#[must_use]
pub fn lower_current_thread_priority() -> bool {
    imp::lower()
}

/// Environment variable that keeps the frame thread at normal priority: `normal` (or `0`) turns
/// [`raise_frame_thread_priority`] off, for an A/B run (ADR-10795).
pub const FRAME_THREAD_PRIORITY_ENV: &str = "REGIA_FRAME_THREAD_PRIORITY";

/// The frame thread's priority as [`raise_frame_thread_priority`] left it, as `pacing.get`
/// reports it (`frame_thread_priority`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameThreadPriority {
    /// Not raised: the platform has no boost here (not Windows), or the runner has not started.
    Normal,
    /// Raised one step above normal (Windows `THREAD_PRIORITY_ABOVE_NORMAL`).
    AboveNormal,
    /// Left at normal by [`FRAME_THREAD_PRIORITY_ENV`].
    OptedOut,
    /// The OS refused the change.
    Refused,
}

impl FrameThreadPriority {
    /// The name `pacing.get` reports: `normal`, `above_normal`, `opted_out` or `refused`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::AboveNormal => "above_normal",
            Self::OptedOut => "opted_out",
            Self::Refused => "refused",
        }
    }

    fn code(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::AboveNormal => 1,
            Self::OptedOut => 2,
            Self::Refused => 3,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => Self::AboveNormal,
            2 => Self::OptedOut,
            3 => Self::Refused,
            _ => Self::Normal,
        }
    }
}

static FRAME_THREAD_PRIORITY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether the frame thread is raised on `os` (spelled as [`std::env::consts::OS`]) with
/// [`FRAME_THREAD_PRIORITY_ENV`] set to `env`: on Windows unless the variable says `normal` or `0`.
///
/// Windows only (ADR-10795): a normal-priority thread there loses its core to any other
/// normal-priority work for a whole scheduler quantum, and the frame cap's sleep-then-spin wait
/// came back up to 1.5 ms late at p99 on a 4-core laptop with two busy cores; one step above
/// normal brought it to 0.2 µs. Linux and Android keep their own scheduling (the Android display
/// pacer already runs on the choreographer's tick).
#[must_use]
pub fn frame_thread_boost_wanted(os: &str, env: Option<&str>) -> bool {
    os == "windows" && !matches!(env.map(str::trim), Some("normal" | "0"))
}

/// Raises the calling thread, the frame thread, one step above normal priority where
/// [`frame_thread_boost_wanted`] says so, and records the result for [`frame_thread_priority`].
/// The runner calls it once, on the thread that runs the event loop. Best effort: a refusal is
/// logged and the thread runs on at normal priority.
pub fn raise_frame_thread_priority() -> FrameThreadPriority {
    let state = boost_current_thread("frame");
    FRAME_THREAD_PRIORITY.store(state.code(), std::sync::atomic::Ordering::Relaxed);
    state
}

static RENDER_THREAD_PRIORITY: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Raises the calling thread, a render thread that records and submits frames apart from the
/// event loop (`regia_render::with_render_thread`, ADR-2074), the way
/// [`raise_frame_thread_priority`] raises the frame thread: the same policy and the same
/// [`FRAME_THREAD_PRIORITY_ENV`] opt-out, recorded apart for [`render_thread_priority`]
/// (ADR-10866). A normal-priority render thread on Windows loses its core to other
/// normal-priority work for a whole quantum, as the frame thread did.
pub fn raise_render_thread_priority() -> FrameThreadPriority {
    let state = boost_current_thread("render");
    RENDER_THREAD_PRIORITY.store(state.code(), std::sync::atomic::Ordering::Relaxed);
    state
}

/// What the last [`raise_render_thread_priority`] did ([`FrameThreadPriority::Normal`] before a
/// render thread started, and on every platform but Windows).
#[must_use]
pub fn render_thread_priority() -> FrameThreadPriority {
    FrameThreadPriority::from_code(RENDER_THREAD_PRIORITY.load(std::sync::atomic::Ordering::Relaxed))
}

/// The policy of [`raise_frame_thread_priority`] applied to the calling thread; `role` names it
/// in the log.
fn boost_current_thread(role: &str) -> FrameThreadPriority {
    let env = regia_core::brand::env_var(FRAME_THREAD_PRIORITY_ENV).ok();
    let state = if !cfg!(windows) {
        FrameThreadPriority::Normal
    } else if !frame_thread_boost_wanted(std::env::consts::OS, env.as_deref()) {
        FrameThreadPriority::OptedOut
    } else if imp::raise() {
        FrameThreadPriority::AboveNormal
    } else {
        FrameThreadPriority::Refused
    };
    match state {
        FrameThreadPriority::Refused => {
            tracing::warn!(target: "regia_platform", "{role} thread priority: the OS refused above normal");
        }
        FrameThreadPriority::AboveNormal | FrameThreadPriority::OptedOut => {
            tracing::info!(target: "regia_platform", "{role} thread priority: {}", state.name());
        }
        FrameThreadPriority::Normal => {}
    }
    state
}

/// What the last [`raise_frame_thread_priority`] did ([`FrameThreadPriority::Normal`] before it
/// ran).
#[must_use]
pub fn frame_thread_priority() -> FrameThreadPriority {
    FrameThreadPriority::from_code(FRAME_THREAD_PRIORITY.load(std::sync::atomic::Ordering::Relaxed))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    pub(super) fn raise() -> bool {
        false
    }

    pub(super) fn lower() -> bool {
        // SAFETY: `setpriority` takes plain integers and touches no memory of ours; `who = 0`
        // with `PRIO_PROCESS` names the calling thread on Linux.
        let cpu = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) == 0 };
        cpu | lower_io()
    }

    #[cfg(target_os = "linux")]
    fn lower_io() -> bool {
        // `ioprio_set(IOPRIO_WHO_PROCESS, 0 = this thread, IOPRIO_CLASS_IDLE << 13)`. Honoured by
        // the BFQ scheduler; a no-op (but harmless) under mq-deadline / none.
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE: libc::c_long = 3;
        const IOPRIO_CLASS_SHIFT: libc::c_long = 13;
        // SAFETY: a raw syscall with three integer arguments; it reads and writes no memory.
        unsafe {
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_long,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            ) == 0
        }
    }

    #[cfg(target_os = "android")]
    fn lower_io() -> bool {
        false
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_ABOVE_NORMAL,
    };

    pub(super) fn raise() -> bool {
        // SAFETY: `GetCurrentThread` returns a pseudo-handle for the calling thread (never
        // closed); one step above normal stays inside the process's priority class.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) != 0 }
    }

    pub(super) fn lower() -> bool {
        // SAFETY: `GetCurrentThread` returns a pseudo-handle for the calling thread (never
        // closed); background mode lowers this thread's CPU, IO and memory priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
mod imp {
    pub(super) fn raise() -> bool {
        false
    }

    pub(super) fn lower() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lowering_a_scratch_thread_does_not_fail() {
        let lowered = std::thread::spawn(super::lower_current_thread_priority)
            .join()
            .expect("thread");
        #[cfg(target_os = "linux")]
        assert!(lowered, "nice 19 is always allowed for an unprivileged thread");
        let _ = lowered;
    }

    #[test]
    fn only_windows_raises_the_frame_thread_and_the_variable_opts_out() {
        use super::frame_thread_boost_wanted as wanted;
        assert!(wanted("windows", None));
        assert!(wanted("windows", Some("above_normal")));
        assert!(wanted("windows", Some("")));
        assert!(!wanted("windows", Some("normal")));
        assert!(!wanted("windows", Some(" 0 ")));
        for os in ["linux", "android", "macos", "ios"] {
            assert!(!wanted(os, None), "{os}");
        }
    }

    #[test]
    fn the_names_are_the_reported_strings_and_round_trip() {
        use super::FrameThreadPriority as P;
        for (p, name) in [
            (P::Normal, "normal"),
            (P::AboveNormal, "above_normal"),
            (P::OptedOut, "opted_out"),
            (P::Refused, "refused"),
        ] {
            assert_eq!(p.name(), name);
            assert_eq!(P::from_code(p.code()), p);
        }
    }

    #[test]
    fn raising_a_scratch_thread_records_what_it_did() {
        // A scratch thread, so the test harness's own thread keeps its priority.
        let state = std::thread::spawn(super::raise_frame_thread_priority)
            .join()
            .expect("thread");
        assert_eq!(super::frame_thread_priority(), state);
        #[cfg(not(windows))]
        assert_eq!(state, super::FrameThreadPriority::Normal, "no boost off Windows");
        #[cfg(windows)]
        assert_ne!(
            state,
            super::FrameThreadPriority::Refused,
            "above normal is allowed unelevated"
        );
    }

    #[test]
    fn raising_a_render_thread_records_apart_from_the_frame_thread() {
        let state = std::thread::spawn(super::raise_render_thread_priority)
            .join()
            .expect("thread");
        assert_eq!(super::render_thread_priority(), state);
        #[cfg(not(windows))]
        assert_eq!(state, super::FrameThreadPriority::Normal, "no boost off Windows");
        #[cfg(windows)]
        assert_ne!(
            state,
            super::FrameThreadPriority::Refused,
            "above normal is allowed unelevated"
        );
    }

    /// ADR-10795 is one call in the winit runner. Removing it leaves every
    /// other test green, including the priority unit tests, because those
    /// call `raise_frame_thread_priority` themselves. This reads the runner
    /// source so a dropped call fails here, with no wall-clock budget.
    #[test]
    fn the_winit_runner_raises_the_frame_thread_before_it_builds_the_loop() {
        let src = include_str!("runner.rs");
        let at = src.find("pub(crate) fn run(").expect("runner::run missing");
        let body = &src[at..];
        let raise = body.find("raise_frame_thread_priority()").expect(
            "the winit runner must call raise_frame_thread_priority (ADR-10795); without it the Windows cap wait stays preemptable and no other test fails",
        );
        let built = body.find("build_event_loop").expect("event loop");
        assert!(raise < built, "raise before the event loop, on the loop's thread");
    }
}
