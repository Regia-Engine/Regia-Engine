// SPDX-License-Identifier: MPL-2.0
//! `anim.synthesize` and `anim.synthesize_preview`: constraint-driven motion synthesis from a
//! registered motion database (gap C59-ML1, ADR-10991, `book/agents/motion-synthesis.md`).
//!
//! Both take a database (an asset path the app has registered or can load, with its skeleton and
//! clips), a root path of timed ground points, optional key poses, a seed and optional settings.
//! The preview runs on the calling thread and answers the report without writing anything;
//! `anim.synthesize` answers a job id (`anim_synth:<n>`) at once, runs the synthesis on a worker
//! thread with progress (`agent.job_status`, cancellable with `agent.job_cancel`) and writes the
//! clip as a cooked clip file under the project (temporary file, then rename).
//!
//! Reason codes (in brackets in the message, and the job's `error.reason`): `bad_params`,
//! `unknown_database`, `database_not_playable`, `bad_path`, `synth_write_failed`, and the
//! synthesis codes of `regia_animation::motion_synthesis::SynthError::code`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use regia_animation::AnimationClip;
use regia_animation::motion_matching::{MotionDatabase, MotionDatabases};
use regia_animation::motion_synthesis::{
    KeyPose, KeyPoseTarget, PathPoint, SynthError, SynthReport, SynthRequest, SynthResult, SynthSettings,
    SynthSource, encode_clip_file, synthesize,
};
use regia_animation::skeleton::Skeleton;
use regia_app::prelude::*;
use regia_core::math::Vec2;
use serde_json::{Map, Value, json};

use crate::jobs::JobRegistry;
use crate::protocol::RpcError;

const JOB_KIND: &str = "anim_synth";
/// Longest output clip name.
const MAX_NAME: usize = 128;

/// Worker threads of `anim.synthesize` jobs, by job id (tests join them; the app never needs
/// to).
#[derive(Resource, Default)]
pub struct SynthWorkers {
    joins: Mutex<Vec<(String, JoinHandle<()>)>>,
}

