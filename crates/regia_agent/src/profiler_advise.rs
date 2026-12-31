// SPDX-License-Identifier: MPL-2.0
//! Ranked profiler causes (`docs/specs/83-prefab-profiler-volumes.md` § 10, ADR-16416).
//!
//! Each rule reads a planted or live sample and states its saving. `verify: true` measures a
//! revertible settings change later, on the same process, and replies when the window closes.

use std::collections::{BTreeMap, BTreeSet};

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::{self, Response, RpcError};
use crate::schema::Permission;

/// Fewest kept frames a call accepts.
pub const MIN_FRAMES: usize = 30;
/// Most frames a call reads (the profiler's history cap).
pub const MAX_ADVISE_FRAMES: usize = 300;
/// Default advise window.
pub const DEFAULT_FRAMES: usize = 240;
/// Default frame budget, milliseconds.
pub const DEFAULT_TARGET_MS: f32 = 16.67;
/// Default number of causes.
pub const DEFAULT_TOP: usize = 8;
/// Most causes `verify` measures.
const MAX_VERIFY_CAUSES: usize = 3;
/// Frames to wait after a change before the second window.
const SETTLE_FRAMES: u32 = 30;
/// Record attempts per window, including dropped frames, relative to the requested length.
const RECORD_ATTEMPT_FACTOR: u32 = 4;
/// Entities a span may track before the rest counts as spare work.
pub const ENTITY_BUDGET: f32 = 1000.0;
/// Correlation a span must reach against an entity count.
const ENTITY_CORRELATION: f32 = 0.8;
/// Correlation a pass must reach against pixel area before the slope replaces ±25%.
const SLOPE_CORRELATION: f32 = 0.8;
/// Present wait, as a share of the frame, that marks a present-bound frame.
const PRESENT_SHARE: f32 = 0.45;
/// Pass or wait time below this is noise and stays silent.
const MIN_CAUSE_MS: f32 = 0.05;

const GUIDE: &str = "book/agents/profiler.md#what-to-change-first";
const PIPELINE_DOC: &str = "book/agents/hitches.md#pipeline-creates";

/// Linear resolution steps a quality ladder can take, greatest first.
const SCALE_LADDER: [f32; 5] = [1.0, 0.75, 0.67, 0.5, 1.0 / 3.0];

/// Passes whose cost tracks the internal render size. Shadows, clusters and cull do not.
/// `post` and `water` run after the upscale, at the output size: a 2560×1440 card measured
/// `post` at 0.251 ms native and 0.252 ms at 750 permille, so they are not in this list.
const PIXEL_PASSES: &[&str] = &[
    "ssgi",
    "ssao",
    "ssr",
    "contact shadows",
    "taau",
    "fog",
    "atmosphere",
    "clouds",
    "forward",
    "prepass",
];

/// Optional passes a feature-off rule may name. Pixel-scaled ones are skipped while a lower
/// resolution step still exists for them.
const OPTIONAL_PASSES: &[&str] = &[
    "ssao",
    "ssgi",
    "ssr",
    "contact shadows",
    "gi probes",
    "clouds",
    "fog",
    "atmosphere",
    "taau",
];

/// One recorded frame. Tests plant these. A live call fills them from the profiler and the
/// newest GPU sample (ADR-16416: the timestamp block is one frame, so a live window has no slope).
#[derive(Clone, Debug)]
pub struct AdviseFrame {
    /// Wall frame time, milliseconds.
    pub frame_ms: f32,
    /// GPU frame time, milliseconds. Ignored when [`Self::gpu_known`] is false.
    pub gpu_ms: f32,
    /// The GPU time is a real sample.
    pub gpu_known: bool,
    /// Present wait, milliseconds.
    pub present_ms: f32,
    /// The present wait is a real sample.
    pub present_known: bool,
    /// Main-thread wait other than present (acquire and spans named as waits).
    pub wait_ms: f32,
    /// Vsync was on for this frame.
    pub vsync: bool,
    /// Named GPU passes, milliseconds.
    pub passes: Vec<(String, f32)>,
    /// This frame published pass times. Empty passes with this flag still count as a sample.
    pub passes_reported: bool,
    /// Sun cascade times, nearest first. `None` when the sample has no per-cascade split.
    pub shadow_cascades_ms: Option<[f32; 4]>,
    /// The shadow pass, milliseconds, when pass times exist.
    pub shadow_pass_ms: f32,
    /// Inclusive CPU span times, milliseconds.
    pub spans: Vec<(String, f32)>,
    /// Entity count for this frame. `None` when the profiler did not store one.
    pub entities: Option<u32>,
    /// This frame created a pipeline.
    pub pipeline_create: bool,
    /// Shader compile or level stream: left out of every statistic.
    pub drop: bool,
    /// Linear render scale this frame (1 is native).
    pub render_scale: f32,
    /// Screen-space GI gather is forced to quarter resolution.
    pub ssgi_quarter: bool,
    /// `graphics.shadow_quality` when the settings resource has one.
    pub shadow_quality: Option<f32>,
}

impl Default for AdviseFrame {
    fn default() -> Self {
        Self {
            frame_ms: 0.0,
            gpu_ms: 0.0,
            gpu_known: false,
            present_ms: 0.0,
            present_known: false,
            wait_ms: 0.0,
            vsync: false,
            passes: Vec::new(),
            passes_reported: false,
            shadow_cascades_ms: None,
            shadow_pass_ms: 0.0,
            spans: Vec::new(),
            entities: None,
            pipeline_create: false,
            drop: false,
            render_scale: 1.0,
            ssgi_quarter: false,
            shadow_quality: None,
        }
    }
}

/// Frames the rules read. Inserting this resource replaces the live profiler for that call.
#[derive(Resource, Clone, Debug, Default)]
pub struct AdvisePlant {
    /// Planted frames, oldest first.
    pub frames: Vec<AdviseFrame>,
}

