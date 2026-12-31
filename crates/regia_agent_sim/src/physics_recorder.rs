// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for the physics recorder (`regia_physics::recorder`, ADR-15296).
//!
//! `physics.record_start` / `physics.record_stop` / `physics.recorder_status` drive the in-memory
//! capture; `physics.capture_seek` reads one recorded step (bodies, counts, user draws),
//! `physics.capture_query` inspects one entity, joint or tagged scene query at a step, and
//! `physics.capture_list_queries` filters the recorded scene queries. Every handler answers
//! `F0003` with a hint when `PhysicsRecorderPlugin` is not installed. Errors carry a stable code
//! in brackets at the start of the message (book/agents/physics-recorder.md lists them).

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::recorder::{
    BodyRecord, CHANNEL_NAMES, Capture, CaptureHandle, CaptureInbox, ContactRecord, JointRecord,
    MIN_CAP_BYTES, PhysicsRecorder, PhysrecError, QueryFilterSpec, QueryRecord, RecordChannels,
    RecordedQueryKind, StepFrame, UserDrawRecord, UserShape, drain_capture_inbox, read_physrec_file,
    write_physrec_file,
};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_str, opt_u64};
use crate::protocol::RpcError;

/// Bodies returned by `physics.capture_seek` when `max_bodies` is absent.
const DEFAULT_MAX_BODIES: u64 = 64;
/// Upper bound on `max_bodies` and on listed queries, so one reply stays a few hundred KiB.
const MAX_LISTED: u64 = 4096;

fn no_plugin() -> RpcError {
    RpcError::not_found(
        "[record_no_plugin] no PhysicsRecorder in this app",
        "add regia_physics::PhysicsRecorderPlugin next to PhysicsPlugin",
    )
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn quat(q: Quat) -> Value {
    json!([q.x, q.y, q.z, q.w])
}

fn ent(e: Option<Entity>) -> Value {
    e.map_or(Value::Null, |e| json!(e.to_bits()))
}

fn entity_param(params: &Value, key: &str) -> Result<Option<Entity>, RpcError> {
    let Some(bits) = opt_u64(params, key)? else {
        return Ok(None);
    };
    Entity::try_from_bits(bits)
        .map(Some)
        .ok_or_else(|| RpcError::invalid_params(format!("[capture_bad_target] {bits} is not an entity id")))
}

fn parse_channels(params: &Value) -> Result<RecordChannels, RpcError> {
    let Some(names) = opt_array(params, "channels")? else {
        return Ok(RecordChannels::default());
    };
    let mut channels = RecordChannels::NONE;
    for name in names {
        let name = name.as_str().ok_or_else(|| {
            RpcError::invalid_params(format!(
                "[record_bad_channels] `channels` must be strings: {}",
                CHANNEL_NAMES.join(", ")
            ))
        })?;
        if !channels.enable(name) {
            return Err(RpcError::invalid_params(format!(
                "[record_unknown_channel] `{name}` is not a channel ({})",
                CHANNEL_NAMES.join(", ")
            )));
        }
    }
    Ok(channels)
}

fn status_json(recorder: &PhysicsRecorder) -> Value {
    let status = recorder.status();
    json!({
        "state": status.state.as_str(),
        "stop_reason": match status.state {
            regia_physics::recorder::RecorderState::Stopped(reason) => json!(reason.as_str()),
            _ => Value::Null,
        },
        "capture_id": status.capture_id,
        "channels": status.channels.names(),
        "frames": status.frames,
        "segments": status.segments,
        "bytes": status.bytes,
        "cap_bytes": status.cap_bytes,
        "first_step": status.step_range.map(|r| r.0),
        "last_step": status.step_range.map(|r| r.1),
        "captured_steps": status.stats.captures,
        "dropped_records": status.stats.dropped,
    })
}

/// `physics.record_start`: starts a new capture with the chosen channels (default: bodies, shapes,
/// contacts, user), an optional `source` label and an optional `cap_bytes` limit. A running
/// capture is replaced.
pub fn record_start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.record_start", params, &[])?;
    let channels = parse_channels(params)?;
    let source = opt_str(params, "source")?.unwrap_or("local").to_owned();
    let cap = opt_u64(params, "cap_bytes")?;
    if let Some(cap) = cap
        && cap < MIN_CAP_BYTES
    {
        return Err(RpcError::invalid_params(format!(
            "[record_bad_cap] `cap_bytes` must be at least {MIN_CAP_BYTES}"
        )));
    }
    let status = {
        let mut recorder = world
            .get_resource_mut::<PhysicsRecorder>()
            .ok_or_else(no_plugin)?;
        if let Some(cap) = cap {
            recorder.set_cap_bytes(cap);
        }
        recorder.start(channels, source);
        status_json(&recorder)
    };
    // Arm before the next step so the first frame's queries and character moves are kept.
    sync_inbox_flags(world);
    Ok(status)
}

