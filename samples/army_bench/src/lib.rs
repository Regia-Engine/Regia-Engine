// SPDX-License-Identifier: MIT-0
//! A many-unit benchmark of the engine: two armies on a 2 km terrain that drive, aim, fire, take
//! orders from Lua mods, make sounds and effects, and are sent to net peers, every tick.
//!
//! Each part uses the engine's normal game API, so the per-system times say what a game of this
//! size pays. The modes are [`Mode::Headless`] (the simulation tick), [`Mode::Offscreen`] and
//! [`Mode::Windowed`] (the full frame). Every frame carries exactly one 60 Hz tick, so a run is
//! repeatable and a frame's cost is one tick plus one rendered frame.
//!
//! `docs/perf/army-bench.md` explains the workload and the numbers.

pub mod census;
pub mod churn;
pub mod config;
pub mod contract;
mod det_order;
pub mod effects;
pub mod measure;
pub mod net;
pub mod order;
pub mod render;
pub mod scene;
pub mod scripts;
pub mod sim;

use std::time::Instant;

use regia_app::prelude::*;
use regia_app::{FixedAnchor, PreAnchor, StartupAnchor};
use regia_audio::{Audio, AudioPlugin, AudioSettings};
use regia_core::math::Vec3;
use regia_net::NetSet;
use regia_physics::{PhysicsPlugin, PhysicsStep};
use regia_vfx::{VfxCamera, VfxPlugin, VfxScene, VfxView};
use serde_json::{Value, json};

pub use config::{ArmyConfig, Mode, Script, Style, Workers};
use measure::{Recorder, Stats};
use scene::{ArmyConfigRes, Battlefield};
use sim::Counters;

/// The battle: scene, systems and resources. The engine plugins come from [`add_engine_plugins`].
pub struct ArmyPlugin {
    /// The run's settings.
    pub config: ArmyConfig,
    /// Give every part a mesh.
    pub draw: bool,
}

impl Plugin for ArmyPlugin {
    fn build(&self, app: &mut App) {
        let config = &self.config;
        // `add_engine_plugins` builds the same terrain first and reports an error.
        let field = match Battlefield::new(config.seed) {
            Ok(field) => field,
            Err(error) => {
                tracing::error!("army_bench terrain: {error}");
                return;
            }
        };
        if self.draw {
            app.insert_resource(render::ArmyMeshes::new(&field, config.style));
        } else {
            // Without a renderer nothing writes the effect camera; this one sees the battle.
            app.insert_resource(VfxView {
                camera: VfxCamera::looking_at(Vec3::new(0.0, 130.0, 290.0), Vec3::ZERO),
                width: config.size.0,
                height: config.size.1,
            });
        }
        app.insert_resource(field)
            .insert_resource(ArmyConfigRes(config.clone()))
            .init_resource::<Counters>()
            .init_resource::<sim::Targeting>()
            .init_resource::<sim::TickCensus>()
            .add_systems(Startup, scene::spawn_battle.in_set(StartupAnchor::SpawnBattle))
            .add_systems(
                FixedUpdate,
                (
                    sim::steer.in_set(FixedAnchor::Steer),
                    sim::animate_parts.in_set(FixedAnchor::Animate),
                )
                    .chain()
                    .before(PhysicsStep),
            )
            .add_systems(
                FixedUpdate,
                (
                    sim::target.in_set(FixedAnchor::Target),
                    sim::fire.in_set(FixedAnchor::Fire),
                    sim::sounds.in_set(FixedAnchor::Sounds),
                    sim::effects.in_set(FixedAnchor::Effects),
                )
                    .chain()
                    .after(PhysicsStep),
            );
        if config.digest.is_some() || config.check_order {
            app.insert_resource(order::Digests {
                net_used: config.clients > 0,
                audio_used: config.mode == Mode::Headless,
                ..order::Digests::default()
            })
            .add_systems(Last, order::record);
        }
        if self.draw && config.rebuild_meshes > 0 {
            app.add_systems(FixedUpdate, render::rebuild_meshes);
        }
        if config.lua_vms > 0 {
            // The mods' fixed tick has no public set to order against, and inside `FixedUpdate`
            // the two executors pick different orders. `PreUpdate` drains the previous tick's
            // orders before every fixed step (one step per update here) on any executor.
            app.add_systems(PreUpdate, scripts::take_orders.in_set(PreAnchor::TakeOrders))
                .add_systems(
                    Startup,
                    scripts::share_rows
                        .after(scene::spawn_battle)
                        .in_set(StartupAnchor::ShareRows),
                );
        }
        if config.clients > 0 {
            app.add_systems(
                FixedUpdate,
                (
                    sim::publish
                        .after(sim::fire)
                        .before(NetSet::Assign)
                        .in_set(FixedAnchor::Publish),
                    net::deliver.after(NetSet::Send).in_set(FixedAnchor::Deliver),
                ),
            );
        }
        if config.churn.is_some() {
            app.init_resource::<churn::ChurnState>()
                .init_resource::<churn::TickTraffic>()
                .add_systems(
                    FixedUpdate,
                    (churn::churn_items, churn::count_items)
                        .chain()
                        .after(sim::effects)
                        .before(NetSet::Assign),
                );
        }
        // Weak chains in the single-threaded order. Conflicting pairs keep that order; the rest
        // may share a wave.
        det_order::install(app, config);
    }
}