impl SynthWorkers {
    /// Wait for the worker of job `job` (a no-op for an unknown or already joined job).
    pub fn join(&self, job: &str) {
        let handle = {
            let mut joins = self.joins.lock().unwrap_or_else(PoisonError::into_inner);
            let index = joins.iter().position(|(id, _)| id == job);
            index.map(|i| joins.remove(i).1)
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn bad(reason: &str, message: impl std::fmt::Display) -> RpcError {
    RpcError::invalid_params(format!("[{reason}] {message}"))
}

fn synth_error(error: &SynthError) -> RpcError {
    bad(error.code(), error)
}

fn number(value: &Value, what: &str) -> Result<f32, RpcError> {
    value
        .as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad("bad_params", format!("`{what}` must be a finite number")))
}

fn ground(value: &Value, what: &str) -> Result<Vec2, RpcError> {
    match value.as_array().map(Vec::as_slice) {
        Some([x, z]) => Ok(Vec2::new(number(x, what)?, number(z, what)?)),
        _ => Err(bad("bad_params", format!("`{what}` must be [x, z]"))),
    }
}

fn parse_path(params: &Value) -> Result<Vec<PathPoint>, RpcError> {
    let points = params.get("path").and_then(Value::as_array).ok_or_else(|| {
        bad(
            "bad_params",
            "`path` must be an array of { t, position: [x, z], facing? }",
        )
    })?;
    points
        .iter()
        .enumerate()
        .map(|(i, point)| {
            let t = point
                .get("t")
                .ok_or_else(|| bad("bad_params", format!("path[{i}] has no `t`")))?;
            let position = point
                .get("position")
                .ok_or_else(|| bad("bad_params", format!("path[{i}] has no `position`")))?;
            let facing = match point.get("facing") {
                None | Some(Value::Null) => None,
                Some(f) => Some(number(f, &format!("path[{i}].facing"))?),
            };
            Ok(PathPoint {
                time: number(t, &format!("path[{i}].t"))?,
                position: ground(position, &format!("path[{i}].position"))?,
                facing,
            })
        })
        .collect()
}

fn parse_poses(params: &Value) -> Result<Vec<KeyPose>, RpcError> {
    let Some(poses) = params.get("poses").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let poses = poses.as_array().ok_or_else(|| {
        bad(
            "bad_params",
            "`poses` must be an array of { t, clip, frame } or { t, tag }",
        )
    })?;
    poses
        .iter()
        .enumerate()
        .map(|(i, pose)| {
            let time = pose
                .get("t")
                .ok_or_else(|| bad("bad_params", format!("poses[{i}] has no `t`")))
                .and_then(|t| number(t, &format!("poses[{i}].t")))?;
            let target = match (pose.get("clip"), pose.get("frame"), pose.get("tag")) {
                (Some(clip), Some(frame), None) => KeyPoseTarget::Frame {
                    clip: clip
                        .as_str()
                        .ok_or_else(|| bad("bad_params", format!("poses[{i}].clip must be a string")))?
                        .to_owned(),
                    frame: frame
                        .as_u64()
                        .and_then(|f| usize::try_from(f).ok())
                        .ok_or_else(|| {
                            bad("bad_params", format!("poses[{i}].frame must be an integer >= 0"))
                        })?,
                },
                (None, None, Some(tag)) => KeyPoseTarget::Tag(
                    tag.as_str()
                        .ok_or_else(|| bad("bad_params", format!("poses[{i}].tag must be a string")))?
                        .to_owned(),
                ),
                _ => {
                    return Err(bad(
                        "bad_params",
                        format!("poses[{i}] needs either `clip` and `frame`, or `tag`"),
                    ));
                }
            };
            Ok(KeyPose { time, target })
        })
        .collect()
}

fn parse_settings(params: &Value) -> Result<SynthSettings, RpcError> {
    let mut s = SynthSettings::default();
    let Some(object) = params.get("settings").filter(|v| !v.is_null()) else {
        return Ok(s);
    };
    let object = object
        .as_object()
        .ok_or_else(|| bad("bad_params", "`settings` must be an object"))?;
    for (key, value) in object {
        let what = format!("settings.{key}");
        let count = || {
            value
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| bad("bad_params", format!("`{what}` must be an integer")))
        };
        match key.as_str() {
            "beam_width" => s.beam_width = count()?,
            "candidates" => s.candidates = count()?,
            "foot_lock" => {
                s.foot_lock = value
                    .as_bool()
                    .ok_or_else(|| bad("bad_params", format!("`{what}` must be true or false")))?;
            }
            "decision_interval" => s.decision_interval = number(value, &what)?,
            "transition_cost" => s.transition_cost = number(value, &what)?,
            "transition_pose_weight" => s.transition_pose_weight = number(value, &what)?,
            "pose_threshold" => s.pose_threshold = number(value, &what)?,
            "position_weight" => s.position_weight = number(value, &what)?,
            "facing_weight" => s.facing_weight = number(value, &what)?,
            "key_pose_weight" => s.key_pose_weight = number(value, &what)?,
            "key_pose_lookahead" => s.key_pose_lookahead = number(value, &what)?,
            "lookahead_weight" => s.lookahead_weight = number(value, &what)?,
            "blend_time" => s.blend_time = number(value, &what)?,
            "foot_release" => s.foot_release = number(value, &what)?,
            "speed_margin" => s.speed_margin = number(value, &what)?,
            other => return Err(bad("bad_params", format!("unknown setting `{other}`"))),
        }
    }
    Ok(s)
}

fn settings_json(s: &SynthSettings) -> Value {
    json!({
        "beam_width": s.beam_width, "candidates": s.candidates, "decision_interval": s.decision_interval,
        "transition_cost": s.transition_cost, "transition_pose_weight": s.transition_pose_weight,
        "pose_threshold": s.pose_threshold, "position_weight": s.position_weight,
        "facing_weight": s.facing_weight, "key_pose_weight": s.key_pose_weight,
        "key_pose_lookahead": s.key_pose_lookahead, "lookahead_weight": s.lookahead_weight,
        "blend_time": s.blend_time, "foot_lock": s.foot_lock, "foot_release": s.foot_release,
        "speed_margin": s.speed_margin,
    })
}

/// The report as the protocol shows it.
pub fn report_json(report: &SynthReport) -> Value {
    json!({
        "duration": report.duration,
        "frames": report.frames,
        "sample_rate": report.sample_rate,
        "max_path_error": report.max_path_error,
        "max_search_path_error": report.max_search_path_error,
        "mean_search_path_error": report.mean_search_path_error,
        "max_facing_error": report.max_facing_error,
        "contacts": report.contacts,
        "foot_skate_mean_cm": report.foot_skate_mean_cm,
        "foot_skate_max_cm": report.foot_skate_max_cm,
        "transitions": report.transitions,
        "transition_list": report.transition_list.iter().map(|t| json!({
            "time": t.time, "from_clip": t.from_clip, "to_clip": t.to_clip,
            "to_time": t.to_time, "pose_cost": t.pose_cost,
        })).collect::<Vec<_>>(),
        "cost": report.cost,
        "median_pose_nn": report.median_pose_nn,
        "pose_threshold": report.pose_threshold,
        "top_speed": report.top_speed,
        "key_poses": report.key_poses.iter().map(|k| json!({
            "time": k.time, "target": k.target, "pose_distance": k.pose_distance,
            "tag_present": k.tag_present, "reached": k.reached,
        })).collect::<Vec<_>>(),
        "states_expanded": report.states_expanded,
    })
}

/// A database with what synthesis needs from it.
struct Loaded {
    database: Arc<MotionDatabase>,
    skeleton: Arc<Skeleton>,
    clips: Arc<[AnimationClip]>,
}

fn load(world: &mut World, path: &str) -> Result<Loaded, RpcError> {
    if path.trim().is_empty() {
        return Err(bad("bad_params", "`database` is an empty path"));
    }
    world.init_resource::<MotionDatabases>();
    let known = world
        .get_resource::<MotionDatabases>()
        .is_some_and(|d| d.get(path).is_some());
    if !known {
        let loaded = world.resource_scope(|world, mut databases: Mut<MotionDatabases>| {
            world
                .get_resource_mut::<regia_asset::AssetServer>()
                .map(|mut server| databases.load_from_server(&mut server, path).map(|_| ()))
        });
        match loaded {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(bad(error.code(), format!("motion database {path:?}: {error}"))),
            None => {
                return Err(bad(
                    "unknown_database",
                    format!(
                        "no motion database asset named {path:?} is loaded (and the app has no asset server)"
                    ),
                ));
            }
        }
    }
    let databases = world.resource::<MotionDatabases>();
    let entry = databases.get(path).ok_or_else(|| {
        bad(
            "unknown_database",
            format!("no motion database asset named {path:?}"),
        )
    })?;
    match (&entry.skeleton, &entry.clips) {
        (Some(skeleton), Some(clips)) => Ok(Loaded {
            database: entry.database.clone(),
            skeleton: skeleton.clone(),
            clips: clips.clone(),
        }),
        _ => Err(bad(
            "database_not_playable",
            format!("motion database {path:?} has no skeleton or clips (load it with its dependencies)"),
        )),
    }
}

/// The property a sequencer Vec3 track names to be a synthesis path track (a `.seq.ron` Vec3
/// track on any property is already legal; this name only says what it is for).
pub const SYNTH_PATH_PROPERTY: &str = "anim.synth_path";

/// Largest `.seq.ron` a path track is read from, bytes.
const MAX_SEQUENCE_BYTES: u64 = 16 << 20;

/// The path from a sequencer track: `path_track: { sequence, track }` names a Vec3 track (on
/// [`SYNTH_PATH_PROPERTY`] or `transform.position`) of a project `.seq.ron`; its `x`, `z` are
/// sampled at every key and every quarter second between the first and the last key (eases and
/// tangents as the sequencer plays them), shifted so the first key is at time 0. Returns the path
/// and the shift (the sequence time of the first key).
fn path_from_track(root: &std::path::Path, spec: &Value) -> Result<(Vec<PathPoint>, f32), RpcError> {
    use regia_framework::sequencer::{Channel, Sequence, sample::ChannelValue};
    let fail = |message: String| bad("synth_path_track", message);
    let sequence = crate::params::opt_str(spec, "sequence")?
        .filter(|p| p.to_ascii_lowercase().ends_with(".seq.ron"))
        .ok_or_else(|| {
            bad(
                "bad_params",
                "`path_track.sequence` must be a project-relative .seq.ron path",
            )
        })?;
    let track = spec
        .get("track")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("bad_params", "`path_track.track` must be a track name"))?;
    let file = crate::req_path::project_file_in(root, "path_track.sequence", sequence)
        .map_err(|e| fail(format!("{sequence:?}: {}", e.message)))?;
    let bytes = crate::req_path::read_file_capped(&file, MAX_SEQUENCE_BYTES)
        .map_err(|e| fail(format!("cannot read {sequence:?}: {e}")))?;
    let text = String::from_utf8(bytes).map_err(|_| fail(format!("{sequence:?} is not UTF-8")))?;
    let parsed = Sequence::from_ron(&text).map_err(|e| fail(format!("{sequence:?}: {e}")))?;
    let found = parsed
        .tracks
        .iter()
        .find(|t| t.name == track)
        .ok_or_else(|| fail(format!("{sequence:?} has no track named {track:?}")))?;
    let Channel::Vec3(keys) = &found.keys else {
        return Err(fail(format!("track {track:?} is not a Vec3 track")));
    };
    if found.property != SYNTH_PATH_PROPERTY && found.property != "transform.position" {
        return Err(fail(format!(
            "track {track:?} is on {:?}; a path track is a Vec3 track on {SYNTH_PATH_PROPERTY:?} or \"transform.position\"",
            found.property
        )));
    }
    let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
        return Err(fail(format!("track {track:?} has no keys")));
    };
    let (start, end) = (first.time, last.time);
    use regia_animation::motion_synthesis::{SYNTH_MAX_DURATION, SYNTH_MAX_PATH_POINTS};
    let duration = end - start;
    if !duration.is_finite() || duration > SYNTH_MAX_DURATION {
        return Err(fail(format!(
            "track {track:?} exceeds the {SYNTH_MAX_DURATION}-second synthesis limit"
        )));
    }
    if keys.len() > SYNTH_MAX_PATH_POINTS {
        return Err(fail(format!(
            "track {track:?} has more than {SYNTH_MAX_PATH_POINTS} keys"
        )));
    }
    // Sample the channel in clip-relative time: absolute f32 times can be too large for
    // adding a quarter second to advance. Easing and tangent slopes keep their units.
    let mut relative_keys = keys.clone();
    for key in &mut relative_keys {
        key.time -= start;
    }
    let mut times: Vec<f32> = relative_keys.iter().map(|k| k.time).collect();
    let steps = (duration / 0.25).ceil() as usize;
    times.extend((0..steps).map(|i| i as f32 * 0.25));
    times.sort_by(f32::total_cmp);
    times.dedup();
    if times.len() > SYNTH_MAX_PATH_POINTS {
        return Err(fail(format!(
            "track {track:?} expands to more than {SYNTH_MAX_PATH_POINTS} path points"
        )));
    }
    let channel = Channel::Vec3(relative_keys);
    let path = times
        .iter()
        .map(|&time| {
            let ChannelValue::Vec3(v) = channel.sample(time) else {
                return PathPoint {
                    time,
                    position: Vec2::ZERO,
                    facing: None,
                };
            };
            PathPoint {
                time,
                position: Vec2::new(v[0], v[2]),
                facing: None,
            }
        })
        .collect();
    Ok((path, start))
}

