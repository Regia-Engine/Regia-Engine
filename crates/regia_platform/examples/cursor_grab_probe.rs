// SPDX-License-Identifier: MPL-2.0
//! Live desktop cursor-grab probe (FI-23, ADR-11565).
//!
//! Opens a real OS window through [`regia_platform::PlatformPlugin`], steps through `Locked`,
//! `Confined`, `CursorRelease(true)`, `CursorRelease(false)` and `None`, and prints the effective
//! mode, backend, fallback code and any typed error recorded in [`regia_platform::CursorGrabState`].
//!
//! Run on any desktop display (for example `xvfb-run -a cargo run -p regia_platform --example cursor_grab_probe`).
//! Pass `--require-working` to fail with a non-zero exit code if `Locked` or `Confined` does not
//! settle into a working OS grab mode.

#[cfg(not(feature = "window"))]
fn main() {
    eprintln!("cursor_grab_probe requires the `window` feature");
}

#[cfg(feature = "window")]
fn main() -> std::process::ExitCode {
    desktop::run()
}

#[cfg(feature = "window")]
mod desktop {
    use std::num::NonZeroU8;
    use std::process::ExitCode;

    use regia_app::prelude::*;
    use regia_platform::{
        CursorGrab, CursorGrabState, CursorRelease, PlatformPlugin, PrimaryWindow, Window, WindowSettings,
    };

