// SPDX-License-Identifier: MPL-2.0
//! `play.hitch_report` (`specs/27` § 5): the § 2.4 hitch metrics of the running app over the
//! next `seconds`, after a warm-up — frame-time percentiles against the median, frames over
//! 2 × p50, the longest frame, CPU and GPU percentiles, the renderer's frame-path device
//! calls (pipelines, bind groups, buffers, textures, blocking polls, inline sky bakes) and the
//! § 2.4 streaming waits (texture streaming held/backing-off frames and the render gate's
//! GPU-residency waits, in `streaming_waits`). `shared_build_waits` is this thread's
//! shared-object and compile-slot waits over the measured window (reported, not judged).
//!
//! The frame interval is [`RealTime::raw_delta`] (what a player sees, not clamped to
//! `MAX_DELTA`), and the warm-up and window are wall-clock seconds summed from it. CPU and GPU
//! times come from
//! [`regia_render::RuntimeRenderer`]; the report turns the renderer's GPU timestamps on for
//! its duration (when the device has `TIMESTAMP_QUERY`) and back off after, so `gpu` is `null`
//! only on devices without timestamp queries. Device calls are the
//! process-wide counters, so a create on any thread shows. `creates` names them: every
//! frame-path create after the warm-up by kind and label, with its first and last measured frame
//! (ADR-2303), read from the renderer's create ring once a frame. `blocking_poll_sites` names
//! where the window's blocking polls were called (`file:line`, ADR-4050). `drive` names a scripted drive:
//! the method inserts [`HitchDrive`] for the run so a game can start it, and removes it after.
//!
//! `work` is the frame's own cost, not its presented interval (ADR-4947): per measured frame, the
//! larger of the CPU work (the display pacer's newest [`FramePacingTrace`] row: the frame's cost
//! without the time blocked in the swapchain) and the GPU frame time. A vsync-paced interval can
//! never be shorter than the panel's refresh interval, so only `work` says whether the frame fits
//! its slot. It is `null` where no display pacer fills the trace (desktop, headless).

use crossbeam_channel::Sender;
use regia_app::RealTime;
use regia_app::prelude::*;
use regia_platform::frame_pacing::FramePacingTrace;
use regia_render::{HitchRecorder, HitchReport, HitchTargets};
use serde_json::{Value, json};

use crate::protocol::{Response, RpcError};

/// Present while `play.hitch_report` runs with a `drive`: the game starts the named scripted
/// drive (camera path, cuts, effects) when it sees this, and may stop when it is removed.
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct HitchDrive {
    /// The `drive` parameter.
    pub name: String,
}

/// Frame-path creates by kind and label, in order of first appearance.
#[derive(Default)]
struct CreateTally {
    /// `(kind, label, count, first measured frame, last measured frame)`.
    rows: Vec<(regia_render::FramePathKind, String, u64, usize, usize)>,
    /// Creates the renderer's ring overwrote before a frame read them (more than
    /// [`regia_render::RECENT_CREATES`] at once): counted, not named.
    dropped: u64,
    /// The newest create sequence number read.
    seq: u64,
}

impl CreateTally {
    /// Starts after every create so far (the warm-up's).
    fn starting_now() -> Self {
        Self {
            seq: regia_render::create_seq(),
            ..Self::default()
        }
    }

    /// Counts one create seen on measured frame `frame`.
    fn note(&mut self, kind: regia_render::FramePathKind, label: &str, frame: usize) {
        match self.rows.iter_mut().find(|row| row.0 == kind && row.1 == label) {
            Some(row) => {
                row.2 += 1;
                row.4 = frame;
            }
            None => self.rows.push((kind, label.to_owned(), 1, frame, frame)),
        }
    }

    /// Reads the creates since the last call into measured frame `frame`. Never allocates
    /// unless a new label appears.
    fn read(&mut self, frame: usize) {
        let mut ring = regia_render::create_buffer();
        let n = regia_render::recent_creates(self.seq, &mut ring);
        for record in &ring[..n] {
            // Sequence numbers are consecutive: a gap is what the ring overwrote.
            self.dropped += record.seq.saturating_sub(self.seq.saturating_add(1));
            self.seq = record.seq;
            self.note(record.kind, record.label(), frame);
        }
    }

    fn json(&self) -> Value {
        Value::Array(
            self.rows
                .iter()
                .map(|(kind, label, count, first, last)| {
                    json!({
                        "kind": kind_name(*kind),
                        "label": label,
                        "count": count,
                        "first_frame": first,
                        "last_frame": last,
                    })
                })
                .collect(),
        )
    }

    /// Pipeline creates after warm-up, one object per label: the frame it was first seen and
    /// the label the engine stored (never empty; a missing descriptor label is the call site,
    /// ADR-16432). Bind groups, buffers and textures stay in [`Self::json`] only.
    fn late_pipelines(&self) -> Value {
        Value::Array(
            self.rows
                .iter()
                .filter(|(kind, ..)| *kind == regia_render::FramePathKind::Pipeline)
                .map(|(_, label, _, first, _)| {
                    json!({
                        "label": label,
                        "frame": first,
                    })
                })
                .collect(),
        )
    }
}

/// `blocking_poll_sites`: where the measured window's blocking polls were called, most first
/// (ADR-4050). `site` is `file:line` of the `TrackedDevice::poll` call.
fn poll_sites_json(polls: &regia_render::BlockingPollSites) -> Value {
    let mut sites = polls.sites.clone();
    sites.sort_by_key(|s| std::cmp::Reverse(s.count));
    Value::Array(
        sites
            .iter()
            .map(|s| json!({ "site": format!("{}:{}", s.file, s.line), "count": s.count }))
            .collect(),
    )
}

/// The `kind` of a `creates` row.
fn kind_name(kind: regia_render::FramePathKind) -> &'static str {
    match kind {
        regia_render::FramePathKind::Pipeline => "pipeline",
        regia_render::FramePathKind::BindGroup => "bind_group",
        regia_render::FramePathKind::Buffer => "buffer",
        regia_render::FramePathKind::Texture => "texture",
        regia_render::FramePathKind::BlockingPoll => "blocking_poll",
    }
}

/// One running report.
struct Session {
    /// Exclude the interval that ended before this request was accepted.
    initial_elapsed: Option<std::time::Duration>,
    /// Wall-clock seconds since the start, summed from the unclamped frame times (the clamped
    /// `RealTime::elapsed` runs slow on a phone at 600 ms a frame, ADR-1749).
    elapsed_s: f64,
    warmup_s: f64,
    seconds: f64,
    /// Frames recorded when the warm-up ended (`None` while it runs).
    warmup_frames: Option<usize>,
    /// The creates after the warm-up (`None` while it runs).
    creates: Option<CreateTally>,
    /// Blocking-poll call sites when the warm-up ended (`None` while it runs, ADR-4050).
    poll_sites: Option<regia_render::BlockingPollSites>,
    recorder: HitchRecorder,
    /// Per recorded frame: its CPU work in ms from the display pacer's trace, `None` when no new
    /// trace row arrived for it (ADR-4947). Index matches `recorder.frames()`.
    cpu_work: Vec<Option<f32>>,
    /// `start_ns` of the newest trace row already counted.
    last_trace_start: Option<u64>,
    /// Renderer publications already consumed: each CPU and GPU sample is recorded once
    /// (KI-RN-026, ADR-10193).
    timing: FreshTimings,
    /// Per recorded frame: whether its CPU and GPU values are fresh publications. Index matches
    /// `recorder.frames()`.
    fresh: Vec<(bool, bool)>,
    /// Per recorded frame: the newest resolved GPU frame time, fresh or not (0 without one), for
    /// `work`, which pairs a frame's CPU work with the newest GPU time (ADR-4947).
    gpu_newest: Vec<f32>,
    /// The residency keeper's counters when the run started (`None` without a keeper).
    residency_start: Option<regia_core::residency::ResidencyStats>,
    /// The stream render gate's wait counters when the run started (`None` without the render
    /// plugin): deltas over the window are the § 2.4 streaming waits.
    stream_residency_start: Option<(u64, u64)>,
    /// This thread's [`regia_render::SharedBuildWaits`] when the warm-up ended (`None` while it
    /// runs). `shared_build_waits` in the reply is the delta over the measured window. The
    /// counters are thread-local, so the sample is the thread that advances the report.
    shared_waits_start: Option<regia_render::SharedBuildWaits>,
    /// Measured-window frames texture streaming ran held / backing off (ADR-2317, the § 2.4
    /// "no frame waits on a load" row of the hitch table).
    texture_held_frames: u64,
    texture_backing_off_frames: u64,
    /// Frames counted into `texture_*_frames` (the measured window).
    streaming_frames: u64,
    drive: Option<String>,
    /// The next `frame_gen_pacing` row to copy (`None` while the warm-up runs or without
    /// frame generation's pacer, ADR-10170).
    fg_next_seq: Option<u64>,
    /// The measured window's `frame_gen_pacing` rows, copied as they arrive (the pacer's ring
    /// keeps about 17 s).
    fg_rows: Vec<regia_render::frame_gen::FrameGenPacingRow>,
    /// The report switched GPU timing on and switches it off when done.
    timing_was_off: bool,
    /// [`regia_render::FrameWaits::seq`] already copied onto a recorded frame. The same
    /// publication again stores 0, not the previous acquire.
    last_wait_seq: u64,
    id: Value,
    reply: Sender<Response>,
}

/// The renderer publications a report has consumed (KI-RN-026, ADR-10193). A renderer publishes
/// a CPU sample per render and a GPU sample when a timestamp readback resolves, a frame or two
/// later; the getters keep returning the newest one, so a frame that rendered nothing or whose
/// readback is pending reads the previous sample again. Each publication (by `sample_id`, unique
/// in the process, so a replaced renderer's samples are new too) is taken once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FreshTimings {
    last_cpu: u64,
    last_gpu: u64,
}

