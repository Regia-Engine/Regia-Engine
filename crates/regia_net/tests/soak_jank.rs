// SPDX-License-Identifier: MPL-2.0
//! Sustained motion through the client and server schedules (ADR-17233).
//! The default row is short. Run the ignored matrix with --ignored --nocapture.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use glam::Vec3;
use regia_app::{App, FixedTime, FixedUpdate, TimeUpdateStrategy};
use regia_ecs::prelude::*;
use regia_net::conditioner::ConditionerConfig;
use regia_net::interp::{InterpClock, NetInterpolation, install_interpolation};
use regia_net::link::{LinkClock, LinkEvent, LinkInterpolationPlugin, LinkOptions, NetLink, NetLinkPlugin};
use regia_net::play_feel::{PLAY_FEEL_SNAP_THRESHOLD_M, SoakReport};
use regia_net::predict::{ClientPrediction, NetVisualOffset};
use regia_net::prelude::*;
use regia_net::replication::{NetPredicted, NetVelocity, TransformReplication};
use regia_net::runtime::NetNode;
use regia_net::settings::InterpolationSettings;
use regia_net::{
    InputCommand, NetId, NetInput, NetMode, NetOwner, NetPlayer, NetPlugin, NetRole, NetSet, NetSettings,
    PredictionCx, Replicate, Replicated, Tolerance, add_net_input, add_predicted_systems, predict,
};
use regia_scene::transform::Transform;
use tracing::Subscriber;
use tracing::span::Id;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

const HZ: u32 = 60;
const CLIENTS: usize = 4;
const WARMUP: u32 = 5 * HZ;
const FRAME_NS: u64 = 16_666_667;
const HITCH_NS: u64 = 120_000_000;

// Delay three batches ten seconds apart. Either the server catches up in tick order,
// or the next state overtakes the batch and the older packets fill every hole.
fn delayed_batches(overtaken: bool, fixed: bool) -> [u32; 3] {
    let mut clock = InterpClock::new(InterpolationSettings::default(), 60.0, 2.0);
    let base = clock.target_delay_ms();
    if fixed {
        clock.set_delay_override(Some(base));
    }
    let mut empty = [0; 3];
    let mut previous = f64::NEG_INFINITY;
    let width = if overtaken { 4 } else { 8 };
    for tick in 0..=2400_u64 {
        let now = tick as f64 * clock.ms_per_tick();
        let phase = tick % 600;
        let batch = tick / 600;
        if tick.is_multiple_of(2) {
            if phase == 300 + width && batch < 3 {
                if overtaken {
                    clock.on_state(tick, now);
                    for late in (tick - width..tick).step_by(2) {
                        clock.on_late_state(late);
                    }
                } else {
                    for delayed in (tick - width..=tick).step_by(2) {
                        clock.on_state(delayed, now);
                    }
                }
            } else if batch >= 3 || !(300..300 + width).contains(&phase) {
                clock.on_state(tick, now);
            }
        }
        let shown = clock.advance(now).expect("first state was delivered");
        assert!(shown >= previous);
        previous = shown;
        if batch < 3 && shown > clock.newest_tick().expect("state") as f64 + 0.0001 {
            empty[batch as usize] += 1;
        }
        assert_eq!(clock.loss_gap_ms(), 0.0);
        assert!(clock.target_delay_ms() <= base + regia_net::lagcomp::VIEW_SLACK_MS + 0.001);
        if tick == 800 || tick == 2400 || fixed {
            assert!((clock.target_delay_ms() - base).abs() < 0.001);
        }
    }
    assert_eq!(clock.resyncs(), 0);
    empty
}

#[test]
fn starvation_from_batched_catch_up_shrinks_without_counting_loss() {
    let control = delayed_batches(false, true);
    let adaptive = delayed_batches(false, false);
    assert_eq!(control, [5, 5, 5]);
    assert_eq!(adaptive[..2], control[..2]);
    assert_eq!(adaptive[2], 0, "underrun frames per stall: {adaptive:?}");
}

#[test]
fn starvation_from_reordering_is_remembered_after_the_holes_fill() {
    assert_eq!(delayed_batches(true, true), [1, 1, 1]);
    assert_eq!(delayed_batches(true, false), [1, 1, 0]);
}

