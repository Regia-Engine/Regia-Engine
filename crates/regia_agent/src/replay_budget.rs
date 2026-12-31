// SPDX-License-Identifier: MPL-2.0
//! `play.replay_budget` (ADR-16866): replays a recorded input file in the running game, measures
//! every replayed frame and judges the times by the project's frame-time budget
//! ([`regia_framework::perf_budget`]).
//!
//! The session advances once a frame in `First`, where everything it reads describes the frame that
//! just ended: [`FramePhases`] is published at the end of `App::update`, the profiler closes its
//! frame in `Last`, and the renderer's frame index has moved past the frame's own render.
//!
//! - **CPU time** is the frame's phases without the frame cap's wait and the event loop's sleep,
//!   minus the time blocked in the swapchain (acquire and present).
//! - **GPU time** is the renderer's timestamp sample whose frame id falls in the range of renderer
//!   frames the replayed frame drew. Samples arrive some frames late, so the session keeps running
//!   for [`DRAIN_FRAMES`] after the last step.
//! - Every frame advances the clock by exactly one fixed step, so a slow frame never folds two
//!   recorded steps into one and frame n is step n on every machine.
//!
//! A recording with a world snapshot at tick 0 plays through [`DemoDriver`], which restores the
//! world and compares its state hash at every keyframe; a difference ends the run as
//! `replay_desync` whatever the frame times are. A recording of inputs alone plays through
//! [`InputRecorder`] from the world's current state, and the report says `hashes_checked: false`.

use std::time::Duration;

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use regia_app::{FramePhases, Phase, TimeUpdateStrategy};
use regia_framework::demo::DemoRecording;
use regia_framework::demo_world::{DemoDriver, DemoMode, DemoRequest};
use regia_framework::input_recording::{InputRecorder, RecorderMode};
use regia_framework::perf_budget::{
    self, BudgetReport, FrameSample, PerfBudget, PerfBudgetError, RunInfo, SpanTime, TOP_SPANS, TimeSource,
};
use regia_render::headless_draw::HeadlessViewDraw;
use regia_render::{HeadlessRender, RenderSettings, RuntimeRenderer};
use serde_json::{Value, json};

use crate::hitch::{renderer_timings, set_runtime_gpu_timing};
use crate::protocol::{self, Response, RpcError};

/// Frames the session keeps running after the last step, for GPU samples still in flight.
const DRAIN_FRAMES: u32 = 8;

/// Frames in a row without a recorded step before the run is given up: the game is paused, or
/// something else stopped the playback.
const STALL_FRAMES: u32 = 600;

/// The frame span itself: always the longest, and says nothing about where the time went.
const FRAME_SPAN: &str = "frame";

/// A headless view draw's width, height and overlay; `None` when it is stopped.
type DrawState = Option<(u32, u32, bool)>;

/// Where a running session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The settings are applied; playback starts at the next `First`.
    Armed,
    /// The demo driver has the recording and restores the world at the end of this frame.
    Loading,
    /// Recorded steps are playing.
    Playing,
    /// Every step has played; this many more frames wait for GPU samples.
    Draining(u32),
}

/// What the run changed, put back when it ends.
struct Restore {
    /// The clock's advance rule.
    strategy: Option<TimeUpdateStrategy>,
    /// The render settings, when the budget named a preset.
    settings: Option<Box<RenderSettings>>,
    /// GPU timestamps were off before the run.
    gpu_timing_was_off: bool,
    /// The headless view draw before the run (`Some(None)`: it was stopped), when the run set it.
    draw: Option<DrawState>,
}

/// One running replay.
struct Session {
    budget: PerfBudget,
    /// The recording, until playback takes it.
    demo: Option<Box<DemoRecording>>,
    /// Plays through the demo driver, with its hash checks.
    hashed: bool,
    steps: usize,
    tick_rate_hz: f64,
    stage: Stage,
    /// Steps played when the last frame ended.
    cursor: usize,
    /// Frames in a row that played no step.
    idle_frames: u32,
    samples: Vec<FrameSample>,
    /// The renderer frame ids of each sample: after the first, up to and including the second.
    rendered: Vec<(u64, u64)>,
    /// The renderer's frame index when the last frame ended.
    frame_index: Option<u64>,
    gpu_sample_id: u64,
    wait_seq: u64,
    restore: Restore,
    id: Value,
    reply: Sender<Response>,
}

