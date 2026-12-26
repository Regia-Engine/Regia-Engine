// SPDX-License-Identifier: MPL-2.0
//! CPU sculpt sessions, explicit replay samples and background structural operations.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use regia_app::prelude::{Resource, World, bevy_ecs};
use regia_sculpt::{Brush, Mesh, Sample, Sculpt};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::jobs::JobRegistry;
use crate::protocol::{INVALID_PARAMS, RpcError};

const HINT: &str =
    "see book/agents/sculpt.md; complete the current job or end/cancel the stroke before structural edits";

#[derive(Resource, Default)]
struct SculptHost {
    session: Arc<Mutex<Option<Sculpt>>>,
    busy: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sphere {
    longitude: u32,
    latitude: u32,
    radius: f32,
}

fn error(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, HINT)
}
fn core_error(e: regia_sculpt::Error) -> RpcError {
    error(e.code(), e.to_string())
}

pub(crate) fn snapshot(world: &mut World) -> Result<Value, RpcError> {
    with_session(world, |sculpt| Ok(json!(sculpt.stats())))
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value, field: &str) -> Result<T, RpcError> {
    let raw = params
        .get(field)
        .ok_or_else(|| error("sculpt_invalid_input", format!("missing {field}")))?;
    serde_json::from_value(raw.clone()).map_err(|e| error("sculpt_invalid_input", format!("{field}: {e}")))
}

fn with_session<T>(
    world: &mut World,
    call: impl FnOnce(&mut Sculpt) -> Result<T, RpcError>,
) -> Result<T, RpcError> {
    world.init_resource::<SculptHost>();
    let host = world.resource::<SculptHost>();
    if host.busy.load(Ordering::Acquire) {
        return Err(error("sculpt_busy", "a sculpt job is running"));
    }
    let mut guard = host
        .session
        .try_lock()
        .map_err(|_| error("sculpt_busy", "sculpt session is in use"))?;
    let sculpt = guard.as_mut().ok_or_else(|| {
        error(
            "sculpt_state",
            "sculpt.begin needs mesh or sphere to initialize the session",
        )
    })?;
    call(sculpt)
}

fn start_job(
    world: &mut World,
    label: &'static str,
    call: impl FnOnce(&mut Option<Sculpt>) -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    world.init_resource::<SculptHost>();
    let host = world.resource::<SculptHost>();
    if host
        .busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(error("sculpt_busy", "a sculpt job is running"));
    }
    let session = Arc::clone(&host.session);
    let busy = Arc::clone(&host.busy);
    world.init_resource::<JobRegistry>();
    let (id, handle) = world.resource_mut::<JobRegistry>().start("sculpt", label, false);
    let failure = handle.clone();
    let failure_busy = Arc::clone(&busy);
    let worker = std::thread::Builder::new()
        .name("regia-sculpt".into())
        .spawn(move || {
            let result = match session.lock() {
                Ok(mut guard) => call(&mut guard),
                Err(_) => Err(error("sculpt_state", "sculpt session lock is poisoned")),
            };
            busy.store(false, Ordering::Release);
            match result {
                Ok(value) => handle.finish(value),
                Err(e) => {
                    let code = match e.data.as_ref().map(|d| &d["code"]) {
                        Some(Value::String(code)) => code.as_str(),
                        _ => "sculpt_state",
                    };
                    handle.fail(code, e.message);
                }
            }
        });
    match worker {
        Ok(worker) => {
            world.resource_mut::<SculptHost>().worker = Some(worker);
            Ok(json!({"job": id}))
        }
        Err(e) => {
            failure_busy.store(false, Ordering::Release);
            failure.fail("sculpt_state", e.to_string());
            Err(error("sculpt_state", format!("cannot start sculpt worker: {e}")))
        }
    }
}