/// Twelve recurring 120 ms catch-up hitches ten seconds apart clear underruns after
/// arming while keeping mean proxy delay growth within 15 ms of the base target (ADR-17300).
#[test]
fn catch_up_hitches_keep_mean_delay_bounded_and_clear_recurring_stalls() {
    let mut clock = InterpClock::new(InterpolationSettings::default(), 60.0, 2.0);
    let base = clock.target_delay_ms();
    let mut empty = [0u32; 12];
    let mut delay_sum = 0.0f64;
    let mut frames = 0u64;
    let mut prev1: Option<f64> = None;
    let mut prev2: Option<f64> = None;
    let mut max_d2_m = 0.0f64;
    for tick in 0..=12 * 600_u64 {
        let now = tick as f64 * clock.ms_per_tick();
        let phase = tick % 600;
        let batch = (tick / 600) as usize;
        if tick.is_multiple_of(2) {
            if phase == 308 && batch < empty.len() {
                for delayed in (tick - 8..=tick).step_by(2) {
                    clock.on_state(delayed, now);
                }
            } else if batch >= empty.len() || !(300..308).contains(&phase) {
                clock.on_state(tick, now);
            }
        }
        let shown = clock.advance(now).expect("first state delivered");
        if let Some(p1) = prev1 {
            assert!(shown >= p1, "monotonic playback across catch-up hitches");
            if let Some(p2) = prev2 {
                // At 9 m/s, one 60 Hz tick corresponds to 0.15 m of linear travel.
                let d2 = ((shown - p1) - (p1 - p2)).abs() * 0.15;
                max_d2_m = max_d2_m.max(d2);
            }
        }
        prev2 = prev1;
        prev1 = Some(shown);
        if batch < empty.len() && shown > clock.newest_tick().expect("state") as f64 + 0.0001 {
            empty[batch] += 1;
        }
        if tick > 0 {
            delay_sum += clock.delay_ms(now).expect("delay");
            frames += 1;
        }
        assert_eq!(clock.loss_gap_ms(), 0.0);
        if phase == 590 {
            assert!(
                (clock.target_delay_ms() - base).abs() < 0.001,
                "no standing target-delay floor between hitches: {}",
                clock.target_delay_ms()
            );
        }
    }
    let mean_delay = delay_sum / frames as f64;
    assert_eq!(clock.resyncs(), 0);
    assert_eq!(
        clock.hitches_detected(),
        12,
        "all twelve catch-up hitches detected"
    );
    assert!(
        clock.dilated_frames() > 0,
        "elastic dilation must activate during recurring hitches"
    );
    assert_eq!(&empty[..2], &[5, 5], "initial hitches before arming: {empty:?}");
    assert!(
        empty[2..].iter().all(|&n| n == 0),
        "recurring catch-up hitches must clear underruns after arming: {empty:?}"
    );
    assert!(
        mean_delay <= base + 15.0,
        "mean proxy delay {mean_delay:.2} ms exceeded base {base:.2} + 15 ms"
    );
    assert!(
        max_d2_m <= 0.08,
        "remote second-difference step {max_d2_m:.4} m during hitch dilation recovery exceeded 0.08 m"
    );
}

/// Recurring overtaken reorder gaps clear underruns after arming without holding a
/// standing target-delay floor or growing mean delay past 5 ms above base (ADR-17300).
#[test]
fn reordered_gaps_avoid_underruns_without_standing_delay_floor() {
    let mut clock = InterpClock::new(InterpolationSettings::default(), 60.0, 2.0);
    let base = clock.target_delay_ms();
    let mut empty = [0u32; 12];
    let mut delay_sum = 0.0f64;
    let mut frames = 0u64;
    let mut prev = f64::NEG_INFINITY;
    for tick in 0..=12 * 600_u64 {
        let now = tick as f64 * clock.ms_per_tick();
        let phase = tick % 600;
        let batch = (tick / 600) as usize;
        if tick.is_multiple_of(2) {
            if phase == 304 && batch < empty.len() {
                clock.on_state(tick, now);
                for late in (tick - 4..tick).step_by(2) {
                    clock.on_late_state(late);
                }
            } else if batch >= empty.len() || !(300..304).contains(&phase) {
                clock.on_state(tick, now);
            }
        }
        let shown = clock.advance(now).expect("first state delivered");
        assert!(shown >= prev);
        prev = shown;
        if batch < empty.len() && shown > clock.newest_tick().expect("state") as f64 + 0.0001 {
            empty[batch] += 1;
        }
        if tick > 0 {
            delay_sum += clock.delay_ms(now).expect("delay");
            frames += 1;
        }
        assert_eq!(clock.loss_gap_ms(), 0.0);
        if phase == 590 {
            assert!(
                (clock.target_delay_ms() - base).abs() < 0.001,
                "target delay must not hold a standing floor after reorder gaps: {}",
                clock.target_delay_ms()
            );
        }
    }
    let mean_delay = delay_sum / frames as f64;
    assert_eq!(clock.resyncs(), 0);
    assert_eq!(
        &empty[..2],
        &[1, 1],
        "initial reorder gaps before arming: {empty:?}"
    );
    assert!(
        empty[2..].iter().all(|&n| n == 0),
        "recurring reorder gaps must clear underruns after arming: {empty:?}"
    );
    assert!(
        mean_delay <= base + 5.0,
        "mean proxy delay {mean_delay:.2} ms exceeded base {base:.2} + 5 ms"
    );
}