/// A ranked answer before verify patches measurements onto it.
#[derive(Clone, Debug)]
struct Cause {
    id: &'static str,
    area: &'static str,
    evidence: Value,
    text: String,
    change: Value,
    saving_low: Option<f32>,
    saving_high: Option<f32>,
    confidence: &'static str,
    spike_ms: Option<f32>,
    /// Milliseconds of the frame this cause accounts for, keyed so two causes cannot claim one pass.
    claims: Vec<(&'static str, f32)>,
    measured_ms: Option<f32>,
    frame_before: Option<f32>,
    frame_after: Option<f32>,
    verify_skipped: Option<&'static str>,
    estimate: &'static str,
}

impl Cause {
    fn to_json(&self, rank: usize) -> Value {
        let mut value = json!({
            "rank": rank,
            "id": self.id,
            "area": self.area,
            "evidence": self.evidence,
            "text": self.text,
            "change": self.change,
            "estimate": self.estimate,
            "confidence": self.confidence,
        });
        let Some(object) = value.as_object_mut() else {
            return value;
        };
        if let (Some(low), Some(high)) = (self.saving_low, self.saving_high) {
            object.insert("saving_ms".into(), json!({ "low": ms(low), "high": ms(high) }));
        }
        if let Some(spike) = self.spike_ms {
            object.insert("spike_ms".into(), json!(ms(spike)));
        }
        if let Some(measured) = self.measured_ms {
            object.insert("measured_ms".into(), json!(ms(measured)));
        }
        if let Some(before) = self.frame_before {
            object.insert("frame_ms_before".into(), json!({ "p50": ms(before) }));
        }
        if let Some(after) = self.frame_after {
            object.insert("frame_ms_after".into(), json!({ "p50": ms(after) }));
        }
        if let Some(skipped) = self.verify_skipped {
            object.insert("verify_skipped".into(), json!(skipped));
        }
        value
    }
}

/// Lines the Profiler window shows for one answer, one cause per line.
#[must_use]
pub fn cause_lines(report: &Value) -> Vec<String> {
    let Some(causes) = report.get("causes").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut lines = Vec::with_capacity(causes.len());
    for cause in causes {
        let rank = cause.get("rank").and_then(Value::as_u64).unwrap_or(0);
        let id = cause.get("id").and_then(Value::as_str).unwrap_or("cause");
        let text = cause.get("text").and_then(Value::as_str).unwrap_or("");
        let saving = match cause.get("saving_ms") {
            Some(band) => format!(
                "  {:.2}-{:.2} ms",
                band.get("low").and_then(Value::as_f64).unwrap_or(0.0),
                band.get("high").and_then(Value::as_f64).unwrap_or(0.0)
            ),
            None => String::new(),
        };
        let measured = match cause.get("measured_ms").and_then(Value::as_f64) {
            Some(measured) => format!("  measured {measured:.2} ms"),
            None => String::new(),
        };
        lines.push(format!("{rank}. {id}{saving}{measured}  {text}"));
    }
    lines
}

/// `profiler.advise` answered now, or a verify that replies from [`advance_advise_verify`].
#[derive(Debug)]
pub(crate) enum AdviseStart {
    /// The ranked answer.
    Now(Value),
    /// A verify session is running.
    Later,
}

/// `profiler.advise`. `verify: false` answers now. `verify: true` needs `edit_scene` and replies
/// after the measure window (ADR-16416).
pub fn advise(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    match start(world, params, Value::Null, dummy_sender())? {
        AdviseStart::Now(value) => Ok(value),
        AdviseStart::Later => Err(advise_error(
            protocol::INVALID_REQUEST,
            "profiler_verify_busy",
            "profiler.advise verify was started without a reply channel",
        )),
    }
}

/// Starts advise. A verify with a real reply channel returns [`AdviseStart::Later`].
pub(crate) fn start(
    world: &mut World,
    params: &Value,
    id: Value,
    reply: Sender<Response>,
) -> Result<AdviseStart, RpcError> {
    let request = parse_params(params)?;
    if request.verify && !edit_allowed(world) {
        let permissions = world
            .get_resource_or_insert_with::<crate::safety::AgentPermissions>(Default::default)
            .clone();
        return Err(permissions.denied_error(Permission::EditScene));
    }
    let sample = gather(world, request.frames)?;
    let kept = kept_frames(&sample);
    if kept.len() < MIN_FRAMES {
        return Err(advise_error(
            protocol::NOT_FOUND,
            "profiler_no_frames",
            format!(
                "profiler.advise needs at least {MIN_FRAMES} frames; {} kept",
                kept.len()
            ),
        ));
    }
    let mut causes = rank_causes(&kept);
    let report = report_json(&kept, request.target_ms, request.top, &causes);
    if !request.verify {
        return Ok(AdviseStart::Now(report));
    }
    if let Some(session) = world.remove_resource::<AdviseSession>() {
        if !session.abandoned() {
            world.insert_resource(session);
            return Err(advise_error(
                protocol::INVALID_REQUEST,
                "profiler_verify_busy",
                "a profiler.advise verify is already running",
            ));
        }
        session.revert_applied(world);
    }
    causes.truncate(request.top);
    let steps = verify_steps(&causes);
    if steps.is_empty() {
        return Ok(AdviseStart::Now(report));
    }
    world.insert_resource(AdviseSession {
        id,
        reply,
        target_ms: request.target_ms,
        top: request.top,
        kept_for_report: kept.iter().map(|frame| (*frame).clone()).collect(),
        causes,
        steps,
        step_i: 0,
        phase: VerifyPhase::Probe,
        samples: Vec::new(),
        attempts: 0,
        settle_left: SETTLE_FRAMES,
        verify_frames: request.verify_frames,
        pipelines: pipeline_count(),
    });
    Ok(AdviseStart::Later)
}

/// `Last`: advances a running verify by one frame and replies when it finishes.
pub fn advance_advise_verify(world: &mut World) {
    if world.get_resource::<AdviseSession>().is_none() {
        return;
    }
    let _span = tracing::debug_span!("profiler_advise_verify").entered();
    let Some(mut session) = world.remove_resource::<AdviseSession>() else {
        return;
    };
    if session.abandoned() {
        session.revert_applied(world);
        return;
    }
    session.drain_transitions(world);
    if session.finished() {
        session.reply_now();
        return;
    }
    let observed = observe_frame(world, &mut session);
    session.push_frame(observed);
    session.drain_transitions(world);
    if session.finished() {
        session.reply_now();
    } else {
        world.insert_resource(session);
    }
}

struct AdviseRequest {
    frames: usize,
    target_ms: f32,
    top: usize,
    verify: bool,
    verify_frames: u32,
}

fn parse_params(params: &Value) -> Result<AdviseRequest, RpcError> {
    if let Err(error) = crate::params::check_known_and_types("profiler.advise", params, &[]) {
        return Err(advise_error(
            protocol::INVALID_PARAMS,
            "profiler_advise_bad_params",
            error.message,
        ));
    }
    let frames = match crate::params::opt_u64(params, "frames") {
        Ok(Some(n)) if (MIN_FRAMES as u64..=MAX_ADVISE_FRAMES as u64).contains(&n) => n as usize,
        Ok(None) => DEFAULT_FRAMES,
        Ok(Some(n)) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                format!("`frames` must be an integer in {MIN_FRAMES}..={MAX_ADVISE_FRAMES} (got {n})"),
            ));
        }
        Err(error) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                error.message,
            ));
        }
    };
    let target_ms = match crate::params::opt_f64(params, "target_ms") {
        Ok(None) => DEFAULT_TARGET_MS,
        Ok(Some(value)) if value.is_finite() && (0.01..=1000.0).contains(&value) => value as f32,
        Ok(Some(value)) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                format!("`target_ms` must be a finite number in 0.01..=1000 (got {value})"),
            ));
        }
        Err(error) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                error.message,
            ));
        }
    };
    let top = match crate::params::opt_u64(params, "top") {
        Ok(None) => DEFAULT_TOP,
        Ok(Some(n)) if (1..=32).contains(&n) => n as usize,
        Ok(Some(n)) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                format!("`top` must be an integer in 1..=32 (got {n})"),
            ));
        }
        Err(error) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                error.message,
            ));
        }
    };
    let verify = match crate::params::opt_bool(params, "verify") {
        Ok(value) => value.unwrap_or(false),
        Err(error) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                error.message,
            ));
        }
    };
    let verify_frames = match crate::params::opt_u64(params, "verify_frames") {
        Ok(None) => DEFAULT_FRAMES as u32,
        Ok(Some(n)) if (MIN_FRAMES as u64..=480).contains(&n) => n as u32,
        Ok(Some(n)) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                format!("`verify_frames` must be an integer in {MIN_FRAMES}..=480 (got {n})"),
            ));
        }
        Err(error) => {
            return Err(advise_error(
                protocol::INVALID_PARAMS,
                "profiler_advise_bad_params",
                error.message,
            ));
        }
    };
    Ok(AdviseRequest {
        frames,
        target_ms,
        top,
        verify,
        verify_frames,
    })
}

fn edit_allowed(world: &World) -> bool {
    world
        .get_resource::<crate::safety::AgentPermissions>()
        .cloned()
        .unwrap_or_default()
        .allows(Permission::EditScene)
}

fn advise_error(rpc: i64, code: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: rpc,
        message: message.into(),
        data: Some(json!({
            "code": code,
            "reason": code,
            "hint": "see book/agents/profiler.md#what-to-change-first"
        })),
    }
}

fn dummy_sender() -> Sender<Response> {
    crossbeam_channel::bounded(1).0
}

fn kept_frames(sample: &AdvisePlant) -> Vec<&AdviseFrame> {
    sample.frames.iter().filter(|frame| !frame.drop).collect()
}

fn gather(world: &World, frames: usize) -> Result<AdvisePlant, RpcError> {
    if let Some(plant) = world.get_resource::<AdvisePlant>() {
        return Ok(plant.clone());
    }
    let Some(profiler) = world.get_resource::<regia_telemetry::SpanProfiler>() else {
        return Ok(AdvisePlant::default());
    };
    let times = profiler.0.frame_times();
    let start = times.len().saturating_sub(frames);
    let live = world
        .get_resource::<regia_telemetry::Telemetry>()
        .map(|telemetry| telemetry.live());
    let gpu = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map(|renderer| renderer.0.gpu_timings())
        .filter(|timings| timings.frame_ms > 0.0);
    let (render_scale, shadow_quality, vsync) = settings_view(world);
    let scale = render_scale.unwrap_or_else(|| {
        live.and_then(|frame| frame.render_scale_permille)
            .map(|permille| permille as f32 / 1000.0)
            .unwrap_or(1.0)
    });
    let quarter = regia_render::ssgi_quarter_gather();
    let streaming = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_some_and(|renderer| renderer.0.texture_streaming_held());
    let mut planted = Vec::with_capacity(times.len().saturating_sub(start));
    for (index, duration) in times.iter().enumerate().skip(start) {
        let spans = profiler
            .0
            .frame_spans(index)
            .into_iter()
            .map(|(name, duration, _calls)| (name.to_string(), duration.as_secs_f32() * 1000.0))
            .collect::<Vec<_>>();
        let wait_ms = spans
            .iter()
            .filter(|(name, _)| is_wait_span(name))
            .map(|(_, ms)| *ms)
            .sum();
        let newest = index + 1 == times.len();
        let mut frame = AdviseFrame {
            frame_ms: duration.as_secs_f32() * 1000.0,
            wait_ms,
            vsync,
            spans,
            drop: streaming && newest,
            render_scale: scale,
            ssgi_quarter: quarter,
            shadow_quality,
            ..AdviseFrame::default()
        };
        if newest {
            if let Some(live) = live {
                frame.gpu_ms = live.gpu_ms;
                frame.gpu_known = live.gpu_ms > 0.0;
                frame.present_ms = live.wait_present_ms;
                frame.present_known = true;
                frame.wait_ms += live.wait_acquire_ms;
            }
            if let Some(gpu) = gpu {
                frame.passes = gpu
                    .passes()
                    .into_iter()
                    .map(|(name, ms)| (name.to_string(), ms))
                    .collect();
                frame.passes_reported = true;
                frame.gpu_ms = gpu.frame_ms;
                frame.gpu_known = true;
                frame.shadow_pass_ms = gpu.shadows_ms;
                let cascades = [
                    gpu.shadow_kind_ms[0],
                    gpu.shadow_kind_ms[1],
                    gpu.shadow_kind_ms[2],
                    gpu.shadow_kind_ms[3],
                ];
                if cascades.iter().any(|ms| *ms > 0.0) {
                    frame.shadow_cascades_ms = Some(cascades);
                }
            }
        }
        planted.push(frame);
    }
    Ok(AdvisePlant { frames: planted })
}

