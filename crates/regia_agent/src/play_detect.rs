// SPDX-License-Identifier: MPL-2.0
//! Playtest detectors and one replay evidence frame (spec 41 §§ 14.1, 14.3 and 14.4, ADR-16403).
//!
//! `playtest.detect` and `playtest.findings` arm the detectors in
//! [`regia_framework::play_detect::PlayDetect`]. [`sample_fixed`] reads the world once per fixed
//! step while a detector is armed. `demo.screenshot_at` seeks a playing demo and saves one
//! framebuffer PNG with the tick in a `tEXt` chunk. The player driver is a later caller of
//! [`regia_framework::play_detect::KeyTrackWriter`] and [`PlayDetect::set_recording`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use regia_framework::play_detect::{
    AudioObs, DetectError, DetectKind, DetectParams, Finding, FindingSubject, Observation, PlayDetect,
    ScriptFault, is_script_log_fault,
};
use regia_framework::tags::TagContainer;
use regia_platform::PrimaryWindow;
use regia_render::ScreenshotRequests;
use regia_scene::Transform;
use serde_json::{Map, Value, json};

use crate::protocol::{self, Response, RpcError};
use crate::seeing::Outcome;

/// Emitters whose Play was requested while `silent_audio` is armed, oldest first.
const HEARD_CAP: usize = 256;

/// Log lines read on one fixed step. A longer page continues on the next step.
const LOG_PAGE: usize = 64;

/// Sampler bookkeeping that is not part of the detector engine.
#[derive(Resource, Default)]
pub(crate) struct SamplerState {
    /// `true` after the log cursor has skipped lines from before this arm.
    log_primed: bool,
    /// Entity bits of play requests to keep measuring after the request step.
    heard: VecDeque<u64>,
}

/// Screenshot paths the capture callback has finished writing.
#[derive(Resource)]
pub(crate) struct ShotInbox {
    ready: Arc<Mutex<Vec<(u64, String)>>>,
}