/// Armed elastic dilation bounds its per-silence stretch so genuine stream cuts still cross
/// the newest state into extrapolation and starvation, and resets cleanly on override or restart
/// (ADR-17300).
#[test]
fn armed_elastic_dilation_still_starves_on_stream_cut_and_resets_cleanly() {
    let mut clock = InterpClock::new(InterpolationSettings::default(), 60.0, 2.0);
    let mspt = clock.ms_per_tick();
    // Arm elastic dilation with two 120 ms catch-up hitches.
    for tick in 0..=1000_u64 {
        let now = tick as f64 * mspt;
        let phase = tick % 600;
        if tick.is_multiple_of(2) {
            if phase == 308 && tick < 1000 {
                for delayed in (tick - 8..=tick).step_by(2) {
                    clock.on_state(delayed, now);
                }
            } else if !(300..308).contains(&phase) {
                clock.on_state(tick, now);
            }
        }
        let _ = clock.advance(now);
    }
    // Cut the stream completely at tick 1000: playback must still advance more than 100 ms
    // past tick 1000 within 1 s so proxies reach NetStarved rather than freezing forever.
    let newest = clock.newest_tick().expect("newest") as f64;
    let mut reached_starvation = false;
    for step in 1..=60_u64 {
        let now = (1000 + step) as f64 * mspt;
        let shown = clock.advance(now).expect("running");
        if (shown - newest) * mspt > 100.0 {
            reached_starvation = true;
            break;
        }
    }
    assert!(
        reached_starvation,
        "a genuine stream cut must still cross newest_tick + 100 ms when elastic dilation is armed"
    );

    // Fixed delay override and restart must clear adaptive dilation state cleanly.
    let base = clock.target_delay_ms();
    clock.set_delay_override(Some(base));
    clock.set_delay_override(None);
    clock.restart();
    assert_eq!(clock.newest_tick(), None);
}

#[test]
fn clean_and_lossy_motion() {
    for profile in [Profile::Clean, Profile::Reorder] {
        let row = measure(profile, 6);
        assert_eq!(row.visible_snaps, 0, "{row:?}");
        assert_eq!(row.latency_samples, 6 * CLIENTS as u64, "{row:?}");
        assert!(row.latency_max_ms <= 50.0, "{row:?}");
        assert!(row.corrections_per_s <= 1.0, "{row:?}");
        assert!(row.resim_ticks > 0 && row.resim_depth_max <= 32, "{row:?}");
        assert_eq!(row.resets, 0, "{row:?}");
        assert!(row.down_kbps.iter().all(|v| (1.0..200.0).contains(v)), "{row:?}");
        assert!(row.up_kbps.iter().all(|v| (1.0..200.0).contains(v)), "{row:?}");
        if profile == Profile::Clean {
            assert_eq!(row.underruns, 0, "{row:?}");
        } else {
            assert!(row.extrapolation_ms_per_client <= 60.0, "{row:?}");
        }
    }
}

