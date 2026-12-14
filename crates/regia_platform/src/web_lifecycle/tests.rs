// SPDX-License-Identifier: MPL-2.0
//! Browser lifecycle tests (spec 141 § 8, plan W06): fixed frame instants built by arithmetic
//! from one base instant, counters, no sleeps.

use std::time::Duration;

use regia_app::{FixedTime, RealTime, Time};
use regia_core::clock::Instant;

use super::*;
use crate::lifecycle::AppLifecycle;
use WebLifecycleCommand as C;
use WebPageEvent as E;

/// Suspend-time autosaves the `Lifecycle` schedule ran (the save plugin's hook point).
#[derive(Resource, Default)]
struct Checkpoints(u32);

fn checkpoint_on_suspend(lifecycle: Res<AppLifecycle>, mut checkpoints: ResMut<Checkpoints>) {
    if lifecycle.last_event == Some(LifecycleEvent::Suspended) {
        checkpoints.0 += 1;
    }
}

fn app() -> (App, LifecycleTracker) {
    let mut app = App::new();
    app.init_resource::<AppLifecycle>()
        .init_resource::<Checkpoints>()
        .init_resource::<WebLifecycleCoordinator>()
        .add_message::<LifecycleEvent>()
        .add_message::<WebLifecycleCommand>();
    // 50 Hz steps and 20 ms frames: each running frame banks exactly one step.
    app.insert_resource(FixedTime::default());
    app.world_mut().resource_mut::<FixedTime>().hz = 50.0;
    app.add_systems(Lifecycle, checkpoint_on_suspend);
    let mut tracker = LifecycleTracker::default();
    for transition in tracker.resumed() {
        apply_transition(&mut app, transition);
    }
    (app, tracker)
}

/// One runner frame at `now`: nothing runs unless the tracker is running (the browser runner's
/// rule); otherwise the real-time clock ticks and the fixed accumulator banks its delta.
fn frame(app: &mut App, tracker: &LifecycleTracker, now: Instant) -> Option<u32> {
    if tracker.state() != LifecycleState::Running {
        return None;
    }
    let world = app.world_mut();
    world.resource_mut::<RealTime>().tick(now);
    let delta = world.resource::<RealTime>().delta();
    Some(world.resource_mut::<FixedTime>().accumulate(delta))
}

fn count(commands: &[WebLifecycleCommand], which: WebLifecycleCommand) -> usize {
    commands.iter().filter(|c| **c == which).count()
}