/// Adds the engine plugins the battle uses and that `DefaultPlugins` leaves to the game.
///
/// # Errors
/// Settings that one of the engine's own checks refused.
pub fn add_engine_plugins(app: &mut App, config: &ArmyConfig) -> Result<(), String> {
    Battlefield::new(config.seed)?;
    app.insert_resource(scene::layers()?)
        .insert_resource(sim::ArmySounds::new()?)
        .insert_resource::<VfxScene>(effects::scene()?)
        .add_plugins((regia_scene::ScenePlugin, PhysicsPlugin, VfxPlugin));
    if config.mode != Mode::Windowed {
        app.add_plugins(AudioPlugin);
    }
    if config.lua_vms > 0 {
        app.add_plugins(scripts::plugin(config));
    }
    if config.clients > 0 {
        net::install(app, config)?;
    }
    Ok(())
}

/// The window input messages that engine systems read; an app without a window has no sender.
pub fn add_input_messages(app: &mut App) {
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
}

/// Builds the headless app: the simulation without a renderer, with a headless audio backend.
///
/// # Errors
/// Settings that one of the engine's own checks refused.
pub fn headless_app(config: &ArmyConfig) -> Result<App, String> {
    init_workers(config);
    let mut app = App::new();
    set_executor(&mut app, config);
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.add_plugins(MinimalPlugins);
    add_input_messages(&mut app);
    add_engine_plugins(&mut app, config)?;
    app.add_plugins(ArmyPlugin {
        config: config.clone(),
        draw: false,
    });
    enable_fixed_step(&mut app, 60.0);
    Ok(app)
}

/// Sizes the compute pool for [`ArmyConfig::workers`] and sets the gather split
/// ([`ArmyConfig::gather_claim`]). Call before `App::new`: the pools are built once per process,
/// so a later call keeps the first size.
pub fn init_workers(config: &ArmyConfig) {
    regia_net::testing::set_claim_gather(config.gather_claim);
    let compute_threads = match config.workers {
        Workers::Default | Workers::Deterministic(0) => None,
        Workers::Serial => Some(1),
        Workers::Threads(n) => Some(n),
        // `det:n` is the calling thread plus `n - 1` pool workers (`det:1` runs inline).
        Workers::Deterministic(n) => Some(n.saturating_sub(1).max(1)),
    };
    let sizes = regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads,
        ..regia_core::tasks::TaskPoolOptions::default()
    });
    if let Some(wanted) = compute_threads
        && sizes.compute != wanted
    {
        tracing::warn!(
            "army_bench: compute pool has {} threads, not {wanted}",
            sizes.compute
        );
    }
}