impl FreshTimings {
    /// Starts after the publications already out, so a sample from before the request is not
    /// counted.
    fn after(cpu: &regia_render::FrameCpuTimings, gpu: &regia_render::GpuTimings) -> Self {
        Self {
            last_cpu: cpu.sample_id,
            last_gpu: gpu.sample_id,
        }
    }

    /// This frame's CPU and GPU values: `Some` for a publication not taken before, else `None`.
    fn take(
        &mut self,
        cpu: &regia_render::FrameCpuTimings,
        gpu: &regia_render::GpuTimings,
    ) -> (Option<f32>, Option<f32>) {
        let cpu_ms = (cpu.sample_id > self.last_cpu).then(|| {
            self.last_cpu = cpu.sample_id;
            cpu.total_ms
        });
        let gpu_ms = (gpu.sample_id > self.last_gpu).then(|| {
            self.last_gpu = gpu.sample_id;
            gpu.frame_ms
        });
        (cpu_ms, gpu_ms)
    }
}

/// The report's CPU and GPU percentiles over the fresh publications only (a stale frame records
/// 0, which is "absent", not a fast frame), and how many fresh samples each read.
fn fresh_percentiles(
    report: &mut HitchReport,
    frames: &[regia_render::HitchFrame],
    fresh: &[(bool, bool)],
) -> Value {
    let mut cpu: Vec<f32> = Vec::new();
    let mut gpu: Vec<f32> = Vec::new();
    for (frame, &(cpu_fresh, gpu_fresh)) in frames.iter().zip(fresh) {
        if cpu_fresh {
            cpu.push(frame.cpu_ms);
        }
        if gpu_fresh {
            gpu.push(frame.gpu_ms);
        }
    }
    cpu.sort_by(f32::total_cmp);
    gpu.sort_by(f32::total_cmp);
    let pct = regia_render::hitch::percentile_sorted;
    report.cpu_p50_ms = pct(&cpu, 0.5);
    report.cpu_p99_ms = pct(&cpu, 0.99);
    report.gpu_p50_ms = pct(&gpu, 0.5);
    report.gpu_p99_ms = pct(&gpu, 0.99);
    json!({ "frames": frames.len(), "cpu": cpu.len(), "gpu": gpu.len() })
}

/// The runtime renderer's newest CPU and GPU publications (defaults without a renderer).
pub(crate) fn renderer_timings(world: &World) -> (regia_render::FrameCpuTimings, regia_render::GpuTimings) {
    world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map_or_else(Default::default, |r| (r.0.cpu_timings(), r.0.gpu_timings()))
}

/// Turns the runtime renderer's GPU timing on or off; returns whether it was on before
/// (`None` without a renderer or device).
pub(crate) fn set_runtime_gpu_timing(world: &mut World, enabled: bool) -> Option<bool> {
    if !world.contains_resource::<regia_render::RenderDevice>()
        || !world.contains_resource::<regia_render::RuntimeRenderer>()
    {
        return None;
    }
    world.resource_scope(|world, mut renderer: Mut<regia_render::RuntimeRenderer>| {
        let device = world.get_resource::<regia_render::RenderDevice>()?;
        let was = renderer.0.gpu_timing_enabled();
        renderer.0.set_gpu_timing(device, enabled);
        Some(was)
    })
}

/// The running `play.hitch_report`, advanced once per frame in `Last` by the agent plugin.
#[derive(Resource, Default)]
pub struct HitchSessions {
    running: Option<Session>,
}

/// `play.hitch_report`: starts measuring; the reply comes when `seconds` have passed.
pub(crate) fn start(
    world: &mut World,
    params: &Value,
    id: Value,
    reply: Sender<Response>,
) -> Result<(), RpcError> {
    let number = |name: &str, default: f64| -> Result<f64, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(default),
            Some(v) => v
                .as_f64()
                .ok_or_else(|| RpcError::invalid_params(format!("`{name}` must be a number"))),
        }
    };
    let seconds = number("seconds", 10.0)?;
    if !(0.1..=600.0).contains(&seconds) {
        return Err(RpcError::invalid_params("`seconds` must be within 0.1..=600"));
    }
    let warmup_s = number("warmup_s", 2.0)?.clamp(0.0, 60.0);
    let drive = match params.get("drive") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(RpcError::invalid_params("`drive` must be a string")),
    };
    let residency_start = world
        .get_resource::<regia_app::Residency>()
        .map(regia_app::Residency::stats);
    let stream_residency_start = world
        .get_resource::<regia_render::StreamRenderResidency>()
        .map(|residency| (residency.waits, residency.timeouts));
    let mut sessions = world.get_resource_or_insert_with(HitchSessions::default);
    // A report whose caller already got F0006 (the connection's deadline passed first, as a
    // render-out's slow frames can make it) has nobody to answer: the new request replaces it
    // instead of being refused for the rest of the orphan's window.
    let orphan = if sessions
        .running
        .as_ref()
        .is_some_and(|running| crate::server::take_abandoned(&running.reply))
    {
        sessions.running.take()
    } else {
        None
    };
    if sessions.running.is_some() {
        return Err(RpcError::new(
            crate::protocol::INVALID_REQUEST,
            "F0017",
            "a hitch report is already running",
            "wait for its reply, then ask again",
        ));
    }
    if let Some(orphan) = &orphan {
        tracing::warn!(
            target: "regia_agent",
            "play.hitch_report: replacing a report whose caller already got F0006"
        );
        if orphan.drive.is_some() {
            world.remove_resource::<HitchDrive>();
        }
    }
    // Before the recorder exists, so the timer's query set and buffers are not counted as
    // frame-path creates. A replaced report had turned the timer on: keep its record of whether
    // the timer was off before it, so the end of this report restores that.
    let timer_was_off_now = set_runtime_gpu_timing(world, true) == Some(false);
    let timing_was_off = orphan.map_or(timer_was_off_now, |orphan| orphan.timing_was_off);
    let (cpu_now, gpu_now) = renderer_timings(world);
    let initial_elapsed = world.get_resource::<RealTime>().map(RealTime::elapsed);
    world.resource_mut::<HitchSessions>().running = Some(Session {
        initial_elapsed,
        elapsed_s: 0.0,
        warmup_s,
        seconds,
        warmup_frames: None,
        creates: None,
        poll_sites: None,
        recorder: HitchRecorder::new(),
        cpu_work: Vec::new(),
        last_trace_start: world
            .get_resource::<FramePacingTrace>()
            .and_then(|t| t.rows().next_back())
            .map(|row| row.start_ns),
        timing: FreshTimings::after(&cpu_now, &gpu_now),
        fresh: Vec::new(),
        gpu_newest: Vec::new(),
        residency_start,
        stream_residency_start,
        shared_waits_start: None,
        texture_held_frames: 0,
        texture_backing_off_frames: 0,
        streaming_frames: 0,
        drive: drive.clone(),
        fg_next_seq: None,
        fg_rows: Vec::new(),
        timing_was_off,
        last_wait_seq: regia_render::frame_waits().seq,
        id,
        reply,
    });
    if let Some(name) = drive {
        world.insert_resource(HitchDrive { name });
    }
    Ok(())
}

/// This frame's wall-clock time in ms: `RealTime::raw_delta`, not the delta clamped to
/// `MAX_DELTA` (250 ms), so a phone at 600 ms a frame reports 600 ms and not 250 (ADR-1749).
fn frame_ms(world: &World) -> f32 {
    world
        .get_resource::<RealTime>()
        .map(|t| t.raw_delta().as_secs_f32() * 1000.0)
        .or_else(|| world.get_resource::<Time>().map(|t| t.delta_secs() * 1000.0))
        .unwrap_or(0.0)
}