/// `physics.record_stop`: stops the running capture and keeps it for seeking.
pub fn record_stop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.record_stop", params, &[])?;
    if world.get_resource::<PhysicsRecorder>().is_none() {
        return Err(no_plugin());
    }
    // Queued queries and character moves belong to the step that is still recording.
    drain_capture_inbox(world);
    let status = {
        let mut recorder = world
            .get_resource_mut::<PhysicsRecorder>()
            .ok_or_else(no_plugin)?;
        if !recorder.stop() {
            return Err(RpcError::invalid_params(
                "[record_not_running] no capture is recording; call physics.record_start first",
            ));
        }
        status_json(&recorder)
    };
    sync_inbox_flags(world);
    Ok(status)
}

/// `physics.capture_open`: replaces the capture with the `.physrec` file at `path` and leaves the
/// recorder stopped. The path is relative to the project, or absolute under the project, the temp
/// directory or an output root.
pub fn capture_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.capture_open", params, &[])?;
    let path = opt_str(params, "path")?.unwrap_or("").trim().to_owned();
    if path.is_empty() {
        return Err(RpcError::invalid_params("[capture_bad_path] `path` is required"));
    }
    if world.get_resource::<PhysicsRecorder>().is_none() {
        return Err(no_plugin());
    }
    let path = crate::req_path::allowed_path(world, "path", &path)?;
    // Opening a FIFO would block the app thread until something writes to it.
    if std::fs::metadata(&path).is_ok_and(|meta| !meta.is_file()) {
        return Err(physrec_error(PhysrecError::Io("not a regular file".into())));
    }
    let capture = read_physrec_file(&path).map_err(physrec_error)?;
    let status = {
        let mut recorder = world
            .get_resource_mut::<PhysicsRecorder>()
            .ok_or_else(no_plugin)?;
        recorder.bind_handle(CaptureHandle::from_capture(capture));
        status_json(&recorder)
    };
    sync_inbox_flags(world);
    Ok(status)
}

/// `physics.capture_save`: writes the current capture to `path` as a `.physrec` file. A capture
/// with no frames is `capture_empty`. The path follows the rule of [`capture_open`].
pub fn capture_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.capture_save", params, &[])?;
    let path = opt_str(params, "path")?.unwrap_or("").trim().to_owned();
    if path.is_empty() {
        return Err(RpcError::invalid_params("[capture_bad_path] `path` is required"));
    }
    let recorder = world.get_resource::<PhysicsRecorder>().ok_or_else(no_plugin)?;
    let capture = recorder
        .capture()
        .filter(|c| !c.frames.is_empty())
        .ok_or_else(|| physrec_error(PhysrecError::Empty))?;
    let path = crate::req_path::allowed_path(world, "path", &path)?;
    write_physrec_file(&path, capture).map_err(|err| match err {
        PhysrecError::Io(msg) => RpcError::invalid_params(format!("[capture_save_io] {msg}")),
        other => physrec_error(other),
    })?;
    Ok(status_json(recorder))
}