impl Default for ShotInbox {
    fn default() -> Self {
        Self {
            ready: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

/// Registers the detector resource and the fixed-step sampler. The sampler returns immediately
/// while nothing is armed.
pub(crate) fn install(app: &mut App) {
    app.init_resource::<PlayDetect>()
        .init_resource::<SamplerState>()
        .init_resource::<ShotInbox>()
        .add_systems(FixedUpdate, sample_fixed.after(regia_input::InputSet::Evaluation));
}

/// `playtest.detect`: arms `enable`, or disarms when `enable` is empty.
pub(crate) fn detect(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let names = enable_names(params)?;
    let knobs = detect_params(params)?;
    let mut detect = play_detect_mut(world);
    detect.set_enabled(&names, knobs).map_err(detect_error)?;
    let enabled: Vec<&str> = detect.kinds().iter().map(|kind| kind.as_str()).collect();
    let armed = detect.is_armed();
    Ok(json!({ "enabled": enabled, "armed": armed }))
}

/// `playtest.findings`: findings with `seq` greater than `since_seq`.
pub(crate) fn findings(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let since = crate::params::opt_u64(params, "since_seq")?.unwrap_or(0);
    attach_ready(world);
    let detect = play_detect_mut(world);
    let rows: Vec<Value> = detect.findings_since(since).iter().map(finding_json).collect();
    let next_seq = detect.next_seq();
    Ok(json!({ "findings": rows, "next_seq": next_seq }))
}

/// `demo.screenshot_at`: checks the tick, seeks, and saves one framebuffer PNG.
///
/// `width`, `height` and `camera` are checked and echoed. The capture is the primary window
/// framebuffer, which has no size of its own and does not retarget the view (ADR-16403).
pub(crate) fn screenshot_at(
    world: &mut World,
    params: &Value,
    id: Value,
    reply: Sender<Response>,
) -> Outcome {
    let tick = match tick_param(params) {
        Ok(tick) => tick,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let camera = match camera_param(params) {
        Ok(camera) => camera,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let width = match size_param(params, "width") {
        Ok(width) => width,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let height = match size_param(params, "height") {
        Ok(height) => height,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let plan = match seek_plan(world, tick) {
        Ok(plan) => plan,
        Err(error) => return Outcome::Done(Err(error)),
    };
    if world.get_resource::<ScreenshotRequests>().is_none() {
        return Outcome::Done(Err(no_renderer()));
    }
    if let Err(error) = queue_seek(world, tick) {
        return Outcome::Done(Err(error));
    }
    let window = primary_window(world);
    let Some(mut requests) = world.get_resource_mut::<ScreenshotRequests>() else {
        return Outcome::Done(Err(no_renderer()));
    };
    let seek_ms = plan.seek_ms;
    let keyframe_tick = plan.keyframe_tick;
    let steps = plan.steps_to_replay;
    requests.request_within(
        window,
        regia_render::ScreenshotOptions::default(),
        crate::seeing::capture_limit(params),
        Box::new(move |result| {
            if crate::server::take_abandoned(&reply) {
                return;
            }
            let response = match result {
                Ok(image) => match crate::image::png_bytes(&image) {
                    Ok(png) => {
                        let png = insert_png_tick(&png, tick);
                        let path = evidence_path(tick);
                        match write_atomic(&path, &png) {
                            Ok(()) => Response::ok(
                                id,
                                json!({
                                    "path": path.display().to_string(),
                                    "tick": tick,
                                    "seek_ms": seek_ms,
                                    "keyframe_tick": keyframe_tick,
                                    "steps_to_replay": steps,
                                    "camera": camera,
                                    "width": width,
                                    "height": height,
                                }),
                            ),
                            Err(error) => {
                                Response::err(id, RpcError::internal(format!("screenshot file: {error}")))
                            }
                        }
                    }
                    Err(error) => {
                        Response::err(id, RpcError::internal(format!("screenshot encode: {error}")))
                    }
                },
                Err(error) => {
                    let other = RpcError::internal(format!("screenshot failed: {error}"));
                    Response::err(id, crate::seeing::capture_error(&error, other))
                }
            };
            let _ = reply.send(response);
        }),
    );
    Outcome::Deferred
}

/// Fixed step: one observation, then the detector engine. Idle while disarmed.
pub fn sample_fixed(world: &mut World) {
    let _span = tracing::debug_span!("play_detect_sample").entered();
    let armed = world
        .get_resource::<PlayDetect>()
        .is_some_and(|detect| detect.is_armed());
    if !armed {
        if let Some(mut state) = world.get_resource_mut::<SamplerState>() {
            state.log_primed = false;
            state.heard.clear();
        }
        return;
    }
    attach_ready(world);
    if world.get_resource::<SamplerState>().is_none() {
        world.insert_resource(SamplerState::default());
    }
    if world.get_resource::<ShotInbox>().is_none() {
        world.insert_resource(ShotInbox::default());
    }

    let watches_script = world
        .get_resource::<PlayDetect>()
        .is_some_and(|detect| detect.watches_script());
    let silent = world
        .get_resource::<PlayDetect>()
        .is_some_and(|detect| detect.kinds().contains(&DetectKind::SilentAudio));
    if watches_script {
        let primed = world
            .get_resource::<SamplerState>()
            .is_some_and(|state| state.log_primed);
        if !primed {
            // Skip log lines from before this arm. `since: None` reports the ring's next sequence.
            let page = regia_core::log::ring::page(&regia_core::log::ring::LogQuery {
                since: None,
                limit: Some(0),
                ..Default::default()
            });
            world.resource_mut::<PlayDetect>().set_log_cursor(page.next);
            world.resource_mut::<SamplerState>().log_primed = true;
        }
    } else if let Some(mut state) = world.get_resource_mut::<SamplerState>() {
        state.log_primed = false;
    }
    if !silent && let Some(mut state) = world.get_resource_mut::<SamplerState>() {
        state.heard.clear();
    }
    let (params, kinds, effects, tick, metric_note) = {
        let mut detect = play_detect_mut(world);
        let params = detect.params().clone();
        let kinds = detect.kinds();
        let effects = detect.take_effects();
        let tick = detect.next_tick();
        let metric_note = detect.metric_note().map(str::to_string);
        (params, kinds, effects, tick, metric_note)
    };

    let script_faults = if kinds.contains(&DetectKind::ScriptError) {
        read_log_faults(world)
    } else {
        Vec::new()
    };
    let frame = world.get_resource::<Time>().map_or(0, Time::frame_count);
    let triggered = triggered_bound_actions(world);
    let player = player_entity(world);
    let transform = player
        .map(|entity| transform_bits(world.get::<Transform>(entity)))
        .unwrap_or([0.0; 10]);
    let velocity = player
        .and_then(|entity| {
            world
                .get::<regia_physics::Velocity>(entity)
                .map(|velocity| [velocity.linear.x, velocity.linear.y, velocity.linear.z])
                .or_else(|| {
                    world
                        .get::<regia_framework::character::CharacterState>(entity)
                        .map(|state| [state.velocity.x, state.velocity.y, state.velocity.z])
                })
        })
        .unwrap_or([0.0; 3]);
    let anim_state = player
        .and_then(|entity| world.get::<regia_animation::Animator>(entity))
        .and_then(|animator| animator.current_state())
        .unwrap_or_default();
    let ui_focus = world
        .get_resource::<regia_ui::focus::FocusState>()
        .and_then(|focus| focus.focused)
        .map(|entity| entity.to_bits().to_string())
        .unwrap_or_default();
    let open_screens = world
        .get_resource::<regia_ui::ScreenStack>()
        .map(|stack| stack.ids())
        .unwrap_or_default();
    let level_name = world
        .get_resource::<regia_scene::level::LevelManager>()
        .and_then(|levels| levels.current())
        .map(|id| id.to_string())
        .unwrap_or_default();
    let watch_digest = watch_digest(world, &params.watch);
    let custom_metric = if params.metric.is_some() {
        metric_note
    } else {
        None
    };
    let audio = if kinds.contains(&DetectKind::SilentAudio) {
        audio_rows(world, &params.expect_audio)
    } else {
        Vec::new()
    };

    let observation = Observation {
        frame,
        tick,
        triggered_actions: triggered,
        transform,
        velocity,
        anim_state,
        ui_focus,
        open_screens,
        level_name,
        custom_metric,
        watch_digest,
        effects,
        script_faults,
        audio,
        track_offset_ms: None,
    };
    let fresh = {
        let mut detect = play_detect_mut(world);
        detect.step(&observation)
    };
    queue_finding_shots(world, &fresh);
}

/// Inserts a PNG `tEXt` chunk, keyword `tick`, immediately before `IEND`.
///
/// Bytes that are not a PNG, or a PNG with no `IEND`, are returned unchanged.
#[must_use]
pub(crate) fn insert_png_tick(png: &[u8], tick: u64) -> Vec<u8> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if png.len() < SIG.len() || &png[..SIG.len()] != SIG {
        return png.to_vec();
    }
    let text = tick.to_string();
    let mut payload = Vec::with_capacity(4 + 1 + text.len());
    payload.extend_from_slice(b"tick");
    payload.push(0);
    payload.extend_from_slice(text.as_bytes());
    let mut chunk = Vec::with_capacity(12 + payload.len());
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    chunk.extend_from_slice(&len.to_be_bytes());
    chunk.extend_from_slice(b"tEXt");
    chunk.extend_from_slice(&payload);
    let crc = crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());

    let mut index = SIG.len();
    while index + 8 <= png.len() {
        let Some(len_bytes) = png.get(index..index + 4) else {
            break;
        };
        let Ok(len_bytes) = <[u8; 4]>::try_from(len_bytes) else {
            break;
        };
        let data_len = u32::from_be_bytes(len_bytes) as usize;
        let Some(kind) = png.get(index + 4..index + 8) else {
            break;
        };
        let next = index.saturating_add(12).saturating_add(data_len);
        if next > png.len() {
            break;
        }
        if kind == b"IEND" {
            let mut out = Vec::with_capacity(png.len() + chunk.len());
            out.extend_from_slice(&png[..index]);
            out.extend_from_slice(&chunk);
            out.extend_from_slice(&png[index..]);
            return out;
        }
        index = next;
    }
    png.to_vec()
}

/// `tick * 1000 / tick_rate_hz`, or 0 when the rate is 0.
#[must_use]
pub(crate) fn seek_ms(tick: u64, tick_rate_hz: u32) -> u64 {
    if tick_rate_hz == 0 {
        0
    } else {
        tick.saturating_mul(1000) / u64::from(tick_rate_hz)
    }
}

struct SeekPlan {
    seek_ms: u64,
    keyframe_tick: u64,
    steps_to_replay: u64,
}

fn play_detect_mut(world: &mut World) -> Mut<'_, PlayDetect> {
    if world.get_resource::<PlayDetect>().is_none() {
        world.insert_resource(PlayDetect::default());
    }
    world.resource_mut::<PlayDetect>()
}

fn enable_names(params: &Value) -> Result<Vec<&str>, RpcError> {
    let Some(list) = crate::params::opt_array(params, "enable")? else {
        return Err(RpcError::invalid_params("`enable` is required"));
    };
    let mut names = Vec::with_capacity(list.len());
    for item in list {
        let Some(name) = item.as_str() else {
            return Err(RpcError::wrong_type("enable", "an array of strings"));
        };
        names.push(name);
    }
    Ok(names)
}

fn detect_params(params: &Value) -> Result<DetectParams, RpcError> {
    let Some(object) = crate::params::opt_object(params, "params")? else {
        return Ok(DetectParams::default());
    };
    let mut knobs = DetectParams::default();
    if let Some(value) = u32_field(object, "window_frames")? {
        knobs.window_frames = value;
    }
    if let Some(value) = u32_field(object, "input_frames")? {
        knobs.input_frames = value;
    }
    if let Some(value) = u32_field(object, "stall_frames")? {
        knobs.stall_frames = value;
    }
    if let Some(value) = crate::params::opt_f64(object, "min_db")? {
        if !value.is_finite() {
            return Err(RpcError::invalid_params("`min_db` must be a finite number"));
        }
        knobs.min_db = value as f32;
    }
    if let Some(list) = string_list(object, "ignore_actions")? {
        knobs.ignore_actions = list;
    }
    if let Some(list) = string_list(object, "watch")? {
        knobs.watch = list;
    }
    if let Some(list) = string_list(object, "expect_audio")? {
        knobs.expect_audio = list;
    }
    if let Some(metric) = crate::params::opt_str(object, "metric")? {
        knobs.metric = Some(metric.to_string());
    }
    if let Some(capture) = crate::params::opt_bool(object, "capture")? {
        knobs.capture = capture;
    }
    Ok(knobs)
}

fn u32_field(object: &Map<String, Value>, key: &str) -> Result<Option<u32>, RpcError> {
    match crate::params::opt_u64(object, key)? {
        None => Ok(None),
        Some(value) => u32::try_from(value).map(Some).map_err(|_| {
            RpcError::invalid_params(format!("`{key}` must be an integer 0..={max}", max = u32::MAX))
        }),
    }
}

fn string_list(object: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, RpcError> {
    let Some(list) = crate::params::opt_array(object, key)? else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let Some(text) = item.as_str() else {
            return Err(RpcError::wrong_type(key, "an array of strings"));
        };
        out.push(text.to_string());
    }
    Ok(Some(out))
}

fn detect_error(error: DetectError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        error.code(),
        error.to_string(),
        "enable is dead_control, soft_lock, script_error, silent_audio, or an empty list",
    )
}

pub(crate) fn finding_json(finding: &Finding) -> Value {
    json!({
        "seq": finding.seq,
        "kind": finding.kind,
        "frame": finding.frame,
        "tick": finding.tick,
        "subject": subject_json(&finding.subject),
        "text": finding.text,
        "evidence": {
            "track_offset_ms": finding.track_offset_ms,
            "screenshot": finding.screenshot,
        },
    })
}

fn subject_json(subject: &FindingSubject) -> Value {
    match subject {
        FindingSubject::Action(name) => json!({ "action": name }),
        FindingSubject::Entity(id) => json!({ "entity": id }),
        FindingSubject::Emitter(id) => json!({ "emitter": id }),
    }
}

fn tick_param(params: &Value) -> Result<u64, RpcError> {
    crate::params::opt_u64(params, "tick")?
        .ok_or_else(|| RpcError::invalid_params("`tick` must be a non-negative integer"))
}

fn camera_param(params: &Value) -> Result<Option<u64>, RpcError> {
    match crate::params::opt_u64(params, "camera")? {
        None => Ok(None),
        Some(bits) => {
            if Entity::try_from_bits(bits).is_none() {
                return Err(RpcError::invalid_params("`camera` is not an entity"));
            }
            Ok(Some(bits))
        }
    }
}

fn size_param(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match crate::params::opt_u64(params, key)? {
        None => Ok(None),
        Some(value) => {
            let side = u32::try_from(value).ok().filter(|side| (1..=4096).contains(side));
            side.map(Some)
                .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be in 1..=4096")))
        }
    }
}

fn seek_plan(world: &World, tick: u64) -> Result<SeekPlan, RpcError> {
    use regia_framework::demo::DemoError;
    use regia_framework::demo_world::{DemoDriver, DemoMode};

    let driver = world
        .get_resource::<DemoDriver>()
        .ok_or_else(|| demo_missing("demo.screenshot_at"))?;
    if driver.mode() == DemoMode::Recording {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "demo_busy",
            "demo.screenshot_at: recording",
            "demo.record_stop first",
        ));
    }
    let demo = match (driver.mode(), driver.demo()) {
        (DemoMode::Idle, _) | (_, None) => {
            return Err(RpcError::new(
                protocol::INVALID_PARAMS,
                "demo_no_demo",
                "demo.screenshot_at: no demo is loaded",
                "demo.play first",
            ));
        }
        (_, Some(demo)) => demo,
    };
    if tick > demo.len() {
        return Err(demo_range(&DemoError::TickOutOfRange {
            tick,
            steps: demo.len(),
        }));
    }
    let key = demo
        .nearest_keyframe(tick)
        .ok_or_else(|| demo_range(&DemoError::NoKeyframe { tick }))?;
    Ok(SeekPlan {
        seek_ms: seek_ms(tick, demo.header.tick_rate_hz),
        keyframe_tick: key.tick,
        steps_to_replay: tick - key.tick,
    })
}

fn demo_missing(method: &str) -> RpcError {
    RpcError::new(
        protocol::NOT_FOUND,
        "demo_not_installed",
        format!("{method}: no DemoDriver in this world"),
        "add regia_framework::demo_world::DemoWorldPlugin to the app",
    )
}

fn demo_range(error: &regia_framework::demo::DemoError) -> RpcError {
    RpcError::new(
        protocol::INVALID_PARAMS,
        &format!("demo_{}", error.code()),
        format!("demo.screenshot_at: {error}"),
        "tick must be inside the loaded demo, at or after a snapshot keyframe",
    )
}

fn queue_seek(world: &mut World, tick: u64) -> Result<(), RpcError> {
    use regia_framework::demo_world::{DemoDriver, DemoRequest};
    let mut driver = world
        .get_resource_mut::<DemoDriver>()
        .ok_or_else(|| demo_missing("demo.screenshot_at"))?;
    driver.request(DemoRequest::Seek(tick));
    Ok(())
}

fn no_renderer() -> RpcError {
    RpcError::new(
        protocol::UNSUPPORTED,
        "F0011",
        "no renderer in this app",
        "add regia_render::RenderPlugin",
    )
}

fn primary_window(world: &mut World) -> Option<Entity> {
    let mut query = world.query_filtered::<Entity, With<PrimaryWindow>>();
    query.iter(world).next()
}

fn read_log_faults(world: &mut World) -> Vec<ScriptFault> {
    let since = world.resource::<PlayDetect>().log_cursor();
    let page = regia_core::log::ring::page(&regia_core::log::ring::LogQuery {
        since: Some(since),
        limit: Some(LOG_PAGE),
        ..Default::default()
    });
    world.resource_mut::<PlayDetect>().set_log_cursor(page.next);
    page.records
        .into_iter()
        .filter(|record| is_script_log_fault(&record.level, &record.message))
        .map(|record| ScriptFault {
            source: "log".to_string(),
            text: format!("{}: {}", record.level, record.message),
        })
        .collect()
}

fn triggered_bound_actions(world: &World) -> Vec<String> {
    let Some(config) = world.get_resource::<regia_input::InputConfig>() else {
        return Vec::new();
    };
    let mut names = BTreeSet::new();
    for context in config.contexts.values() {
        for binding in &context.bindings {
            names.insert(binding.action.clone());
        }
    }
    let Some(actions) = world.get_resource::<regia_input::Actions>() else {
        return Vec::new();
    };
    names
        .into_iter()
        .filter(|name| {
            actions.just_pressed(name)
                || actions.just_pressed_this_frame(name)
                || actions.triggered_this_frame(name)
        })
        .collect()
}

pub(crate) fn player_entity(world: &mut World) -> Option<Entity> {
    {
        let mut query = world.query::<&regia_framework::player::PlayerController>();
        if let Some(possessed) = query
            .iter(world)
            .map(|controller| controller.possessed)
            .find(|entity| *entity != Entity::PLACEHOLDER)
        {
            return Some(possessed);
        }
    }
    let mut chars = world.query_filtered::<Entity, With<regia_framework::character::Character>>();
    chars.iter(world).next()
}

fn transform_bits(transform: Option<&Transform>) -> [f32; 10] {
    let Some(transform) = transform else {
        return [0.0; 10];
    };
    let t = transform.translation;
    let r = transform.rotation;
    let s = transform.scale;
    [t.x, t.y, t.z, r.x, r.y, r.z, r.w, s.x, s.y, s.z]
}

fn watch_digest(world: &mut World, tokens: &[String]) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    let mut names = BTreeMap::new();
    {
        let mut query = world.query::<(Entity, &regia_scene::components::Name)>();
        for (entity, name) in query.iter(world) {
            names.entry(name.as_str().to_string()).or_insert(entity);
        }
    }
    let mut parts = Vec::with_capacity(tokens.len());
    for token in tokens {
        let entity = token
            .parse::<u64>()
            .ok()
            .and_then(Entity::try_from_bits)
            .filter(|entity| world.get::<Transform>(*entity).is_some())
            .or_else(|| names.get(token).copied());
        let body = match entity.and_then(|entity| world.get::<Transform>(entity)) {
            Some(transform) => transform_bits(Some(transform))
                .iter()
                .map(|value| value.to_bits().to_string())
                .collect::<Vec<_>>()
                .join(","),
            None => "missing".to_string(),
        };
        parts.push(format!("{token}={body}"));
    }
    parts.join(";")
}