/// `Last`: records this frame into the running report and answers when it is done.
pub fn advance_hitch_report(world: &mut World) {
    if world
        .get_resource::<HitchSessions>()
        .is_none_or(|s| s.running.is_none())
    {
        return;
    }
    let _span = tracing::debug_span!("hitch_report_frame").entered();
    // A game warm can replace the renderer after start() enabled its timer. The request
    // belongs to this active capture, so apply it to the current renderer every frame.
    let _ = set_runtime_gpu_timing(world, true);
    let elapsed_at_frame = world.get_resource::<RealTime>().map(RealTime::elapsed);
    let frame_ms = frame_ms(world);
    let (cpu_now, gpu_now) = renderer_timings(world);
    // § 2.4 streaming waits (reported, not judged — see `streaming_waits_json`): texture
    // streaming held/backing-off this frame (memory-pressure signals, counted over the measured
    // window); the render gate's residency wait counters are differenced over the same window.
    let (texture_held, texture_backing_off) = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map_or((false, false), |r| {
            (r.0.texture_streaming_held(), r.0.texture_streaming_backing_off())
        });
    // Captured every frame; the sample kept is the one from the frame the warm-up completes, so
    // the render-residency deltas cover the measured window like the texture counters.
    let stream_residency_now = world
        .get_resource::<regia_render::StreamRenderResidency>()
        .map(|residency| (residency.waits, residency.timeouts));
    let newest_row = world
        .get_resource::<FramePacingTrace>()
        .and_then(|t| t.rows().next_back().copied());
    let fg_pacing = world.get_resource::<regia_render::frame_gen::FrameGenPacing>();
    let fg_next_seq = fg_pacing.map(|pacing| pacing.rows.next_seq());
    let fg_new_rows: Vec<regia_render::frame_gen::FrameGenPacingRow> = match (
        fg_pacing,
        world
            .get_resource::<HitchSessions>()
            .and_then(|s| s.running.as_ref())
            .and_then(|s| s.fg_next_seq),
    ) {
        (Some(pacing), Some(seq)) => pacing.rows.since(seq).copied().collect(),
        _ => Vec::new(),
    };
    let mut sessions = world.resource_mut::<HitchSessions>();
    let Some(session) = sessions.running.as_mut() else {
        return;
    };
    if session.initial_elapsed.is_some() && session.initial_elapsed == elapsed_at_frame {
        return;
    }
    session.initial_elapsed = None;
    // Each publication once: a stale frame records 0 ("absent"), never the previous sample again.
    let (cpu_ms, gpu_ms) = session.timing.take(&cpu_now, &gpu_now);
    // The render schedule runs after `Last`, so this interval closed on the previous window
    // frame's acquire and present. A seq that did not move is not that frame.
    let waits = regia_render::frame_waits();
    let (acquire_ms, present_ms) = if waits.seq > session.last_wait_seq {
        session.last_wait_seq = waits.seq;
        (waits.acquire_ms, waits.present_ms)
    } else {
        (0.0, 0.0)
    };
    session.recorder.frame_with_surface(
        frame_ms,
        cpu_ms.unwrap_or(0.0),
        gpu_ms.unwrap_or(0.0),
        acquire_ms,
        present_ms,
    );
    // The pacer pushes a frame's row after the frame's update, so the newest row is the frame
    // whose interval `frame_ms` closes. A row already counted is not counted twice.
    let work = newest_row
        .filter(|row| session.last_trace_start != Some(row.start_ns))
        .map(|row| {
            session.last_trace_start = Some(row.start_ns);
            row.cost_ns.saturating_sub(row.swapchain_wait_ns) as f32 / 1e6
        });
    // The recorder's first call only primes its counters and records no frame: keep one entry
    // per recorded frame so the warm-up index means the same frame in both.
    if session.cpu_work.len() < session.recorder.frames().len() {
        session.cpu_work.push(work);
        session.fresh.push((cpu_ms.is_some(), gpu_ms.is_some()));
        session.gpu_newest.push(gpu_now.frame_ms.max(0.0));
    }
    if let Some(last) = fg_new_rows.last() {
        session.fg_next_seq = Some(last.seq + 1);
        session.fg_rows.extend(fg_new_rows);
    }
    session.elapsed_s += f64::from(frame_ms) / 1000.0;
    let elapsed = session.elapsed_s;
    if let (Some(warmup), Some(creates)) = (session.warmup_frames, session.creates.as_mut()) {
        creates.read(session.recorder.frames().len().saturating_sub(warmup + 1));
        session.streaming_frames += 1;
        if texture_held {
            session.texture_held_frames += 1;
        }
        if texture_backing_off {
            session.texture_backing_off_frames += 1;
        }
    }
    if session.warmup_frames.is_none() && elapsed >= session.warmup_s {
        session.warmup_frames = Some(session.recorder.frames().len());
        session.creates = Some(CreateTally::starting_now());
        session.poll_sites = Some(regia_render::blocking_poll_sites());
        // The measured window starts here: the residency deltas must exclude the warm-up like
        // the texture-held counters do.
        session.stream_residency_start = stream_residency_now;
        // Waits recorded on this thread during the warm-up, including this frame's render, stay
        // in the baseline. Later measured frames render before their own advance.
        session.shared_waits_start = Some(regia_render::shared_build_waits());
        // The pacing rows of the measured window start here too.
        session.fg_next_seq = fg_next_seq;
    }
    if elapsed < session.warmup_s + session.seconds {
        return;
    }
    let Some(session) = sessions.running.take() else {
        return;
    };
    let warmup = session.warmup_frames.unwrap_or(0);
    let mut report = session.recorder.report(warmup, HitchTargets::SPEC);
    let fresh_samples = fresh_percentiles(
        &mut report,
        session.recorder.frames().get(warmup..).unwrap_or(&[]),
        session.fresh.get(warmup..).unwrap_or(&[]),
    );
    let residency = world
        .get_resource::<regia_app::Residency>()
        .map(regia_app::Residency::stats);
    let mut body = report_json(&report, &session);
    body["fresh_samples"] = fresh_samples;
    let creates = session.creates.as_ref();
    body["creates"] = creates.map_or_else(|| Value::Array(Vec::new()), CreateTally::json);
    body["creates_dropped"] = json!(creates.map_or(0, |c| c.dropped));
    body["late_pipelines"] = creates.map_or_else(|| Value::Array(Vec::new()), CreateTally::late_pipelines);
    let polls = session
        .poll_sites
        .as_ref()
        .map(|start| regia_render::blocking_poll_sites().since(start))
        .unwrap_or_default();
    body["blocking_poll_sites"] = poll_sites_json(&polls);
    body["blocking_poll_sites_unnamed"] = json!(polls.unnamed);
    body["bound"] = bound_json(session.recorder.frames().get(warmup..).unwrap_or(&[]));
    body["work"] = work_json(
        session.recorder.frames().get(warmup..).unwrap_or(&[]),
        session.cpu_work.get(warmup..).unwrap_or(&[]),
        session.gpu_newest.get(warmup..).unwrap_or(&[]),
    );
    // The last frame's GPU passes: where the GPU time goes (null without timestamps).
    body["gpu_passes"] = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map(|r| (r.0.gpu_timings(), r.0.gpu_timestamp_mode()))
        .filter(|(g, _)| g.frame_ms > 0.0)
        .map_or(Value::Null, |(g, mode)| {
            json!({
                // How the stamps were written (ADR-8828): `between_passes`, or `pass_boundaries`
                // on a device with stage-boundary timestamps only (not Metal: ADR-10943).
                "timestamp_mode": mode.name(),
                "shadows_ms": g.shadows_ms,
                "clusters_ms": g.clusters_ms,
                "gi_ms": g.gi_ms,
                "prepass_ms": g.prepass_ms,
                "forward_ms": g.forward_ms,
                "cull_ms": g.cull_ms,
                "ssao_ms": g.ssao_ms,
                "contact_shadows_ms": g.contact_shadows_ms,
                "ssgi_ms": g.ssgi_ms,
                "ssr_ms": g.ssr_ms,
                "taau_ms": g.taau_ms,
                "atmosphere_ms": g.atmosphere_ms,
                "fog_ms": g.fog_ms,
                "scene_ms": g.scene_ms,
                "water_ms": g.water_ms,
                "post_ms": g.post_ms,
                "frame_ms": g.frame_ms,
                "forward_split": forward_split_json(&g),
                "nodes": gpu_nodes_json(&g),
                "stamps_outside_nodes": stamps_outside_json(&g),
            })
        });
    body["residency"] = residency_json(session.residency_start, residency);
    body["frame_gen_pacing"] = if world
        .get_resource::<regia_render::frame_gen::FrameGenPacing>()
        .is_some()
    {
        frame_gen_pacing_json(&session.fg_rows)
    } else {
        Value::Null
    };
    body["streaming_waits"] = streaming_waits_json(
        session.streaming_frames,
        session.texture_held_frames,
        session.texture_backing_off_frames,
        session.stream_residency_start,
        world,
    );
    let shared_waits = session
        .shared_waits_start
        .map(|start| regia_render::shared_build_waits().since(start))
        .unwrap_or_default();
    body["shared_build_waits"] = shared_build_waits_json(shared_waits);
    let _ = session.reply.send(Response::ok(session.id.clone(), body));
    if session.drive.is_some() {
        world.remove_resource::<HitchDrive>();
    }
    if session.timing_was_off {
        set_runtime_gpu_timing(world, false);
    }
}

/// `frame_gen_pacing` rows of a report kept in the reply (the newest; the summary reads all).
pub(crate) const FRAME_GEN_PACING_ROWS_SHOWN: usize = 2048;

fn percentiles_json(p: &regia_render::frame_gen::pacing_log::PacingPercentiles) -> Value {
    json!({ "count": p.count, "p50_ms": p.p50_ms, "p99_ms": p.p99_ms, "max_ms": p.max_ms })
}

fn intervals_json(stats: &regia_render::frame_gen::pacing_log::IntervalStats) -> Value {
    let mut body = percentiles_json(&stats.intervals);
    body["histogram"] = json!({
        "bucket_ms": regia_render::frame_gen::pacing_log::HISTOGRAM_BUCKET_MS,
        "counts": stats.histogram,
    });
    body
}

/// The measured window's `frame_gen_pacing` rows and their summary (ADR-10170): what each present
/// showed (`generated`, `real` or `plain`), when its frame was ready, its target and when the
/// present call returned, all in ms on the pacer's clock.
fn frame_gen_pacing_json(rows: &[regia_render::frame_gen::FrameGenPacingRow]) -> Value {
    use regia_render::frame_gen::{PacingSummary, PresentTimeSource};
    let summary = PacingSummary::of(rows);
    let ms = |ns: u64| ns as f64 / 1.0e6;
    let shown = &rows[rows.len().saturating_sub(FRAME_GEN_PACING_ROWS_SHOWN)..];
    json!({
        "source": PresentTimeSource::CURRENT.code(),
        "rows_total": rows.len(),
        "rows_dropped": rows.len() - shown.len(),
        "rows": shown.iter().map(|row| json!({
            "seq": row.seq,
            "kind": row.kind.code(),
            "ready_ms": ms(row.ready_ns),
            "target_ms": ms(row.target_ns),
            "presented_ms": ms(row.presented_ns),
        })).collect::<Vec<_>>(),
        "generated": intervals_json(&summary.generated),
        "real": intervals_json(&summary.real),
        "plain": intervals_json(&summary.plain),
        "real_frame_intervals": percentiles_json(&summary.real_frame_intervals),
        "midpoint_error": percentiles_json(&summary.midpoint_error),
        "ready_to_present": percentiles_json(&summary.ready_to_present),
        "late_presents": summary.late_presents,
        "input_to_present_estimate_ms": summary.input_to_present_estimate_ms(),
    })
}

/// The sample's GPU-timed passes named after the frame-graph nodes that record them, in graph
/// order (ADR-5386): `[{ node, pass, ms }]`.
fn gpu_nodes_json(g: &regia_render::GpuTimings) -> Value {
    Value::Array(
        g.node_passes()
            .iter()
            .map(|p| json!({ "node": p.node, "pass": p.pass, "ms": p.ms }))
            .collect(),
    )
}