fn settings_view(world: &World) -> (Option<f32>, Option<f32>, bool) {
    let Some(settings) = world.get_resource::<regia_framework::settings::GameSettings>() else {
        return (None, None, false);
    };
    (
        settings.graphics.render_scale.filter(|scale| scale.is_finite()),
        settings
            .graphics
            .shadow_quality
            .filter(|quality| quality.is_finite()),
        settings.display.vsync,
    )
}

fn is_wait_span(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "present" || lower == "acquire" || lower == "swapchain" || lower.contains("wait")
}

fn pipeline_count() -> u64 {
    regia_render::pipeline_cache::pipelines_created()
}

fn rank_causes(frames: &[&AdviseFrame]) -> Vec<Cause> {
    let bound = bound_name(frames);
    if bound == "present" {
        return vec![present_cause(frames)];
    }
    let mut causes = Vec::new();
    push_resolution(frames, bound, &mut causes);
    push_features(frames, bound, &mut causes);
    push_shadows(frames, bound, &mut causes);
    push_pipelines(frames, bound, &mut causes);
    push_entity_spans(frames, bound, &mut causes);
    push_waits(frames, bound, &mut causes);
    rank_list(&mut causes);
    causes
}

fn report_json(frames: &[&AdviseFrame], target_ms: f32, top: usize, causes: &[Cause]) -> Value {
    let frame_ms = frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>();
    let p50 = percentile(&frame_ms, 0.5);
    let mut listed = causes.to_vec();
    rank_list(&mut listed);
    let claimed = claimed_ms(causes);
    let unexplained = (p50 - claimed).clamp(0.0, p50.max(0.0));
    listed.truncate(top);
    let mut notes = Vec::new();
    if p50 <= target_ms {
        notes.push("frame p50 is inside target_ms".to_string());
    }
    if listed.is_empty() {
        notes.push("no rule matched".to_string());
    }
    json!({
        "frames": frames.len(),
        "frame_ms": { "p50": ms(p50), "p95": ms(percentile(&frame_ms, 0.95)) },
        "target_ms": ms(target_ms),
        "bound": bound_name(frames),
        "causes": listed.iter().enumerate().map(|(index, cause)| cause.to_json(index + 1)).collect::<Vec<_>>(),
        "unexplained_ms": ms(unexplained),
        "notes": notes,
    })
}

fn claimed_ms(causes: &[Cause]) -> f32 {
    let mut seen = BTreeMap::<&str, f32>::new();
    for cause in causes {
        for (key, amount) in &cause.claims {
            let entry = seen.entry(*key).or_insert(0.0);
            if *amount > *entry {
                *entry = *amount;
            }
        }
    }
    seen.values().sum()
}

fn rank_list(causes: &mut [Cause]) {
    causes.sort_by(|left, right| {
        let left_key = left.saving_high.map(|high| (1u8, high)).unwrap_or((0, 0.0));
        let right_key = right.saving_high.map(|high| (1u8, high)).unwrap_or((0, 0.0));
        right_key
            .0
            .cmp(&left_key.0)
            .then_with(|| right_key.1.total_cmp(&left_key.1))
            .then_with(|| left.id.cmp(right.id))
            .then_with(|| left.text.cmp(&right.text))
    });
}

fn bound_name(frames: &[&AdviseFrame]) -> &'static str {
    let frame_p50 = percentile(
        &frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>(),
        0.5,
    );
    let gpu_values = frames
        .iter()
        .filter(|frame| frame.gpu_known && frame.gpu_ms > 0.0)
        .map(|frame| frame.gpu_ms)
        .collect::<Vec<_>>();
    let gpu_p50 = percentile(&gpu_values, 0.5);
    let present_values = frames
        .iter()
        .filter(|frame| frame.present_known)
        .map(|frame| frame.present_ms)
        .collect::<Vec<_>>();
    let present_p50 = percentile(&present_values, 0.5);
    let vsync = !frames.is_empty() && frames.iter().filter(|frame| frame.vsync).count() * 2 >= frames.len();
    let gpu_share = if frame_p50 > 0.0 { gpu_p50 / frame_p50 } else { 0.0 };
    if frame_p50 > 0.0
        && present_p50 >= PRESENT_SHARE * frame_p50
        && gpu_share < regia_telemetry::GPU_BOUND_SHARE
    {
        return "present";
    }
    if vsync
        && frame_p50 > 0.0
        && present_p50 >= 0.40 * frame_p50
        && gpu_share <= regia_telemetry::CPU_BOUND_SHARE
    {
        return "present";
    }
    match regia_telemetry::FrameBound::classify(frame_p50, gpu_p50) {
        regia_telemetry::FrameBound::GpuBound => "gpu",
        regia_telemetry::FrameBound::CpuBound => "cpu",
        regia_telemetry::FrameBound::Balanced => "balanced",
        regia_telemetry::FrameBound::Unknown => "unknown",
    }
}

fn present_cause(frames: &[&AdviseFrame]) -> Cause {
    let frame_p50 = percentile(
        &frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>(),
        0.5,
    );
    let present_p50 = percentile(
        &frames
            .iter()
            .filter(|frame| frame.present_known)
            .map(|frame| frame.present_ms)
            .collect::<Vec<_>>(),
        0.5,
    );
    Cause {
        id: "present_bound",
        area: "present",
        evidence: json!({ "present_ms": ms(present_p50), "frame_ms": ms(frame_p50) }),
        text: format!(
            "The frame waits {:.1} ms on present in a {:.1} ms frame. A settings change will not show a saving while vsync or the swapchain sets the pace.",
            present_p50, frame_p50
        ),
        change: json!({ "doc": GUIDE }),
        saving_low: None,
        saving_high: None,
        confidence: "high",
        spike_ms: None,
        claims: vec![("present", present_p50)],
        measured_ms: None,
        frame_before: None,
        frame_after: None,
        verify_skipped: None,
        estimate: "modeled",
    }
}

fn push_resolution(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    let scale = mean(&frames.iter().map(|frame| frame.render_scale).collect::<Vec<_>>()).max(0.0);
    let quarter = frames.iter().any(|frame| frame.ssgi_quarter);
    let reported: Vec<&AdviseFrame> = frames
        .iter()
        .copied()
        .filter(|frame| frame.passes_reported)
        .collect();
    if reported.is_empty() || scale <= 0.0 {
        return;
    }
    let means = pass_means(&reported);
    let frame_p50 = percentile(
        &frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>(),
        0.5,
    );
    let ssgi = means.get("ssgi").copied().unwrap_or(0.0);
    if ssgi >= MIN_CAUSE_MS && !quarter {
        let band = band_for(&reported, "ssgi", ssgi, scale, scale * 0.5);
        causes.push(resolution_cause(
            "ssgi",
            ssgi,
            frame_p50,
            &band,
            bound,
            json!({ "method": "render.set_ssgi_gather", "params": { "step": 4 } }),
            "The next resolution step is quarter gather (linear scale 0.5).",
        ));
    }
    let Some(next) = next_lower_scale(scale) else {
        return;
    };
    let Some((name, pass_ms)) = means
        .iter()
        .filter(|(name, ms)| {
            PIXEL_PASSES.contains(&name.as_str())
                && **ms >= MIN_CAUSE_MS
                && (name.as_str() != "ssgi" || quarter)
        })
        .max_by(|left, right| left.1.total_cmp(right.1))
    else {
        return;
    };
    let band = band_for(&reported, name, *pass_ms, scale, next);
    causes.push(resolution_cause(
        name,
        *pass_ms,
        frame_p50,
        &band,
        bound,
        json!({
            "method": "settings.set",
            "params": { "path": "graphics.render_scale", "value": ms(next) }
        }),
        &format!("The next graphics.render_scale step is {next:.2}."),
    ));
}

struct Band {
    low: f32,
    high: f32,
    sloped: bool,
    next_scale: f32,
}

fn resolution_cause(
    pass: &str,
    pass_ms: f32,
    frame_p50: f32,
    band: &Band,
    bound: &str,
    change: Value,
    step_text: &str,
) -> Cause {
    let share = if frame_p50 > 0.0 { pass_ms / frame_p50 } else { 0.0 };
    let confidence = side_confidence("render", bound, if band.sloped { "high" } else { "medium" });
    Cause {
        id: "gpu_pass_resolution",
        area: "render",
        evidence: json!({
            "pass": pass,
            "ms_mean": ms(pass_ms),
            "share": ms(share),
            "scale": ms(band.next_scale),
        }),
        text: format!(
            "{pass} averages {:.1} ms ({:.0}% of a {:.1} ms frame) and scales with pixel count. {step_text}",
            pass_ms,
            share * 100.0,
            frame_p50
        ),
        change,
        saving_low: Some(band.low.max(0.0)),
        saving_high: Some(band.high.max(0.0)),
        confidence,
        spike_ms: None,
        claims: vec![("pass", pass_ms)],
        measured_ms: None,
        frame_before: None,
        frame_after: None,
        verify_skipped: None,
        estimate: "modeled",
    }
}