struct Measured {
    voices: u32,
    peak: Option<f32>,
    requested: bool,
    ids: Vec<String>,
}

fn audio_rows(world: &mut World, expect: &[String]) -> Vec<AudioObs> {
    let (requests, measured) = measure_emitters(world);
    if let Some(mut state) = world.get_resource_mut::<SamplerState>() {
        for bits in &requests {
            if !state.heard.contains(bits) {
                if state.heard.len() == HEARD_CAP {
                    state.heard.pop_front();
                }
                state.heard.push_back(*bits);
            }
        }
    }
    let heard = world
        .get_resource::<SamplerState>()
        .map(|state| state.heard.iter().copied().collect::<Vec<_>>())
        .unwrap_or_default();

    let mut rows: BTreeMap<String, AudioObs> = BTreeMap::new();
    for token in expect {
        if let Some(best) = loudest(&measured, |row| row.ids.iter().any(|id| id == token)) {
            rows.insert(token.clone(), obs_from(token.clone(), best));
        }
    }
    for bits in heard {
        let id = bits.to_string();
        let requested = requests.contains(&bits);
        if let Some(best) = loudest(&measured, |row| row.ids.iter().any(|candidate| candidate == &id)) {
            let mut row = obs_from(id.clone(), best);
            row.play_requested = row.play_requested || requested;
            match rows.get_mut(&id) {
                Some(existing) => existing.play_requested = existing.play_requested || requested,
                None => {
                    rows.insert(id, row);
                }
            }
        } else {
            rows.entry(id.clone()).or_insert(AudioObs {
                id,
                voices: 0,
                peak_db: None,
                play_requested: requested,
            });
        }
    }
    rows.into_values().collect()
}