    const WARMUP_FRAMES: u32 = 4;
    const STEP_MAX_FRAMES: u32 = 20;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Warmup,
        RequestLocked,
        WaitLocked,
        RequestConfined,
        WaitConfined,
        HoldOn,
        WaitHoldOn,
        HoldOff,
        WaitHoldOff,
        RequestNone,
        WaitNone,
        Done,
    }

    #[derive(Resource)]
    struct Probe {
        phase: Phase,
        frames_in_phase: u32,
        start_transitions: u64,
        require_working: bool,
        failed: bool,
    }

    fn report(step: &str, requested: CursorGrab, state: &CursorGrabState) {
        let fallback = state.fallback.unwrap_or("none");
        let err = match &state.error {
            Some(e) => format!("{} ({})", e.code(), e.message),
            None => "none".to_owned(),
        };
        println!(
            "cursor_grab_probe step={step} backend={} requested={} effective={} fallback={fallback} held={} transitions={} error={err}",
            state.backend.name(),
            requested.name(),
            state.effective.name(),
            state.held_by_release,
            state.transitions,
        );
    }

    fn check_non_none_outcome(
        step: &str,
        requested: CursorGrab,
        state: &CursorGrabState,
        require_working: bool,
    ) -> bool {
        report(step, requested, state);
        // Never a silent no-op: either an active non-None effective mode or a typed error.
        if state.effective == CursorGrab::None && state.error.is_none() {
            eprintln!("FAIL {step}: silent no-op (effective=none and error=none)");
            return false;
        }
        if require_working && (state.effective == CursorGrab::None || state.error.is_some()) {
            eprintln!(
                "FAIL {step}: --require-working set, expected working mode, got effective={} error={:?}",
                state.effective.name(),
                state.error
            );
            return false;
        }
        true
    }

    fn drive_probe(
        mut probe: ResMut<Probe>,
        mut windows: Query<(&mut Window, &CursorGrabState), With<PrimaryWindow>>,
        mut release: ResMut<CursorRelease>,
        mut exit: MessageWriter<AppExit>,
    ) {
        let Some((mut window, state)) = windows.iter_mut().next() else {
            return;
        };
        probe.frames_in_phase += 1;
        match probe.phase {
            Phase::Warmup => {
                if probe.frames_in_phase >= WARMUP_FRAMES {
                    report("initial", CursorGrab::None, state);
                    probe.phase = Phase::RequestLocked;
                    probe.frames_in_phase = 0;
                }
            }
            Phase::RequestLocked => {
                probe.start_transitions = state.transitions;
                window.cursor_grab = CursorGrab::Locked;
                probe.phase = Phase::WaitLocked;
                probe.frames_in_phase = 0;
            }
            Phase::WaitLocked => {
                let settled = state.transitions > probe.start_transitions
                    && (state.error.is_none() || state.error.as_ref().is_some_and(|e| e.is_final()));
                if settled || probe.frames_in_phase >= STEP_MAX_FRAMES {
                    if !check_non_none_outcome("locked", CursorGrab::Locked, state, probe.require_working) {
                        probe.failed = true;
                    }
                    probe.phase = Phase::RequestConfined;
                    probe.frames_in_phase = 0;
                }
            }
            Phase::RequestConfined => {
                probe.start_transitions = state.transitions;
                window.cursor_grab = CursorGrab::Confined;
                probe.phase = Phase::WaitConfined;
                probe.frames_in_phase = 0;
            }
            Phase::WaitConfined => {
                let settled = state.transitions > probe.start_transitions
                    && (state.error.is_none() || state.error.as_ref().is_some_and(|e| e.is_final()));
                if settled || probe.frames_in_phase >= STEP_MAX_FRAMES {
                    if !check_non_none_outcome("confined", CursorGrab::Confined, state, probe.require_working)
                    {
                        probe.failed = true;
                    }
                    probe.phase = Phase::HoldOn;
                    probe.frames_in_phase = 0;
                }
            }
            Phase::HoldOn => {
                probe.start_transitions = state.transitions;
                release.0 = true;
                probe.phase = Phase::WaitHoldOn;
                probe.frames_in_phase = 0;
            }
            Phase::WaitHoldOn => {
                if probe.frames_in_phase >= 2 {
                    report("hold_on", CursorGrab::None, state);
                    if state.effective != CursorGrab::None || !state.held_by_release {
                        eprintln!("FAIL hold_on: expected effective=none and held=true");
                        probe.failed = true;
                    }
                    probe.phase = Phase::HoldOff;
                    probe.frames_in_phase = 0;
                }
            }
            Phase::HoldOff => {
                probe.start_transitions = state.transitions;
                release.0 = false;
                probe.phase = Phase::WaitHoldOff;
                probe.frames_in_phase = 0;
            }
            Phase::WaitHoldOff => {
                let settled = state.transitions > probe.start_transitions
                    && (state.error.is_none() || state.error.as_ref().is_some_and(|e| e.is_final()));
                if settled || probe.frames_in_phase >= STEP_MAX_FRAMES {
                    if !check_non_none_outcome("hold_off", CursorGrab::Confined, state, probe.require_working)
                    {
                        probe.failed = true;
                    }
                    probe.phase = Phase::RequestNone;
                    probe.frames_in_phase = 0;
                }
            }
            Phase::RequestNone => {
                probe.start_transitions = state.transitions;
                window.cursor_grab = CursorGrab::None;
                probe.phase = Phase::WaitNone;
                probe.frames_in_phase = 0;
            }
            Phase::WaitNone => {
                if probe.frames_in_phase >= 2 {
                    report("none", CursorGrab::None, state);
                    if state.effective != CursorGrab::None || state.error.is_some() {
                        eprintln!("FAIL none: expected effective=none and error=none");
                        probe.failed = true;
                    }
                    probe.phase = Phase::Done;
                    let outcome = if probe.failed {
                        AppExit::Error(NonZeroU8::MIN)
                    } else {
                        AppExit::Success
                    };
                    exit.write(outcome);
                }
            }
            Phase::Done => {}
        }
    }

    pub(super) fn run() -> ExitCode {
        let require_working = std::env::args().any(|arg| arg == "--require-working");
        let mut app = App::new();
        app.insert_resource(WindowSettings {
            window: Window {
                title: "Regia Engine - cursor_grab_probe".into(),
                logical_size: (320.0, 200.0),
                ..Default::default()
            },
        })
        .insert_resource(Probe {
            phase: Phase::Warmup,
            frames_in_phase: 0,
            start_transitions: 0,
            require_working,
            failed: false,
        })
        .add_plugins(PlatformPlugin)
        .add_systems(Update, drive_probe);

        match app.run() {
            AppExit::Success => ExitCode::SUCCESS,
            AppExit::Error(code) => ExitCode::from(code.get()),
        }
    }
}
