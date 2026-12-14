// SPDX-License-Identifier: MPL-2.0
//! `web_game_ticks_and_tears_down` (spec 141 § 2.1, plan W01 core proof, ADR-11334), native half.
//!
//! The browser host instantiates the actual fixture game plugin, steps its ECS, fixed-step physics and
//! animation counters from host timestamps, matches a plain native `App` running the same plugin on the
//! same deltas, and after teardown refuses every frame callback and late completion. The browser half
//! (`tests/browser_web_game.rs`) runs the same checks on real animation frames in headless Chrome.
//! Fixed timestamps only: no clock reads, no sleeps.

use regia_web_game::fixture::{self, FixtureCounters, WebFixturePlugin};
use regia_web_game::host::{FrameOutcome, HostClock, HostConfig, HostState, Refusal, WebGameHost};
use regia_web_game::tasks::{CancelToken, LateCompletions, oneshot};

/// Host timestamps: `frames` callbacks 15.625 ms apart (exact in binary floating point), from 1000 ms.
fn timestamps(frames: usize) -> Vec<f64> {
    (0..frames).map(|i| 1000.0 + i as f64 * 15.625).collect()
}

fn counters(host: &WebGameHost) -> FixtureCounters {
    host.world()
        .and_then(|world| world.get_resource::<FixtureCounters>().copied())
        .unwrap_or_default()
}

#[test]
fn web_game_ticks_and_tears_down() {
    let config = HostConfig::default();
    let late = LateCompletions::new();
    let mut host = WebGameHost::new(config.clone(), WebFixturePlugin::default(), late.clone());
    assert_eq!(host.state(), HostState::Created);
    // Frames before start are refused: nothing ticks until the page starts the loop.
    let early = host.start();
    let mut native = fixture::native_app(WebFixturePlugin::default(), &config);
    let mut native_clock = HostClock::default();

    // A task whose value a browser callback delivers later.
    let (port, completion) = oneshot::<u64>(host.late_completions());
    let spawned = host.spawn_task(CancelToken::new(), completion, |world, value| {
        if let Some(mut counters) = world.get_resource_mut::<FixtureCounters>() {
            counters.installed_tasks += value;
        }
    });
    assert!(spawned.is_ok());

    let times = timestamps(120);
    for (index, &now) in times.iter().enumerate() {
        if index == 60 {
            assert_eq!(port.deliver(4), Ok(()));
        }
        let outcome = host.frame(early, now);
        assert!(
            matches!(outcome, FrameOutcome::Ticked { .. }),
            "frame {index}: {outcome:?}"
        );
        let (delta, _) = native_clock.delta(now, config.max_frame_gap);
        fixture::step_native(&mut native, delta);
    }
    let web = counters(&host);
    assert_eq!(web.startups, 1);
    assert_eq!(web.frames, 120);
    // 119 gaps of 15.625 ms at 60 Hz: 1.859375 s of simulation, 111 whole steps.
    assert_eq!(web.fixed_ticks, 111);
    assert_eq!(web.animation_samples, 119);
    assert_eq!(web.animation_loops, 3);
    assert!(web.bounces >= 1, "{web:?}");
    assert_eq!(web.installed_tasks, 4);
    assert_eq!(host.stats().frames, 120);
    assert_eq!(host.stats().fixed_steps, 111);

    // The shared native harness produced the same game state from the same deltas (task aside).
    let host_snapshot = host.world_mut().and_then(fixture::snapshot);
    let native_snapshot = fixture::snapshot(native.world_mut());
    let (Some(host_snapshot), Some(native_snapshot)) = (host_snapshot, native_snapshot) else {
        panic!("fixture snapshots missing");
    };
    let mut expected = native_snapshot;
    expected.counters.installed_tasks = 4;
    assert_eq!(host_snapshot, expected);

    // Teardown: pending tasks dropped, every later callback and completion refused.
    let (late_port, late_completion) = oneshot::<u64>(host.late_completions());
    assert!(
        host.spawn_task(CancelToken::new(), late_completion, |_, _: u64| {})
            .is_ok()
    );
    let teardown = host.destroy();
    assert!(teardown.tore_down);
    assert_eq!(teardown.dropped_tasks, 1);
    assert_eq!(host.state(), HostState::Destroyed);
    assert!(host.world().is_none());
    for now in [3000.0, 3016.0, 3032.0] {
        assert_eq!(host.frame(early, now), FrameOutcome::Refused(Refusal::TornDown));
    }
    assert_eq!(host.stats().frames, 120);
    assert_eq!(host.stats().refused_frames, 3);
    assert!(late_port.deliver(9).is_err());
    assert_eq!(late.count(), 1);
    assert!(
        host.spawn_task(CancelToken::new(), async { 1u64 }, |_, _| {})
            .is_err()
    );
    assert!(!host.destroy().tore_down, "destroy is idempotent");
    // A torn-down host stays down even when started again.
    let restarted = host.start();
    assert_eq!(
        host.frame(restarted, 4000.0),
        FrameOutcome::Refused(Refusal::TornDown)
    );
}