/// The running `play.replay_budget`, advanced once per frame in `First` by the agent plugin.
#[derive(Resource, Default)]
pub struct ReplayBudgetSessions {
    running: Option<Box<Session>>,
}

fn opt_str<'a>(params: &'a Value, name: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a string"))),
    }
}

fn budget_invalid(error: &PerfBudgetError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        "budget_invalid",
        format!("play.replay_budget: {error}"),
        "a budget names a replay and at least one of p95_ms, p99_ms and max_ms (docs/formats/regia-toml-perf-budget.md)",
    )
}

fn unplayable(why: impl std::fmt::Display, hint: &str) -> RpcError {
    RpcError::new(
        protocol::INVALID_REQUEST,
        "replay_unplayable",
        format!("play.replay_budget: {why}"),
        hint,
    )
}

fn busy(why: &str) -> RpcError {
    RpcError::new(
        protocol::INVALID_REQUEST,
        "F0017",
        format!("play.replay_budget: {why}"),
        "wait for it to end, then ask again",
    )
}

/// The budget of a request: the `budget` object, else the project's `[perf_budget]` table, else no
/// limits (the run only measures). `replay` replaces the budget's own replay.
fn request_budget(world: &World, params: &Value) -> Result<PerfBudget, RpcError> {
    let replay = opt_str(params, "replay")?;
    let declared = match params.get("budget") {
        None | Some(Value::Null) => {
            PerfBudget::load(&crate::req_path::project_root(world)).map_err(|e| budget_invalid(&e))?
        }
        Some(value) => Some(PerfBudget::from_json(value.clone(), replay).map_err(|e| budget_invalid(&e))?),
    };
    match (declared, replay) {
        (Some(budget), None) => Ok(budget),
        (Some(budget), Some(replay)) => Ok(PerfBudget {
            replay: replay.to_owned(),
            ..budget
        }),
        (None, Some(replay)) => Ok(PerfBudget {
            replay: replay.to_owned(),
            ..PerfBudget::default()
        }),
        (None, None) => Err(RpcError::invalid_params(
            "`replay` is required: the project's Regia.toml has no [perf_budget] table",
        )),
    }
}

/// Loads the budget's replay from the project.
fn load_replay(world: &World, rel: &str) -> Result<DemoRecording, RpcError> {
    let path = crate::req_path::project_file(world, "replay", rel).map_err(|error| {
        if error.code == protocol::NOT_FOUND {
            RpcError::new(
                protocol::NOT_FOUND,
                "replay_not_found",
                format!("play.replay_budget: no replay file {rel}"),
                "the path is relative to the project folder; demo.record_start and demo.record_stop make one",
            )
        } else {
            error
        }
    })?;
    DemoRecording::load_any(&path).map_err(|error| {
        unplayable(
            format!("{rel}: {error}"),
            "the file must be a complete .regiademo or .frec recording (demo.inspect reads it)",
        )
    })
}