/// Parse a synthesis request (the parameters of `anim.synthesize_preview`; `regia anim synth`
/// reads the same JSON): the database path, the request, and the sequence time a `path_track`
/// starts at (`None` for an explicit `path`). `root` is the project a `path_track` reads from.
///
/// # Errors
///
/// `F0002` with a bracketed reason (`bad_params`, `synth_path_track`).
pub fn parse_request(
    root: &std::path::Path,
    params: &Value,
) -> Result<(String, SynthRequest, Option<f32>), RpcError> {
    let database = params
        .get("database")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("bad_params", "`database` must be the database's asset path"))?
        .to_owned();
    let name = match params.get("name") {
        None | Some(Value::Null) => "synth".to_owned(),
        Some(v) => v
            .as_str()
            .filter(|n| {
                !n.is_empty()
                    && n.len() <= MAX_NAME
                    && n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            })
            .ok_or_else(|| {
                bad(
                    "bad_params",
                    format!("`name` must be 1 to {MAX_NAME} characters of a-z, A-Z, 0-9, _, - or ."),
                )
            })?
            .to_owned(),
    };
    let seed = match params.get("seed") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| bad("bad_params", "`seed` must be an integer >= 0"))?,
    };
    let (path, offset) = match (
        params.get("path_track").filter(|v| !v.is_null()),
        params.get("path"),
    ) {
        (Some(_), Some(p)) if !p.is_null() => {
            return Err(bad("bad_params", "pass either `path` or `path_track`, not both"));
        }
        (Some(spec), _) => {
            let (path, offset) = path_from_track(root, spec)?;
            (path, Some(offset))
        }
        _ => (parse_path(params)?, None),
    };
    Ok((
        database,
        SynthRequest {
            name,
            path,
            poses: parse_poses(params)?,
            seed,
            settings: parse_settings(params)?,
        },
        offset,
    ))
}