#[test]
fn clean_and_lossy_motion_with_tiered_enabled_matches_baseline() {
    for profile in [Profile::Clean, Profile::Reorder] {
        let off = measure_with(profile, 6, false);
        let on = measure_with(profile, 6, true);
        assert_eq!(on.visible_snaps, 0, "{on:?}");
        assert_eq!(on.own_snaps, 0, "{on:?}");
        assert_eq!(on.resets, 0, "{on:?}");
        assert_eq!(on.underruns, off.underruns, "off={off:?} on={on:?}");
        assert_eq!(on.dilated_frames, off.dilated_frames, "off={off:?} on={on:?}");
        assert_eq!(on.hitches_detected, off.hitches_detected, "off={off:?} on={on:?}");
        assert_eq!(on.resim_ticks, off.resim_ticks, "off={off:?} on={on:?}");
        assert_eq!(on.resim_depth_max, off.resim_depth_max, "off={off:?} on={on:?}");
        assert!((on.delay_ms - off.delay_ms).abs() < 1e-9, "off={off:?} on={on:?}");
        assert!(
            (on.corrections_per_s - off.corrections_per_s).abs() < 1e-9,
            "off={off:?} on={on:?}"
        );
    }
}

#[test]
fn visible_steps_exclude_placement_and_smoothed_corrections() {
    let mut world = World::new();
    let local = world
        .spawn((
            NetId(1),
            NetRole::Predicted,
            Transform::from_translation(Vec3::X * 32.0),
        ))
        .id();
    for i in 2..=CLIENTS {
        world.spawn((NetId(i as u32), NetRole::Proxy, Transform::default()));
    }
    let mut seat = Seat::default();
    let mut samples = Samples::default();
    seat.positions(&mut world, &mut samples, 0);
    seat.probe = Some((1, 1));
    world.entity_mut(local).insert((
        Transform::from_translation(Vec3::X * 33.0),
        NetVisualOffset {
            translation: -Vec3::X,
            ..Default::default()
        },
    ));
    seat.positions(&mut world, &mut samples, 1);
    assert!(samples.latency.is_empty());
    world
        .get_mut::<NetVisualOffset>(local)
        .expect("offset")
        .translation
        .x = -0.75;
    seat.positions(&mut world, &mut samples, 2);
    assert_eq!(samples.latency, [1000.0 / f64::from(HZ)]);
    assert_eq!(samples.jumps, 0, "exact threshold");
    world.entity_mut(local).remove::<NetVisualOffset>();
    seat.positions(&mut world, &mut samples, 3);
    assert_eq!((samples.jumps, samples.own_jumps), (1, 1));
    assert_eq!(samples.step_max, 0.75);
}

#[test]
fn tail_statistics_use_nearest_rank_and_keep_the_worst_tick() {
    let mut costs = vec![1.0; 95];
    costs.extend([2.0, 3.0, 4.0, 5.0, 42.0]);
    assert_eq!(percentile(&costs, 95), 1.0);
    assert_eq!(percentile(&costs, 99), 5.0);
    assert_eq!(percentile(&costs, 100), 42.0);
    assert_eq!(percentile(&costs[..97], 99), 3.0);
    assert_eq!(percentile(&[], 95), 0.0);
}