/// `play.replay_budget`: checks the request, prepares the game and arms the session. The reply
/// comes when the replay has ended.
pub(crate) fn start(
    world: &mut World,
    params: &Value,
    id: Value,
    reply: Sender<Response>,
) -> Result<(), RpcError> {
    if world
        .get_resource::<ReplayBudgetSessions>()
        .is_some_and(|sessions| sessions.running.is_some())
    {
        return Err(busy("a replay is already being measured"));
    }
    let budget = request_budget(world, params)?;
    let demo = load_replay(world, &budget.replay)?;
    let Some(recorder) = world.get_resource::<InputRecorder>() else {
        return Err(unplayable(
            "this game has no input recorder",
            "add regia_framework::input_recording::InputRecordingPlugin (or DemoWorldPlugin) to the app",
        ));
    };
    if recorder.mode == RecorderMode::Recording {
        return Err(busy("the game is recording its input"));
    }
    let steps = demo.steps.len();
    if steps <= budget.warmup_frames as usize {
        return Err(unplayable(
            PerfBudgetError::TooShort {
                frames: steps,
                warmup: budget.warmup_frames,
            },
            "record a longer replay, or lower warmup_frames",
        ));
    }
    let fixed = world.get_resource_or_insert_with(FixedTime::default);
    let (tick_rate_hz, step) = (fixed.hz, fixed.step());
    let recorded_hz = f64::from(demo.header.tick_rate_hz);
    if (tick_rate_hz - recorded_hz).abs() > 1e-6 {
        return Err(unplayable(
            format!(
                "the replay was recorded at {recorded_hz} steps per second, the game runs {tick_rate_hz}"
            ),
            "record the replay again at the game's fixed rate",
        ));
    }
    let hashed = world.contains_resource::<DemoDriver>()
        && demo
            .keyframes
            .iter()
            .any(|key| key.tick == 0 && key.has_snapshot());

    // Both of these can refuse, so they come before the clock changes.
    let settings = match &budget.settings {
        None => None,
        Some(preset) => {
            let before = world.get_resource::<RenderSettings>().cloned().map(Box::new);
            crate::render_profile::set(world, &json!({ "preset": preset }))?;
            before
        }
    };
    let draw = match start_draw(world, budget.resolution) {
        Ok(draw) => draw,
        Err(error) => {
            if let Some(settings) = settings {
                world.insert_resource(*settings);
            }
            return Err(error);
        }
    };
    let strategy = world.get_resource::<TimeUpdateStrategy>().copied();
    world.insert_resource(TimeUpdateStrategy::ManualDuration(step));
    let restore = Restore {
        strategy,
        settings,
        gpu_timing_was_off: set_runtime_gpu_timing(world, true) == Some(false),
        draw,
    };
    let gpu_sample_id = renderer_timings(world).1.sample_id;
    let session = Session {
        budget,
        demo: Some(Box::new(demo)),
        hashed,
        steps,
        tick_rate_hz,
        stage: Stage::Armed,
        cursor: 0,
        idle_frames: 0,
        samples: Vec::with_capacity(steps),
        rendered: Vec::with_capacity(steps),
        frame_index: None,
        gpu_sample_id,
        wait_seq: regia_render::frame_waits().seq,
        restore,
        id,
        reply,
    };
    world
        .get_resource_or_insert_with(ReplayBudgetSessions::default)
        .running = Some(Box::new(session));
    Ok(())
}

/// Draws the views offscreen at the budget's size when the renderer has no window. Returns the
/// draw's earlier state, `None` when the run leaves it alone.
fn start_draw(world: &mut World, [width, height]: [u32; 2]) -> Result<Option<DrawState>, RpcError> {
    if !world.get_resource::<HeadlessRender>().is_some_and(|h| h.0)
        || !world.contains_resource::<RuntimeRenderer>()
        || !world.contains_resource::<regia_render::RenderDevice>()
    {
        return Ok(None);
    }
    let before = world
        .get_resource::<HeadlessViewDraw>()
        .and_then(|draw| draw.size().map(|(w, h)| (w, h, draw.overlay())));
    crate::headless_draw::headless_draw(world, &json!({ "on": true, "width": width, "height": height }))?;
    Ok(Some(before))
}

/// `First`: measures the frame that just ended and moves the running replay on.
pub fn advance_replay_budget(world: &mut World) {
    let Some(mut session) = world
        .get_resource_mut::<ReplayBudgetSessions>()
        .and_then(|mut sessions| sessions.running.take())
    else {
        return;
    };
    let _span = tracing::debug_span!("replay_budget_frame").entered();
    if crate::server::take_abandoned(&session.reply) {
        tracing::warn!(
            target: "regia_agent",
            "play.replay_budget: the caller stopped waiting; the replay ends without a report"
        );
        restore(world, &session);
        return;
    }
    match session.advance(world) {
        Ok(None) => {
            if let Some(mut sessions) = world.get_resource_mut::<ReplayBudgetSessions>() {
                sessions.running = Some(session);
            }
        }
        Ok(Some(report)) => {
            restore(world, &session);
            let response = match verdict(&report) {
                Ok(body) => Response::ok(session.id.clone(), body),
                Err(error) => Response::err(session.id.clone(), error),
            };
            let _ = session.reply.send(response);
        }
        Err(error) => {
            restore(world, &session);
            let _ = session.reply.send(Response::err(session.id.clone(), error));
        }
    }
}