fn session_job(
    world: &mut World,
    label: &'static str,
    call: impl FnOnce(&mut Sculpt) -> Result<Value, RpcError> + Send + 'static,
) -> Result<Value, RpcError> {
    start_job(world, label, move |session| {
        let sculpt = session
            .as_mut()
            .ok_or_else(|| error("sculpt_state", "initialize a mesh first"))?;
        call(sculpt)
    })
}

pub(crate) fn param_shape(param: &str) -> Option<Value> {
    let vector = json!({"type":"array", "items":{"type":"number", "minimum":-1000000, "maximum":1000000}, "minItems":3, "maxItems":3});
    match param {
        "sample" => Some(json!({"type":"object", "additionalProperties":false,
            "required":["center","normal","pressure","delta","world_per_pixel"],
            "properties":{"center":vector, "normal":vector, "delta":vector,
                "pressure":{"type":"number","minimum":0,"maximum":1},
                "world_per_pixel":{"type":"number","minimum":1e-9,"maximum":100000}}})),
        "brush" => Some(json!({"type":"object", "additionalProperties":false,
            "properties":{"kind":{"enum":["draw","clay_strips","inflate","smooth","flatten","pinch","crease","grab","snake_hook","mask"]},
                "radius":{"type":"number","minimum":1e-5,"maximum":100000},
                "strength":{"type":"number","minimum":-1,"maximum":1},
                "falloff":{"enum":["smooth","linear","sharp","constant"]},
                "spacing":{"oneOf":[{"const":0},{"type":"number","minimum":0.001,"maximum":2}]},
                "symmetry":{"type":"object","additionalProperties":false,"properties":{"x":{"type":"boolean"},"y":{"type":"boolean"},"z":{"type":"boolean"}}},
                "detail":{"oneOf":[{"type":"null"},
                    {"type":"object","additionalProperties":false,"required":["world"],"properties":{"world":{"type":"number","minimum":1e-5,"maximum":100000}}},
                    {"type":"object","additionalProperties":false,"required":["screen"],"properties":{"screen":{"type":"number","minimum":1e-5,"maximum":100000}}}]}}})),
        "sphere" => Some(
            json!({"type":"object","additionalProperties":false,"required":["longitude","latitude","radius"],
            "properties":{"longitude":{"type":"integer","minimum":3,"maximum":1000000},"latitude":{"type":"integer","minimum":2,"maximum":1000000},"radius":{"type":"number","exclusiveMinimum":0,"maximum":100000}}}),
        ),
        "mesh" => Some(
            json!({"type":"object","additionalProperties":false,"required":["positions","triangles"],
            "properties":{"positions":{"type":"array","maxItems":1000000,"items":vector},
                "triangles":{"type":"array","maxItems":2000000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"integer","minimum":0,"maximum":999999}}}}}),
        ),
        _ => None,
    }
}