#[test]
fn callbacks_from_an_earlier_start_or_another_host_are_stale() {
    let late = LateCompletions::new();
    let mut first = WebGameHost::new(HostConfig::default(), WebFixturePlugin::default(), late.clone());
    let mut second = WebGameHost::new(HostConfig::default(), WebFixturePlugin::default(), late);
    assert_eq!(
        first.frame(second.start(), 0.0),
        FrameOutcome::Refused(Refusal::NotStarted)
    );
    let old = first.start();
    assert!(matches!(first.frame(old, 0.0), FrameOutcome::Ticked { .. }));
    let new = first.start();
    assert_eq!(first.frame(old, 16.0), FrameOutcome::Refused(Refusal::StaleToken));
    assert!(matches!(first.frame(new, 16.0), FrameOutcome::Ticked { .. }));
    let second_token = second.start();
    assert_eq!(
        first.frame(second_token, 32.0),
        FrameOutcome::Refused(Refusal::StaleToken)
    );
    assert_eq!(
        second.frame(new, 32.0),
        FrameOutcome::Refused(Refusal::StaleToken)
    );
    assert_eq!(first.stats().frames, 2);
    assert_eq!(first.stats().refused_frames, 3);
}

#[test]
fn a_long_hidden_gap_runs_no_tick_backlog() {
    let config = HostConfig::default();
    let mut host = WebGameHost::new(
        config.clone(),
        WebFixturePlugin::default(),
        LateCompletions::new(),
    );
    let token = host.start();
    assert!(matches!(host.frame(token, 0.0), FrameOutcome::Ticked { .. }));
    // Ten minutes later: the gap is clamped, so at most `max_substeps` fixed ticks run.
    let outcome = host.frame(token, 600_000.0);
    let FrameOutcome::Ticked { fixed_steps, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(fixed_steps <= config.max_substeps, "{fixed_steps}");
    assert_eq!(host.stats().clamped_gaps, 1);
    // After a reset (page visible again) the next frame feeds no gap at all.
    host.reset_clock();
    let outcome = host.frame(token, 1_200_000.0);
    assert!(
        matches!(outcome, FrameOutcome::Ticked { fixed_steps: 0, .. }),
        "{outcome:?}"
    );
    assert_eq!(host.stats().clamped_gaps, 1);
    assert!(counters(&host).fixed_ticks <= u64::from(config.max_substeps));
}

#[test]
fn the_games_exit_request_tears_the_host_down() {
    let mut host = WebGameHost::new(
        HostConfig::default(),
        WebFixturePlugin {
            exit_after_frames: Some(3),
        },
        LateCompletions::new(),
    );
    let token = host.start();
    let outcomes: Vec<FrameOutcome> = timestamps(5)
        .into_iter()
        .map(|now| host.frame(token, now))
        .collect();
    assert!(matches!(outcomes[0], FrameOutcome::Ticked { .. }));
    assert!(matches!(outcomes[1], FrameOutcome::Ticked { .. }));
    assert_eq!(outcomes[2], FrameOutcome::Exited);
    assert_eq!(outcomes[3], FrameOutcome::Refused(Refusal::TornDown));
    assert_eq!(outcomes[4], FrameOutcome::Refused(Refusal::TornDown));
    assert_eq!(host.state(), HostState::Exited);
    assert_eq!(host.stats().frames, 3);
    assert!(host.world().is_none());
}