fn obs_from(id: String, row: &Measured) -> AudioObs {
    AudioObs {
        id,
        voices: row.voices,
        peak_db: row.peak,
        play_requested: row.requested,
    }
}

fn loudest(rows: &[Measured], pred: impl Fn(&Measured) -> bool) -> Option<&Measured> {
    rows.iter()
        .filter(|row| pred(row))
        .max_by(|left, right| match (left.peak, right.peak) {
            (Some(a), Some(b)) if a != b => a.total_cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, Some(_)) => std::cmp::Ordering::Less,
            _ => left.voices.cmp(&right.voices),
        })
}

fn measure_emitters(world: &mut World) -> (Vec<u64>, Vec<Measured>) {
    let (requests, status, peaks) = {
        let Some(mut audio) = world.get_resource_mut::<regia_audio::Audio>() else {
            return (Vec::new(), Vec::new());
        };
        let requests: Vec<u64> = audio
            .take_emitter_play_requests()
            .into_iter()
            .map(|entity| entity.to_bits())
            .collect();
        let status = audio.emitter_status();
        let mut peaks = Vec::with_capacity(status.len());
        for row in &status {
            peaks.push(audio.emitter_peak_db(row.entity));
        }
        (requests, status, peaks)
    };
    let request_set: BTreeSet<u64> = requests.iter().copied().collect();
    let mut measured = Vec::with_capacity(status.len());
    for (row, peak) in status.into_iter().zip(peaks) {
        let bits = row.entity.to_bits();
        measured.push(Measured {
            voices: u32::try_from(row.voices).unwrap_or(u32::MAX),
            peak,
            requested: request_set.contains(&bits),
            ids: emitter_ids(world, row.entity),
        });
    }
    (requests, measured)
}