/// Copies the recorder's channel flags onto the inbox. A world without the inbox is unchanged.
fn sync_inbox_flags(world: &World) {
    let flags = world.get_resource::<PhysicsRecorder>().map(|recorder| {
        let channels = recorder
            .capture()
            .map(|capture| capture.channels)
            .unwrap_or_default();
        (recorder.is_recording(), channels)
    });
    let Some((recording, channels)) = flags else {
        return;
    };
    if let Some(inbox) = world.get_resource::<CaptureInbox>() {
        inbox.sync_armed_flags(recording, channels);
    }
}

fn physrec_error(err: PhysrecError) -> RpcError {
    let message = format!("[{}] {err}", err.code());
    if err.code() == "capture_empty" {
        RpcError::not_found(message, "record at least one step before saving")
    } else {
        RpcError::invalid_params(message)
    }
}

/// `physics.recorder_status`: the recorder's state, channels, frame/segment counts, byte use and
/// recorded step range.
pub fn record_status(world: &World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.recorder_status", params, &[])?;
    let recorder = world.get_resource::<PhysicsRecorder>().ok_or_else(no_plugin)?;
    let mut out = status_json(recorder);
    if let Some(capture) = recorder.capture() {
        out["segment_list"] = capture
            .segments
            .iter()
            .map(|s| json!({"index": s.index, "frames": s.frames, "first_step": s.first_step, "last_step": s.last_step}))
            .collect();
    }
    Ok(out)
}

fn capture_of(world: &World) -> Result<&Capture, RpcError> {
    let recorder = world.get_resource::<PhysicsRecorder>().ok_or_else(no_plugin)?;
    recorder
        .capture()
        .filter(|c| !c.frames.is_empty())
        .ok_or_else(|| {
            RpcError::not_found(
                "[capture_empty] no recorded steps",
                "call physics.record_start, step the simulation, then seek",
            )
        })
}

fn segment_param(params: &Value, capture: &Capture) -> Result<Option<u32>, RpcError> {
    let Some(segment) = opt_u64(params, "segment")? else {
        return Ok(None);
    };
    match u32::try_from(segment) {
        Ok(s) if (s as usize) < capture.segments.len() => Ok(Some(s)),
        _ => Err(RpcError::invalid_params(format!(
            "[capture_bad_segment] segment {segment} does not exist ({} recorded)",
            capture.segments.len()
        ))),
    }
}

fn frame_param<'a>(
    params: &Value,
    capture: &'a Capture,
    required: bool,
) -> Result<Option<&'a StepFrame>, RpcError> {
    let segment = segment_param(params, capture)?;
    let step = match opt_u64(params, "step")? {
        Some(step) => step,
        None if required => {
            return Err(RpcError::invalid_params(
                "`step` (a recorded step number) is required",
            ));
        }
        None => return Ok(None),
    };
    capture.frame_at(segment, step).map(Some).ok_or_else(|| {
        let info = segment.map_or_else(|| capture.segments.last(), |s| capture.segments.get(s as usize));
        let range = info.map_or_else(String::new, |i| {
            format!(" (segment {} holds {}..={})", i.index, i.first_step, i.last_step)
        });
        RpcError::invalid_params(format!(
            "[capture_step_out_of_range] step {step} was not recorded{range}"
        ))
    })
}

fn body_json(b: &BodyRecord) -> Value {
    json!({
        "entity": b.entity.to_bits(),
        "kind": b.kind.as_str(),
        "translation": v3(b.translation),
        "rotation": quat(b.rotation),
        "linvel": v3(b.linvel),
        "angvel": v3(b.angvel),
        "sleeping": b.sleeping,
        "mass": b.mass,
    })
}

fn contact_json(c: &ContactRecord) -> Value {
    json!({
        "collider1": ent(c.collider1),
        "collider2": ent(c.collider2),
        "body1": ent(c.body1),
        "body2": ent(c.body2),
        "point": v3(c.point),
        "normal": v3(c.normal),
        "distance": c.distance,
        "impulse": c.impulse,
    })
}