pub(crate) fn dispatch(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
    match method {
        "sculpt.begin" => {
            let brush: Brush = parse(params, "brush")?;
            if params.get("mesh").is_some() && params.get("sphere").is_some() {
                return Err(error("sculpt_invalid_input", "provide either mesh or sphere"));
            }
            let mesh: Option<Mesh> = params.get("mesh").map(|_| parse(params, "mesh")).transpose()?;
            let sphere: Option<Sphere> = params
                .get("sphere")
                .map(|_| parse(params, "sphere"))
                .transpose()?;
            if mesh.is_some() || sphere.is_some() {
                start_job(world, "initialize sculpt mesh", move |session| {
                    if session.as_ref().is_some_and(Sculpt::stroke_active) {
                        return Err(error("sculpt_state", "end or cancel the active stroke first"));
                    }
                    let mesh = match (mesh, sphere) {
                        (Some(mesh), _) => mesh,
                        (_, Some(s)) => {
                            Mesh::uv_sphere(s.longitude, s.latitude, s.radius).map_err(core_error)?
                        }
                        _ => return Err(error("sculpt_invalid_input", "missing mesh")),
                    };
                    let mut sculpt = Sculpt::new(mesh).map_err(core_error)?;
                    sculpt.begin(brush).map_err(core_error)?;
                    let stats = sculpt.stats();
                    *session = Some(sculpt);
                    Ok(json!({"stats": stats}))
                })
            } else {
                with_session(world, |sculpt| {
                    sculpt.begin(brush).map_err(core_error)?;
                    Ok(json!({"active": true}))
                })
            }
        }
        "sculpt.stroke" => {
            let sample: Sample = parse(params, "sample")?;
            let background = crate::params::opt_bool(params, "background")?.unwrap_or(false);
            let background = with_session(world, |sculpt| {
                Ok(background
                    || sculpt
                        .active_brush()
                        .is_some_and(|brush| brush.detail.is_some() || brush.spacing > 0.0))
            })?;
            let apply =
                move |sculpt: &mut Sculpt| Ok(json!({"stroke": sculpt.stroke(sample).map_err(core_error)?}));
            if background {
                session_job(world, "apply sculpt sample", apply)
            } else {
                with_session(world, apply)
            }
        }
        "sculpt.end" => {
            let cancel = crate::params::opt_bool(params, "cancel")?.unwrap_or(false);
            let background = with_session(world, |sculpt| Ok(cancel || sculpt.level_count() > 1))?;
            let finish = move |sculpt: &mut Sculpt| {
                if cancel {
                    sculpt.cancel().map_err(core_error)?;
                } else {
                    sculpt.end().map_err(core_error)?;
                }
                Ok(json!({"stats": sculpt.stats()}))
            };
            if background {
                session_job(world, "complete sculpt stroke", finish)
            } else {
                with_session(world, finish)
            }
        }
        "sculpt.remesh" => {
            let voxel: f32 = parse(params, "voxel_size")?;
            start_job(world, "voxel remesh", move |session| {
                let sculpt = session
                    .as_mut()
                    .ok_or_else(|| error("sculpt_state", "initialize a mesh first"))?;
                let remesh = sculpt.remesh(voxel).map_err(core_error)?;
                Ok(json!({"remesh": remesh, "stats": sculpt.stats()}))
            })
        }
        "sculpt.set_level" => {
            let level: usize = parse(params, "level")?;
            let create = crate::params::opt_bool(params, "create")?.unwrap_or(false);
            start_job(world, "select sculpt level", move |session| {
                let sculpt = session
                    .as_mut()
                    .ok_or_else(|| error("sculpt_state", "initialize a mesh first"))?;
                if create {
                    let stats = sculpt.stats();
                    if level != stats.levels || stats.level + 1 != stats.levels {
                        return Err(error(
                            "sculpt_invalid_input",
                            "create requires the next level above the selected finest level",
                        ));
                    }
                    sculpt.subdivide().map_err(core_error)?;
                } else {
                    sculpt.set_level(level).map_err(core_error)?;
                }
                Ok(json!({"stats": sculpt.stats()}))
            })
        }
        "sculpt.undo" => session_job(world, "undo sculpt edit", |sculpt| {
            sculpt.undo().map_err(core_error)?;
            Ok(json!({"stats": sculpt.stats()}))
        }),
        "sculpt.stats" => {
            let want_mesh = crate::params::opt_bool(params, "mesh")?.unwrap_or(false);
            with_session(world, |sculpt| {
                if want_mesh && sculpt.mesh().positions.len() > 65_536 {
                    return Err(error(
                        "sculpt_limit",
                        "mesh return is limited to 65536 vertices; use the Rust API for larger arrays",
                    ));
                }
                let mut out = json!({"stats": sculpt.stats()});
                if want_mesh {
                    out["mesh"] = json!(sculpt.mesh());
                    out["masks"] = json!(sculpt.masks());
                }
                Ok(out)
            })
        }
        _ => Err(error("sculpt_invalid_input", "unknown sculpt method")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Value {
        json!({"center": [0,0,1], "normal": [0,0,1], "pressure": 1, "delta": [0.01,0,0], "world_per_pixel": 0.01})
    }
    fn finish_job(world: &mut World) {
        if let Some(worker) = world.resource_mut::<SculptHost>().worker.take() {
            worker.join().expect("worker");
        }
    }

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match crate::dispatch::call_local(world, method, params, Some("sculpt-tests")) {
            crate::dispatch::LocalReply::Done(result) => result,
            crate::dispatch::LocalReply::Pending(_) => panic!("unexpected deferred reply"),
        }
    }

    fn completed_call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let result = call(world, method, params)?;
        if result.get("job").is_none() {
            return Ok(result);
        }
        finish_job(world);
        let status = call(world, "agent.job_status", json!({"job":result["job"]}))?;
        assert_eq!(status["state"], "done", "{status}");
        Ok(status["result"].clone())
    }

    #[test]
    fn adaptive_and_spaced_strokes_and_undo_return_jobs() {
        let mut world = test_world();
        for brush in [
            json!({"radius":3.0,"strength":0.0,"detail":{"world":0.25}}),
            json!({"radius":0.2,"spacing":0.1}),
        ] {
            completed_call(
                &mut world,
                "sculpt.begin",
                json!({
                    "sphere":{"longitude":16,"latitude":17,"radius":1},"brush":brush
                }),
            )
            .expect("initialize");
            let original =
                call(&mut world, "sculpt.stats", json!({})).expect("stats")["stats"]["hash"].clone();
            let job = call(&mut world, "sculpt.stroke", json!({"sample":sample()})).expect("stroke job");
            assert!(job["job"].is_string());
            finish_job(&mut world);
            let done = call(&mut world, "agent.job_status", json!({"job":job["job"]})).expect("status");
            assert_eq!(done["state"], "done");
            completed_call(&mut world, "sculpt.end", json!({})).expect("end");
            let undo = call(&mut world, "sculpt.undo", json!({})).expect("undo job");
            assert!(undo["job"].is_string());
            finish_job(&mut world);
            assert_eq!(
                call(&mut world, "sculpt.stats", json!({})).expect("restored")["stats"]["hash"],
                original
            );
        }
    }

    fn test_world() -> World {
        let mut world = World::new();
        world.init_resource::<regia_app::prelude::Time>();
        world.insert_resource(crate::safety::AgentPermissions {
            config: crate::safety::AgentConfig {
                rate_limit_per_second: 1000,
                heavy_rate_limit_per_second: 1000,
                ..crate::safety::AgentConfig::default()
            },
            source: None,
        });
        world
    }

    #[test]
    fn sculpt_dispatch_checks_permissions_and_expect_reads_the_live_mesh() {
        let mut world = test_world();
        let job = call(
            &mut world,
            "sculpt.begin",
            json!({"sphere":{"longitude":16,"latitude":17,"radius":1},"brush":{}}),
        )
        .expect("begin");
        finish_job(&mut world);
        let status = call(&mut world, "agent.job_status", json!({"job":job["job"]})).expect("job status");
        assert_eq!(status["state"], "done");
        call(&mut world, "sculpt.stroke", json!({"sample":sample()})).expect("stroke");
        completed_call(&mut world, "sculpt.end", json!({})).expect("end");
        let expected = call(
            &mut world,
            "play.expect",
            json!({"assertions":[{"condition":{"resource":"Sculpt","path":"triangles","op":"eq","value":512}}]}),
        )
        .expect("expect");
        assert_eq!(expected["pass"], true);
        world
            .resource_mut::<crate::safety::AgentPermissions>()
            .config
            .read_only = true;
        assert!(call(&mut world, "sculpt.stats", json!({})).is_ok());
        let denied = completed_call(&mut world, "sculpt.undo", json!({})).expect_err("read-only");
        assert_eq!(denied.code, crate::protocol::PERMISSION_DENIED);
    }

    #[test]
    fn sculpt_protocol_replays_200_samples_and_restores_undo() {
        let mut world = test_world();
        let mut hashes = Vec::new();
        for _ in 0..2 {
            call(
                &mut world,
                "sculpt.begin",
                json!({"sphere": {"longitude": 500, "latitude": 501, "radius": 1}, "brush": {"radius": 0.2}}),
            )
            .expect("begin");
            finish_job(&mut world);
            let before = call(&mut world, "sculpt.stats", json!({})).expect("stats")["stats"]["hash"].clone();
            for _ in 0..200 {
                call(&mut world, "sculpt.stroke", json!({"sample": sample()})).expect("stroke");
            }
            let after =
                completed_call(&mut world, "sculpt.end", json!({})).expect("end")["stats"]["hash"].clone();
            assert_ne!(before, after);
            hashes.push(after);
            assert_eq!(
                completed_call(&mut world, "sculpt.undo", json!({})).expect("undo")["stats"]["hash"],
                before
            );
        }
        assert_eq!(hashes[0], hashes[1]);
    }

    #[test]
    fn sculpt_methods_are_discoverable_and_errors_are_listed() {
        for method in [
            "sculpt.begin",
            "sculpt.stroke",
            "sculpt.end",
            "sculpt.remesh",
            "sculpt.set_level",
            "sculpt.undo",
            "sculpt.stats",
        ] {
            assert!(crate::schema::method(method).is_some());
            assert!(crate::guide_mentions(method));
            crate::contract::assert_listed(method, "sculpt_state");
        }
        let mut world = World::new();
        let err =
            dispatch(&mut world, "sculpt.stroke", &json!({"sample": sample()})).expect_err("no session");
        assert_eq!(err.data.expect("data")["code"], "sculpt_state");
    }

    #[test]
    fn sculpt_jobs_preserve_state_on_failure_and_undo_structural_edits() {
        let mut world = test_world();
        call(
            &mut world,
            "sculpt.begin",
            json!({
                "sphere":{"longitude":16,"latitude":17,"radius":1},"brush":{}
            }),
        )
        .expect("initialize");
        finish_job(&mut world);
        completed_call(&mut world, "sculpt.end", json!({"cancel":true})).expect("cancel");
        let original = call(&mut world, "sculpt.stats", json!({})).expect("stats")["stats"]["hash"].clone();
        let job = call(&mut world, "sculpt.set_level", json!({"level":1,"create":true})).expect("subdivide");
        finish_job(&mut world);
        let done = call(&mut world, "agent.job_status", json!({"job":job["job"]})).expect("job");
        assert_eq!(done["state"], "done");
        let fine = call(&mut world, "sculpt.stats", json!({"mesh":true})).expect("fine");
        assert_eq!(fine["stats"]["triangles"], 2048);
        assert!(fine["mesh"]["positions"].as_array().is_some());
        let bad = call(&mut world, "sculpt.remesh", json!({"voxel_size":0})).expect("failed job starts");
        finish_job(&mut world);
        let failed = call(&mut world, "agent.job_status", json!({"job":bad["job"]})).expect("job");
        assert_eq!(failed["state"], "failed");
        assert_eq!(
            call(&mut world, "sculpt.stats", json!({})).expect("after failure")["stats"]["hash"],
            fine["stats"]["hash"]
        );
        let remesh = call(&mut world, "sculpt.remesh", json!({"voxel_size":0.12})).expect("remesh");
        finish_job(&mut world);
        let done = call(&mut world, "agent.job_status", json!({"job":remesh["job"]})).expect("job");
        assert_eq!(done["state"], "done");
        let restored = completed_call(&mut world, "sculpt.undo", json!({})).expect("undo remesh");
        assert_eq!(restored["stats"]["hash"], fine["stats"]["hash"]);
        let restored = completed_call(&mut world, "sculpt.undo", json!({})).expect("undo subdivision");
        assert_eq!(restored["stats"]["hash"], original);
    }
}