fn emitter_ids(world: &World, entity: Entity) -> Vec<String> {
    let mut ids = vec![entity.to_bits().to_string()];
    if let Some(name) = world.get::<regia_scene::components::Name>(entity)
        && !name.as_str().is_empty()
    {
        ids.push(name.as_str().to_string());
    }
    if let Some(tags) = world.get::<TagContainer>(entity) {
        for name in tags.names() {
            ids.push(name.to_string());
        }
    }
    ids
}

fn queue_finding_shots(world: &mut World, findings: &[Finding]) {
    if world.get_resource::<ScreenshotRequests>().is_none() {
        return;
    }
    let window = primary_window(world);
    let Some(inbox) = world
        .get_resource::<ShotInbox>()
        .map(|inbox| Arc::clone(&inbox.ready))
    else {
        return;
    };
    let Some(mut requests) = world.get_resource_mut::<ScreenshotRequests>() else {
        return;
    };
    for finding in findings.iter().filter(|finding| finding.wants_capture) {
        let seq = finding.seq;
        let tick = finding.tick;
        let inbox = Arc::clone(&inbox);
        requests.request_within(
            window,
            regia_render::ScreenshotOptions::default(),
            crate::frame_watch::NO_FRAME_AFTER,
            Box::new(move |result| {
                let Ok(image) = result else {
                    return;
                };
                let Ok(png) = crate::image::png_bytes(&image) else {
                    return;
                };
                let png = insert_png_tick(&png, tick);
                let path = evidence_path(tick);
                if write_atomic(&path, &png).is_ok() {
                    let path = path.display().to_string();
                    match inbox.lock() {
                        Ok(mut ready) => ready.push((seq, path)),
                        Err(poisoned) => poisoned.into_inner().push((seq, path)),
                    }
                }
            }),
        );
    }
}