/// The parts of `forward_ms` that have their own stamps: the shared draw's colour (terrain and
/// its grass), the refraction copy, the glass front layer, the translucent section and guide-driven hair. `rest_ms`
/// is what is left: the opaque meshes, the sky and the work recorded before the forward pass in
/// the same interval. The in-pass parts read 0 on a device without in-pass timestamps.
fn forward_split_json(g: &regia_render::GpuTimings) -> Value {
    let parts = g.shared_forward_ms
        + g.refraction_copy_ms
        + g.glass_front_layer_ms
        + g.forward_glass_ms
        + g.hair_strands_ms;
    json!({
        "shared_ms": g.shared_forward_ms,
        "refraction_copy_ms": g.refraction_copy_ms,
        "glass_front_layer_ms": g.glass_front_layer_ms,
        "translucent_ms": g.forward_glass_ms,
        "hair_strands_ms": g.hair_strands_ms,
        "rest_ms": (g.forward_ms - parts).max(0.0),
    })
}

/// The sample's stamps written outside their node's record site (ADR-5386; empty when every
/// pass time is its node's own): `[{ query, owner, written_in }]`.
fn stamps_outside_json(g: &regia_render::GpuTimings) -> Value {
    Value::Array(
        g.stamps()
            .iter()
            .filter(|s| !s.in_owner)
            .map(|s| json!({ "query": s.query, "owner": s.owner, "written_in": s.written_in }))
            .collect(),
    )
}

/// § 2.4 streaming context over the measured window. This is **not** what the § 2.4 "Streaming"
/// row's words name ("no frame waits on a load"): what the renderer exposes today is memory
/// pressure, not a per-frame upload budget —
///
/// - `texture_held_frames`: frames the texture streamer held back mip uploads, within
///   `MIP_HOLD` of its last out-of-memory signal (`gpu_health::texture_mips_held`).
/// - `texture_backing_off_frames`: frames the streamer backed off after a streamed texture
///   failed to allocate.
/// - `render_residency`: deltas of the stream render gate's GPU-residency hold counters
///   (`StreamRenderResidency::{waits, timeouts}`) over the measured window (captured when the
///   warm-up completes, like the texture counters), plus the cells held back now. `null`
///   without the render plugin; then `render_residency_unavailable` says why:
///   `no_render_plugin` (no stream render gate) or `started_after_warmup` (the gate appeared
///   after the warm-up, so the window has no start sample).
///
/// These counters are reported for context; they do not feed `pass`/`failures` — the § 2.4
/// streaming row has no numeric target yet, so nothing judges it. When any of them is nonzero,
/// the actionable knobs are texture-memory headroom (pool size, quality) and prewarming, not an
/// upload budget.
fn streaming_waits_json(
    frames: u64,
    texture_held_frames: u64,
    texture_backing_off_frames: u64,
    stream_residency_start: Option<(u64, u64)>,
    world: &World,
) -> Value {
    let mut body = json!({
        "frames": frames,
        "texture_held_frames": texture_held_frames,
        "texture_backing_off_frames": texture_backing_off_frames,
    });
    if let (Some((waits0, timeouts0)), Some(residency)) = (
        stream_residency_start,
        world.get_resource::<regia_render::StreamRenderResidency>(),
    ) {
        body["render_residency"] = json!({
            "on": residency.enabled,
            "waits": residency.waits.saturating_sub(waits0),
            "timeouts": residency.timeouts.saturating_sub(timeouts0),
            "waiting_cells": residency.waiting_cells,
        });
    } else {
        body["render_residency"] = Value::Null;
        // Why it is null (KI-AU-030): no stream render gate to count, or one that appeared
        // after the warm-up, so the window has no start sample to difference.
        body["render_residency_unavailable"] = if world
            .get_resource::<regia_render::StreamRenderResidency>()
            .is_none()
        {
            json!("no_render_plugin")
        } else {
            json!("started_after_warmup")
        };
    }
    body
}

/// This thread's shared-build waits over the measured window. Reported, not judged.
/// `count`/`ms` are waits for an object another thread was building. `slot_count`/`slot_ms`
/// are waits for a compile slot. A run that compiles nothing reads zeros.
fn shared_build_waits_json(waits: regia_render::SharedBuildWaits) -> Value {
    json!({
        "count": waits.count,
        "ms": waits.ms(),
        "slot_count": waits.slot_count,
        "slot_ms": waits.slot_ms(),
    })
}

/// The keeper's work over the run: pages it found paged out and read back (each a major fault
/// a frame did not take), what it covers and its sweep cost. `null` without a keeper.
fn residency_json(
    start: Option<regia_core::residency::ResidencyStats>,
    end: Option<regia_core::residency::ResidencyStats>,
) -> Value {
    let Some(end) = end else {
        return Value::Null;
    };
    let start = start.unwrap_or_default();
    json!({
        "data_bytes": end.data_bytes,
        "code_bytes": end.code_bytes,
        "pages": end.pages,
        "sweeps": end.sweeps.saturating_sub(start.sweeps),
        "restored_pages": end.restored_pages.saturating_sub(start.restored_pages),
        "last_sweep_us": end.last_sweep_us,
        "max_sweep_us": end.max_sweep_us,
    })
}

/// What limited the measured frames: each frame's GPU time against its interval
/// ([`regia_telemetry::FrameBound::classify`]), counted per class, plus the class most frames
/// fell in (`unknown` without GPU timing, `mixed` when no class has a strict majority of the
/// timed frames). Tells a hitch hunter whether to look at the CPU or the GPU first.
fn bound_json(frames: &[regia_render::HitchFrame]) -> Value {
    use regia_telemetry::FrameBound;
    let (mut cpu, mut gpu, mut balanced, mut unknown) = (0u64, 0u64, 0u64, 0u64);
    for f in frames {
        match FrameBound::classify(f.frame_ms, f.gpu_ms) {
            FrameBound::CpuBound => cpu += 1,
            FrameBound::GpuBound => gpu += 1,
            FrameBound::Balanced => balanced += 1,
            FrameBound::Unknown => unknown += 1,
        }
    }
    let timed = cpu + gpu + balanced;
    let verdict = if timed == 0 {
        FrameBound::Unknown.name()
    } else if cpu * 2 > timed {
        FrameBound::CpuBound.name()
    } else if gpu * 2 > timed {
        FrameBound::GpuBound.name()
    } else if balanced * 2 > timed {
        FrameBound::Balanced.name()
    } else {
        "mixed"
    };
    json!({
        "verdict": verdict,
        "cpu_bound_frames": cpu,
        "gpu_bound_frames": gpu,
        "balanced_frames": balanced,
        "unknown_frames": unknown,
        "gpu_bound_pct": if timed == 0 { Value::Null } else { json!(gpu as f64 * 100.0 / timed as f64) },
        "cpu_bound_pct": if timed == 0 { Value::Null } else { json!(cpu as f64 * 100.0 / timed as f64) },
    })
}

/// `work` (ADR-4947): per frame with a pacer row, the larger of its CPU work and its GPU frame
/// time, as p50 / p99 over the measured frames; `null` when no measured frame has a pacer row.
/// GPU timestamps resolve a frame or two late, so a frame pairs its CPU work with the newest
/// resolved GPU time.
/// `gpu_newest` is per frame the newest resolved GPU time (the recorded frames keep only fresh
/// publications); a shorter slice (a caller without it) falls back to the frame's own value.
fn work_json(frames: &[regia_render::HitchFrame], cpu_work: &[Option<f32>], gpu_newest: &[f32]) -> Value {
    let mut work = Vec::with_capacity(cpu_work.len());
    let mut cpu = Vec::with_capacity(cpu_work.len());
    let mut gpu_timed = 0u64;
    for (i, (frame, cpu_ms)) in frames.iter().zip(cpu_work).enumerate() {
        let Some(cpu_ms) = *cpu_ms else {
            continue;
        };
        let gpu_ms = gpu_newest.get(i).copied().unwrap_or(frame.gpu_ms);
        if gpu_ms > 0.0 {
            gpu_timed += 1;
        }
        cpu.push(cpu_ms);
        work.push(cpu_ms.max(gpu_ms));
    }
    if work.is_empty() {
        return Value::Null;
    }
    work.sort_by(f32::total_cmp);
    cpu.sort_by(f32::total_cmp);
    let pct = |v: &[f32], p: f32| f64::from(regia_render::hitch::percentile_sorted(v, p));
    json!({
        "p50_ms": pct(&work, 0.5),
        "p99_ms": pct(&work, 0.99),
        "longest_ms": pct(&work, 1.0),
        "cpu_p50_ms": pct(&cpu, 0.5),
        "cpu_p99_ms": pct(&cpu, 0.99),
        "frames": work.len(),
        "gpu_timed_frames": gpu_timed,
        "source": "pacing_trace",
    })
}

/// One spiked frame. `acquire_ms` is `get_current_texture` and `present_ms` is `Queue::present`
/// for the window frame that closed the interval (0 when that frame published no fresh wait).
fn spike_json(s: &regia_render::HitchSpike) -> Value {
    json!({
        "frame": s.frame,
        "frame_ms": s.frame_ms,
        "cpu_ms": s.cpu_ms,
        "gpu_ms": s.gpu_ms,
        "acquire_ms": s.acquire_ms,
        "present_ms": s.present_ms,
        "bound": regia_telemetry::FrameBound::classify(s.frame_ms, s.gpu_ms).name(),
        "pipelines": s.counters.pipelines,
        "bind_groups": s.counters.bind_groups,
        "buffers": s.counters.buffers,
        "textures": s.counters.textures,
        "inline_sky_bakes": s.counters.inline_bakes,
    })
}