/// Picks the schedule executor for [`ArmyConfig::workers`]: the single-threaded one for
/// `serial`, the deterministic one for `det`, the multi-threaded one for a thread count, the
/// platform default otherwise.
pub fn set_executor(app: &mut App, config: &ArmyConfig) {
    match config.workers {
        Workers::Default => {}
        Workers::Serial => {
            app.set_schedule_executor(regia_app::ScheduleExecutor::SingleThreaded);
        }
        Workers::Threads(_) => {
            app.set_schedule_executor(regia_app::ScheduleExecutor::MultiThreaded);
        }
        Workers::Deterministic(n) => {
            app.set_schedule_executor(regia_app::ScheduleExecutor::DeterministicParallel);
            app.world_mut()
                .resource_mut::<regia_app::ScheduleExecutorSetting>()
                .deterministic_threads = n;
        }
    }
}

/// Mixes one tick of sound on the offline backend, so voices end as they do on a device. A device
/// mixes on its own thread, so the caller keeps this out of the measured time.
pub fn drain_audio(world: &mut World) {
    let Some(mut audio) = world.get_resource_mut::<Audio>() else {
        return;
    };
    match audio.render_offline(48_000 / 60) {
        Ok(samples) => {
            if let Some(mut digests) = world.get_resource_mut::<order::Digests>() {
                for sample in samples {
                    digests.audio.add(u64::from(sample.to_bits()));
                }
            }
        }
        Err(error) => tracing::debug!("headless mix: {error}"),
    }
}

/// Last-tick timings when the deterministic executor ran. `None` when it did not.
fn deterministic_summary(world: &World) -> Option<Value> {
    let setting = world.get_resource::<regia_app::ScheduleExecutorSetting>()?;
    let schedules = setting.deterministic_schedules();
    let rejected = setting.deterministic_rejections();
    if schedules.is_empty() && rejected.is_empty() {
        return None;
    }
    let parallel_jobs: u32 = schedules.iter().map(|report| report.status.parallel_jobs).sum();
    let schedule_rows: Vec<Value> = schedules
        .into_iter()
        .map(|report| {
            let status = report.status;
            json!({
                "schedule": report.schedule,
                "mode": status.mode.as_str(),
                "systems": status.systems,
                "waves": status.waves,
                "widest_wave": status.widest_wave,
                "pool_systems": status.pool_systems,
                "work_us": status.work_ns / 1_000,
                "wait_us": status.wait_ns / 1_000,
                "commit_us": status.commit_ns / 1_000,
                "parallel_jobs": status.parallel_jobs,
            })
        })
        .collect();
    let jobs: Vec<Value> = setting
        .deterministic_jobs()
        .into_iter()
        .map(|job| {
            json!({
                "schedule": job.schedule,
                "name": job.name,
                "work_us": job.work_ns / 1_000,
                "wait_us": job.wait_ns / 1_000,
                "pooled": job.pooled,
            })
        })
        .collect();
    let rejected_rows: Vec<Value> = rejected
        .into_iter()
        .map(|rejection| {
            json!({
                "schedule": rejection.schedule,
                "reason": rejection.reason,
                "pairs": rejection.pairs.len(),
            })
        })
        .collect();
    Some(json!({
        "threads": setting.deterministic_threads,
        "applied_threads": setting.applied_deterministic_threads(),
        "parallel_jobs": parallel_jobs,
        "schedules": schedule_rows,
        "jobs": jobs,
        "rejected": rejected_rows,
    }))
}

/// What a run measured.
pub struct Outcome {
    /// The timings.
    pub recorder: Recorder,
    /// Counts over the whole run, warm-up included.
    pub counters: Counters,
    /// Net datagram bytes over the whole run.
    pub net_bytes: u64,
    /// Effects alive at the end.
    pub live_effects: usize,
    /// Playing and virtual voices at the end.
    pub voices: (usize, usize),
    /// State hash at the end.
    pub hash: u64,
    /// The GPU, in the drawn modes.
    pub adapter: Option<String>,
    /// What the last frame drew, in the drawn modes.
    pub draws: Option<regia_render::DrawStats>,
    /// Renderer cache counts at the end, in the drawn modes: meshes, materials, mesh uploads,
    /// material uploads.
    pub cache: Option<[u64; 4]>,
    /// The contract shape's windows.
    pub contract: Option<contract::ContractRecorder>,
    /// The order digests, when the run recorded them.
    pub digests: Option<String>,
    /// Mesh uploads in the measured frames, in the drawn modes. A battle that edits no mesh
    /// uploads none once warm.
    pub steady_mesh_uploads: Option<u64>,
    /// The item churn's measured ticks, when the run had churn.
    pub churn: Option<churn::ChurnRecorder>,
    /// Deterministic executor timings from the last tick. Absent when that executor did not run.
    pub deterministic: Option<Value>,
}