fn attach_ready(world: &mut World) {
    let Some(inbox) = world
        .get_resource::<ShotInbox>()
        .map(|inbox| Arc::clone(&inbox.ready))
    else {
        return;
    };
    let ready = match inbox.lock() {
        Ok(mut guard) => std::mem::take(&mut *guard),
        Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
    };
    if ready.is_empty() {
        return;
    }
    if let Some(mut detect) = world.get_resource_mut::<PlayDetect>() {
        for (seq, path) in ready {
            detect.attach_screenshot(seq, path);
        }
    }
}

fn evidence_path(tick: u64) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "regia-evidence-{tick}-{n}-{pid}.png",
        pid = std::process::id()
    ))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_name);
    crate::req_path::write_new_temp(&tmp, bytes)?;
    match crate::confined_fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            if path.exists() {
                std::fs::remove_file(path)?;
                match crate::confined_fs::rename(&tmp, path) {
                    Ok(()) => Ok(()),
                    Err(second) => {
                        let _ = std::fs::remove_file(&tmp);
                        Err(second)
                    }
                }
            } else {
                let _ = std::fs::remove_file(&tmp);
                Err(error)
            }
        }
    }
}

/// CRC-32/ISO-HDLC of `data` (polynomial 0xEDB88320), the PNG chunk checksum.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::demo_world::DemoDriver;
    use regia_framework::play_detect::Observation;
    use serde_json::json;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|data| data["code"].as_str())
    }

    #[test]
    fn detect_arms_and_an_unknown_kind_changes_nothing() {
        let mut world = World::new();
        let armed = detect(&mut world, &json!({ "enable": ["dead_control"] })).expect("arm");
        crate::contract::assert_result_named("playtest.detect", &armed);
        assert_eq!(armed["enabled"][0], "dead_control");
        assert_eq!(armed["armed"], true);
        let err = detect(&mut world, &json!({ "enable": ["nope"] })).expect_err("unknown");
        assert_eq!(code(&err), Some("detect_unknown_kind"));
        crate::contract::assert_listed("playtest.detect", "detect_unknown_kind");
        assert_eq!(world.resource::<PlayDetect>().kinds()[0].as_str(), "dead_control");
        let off = detect(&mut world, &json!({ "enable": [] })).expect("disarm");
        assert_eq!(off["armed"], false);
        assert!(off["enabled"].as_array().expect("list").is_empty());
    }

    #[test]
    fn findings_json_uses_subject_and_evidence() {
        let mut world = World::new();
        {
            let mut detect = play_detect_mut(&mut world);
            detect
                .set_enabled(
                    &["dead_control"],
                    DetectParams {
                        window_frames: 0,
                        ..DetectParams::default()
                    },
                )
                .expect("arm");
            let obs = Observation {
                frame: 4,
                tick: 4,
                triggered_actions: vec!["jump".to_string()],
                ..Observation::default()
            };
            assert_eq!(detect.step(&obs).len(), 1);
        }
        let page = findings(&mut world, &json!({ "since_seq": 0 })).expect("page");
        crate::contract::assert_result_named("playtest.findings", &page);
        let row = &page["findings"][0];
        assert_eq!(row["seq"], 1);
        assert_eq!(row["kind"], "dead_control");
        assert_eq!(row["frame"], 4);
        assert_eq!(row["subject"]["action"], "jump");
        assert!(row["evidence"]["track_offset_ms"].is_null());
        assert!(row["evidence"]["screenshot"].is_null());
        let next = findings(&mut world, &json!({ "since_seq": 1 })).expect("tail");
        assert!(next["findings"].as_array().expect("list").is_empty());
        assert_eq!(next["next_seq"], 2);
    }

    #[test]
    fn wrong_param_types_are_refused() {
        let mut world = World::new();
        let err = detect(&mut world, &json!({ "enable": "dead_control" })).expect_err("type");
        assert_eq!(code(&err), Some("F0002"));
        let err = detect(
            &mut world,
            &json!({ "enable": ["soft_lock"], "params": { "min_db": "loud" } }),
        )
        .expect_err("min_db");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["param"].as_str()),
            Some("min_db")
        );
        let err = findings(&mut world, &json!({ "since_seq": "1" })).expect_err("since");
        assert_eq!(
            err.data.as_ref().and_then(|d| d["param"].as_str()),
            Some("since_seq")
        );
    }

    #[test]
    fn screenshot_at_checks_size_before_the_driver_and_names_a_missing_demo() {
        let mut world = World::new();
        let (tx, _rx) = crossbeam_channel::unbounded();
        match screenshot_at(&mut world, &json!({ "tick": 1, "width": 0 }), Value::Null, tx) {
            Outcome::Done(Err(error)) => assert!(error.message.contains("1..=4096"), "{error:?}"),
            Outcome::Done(Ok(_)) => panic!("expected a size error"),
            Outcome::Deferred => panic!("expected a size error"),
        }
        let (tx, _rx) = crossbeam_channel::unbounded();
        match screenshot_at(&mut world, &json!({ "tick": 1 }), Value::Null, tx) {
            Outcome::Done(Err(error)) => {
                assert_eq!(code(&error), Some("demo_not_installed"));
                crate::contract::assert_listed("demo.screenshot_at", "demo_not_installed");
            }
            Outcome::Done(Ok(_)) => panic!("expected demo_not_installed"),
            Outcome::Deferred => panic!("expected demo_not_installed"),
        }
        world.insert_resource(DemoDriver::default());
        let (tx, _rx) = crossbeam_channel::unbounded();
        match screenshot_at(&mut world, &json!({ "tick": 1 }), Value::Null, tx) {
            Outcome::Done(Err(error)) => {
                assert_eq!(code(&error), Some("demo_no_demo"));
                crate::contract::assert_listed("demo.screenshot_at", "demo_no_demo");
            }
            Outcome::Done(Ok(_)) => panic!("expected demo_no_demo"),
            Outcome::Deferred => panic!("expected demo_no_demo"),
        }
    }

    #[test]
    fn png_tick_chunk_sits_before_iend_and_seek_ms_uses_integer_division() {
        let image = regia_render::CapturedImage {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        };
        let png = crate::image::png_bytes(&image).expect("png");
        let with_tick = insert_png_tick(&png, 17);
        let text = png_text(&with_tick, b"tick").expect("tick chunk");
        assert_eq!(text, b"17");
        assert!(with_tick.windows(4).any(|window| window == b"IEND"));
        assert_eq!(seek_ms(17, 60), 283);
        assert_eq!(seek_ms(17, 0), 0);
        assert_eq!(insert_png_tick(b"not a png", 1), b"not a png");
    }

    #[test]
    fn sample_fixed_steps_a_quiet_world_without_a_finding() {
        let mut world = World::new();
        world.insert_resource(PlayDetect::default());
        world.insert_resource(SamplerState::default());
        world.insert_resource(ShotInbox::default());
        sample_fixed(&mut world);
        detect(
            &mut world,
            &json!({ "enable": ["dead_control"], "params": { "window_frames": 2 } }),
        )
        .expect("arm");
        sample_fixed(&mut world);
        let page = findings(&mut world, &json!({})).expect("page");
        assert!(page["findings"].as_array().expect("list").is_empty());
    }

    fn png_text<'a>(png: &'a [u8], keyword: &[u8]) -> Option<&'a [u8]> {
        let mut index = 8;
        while index + 8 <= png.len() {
            let len = u32::from_be_bytes(png[index..index + 4].try_into().ok()?) as usize;
            let kind = png.get(index + 4..index + 8)?;
            let data = png.get(index + 8..index + 8 + len)?;
            if kind == b"tEXt" && data.starts_with(keyword) && data.get(keyword.len()) == Some(&0) {
                return Some(&data[keyword.len() + 1..]);
            }
            index = index.saturating_add(12).saturating_add(len);
        }
        None
    }

    /// The temporary name can be guessed: a link planted there is replaced, never written through.
    #[cfg(unix)]
    #[test]
    fn an_evidence_write_replaces_a_planted_link() {
        let dir = regia_test_utils::unique_temp_dir("play-detect-link");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep").expect("victim");
        let planted = dir.join(format!("shot.png.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink(&victim, planted).expect("link");
        write_atomic(&dir.join("shot.png"), b"png").expect("writes");
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep");
        assert_eq!(std::fs::read(dir.join("shot.png")).expect("shot"), b"png");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