#[test]
#[ignore = "five 120-second virtual sessions"]
fn full_motion_matrix() {
    for profile in [
        Profile::Clean,
        Profile::Jitter,
        Profile::Loss,
        Profile::Reorder,
        Profile::Hitches,
    ] {
        let row = measure(profile, 120);
        assert_eq!(row.visible_snaps, 0, "{row:?}");
        assert_eq!(row.resets, 0, "{row:?}");
        match profile {
            Profile::Clean => {
                assert_eq!(row.underruns, 0, "{row:?}");
                assert!(row.delay_ms <= 67.0, "{row:?}");
            }
            Profile::Jitter => {
                assert_eq!(row.underruns, 0, "{row:?}");
                assert!(row.delay_ms <= 85.0, "{row:?}");
            }
            Profile::Loss => {
                assert!(row.underruns <= 5, "{row:?}");
                assert!(row.delay_ms <= 71.0, "{row:?}");
            }
            Profile::Reorder => {
                assert!(row.underruns <= 12, "{row:?}");
                assert!(row.delay_ms <= 103.0, "{row:?}");
            }
            Profile::Hitches => {
                assert!(row.underruns <= 34, "{row:?}");
                assert!(row.delay_ms <= 82.0, "{row:?}");
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Profile {
    Clean,
    Jitter,
    Loss,
    Reorder,
    Hitches,
}

impl Profile {
    fn name(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Jitter => "80ms-jitter20",
            Self::Loss => "150ms-loss2",
            Self::Reorder => "250ms-loss5-reorder",
            Self::Hitches => "host-hitches",
        }
    }

    fn options(self, index: usize) -> LinkOptions {
        let (delay_ms, jitter_ms, loss, reorder) = match self {
            Self::Clean | Self::Hitches => (0, 0, 0.0, 0.0),
            Self::Jitter => (40, 20, 0.0, 0.0),
            Self::Loss => (75, 0, 0.02, 0.0),
            Self::Reorder => (125, 0, 0.05, 0.1),
        };
        LinkOptions {
            clock: LinkClock::Manual {
                start_ms: 0,
                step_us: 0,
            },
            conditioner: ConditionerConfig {
                enabled: delay_ms > 0,
                seed: 0x5eed + 97 * index as u64,
                delay_ms,
                jitter_ms,
                loss,
                reorder,
                reorder_max_ms: 75,
                ..ConditionerConfig::default()
            },
            tick_rate_hz: HZ,
            name: format!("driver-{index}"),
            ..LinkOptions::default()
        }
    }
}

struct Game;

impl NetGame for Game {
    type Message = regia_net::bridge::NetFrame;
    type Input = u8;
    type JoinData = ();
    const GAME_ID: &'static str = "regia.test.soak_jank";
    const PROTOCOL_VERSION: u32 = 1;
}

#[derive(Clone, Debug, Default, PartialEq, Replicate)]
struct Drive {
    steer: i8,
}

impl NetInput for Drive {}

#[derive(Resource)]
struct Script {
    frame: u32,
    phase: u32,
    steer: i8,
}

// A schedule invocation counter independent of the timing subscriber. A lost
// trace span must never make a rollback look cheaper.
#[derive(Default, Resource)]
struct ReplayCount(u64);

fn input(mut script: ResMut<Script>, mut commands: Query<&mut InputCommand<Drive>>) {
    script.frame += 1;
    // Steer from rest on the lateral axis once a second. Only the displayed X step
    // in the commanded direction can satisfy this latency probe.
    let t = script.frame + script.phase;
    script.steer = if t % HZ < 15 {
        0
    } else if (t / HZ).is_multiple_of(2) {
        1
    } else {
        -1
    };
    for mut command in &mut commands {
        command.value.steer = script.steer;
    }
}

type Cars<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut Transform,
        Option<&'static NetOwner>,
        Option<&'static NetRole>,
        Option<&'static mut NetVelocity>,
    ),
>;

fn drive(
    cx: PredictionCx,
    inputs: Query<(&NetPlayer, &InputCommand<Drive>)>,
    mut cars: Cars,
    mut replays: ResMut<ReplayCount>,
) {
    if cx.is_resimulating() {
        replays.0 += 1;
    }
    for (mut pose, owner, role, velocity) in &mut cars {
        if !cx.simulates(role) {
            continue;
        }
        let steer = cx
            .owner_player(owner)
            .and_then(|id| inputs.iter().find(|(player, _)| player.id == id))
            .map_or(0, |(_, cmd)| cmd.value.steer);
        let v = Vec3::new(f32::from(steer) * 4.5, 0.0, 9.0);
        pose.translation += v / HZ as f32;
        // A server-only contact every three seconds exercises replay on clean links
        // as well. Its longitudinal displacement cannot trigger a steering probe.
        if cx.is_server() && cx.tick().0.is_multiple_of(HZ * 3) {
            pose.translation.z -= 0.125;
        }
        if let Some(mut vel) = velocity {
            vel.0 = v;
        }
    }
}

fn tiered_from_env() -> bool {
    std::env::var("REGIA_SOAK_TIERED")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn app(mode: NetMode, phase: u32, tiered: bool) -> App {
    let mut app = App::new();
    app.init_resource::<ReplayCount>();
    regia_app::enable_fixed_step(&mut app, f64::from(HZ));
    app.world_mut().resource_mut::<FixedTime>().max_substeps = 8;
    let mut settings = NetSettings::default();
    settings.replication.send_every_ticks = 2;
    settings.prediction.tiered.enabled = tiered;
    app.insert_resource(settings);
    app.add_plugins((NetPlugin { mode }, NetLinkPlugin));
    if mode == NetMode::Client {
        install_interpolation(app.world_mut(), f64::from(HZ), 2.0);
        app.add_plugins(LinkInterpolationPlugin);
        app.insert_resource(Script {
            frame: 0,
            phase,
            steer: 0,
        });
        app.add_systems(FixedUpdate, input.in_set(NetSet::Gameplay));
    }
    let world = app.world_mut();
    add_net_input::<Drive>(world).expect("register drive input");
    predict::<Transform>(world, Tolerance::pose(0.01, 0.02)).expect("predict car");
    regia_net::predict::predict_local_writes::<NetVelocity>(world);
    add_predicted_systems(world, drive);
    app
}

fn update(app: &mut App, now_ns: u64, elapsed_ns: u64) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_nanos(
        elapsed_ns,
    )));
    app.world_mut()
        .resource_mut::<NetLink>()
        .set_manual_time_us(now_ns / 1000);
    app.update();
}