fn joint_json(j: &JointRecord) -> Value {
    json!({
        "entity": j.entity.to_bits(),
        "kind": j.kind.as_str(),
        "body1": ent(j.body1),
        "body2": ent(j.body2),
        "anchor1": v3(j.anchor1),
        "anchor2": v3(j.anchor2),
        "error": j.error,
        "linear_impulse": v3(j.linear_impulse),
        "angular_impulse": v3(j.angular_impulse),
        "broken": j.broken,
    })
}

fn query_json(q: &QueryRecord) -> Value {
    json!({
        "kind": q.kind.as_str(),
        "tag": q.tag,
        "origin": v3(q.origin),
        "direction": v3(q.direction),
        "max_distance": q.max_distance,
        "filter_mask": q.filter_mask,
        "hits": q.hits.iter().map(|h| json!({
            "entity": ent(h.entity),
            "point": v3(h.point),
            "normal": v3(h.normal),
            "distance": h.distance,
        })).collect::<Vec<_>>(),
    })
}

fn user_json(u: &UserDrawRecord) -> Value {
    let mut out = json!({
        "tag": u.tag,
        "color": u.color,
        "entity": ent(u.entity),
        "shape": u.shape.kind(),
    });
    match &u.shape {
        UserShape::Sphere { center, radius } => {
            out["center"] = v3(*center);
            out["radius"] = json!(radius);
        }
        UserShape::Box {
            center,
            half_extents,
            rotation,
        } => {
            out["center"] = v3(*center);
            out["half_extents"] = v3(*half_extents);
            out["rotation"] = quat(*rotation);
        }
        UserShape::Line { from, to } | UserShape::Arrow { from, to } => {
            out["from"] = v3(*from);
            out["to"] = v3(*to);
        }
        UserShape::Text { at, text } => {
            out["at"] = v3(*at);
            out["text"] = json!(text);
        }
    }
    out
}

fn frame_header(f: &StepFrame) -> Value {
    json!({
        "segment": f.segment,
        "step": f.step,
        "dt": f.dt,
        "wall_secs": f.wall_secs,
        "counts": {
            "bodies": f.bodies.len(),
            "shapes": f.shapes.len(),
            "contacts": f.contacts.len(),
            "joints": f.joints.len(),
            "queries": f.queries.len(),
            "characters": f.characters.len(),
            "broadphase": f.broadphase.len(),
            "user": f.user.len(),
        },
    })
}

/// `physics.capture_seek`: one recorded step: its header and counts, the first `max_bodies` body
/// poses (sorted by entity), and the user draws whose tag starts with `user_tag` (all when absent).
pub fn capture_seek(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.capture_seek", params, &[])?;
    let capture = capture_of(world)?;
    let frame =
        frame_param(params, capture, true)?.ok_or_else(|| RpcError::invalid_params("`step` is required"))?;
    let max_bodies = opt_u64(params, "max_bodies")?
        .unwrap_or(DEFAULT_MAX_BODIES)
        .min(MAX_LISTED) as usize;
    let tag = opt_str(params, "user_tag")?.unwrap_or("");
    let mut out = frame_header(frame);
    out["capture_id"] = json!(capture.id);
    out["bodies"] = frame.bodies.iter().take(max_bodies).map(body_json).collect();
    out["bodies_truncated"] = json!(frame.bodies.len() > max_bodies);
    out["user"] = frame.user_draws(tag).map(user_json).collect();
    Ok(out)
}

