// SPDX-License-Identifier: MPL-2.0
//! `ScheduleExecutor::DeterministicParallel` (ADR-16078): a 36-system unit simulation with spawning and
//! despawning `Commands` systems, a sync point, messages, change detection and eight independent
//! system chains gives the same world hash on the single-threaded executor and on the deterministic
//! parallel one at 1, 2, 4 and 8 threads, for several schedule orders (`App::shuffle_schedules`).

use std::time::Instant;

use regia_app::DetMode;
use regia_app::prelude::*;
use regia_app::{ScheduleExecutor, ScheduleExecutorSetting};

const TICKS: u64 = 1_000;
const SEEDS: [u64; 3] = [1, 0x5eed, 0xdead_beef];
const THREADS: [usize; 4] = [1, 2, 4, 8];

#[derive(Component, Clone, Copy)]
struct Pos(i64, i64);

#[derive(Component, Clone, Copy)]
struct Vel(i64, i64);

#[derive(Component, Clone, Copy)]
struct Health(i32);

#[derive(Component, Clone, Copy)]
struct Age(u32);

#[derive(Component, Clone, Copy)]
struct Team(u8);

/// One independent per-unit state per chain `N`.
#[derive(Component, Clone, Copy)]
struct Lane<const N: usize>(u64);

/// Second stage of chain `N`.
#[derive(Component, Clone, Copy)]
struct LaneB<const N: usize>(u64);

/// Reduction of chain `N` over all units.
#[derive(Resource, Default)]
struct Tally<const N: usize>(u64);

/// Numerical Recipes LCG, one per drawing system so no two systems share a generator.
#[derive(Resource)]
struct Rng<const N: usize>(u64);

impl<const N: usize> Rng<N> {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
}

#[derive(Resource, Default)]
struct Spawned<const TEAM: usize>(u64);

#[derive(Resource, Default)]
struct Census([u64; 2]);

#[derive(Resource, Default)]
struct ChangedHealth(u64);

#[derive(Resource, Default)]
struct AddedUnits(u64);

#[derive(Message, Clone, Copy)]
struct Hit {
    target: Entity,
    damage: i32,
}

#[derive(SystemSet, Debug, Clone, PartialEq, Eq, Hash)]
enum Phase {
    Pre,
    Move,
    Lanes,
    Combat,
    Reduce,
    Cleanup,
}

fn spawn_team<const TEAM: usize>(
    mut commands: Commands,
    mut rng: ResMut<Rng<TEAM>>,
    mut spawned: ResMut<Spawned<TEAM>>,
) {
    let team = TEAM as u8;
    for _ in 0..3 {
        let seed = rng.next();
        let x = (seed % 2_000) as i64 - 1_000;
        let y = ((seed >> 11) % 2_000) as i64 - 1_000;
        commands.spawn((
            (
                Pos(x, y),
                Vel(1 - 2 * i64::from(team), (seed % 7) as i64 - 3),
                Health(40 + (seed % 20) as i32),
            ),
            (Age(0), Team(team)),
            (
                Lane::<0>(seed),
                Lane::<1>(seed ^ 1),
                Lane::<2>(seed ^ 2),
                Lane::<3>(seed ^ 3),
            ),
            (
                Lane::<4>(seed ^ 4),
                Lane::<5>(seed ^ 5),
                Lane::<6>(seed ^ 6),
                Lane::<7>(seed ^ 7),
            ),
            (LaneB::<0>(0), LaneB::<1>(0), LaneB::<2>(0), LaneB::<3>(0)),
            (LaneB::<4>(0), LaneB::<5>(0), LaneB::<6>(0), LaneB::<7>(0)),
        ));
        spawned.0 += 1;
    }
}

fn steer(mut units: Query<(&mut Vel, &Team)>) {
    for (mut vel, team) in &mut units {
        vel.1 = (vel.1 + if team.0 == 0 { 1 } else { -1 }).clamp(-5, 5);
    }
}

fn integrate(mut units: Query<(&mut Pos, &Vel)>) {
    for (mut pos, vel) in &mut units {
        pos.0 = (pos.0 + vel.0).clamp(-1_000, 1_000);
        pos.1 = (pos.1 + vel.1).clamp(-1_000, 1_000);
    }
}

fn age(mut units: Query<&mut Age>) {
    for mut age in &mut units {
        age.0 += 1;
    }
}