impl Outcome {
    fn collect(app: &mut App, recorder: Recorder, adapter: Option<String>) -> Self {
        Self::from_world(app.world_mut(), recorder, adapter)
    }

    fn from_world(world: &mut World, recorder: Recorder, adapter: Option<String>) -> Self {
        let hash = sim::state_hash(world);
        Self {
            recorder,
            counters: world.get_resource::<Counters>().copied().unwrap_or_default(),
            net_bytes: world.get_resource::<net::NetTraffic>().map_or(0, |t| t.bytes),
            live_effects: world
                .get_resource::<VfxScene>()
                .map_or(0, |scene| scene.live_instances()),
            voices: world
                .get_resource::<Audio>()
                .map_or((0, 0), |a| (a.real_voice_count(), a.virtual_voice_count())),
            hash,
            adapter,
            draws: world
                .get_resource::<regia_render::RuntimeRenderer>()
                .map(|runtime| runtime.0.draw_stats()),
            cache: world
                .get_resource::<regia_render::RuntimeRenderer>()
                .map(|runtime| {
                    let c = runtime.0.cache_stats();
                    [
                        c.meshes as u64,
                        c.materials as u64,
                        c.mesh_uploads,
                        c.material_uploads,
                    ]
                }),
            contract: None,
            steady_mesh_uploads: None,
            churn: None,
            digests: world.get_resource::<order::Digests>().map(order::Digests::text),
            deterministic: deterministic_summary(world),
        }
    }