fn run(
    loaded: &Loaded,
    request: &SynthRequest,
    progress: &mut dyn FnMut(f32) -> bool,
) -> Result<SynthResult, SynthError> {
    let source = SynthSource {
        database: &loaded.database,
        skeleton: &loaded.skeleton,
        clips: &loaded.clips,
    };
    synthesize(&source, request, progress)
}

fn summary(
    database: &str,
    request: &SynthRequest,
    result: &SynthResult,
    offset: Option<f32>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("path_offset".into(), json!(offset));
    out.insert("database".into(), json!(database));
    out.insert("name".into(), json!(request.name));
    out.insert("seed".into(), json!(request.seed));
    out.insert("settings".into(), settings_json(&request.settings));
    out.insert("report".into(), report_json(&result.report));
    out.insert(
        "clip".into(),
        json!({
            "name": result.clip.name,
            "duration": result.clip.duration,
            "sample_rate": result.clip.sample_rate,
            "tracks": result.clip.tracks.len(),
        }),
    );
    out
}

/// `anim.synthesize_preview { database, path, poses?, seed?, settings?, name? }`: synthesize on
/// the calling thread and answer the report; nothing is written.
#[doc(hidden)]
pub fn preview(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (database, request, offset) = parse_request(&crate::req_path::project_root(world), params)?;
    let loaded = load(world, &database)?;
    let result = run(&loaded, &request, &mut |_| true).map_err(|e| synth_error(&e))?;
    let mut out = summary(&database, &request, &result, offset);
    // The root path every half second, for a quick look (`[t, x, z]`).
    let mut pose = loaded.skeleton.bind_pose_pose();
    let root = loaded.database.schema().root_joint as usize;
    let mut samples = Vec::new();
    let mut t = 0.0f32;
    while t <= result.clip.duration + 1e-4 {
        pose.clone_from(&loaded.skeleton.bind_pose_pose());
        result.clip.sample_pose(t, &mut pose);
        let globals = loaded.skeleton.globals(&pose, None);
        if let Some(m) = globals.get(root) {
            samples.push(json!([t, m.w_axis.x, m.w_axis.z]));
        }
        t += 0.5;
    }
    out.insert("root_samples".into(), Value::Array(samples));
    out.insert("written".into(), json!(false));
    Ok(Value::Object(out))
}