#[test]
fn web_suspend_fifty_cycles() {
    let (mut app, mut tracker) = app();
    app.world_mut()
        .resource_mut::<WebLifecycleCoordinator>()
        .set_network_session(true);
    let frame_ms = Duration::from_millis(20);
    // Hidden spans stay under the real-time discontinuity gap, so only the coordinator's clock
    // reset (not the 30 s gap rule) keeps them out of the simulation.
    let hidden_for = Duration::from_secs(20);
    let base = Instant::now();
    let mut now = base;
    let mut steps = 0u32;
    for _ in 0..10 {
        steps += frame(&mut app, &tracker, now).expect("running");
        now += frame_ms;
    }
    assert_eq!(steps, 9, "the first frame has no delta");

    // Browsers order and repeat these differently; every order must suspend and resume once.
    let orders: [&[WebPageEvent]; 5] = [
        &[E::Hidden, E::Visible],
        &[E::Hidden, E::Freeze, E::Resume, E::Visible],
        &[
            E::Hidden,
            E::PageHide { persisted: true },
            E::PageShow {
                persisted: true,
                hidden: false,
            },
            E::Visible,
        ],
        &[
            E::PageHide { persisted: true },
            E::PageShow {
                persisted: true,
                hidden: false,
            },
        ],
        &[
            E::Blur,
            E::Hidden,
            E::Hidden,
            E::Freeze,
            E::Visible,
            E::Resume,
            E::Visible,
        ],
    ];
    for cycle in 0..50 {
        let events = orders[cycle % orders.len()];
        let mut commands = Vec::new();
        let mut resumed_at = None;
        for (i, event) in events.iter().enumerate() {
            let before = tracker.state();
            commands.extend(apply_web_page_event(&mut app, &mut tracker, *event));
            if before == LifecycleState::Running && tracker.state() == LifecycleState::Suspended {
                // Frames requested while hidden do not run, however long the page stays hidden.
                now += hidden_for;
                assert_eq!(
                    frame(&mut app, &tracker, now),
                    None,
                    "cycle {cycle}: frame while hidden"
                );
                assert!(app.world().resource::<Time>().is_suspended());
            }
            if before == LifecycleState::Suspended && tracker.state() == LifecycleState::Running {
                resumed_at = Some(i);
            }
        }
        assert!(resumed_at.is_some(), "cycle {cycle}: {events:?} never resumed");
        for once in [
            C::SuspendAudio,
            C::StopTicks,
            C::SaveCheckpoint,
            C::ParkNetwork,
            C::ResetClock,
            C::ResumeAudio,
            C::ResumeTicks,
            C::RequestSnapshot,
            C::RequestFrame,
        ] {
            assert_eq!(
                count(&commands, once),
                1,
                "cycle {cycle}: {once:?} in {commands:?}"
            );
        }
        assert!(
            count(&commands, C::ReleaseInput) >= 1,
            "cycle {cycle}: held input released"
        );
        assert_eq!(
            count(&commands, C::RecoverGpu),
            0,
            "visibility never destroys the device"
        );
        let pos = |c| commands.iter().position(|x| *x == c).expect("present");
        assert!(pos(C::ReleaseInput) < pos(C::StopTicks) && pos(C::StopTicks) < pos(C::SaveCheckpoint));
        assert!(
            pos(C::ResetClock) < pos(C::ResumeTicks),
            "clock origin resets before ticks resume"
        );

        // The first frame after the resume simulates nothing of the hidden time.
        assert_eq!(
            frame(&mut app, &tracker, now),
            Some(0),
            "cycle {cycle}: backlog simulated"
        );
        for _ in 0..3 {
            now += frame_ms;
            steps += frame(&mut app, &tracker, now).expect("running");
        }
    }
    // 9 steps before the cycles, 3 per cycle after each resume: none from 1000 s spent hidden.
    assert_eq!(steps, 9 + 50 * 3);
    let counters = app.world().resource::<WebLifecycleCoordinator>().counters();
    assert_eq!((counters.suspends, counters.resumes), (50, 50));
    assert_eq!(counters.device_reuses, 50);
    assert_eq!(
        counters.bfcache_restores, 20,
        "orders 3 and 4 restore from the back/forward cache"
    );
    let lifecycle = app.world().resource::<AppLifecycle>();
    assert_eq!(lifecycle.state, LifecycleState::Running);
    assert_eq!(lifecycle.resume_count, 51, "the first resume plus one per cycle");
    assert_eq!(
        app.world().resource::<Checkpoints>().0,
        50,
        "one suspend checkpoint per cycle"
    );
    assert!(!app.world().resource::<Time>().is_suspended());

    // The queued path the browser runner uses gives the same single transitions.
    app.world_mut().insert_resource(WebPageEventQueue(
        [
            E::Hidden,
            E::Hidden,
            E::PageHide { persisted: true },
            E::PageShow {
                persisted: true,
                hidden: false,
            },
            E::Visible,
        ]
        .into_iter()
        .collect(),
    ));
    assert_eq!(drain_web_page_events(&mut app, &mut tracker), 5);
    assert_eq!(drain_web_page_events(&mut app, &mut tracker), 0);
    assert_eq!(app.world().resource::<AppLifecycle>().resume_count, 52);
    assert_eq!(app.world().resource::<Checkpoints>().0, 51);
}