    /// Writes the digests to [`ArmyConfig::digest`] when it is set.
    ///
    /// # Errors
    /// The file could not be written, or the run recorded no digests.
    pub fn write_digests(&self, config: &ArmyConfig) -> Result<(), String> {
        let Some(path) = &config.digest else {
            return Ok(());
        };
        let text = self.digests.as_ref().ok_or("the run recorded no digests")?;
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Writes the per-frame physics rows to [`ArmyConfig::frame_rows`] when it is set.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn write_frame_rows(&self, config: &ArmyConfig) -> Result<(), String> {
        let Some(path) = &config.frame_rows else {
            return Ok(());
        };
        std::fs::write(path, self.recorder.physics_rows()).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Writes the per-frame AI stage rows to [`ArmyConfig::ai_rows`] when it is set.
    ///
    /// # Errors
    /// The file could not be written.
    pub fn write_ai_rows(&self, config: &ArmyConfig) -> Result<(), String> {
        let Some(path) = &config.ai_rows else {
            return Ok(());
        };
        std::fs::write(path, self.recorder.ai_rows()).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The wall time per tick (headless) or frame.
    #[must_use]
    pub fn frame_stats(&self) -> Stats {
        self.recorder.frame_stats()
    }

    /// The summary as JSON.
    #[must_use]
    pub fn json(&self, config: &ArmyConfig) -> Value {
        let c = self.counters;
        json!({
            "bench": "army",
            "version": env!("CARGO_PKG_VERSION"),
            "mode": config.mode.name(),
            "units": config.units,
            "lua_vms": config.lua_vms,
            "lua_parallel": config.lua_parallel,
            "clients": config.clients,
            "interest": config.interest,
            "unique_meshes": config.unique_meshes,
            "rebuild_meshes": config.rebuild_meshes,
            "seed": config.seed,
            "warmup": config.warmup,
            "adapter": self.adapter,
            "size": [config.size.0, config.size.1],
            "contract": config.contract,
            "workers": config.workers.name(),
            "query_workers": config.query_workers,

            "gather": if config.gather_claim { "claim" } else { "single" },
            "net_commit_share": config.net_commit_share,
            "style": config.style.name(),
            "script": config.script.name(),
            "spawn_templates": match config.spawn_templates {
                None => "negotiated",
                Some(true) => "on",
                Some(false) => "off",
            },
            "draws": self.draws.map(|d| json!({
                "drawn": d.drawn, "culled": d.culled, "instanced": d.instanced, "per_object": d.per_object,
            })),
            "renderer_cache": self.cache.map(|[meshes, materials, mesh_uploads, material_uploads]| json!({
                "meshes": meshes, "materials": materials,
                "mesh_uploads": mesh_uploads, "material_uploads": material_uploads,
                "steady_mesh_uploads": self.steady_mesh_uploads,
            })),
            "windows": self.contract.as_ref().map(|c| c.json(config.units)),
            "churn": self.churn.as_ref().map(|c| json!({
                "mode": config.churn.map(config::Churn::name),
                "summary": c.json(&|name| self.recorder.span_row(name)),
            })),
            "timing": self.recorder.json(),
            "deterministic_parallel": self.deterministic.clone(),
            "counts": {
                "ticks": c.ticks, "nearest_hits": c.nearest_hits, "cone_hits": c.cone_hits, "rays": c.rays,
                "rays_blocked": c.blocked, "shots": c.shots, "kills": c.kills, "orders": c.orders,
                "net_bytes": self.net_bytes, "live_effects": self.live_effects,
                "real_voices": self.voices.0, "virtual_voices": self.voices.1,
            },
            "state_hash": format!("{:016x}", self.hash),
        })
    }

    /// The one line the performance budgets read.
    #[must_use]
    pub fn line(&self, config: &ArmyConfig) -> String {
        let stats = self.frame_stats();
        let what = if config.mode == Mode::Headless {
            "tick"
        } else {
            "frame"
        };
        let gpu = self
            .recorder
            .gpu_stats()
            .map_or(String::new(), |g| format!(" gpu_p50 {:.3} ms", g.p50));
        format!(
            "army-bench {what} units={} lua={} clients={} interest={}: p50 {:.3} ms p95 {:.3} ms{gpu}",
            config.units, config.lua_vms, config.clients, config.interest, stats.p50, stats.p95
        )
    }
}

/// Runs the headless benchmark. `on_hash` gets the tick and the state hash every 100 ticks when
/// [`ArmyConfig::hash`] is set. A tick's time is the wall time of one `App::update`.
///
/// # Errors
/// Settings that one of the engine's own checks refused.
pub fn run_headless(config: &ArmyConfig, mut on_hash: impl FnMut(usize, u64)) -> Result<Outcome, String> {
    let mut app = headless_app(config)?;
    app.finish_plugins();
    let mut recorder = Recorder::default();
    let mut windows = config.contract.then(contract::ContractRecorder::default);
    let mut churn = ChurnRun::new(&app, config);
    let window = contract::ContractRecorder::window_len(config.ticks);
    for tick in 0..config.warmup + config.ticks {
        if tick == config.warmup {
            recorder.discard_pending();
        }
        let started = Instant::now();
        app.update();
        let time = started.elapsed();
        if let Some(churn) = &mut churn {
            churn.after_tick(app.world_mut(), time, tick >= config.warmup);
        }
        regia::frame_profiler().end_frame();
        drain_audio(app.world_mut());
        if tick >= config.warmup {
            recorder.record_frame(time, true);
            if let Some(physics) = app.world().get_resource::<regia_physics::PhysicsWorld>() {
                recorder.record_physics_stages(&physics.last_step_times());
            }
            if let Some(windows) = &mut windows {
                record_tick(app.world_mut(), windows, time.as_secs_f32() * 1000.0);
                let measured = tick + 1 - config.warmup;
                if measured.is_multiple_of(window) || measured == config.ticks {
                    end_window(app.world_mut(), windows, tick + 1);
                }
            }
        }
        if config.hash && (tick + 1).is_multiple_of(100) {
            on_hash(tick + 1, sim::state_hash(app.world_mut()));
        }
    }
    let mut outcome = Outcome::collect(&mut app, recorder, None);
    outcome.contract = windows;
    outcome.churn = churn.map(|c| c.recorder);
    Ok(outcome)
}

/// The churn side of a run: the recorder and the headless client fed peer 1's datagrams.
pub struct ChurnRun {
    client: Option<churn::ChurnClient>,
    /// The measured ticks.
    pub recorder: churn::ChurnRecorder,
}

impl ChurnRun {
    /// The churn side of `config`'s run, or `None` without churn. Call after the plugins finished.
    #[must_use]
    pub fn new(app: &App, config: &ArmyConfig) -> Option<Self> {
        config.churn?;
        let client = (config.clients > 0)
            .then(|| app.world().get_resource::<regia_net::NetSettings>().cloned())
            .flatten()
            .map(churn::ChurnClient::new);
        Some(Self {
            client,
            recorder: churn::ChurnRecorder::default(),
        })
    }

    /// Takes the tick's traffic, applies it on the client and, when `measured`, records the tick.
    /// The client's apply runs outside the server tick's time.
    pub fn after_tick(&mut self, world: &mut World, time: std::time::Duration, measured: bool) {
        let Some(mut traffic) = world.get_resource_mut::<churn::TickTraffic>() else {
            return;
        };
        let (reliable, unreliable) = traffic.take_max();
        let feed = std::mem::take(&mut traffic.client_feed);
        let sent = !feed.is_empty();
        let started = Instant::now();
        let client = self.client.as_mut().map(|c| c.apply(feed));
        let client_ms = started.elapsed().as_secs_f32() * 1000.0;
        let Some(state) = world.get_resource::<churn::ChurnState>() else {
            return;
        };
        let (server, churn) = (state.ledger, state.this_tick);
        let client = client.unwrap_or_default();
        if !measured {
            return;
        }
        if sent && self.client.is_some() && client != server {
            self.recorder.mismatched += 1;
        }
        self.recorder.push(churn::ChurnRow {
            time_ms: time.as_secs_f32() * 1000.0,
            client_ms,
            churn,
            reliable,
            unreliable,
            server,
            client,
        });
    }
}

/// Adds the tick's census to the contract windows.
pub fn record_tick(world: &mut World, windows: &mut contract::ContractRecorder, time_ms: f32) {
    let census = world
        .get_resource::<sim::TickCensus>()
        .copied()
        .unwrap_or_default();
    let contacts = world
        .get_resource::<regia_physics::PhysicsWorld>()
        .map_or(0, |p| p.stats().contact_pairs);
    windows.push(time_ms, census, contacts);
}

/// Closes a contract window at absolute tick `tick` with the state hash and body count.
pub fn end_window(world: &mut World, windows: &mut contract::ContractRecorder, tick: usize) {
    let bodies = world
        .get_resource::<regia_physics::PhysicsWorld>()
        .map_or(0, |p| p.stats().bodies);
    windows.end_window(tick as u64, sim::state_hash(world), bodies);
}

mod queries;

#[cfg(test)]
mod det_thread_hash {
    use super::*;
    use regia_app::ScheduleExecutorSetting;

    const TICKS: usize = 16;

    fn config(workers: Workers) -> ArmyConfig {
        ArmyConfig {
            mode: Mode::Headless,
            units: 24,
            lua_vms: 0,
            clients: 0,
            ticks: TICKS,
            warmup: 0,
            workers,
            contract: false,
            interest: false,
            ..ArmyConfig::default()
        }
    }

    fn digests(workers: Workers) -> Result<(Vec<u64>, String), String> {
        let mut app = headless_app(&config(workers))?;
        app.finish_plugins();
        let mut hashes = Vec::with_capacity(TICKS);
        for _ in 0..TICKS {
            app.update();
            drain_audio(app.world_mut());
            hashes.push(sim::state_hash(app.world_mut()));
        }
        let rejected = app
            .world()
            .resource::<ScheduleExecutorSetting>()
            .deterministic_rejections();
        Ok((hashes, format!("{rejected:?}")))
    }

    #[test]
    fn sim_hash_matches_at_thread_counts() {
        let (reference, _) = digests(Workers::Serial).expect("serial run");
        for threads in [1usize, 2, 4, 8] {
            let (hashes, rejected) = digests(Workers::Deterministic(threads)).expect("det run");
            assert_eq!(
                hashes, reference,
                "army_bench det:{threads} diverged; rejections: {rejected}"
            );
        }
    }
}