fn host_frame(host: &mut App, now: u64, elapsed: u64) {
    update(host, now, elapsed);
    let world = host.world_mut();
    for event in world.resource_mut::<NetLink>().take_events() {
        if let LinkEvent::Joined { peer, .. } = event {
            world.spawn((
                Replicated {
                    transform: TransformReplication::Movement,
                    ..Replicated::default()
                },
                Transform::from_translation(Vec3::X * (peer.0 as f32 * 8.0)),
                NetVelocity(Vec3::ZERO),
                NetPredicted,
                NetOwner(peer),
            ));
        }
    }
}

// Time the complete re-run, including history capture, outside deterministic simulation.
#[derive(Default)]
struct Timings {
    ticks: Vec<f64>,
    rollback_ms_max: f64,
}

#[derive(Default, Clone)]
struct Timer(Arc<Mutex<Timings>>);

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Timer {
    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(Instant::now());
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        if let Some(start) = span.extensions_mut().remove::<Instant>() {
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let mut timings = self.0.lock().expect("timing");
            if span.name() == "net_resim_tick" {
                timings.ticks.push(ms);
            } else {
                timings.rollback_ms_max = timings.rollback_ms_max.max(ms);
            }
        }
    }
}

#[derive(Default)]
struct Seat {
    poses: BTreeMap<u32, Vec3>,
    probe: Option<(u32, i8)>,
    corrections: u64,
    resets: u64,
    underruns: u64,
    extrapolated_ms: f64,
    dilated_frames: u64,
    hitches_detected: u64,
    sent: u64,
    received: u64,
    replays: u64,
}

#[derive(Default)]
struct Samples {
    jumps: u64,
    own_jumps: u64,
    step_max: f32,
    latency: Vec<f64>,
    errors: Vec<f64>,
    max_depth: u32,
    delay_sum: f64,
    underrun_frames: u64,
    trace_events: bool,
}

fn bytes(world: &World) -> (u64, u64) {
    let link = world
        .resource::<NetLink>()
        .status()
        .and_then(|s| s.link)
        .expect("connected");
    (link.bytes_sent, link.bytes_received)
}

fn underruns(ni: &NetInterpolation) -> u64 {
    ni.counters.frames_extrapolated + ni.counters.frames_starved
}

impl Seat {
    fn start(world: &mut World) -> Self {
        let (sent, received) = bytes(world);
        let prediction = &world.resource::<ClientPrediction>().stats;
        let ni = world.resource::<NetInterpolation>();
        let mut this = Self {
            corrections: prediction.corrections,
            resets: prediction.resets,
            underruns: underruns(ni),
            extrapolated_ms: ni.counters.extrapolation_ms,
            dilated_frames: ni.clock.dilated_frames(),
            hitches_detected: ni.clock.hitches_detected(),
            sent,
            received,
            replays: world.resource::<ReplayCount>().0,
            ..Self::default()
        };
        this.positions(world, &mut Samples::default(), 0);
        this
    }