fn push_features(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    let reported: Vec<&AdviseFrame> = frames
        .iter()
        .copied()
        .filter(|frame| frame.passes_reported)
        .collect();
    if reported.is_empty() {
        return;
    }
    let means = pass_means(&reported);
    let scale = mean(&frames.iter().map(|frame| frame.render_scale).collect::<Vec<_>>());
    let quarter = frames.iter().any(|frame| frame.ssgi_quarter);
    let frame_p50 = percentile(
        &frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>(),
        0.5,
    );
    let claimed_resolution: BTreeSet<String> = causes
        .iter()
        .filter(|cause| cause.id == "gpu_pass_resolution")
        .filter_map(|cause| {
            cause
                .evidence
                .get("pass")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    for name in OPTIONAL_PASSES {
        if claimed_resolution.contains(*name) {
            continue;
        }
        let Some(pass_ms) = means.get(*name).copied() else {
            continue;
        };
        if pass_ms < MIN_CAUSE_MS {
            continue;
        }
        let pixel = PIXEL_PASSES.contains(name);
        let has_step = if *name == "ssgi" && !quarter {
            true
        } else {
            pixel && next_lower_scale(scale).is_some()
        };
        if has_step {
            continue;
        }
        let share = if frame_p50 > 0.0 { pass_ms / frame_p50 } else { 0.0 };
        causes.push(Cause {
            id: "gpu_feature_off",
            area: "render",
            evidence: json!({ "pass": name, "ms_mean": ms(pass_ms), "share": ms(share) }),
            text: format!(
                "{name} averages {:.1} ms. Turning it off saves at most that, and half of it may move into another pass.",
                pass_ms
            ),
            change: json!({ "doc": GUIDE }),
            saving_low: Some(pass_ms * 0.5),
            saving_high: Some(pass_ms),
            confidence: side_confidence("render", bound, "medium"),
            spike_ms: None,
            claims: vec![("pass", pass_ms)],
            measured_ms: None,
            frame_before: None,
            frame_after: None,
            verify_skipped: None,
            estimate: "modeled",
        });
    }
}

fn push_shadows(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    let with_split = frames
        .iter()
        .filter_map(|frame| frame.shadow_cascades_ms)
        .collect::<Vec<_>>();
    let quality = frames.iter().find_map(|frame| frame.shadow_quality);
    let frame_p50 = percentile(
        &frames.iter().map(|frame| frame.frame_ms).collect::<Vec<_>>(),
        0.5,
    );
    if !with_split.is_empty() {
        let far = mean(&with_split.iter().map(|cascades| cascades[3]).collect::<Vec<_>>());
        let shadow = mean(
            &frames
                .iter()
                .map(|frame| frame.shadow_pass_ms)
                .filter(|ms| *ms > 0.0)
                .collect::<Vec<_>>(),
        );
        if far >= MIN_CAUSE_MS {
            let share = if shadow > 0.0 { far / shadow } else { 0.0 };
            let change = match quality {
                Some(quality) if quality > 0.0 => json!({
                    "method": "settings.set",
                    "params": { "path": "graphics.shadow_quality", "value": ms(quality * 0.5) }
                }),
                _ => json!({ "doc": GUIDE }),
            };
            causes.push(Cause {
                id: "shadow_cascades",
                area: "render",
                evidence: json!({
                    "cascade": 3,
                    "ms_mean": ms(far),
                    "share": ms(share),
                }),
                text: format!(
                    "The farthest shadow cascade averages {:.1} ms ({:.0}% of the shadow pass) in a {:.1} ms frame.",
                    far,
                    share * 100.0,
                    frame_p50
                ),
                change,
                saving_low: Some(far * 0.5),
                saving_high: Some(far),
                confidence: side_confidence("render", bound, "medium"),
                spike_ms: None,
                claims: vec![("cascade:3", far)],
                measured_ms: None,
                frame_before: None,
                frame_after: None,
                verify_skipped: None,
                estimate: "modeled",
            });
            return;
        }
    }
    let shadow = mean(
        &frames
            .iter()
            .filter(|frame| frame.passes_reported)
            .map(|frame| frame.shadow_pass_ms)
            .collect::<Vec<_>>(),
    );
    if shadow < MIN_CAUSE_MS {
        return;
    }
    causes.push(Cause {
        id: "shadow_cascades",
        area: "render",
        evidence: json!({ "pass": "shadows", "ms_mean": ms(shadow) }),
        text: "Shadow passes have no per-cascade times, so this rule does not estimate a saving.".to_string(),
        change: json!({ "doc": GUIDE }),
        saving_low: None,
        saving_high: None,
        confidence: "low",
        spike_ms: None,
        claims: Vec::new(),
        measured_ms: None,
        frame_before: None,
        frame_after: None,
        verify_skipped: None,
        estimate: "modeled",
    });
}

fn push_pipelines(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    let spikes = frames
        .iter()
        .filter(|frame| frame.pipeline_create)
        .collect::<Vec<_>>();
    if spikes.is_empty() {
        return;
    }
    let spike_ms = spikes.iter().map(|frame| frame.frame_ms).fold(0.0_f32, f32::max);
    causes.push(Cause {
        id: "pipeline_create_in_frame",
        area: "render",
        evidence: json!({ "spikes": spikes.len(), "ms_max": ms(spike_ms) }),
        text: format!(
            "{} frame{} created pipelines during the window; the longest of those frames is {:.1} ms. That is a spike, not a steady saving.",
            spikes.len(),
            if spikes.len() == 1 { "" } else { "s" },
            spike_ms
        ),
        change: json!({ "doc": PIPELINE_DOC }),
        saving_low: None,
        saving_high: None,
        confidence: side_confidence("render", bound, "high"),
        spike_ms: Some(spike_ms),
        claims: Vec::new(),
        measured_ms: None,
        frame_before: None,
        frame_after: None,
        verify_skipped: None,
        estimate: "modeled",
    });
}

fn push_entity_spans(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    let paired = frames
        .iter()
        .filter(|frame| frame.entities.is_some())
        .collect::<Vec<_>>();
    if paired.len() < MIN_FRAMES {
        return;
    }
    let mut names = BTreeSet::new();
    for frame in &paired {
        for (name, _) in &frame.spans {
            names.insert(name.clone());
        }
    }
    for name in names {
        let mut counts = Vec::new();
        let mut times = Vec::new();
        for frame in &paired {
            let Some(entities) = frame.entities else {
                continue;
            };
            let Some((_, span_ms)) = frame.spans.iter().find(|(span, _)| span == &name) else {
                continue;
            };
            counts.push(entities as f32);
            times.push(*span_ms);
        }
        if counts.len() < MIN_FRAMES {
            continue;
        }
        let Some(correlation) = pearson(&counts, &times) else {
            continue;
        };
        if correlation < ENTITY_CORRELATION {
            continue;
        }
        let Some(slope) = slope_per_x(&counts, &times) else {
            continue;
        };
        if slope <= 0.0 {
            continue;
        }
        let mean_count = mean(&counts);
        let excess = (mean_count - ENTITY_BUDGET).max(0.0);
        if excess <= 0.0 {
            continue;
        }
        let saving = slope * excess;
        if saving < MIN_CAUSE_MS {
            continue;
        }
        let mean_ms = mean(&times);
        causes.push(Cause {
            id: "cpu_span_per_entity",
            area: "cpu",
            evidence: json!({
                "span": name,
                "ms_mean": ms(mean_ms),
                "entities_mean": ms(mean_count),
                "budget": ENTITY_BUDGET as u32,
                "correlation": ms(correlation),
                "ms_per_entity": ms(slope),
            }),
            text: format!(
                "{name} tracks entity count (correlation {:.2}) at {:.4} ms each. Above the budget of {:.0} entities that is {:.1} ms.",
                correlation, slope, ENTITY_BUDGET, saving
            ),
            change: json!({ "doc": GUIDE }),
            saving_low: Some(saving),
            saving_high: Some(saving),
            confidence: side_confidence(
                "cpu",
                bound,
                if correlation >= 0.95 { "high" } else { "medium" },
            ),
            spike_ms: None,
            claims: vec![("span", mean_ms)],
            measured_ms: None,
            frame_before: None,
            frame_after: None,
            verify_skipped: None,
            estimate: "modeled",
        });
    }
}

fn push_waits(frames: &[&AdviseFrame], bound: &str, causes: &mut Vec<Cause>) {
    if bound != "cpu" {
        return;
    }
    let waits = frames.iter().map(|frame| frame.wait_ms).collect::<Vec<_>>();
    let wait = mean(&waits);
    if wait < MIN_CAUSE_MS {
        return;
    }
    causes.push(Cause {
        id: "cpu_main_thread_wait",
        area: "cpu",
        evidence: json!({ "ms_mean": ms(wait) }),
        text: format!(
            "Main-thread waits average {:.1} ms in a CPU-bound frame. The high estimate is that wait; the low estimate is 0 because the work behind it may not move.",
            wait
        ),
        change: json!({ "doc": GUIDE }),
        saving_low: Some(0.0),
        saving_high: Some(wait),
        confidence: "medium",
        spike_ms: None,
        claims: vec![("wait", wait)],
        measured_ms: None,
        frame_before: None,
        frame_after: None,
        verify_skipped: None,
        estimate: "modeled",
    });
}

fn side_confidence(area: &str, bound: &str, base: &'static str) -> &'static str {
    let wrong = (area == "render" && bound == "cpu") || (area == "cpu" && bound == "gpu");
    if wrong { "low" } else { base }
}

fn pass_means(frames: &[&AdviseFrame]) -> BTreeMap<String, f32> {
    let mut sums = BTreeMap::<String, (f64, u32)>::new();
    for frame in frames {
        for (name, ms) in &frame.passes {
            let entry = sums.entry(name.clone()).or_insert((0.0, 0));
            entry.0 += f64::from(*ms);
            entry.1 += 1;
        }
    }
    sums.into_iter()
        .map(|(name, (sum, count))| (name, (sum / f64::from(count)) as f32))
        .collect()
}

fn band_for(frames: &[&AdviseFrame], pass: &str, mean_ms: f32, scale: f32, next: f32) -> Band {
    let mut areas = Vec::new();
    let mut times = Vec::new();
    for frame in frames {
        if !frame.passes_reported {
            continue;
        }
        let Some((_, pass_ms)) = frame.passes.iter().find(|(name, _)| name == pass) else {
            continue;
        };
        areas.push(frame.render_scale * frame.render_scale);
        times.push(*pass_ms);
    }
    if let (Some(correlation), Some(slope)) = (pearson(&areas, &times), slope_per_x(&areas, &times))
        && correlation >= SLOPE_CORRELATION
        && slope > 0.0
    {
        let current_area = scale * scale;
        let next_area = next * next;
        let center = slope * (current_area - next_area).max(0.0);
        return Band {
            low: center * 0.9,
            high: center * 1.1,
            sloped: true,
            next_scale: next,
        };
    }
    let fraction = if scale > 0.0 {
        1.0 - (next / scale) * (next / scale)
    } else {
        0.0
    };
    let center = mean_ms * fraction.max(0.0);
    Band {
        low: center * 0.75,
        high: center * 1.25,
        sloped: false,
        next_scale: next,
    }
}

fn next_lower_scale(scale: f32) -> Option<f32> {
    SCALE_LADDER
        .into_iter()
        .filter(|step| *step < scale - 0.005)
        .max_by(f32::total_cmp)
}

fn percentile(values: &[f32], p: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let rank = ((sorted.len() - 1) as f32 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn mean(values: &[f32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let sum = values.iter().map(|value| f64::from(*value)).sum::<f64>();
    (sum / values.len() as f64) as f32
}

fn pearson(xs: &[f32], ys: &[f32]) -> Option<f32> {
    if xs.len() != ys.len() || xs.len() < 3 {
        return None;
    }
    let n = xs.len() as f64;
    let mean_x = xs.iter().map(|value| f64::from(*value)).sum::<f64>() / n;
    let mean_y = ys.iter().map(|value| f64::from(*value)).sum::<f64>() / n;
    let mut cov = 0.0;
    let mut var_x = 0.0;
    let mut var_y = 0.0;
    for (x, y) in xs.iter().zip(ys) {
        let dx = f64::from(*x) - mean_x;
        let dy = f64::from(*y) - mean_y;
        cov += dx * dy;
        var_x += dx * dx;
        var_y += dy * dy;
    }
    if var_x <= f64::EPSILON || var_y <= f64::EPSILON {
        return None;
    }
    Some((cov / (var_x.sqrt() * var_y.sqrt())) as f32)
}

fn slope_per_x(xs: &[f32], ys: &[f32]) -> Option<f32> {
    if xs.len() != ys.len() || xs.len() < 3 {
        return None;
    }
    let n = xs.len() as f64;
    let mean_x = xs.iter().map(|value| f64::from(*value)).sum::<f64>() / n;
    let mean_y = ys.iter().map(|value| f64::from(*value)).sum::<f64>() / n;
    let mut cov = 0.0;
    let mut var_x = 0.0;
    for (x, y) in xs.iter().zip(ys) {
        let dx = f64::from(*x) - mean_x;
        cov += dx * (f64::from(*y) - mean_y);
        var_x += dx * dx;
    }
    if var_x <= f64::EPSILON {
        return None;
    }
    Some((cov / var_x) as f32)
}

fn ms(value: f32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    (f64::from(value) * 1000.0).round() / 1000.0
}

enum VerifyKind {
    Settings {
        path: String,
        value: Value,
        before: Option<Value>,
    },
    Ssgi {
        before_quarter: Option<bool>,
    },
}

struct VerifyStep {
    cause_index: usize,
    kind: VerifyKind,
    skipped: Option<&'static str>,
    before_p50: Option<f32>,
    after_p50: Option<f32>,
}

enum VerifyPhase {
    Probe,
    RecordBefore,
    Apply,
    Settle,
    RecordAfter,
    Revert,
    Done,
}

#[derive(Resource)]
struct AdviseSession {
    id: Value,
    reply: Sender<Response>,
    target_ms: f32,
    top: usize,
    kept_for_report: Vec<AdviseFrame>,
    causes: Vec<Cause>,
    steps: Vec<VerifyStep>,
    step_i: usize,
    phase: VerifyPhase,
    samples: Vec<f32>,
    attempts: u32,
    settle_left: u32,
    verify_frames: u32,
    pipelines: u64,
}

impl AdviseSession {
    /// Puts back the setting the current step changed, for a session that ends in the middle.
    fn revert_applied(&self, world: &mut World) {
        let applied = matches!(
            self.phase,
            VerifyPhase::Settle | VerifyPhase::RecordAfter | VerifyPhase::Revert
        );
        if applied && let Some(step) = self.steps.get(self.step_i) {
            let _ = revert_step(world, step);
        }
    }

    fn abandoned(&self) -> bool {
        crate::server::take_abandoned(&self.reply)
    }

    fn finished(&self) -> bool {
        matches!(self.phase, VerifyPhase::Done) || self.step_i >= self.steps.len()
    }

    fn drain_transitions(&mut self, world: &mut World) {
        loop {
            if self.finished() {
                self.phase = VerifyPhase::Done;
                return;
            }
            match self.phase {
                VerifyPhase::Probe => {
                    let index = self.step_i;
                    match probe_step(world, &self.steps[index]) {
                        Ok(kind) => {
                            self.steps[index].kind = kind;
                            self.phase = VerifyPhase::RecordBefore;
                            self.samples.clear();
                            self.attempts = 0;
                        }
                        Err(reason) => {
                            self.steps[index].skipped = Some(reason);
                            self.step_i += 1;
                            if self.step_i >= self.steps.len() {
                                self.phase = VerifyPhase::Done;
                            }
                        }
                    }
                }
                VerifyPhase::Apply => {
                    if let Err(reason) = apply_step(world, &mut self.steps[self.step_i]) {
                        self.steps[self.step_i].skipped = Some(reason);
                        let _ = revert_step(world, &self.steps[self.step_i]);
                        self.step_i += 1;
                        self.phase = if self.step_i >= self.steps.len() {
                            VerifyPhase::Done
                        } else {
                            VerifyPhase::Probe
                        };
                    } else {
                        self.phase = VerifyPhase::Settle;
                        self.settle_left = SETTLE_FRAMES;
                    }
                }
                VerifyPhase::Revert => {
                    let _ = revert_step(world, &self.steps[self.step_i]);
                    self.step_i += 1;
                    self.phase = if self.step_i >= self.steps.len() {
                        VerifyPhase::Done
                    } else {
                        VerifyPhase::Probe
                    };
                }
                VerifyPhase::RecordBefore
                | VerifyPhase::RecordAfter
                | VerifyPhase::Settle
                | VerifyPhase::Done => {
                    return;
                }
            }
        }
    }

    fn push_frame(&mut self, frame: ObservedFrame) {
        if self.finished() {
            return;
        }
        match self.phase {
            VerifyPhase::Settle => {
                self.settle_left = self.settle_left.saturating_sub(1);
                if self.settle_left == 0 {
                    self.phase = VerifyPhase::RecordAfter;
                    self.samples.clear();
                    self.attempts = 0;
                }
            }
            VerifyPhase::RecordBefore | VerifyPhase::RecordAfter => {
                let after = matches!(self.phase, VerifyPhase::RecordAfter);
                self.attempts = self.attempts.saturating_add(1);
                let cap = self.verify_frames.saturating_mul(RECORD_ATTEMPT_FACTOR);
                if !frame.drop {
                    self.samples.push(frame.frame_ms);
                }
                let filled = self.samples.len() as u32 >= self.verify_frames;
                let exhausted = self.attempts >= cap;
                if !filled && !exhausted {
                    return;
                }
                if self.samples.len() < MIN_FRAMES {
                    self.steps[self.step_i].skipped = Some("not_enough_frames");
                    self.phase = if after {
                        VerifyPhase::Revert
                    } else {
                        VerifyPhase::Probe
                    };
                    if !after {
                        self.step_i += 1;
                        if self.step_i >= self.steps.len() {
                            self.phase = VerifyPhase::Done;
                        }
                    }
                    return;
                }
                let p50 = percentile(&self.samples, 0.5);
                if after {
                    self.steps[self.step_i].after_p50 = Some(p50);
                    self.phase = VerifyPhase::Revert;
                } else {
                    self.steps[self.step_i].before_p50 = Some(p50);
                    self.phase = VerifyPhase::Apply;
                }
            }
            _ => {}
        }
    }

    fn reply_now(mut self) {
        self.write_measurements();
        let kept_refs = self.kept_for_report.iter().collect::<Vec<_>>();
        let body = report_json(&kept_refs, self.target_ms, self.top, &self.causes);
        let _ = self.reply.send(Response::ok(self.id, body));
    }

    fn write_measurements(&mut self) {
        for step in &self.steps {
            let Some(cause) = self.causes.get_mut(step.cause_index) else {
                continue;
            };
            if let Some(reason) = step.skipped {
                cause.verify_skipped = Some(reason);
                continue;
            }
            if let (Some(before), Some(after)) = (step.before_p50, step.after_p50) {
                cause.measured_ms = Some(before - after);
                cause.frame_before = Some(before);
                cause.frame_after = Some(after);
                cause.estimate = "measured";
            }
        }
    }
}

struct ObservedFrame {
    frame_ms: f32,
    drop: bool,
}

fn observe_frame(world: &World, session: &mut AdviseSession) -> ObservedFrame {
    let frame_ms = world
        .get_resource::<regia_app::RealTime>()
        .map(|time| time.raw_delta().as_secs_f32() * 1000.0)
        .or_else(|| {
            world
                .get_resource::<Time>()
                .map(|time| time.delta_secs() * 1000.0)
        })
        .unwrap_or(0.0);
    let streaming = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .is_some_and(|renderer| renderer.0.texture_streaming_held());
    let pipelines = pipeline_count();
    let created = pipelines > session.pipelines;
    session.pipelines = pipelines;
    ObservedFrame {
        frame_ms,
        drop: streaming || created,
    }
}

fn verify_steps(causes: &[Cause]) -> Vec<VerifyStep> {
    let mut steps = Vec::new();
    for (index, cause) in causes.iter().enumerate() {
        if steps.len() >= MAX_VERIFY_CAUSES {
            break;
        }
        let Some(method) = cause.change.get("method").and_then(Value::as_str) else {
            continue;
        };
        let kind = match method {
            "settings.set" => {
                let path = cause
                    .change
                    .pointer("/params/path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if path.is_empty() {
                    continue;
                }
                VerifyKind::Settings {
                    path,
                    value: cause
                        .change
                        .pointer("/params/value")
                        .cloned()
                        .unwrap_or(Value::Null),
                    before: None,
                }
            }
            "render.set_ssgi_gather" => VerifyKind::Ssgi { before_quarter: None },
            _ => continue,
        };
        steps.push(VerifyStep {
            cause_index: index,
            kind,
            skipped: None,
            before_p50: None,
            after_p50: None,
        });
    }
    steps
}

fn probe_step(world: &mut World, step: &VerifyStep) -> Result<VerifyKind, &'static str> {
    match &step.kind {
        VerifyKind::Settings { path, value, .. } => {
            let probed = crate::framework::settings_set(
                world,
                &json!({ "path": path, "value": value, "dry_run": true }),
            )
            .map_err(|_| "not_revertible")?;
            let before = probed.get("before").cloned().unwrap_or(Value::Null);
            let back = crate::framework::settings_set(
                world,
                &json!({ "path": path, "value": before, "dry_run": true }),
            )
            .map_err(|_| "not_revertible")?;
            let after = back.get("after").cloned().unwrap_or(Value::Null);
            if after != before {
                return Err("not_revertible");
            }
            Ok(VerifyKind::Settings {
                path: path.clone(),
                value: value.clone(),
                before: Some(before),
            })
        }
        VerifyKind::Ssgi { .. } => {
            if world.get_resource::<regia_render::RenderSettings>().is_none() {
                return Err("not_revertible");
            }
            Ok(VerifyKind::Ssgi {
                before_quarter: Some(regia_render::ssgi_quarter_gather()),
            })
        }
    }
}

fn apply_step(world: &mut World, step: &mut VerifyStep) -> Result<(), &'static str> {
    match &step.kind {
        VerifyKind::Settings { path, value, before } if before.is_some() => {
            crate::framework::settings_set(world, &json!({ "path": path, "value": value }))
                .map_err(|_| "not_revertible")?;
            Ok(())
        }
        VerifyKind::Ssgi {
            before_quarter: Some(_),
        } => {
            crate::dynamic_gi::set_ssgi_gather(world, &json!({ "step": 4 })).map_err(|_| "not_revertible")?;
            Ok(())
        }
        _ => Err("not_revertible"),
    }
}

fn revert_step(world: &mut World, step: &VerifyStep) -> Result<(), &'static str> {
    match &step.kind {
        VerifyKind::Settings {
            path,
            before: Some(before),
            ..
        } => {
            crate::framework::settings_set(world, &json!({ "path": path, "value": before }))
                .map_err(|_| "not_revertible")?;
            Ok(())
        }
        VerifyKind::Ssgi {
            before_quarter: Some(on),
        } => {
            let step = if *on { 4 } else { 2 };
            crate::dynamic_gi::set_ssgi_gather(world, &json!({ "step": step }))
                .map_err(|_| "not_revertible")?;
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Scripted verify over an in-memory settings map. The map is the settings registry for the test:
/// a sticky path cannot be written back and is never changed.
#[cfg(test)]
fn scripted_verify(
    frames: &[AdviseFrame],
    _verify_frames: u32,
    mut settings: BTreeMap<String, Value>,
    sticky: &BTreeSet<String>,
    before_ms: f32,
    after_ms: f32,
) -> (Value, BTreeMap<String, Value>, Option<BTreeMap<String, Value>>) {
    let kept = frames.iter().filter(|frame| !frame.drop).collect::<Vec<_>>();
    let mut causes = rank_causes(&kept);
    rank_list(&mut causes);
    causes.truncate(DEFAULT_TOP);
    let mut steps = verify_steps(&causes);
    let mut mid = None;
    for step in &mut steps {
        match &mut step.kind {
            VerifyKind::Settings { path, value, before } => {
                if sticky.contains(path) {
                    step.skipped = Some("not_revertible");
                    continue;
                }
                let saved = settings.get(path).cloned().unwrap_or(Value::Null);
                *before = Some(saved.clone());
                settings.insert(path.clone(), value.clone());
                if mid.is_none() {
                    mid = Some(settings.clone());
                }
                step.before_p50 = Some(before_ms);
                step.after_p50 = Some(after_ms);
                settings.insert(path.clone(), saved);
            }
            VerifyKind::Ssgi { .. } => {
                step.skipped = Some("not_revertible");
            }
        }
    }
    for step in &steps {
        if let Some(cause) = causes.get_mut(step.cause_index) {
            if let Some(reason) = step.skipped {
                cause.verify_skipped = Some(reason);
            } else if let (Some(before), Some(after)) = (step.before_p50, step.after_p50) {
                cause.measured_ms = Some(before - after);
                cause.frame_before = Some(before);
                cause.frame_after = Some(after);
                cause.estimate = "measured";
            }
        }
    }
    let report = report_json(&kept, DEFAULT_TARGET_MS, DEFAULT_TOP, &causes);
    (report, settings, mid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat_frame() -> AdviseFrame {
        AdviseFrame {
            frame_ms: 10.0,
            gpu_ms: 5.0,
            gpu_known: true,
            present_ms: 0.2,
            present_known: true,
            wait_ms: 0.0,
            vsync: false,
            render_scale: 1.0,
            spans: vec![("sim".into(), 1.0)],
            entities: Some(100),
            ..AdviseFrame::default()
        }
    }

    fn sample(frame: AdviseFrame) -> Vec<AdviseFrame> {
        vec![frame; 40]
    }

    fn ids(frames: &[AdviseFrame]) -> Vec<&'static str> {
        let kept = frames.iter().collect::<Vec<_>>();
        rank_causes(&kept).into_iter().map(|cause| cause.id).collect()
    }

    fn report(frames: &[AdviseFrame]) -> Value {
        let kept = frames.iter().collect::<Vec<_>>();
        let causes = rank_causes(&kept);
        report_json(&kept, DEFAULT_TARGET_MS, DEFAULT_TOP, &causes)
    }

    #[test]
    fn each_rule_fires_on_its_plant_and_stays_silent_on_a_flat_history() {
        let flat = sample(flat_frame());
        assert!(ids(&flat).is_empty(), "{:?}", ids(&flat));

        let mut resolution = flat_frame();
        resolution.frame_ms = 22.0;
        resolution.gpu_ms = 21.0;
        resolution.passes_reported = true;
        resolution.passes = vec![("ssgi".into(), 6.0), ("forward".into(), 1.0)];
        let resolution_ids = ids(&sample(resolution));
        assert_eq!(resolution_ids.first().copied(), Some("gpu_pass_resolution"));

        let mut feature = flat_frame();
        feature.frame_ms = 22.0;
        feature.gpu_ms = 21.0;
        feature.passes_reported = true;
        feature.render_scale = 1.0 / 3.0;
        feature.passes = vec![("gi probes".into(), 4.0)];
        assert!(ids(&sample(feature)).contains(&"gpu_feature_off"));

        let mut shadows = flat_frame();
        shadows.frame_ms = 22.0;
        shadows.gpu_ms = 21.0;
        shadows.passes_reported = true;
        shadows.shadow_pass_ms = 4.0;
        shadows.shadow_cascades_ms = Some([0.4, 0.6, 0.8, 1.8]);
        shadows.shadow_quality = Some(1.0);
        assert!(ids(&sample(shadows.clone())).contains(&"shadow_cascades"));

        let mut no_split = shadows;
        no_split.shadow_cascades_ms = None;
        let no_split_ids = ids(&sample(no_split.clone()));
        assert!(no_split_ids.contains(&"shadow_cascades"));
        let answer = report(&sample(no_split));
        let cause = &answer["causes"][0];
        assert!(cause.get("saving_ms").is_none());
        assert_eq!(cause["confidence"], "low");

        let pipeline = flat_frame();
        let mut pipeline_frames = sample(pipeline);
        for frame in pipeline_frames.iter_mut().take(3) {
            frame.pipeline_create = true;
            frame.frame_ms = 41.0;
        }
        assert!(ids(&pipeline_frames).contains(&"pipeline_create_in_frame"));
        let pipeline_answer = report(&pipeline_frames);
        let spike = pipeline_answer["causes"]
            .as_array()
            .and_then(|causes| {
                causes
                    .iter()
                    .find(|cause| cause["id"] == "pipeline_create_in_frame")
            })
            .expect("pipeline cause");
        assert!(spike.get("saving_ms").is_none());
        assert_eq!(spike["spike_ms"], 41.0);

        let mut wait = flat_frame();
        wait.frame_ms = 20.0;
        wait.gpu_ms = 4.0;
        wait.wait_ms = 6.0;
        assert!(ids(&sample(wait)).contains(&"cpu_main_thread_wait"));

        let mut present = flat_frame();
        present.frame_ms = 16.7;
        present.gpu_ms = 2.0;
        present.present_ms = 12.0;
        present.vsync = true;
        let present_answer = report(&sample(present));
        assert_eq!(present_answer["bound"], "present");
        let causes = present_answer["causes"].as_array().expect("causes");
        assert_eq!(causes.len(), 1);
        assert_eq!(causes[0]["id"], "present_bound");
        assert!(causes.iter().all(|cause| cause.get("saving_ms").is_none()));
    }

    #[test]
    fn a_planted_entity_span_ranks_first_and_its_saving_contains_the_cost() {
        let counts = [1000.0_f32, 1500.0, 2000.0, 2500.0, 3000.0];
        let frames = (0..40)
            .map(|index| {
                let entities = counts[index % counts.len()];
                AdviseFrame {
                    frame_ms: 3.0 * entities / 1000.0 + 2.0,
                    gpu_ms: 0.0,
                    gpu_known: false,
                    spans: vec![("sim".into(), 3.0 * entities / 1000.0)],
                    entities: Some(entities as u32),
                    render_scale: 1.0,
                    ..AdviseFrame::default()
                }
            })
            .collect::<Vec<_>>();
        let answer = report(&frames);
        let first = &answer["causes"][0];
        assert_eq!(first["id"], "cpu_span_per_entity");
        let low = first["saving_ms"]["low"].as_f64().expect("low");
        let high = first["saving_ms"]["high"].as_f64().expect("high");
        assert!(
            (low..=high).contains(&3.0),
            "saving {low}..={high} should contain the planted 3 ms"
        );
    }

    #[test]
    fn a_cpu_cause_in_a_gpu_bound_frame_is_low_confidence() {
        let counts = [1000.0_f32, 1500.0, 2000.0, 2500.0, 3000.0];
        let frames = (0..40)
            .map(|index| {
                let entities = counts[index % counts.len()];
                AdviseFrame {
                    frame_ms: 20.0,
                    gpu_ms: 19.0,
                    gpu_known: true,
                    spans: vec![("sim".into(), 3.0 * entities / 1000.0)],
                    entities: Some(entities as u32),
                    ..AdviseFrame::default()
                }
            })
            .collect::<Vec<_>>();
        let answer = report(&frames);
        assert_eq!(answer["bound"], "gpu");
        let cause = answer["causes"]
            .as_array()
            .and_then(|causes| causes.iter().find(|cause| cause["id"] == "cpu_span_per_entity"))
            .expect("entity cause");
        assert_eq!(cause["confidence"], "low");
    }

    #[test]
    fn resolution_saving_uses_area_when_the_pass_tracks_pixels() {
        let frames = (0..40usize)
            .map(|index| {
                let scale = if index.is_multiple_of(2) { 1.0 } else { 0.5 };
                AdviseFrame {
                    frame_ms: 22.0,
                    gpu_ms: 21.0,
                    gpu_known: true,
                    passes_reported: true,
                    passes: vec![("forward".into(), 8.0 * scale * scale)],
                    render_scale: scale,
                    ..AdviseFrame::default()
                }
            })
            .collect::<Vec<_>>();
        let answer = report(&frames);
        let cause = &answer["causes"][0];
        assert_eq!(cause["id"], "gpu_pass_resolution");
        assert_eq!(cause["confidence"], "high");
        assert!(cause["saving_ms"]["high"].as_f64().unwrap_or(0.0) > 0.0);
    }

    #[test]
    fn bad_params_and_a_short_history_use_the_spec_codes() {
        let mut world = World::new();
        let bad = advise(&mut world, &json!({ "frames": 10 })).expect_err("short window");
        assert_eq!(
            bad.data.as_ref().and_then(|data| data.get("code")),
            Some(&json!("profiler_advise_bad_params"))
        );
        let bad_target = advise(&mut world, &json!({ "target_ms": -1.0 })).expect_err("negative");
        assert_eq!(
            bad_target.data.as_ref().and_then(|data| data.get("reason")),
            Some(&json!("profiler_advise_bad_params"))
        );
        world.insert_resource(AdvisePlant {
            frames: sample(flat_frame())[..10].to_vec(),
        });
        let missing = advise(&mut world, &json!({})).expect_err("too few frames");
        assert_eq!(
            missing.data.as_ref().and_then(|data| data.get("code")),
            Some(&json!("profiler_no_frames"))
        );
    }

    #[test]
    fn advise_returns_ranked_causes_and_verify_restores_scripted_settings() {
        let mut frame = flat_frame();
        frame.frame_ms = 22.0;
        frame.gpu_ms = 21.0;
        frame.passes_reported = true;
        frame.passes = vec![("forward".into(), 8.0)];
        frame.render_scale = 1.0;
        let frames = sample(frame);
        let mut world = World::new();
        world.insert_resource(AdvisePlant {
            frames: frames.clone(),
        });
        let answer = advise(&mut world, &json!({ "top": 4 })).expect("advise");
        assert_eq!(answer["causes"][0]["id"], "gpu_pass_resolution");
        assert!(answer["unexplained_ms"].as_f64().is_some());

        let mut settings = BTreeMap::new();
        settings.insert("graphics.render_scale".into(), Value::Null);
        let start = settings.clone();
        let (verified, end, mid) = scripted_verify(&frames, 30, settings, &BTreeSet::new(), 22.0, 16.0);
        assert_eq!(end, start);
        let applied = mid.expect("the change was applied");
        assert_eq!(
            applied.get("graphics.render_scale").and_then(Value::as_f64),
            Some(0.75)
        );
        let cause = &verified["causes"][0];
        assert_eq!(cause["estimate"], "measured");
        assert_eq!(cause["measured_ms"], 6.0);
        assert_eq!(cause["frame_ms_before"]["p50"], 22.0);
        assert_eq!(cause["frame_ms_after"]["p50"], 16.0);

        let mut sticky = BTreeSet::new();
        sticky.insert("graphics.render_scale".into());
        let (skipped, end, mid) = scripted_verify(&frames, 30, start.clone(), &sticky, 22.0, 16.0);
        assert_eq!(end, start);
        assert!(mid.is_none());
        assert_eq!(skipped["causes"][0]["verify_skipped"], "not_revertible");
    }

    #[test]
    fn a_second_verify_is_busy_and_a_read_only_profile_cannot_start_one() {
        let mut frame = flat_frame();
        frame.frame_ms = 22.0;
        frame.gpu_ms = 21.0;
        frame.passes_reported = true;
        frame.passes = vec![("forward".into(), 8.0)];
        let mut world = World::new();
        world.insert_resource(AdvisePlant {
            frames: sample(frame),
        });
        world.insert_resource(crate::safety::AgentPermissions {
            config: crate::safety::AgentConfig {
                permissions: std::iter::once("read".to_string()).collect(),
                ..crate::safety::AgentConfig::default()
            },
            source: None,
        });
        let denied = advise(&mut world, &json!({ "verify": true })).expect_err("read only");
        assert_eq!(
            denied.data.as_ref().and_then(|data| data.get("code")),
            Some(&json!("F0012"))
        );

        world.insert_resource(crate::safety::AgentPermissions::default());
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let started = start(
            &mut world,
            &json!({ "verify": true, "verify_frames": 30 }),
            json!(1),
            tx,
        )
        .expect("start");
        assert!(matches!(started, AdviseStart::Later));
        let (tx2, _rx2) = crossbeam_channel::bounded(1);
        let busy = start(
            &mut world,
            &json!({ "verify": true, "verify_frames": 30 }),
            json!(2),
            tx2,
        )
        .expect_err("busy");
        assert_eq!(
            busy.data.as_ref().and_then(|data| data.get("code")),
            Some(&json!("profiler_verify_busy"))
        );
    }

    #[test]
    fn verify_restores_render_scale_on_a_settings_app() {
        let mut app = App::new();
        // None keeps the check in memory. The plugin reads the path while it builds.
        app.insert_resource(regia_framework::settings::SettingsPath(None))
            .add_plugins((MinimalPlugins, regia_framework::settings::SettingsPlugin));
        app.update();
        let before = app
            .world()
            .resource::<regia_framework::settings::GameSettings>()
            .clone();
        let mut frame = flat_frame();
        frame.frame_ms = 22.0;
        frame.gpu_ms = 21.0;
        frame.passes_reported = true;
        frame.passes = vec![("forward".into(), 8.0)];
        frame.render_scale = 1.0;
        app.insert_resource(AdvisePlant {
            frames: sample(frame),
        });
        app.insert_resource(crate::safety::AgentPermissions::default());
        let (tx, rx) = crossbeam_channel::bounded(1);
        let started = start(
            app.world_mut(),
            &json!({ "verify": true, "verify_frames": 30 }),
            json!(1),
            tx,
        )
        .expect("start");
        assert!(matches!(started, AdviseStart::Later));
        for _ in 0..400 {
            if app.world().get_resource::<AdviseSession>().is_none() {
                break;
            }
            app.world_mut()
                .resource_mut::<RealTime>()
                .advance_by(std::time::Duration::from_millis(16));
            advance_advise_verify(app.world_mut());
        }
        assert!(
            app.world().get_resource::<AdviseSession>().is_none(),
            "verify did not finish"
        );
        let after = app
            .world()
            .resource::<regia_framework::settings::GameSettings>()
            .clone();
        assert_eq!(before, after);
        let reply = rx.try_recv().expect("reply");
        assert!(reply.error.is_none(), "{reply:?}");
        let body = reply.result.expect("body");
        assert_eq!(body["causes"][0]["id"], "gpu_pass_resolution");
    }

    #[test]
    fn cause_lines_list_rank_id_and_saving() {
        let mut frame = flat_frame();
        frame.frame_ms = 22.0;
        frame.gpu_ms = 21.0;
        frame.passes_reported = true;
        frame.passes = vec![("forward".into(), 8.0)];
        let answer = report(&sample(frame));
        let lines = cause_lines(&answer);
        assert!(lines[0].contains("gpu_pass_resolution"), "{}", lines[0]);
        assert!(lines[0].starts_with('1'), "{}", lines[0]);
    }

    /// 2560×1440 lab frame on one card. The first cause is a pixel-scaled pass, and that
    /// pass's measured drop at the next scale step sits in the modeled band.
    #[test]
    #[ignore = "one GPU card: rig-slot.sh --card testhost"]
    fn resolution_cause_on_one_card_stays_inside_the_modeled_band() {
        let device = regia_render::RenderDevice::headless().expect("headless device");
        let card = device.adapter.get_info().name;
        let scene = card_scene();
        let native = card_samples(&device, &scene, 1000);
        let stepped = card_samples(&device, &scene, 750);
        assert!(
            native.len() >= 4 && stepped.len() >= 4,
            "timestamps did not resolve on {card}: native {} stepped {}",
            native.len(),
            stepped.len()
        );
        let frame_ms = percentile(
            &native.iter().map(|sample| sample.frame_ms).collect::<Vec<_>>(),
            0.5,
        );
        let passes = native[0]
            .passes()
            .into_iter()
            .map(|(name, _)| (name.to_string(), median_named(&native, name)))
            .collect::<Vec<_>>();
        let mut planted = AdviseFrame {
            frame_ms,
            gpu_ms: frame_ms,
            gpu_known: true,
            passes_reported: true,
            passes,
            shadow_pass_ms: median_named(&native, "shadows"),
            render_scale: 1.0,
            ..AdviseFrame::default()
        };
        let cascade_rows = native
            .iter()
            .map(|sample| sample.shadow_kind_ms)
            .collect::<Vec<_>>();
        if cascade_rows.iter().any(|row| row.iter().any(|ms| *ms > 0.0)) {
            planted.shadow_cascades_ms = Some([
                percentile(&cascade_rows.iter().map(|row| row[0]).collect::<Vec<_>>(), 0.5),
                percentile(&cascade_rows.iter().map(|row| row[1]).collect::<Vec<_>>(), 0.5),
                percentile(&cascade_rows.iter().map(|row| row[2]).collect::<Vec<_>>(), 0.5),
                percentile(&cascade_rows.iter().map(|row| row[3]).collect::<Vec<_>>(), 0.5),
            ]);
        }
        let mut world = World::new();
        world.insert_resource(AdvisePlant {
            frames: sample(planted),
        });
        let answer = advise(&mut world, &json!({ "top": 8 })).expect("advise");
        let cause = &answer["causes"][0];
        assert_eq!(answer["bound"], "gpu", "{answer}");
        assert_eq!(cause["id"], "gpu_pass_resolution", "{answer}");
        let pass = cause["evidence"]["pass"].as_str().expect("pass name");
        let before = median_named(&native, pass);
        let after = median_named(&stepped, pass);
        let delta = f64::from(before - after);
        let low = cause["saving_ms"]["low"].as_f64().expect("saving low");
        let high = cause["saving_ms"]["high"].as_f64().expect("saving high");
        eprintln!(
            "advise card {card} pass {pass} before {before:.3} ms after {after:.3} ms delta {delta:.3} band {low:.3}..={high:.3}"
        );
        assert!(
            delta >= low && delta <= high,
            "pass {pass} on {card} moved {delta:.3} ms, modeled {low:.3}..={high:.3}"
        );
    }

    fn card_scene() -> regia_render::LabScene {
        let normal = [0.0, 1.0, 0.0];
        let vertex = |position: [f32; 3], uv: [f32; 2]| {
            regia_render::LabVertex::from_pos_normal_uv(position, normal, uv)
        };
        regia_render::LabScene {
            width: 2560,
            height: 1440,
            eye: [0.0, 4.0, 8.0],
            target: [0.0, 0.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 200.0,
            depth_prepass: true,
            directional_shadows: true,
            ibl: true,
            exposure_ev: 14.0,
            ambient_lux: 8_000.0,
            double_sided: false,
            post: Some(regia_render::PostSettings::default()),
            directional: regia_render::DirectionalLightUniform::new([0.3, -1.0, -0.4], [1.0; 3], 100_000.0),
            local_lights: Vec::new(),
            materials: vec![regia_render::LabMaterial::default()],
            meshes: vec![regia_render::LabMesh {
                vertices: vec![
                    vertex([-20.0, 0.0, -20.0], [0.0, 0.0]),
                    vertex([20.0, 0.0, -20.0], [1.0, 0.0]),
                    vertex([20.0, 0.0, 20.0], [1.0, 1.0]),
                    vertex([-20.0, 0.0, 20.0], [0.0, 1.0]),
                ],
                indices: vec![0, 1, 2, 0, 2, 3],
                ..regia_render::LabMesh::unskinned()
            }],
        }
    }

    fn card_samples(
        device: &regia_render::RenderDevice,
        scene: &regia_render::LabScene,
        permille: u16,
    ) -> Vec<regia_render::GpuTimings> {
        let mut quality = regia_render::FrameQuality::LAB;
        quality.render_scale_permille = permille;
        quality.ssao = regia_render::SsaoMode::GtaoFull;
        let mut renderer = regia_render::FrameRenderer::new();
        // Offscreen frames do not turn the timer on by themselves. The pixel read then
        // publishes the stamps of the frame it just waited for.
        renderer.set_gpu_timing(device, true);
        let mut kept = Vec::new();
        for index in 0..11usize {
            let frame = scene.as_frame_scene_with_quality(quality);
            renderer
                .render_offscreen(device, &frame)
                .expect("offscreen frame");
            if index >= 3 {
                let timings = renderer.gpu_timings();
                if timings.frame_ms > 0.0 {
                    kept.push(timings);
                }
            }
        }
        kept
    }

    fn median_named(samples: &[regia_render::GpuTimings], name: &str) -> f32 {
        let values = samples
            .iter()
            .map(|sample| {
                sample
                    .passes()
                    .into_iter()
                    .find(|(pass, _)| *pass == name)
                    .map(|(_, ms)| ms)
                    .unwrap_or(0.0)
            })
            .collect::<Vec<_>>();
        percentile(&values, 0.5)
    }

    /// A caller that goes away in the middle of a step leaves the settings as it found them,
    /// whether the next frame or the next verify notices.
    #[test]
    fn an_abandoned_verify_puts_the_setting_back() {
        for restart in [false, true] {
            let mut app = App::new();
            app.insert_resource(regia_framework::settings::SettingsPath(None))
                .add_plugins((MinimalPlugins, regia_framework::settings::SettingsPlugin));
            app.update();
            let settings = |app: &App| {
                app.world()
                    .resource::<regia_framework::settings::GameSettings>()
                    .clone()
            };
            let before = settings(&app);
            let mut frame = flat_frame();
            frame.frame_ms = 22.0;
            frame.gpu_ms = 21.0;
            frame.passes_reported = true;
            frame.passes = vec![("forward".into(), 8.0)];
            frame.render_scale = 1.0;
            app.insert_resource(AdvisePlant {
                frames: sample(frame),
            });
            app.insert_resource(crate::safety::AgentPermissions::default());
            let params = json!({ "verify": true, "verify_frames": 30 });
            let (tx, _rx) = crossbeam_channel::bounded(1);
            start(app.world_mut(), &params, json!(1), tx.clone()).expect("start");
            for _ in 0..400 {
                if settings(&app) != before {
                    break;
                }
                app.world_mut()
                    .resource_mut::<RealTime>()
                    .advance_by(std::time::Duration::from_millis(16));
                advance_advise_verify(app.world_mut());
            }
            assert_ne!(settings(&app), before, "the step was applied");
            crate::server::abandon(tx);
            if restart {
                let (tx, _rx) = crossbeam_channel::bounded(1);
                start(app.world_mut(), &params, json!(2), tx).expect("a new verify starts");
            } else {
                advance_advise_verify(app.world_mut());
                assert!(app.world().get_resource::<AdviseSession>().is_none());
            }
            assert_eq!(settings(&app), before, "restart {restart}");
        }
    }
}