#[test]
fn web_bfcache_and_gpu_restore() {
    let mut c = WebLifecycleCoordinator::new(false);
    assert!(c.runnable());
    // First load: a non-persisted pageshow changes nothing.
    assert_eq!(
        c.handle(E::PageShow {
            persisted: false,
            hidden: false,
        }),
        []
    );

    // Repeated back/forward-cache trips with duplicated signals: one suspend and one resume
    // each, the retained device is reused, nothing is recovered.
    for trip in 0..20 {
        let mut commands = Vec::new();
        for event in [
            E::Hidden,
            E::PageHide { persisted: true },
            E::PageHide { persisted: true },
            E::Freeze,
            E::Resume,
            E::PageShow {
                persisted: true,
                hidden: false,
            },
            E::PageShow {
                persisted: true,
                hidden: false,
            },
            E::Visible,
        ] {
            commands.extend(c.handle(event));
        }
        assert_eq!(count(&commands, C::StopTicks), 1, "trip {trip}");
        assert_eq!(count(&commands, C::ResumeTicks), 1, "trip {trip}");
        assert_eq!(count(&commands, C::RequestFrame), 1, "trip {trip}");
        assert_eq!(
            count(&commands, C::RecoverGpu) + count(&commands, C::CancelGpuWork),
            0
        );
    }
    let n = c.counters();
    assert_eq!(
        (n.suspends, n.resumes, n.bfcache_restores, n.device_reuses),
        (20, 20, 20, 20)
    );
    assert_eq!(c.gpu(), WebGpuState::Ready);

    // Context lost while visible with a frame in flight: cancel, recover once (the duplicate
    // device/context report starts nothing), then redraw the lost frame.
    assert_eq!(
        c.handle(E::GpuLost { frame_pending: true }),
        [C::CancelGpuWork, C::RecoverGpu]
    );
    assert_eq!(c.handle(E::GpuLost { frame_pending: false }), []);
    assert_eq!(
        c.gpu(),
        WebGpuState::Recovering {
            attempts: 1,
            frame_pending: true
        }
    );
    assert_eq!(c.handle(E::GpuRecovered), [C::RequestFrame]);
    assert_eq!(
        c.handle(E::GpuRecovered),
        [],
        "a stray recovery report is ignored"
    );
    assert_eq!((c.counters().gpu_losses, c.counters().gpu_recoveries), (1, 1));

    // Lost while hidden: recovery waits for the resume, which recovers instead of reusing.
    c.handle(E::Hidden);
    assert_eq!(c.handle(E::GpuLost { frame_pending: true }), [C::CancelGpuWork]);
    let reuses = c.counters().device_reuses;
    let resume = c.handle(E::Visible);
    assert!(
        resume.contains(&C::RecoverGpu) && !resume.contains(&C::RequestFrame),
        "{resume:?}"
    );
    assert_eq!(c.counters().device_reuses, reuses);
    assert_eq!(c.handle(E::GpuRecovered), [C::RequestFrame]);

    // Recovered while hidden: the frame is requested by the resume, on the recovered device.
    c.handle(E::GpuLost { frame_pending: true });
    c.handle(E::Hidden);
    assert_eq!(c.handle(E::GpuRecovered), []);
    let resume = c.handle(E::PageShow {
        persisted: false,
        hidden: false,
    });
    assert_eq!(count(&resume, C::RequestFrame), 1, "{resume:?}");
    assert_eq!(c.gpu(), WebGpuState::Ready);

    // Failed recoveries retry up to the limit, then report the readable no-GPU state once.
    assert_eq!(
        c.handle(E::GpuLost { frame_pending: false }),
        [C::CancelGpuWork, C::RecoverGpu]
    );
    for attempt in 2..=MAX_GPU_RECOVERY_ATTEMPTS {
        assert_eq!(
            c.handle(E::GpuRecoveryFailed),
            [C::RecoverGpu],
            "attempt {attempt}"
        );
    }
    assert_eq!(c.handle(E::GpuRecoveryFailed), [C::GpuUnavailable]);
    assert_eq!(c.handle(E::GpuRecoveryFailed), []);
    assert_eq!(c.gpu(), WebGpuState::Unavailable);
    let resume_after = {
        c.handle(E::Hidden);
        c.handle(E::Visible)
    };
    assert!(!resume_after.contains(&C::RequestFrame) && !resume_after.contains(&C::RecoverGpu));

    // A GPU recovery failure while the page is hidden must preserve the attempt count across
    // hide/show cycles so MAX_GPU_RECOVERY_ATTEMPTS still ends in GpuUnavailable.
    let mut hide_retry = WebLifecycleCoordinator::new(false);
    assert_eq!(
        hide_retry.handle(E::GpuLost { frame_pending: true }),
        [C::CancelGpuWork, C::RecoverGpu]
    );
    for attempt in 1..MAX_GPU_RECOVERY_ATTEMPTS {
        let susp = hide_retry.handle(E::Hidden);
        assert!(susp.contains(&C::StopTicks), "attempt {attempt}: {susp:?}");
        assert_eq!(
            hide_retry.handle(E::GpuRecoveryFailed),
            [],
            "attempt {attempt}: failure while hidden waits for show"
        );
        let res = hide_retry.handle(E::Visible);
        assert!(
            res.contains(&C::RecoverGpu) && !res.contains(&C::RequestFrame),
            "attempt {attempt}: resume retries recovery: {res:?}"
        );
    }
    hide_retry.handle(E::Hidden);
    assert_eq!(
        hide_retry.handle(E::GpuRecoveryFailed),
        [C::GpuUnavailable],
        "attempt {MAX_GPU_RECOVERY_ATTEMPTS} failing while hidden must reach GpuUnavailable"
    );
    assert_eq!(hide_retry.gpu(), WebGpuState::Unavailable);
    let shown_unavailable = hide_retry.handle(E::Visible);
    assert!(
        !shown_unavailable.contains(&C::RecoverGpu) && !shown_unavailable.contains(&C::RequestFrame),
        "{shown_unavailable:?}"
    );

    // A page that starts hidden (prerendered) resumes once when shown.
    let mut hidden = WebLifecycleCoordinator::new(true);
    assert!(!hidden.runnable());
    assert_eq!(hidden.handle(E::Hidden), []);
    assert_eq!(count(&hidden.handle(E::Visible), C::ResumeTicks), 1);
    // Blur while running releases input only.
    assert_eq!(hidden.handle(E::Blur), [C::ReleaseInput]);
}