/// `physics.capture_query`: inspects one target at a recorded step: an `entity` (its pose, latest
/// shape and contacts), a `joint` (kind, anchors, error, impulses, broken flag) or the scene
/// queries tagged `query_tag`. Exactly one target is required.
pub fn capture_query(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.capture_query", params, &[])?;
    let entity = entity_param(params, "entity")?;
    let joint = entity_param(params, "joint")?;
    let query_tag = opt_str(params, "query_tag")?;
    let targets =
        usize::from(entity.is_some()) + usize::from(joint.is_some()) + usize::from(query_tag.is_some());
    if targets != 1 {
        return Err(RpcError::invalid_params(
            "[capture_bad_target] give exactly one of `entity`, `joint` or `query_tag`",
        ));
    }
    let capture = capture_of(world)?;
    let frame =
        frame_param(params, capture, true)?.ok_or_else(|| RpcError::invalid_params("`step` is required"))?;
    let mut out = json!({ "segment": frame.segment, "step": frame.step });
    if let Some(e) = entity {
        let body = frame.body(e);
        let shape = capture.shape_at(Some(frame.segment), frame.step, e);
        if body.is_none() && shape.is_none() {
            return Err(RpcError::not_found(
                format!(
                    "[capture_bad_target] entity {} has no body or shape at step {}",
                    e.to_bits(),
                    frame.step
                ),
                "list bodies with physics.capture_seek",
            ));
        }
        out["entity"] = json!(e.to_bits());
        out["body"] = body.map_or(Value::Null, body_json);
        out["shape"] = shape.map_or(Value::Null, |s| {
            json!({
                "collider": s.collider.to_bits(),
                "body": ent(s.body),
                "shape": s.shape,
                "half_extents": v3(s.half_extents),
                "local_translation": v3(s.local_translation),
                "local_rotation": quat(s.local_rotation),
                "sensor": s.sensor,
            })
        });
        out["contacts"] = frame.contacts_of(e).map(contact_json).collect();
    } else if let Some(j) = joint {
        let record = frame.joint(j).ok_or_else(|| {
            RpcError::not_found(
                format!(
                    "[capture_bad_target] no joint {} at step {}",
                    j.to_bits(),
                    frame.step
                ),
                "record with the joints channel on",
            )
        })?;
        out["joint"] = joint_json(record);
    } else if let Some(tag) = query_tag {
        let filter = QueryFilterSpec {
            tag_prefix: Some(tag.to_owned()),
            ..QueryFilterSpec::default()
        };
        out["queries"] = frame
            .queries_matching(&filter)
            .filter(|q| q.tag == tag)
            .map(query_json)
            .collect();
    }
    Ok(out)
}

/// `physics.capture_list_queries`: recorded scene queries filtered by `kind`, `tag` prefix and
/// `hit` (true: at least one hit), at one `step` or across the whole capture.
pub fn capture_list_queries(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("physics.capture_list_queries", params, &[])?;
    let kind = match opt_str(params, "kind")? {
        None => None,
        Some(name) => Some(RecordedQueryKind::parse(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "[capture_bad_query_kind] `{name}` is not a query kind (ray, shape_cast, overlap, point)"
            ))
        })?),
    };
    let filter = QueryFilterSpec {
        kind,
        tag_prefix: opt_str(params, "tag")?.map(str::to_owned),
        hit: opt_bool(params, "hit")?,
        hit_entity: entity_param(params, "hit_entity")?,
    };
    let capture = capture_of(world)?;
    let frames: Vec<&StepFrame> = match frame_param(params, capture, false)? {
        Some(frame) => vec![frame],
        None => {
            let segment = segment_param(params, capture)?;
            capture
                .frames
                .iter()
                .filter(|f| segment.is_none_or(|s| f.segment == s))
                .collect()
        }
    };
    let mut listed = Vec::new();
    let mut total = 0usize;
    for frame in frames {
        for q in frame.queries_matching(&filter) {
            total += 1;
            if (listed.len() as u64) < MAX_LISTED {
                let mut entry = query_json(q);
                entry["segment"] = json!(frame.segment);
                entry["step"] = json!(frame.step);
                listed.push(entry);
            }
        }
    }
    Ok(json!({ "total": total, "truncated": total > listed.len(), "queries": listed }))
}

#[cfg(test)]
mod tests;