    fn positions(&mut self, world: &mut World, samples: &mut Samples, frame: u32) {
        let mut cars = world.query::<(&NetId, &Transform, &NetRole, Option<&NetVisualOffset>)>();
        let mut own = 0;
        let mut count = 0;
        for (id, tr, role, offset) in cars.iter(world) {
            count += 1;
            let pos = offset.map_or(tr.translation, |o| o.apply(tr).translation);
            assert!(pos.is_finite());
            let previous = self.poses.insert(id.0, pos);
            if *role == NetRole::Predicted {
                own += 1;
            }
            if frame == 0 {
                continue;
            }
            let delta = pos - previous.expect("continuous replication");
            let step = delta.length();
            samples.step_max = samples.step_max.max(step);
            if step > PLAY_FEEL_SNAP_THRESHOLD_M {
                samples.jumps += 1;
                samples.own_jumps += u64::from(*role == NetRole::Predicted);
            }
            if *role == NetRole::Predicted
                && let Some((start, dir)) = self.probe
                && delta.x * f32::from(dir) > 0.01
            {
                self.probe = None;
                samples
                    .latency
                    .push(f64::from(frame - start) * 1000.0 / f64::from(HZ));
            }
        }
        assert_eq!(
            (own, count),
            (1, CLIENTS),
            "missing car or prediction at frame {frame}"
        );
    }

    fn sample(&mut self, world: &mut World, samples: &mut Samples, frame: u32) {
        let script = world.resource::<Script>();
        if (script.frame + script.phase) % HZ == 15 {
            assert!(self.probe.is_none(), "unanswered steering input");
            self.probe = Some((frame, script.steer));
        }
        let jumps = samples.jumps;
        let own = samples.own_jumps;
        self.positions(world, samples, frame);
        let stats = &world.resource::<ClientPrediction>().stats;
        let ni = world.resource::<NetInterpolation>();
        let delay = ni.clock.delay_ms(ni.now_ms).expect("interpolation clock");
        if samples.trace_events
            && ((samples.jumps > jumps && jumps < 12)
                || (underruns(ni) > self.underruns && samples.underrun_frames < 12))
        {
            eprintln!(
                "frame={frame} phase={} jumps={} own={} correction={} resyncs={} delay={delay:.2} newest={:?} shown={:?} proxies_out_of_data={}",
                world.resource::<Script>().phase,
                samples.jumps - jumps,
                samples.own_jumps - own,
                stats.corrections > self.corrections,
                stats.resyncs,
                ni.clock.newest_tick(),
                ni.clock.interp_tick(),
                underruns(ni) - self.underruns,
            );
        }
        if stats.corrections > self.corrections {
            assert_eq!(stats.corrections - self.corrections, 1);
            samples.errors.push(f64::from(stats.last_correction_m));
            samples.max_depth = samples.max_depth.max(stats.resim_ticks_last);
            self.corrections = stats.corrections;
        }
        samples.delay_sum += delay;
        if underruns(ni) > self.underruns {
            samples.underrun_frames += 1;
        }
        self.underruns = underruns(ni);
    }
}

fn percentile(sorted: &[f64], percent: usize) -> f64 {
    sorted
        .get((sorted.len() * percent).div_ceil(100).saturating_sub(1))
        .copied()
        .unwrap_or(0.0)
}

fn measure(profile: Profile, seconds: u32) -> SoakReport {
    measure_with(profile, seconds, tiered_from_env())
}