fn report_json(report: &HitchReport, session: &Session) -> Value {
    let p50 = f64::from(report.p50_ms).max(1e-6);
    let c = report.counters;
    let gpu = (report.gpu_p50_ms > 0.0)
        .then(|| json!({ "p50_ms": report.gpu_p50_ms, "p99_ms": report.gpu_p99_ms }));
    let cpu = (report.cpu_p50_ms > 0.0)
        .then(|| json!({ "p50_ms": report.cpu_p50_ms, "p99_ms": report.cpu_p99_ms }));
    let failures = report.failures();
    json!({
        "seconds": session.seconds,
        "warmup_s": session.warmup_s,
        "drive": session.drive,
        "frames": report.frames,
        "p50_ms": report.p50_ms,
        "p99_ms": report.p99_ms,
        "p999_ms": report.p999_ms,
        "p99_over_p50": f64::from(report.p99_ms) / p50,
        "p999_over_p50": f64::from(report.p999_ms) / p50,
        "longest_ms": report.longest_ms,
        "longest_frame": report.longest_frame,
        "longest_over_p50": f64::from(report.longest_ms) / p50,
        "over_2x_p50": report.over_2x,
        "over_2x_p50_pct": report.over_2x as f64 * 100.0 / report.frames.max(1) as f64,
        "over_50ms": report.over_max,
        "cpu": cpu,
        "gpu": gpu,
        "device_calls": {
            "pipelines": c.pipelines,
            "bind_groups": c.bind_groups,
            "blocking_polls": c.blocking_polls,
            "buffers": c.buffers,
            "buffer_bytes": c.buffer_bytes,
            "textures": c.textures,
            "texture_bytes": c.texture_bytes,
            "upload_bytes": c.upload_bytes,
            "map_asyncs": c.map_asyncs,
            "submits": c.submits,
            "inline_sky_bakes": c.inline_bakes,
        },
        "submits_per_frame": c.submits as f64 / report.frames.max(1) as f64,
        "frames_with_creates": report.frames_with_creates,
        "spikes": report.spikes.iter().map(spike_json).collect::<Vec<_>>(),
        "targets": {
            "over_2x_p50_pct": report.targets.over_2x_fraction * 100.0,
            "p99_over_p50": report.targets.p99_ratio,
            "p999_over_p50": report.targets.p999_ratio,
            "longest_over_p50": report.targets.longest_ratio,
            "max_frame_ms": report.targets.max_frame_ms,
        },
        "pass": failures.is_empty(),
        "failures": failures,
        "summary": report.summary(),
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
        app.init_resource::<HitchSessions>()
            .add_systems(Last, advance_hitch_report);
        app
    }

    #[test]
    fn spike_json_names_surface_acquire_and_present() {
        let spike = regia_render::HitchSpike {
            frame: 40,
            frame_ms: 304.0,
            cpu_ms: 1.5,
            gpu_ms: 6.0,
            acquire_ms: 300.0,
            present_ms: 0.5,
            counters: Default::default(),
        };
        let row = spike_json(&spike);
        assert_eq!(row["frame"], json!(40));
        assert_eq!(row["acquire_ms"], json!(300.0));
        assert_eq!(row["present_ms"], json!(0.5));
        assert_eq!(row["cpu_ms"], json!(1.5));
        assert_eq!(row["gpu_ms"], json!(6.0));
        assert_eq!(row["bound"], json!("cpu_bound"));
    }

    #[test]
    fn forward_split_names_the_stamped_parts_and_the_rest() {
        let g = regia_render::GpuTimings {
            forward_ms: 2.0,
            shared_forward_ms: 0.75,
            refraction_copy_ms: 0.125,
            glass_front_layer_ms: 0.0625,
            forward_glass_ms: 0.25,
            ..Default::default()
        };
        let split = forward_split_json(&g);
        assert_eq!(split["shared_ms"], json!(0.75));
        assert_eq!(split["refraction_copy_ms"], json!(0.125));
        assert_eq!(split["glass_front_layer_ms"], json!(0.0625));
        assert_eq!(split["translucent_ms"], json!(0.25));
        assert_eq!(split["rest_ms"], json!(0.8125));
        let hair = forward_split_json(&regia_render::GpuTimings {
            hair_strands_ms: 0.5,
            ..g
        });
        assert_eq!(hair["hair_strands_ms"], json!(0.5));
        assert_eq!(hair["rest_ms"], json!(0.3125));
        // Parts larger than the interval (a sample mixing frames) never report a negative rest.
        let over = regia_render::GpuTimings {
            forward_ms: 0.5,
            shared_forward_ms: 0.75,
            ..Default::default()
        };
        assert_eq!(forward_split_json(&over)["rest_ms"], json!(0.0));
    }

    #[test]
    fn steady_frames_report_after_warmup_and_drive_is_scoped() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 1.0, "warmup_s": 0.5, "drive": "chase" }),
            json!(7),
            tx,
        )
        .expect("starts");
        assert!(app.world().contains_resource::<HitchDrive>());
        let mut answer = None;
        for _ in 0..200 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let response = answer.expect("answers within 200 frames");
        let body = serde_json::to_value(&response).expect("json");
        let result = &body["result"];
        // 16 ms frames: 1 s measured after a 0.5 s warm-up is ~62 frames, all at p50.
        let frames = result["frames"].as_u64().expect("frames");
        assert!((55..=70).contains(&frames), "{result}");
        assert!(
            (result["p50_ms"].as_f64().expect("p50") - 16.0).abs() < 0.5,
            "{result}"
        );
        assert_eq!(result["over_2x_p50"], 0);
        assert_eq!(result["drive"], "chase");
        assert!(result["targets"]["p99_over_p50"].as_f64().is_some());
        assert!(!app.world().contains_resource::<HitchDrive>());
    }

    /// Specs/27 § 2.4: `streaming waits` — the frames of the window the render gate held for GPU
    /// residency and texture streaming ran held or backing off. Without a renderer the counters
    /// are zero and the render-residency block is null.
    #[test]
    fn the_report_counts_streaming_waits() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.1 }),
            json!(9),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        for _ in 0..100 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let result = &body["result"];
        let waits = &result["streaming_waits"];
        assert!(
            waits["frames"].as_u64().is_some_and(|frames| frames > 0),
            "per measured frame: {waits}"
        );
        assert_eq!(waits["texture_held_frames"], 0);
        assert_eq!(waits["texture_backing_off_frames"], 0);
        assert!(waits["render_residency"].is_null(), "no render plugin: {waits}");
        // KI-AU-030 (ADR-10256): the null says why.
        assert_eq!(
            waits["render_residency_unavailable"],
            json!("no_render_plugin"),
            "{waits}"
        );
    }

    #[test]
    fn shared_build_waits_json_names_counts_and_milliseconds() {
        let waits = regia_render::SharedBuildWaits {
            count: 2,
            nanos: 3_500_000,
            slot_count: 1,
            slot_nanos: 12_500_000,
        };
        assert_eq!(
            shared_build_waits_json(waits),
            json!({ "count": 2, "ms": 3.5, "slot_count": 1, "slot_ms": 12.5 })
        );
    }

    /// `shared_build_waits` is this thread's delta over the measured window. A headless app
    /// that compiles nothing reports zeros.
    #[test]
    fn the_report_counts_shared_build_waits_over_the_measured_window() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.1 }),
            json!(13),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        for _ in 0..100 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let waits = &body["result"]["shared_build_waits"];
        assert_eq!(waits["count"], json!(0), "{waits}");
        assert_eq!(waits["ms"], json!(0.0), "{waits}");
        assert_eq!(waits["slot_count"], json!(0), "{waits}");
        assert_eq!(waits["slot_ms"], json!(0.0), "{waits}");
    }

    /// Specs/27 § 2.4: `render_residency` reports the deltas of the stream render gate's
    /// residency counters over the measured window: bumps during the warm-up are differenced
    /// out, only the increments while measuring are reported.
    #[test]
    fn render_residency_deltas_cover_the_measured_window() {
        use regia_render::StreamRenderResidency;
        let mut app = app();
        app.insert_resource(StreamRenderResidency {
            enabled: true,
            waits: 1_000,
            timeouts: 40,
            waiting_cells: 0,
        });
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.3, "warmup_s": 0.1 }),
            json!(11),
            tx,
        )
        .expect("starts");
        // Still inside the 0.1 s warm-up: these bumps must not reach the deltas.
        for _ in 0..4 {
            app.update();
        }
        {
            let mut residency = app.world_mut().resource_mut::<StreamRenderResidency>();
            residency.waits += 3;
            residency.timeouts += 2;
        }
        // Into the measured window.
        for _ in 0..6 {
            app.update();
        }
        {
            let mut residency = app.world_mut().resource_mut::<StreamRenderResidency>();
            residency.waits += 5;
            residency.timeouts += 1;
        }
        let mut answer = None;
        for _ in 0..100 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let residency = &body["result"]["streaming_waits"]["render_residency"];
        assert_eq!(
            residency["waits"], 5,
            "the warm-up bump is differenced out: {residency}"
        );
        assert_eq!(residency["timeouts"], 1, "{residency}");
    }

    /// Dispatcher e2e: `play.hitch_report` through `process_requests` (envelope, permission and
    /// contract gates included) answers with the `streaming_waits` block.
    #[test]
    fn hitch_report_through_the_dispatcher_reports_streaming_waits() {
        use crate::dispatch::{AgentInbox, RateLimit, process_requests};
        use crate::protocol::Request;
        use crate::safety::AgentSession;
        use crate::server::Inbound;

        let mut app = app();
        app.init_resource::<AgentSession>().init_resource::<RateLimit>();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (inbox_tx, inbox_rx) = crossbeam_channel::unbounded();
        inbox_tx
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(5)),
                    method: "play.hitch_report".into(),
                    params: json!({ "seconds": 0.5, "warmup_s": 0.1 }),
                },
                reply: tx,
            })
            .expect("queued");
        app.world_mut().insert_resource(AgentInbox(inbox_rx));
        process_requests(app.world_mut());
        drop(inbox_tx);
        let mut answer = None;
        for _ in 0..100 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        assert!(body["result"]["frames"].as_u64().is_some_and(|frames| frames > 0));
        assert!(
            body["result"]["streaming_waits"]["frames"].is_u64(),
            "streaming waits reported: {}",
            body["result"]
        );
    }

    #[test]
    fn create_tally_names_each_label_once_with_its_frames() {
        use regia_render::FramePathKind;
        let mut tally = CreateTally::default();
        tally.note(FramePathKind::BindGroup, "post bg", 3);
        tally.note(FramePathKind::BindGroup, "hist bg", 3);
        tally.note(FramePathKind::BindGroup, "post bg", 9);
        tally.note(FramePathKind::Texture, "post bg", 9);
        tally.note(FramePathKind::Pipeline, "pipelines.rs:12", 4);
        let rows = tally.json();
        assert_eq!(
            rows,
            json!([
                { "kind": "bind_group", "label": "post bg", "count": 2, "first_frame": 3, "last_frame": 9 },
                { "kind": "bind_group", "label": "hist bg", "count": 1, "first_frame": 3, "last_frame": 3 },
                { "kind": "texture", "label": "post bg", "count": 1, "first_frame": 9, "last_frame": 9 },
                { "kind": "pipeline", "label": "pipelines.rs:12", "count": 1, "first_frame": 4, "last_frame": 4 },
            ])
        );
        assert_eq!(
            tally.late_pipelines(),
            json!([{ "label": "pipelines.rs:12", "frame": 4 }])
        );
    }

    /// ADR-2303: a bind group created through the renderer's tracked device after the warm-up
    /// is named in `creates` (lavapipe). The create ring is process-wide: if parallel tests
    /// overflowed it in that frame, the create is counted in `creates_dropped` instead.
    #[test]
    fn the_report_names_a_create_after_the_warmup() {
        let device = match regia_render::RenderDevice::shared_headless() {
            Ok(device) => device,
            Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
        };
        let tracked = regia_render::TrackedDevice::new(device.device.clone());
        let layout = device
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("hitch report test bgl"),
                entries: &[],
            });
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.1 }),
            json!(3),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        for frame in 0..100 {
            if frame == 15 {
                let _group = tracked.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("hitch report test bg"),
                    layout: &layout,
                    entries: &[],
                });
            }
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let result = &body["result"];
        let named = result["creates"]
            .as_array()
            .expect("creates")
            .iter()
            .any(|row| row["label"] == "hitch report test bg" && row["kind"] == "bind_group");
        let dropped = result["creates_dropped"].as_u64().expect("creates_dropped");
        assert!(named || dropped > 0, "{result}");
        assert!(
            result["device_calls"]["bind_groups"]
                .as_u64()
                .expect("bind_groups")
                >= 1
        );
    }

    /// ADR-4050: a blocking poll after the warm-up is named by its call site in
    /// `blocking_poll_sites` (lavapipe). The site table is process-wide: if parallel tests filled
    /// it first, the wait is counted in `blocking_poll_sites_unnamed` instead.
    #[test]
    fn the_report_names_a_blocking_poll_by_its_call_site() {
        let device = match regia_render::RenderDevice::shared_headless() {
            Ok(device) => device,
            Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
        };
        let tracked = regia_render::TrackedDevice::new(device.device.clone());
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.1 }),
            json!(4),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        let mut site = String::new();
        for frame in 0..100 {
            if frame == 15 {
                site = format!("{}:{}", file!(), line!() + 1);
                let _ = tracked.poll(wgpu::PollType::wait_indefinitely());
            }
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let result = &body["result"];
        let named = result["blocking_poll_sites"]
            .as_array()
            .expect("blocking_poll_sites")
            .iter()
            .any(|row| row["site"] == site.as_str() && row["count"].as_u64() >= Some(1));
        let unnamed = result["blocking_poll_sites_unnamed"].as_u64().expect("unnamed");
        assert!(named || unnamed > 0, "{site} not in {result}");
        assert!(
            result["device_calls"]["blocking_polls"]
                .as_u64()
                .expect("blocking_polls")
                >= 1
        );
    }

    /// ADR-1749: a frame slower than `MAX_DELTA` is reported at its real length (the Pixel 6
    /// showed every frame at exactly 250 ms while the GPU took 330-645 ms).
    #[test]
    fn frames_slower_than_the_delta_clamp_report_their_real_time() {
        let mut world = World::new();
        let mut time = RealTime::default();
        let start = std::time::Instant::now();
        time.tick(start);
        time.tick(start + Duration::from_millis(600));
        assert_eq!(
            time.delta(),
            regia_app::MAX_DELTA,
            "the gameplay delta stays clamped"
        );
        world.insert_resource(time);
        assert!((frame_ms(&world) - 600.0).abs() < 0.01, "{}", frame_ms(&world));
    }

    /// ADR-1749: the window is wall-clock time. At 600 ms a frame a 3 s report takes 5 frames;
    /// on the clamped clock (250 ms a frame) it took 12 and outlived the client's timeout.
    #[test]
    fn the_window_runs_on_wall_clock_time_at_slow_frame_rates() {
        let mut world = World::new();
        world.init_resource::<HitchSessions>();
        let start_at = std::time::Instant::now();
        let mut time = RealTime::default();
        time.tick(start_at);
        world.insert_resource(time);
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            &mut world,
            &json!({ "seconds": 3.0, "warmup_s": 0.0 }),
            json!(1),
            tx,
        )
        .expect("starts");
        let mut frames = 0;
        for n in 1..=20u32 {
            world
                .resource_mut::<RealTime>()
                .tick(start_at + Duration::from_millis(600) * n);
            advance_hitch_report(&mut world);
            frames = n;
            if rx.try_recv().is_ok() {
                break;
            }
        }
        assert_eq!(frames, 5, "3 s at 600 ms a frame");
    }

    /// ADR-4947: on a 60 Hz panel every presented interval is ~16.67 ms whatever the frame
    /// costs; `work` reads the pacer's per-frame cost without the swapchain wait instead, and
    /// counts each pacer row once.
    #[test]
    fn work_reads_the_pacer_cost_not_the_presented_interval() {
        use regia_platform::frame_pacing::PacingTraceRow;
        let mut world = World::new();
        world.init_resource::<HitchSessions>();
        world.init_resource::<FramePacingTrace>();
        // A row from before the request is not part of the window.
        world.resource_mut::<FramePacingTrace>().push(PacingTraceRow {
            start_ns: 1,
            cost_ns: 90_000_000,
            ..PacingTraceRow::default()
        });
        let start_at = std::time::Instant::now();
        let mut time = RealTime::default();
        time.tick(start_at);
        world.insert_resource(time);
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            &mut world,
            &json!({ "seconds": 1.0, "warmup_s": 0.0 }),
            json!(1),
            tx,
        )
        .expect("starts");
        let interval = Duration::from_micros(16_667);
        let mut answer = None;
        let mut last = 0;
        for n in 1..=200u32 {
            last = n;
            // Work 10 ms on most frames, 13 ms on every tenth; the swapchain blocks 5 ms more.
            // Every fourth frame the pacer pushes no new row.
            if !n.is_multiple_of(4) {
                let work_ns = if n.is_multiple_of(10) {
                    13_000_000
                } else {
                    10_000_000
                };
                world.resource_mut::<FramePacingTrace>().push(PacingTraceRow {
                    start_ns: 1_000 + u64::from(n),
                    cost_ns: work_ns + 5_000_000,
                    swapchain_wait_ns: 5_000_000,
                    ..PacingTraceRow::default()
                });
            }
            world.resource_mut::<RealTime>().tick(start_at + interval * n);
            advance_hitch_report(&mut world);
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let result = &body["result"];
        let p99 = result["p99_ms"].as_f64().expect("p99");
        assert!((p99 - 16.667).abs() < 0.01, "presented interval {p99}");
        let work = &result["work"];
        assert_eq!(work["source"], "pacing_trace");
        assert!(
            (work["p50_ms"].as_f64().expect("p50") - 10.0).abs() < 1e-3,
            "{work}"
        );
        assert!(
            (work["p99_ms"].as_f64().expect("p99") - 13.0).abs() < 1e-3,
            "{work}"
        );
        assert!(
            (work["longest_ms"].as_f64().expect("longest") - 13.0).abs() < 1e-3,
            "{work}"
        );
        // The recorder primes on the first frame and records from the second; each recorded
        // frame with a new pacer row has one work sample, aligned with the recorded frames.
        let expected = (2..=last).filter(|n| !n.is_multiple_of(4)).count();
        assert_eq!(result["frames"].as_u64(), Some(u64::from(last - 1)));
        assert_eq!(
            work["frames"].as_u64(),
            Some(expected as u64),
            "one sample per new pacer row"
        );
        assert_eq!(work["gpu_timed_frames"], 0, "no renderer, no GPU time");
    }

    /// ADR-10170: the frame generation path's `frame_gen_pacing` rows reach `play.hitch_report`:
    /// rows from the measured window only (not the warm-up), each with its kind and times, and
    /// the generated-versus-real interval summary.
    #[test]
    fn frame_gen_pacing_rows_reach_hitch_report() {
        use regia_render::frame_gen::{FrameGenPacing, PresentKind, PresentTag};
        let mut world = World::new();
        world.init_resource::<HitchSessions>();
        world.init_resource::<FrameGenPacing>();
        let start_at = std::time::Instant::now();
        let mut time = RealTime::default();
        time.tick(start_at);
        world.insert_resource(time);
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            &mut world,
            &json!({ "seconds": 0.5, "warmup_s": 0.1 }),
            json!(1),
            tx,
        )
        .expect("starts");
        // 100 real frames a second, each with a generated present 5 ms before its real one;
        // the present thread hands both rows over during the next frame.
        let interval = Duration::from_millis(10);
        let mut answer = None;
        for n in 1..=200u32 {
            let real_ns = u64::from(n) * 10_000_000;
            {
                let mut pacing = world.resource_mut::<FrameGenPacing>();
                let ready_ns = real_ns - 5_000_000;
                pacing.rows.push(
                    PresentTag {
                        kind: PresentKind::Generated,
                        ready_ns,
                    },
                    real_ns - 5_000_000,
                    real_ns - 4_900_000,
                );
                pacing.rows.push(
                    PresentTag {
                        kind: PresentKind::Real,
                        ready_ns,
                    },
                    real_ns,
                    real_ns + 100_000,
                );
            }
            world.resource_mut::<RealTime>().tick(start_at + interval * n);
            advance_hitch_report(&mut world);
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let fg = &body["result"]["frame_gen_pacing"];
        assert_eq!(fg["source"], "cpu_present_return", "{fg}");
        let rows = fg["rows"].as_array().expect("rows");
        assert!(rows.len() >= 80, "{} rows", rows.len());
        assert_eq!(fg["rows_total"].as_u64(), Some(rows.len() as u64));
        // The warm-up's rows are not in the window: the first row is a frame after it.
        let first_ready = rows[0]["ready_ms"].as_f64().expect("ready");
        assert!(first_ready >= 100.0, "a warm-up row leaked in: {first_ready} ms");
        // Rows alternate generated and real, without gaps in seq.
        for pair in rows.windows(2) {
            assert_eq!(pair[1]["seq"].as_u64(), pair[0]["seq"].as_u64().map(|s| s + 1));
            assert_ne!(pair[0]["kind"], pair[1]["kind"]);
        }
        let generated = &fg["generated"];
        assert!(
            (generated["p50_ms"].as_f64().expect("p50") - 5.0).abs() < 1e-6,
            "{generated}"
        );
        assert_eq!(generated["histogram"]["counts"][5], generated["count"]);
        assert!((fg["real"]["p99_ms"].as_f64().expect("p99") - 5.0).abs() < 1e-6);
        assert!((fg["real_frame_intervals"]["p50_ms"].as_f64().expect("p50") - 10.0).abs() < 1e-6);
        assert!(
            fg["midpoint_error"]["p99_ms"].as_f64().expect("mid") < 1e-6,
            "{fg}"
        );
        assert!((fg["ready_to_present"]["p50_ms"].as_f64().expect("ready") - 5.1).abs() < 1e-6);
        assert_eq!(fg["late_presents"], 0);
        assert!((fg["input_to_present_estimate_ms"].as_f64().expect("estimate") - 15.1).abs() < 1e-6);
    }

    /// Without frame generation's pacer the report says so with `null`.
    #[test]
    fn frame_gen_pacing_is_null_without_the_pacer() {
        let mut world = World::new();
        world.init_resource::<HitchSessions>();
        let start_at = std::time::Instant::now();
        let mut time = RealTime::default();
        time.tick(start_at);
        world.insert_resource(time);
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            &mut world,
            &json!({ "seconds": 0.2, "warmup_s": 0.0 }),
            json!(1),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        for n in 1..=100u32 {
            world
                .resource_mut::<RealTime>()
                .tick(start_at + Duration::from_millis(10) * n);
            advance_hitch_report(&mut world);
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        assert!(body["result"]["frame_gen_pacing"].is_null());
    }

    /// ADR-4947: the frame's work is the larger of its CPU work and GPU time; frames without a
    /// pacer row have no work sample, and no rows at all give `null`.
    #[test]
    fn work_takes_the_larger_of_cpu_and_gpu_per_frame() {
        let frame = |gpu_ms: f32| regia_render::HitchFrame {
            frame_ms: 16.7,
            cpu_ms: 2.0,
            gpu_ms,
            counters: Default::default(),
            ..Default::default()
        };
        let frames = [frame(6.0), frame(14.0), frame(0.0), frame(30.0)];
        let cpu = [Some(9.0), Some(8.0), Some(11.0), None];
        let work = work_json(&frames, &cpu, &[]);
        assert_eq!(work["frames"], 3);
        assert_eq!(work["gpu_timed_frames"], 2);
        assert_eq!(work["p50_ms"], 11.0, "{work}");
        assert_eq!(
            work["longest_ms"], 14.0,
            "the GPU-bound frame counts its GPU time"
        );
        assert_eq!(work["cpu_p99_ms"], 11.0);
        assert_eq!(work_json(&frames, &[None, None, None, None], &[]), Value::Null);
        assert_eq!(work_json(&[], &[], &[]), Value::Null);
    }

    #[test]
    fn a_capture_started_mid_frame_does_not_count_the_prior_interval() {
        let mut world = World::new();
        world.init_resource::<HitchSessions>();
        let first = std::time::Instant::now();
        let request_at = first + Duration::from_secs(23);
        let mut time = RealTime::default();
        time.tick(first);
        time.tick(request_at);
        world.insert_resource(time);
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            &mut world,
            &json!({ "seconds": 3.0, "warmup_s": 0.0, "drive": "spawns" }),
            json!(1),
            tx,
        )
        .expect("starts");

        // The request arrives after the clock tick, before Last. The 23-second
        // interval ended before the request and cannot consume its capture window.
        advance_hitch_report(&mut world);
        assert!(rx.try_recv().is_err(), "a new capture must remain active");
        assert!(world.contains_resource::<HitchDrive>());
        for n in 1..=5u32 {
            world
                .resource_mut::<RealTime>()
                .tick(request_at + Duration::from_millis(600) * n);
            advance_hitch_report(&mut world);
            if n < 5 {
                assert!(rx.try_recv().is_err(), "capture ended before three seconds");
            }
        }
        assert!(rx.try_recv().is_ok(), "three seconds of new frames complete it");
        assert!(!world.contains_resource::<HitchDrive>());
    }

    fn frame(frame_ms: f32, gpu_ms: f32) -> regia_render::HitchFrame {
        regia_render::HitchFrame {
            frame_ms,
            gpu_ms,
            ..regia_render::HitchFrame::default()
        }
    }

    #[test]
    fn bound_verdict_counts_each_class_and_names_the_majority() {
        // GPU share 0.5 (cpu), 0.95 (gpu), 0.8 (balanced), no timing (unknown).
        let frames = [
            frame(10.0, 5.0),
            frame(10.0, 5.0),
            frame(10.0, 5.0),
            frame(10.0, 9.5),
            frame(10.0, 8.0),
            frame(10.0, 0.0),
        ];
        let b = bound_json(&frames);
        assert_eq!(b["verdict"], "cpu_bound");
        assert_eq!(b["cpu_bound_frames"], 3);
        assert_eq!(b["gpu_bound_frames"], 1);
        assert_eq!(b["balanced_frames"], 1);
        assert_eq!(b["unknown_frames"], 1);
        assert!((b["cpu_bound_pct"].as_f64().expect("pct") - 60.0).abs() < 1e-9);
    }

    #[test]
    fn bound_verdict_gpu_mixed_and_unknown() {
        assert_eq!(
            bound_json(&[frame(10.0, 9.8), frame(10.0, 9.6), frame(10.0, 5.0)])["verdict"],
            "gpu_bound"
        );
        assert_eq!(
            bound_json(&[frame(10.0, 5.0), frame(10.0, 9.8), frame(10.0, 8.0)])["verdict"],
            "mixed"
        );
        let none = bound_json(&[frame(10.0, 0.0)]);
        assert_eq!(none["verdict"], "unknown");
        assert!(none["gpu_bound_pct"].is_null());
        assert_eq!(bound_json(&[])["verdict"], "unknown");
    }

    #[test]
    fn one_report_at_a_time_and_bounded_seconds() {
        let mut app = app();
        app.update();
        let (tx, _rx) = crossbeam_channel::bounded(1);
        start(app.world_mut(), &json!({ "seconds": 5.0 }), json!(1), tx.clone()).expect("starts");
        assert!(start(app.world_mut(), &json!({}), json!(2), tx.clone()).is_err());
        let mut app = self::app();
        assert!(start(app.world_mut(), &json!({ "seconds": 900.0 }), json!(3), tx).is_err());
    }

    /// A report whose caller already got F0006 is replaced by the next request, which answers;
    /// a report whose caller still waits keeps refusing with F0017.
    #[test]
    fn a_report_whose_caller_timed_out_is_replaced_by_the_retry() {
        let mut app = app();
        app.update();
        let (first_tx, first_rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 600.0, "drive": "chase" }),
            json!(1),
            first_tx.clone(),
        )
        .expect("starts");
        let (waiting_tx, _waiting_rx) = crossbeam_channel::bounded(1);
        let busy = start(app.world_mut(), &json!({}), json!(2), waiting_tx).expect_err("busy");
        assert_eq!(busy.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0017"));
        // The connection's deadline passes: it answers F0006 and marks the request given up.
        crate::server::abandon(first_tx);
        drop(first_rx);
        let (retry_tx, retry_rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.0 }),
            json!(3),
            retry_tx,
        )
        .expect("the retry replaces the orphaned report");
        assert!(
            !app.world().contains_resource::<HitchDrive>(),
            "the orphan's drive ends with it"
        );
        let mut answer = None;
        for _ in 0..200 {
            app.update();
            if let Ok(response) = retry_rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let response = answer.expect("the retry answers");
        let body = serde_json::to_value(&response).expect("json");
        assert_eq!(body["id"], 3, "{body}");
        assert!(body["result"]["frames"].as_u64().is_some_and(|f| f > 0), "{body}");
        assert!(app.world().resource::<HitchSessions>().running.is_none());
    }

    /// A replaced report that had a drive and a retry that has one too: while the retry runs the
    /// world holds the retry's drive alone, and it ends with the retry.
    #[test]
    fn a_retry_with_a_drive_replaces_the_orphans_drive() {
        let mut app = app();
        app.update();
        let (first_tx, first_rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 600.0, "drive": "orphan" }),
            json!(1),
            first_tx.clone(),
        )
        .expect("starts");
        assert_eq!(
            app.world().get_resource::<HitchDrive>(),
            Some(&HitchDrive {
                name: "orphan".to_owned()
            })
        );
        crate::server::abandon(first_tx);
        drop(first_rx);
        let (retry_tx, retry_rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.5, "warmup_s": 0.0, "drive": "retry" }),
            json!(3),
            retry_tx,
        )
        .expect("the retry replaces the orphaned report");
        assert_eq!(
            app.world().get_resource::<HitchDrive>(),
            Some(&HitchDrive {
                name: "retry".to_owned()
            }),
            "the retry's drive alone runs while the retry does"
        );
        let mut answer = None;
        for _ in 0..200 {
            app.update();
            if let Ok(response) = retry_rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let response = answer.expect("the retry answers");
        let body = serde_json::to_value(&response).expect("json");
        assert_eq!(body["id"], 3, "{body}");
        assert_eq!(body["result"]["drive"], "retry", "{body}");
        assert!(
            !app.world().contains_resource::<HitchDrive>(),
            "the retry's drive ends with it"
        );
    }

    #[test]
    fn parameter_bounds_types_and_a_refused_start_leaves_no_session() {
        let (tx, _rx) = crossbeam_channel::bounded(1);
        for (seconds, ok) in [
            (0.09, false),
            (0.1, true),
            (600.0, true),
            (600.1, false),
            (-1.0, false),
            (0.0, false),
        ] {
            let mut app = app();
            app.update();
            let res = start(
                app.world_mut(),
                &json!({ "seconds": seconds }),
                json!(1),
                tx.clone(),
            );
            assert_eq!(res.is_ok(), ok, "seconds {seconds}");
        }
        for bad in [
            json!({ "seconds": "5" }),
            json!({ "seconds": [] }),
            json!({ "warmup_s": "long" }),
            json!({ "drive": 4 }),
            json!({ "drive": ["a"] }),
        ] {
            let mut app = app();
            app.update();
            let err = start(app.world_mut(), &bad, json!(1), tx.clone()).expect_err("type");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
            assert!(
                app.world().resource::<HitchSessions>().running.is_none(),
                "{bad} must not start a session"
            );
            assert!(!app.world().contains_resource::<HitchDrive>());
        }
        // Nulls are the defaults, and the second start reports the stable busy code.
        let mut app = app();
        app.update();
        start(
            app.world_mut(),
            &json!({ "seconds": null, "warmup_s": null, "drive": null }),
            json!(1),
            tx.clone(),
        )
        .expect("nulls");
        let busy = start(app.world_mut(), &json!({}), json!(2), tx).expect_err("busy");
        assert_eq!(busy.code, crate::protocol::INVALID_REQUEST);
        assert_eq!(busy.data.as_ref().and_then(|d| d["code"].as_str()), Some("F0017"));
    }

    #[test]
    fn warmup_is_clamped_and_a_dropped_reply_channel_does_not_panic() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.1, "warmup_s": -5.0 }),
            json!(1),
            tx,
        )
        .expect("negative warmup clamps to 0");
        drop(rx);
        for _ in 0..40 {
            app.update();
        }
        assert!(
            app.world().resource::<HitchSessions>().running.is_none(),
            "the session ends even when nobody listens"
        );
    }

    fn cpu_at(sample_id: u64, total_ms: f32) -> regia_render::FrameCpuTimings {
        regia_render::FrameCpuTimings {
            sample_id,
            total_ms,
            ..Default::default()
        }
    }

    fn gpu_at(sample_id: u64, frame_ms: f32) -> regia_render::GpuTimings {
        regia_render::GpuTimings {
            sample_id,
            frame_ms,
            ..Default::default()
        }
    }

    /// KI-RN-026 (ADR-10193): the renderer's getters keep returning the newest publication, so a
    /// frame that rendered nothing (or whose readback is pending) reads the previous sample
    /// again. The report takes each publication once, and none from before the request.
    #[test]
    fn each_renderer_publication_is_recorded_once() {
        let mut timing = FreshTimings::after(&cpu_at(4, 3.0), &gpu_at(3, 9.0));
        // The samples already out when the report started are not this window's.
        assert_eq!(timing.take(&cpu_at(4, 3.0), &gpu_at(3, 9.0)), (None, None));
        assert_eq!(
            timing.take(&cpu_at(6, 2.5), &gpu_at(3, 9.0)),
            (Some(2.5), None),
            "a CPU sample before its GPU readback resolved"
        );
        assert_eq!(
            timing.take(&cpu_at(8, 2.0), &gpu_at(7, 11.0)),
            (Some(2.0), Some(11.0))
        );
        for _ in 0..5 {
            assert_eq!(
                timing.take(&cpu_at(8, 2.0), &gpu_at(7, 11.0)),
                (None, None),
                "an idle renderer repeats nothing"
            );
        }
        // A replaced renderer's publications have new process-wide ids: they are fresh.
        assert_eq!(
            timing.take(&cpu_at(12, 4.0), &gpu_at(13, 5.0)),
            (Some(4.0), Some(5.0))
        );
    }

    /// The CPU and GPU percentiles read the fresh publications only: a run where the renderer
    /// published one slow GPU sample and then idled reports that one sample, not ten copies, and
    /// stale frames (0, absent) do not drag the median to zero.
    #[test]
    fn hitch_percentiles_read_fresh_publications_only() {
        let frame = |cpu_ms: f32, gpu_ms: f32| regia_render::HitchFrame {
            frame_ms: 16.7,
            cpu_ms,
            gpu_ms,
            counters: Default::default(),
            ..Default::default()
        };
        // Four fresh frames at 6 ms GPU, then a 30 ms sample and nine idle frames.
        let mut frames = vec![frame(2.0, 6.0); 4];
        let mut fresh = vec![(true, true); 4];
        frames.push(frame(2.0, 30.0));
        fresh.push((true, true));
        for _ in 0..9 {
            frames.push(frame(0.0, 0.0));
            fresh.push((false, false));
        }
        // The v0.6.0 read (raw getters every frame) recorded the 30 ms sample on the nine idle
        // frames too, and its GPU median was that one slow sample.
        let raw: Vec<_> = frames
            .iter()
            .map(|f| if f.gpu_ms > 0.0 { *f } else { frame(2.0, 30.0) })
            .collect();
        assert_eq!(HitchReport::new(&raw, HitchTargets::SPEC).gpu_p50_ms, 30.0);
        let mut report = HitchReport::new(&frames, HitchTargets::SPEC);
        let counts = fresh_percentiles(&mut report, &frames, &fresh);
        assert_eq!(counts, json!({ "frames": 14, "cpu": 5, "gpu": 5 }));
        assert_eq!(report.gpu_p50_ms, 6.0);
        assert_eq!(report.gpu_p99_ms, 30.0);
        assert_eq!(report.cpu_p50_ms, 2.0);
    }

    /// With no renderer the report reads no publication: `fresh_samples` counts zero and the
    /// GPU block stays null.
    #[test]
    fn a_report_without_a_renderer_counts_no_fresh_samples() {
        let mut app = app();
        app.update();
        let (tx, rx) = crossbeam_channel::bounded(1);
        start(
            app.world_mut(),
            &json!({ "seconds": 0.2, "warmup_s": 0.0 }),
            json!(3),
            tx,
        )
        .expect("starts");
        let mut answer = None;
        for _ in 0..100 {
            app.update();
            if let Ok(response) = rx.try_recv() {
                answer = Some(response);
                break;
            }
        }
        let body = serde_json::to_value(answer.expect("answers")).expect("json");
        let result = &body["result"];
        assert_eq!(result["fresh_samples"]["cpu"], 0, "{result}");
        assert_eq!(result["fresh_samples"]["gpu"], 0, "{result}");
        assert!(result["fresh_samples"]["frames"].as_u64().is_some_and(|n| n > 0));
    }

    /// G-05 (stall attribution, review row S4): one slow render followed by update-only ticks is
    /// recorded once; the ticks that carry no new publication read 0 ("unknown"), and a new
    /// publication (a new `sample_id`, even with an equal value) is recorded again.
    #[test]
    fn a_publication_is_recorded_once_per_report() {
        use regia_render::{FrameCpuTimings, GpuTimings};
        let cpu = |sample_id: u64, total_ms: f32| FrameCpuTimings {
            sample_id,
            total_ms,
            ..FrameCpuTimings::default()
        };
        let gpu = |sample_id: u64, frame_ms: f32| GpuTimings {
            sample_id,
            frame_ms,
            ..GpuTimings::default()
        };
        // G-05's case list, on the one taker (KI-RN-026 and G-05 fixed the same repeat).
        let mut seen = FreshTimings::default();
        // Never published (sample_id 0) is unknown, whatever the value.
        assert_eq!(seen.take(&cpu(0, 9.0), &gpu(0, 9.0)), (None, None));
        // One slow render, then update-only ticks that read the same publication.
        assert_eq!(seen.take(&cpu(1, 40.0), &gpu(1, 30.0)), (Some(40.0), Some(30.0)));
        for _ in 0..8 {
            assert_eq!(seen.take(&cpu(1, 40.0), &gpu(1, 30.0)), (None, None));
        }
        // A GPU readback lands a render late: the CPU and GPU sides advance independently.
        assert_eq!(seen.take(&cpu(2, 5.0), &gpu(1, 30.0)), (Some(5.0), None));
        assert_eq!(seen.take(&cpu(2, 5.0), &gpu(2, 5.0)), (None, Some(5.0)));
        // A new publication with an equal value is a new sample.
        assert_eq!(seen.take(&cpu(3, 5.0), &gpu(3, 5.0)), (Some(5.0), Some(5.0)));
    }
}