#[test]
fn web_initial_hidden_tab_stays_suspended_across_pageshow() {
    // A tab opened in the background starts hidden; `WinitRunner::resumed` calls
    // `sync_initial_web_lifecycle` so the tracker enters `Suspended` instead of running frames,
    // and the initial non-persisted `pageshow` (with `hidden: true`) keeps it suspended until
    // `Visible` arrives.
    let (mut app, mut tracker) = app();
    app.world_mut()
        .insert_resource(WebLifecycleCoordinator::new(true));
    assert_eq!(tracker.state(), LifecycleState::Running);

    let init = sync_initial_web_lifecycle(app.world_mut(), &mut tracker);
    assert_eq!(init.commands, [C::StopTicks]);
    assert_eq!(init.transitions, [LifecycleEvent::Suspended]);
    for transition in init.transitions {
        apply_transition(&mut app, transition);
    }
    assert_eq!(tracker.state(), LifecycleState::Suspended);
    assert!(app.world().resource::<Time>().is_suspended());
    let base = Instant::now();
    assert_eq!(
        frame(&mut app, &tracker, base),
        None,
        "frames must not run on an initially hidden tab"
    );

    // Initial non-persisted `pageshow` while the document is still hidden changes nothing.
    let commands = apply_web_page_event(
        &mut app,
        &mut tracker,
        E::PageShow {
            persisted: false,
            hidden: true,
        },
    );
    assert!(
        commands.is_empty(),
        "initial hidden pageshow must not resume: {commands:?}"
    );
    assert!(
        !app.world().resource::<WebLifecycleCoordinator>().runnable(),
        "coordinator must remain not runnable while document is hidden"
    );
    assert_eq!(tracker.state(), LifecycleState::Suspended);
    assert_eq!(frame(&mut app, &tracker, base + Duration::from_secs(10)), None);

    // Switching to the tab fires `Visible`, resuming the tracker and resetting the clock origin.
    let resume = apply_web_page_event(&mut app, &mut tracker, E::Visible);
    assert!(resume.contains(&C::ResetClock) && resume.contains(&C::ResumeTicks));
    assert!(app.world().resource::<WebLifecycleCoordinator>().runnable());
    assert_eq!(tracker.state(), LifecycleState::Running);
    assert!(!app.world().resource::<Time>().is_suspended());
    let now = base + Duration::from_secs(15);
    assert_eq!(frame(&mut app, &tracker, now), Some(0));
    assert_eq!(
        frame(&mut app, &tracker, now + Duration::from_millis(20)),
        Some(1)
    );
}