/// The report as the method's result, or as the data of `budget_exceeded`.
fn verdict(report: &BudgetReport) -> Result<Value, RpcError> {
    let body = serde_json::to_value(report).map_err(|e| RpcError::internal(e.to_string()))?;
    if report.passed {
        return Ok(body);
    }
    let over: Vec<String> = report
        .exceeded
        .iter()
        .map(|e| format!("{} {:.3} over {:.3}", e.limit, e.measured_ms, e.budget_ms))
        .collect();
    let mut error = RpcError::new(
        protocol::INVALID_REQUEST,
        "budget_exceeded",
        format!("play.replay_budget: frame times over budget: {}", over.join(", ")),
        "data.report has the statistics and the worst frames with their top spans",
    );
    if let Some(Value::Object(data)) = &mut error.data {
        data.insert("report".to_owned(), body);
    }
    Err(error)
}

/// Puts back what the run changed and stops the playback.
fn restore(world: &mut World, session: &Session) {
    if session.hashed {
        if let Some(mut driver) = world.get_resource_mut::<DemoDriver>() {
            driver.request(DemoRequest::Unload);
        }
    } else if let Some(mut recorder) = world.get_resource_mut::<InputRecorder>() {
        recorder.stop();
    }
    match session.restore.strategy {
        Some(strategy) => world.insert_resource(strategy),
        None => {
            world.remove_resource::<TimeUpdateStrategy>();
        }
    }
    if let Some(settings) = &session.restore.settings {
        world.insert_resource((**settings).clone());
    }
    if session.restore.gpu_timing_was_off {
        let _ = set_runtime_gpu_timing(world, false);
    }
    if let Some(before) = session.restore.draw
        && let Some(mut draw) = world.get_resource_mut::<HeadlessViewDraw>()
    {
        let restarted = before.is_some_and(|(w, h, overlay)| draw.start(w, h, overlay).is_ok());
        if !restarted {
            draw.stop();
        }
    }
}

/// Milliseconds rounded to the report's 0.001 ms, so the verdict compares the numbers it prints.
fn report_ms(ms: f32) -> f64 {
    (f64::from(ms) * 1000.0).round() / 1000.0
}

fn span_ms(time: Duration) -> f64 {
    (time.as_secs_f64() * 1_000_000.0).round() / 1000.0
}