/// The output file: `output` (a project-relative `.cooked` path) or `anim/synth/<name>.cooked`.
fn output_path(world: &World, params: &Value, name: &str) -> Result<(String, PathBuf), RpcError> {
    let rel = match params.get("output") {
        None | Some(Value::Null) => format!("anim/synth/{name}.cooked"),
        Some(v) => v
            .as_str()
            .filter(|p| p.to_ascii_lowercase().ends_with(".cooked"))
            .ok_or_else(|| {
                bad(
                    "bad_path",
                    "`output` must be a project-relative path ending in .cooked",
                )
            })?
            .replace('\\', "/"),
    };
    let full = crate::req_path::project_path(world, "output", &rel)
        .map_err(|e| bad("bad_path", format!("`output` {rel:?}: {}", e.message)))?;
    Ok((rel, full))
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Jobs run at the same time and may share an output, so each write has a temp file of its own.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("cooked.tmp{}-{serial}", std::process::id()));
    crate::req_path::write_new_temp(&tmp, bytes)?;
    crate::confined_fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// `anim.synthesize { database, path, poses?, seed?, settings?, name?, output? }`: start a job
/// (`anim_synth:<n>`) that synthesizes the clip on a worker thread and writes it; answers
/// `{ job, output }` at once. The job's result is `{ output, bytes, report, ... }`.
#[doc(hidden)]
pub fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (database, request, offset) = parse_request(&crate::req_path::project_root(world), params)?;
    let (rel, full) = output_path(world, params, &request.name)?;
    let loaded = load(world, &database)?;
    world.init_resource::<JobRegistry>();
    world.init_resource::<SynthWorkers>();
    let (job, handle) =
        world
            .resource_mut::<JobRegistry>()
            .start(JOB_KIND, format!("synthesize {}", request.name), true);
    let label = rel.clone();
    let worker_handle = handle.clone();
    let spawned = std::thread::Builder::new()
        .name("regia-anim-synth".into())
        .spawn(move || {
            let handle = worker_handle;
            let _span = tracing::info_span!(target: "regia_agent", "anim_synth_job").entered();
            handle.progress(Some(0.0), "searching");
            let mut progress = |fraction: f32| {
                handle.progress(Some(f64::from(fraction)), "synthesizing");
                !handle.cancel_requested()
            };
            let result = match run(&loaded, &request, &mut progress) {
                Ok(result) => result,
                Err(SynthError::Cancelled) => {
                    handle.finish_as(json!({ "output": label, "written": false }), true);
                    return;
                }
                Err(error) => {
                    handle.fail(error.code(), error.to_string());
                    return;
                }
            };
            let bytes = match encode_clip_file(&result.clip) {
                Ok(bytes) => bytes,
                Err(message) => {
                    handle.fail("synth_write_failed", message);
                    return;
                }
            };
            if let Err(error) = write_atomic(&full, &bytes) {
                handle.fail("synth_write_failed", format!("cannot write {label}: {error}"));
                return;
            }
            let mut out = summary(&database, &request, &result, offset);
            out.insert("output".into(), json!(label));
            out.insert("bytes".into(), json!(bytes.len()));
            out.insert("written".into(), json!(true));
            handle.finish(Value::Object(out));
        });
    match spawned {
        Ok(join) => {
            let workers = world.resource::<SynthWorkers>();
            let mut joins = workers.joins.lock().unwrap_or_else(PoisonError::into_inner);
            joins.retain(|(_, worker)| !worker.is_finished());
            joins.push((job.clone(), join));
            Ok(json!({ "job": job, "output": rel }))
        }
        Err(error) => {
            handle.fail("synth_write_failed", format!("cannot start the worker: {error}"));
            Err(bad(
                "synth_write_failed",
                format!("cannot start the worker: {error}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_animation::clip::{JointTrack, TrackCurve};
    use regia_animation::motion_matching::{FeatureSchema, LoadedMotionDatabase, MotionClip};
    use regia_animation::pose::translated;
    use regia_core::math::{Quat, Vec3};

    /// A root walking at `speed` m/s with two feet that stay planted for half a second each.
    fn walk(name: &str, speed: f32) -> AnimationClip {
        let duration = 2.0;
        let times: Vec<f32> = (0..=120).map(|k| k as f32 / 60.0).collect();
        let mut clip = AnimationClip::empty(name, duration);
        clip.tracks.push(JointTrack {
            joint: 0,
            translations: TrackCurve::Animated {
                times: times.clone(),
                values: times.iter().map(|&t| Vec3::new(0.0, 0.0, speed * t)).collect(),
                exact_rotation: false,
            },
            rotations: TrackCurve::Static(Quat::IDENTITY),
            scales: TrackCurve::Static(Vec3::ONE),
        });
        for (joint, x, offset) in [(1u32, -0.1f32, 0.0f32), (2, 0.1, 0.5)] {
            clip.tracks.push(JointTrack {
                joint,
                translations: TrackCurve::Animated {
                    times: times.clone(),
                    values: times
                        .iter()
                        .map(|&t| {
                            let phase = (t + offset).rem_euclid(1.0);
                            let start = t - phase;
                            let pin = |s: f32| speed * (s + 0.25);
                            let z = if phase < 0.5 {
                                pin(start)
                            } else {
                                let u = (phase - 0.5) / 0.5;
                                pin(start) + (pin(start + 1.0) - pin(start)) * u
                            };
                            Vec3::new(x, 0.0, z - speed * t)
                        })
                        .collect(),
                    exact_rotation: false,
                },
                rotations: TrackCurve::Static(Quat::IDENTITY),
                scales: TrackCurve::Static(Vec3::ONE),
            });
        }
        clip
    }

    fn world() -> (World, std::path::PathBuf) {
        let skeleton = Skeleton::from_local_bind(
            vec!["root".into(), "foot_l".into(), "foot_r".into()],
            vec![None, Some(0), Some(0)],
            vec![
                translated(Vec3::ZERO),
                translated(Vec3::new(-0.1, 0.0, 0.0)),
                translated(Vec3::new(0.1, 0.0, 0.0)),
            ],
        )
        .expect("skeleton");
        let clips = vec![walk("idle", 0.0), walk("walk", 1.5)];
        let sources: Vec<MotionClip<'_>> = clips
            .iter()
            .map(|clip| MotionClip { clip, looping: true })
            .collect();
        let db = MotionDatabase::build(&skeleton, &sources, FeatureSchema::new(0, vec![1, 2])).expect("db");
        let mut world = World::new();
        let mut databases = MotionDatabases::default();
        databases.insert(
            "anim/test.motiondb.ron",
            LoadedMotionDatabase::built(db, skeleton, clips),
        );
        world.insert_resource(databases);
        let dir = regia_test_utils::unique_temp_dir("anim_synth");
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(dir.clone()),
        });
        (world, dir)
    }

    fn straight() -> Value {
        json!({
            "database": "anim/test.motiondb.ron",
            "path": [ { "t": 0, "position": [0, 0] }, { "t": 2, "position": [0, 3] }, { "t": 4, "position": [0, 6] } ],
            "seed": 3,
        })
    }

    fn reason(result: Result<Value, RpcError>) -> String {
        let error = result.expect_err("an error");
        error
            .message
            .split(']')
            .next()
            .unwrap_or_default()
            .trim_start_matches('[')
            .to_owned()
    }

    #[test]
    fn preview_reports_without_writing() {
        let (mut world, dir) = world();
        let out = preview(&mut world, &straight()).expect("preview");
        assert_eq!(out["written"], false);
        assert!(
            out["report"]["max_path_error"]
                .as_f64()
                .is_some_and(|e| e <= 0.05),
            "{out}"
        );
        assert_eq!(out["root_samples"].as_array().map(Vec::len), Some(9));
        assert!(!dir.join("anim").exists(), "the preview writes nothing");
    }

    #[test]
    fn synthesize_writes_the_clip_through_a_job() {
        let (mut world, dir) = world();
        let mut params = straight();
        params["name"] = json!("walk_line");
        let answer = start(&mut world, &params).expect("start");
        let job = answer["job"].as_str().expect("job id").to_owned();
        assert!(job.starts_with("anim_synth:"));
        assert_eq!(answer["output"], "anim/synth/walk_line.cooked");
        world.resource::<SynthWorkers>().join(&job);
        let status = crate::jobs::job_status(&mut world, &json!({ "job": job }), &mut |_, _, _| {
            Err(RpcError::invalid_params("no providers"))
        })
        .expect("status");
        assert_eq!(status["state"], "done", "{status}");
        let file = dir.join("anim/synth/walk_line.cooked");
        let bytes = std::fs::read(&file).expect("clip file");
        let (_, clip) = regia_animation::cooked::load_cooked_clip(&bytes).expect("a cooked clip");
        assert_eq!(clip.name, "walk_line");
        assert!((clip.duration - 4.0).abs() < 1e-5);
        assert_eq!(status["result"]["bytes"].as_u64(), Some(bytes.len() as u64));
    }

    #[test]
    fn a_sequencer_path_track_is_the_path() {
        let (mut world, dir) = world();
        std::fs::create_dir_all(dir.join("cine")).expect("dir");
        let seq = r#"(version: 6, name: "walk", tracks: [
            (name: "hero_path", target: "hero", property: "anim.synth_path",
             keys: Vec3([(time: 1.0, value: (0.0, 0.0, 0.0)), (time: 5.0, value: (0.0, 0.0, 6.0))])),
            (name: "hero_pos", target: "hero", property: "opacity",
             keys: Vec3([(time: 0.0, value: (0.0, 0.0, 0.0)), (time: 1.0, value: (0.0, 0.0, 1.0))])),
        ])"#;
        std::fs::write(dir.join("cine/walk.seq.ron"), seq).expect("write");
        let params = json!({
            "database": "anim/test.motiondb.ron",
            "path_track": { "sequence": "cine/walk.seq.ron", "track": "hero_path" },
        });
        let out = preview(&mut world, &params).expect("preview");
        assert_eq!(out["path_offset"].as_f64(), Some(1.0));
        assert!(
            (out["report"]["duration"].as_f64().unwrap_or(0.0) - 4.0).abs() < 1e-5,
            "{out}"
        );
        assert!(
            out["report"]["max_path_error"]
                .as_f64()
                .is_some_and(|e| e <= 0.05),
            "{out}"
        );
        let mut wrong = params.clone();
        wrong["path_track"]["track"] = json!("hero_pos");
        assert_eq!(reason(preview(&mut world, &wrong)), "synth_path_track");
        let mut missing = params.clone();
        missing["path_track"]["track"] = json!("nope");
        assert_eq!(reason(preview(&mut world, &missing)), "synth_path_track");
        let mut both = params;
        both["path"] = json!([]);
        assert_eq!(reason(preview(&mut world, &both)), "bad_params");
    }

    #[test]
    fn path_tracks_reject_excessive_duration_before_sampling() {
        let dir = regia_test_utils::unique_temp_dir("synth_track_limits");
        std::fs::create_dir_all(&dir).expect("dir");
        let seq = r#"(version: 6, name: "long", tracks: [
            (name: "path", target: "hero", property: "anim.synth_path",
             keys: Vec3([(time: 0.0, value: (0.0, 0.0, 0.0)), (time: 601.0, value: (0.0, 0.0, 1.0))])),
        ])"#;
        std::fs::write(dir.join("long.seq.ron"), seq).expect("write");
        let spec = json!({ "sequence": "long.seq.ron", "track": "path" });
        assert_eq!(
            reason(path_from_track(&dir, &spec).map(|_| Value::Null)),
            "synth_path_track"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_tracks_bound_the_combined_key_and_regular_samples() {
        use regia_animation::motion_synthesis::SYNTH_MAX_PATH_POINTS;
        use regia_framework::sequencer::{Channel, Ease, Sequence, Vec3Key};
        let dir = regia_test_utils::unique_temp_dir("synth_track_points");
        std::fs::create_dir_all(&dir).expect("dir");
        let mut seq = Sequence::from_ron(
            r#"(version: 6, tracks: [
            (name: "path", target: "hero", property: "anim.synth_path",
             keys: Vec3([(time: 0.0, value: (0.0, 0.0, 0.0))])),
        ])"#,
        )
        .expect("sequence");
        // Each case has a valid duration. The second has fewer than the key limit,
        // but its quarter-second samples push the combined path over the limit.
        for count in [SYNTH_MAX_PATH_POINTS + 1, SYNTH_MAX_PATH_POINTS - 1] {
            // Binary-exact spacing that does not divide a quarter second: the regular
            // samples at 0.25 and 0.5 add at least two points beyond these source keys.
            let keys: Vec<_> = (0..count)
                .map(|i| Vec3Key::new(i as f32 * (3.0 / 256.0), [0.0; 3], Ease::Linear))
                .collect();
            assert!(!keys.iter().any(|key| key.time == 0.25 || key.time == 0.5));
            seq.tracks[0].keys = Channel::Vec3(keys);
            std::fs::write(dir.join("dense.seq.ron"), seq.to_ron().expect("ron")).expect("write");
            let spec = json!({ "sequence": "dense.seq.ron", "track": "path" });
            assert_eq!(
                reason(
                    path_from_track(&dir, &spec)
                        .map(|(path, _)| json!({"keys": count, "path_points": path.len()}))
                ),
                "synth_path_track"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_tracks_preserve_close_keys_and_the_final_time() {
        let dir = regia_test_utils::unique_temp_dir("synth_track_close_keys");
        std::fs::create_dir_all(&dir).expect("dir");
        let seq = r#"(version: 6, tracks: [
            (name: "path", target: "hero", property: "anim.synth_path",
             keys: Vec3([(time: 0.0, value: (0.0, 0.0, 0.0)),
                         (time: 0.24999, value: (0.0, 0.0, 0.24999)),
                         (time: 0.25, value: (0.0, 0.0, 0.25))])),
        ])"#;
        std::fs::write(dir.join("close.seq.ron"), seq).expect("write");
        let spec = json!({ "sequence": "close.seq.ron", "track": "path" });
        let (path, _) = path_from_track(&dir, &spec).expect("path");
        assert_eq!(path.len(), 3);
        assert_eq!(path[1].time, 0.24999);
        assert_eq!(path[2].time, 0.25);
        assert_eq!(path[2].position, Vec2::new(0.0, 0.25));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_tracks_preserve_quarter_second_samples_at_large_offsets() {
        let dir = regia_test_utils::unique_temp_dir("synth_track_offset");
        std::fs::create_dir_all(&dir).expect("dir");
        let seq = r#"(version: 6, name: "late", tracks: [
            (name: "path", target: "hero", property: "anim.synth_path",
             keys: Vec3([(time: 16777216.0, value: (0.0, 0.0, 0.0)), (time: 16777220.0, value: (0.0, 0.0, 4.0))])),
        ])"#;
        std::fs::write(dir.join("late.seq.ron"), seq).expect("write");
        let spec = json!({ "sequence": "late.seq.ron", "track": "path" });
        let (path, offset) = path_from_track(&dir, &spec).expect("bounded sampling");
        assert_eq!(offset, 16777216.0);
        assert_eq!(path.len(), 17);
        for (i, point) in path.iter().enumerate() {
            assert_eq!(point.time, i as f32 * 0.25);
            assert_eq!(point.position, Vec2::new(0.0, point.time));
        }
        assert_eq!(path.last().expect("endpoint").position, Vec2::new(0.0, 4.0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn errors_carry_reason_codes() {
        let (mut world, _dir) = world();
        let mut too_fast = straight();
        too_fast["path"] = json!([ { "t": 0, "position": [0, 0] }, { "t": 1, "position": [0, 20] } ]);
        assert_eq!(reason(preview(&mut world, &too_fast)), "synth_infeasible");
        let mut unknown = straight();
        unknown["database"] = json!("anim/missing.motiondb.ron");
        assert_eq!(reason(preview(&mut world, &unknown)), "unknown_database");
        let mut late = straight();
        late["path"][0]["t"] = json!(0.5);
        assert_eq!(reason(preview(&mut world, &late)), "synth_bad_path");
        let mut clip = straight();
        clip["poses"] = json!([ { "t": 1, "clip": "swim", "frame": 0 } ]);
        assert_eq!(reason(preview(&mut world, &clip)), "synth_unknown_clip");
        let mut setting = straight();
        setting["settings"] = json!({ "beam_width": 0 });
        assert_eq!(reason(preview(&mut world, &setting)), "synth_bad_request");
        let mut odd = straight();
        odd["settings"] = json!({ "warp": 1 });
        assert_eq!(reason(preview(&mut world, &odd)), "bad_params");
        let mut outside = straight();
        outside["output"] = json!("../escape.cooked");
        assert_eq!(reason(start(&mut world, &outside)), "bad_path");
    }

    #[test]
    fn preview_refuses_excessive_output_frame_budget_up_front() {
        let skeleton = Skeleton::from_local_bind(
            vec!["root".into(), "foot_l".into(), "foot_r".into()],
            vec![None, Some(0), Some(0)],
            vec![
                translated(Vec3::ZERO),
                translated(Vec3::new(-0.1, 0.0, 0.0)),
                translated(Vec3::new(0.1, 0.0, 0.0)),
            ],
        )
        .expect("skeleton");
        let mut clip = walk("idle", 0.0);
        clip.duration = 0.05;
        let clips = vec![clip];
        let sources = vec![MotionClip {
            clip: &clips[0],
            looping: true,
        }];
        let mut schema = FeatureSchema::new(0, vec![1, 2]);
        schema.sample_rate = 10_000.0;
        let db = MotionDatabase::build(&skeleton, &sources, schema).expect("high-rate db");
        let mut world = World::new();
        let mut databases = MotionDatabases::default();
        databases.insert(
            "anim/high_rate.motiondb.ron",
            LoadedMotionDatabase::built(db, skeleton, clips),
        );
        world.insert_resource(databases);
        let params = json!({
            "database": "anim/high_rate.motiondb.ron",
            "path": [ { "t": 0, "position": [0, 0] }, { "t": 600, "position": [0, 0] } ],
        });
        assert_eq!(reason(preview(&mut world, &params)), "synth_bad_request");
    }

    /// Two jobs may write one output at a time: each write goes through a temp file of its own, so
    /// every write succeeds and the clip is always one job's whole file.
    #[cfg(unix)]
    #[test]
    fn concurrent_writes_of_one_output_do_not_share_a_temp_file() {
        let dir = regia_test_utils::unique_temp_dir("anim_synth_race");
        let target = dir.join("synth.cooked");
        std::thread::scope(|scope| {
            for worker in 0..8u8 {
                let target = &target;
                scope.spawn(move || {
                    for _ in 0..50 {
                        write_atomic(target, &vec![worker; 64 * 1024]).expect("write");
                        let read = std::fs::read(target).expect("read");
                        assert_eq!(read.len(), 64 * 1024);
                        assert!(read.iter().all(|b| *b == read[0]), "one writer's bytes");
                    }
                });
            }
        });
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            1,
            "no temp file stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The worker list holds running jobs, not one handle per job ever started.
    #[test]
    fn finished_workers_are_dropped_from_the_list() {
        let (mut world, dir) = world();
        for _ in 0..3 {
            start(&mut world, &straight()).expect("start");
            let workers = world.resource::<SynthWorkers>();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while !workers
                .joins
                .lock()
                .expect("joins")
                .iter()
                .all(|(_, j)| j.is_finished())
            {
                assert!(std::time::Instant::now() < deadline, "the worker ends");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert_eq!(
            world
                .resource::<SynthWorkers>()
                .joins
                .lock()
                .expect("joins")
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