fn regen(mut units: Query<&mut Health>) {
    for mut health in &mut units {
        if health.0 < 60 && health.0 % 3 == 0 {
            health.0 += 1;
        }
    }
}

fn lane_step<const N: usize>(mut units: Query<(&mut Lane<N>, &Pos)>) {
    for (mut lane, pos) in &mut units {
        let mut v = lane.0;
        for _ in 0..8 {
            v = v.rotate_left(7) ^ (pos.0 as u64).wrapping_mul(N as u64 + 3) ^ pos.1 as u64;
            v = v.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        lane.0 = v;
    }
}

fn lane_mix<const N: usize>(mut units: Query<(&Lane<N>, &mut LaneB<N>)>) {
    for (lane, mut b) in &mut units {
        b.0 = b.0.rotate_left(5) ^ lane.0;
    }
}

fn tally<const N: usize>(units: Query<&LaneB<N>>, mut tally: ResMut<Tally<N>>) {
    for b in &units {
        tally.0 = tally.0.wrapping_mul(31).wrapping_add(b.0);
    }
}

fn added_units(units: Query<(), Added<Pos>>, mut added: ResMut<AddedUnits>) {
    added.0 += units.iter().count() as u64;
}

fn attack(units: Query<(Entity, &Pos, &Team)>, mut hits: MessageWriter<Hit>, mut rng: ResMut<Rng<2>>) {
    let mut last: [Option<Entity>; 2] = [None, None];
    for (entity, pos, team) in &units {
        let foe = usize::from(1 - team.0.min(1));
        if let Some(target) = last[foe]
            && rng.next().is_multiple_of(4)
        {
            hits.write(Hit {
                target,
                damage: 1 + (pos.0.unsigned_abs() % 9) as i32,
            });
        }
        last[usize::from(team.0.min(1))] = Some(entity);
    }
}

fn apply_hits(mut hits: MessageReader<Hit>, mut units: Query<&mut Health>) {
    for hit in hits.read() {
        if let Ok(mut health) = units.get_mut(hit.target) {
            health.0 -= hit.damage;
        }
    }
}

fn changed_health(units: Query<(), Changed<Health>>, mut changed: ResMut<ChangedHealth>) {
    changed.0 += units.iter().count() as u64;
}

fn cull(mut commands: Commands, units: Query<(Entity, &Health, &Age)>) {
    for (entity, health, age) in &units {
        if health.0 <= 0 || age.0 > 60 {
            commands.entity(entity).despawn();
        }
    }
}

fn census(units: Query<&Team>, mut census: ResMut<Census>) {
    let mut counts = [0u64; 2];
    for team in &units {
        counts[usize::from(team.0.min(1))] += 1;
    }
    census.0 = counts;
}

fn add_chain<const N: usize>(app: &mut App) {
    app.init_resource::<Tally<N>>();
    app.add_systems(
        Update,
        (lane_step::<N>, lane_mix::<N>, tally::<N>)
            .chain()
            .in_set(Phase::Lanes),
    );
}

/// The 36-system schedule, all of it in `Update` (no clock-driven `FixedUpdate`).
fn sim_app() -> App {
    let mut app = App::new();
    app.add_message::<Hit>();
    app.insert_resource(Rng::<0>(11))
        .insert_resource(Rng::<1>(23))
        .insert_resource(Rng::<2>(37))
        .init_resource::<Spawned<0>>()
        .init_resource::<Spawned<1>>()
        .init_resource::<Census>()
        .init_resource::<ChangedHealth>()
        .init_resource::<AddedUnits>();
    app.configure_sets(
        Update,
        (
            Phase::Pre,
            Phase::Move,
            Phase::Lanes,
            Phase::Combat,
            Phase::Reduce,
            Phase::Cleanup,
        )
            .chain(),
    );
    app.add_systems(
        Update,
        (spawn_team::<0>, spawn_team::<1>, steer).in_set(Phase::Pre),
    );
    app.add_systems(Update, (integrate, age, regen).in_set(Phase::Move));
    add_chain::<0>(&mut app);
    add_chain::<1>(&mut app);
    add_chain::<2>(&mut app);
    add_chain::<3>(&mut app);
    add_chain::<4>(&mut app);
    add_chain::<5>(&mut app);
    add_chain::<6>(&mut app);
    add_chain::<7>(&mut app);
    app.add_systems(Update, added_units.in_set(Phase::Lanes));
    app.add_systems(Update, attack.in_set(Phase::Combat));
    app.add_systems(Update, apply_hits.in_set(Phase::Reduce));
    app.add_systems(Update, (changed_health, cull, census).in_set(Phase::Cleanup));
    app
}

/// FNV-1a over 64-bit words.
struct Fnv(u64);

impl Fnv {
    fn mix(&mut self, word: u64) {
        for byte in word.to_le_bytes() {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// Hashes every `T` with its entity's bits, sorted by entity, so the hash covers entity allocation
/// and does not depend on archetype order.
fn hash_component<T: Component>(world: &mut World, hash: &mut Fnv, value: impl Fn(&T) -> u64) {
    let mut query = world.query::<(Entity, &T)>();
    let mut rows: Vec<(u64, u64)> = query.iter(world).map(|(e, c)| (e.to_bits(), value(c))).collect();
    rows.sort_unstable();
    hash.mix(rows.len() as u64);
    for (entity, value) in rows {
        hash.mix(entity);
        hash.mix(value);
    }
}

fn hash_chain<const N: usize>(world: &mut World, hash: &mut Fnv) {
    hash_component::<Lane<N>>(world, hash, |c| c.0);
    hash_component::<LaneB<N>>(world, hash, |c| c.0);
    hash.mix(world.resource::<Tally<N>>().0);
}

/// Hash of the simulation state; change ticks are left out (their absolute values may differ, ADR-16078).
fn world_hash(world: &mut World) -> u64 {
    let mut hash = Fnv(0xcbf2_9ce4_8422_2325);
    hash_component::<Pos>(world, &mut hash, |c| ((c.0 as u64) << 32) ^ c.1 as u64);
    hash_component::<Vel>(world, &mut hash, |c| ((c.0 as u64) << 32) ^ c.1 as u64);
    hash_component::<Health>(world, &mut hash, |c| c.0 as u64);
    hash_component::<Age>(world, &mut hash, |c| u64::from(c.0));
    hash_component::<Team>(world, &mut hash, |c| u64::from(c.0));
    hash_chain::<0>(world, &mut hash);
    hash_chain::<1>(world, &mut hash);
    hash_chain::<2>(world, &mut hash);
    hash_chain::<3>(world, &mut hash);
    hash_chain::<4>(world, &mut hash);
    hash_chain::<5>(world, &mut hash);
    hash_chain::<6>(world, &mut hash);
    hash_chain::<7>(world, &mut hash);
    hash.mix(world.resource::<Rng<0>>().0);
    hash.mix(world.resource::<Rng<1>>().0);
    hash.mix(world.resource::<Rng<2>>().0);
    hash.mix(world.resource::<Spawned<0>>().0);
    hash.mix(world.resource::<Spawned<1>>().0);
    let census = world.resource::<Census>().0;
    hash.mix(census[0]);
    hash.mix(census[1]);
    hash.mix(world.resource::<ChangedHealth>().0);
    hash.mix(world.resource::<AddedUnits>().0);
    hash.0
}

/// Picks the executor: `None` = single-threaded, `Some(n)` = deterministic parallel on `n` threads.
fn use_executor(app: &mut App, threads: Option<usize>) {
    match threads {
        None => {
            app.set_schedule_executor(ScheduleExecutor::SingleThreaded);
        }
        Some(n) => {
            app.set_schedule_executor(ScheduleExecutor::DeterministicParallel);
            app.world_mut()
                .get_resource_or_insert_with(ScheduleExecutorSetting::default)
                .deterministic_threads = n;
        }
    }
}

/// Runs `ticks` frames and folds the world hash every 100 frames.
fn run(mut app: App, ticks: u64) -> (u64, App) {
    let mut trail = Fnv(0x100);
    for tick in 1..=ticks {
        app.update();
        if tick.is_multiple_of(100) {
            trail.mix(world_hash(app.world_mut()));
        }
    }
    (trail.0, app)
}

fn simulate(seed: u64, threads: Option<usize>) -> (u64, App) {
    let mut app = sim_app();
    app.shuffle_schedules(seed);
    use_executor(&mut app, threads);
    run(app, TICKS)
}

fn update_status(app: &App) -> regia_app::DetStatus {
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let rejected: Vec<_> = setting
        .deterministic_rejections()
        .into_iter()
        .filter(|r| r.schedule == "Update")
        .collect();
    assert!(rejected.is_empty(), "Update was refused: {rejected:?}");
    setting
        .deterministic_schedules()
        .into_iter()
        .find(|r| r.schedule == "Update")
        .map(|r| r.status)
        .unwrap_or_default()
}

#[test]
fn the_world_hash_matches_single_threaded_at_every_thread_count_and_schedule_order() {
    for seed in SEEDS {
        let (reference, mut single) = simulate(seed, None);
        // The world is busy: units are alive, spawned, culled and hit every frame.
        let world = single.world_mut();
        let census = world.resource::<Census>().0;
        let spawned = world.resource::<Spawned<0>>().0 + world.resource::<Spawned<1>>().0;
        assert!(census[0] > 50 && census[1] > 50, "census {census:?}");
        assert_eq!(spawned, 6 * TICKS);
        assert!(spawned > census[0] + census[1] + 1_000, "units are culled");
        assert!(world.resource::<ChangedHealth>().0 > TICKS, "units take hits");
        for threads in THREADS {
            let (hash, app) = simulate(seed, Some(threads));
            let status = update_status(&app);
            assert_eq!(
                status.mode,
                DetMode::Parallel,
                "seed {seed:#x}, {threads} threads: {status:?}"
            );
            assert!(status.systems >= 36, "{status:?}");
            assert!(status.waves > 6 && status.pool_systems >= 24, "{status:?}");
            assert!(status.work_ns > 0, "{status:?}");
            // Wide waves whose measured off-caller work is under the inline threshold run on the
            // calling thread, so the last tick of this cheap sim can report `parallel_jobs` of 0.
            // The first tick, before that measurement, must use the pool.
            if threads > 1 {
                let mut probe = sim_app();
                probe.shuffle_schedules(seed);
                use_executor(&mut probe, Some(threads));
                probe.update();
                let probed = update_status(&probe);
                assert!(
                    probed.parallel_jobs > 0,
                    "seed {seed:#x}, {threads} threads: first tick did not use the pool: {probed:?}"
                );
            }
            assert_eq!(
                hash, reference,
                "seed {seed:#x}: deterministic_parallel on {threads} threads diverged from single_threaded"
            );
        }
    }
}

/// Every tick, not every 100: threads 1, 2, 4 and 8 match single-threaded, and so does the
/// resolved default unless it is the unordered multi-threaded executor.
#[test]
fn every_tick_hash_matches_at_thread_counts_and_the_default() {
    const TICKS: u64 = 128;
    fn run_every(threads: Option<usize>, leave_default: bool) -> Vec<u64> {
        let mut app = sim_app();
        app.shuffle_schedules(0x16525);
        if !leave_default {
            use_executor(&mut app, threads);
        }
        let mut hashes = Vec::with_capacity(usize::try_from(TICKS).unwrap_or(0));
        for _ in 0..TICKS {
            app.update();
            hashes.push(world_hash(app.world_mut()));
        }
        hashes
    }
    let reference = run_every(None, false);
    for threads in [1usize, 2, 4, 8] {
        let hashes = run_every(Some(threads), false);
        assert_eq!(
            hashes, reference,
            "deterministic_parallel on {threads} threads diverged"
        );
    }
    if ScheduleExecutor::resolved_default() != ScheduleExecutor::MultiThreaded {
        let hashes = run_every(None, true);
        assert_eq!(
            hashes, reference,
            "the resolved default diverged from single_threaded"
        );
    }
}

#[test]
fn a_thread_count_change_mid_run_keeps_the_hash() {
    let (reference, _) = simulate(7, None);
    let mut app = sim_app();
    app.shuffle_schedules(7);
    use_executor(&mut app, Some(4));
    let mut trail = Fnv(0x100);
    for tick in 1..=TICKS {
        if tick == TICKS / 2 {
            use_executor(&mut app, Some(2));
        }
        app.update();
        if tick.is_multiple_of(100) {
            trail.mix(world_hash(app.world_mut()));
        }
    }
    assert_eq!(trail.0, reference);
    assert_eq!(
        app.world()
            .resource::<ScheduleExecutorSetting>()
            .applied_deterministic_threads(),
        2
    );
}

#[derive(Resource, Default)]
struct Shared(u64);

fn bump_one(mut shared: ResMut<Shared>) {
    shared.0 += 1;
}

fn bump_two(mut shared: ResMut<Shared>) {
    shared.0 += 2;
}

#[test]
fn an_ambiguous_schedule_is_refused_with_its_pairs_and_still_runs() {
    let mut app = App::new();
    app.init_resource::<Shared>();
    app.add_systems(Update, (bump_one, bump_two));
    use_executor(&mut app, Some(4));
    app.update();
    app.update();
    assert_eq!(
        app.world().resource::<Shared>().0,
        6,
        "the refused schedule runs single-threaded"
    );
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let refused = setting
        .deterministic_rejections()
        .into_iter()
        .find(|r| r.schedule == "Update")
        .expect("Update is refused");
    assert_eq!(refused.reason, "ambiguous");
    assert_eq!(refused.pairs.len(), 1, "{:?}", refused.pairs);
    let pair = &refused.pairs[0];
    assert_eq!(pair.a, "bump_one");
    assert_eq!(pair.b, "bump_two");
    assert!(!pair.exclusive);
    assert!(pair.conflicts.iter().any(|c| c.contains("Shared")), "{pair:?}");
    assert!(
        setting
            .deterministic_schedules()
            .iter()
            .all(|r| r.schedule != "Update")
    );
}

fn take_world(world: &mut World) {
    let _ = world.resource::<Shared>().0;
}

fn read_shared(shared: Res<Shared>) {
    let _ = shared.0;
}

#[test]
fn an_exclusive_ambiguous_pair_names_the_whole_world() {
    let mut app = App::new();
    app.init_resource::<Shared>();
    app.add_systems(Update, (take_world, read_shared));
    use_executor(&mut app, Some(2));
    app.update();
    let refused = app
        .world()
        .resource::<ScheduleExecutorSetting>()
        .deterministic_rejections()
        .into_iter()
        .find(|r| r.schedule == "Update")
        .expect("Update is refused");
    let pair = refused
        .pairs
        .iter()
        .find(|p| p.a == "read_shared" && p.b == "take_world")
        .expect("the exclusive pair is listed");
    assert!(pair.exclusive, "{pair:?}");
    assert!(pair.conflicts.is_empty(), "{pair:?}");
}

#[test]
fn a_system_added_later_that_adds_an_ambiguity_gets_the_schedule_refused() {
    let mut app = App::new();
    app.init_resource::<Shared>();
    app.add_systems(Update, bump_one);
    use_executor(&mut app, Some(2));
    app.update();
    assert_eq!(update_status(&app).mode, DetMode::Parallel);
    app.add_systems(Update, bump_two);
    app.update();
    app.update();
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    assert!(
        setting
            .deterministic_rejections()
            .iter()
            .any(|r| r.schedule == "Update"),
        "the rebuilt schedule is re-checked"
    );
    assert_eq!(app.world().resource::<Shared>().0, 1 + 3 + 3);
}

#[test]
fn run_conditions_fall_back_to_serial_with_the_same_result() {
    let build = |threads| {
        let mut app = sim_app();
        app.add_systems(Update, bump_one.run_if(|| true).after(Phase::Cleanup));
        app.init_resource::<Shared>();
        app.shuffle_schedules(3);
        use_executor(&mut app, threads);
        run(app, 200)
    };
    let (reference, _) = build(None);
    let (hash, app) = build(Some(4));
    assert_eq!(update_status(&app).mode, DetMode::SerialConditions);
    assert_eq!(hash, reference);
    assert_eq!(app.world().resource::<Shared>().0, 200);
}

#[test]
fn switching_away_removes_the_plan() {
    let mut app = sim_app();
    use_executor(&mut app, Some(2));
    app.update();
    assert_eq!(update_status(&app).mode, DetMode::Parallel);
    use_executor(&mut app, None);
    app.update();
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    assert!(setting.deterministic_schedules().is_empty());
    assert_eq!(setting.applied(), ScheduleExecutor::SingleThreaded);
}

#[derive(Resource, Default)]
struct ThreadLog(Vec<std::thread::ThreadId>);

#[derive(Resource, Default)]
struct OrderLog(Vec<&'static str>);

#[test]
fn single_system_waves_run_inline_on_calling_thread() {
    fn step_a(mut shared: ResMut<Shared>, mut log: ResMut<ThreadLog>) {
        shared.0 += 1;
        log.0.push(std::thread::current().id());
    }
    fn step_b(mut shared: ResMut<Shared>, mut log: ResMut<ThreadLog>) {
        shared.0 += 10;
        log.0.push(std::thread::current().id());
    }

    let mut app = App::new();
    app.init_resource::<Shared>().init_resource::<ThreadLog>();
    app.add_systems(Update, (step_a, step_b).chain());
    use_executor(&mut app, Some(4));
    app.update();
    app.update();

    let me = std::thread::current().id();
    let log = &app.world().resource::<ThreadLog>().0;
    assert_eq!(log.len(), 4);
    assert!(
        log.iter().all(|&id| id == me),
        "single-system waves must stay on the calling thread: {log:?}"
    );
    let status = update_status(&app);
    assert_eq!(status.mode, DetMode::Parallel);
    assert_eq!(status.waves, 2);
    assert_eq!(status.widest_wave, 1);
    assert_eq!(status.wait_ns, 0);
    assert_eq!(status.parallel_jobs, 0);
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let jobs: Vec<_> = setting
        .deterministic_jobs()
        .into_iter()
        .filter(|j| j.schedule == "Update")
        .collect();
    assert_eq!(jobs.len(), 2);
    assert!(
        jobs.iter().all(|j| !j.pooled),
        "no job should be pooled: {jobs:?}"
    );
}

#[test]
fn multi_system_wave_without_main_runs_one_job_on_calling_thread() {
    #[derive(Resource, Default)]
    struct Left(Option<std::thread::ThreadId>);
    #[derive(Resource, Default)]
    struct Right(Option<std::thread::ThreadId>);

    fn left(mut slot: ResMut<Left>) {
        slot.0 = Some(std::thread::current().id());
    }
    fn right(mut slot: ResMut<Right>) {
        slot.0 = Some(std::thread::current().id());
    }

    let mut app = App::new();
    app.init_resource::<Left>().init_resource::<Right>();
    app.add_systems(Update, (left, right));
    use_executor(&mut app, Some(4));
    // First frame probes the wave on the pool.
    app.update();

    let me = std::thread::current().id();
    let l = app.world().resource::<Left>().0.expect("left ran");
    let r = app.world().resource::<Right>().0.expect("right ran");
    assert!(
        l == me || r == me,
        "calling thread should execute one job of a pool-only wave: left={l:?}, right={r:?}, me={me:?}"
    );
    let status = update_status(&app);
    assert_eq!(status.waves, 1);
    assert_eq!(status.widest_wave, 2);
    assert_eq!(status.parallel_jobs, 2);
    let setting = app.world().resource::<ScheduleExecutorSetting>();
    let pooled_count = setting
        .deterministic_jobs()
        .into_iter()
        .filter(|j| j.schedule == "Update" && j.pooled)
        .count();
    assert_eq!(pooled_count, 1, "exactly one sibling should run on the pool");
}

#[test]
fn noop_apply_deferred_is_elided_and_keeps_explicit_order() {
    #[derive(Resource, Default)]
    struct FlagA(u64);

    fn first_a(mut a: ResMut<FlagA>, mut order: ResMut<OrderLog>) {
        a.0 += 1;
        order.0.push("first_a");
    }
    fn second_a(mut a: ResMut<FlagA>, mut order: ResMut<OrderLog>) {
        a.0 += 2;
        order.0.push("second_a");
    }

    let mut app = App::new();
    app.init_resource::<FlagA>().init_resource::<OrderLog>();
    // Explicit ApplyDeferred with no deferred systems before it is elided while preserving the
    // transitive `first_a -> second_a` order.
    app.add_systems(
        Update,
        (first_a, regia_ecs::ecs::schedule::ApplyDeferred, second_a).chain(),
    );
    use_executor(&mut app, Some(4));
    app.update();

    let status = update_status(&app);
    assert_eq!(status.mode, DetMode::Parallel);
    assert_eq!(status.waves, 2, "{status:?}");
    assert_eq!(status.commit_ns, 0, "no deferred buffers means no commit work");
    assert_eq!(app.world().resource::<OrderLog>().0, ["first_a", "second_a"]);
    assert_eq!(app.world().resource::<FlagA>().0, 3);
}

// -- Speed-up measurement (prints timings; no timing assert) --------------------------------------

const BENCH_UNITS: usize = 20_000;

#[derive(Component, Clone, Copy)]
struct Work<const N: usize>(u64);

fn heavy<const N: usize>(mut units: Query<(&mut Work<N>, &Pos)>) {
    for (mut work, pos) in &mut units {
        let mut v = work.0;
        for _ in 0..32 {
            v = v.rotate_left(9) ^ (pos.0 as u64).wrapping_add(N as u64);
            v = v.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
        work.0 = v;
    }
}

fn bench_spawn(mut commands: Commands) {
    for i in 0..BENCH_UNITS {
        let s = i as u64;
        commands.spawn((
            Pos(i as i64 % 1_000, i as i64 / 1_000),
            Vel(1, -1),
            (Work::<0>(s), Work::<1>(s), Work::<2>(s), Work::<3>(s)),
            (Work::<4>(s), Work::<5>(s), Work::<6>(s), Work::<7>(s)),
            (Work::<8>(s), Work::<9>(s), Work::<10>(s), Work::<11>(s)),
            (Work::<12>(s), Work::<13>(s), Work::<14>(s), Work::<15>(s)),
        ));
    }
}

fn bench_app() -> App {
    let mut app = App::new();
    app.add_systems(Startup, bench_spawn);
    app.add_systems(
        Update,
        (
            heavy::<0>, heavy::<1>, heavy::<2>, heavy::<3>, heavy::<4>, heavy::<5>, heavy::<6>, heavy::<7>,
        )
            .in_set(Phase::Lanes),
    );
    app.add_systems(
        Update,
        (
            heavy::<8>,
            heavy::<9>,
            heavy::<10>,
            heavy::<11>,
            heavy::<12>,
            heavy::<13>,
            heavy::<14>,
            heavy::<15>,
        )
            .in_set(Phase::Lanes),
    );
    app.add_systems(Update, integrate.after(Phase::Lanes));
    app
}

fn bench_hash(world: &mut World) -> u64 {
    let mut hash = Fnv(1);
    hash_component::<Work<0>>(world, &mut hash, |c| c.0);
    hash_component::<Work<15>>(world, &mut hash, |c| c.0);
    hash_component::<Pos>(world, &mut hash, |c| ((c.0 as u64) << 32) ^ c.1 as u64);
    hash.0
}

/// Average frame time of `app` over `frames` frames after a 10-frame warm-up, and its world hash.
fn time_frames(app: &mut App, frames: u32) -> (f64, u64) {
    for _ in 0..10 {
        app.update();
    }
    let start = Instant::now();
    for _ in 0..frames {
        app.update();
    }
    let ms = start.elapsed().as_secs_f64() * 1_000.0 / f64::from(frames);
    (ms, bench_hash(app.world_mut()))
}

/// `cargo test -p regia_app --test det_parallel -- --ignored --nocapture many_unit_speedup`
#[test]
#[ignore = "timing measurement; run by hand"]
fn many_unit_speedup() {
    const FRAMES: u32 = 200;
    let mut results = Vec::new();
    for threads in [None, Some(1), Some(2), Some(4), Some(8), Some(16)] {
        let mut app = bench_app();
        use_executor(&mut app, threads);
        let (ms, hash) = time_frames(&mut app, FRAMES);
        let label = threads.map_or_else(
            || "single_threaded".to_owned(),
            |n| format!("deterministic_parallel x{n}"),
        );
        println!("{BENCH_UNITS} units, 17 systems: {label:<28} {ms:8.3} ms/frame  hash {hash:#018x}");
        results.push(hash);
    }
    // Reference row: bevy's multi-threaded executor on the compute pool. This schedule has no
    // ambiguous pairs, so it reaches the same world too.
    let mut app = bench_app();
    app.set_schedule_executor(ScheduleExecutor::MultiThreaded);
    let (ms, hash) = time_frames(&mut app, FRAMES);
    println!(
        "{BENCH_UNITS} units, 17 systems: {:<28} {ms:8.3} ms/frame  hash {hash:#018x}",
        "multi_threaded (reference)"
    );
    results.push(hash);
    assert!(
        results.windows(2).all(|w| w[0] == w[1]),
        "every executor gives the same world"
    );
}