impl Session {
    /// One frame: `Some` with the report once the replay and its last GPU samples are in.
    fn advance(&mut self, world: &mut World) -> Result<Option<BudgetReport>, RpcError> {
        // A map load can replace the renderer, and a new one starts with the timer off.
        let gpu_timing = set_runtime_gpu_timing(world, true).is_some();
        if self.hashed
            && let Some(tick) = world
                .get_resource::<DemoDriver>()
                .and_then(DemoDriver::diverged_at)
            && self.stage != Stage::Armed
            && !self.pending(world)
        {
            return Err(desync(world, tick));
        }
        match self.stage {
            Stage::Armed => {
                self.begin(world)?;
                self.mark_frame(world);
            }
            Stage::Loading => {
                self.mark_frame(world);
                if !self.pending(world) {
                    self.check_loaded(world)?;
                    self.stage = Stage::Playing;
                }
            }
            Stage::Playing => {
                self.note_frame(world);
                self.attach_gpu(world);
                if self.cursor >= self.steps {
                    self.stage = Stage::Draining(if gpu_timing { DRAIN_FRAMES } else { 0 });
                } else if self.stopped(world) || self.idle_frames >= STALL_FRAMES {
                    return Err(self.stalled());
                }
            }
            Stage::Draining(_) => self.attach_gpu(world),
        }
        match self.stage {
            Stage::Draining(0) => self.report(world).map(Some),
            Stage::Draining(left) => {
                self.stage = Stage::Draining(left - 1);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Whether the driver still has requests to apply.
    fn pending(&self, world: &World) -> bool {
        self.hashed
            && world
                .get_resource::<DemoDriver>()
                .is_some_and(|driver| driver.pending() > 0)
    }

    /// Hands the recording to the player. The driver restores the world at the end of this frame;
    /// inputs alone play from this frame's fixed step on.
    fn begin(&mut self, world: &mut World) -> Result<(), RpcError> {
        let Some(demo) = self.demo.take() else {
            return Err(RpcError::internal("play.replay_budget: the recording is gone"));
        };
        if self.hashed {
            let mut driver = world
                .get_resource_mut::<DemoDriver>()
                .ok_or_else(|| RpcError::internal("play.replay_budget: the demo driver is gone"))?;
            // Unloading first leaves the driver idle when it then refuses the recording.
            driver.request(DemoRequest::Unload);
            driver.request(DemoRequest::Play(demo));
            self.stage = Stage::Loading;
        } else {
            let mut recorder = world
                .get_resource_mut::<InputRecorder>()
                .ok_or_else(|| RpcError::internal("play.replay_budget: the input recorder is gone"))?;
            recorder.play(demo.to_input_recording());
            self.stage = Stage::Playing;
        }
        Ok(())
    }

    fn check_loaded(&self, world: &World) -> Result<(), RpcError> {
        let Some(driver) = world.get_resource::<DemoDriver>() else {
            return Err(RpcError::internal("play.replay_budget: the demo driver is gone"));
        };
        if driver.mode() == DemoMode::Playing {
            return Ok(());
        }
        let why = driver.last_error().map_or_else(
            || "the demo driver did not start".to_owned(),
            |(code, message)| format!("{code}: {message}"),
        );
        Err(unplayable(
            why,
            "load the level the replay was recorded in, then ask again (demo.inspect names it)",
        ))
    }

    /// Whether something else stopped the playback before its last step.
    fn stopped(&self, world: &World) -> bool {
        world
            .get_resource::<InputRecorder>()
            .is_none_or(|recorder| recorder.mode != RecorderMode::Playing)
    }

    fn stalled(&self) -> RpcError {
        RpcError::new(
            protocol::INVALID_REQUEST,
            "replay_stalled",
            format!(
                "play.replay_budget: playback stopped after {} of {} steps",
                self.cursor, self.steps
            ),
            "the game paused or stopped the recorder; replay a stretch without a pause or a level change",
        )
    }

    /// Moves the renderer's frame index on without counting the frame; returns the ids it drew.
    fn mark_frame(&mut self, world: &World) -> Option<(u64, u64)> {
        // The phases and waits of an uncounted frame are not the next one's.
        self.wait_seq = regia_render::frame_waits().seq;
        let now = world
            .get_resource::<RuntimeRenderer>()
            .map(|renderer| renderer.0.frame_index());
        let before = std::mem::replace(&mut self.frame_index, now);
        // A replaced renderer counts from zero again: that frame has no usable range.
        before.zip(now).filter(|(before, now)| now > before)
    }

    /// Adds the frame that just ended when it played a step.
    fn note_frame(&mut self, world: &World) {
        let waits = regia_render::frame_waits();
        let blocked_ms = if waits.seq == self.wait_seq {
            0.0
        } else {
            waits.acquire_ms + waits.present_ms
        };
        let rendered = self.mark_frame(world);
        let cursor = world
            .get_resource::<InputRecorder>()
            .map_or(self.cursor, |recorder| recorder.cursor);
        if cursor <= self.cursor {
            self.idle_frames += 1;
            return;
        }
        self.cursor = cursor;
        self.idle_frames = 0;
        let cpu_ms = world.get_resource::<FramePhases>().map_or(0.0, |phases| {
            phases.total_ms() - phases.get(Phase::Pacing) - phases.get(Phase::EventWait) - blocked_ms
        });
        self.samples.push(FrameSample {
            frame: u32::try_from(cursor - 1).unwrap_or(u32::MAX),
            cpu_ms: report_ms(cpu_ms.max(0.0)),
            gpu_ms: None,
            spans: cpu_spans(world),
        });
        self.rendered.push(rendered.unwrap_or((0, 0)));
    }

    /// Gives a newly published GPU sample to the replayed frame that drew it.
    fn attach_gpu(&mut self, world: &World) {
        let (_, gpu) = renderer_timings(world);
        if gpu.sample_id == self.gpu_sample_id {
            return;
        }
        self.gpu_sample_id = gpu.sample_id;
        let Some(id) = gpu.frame_id else {
            return;
        };
        // Samples are a few frames old, so the search starts at the newest frame.
        let Some(at) = self
            .rendered
            .iter()
            .rposition(|&(before, last)| before < id && id <= last)
        else {
            return;
        };
        let (sample, ms) = (&mut self.samples[at], report_ms(gpu.frame_ms));
        // A frame that rendered more than once keeps its dearest render.
        if ms <= 0.0 || sample.gpu_ms.is_some_and(|kept| kept >= ms) {
            return;
        }
        sample.gpu_ms = Some(ms);
        sample.spans.retain(|span| span.source == TimeSource::Cpu);
        let mut passes = gpu.node_passes();
        passes.sort_by(|a, b| b.ms.total_cmp(&a.ms));
        sample
            .spans
            .extend(passes.iter().take(TOP_SPANS).map(|pass| SpanTime {
                name: pass.pass,
                ms: report_ms(pass.ms),
                source: TimeSource::Gpu,
            }));
    }

    fn report(&self, world: &mut World) -> Result<BudgetReport, RpcError> {
        let adapter = regia_framework::auto_quality::current_adapter(world);
        let headless = world.get_resource::<HeadlessRender>().is_none_or(|h| h.0)
            || !world.contains_resource::<RuntimeRenderer>();
        let resolution = match world
            .get_resource::<HeadlessViewDraw>()
            .and_then(HeadlessViewDraw::size)
        {
            Some((width, height)) => Some([width, height]),
            None if headless => None,
            None => crate::camera_raycast::window_size(world).map(|(w, h)| [w as u32, h as u32]),
        };
        let run = RunInfo {
            adapter: adapter.as_ref().map(|a| a.name.clone()),
            backend: adapter.map(|a| a.backend),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            },
            headless,
            resolution,
            tick_rate_hz: self.tick_rate_hz,
            hashes_checked: self.hashed,
        };
        perf_budget::evaluate(&self.budget, &self.samples, run)
            .map_err(|e| unplayable(e, "record a longer replay, or lower warmup_frames"))
    }
}

/// The frame thread's most expensive spans of the last closed profiler frame.
fn cpu_spans(world: &World) -> Vec<SpanTime> {
    let Some(profiler) = world.get_resource::<regia_telemetry::SpanProfiler>() else {
        return Vec::new();
    };
    let (frame_thread, _) = profiler.0.last_frame_split();
    frame_thread
        .into_iter()
        .filter(|(name, _)| *name != FRAME_SPAN)
        .take(TOP_SPANS)
        .map(|(name, time)| SpanTime {
            name,
            ms: span_ms(time),
            source: TimeSource::Cpu,
        })
        .collect()
}

fn desync(world: &World, tick: u64) -> RpcError {
    let why = world
        .get_resource::<DemoDriver>()
        .and_then(DemoDriver::last_error)
        .map_or_else(String::new, |(_, message)| format!(": {message}"));
    let mut error = RpcError::new(
        protocol::INVALID_REQUEST,
        "replay_desync",
        format!("play.replay_budget: the world differs from the recording at tick {tick}{why}"),
        "the game no longer plays this recording the same way; find the change with demo.play and demo.status, or record again",
    );
    if let Some(Value::Object(data)) = &mut error.data {
        data.insert("tick".to_owned(), json!(tick));
    }
    error
}

#[cfg(test)]
mod tests;