fn measure_with(profile: Profile, seconds: u32, tiered: bool) -> SoakReport {
    let net = LoopbackNet::new();
    let addr = SocketAddr::from(([127, 0, 0, 1], 31020));
    let mut host = app(NetMode::ListenServer, 0, tiered);
    host.world_mut()
        .resource_mut::<NetLink>()
        .host::<Game>(
            Box::new(net.bind(addr).expect("host socket")),
            &profile.options(0),
        )
        .expect("host");
    let mut clients = Vec::with_capacity(CLIENTS);
    for i in 0..CLIENTS {
        let mut client = app(NetMode::Client, i as u32 * 10, tiered);
        let socket = net
            .bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("client socket");
        client
            .world_mut()
            .resource_mut::<NetLink>()
            .connect::<Game>(Box::new(socket), addr, &profile.options(i + 1))
            .expect("connect");
        clients.push(client);
    }
    let mut now = 0;
    for _ in 0..WARMUP {
        now += FRAME_NS;
        host_frame(&mut host, now, FRAME_NS);
        for client in &mut clients {
            update(client, now, FRAME_NS);
        }
    }

    let mut seats: Vec<_> = clients.iter_mut().map(|c| Seat::start(c.world_mut())).collect();
    let first_tick = host.world().resource::<NetNode>().tick.0;
    let mut samples = Samples {
        trace_events: std::env::var_os("REGIA_SOAK_TRACE").is_some(),
        ..Default::default()
    };
    let mut last_host = now;
    let mut wake = 0;
    let timer = Timer::default();
    let subscriber = tracing_subscriber::registry().with(timer.clone().with_filter(
        tracing_subscriber::filter::filter_fn(|m| matches!(m.name(), "net_resim_tick" | "net_resim")),
    ));
    let _guard = tracing::subscriber::set_default(subscriber);
    for frame in 1..=seconds * HZ {
        now += FRAME_NS;
        // Skip only host updates, then give its normal catch-up loop the actual
        // elapsed duration. Resume between client frames at precisely 120 ms.
        if profile == Profile::Hitches && frame % (10 * HZ) == 5 * HZ {
            wake = now + HITCH_NS;
        }
        if now >= wake {
            if wake > 0 {
                host_frame(&mut host, wake, wake - last_host);
                last_host = wake;
                wake = 0;
            }
            host_frame(&mut host, now, now - last_host);
            last_host = now;
        }
        for (client, seat) in clients.iter_mut().zip(&mut seats) {
            update(client, now, FRAME_NS);
            seat.sample(client.world_mut(), &mut samples, frame);
        }
    }

    assert_eq!(
        host.world().resource::<FixedTime>().dropped_time_total(),
        Duration::ZERO
    );
    assert_eq!(
        host.world().resource::<NetNode>().tick.0 - first_tick,
        seconds * HZ,
        "host must finish every tick, including catch-up after each hitch"
    );
    assert_eq!(samples.latency.len(), seconds as usize * CLIENTS);
    let mut timings = timer.0.lock().expect("timing");
    let replayed: u64 = clients
        .iter()
        .zip(&seats)
        .map(|(client, seat)| client.world().resource::<ReplayCount>().0 - seat.replays)
        .sum();
    assert_eq!(timings.ticks.len() as u64, replayed, "incomplete timing sample");
    timings.ticks.sort_by(f64::total_cmp);
    samples.errors.sort_by(f64::total_cmp);
    samples.latency.sort_by(f64::total_cmp);
    let exposure = f64::from(seconds) * CLIENTS as f64;
    let mut row = SoakReport {
        profile: profile.name().into(),
        seconds,
        visible_snaps: samples.jumps,
        own_snaps: samples.own_jumps,
        snaps_per_s: samples.jumps as f64 / exposure,
        max_step_m: samples.step_max,
        corrections_per_s: samples.errors.len() as f64 / exposure,
        correction_p95_m: percentile(&samples.errors, 95),
        correction_max_m: percentile(&samples.errors, 100),
        resim_ticks: timings.ticks.len() as u64,
        resim_depth_max: samples.max_depth,
        resim_tick_p99_ms: percentile(&timings.ticks, 99),
        resim_tick_max_ms: percentile(&timings.ticks, 100),
        rollback_max_ms: timings.rollback_ms_max,
        latency_samples: samples.latency.len() as u64,
        latency_p95_ms: percentile(&samples.latency, 95),
        latency_max_ms: percentile(&samples.latency, 100),
        underruns: samples.underrun_frames,
        delay_ms: samples.delay_sum / (exposure * f64::from(HZ)),
        ..SoakReport::default()
    };
    for (seat, client) in seats.iter().zip(&clients) {
        let world = client.world();
        let (sent, received) = bytes(world);
        row.up_kbps
            .push((sent - seat.sent) as f64 * 0.008 / f64::from(seconds));
        row.down_kbps
            .push((received - seat.received) as f64 * 0.008 / f64::from(seconds));
        row.resets += world.resource::<ClientPrediction>().stats.resets - seat.resets;
        row.extrapolation_ms_per_client += (world.resource::<NetInterpolation>().counters.extrapolation_ms
            - seat.extrapolated_ms)
            / CLIENTS as f64;
        let clock = &world.resource::<NetInterpolation>().clock;
        row.dilated_frames += clock.dilated_frames().saturating_sub(seat.dilated_frames);
        row.hitches_detected += clock.hitches_detected().saturating_sub(seat.hitches_detected);
        assert!(seat.probe.is_none(), "unanswered steering input");
    }
    println!("SOAK {}", serde_json::to_string(&row).expect("report"));
    host.insert_resource(row.clone());
    row
}
