// SPDX-License-Identifier: MPL-2.0
//! Read-only collision cooking from a cooked mesh asset or inline indexed mesh.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use regia_app::prelude::{Resource, World, bevy_ecs};
use regia_asset::AssetServer;
use regia_core::math::Vec3;
use regia_core::mesh_query::TriMesh;
use regia_physics::convex_decomposition::collision_aware::{self, Params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::protocol::RpcError;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Mesh {
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    asset: Option<String>,
    #[serde(default)]
    mesh: Option<Mesh>,
    #[serde(default)]
    params: Params,
}

fn bad(code: &str, error: impl std::fmt::Display) -> RpcError {
    RpcError::invalid_params(format!("physics.decompose: {error} [{code}]"))
}

fn request(value: &Value) -> Result<Request, RpcError> {
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("timeout_ms");
    }
    let request: Request = serde_json::from_value(value).map_err(|e| bad("bad_params", e))?;
    request.params.validate().map_err(|e| bad(e.code(), e))?;
    if request.asset.is_some() == request.mesh.is_some() {
        return Err(bad("bad_source", "supply exactly one of asset or mesh"));
    }
    Ok(request)
}

fn input(mesh: Mesh) -> Result<TriMesh, RpcError> {
    if mesh.vertices.len() > 100000 || mesh.triangles.len() > 200000 {
        return Err(bad("mesh_limit", "mesh exceeds the geometry budget"));
    }
    TriMesh::new(
        mesh.vertices.into_iter().map(Vec3::from_array).collect(),
        mesh.triangles,
    )
    .map_err(|e| bad("bad_mesh", e))
}

fn result(mesh: &TriMesh, params: &Params) -> Result<Value, RpcError> {
    let output = collision_aware::decompose(mesh, params).map_err(|e| bad(e.code(), e))?;
    let hulls: Vec<_> = output
        .hulls
        .iter()
        .map(|h| {
            json!({
                "vertices": h.vertices.iter().map(|p|p.to_array()).collect::<Vec<_>>(),
                "triangles": h.triangles,
                "volume": h.volume(),
            })
        })
        .collect();
    Ok(json!({"hulls":hulls,"stats":output.stats,"params":params}))
}

type LoadMesh = Box<dyn FnOnce() -> Result<TriMesh, RpcError> + Send>;

fn prepare(world: &World, value: &Value) -> Result<(LoadMesh, Params), RpcError> {
    let request = request(value)?;
    if let Some(mesh) = request.mesh {
        return Ok((Box::new(move || input(mesh)), request.params));
    }
    let server = world
        .get_resource::<AssetServer>()
        .ok_or_else(|| bad("no_asset_server", "no AssetServer in this app"))?;
    let (_, id) = crate::assets::resolve_asset(server, value)?;
    let reader = server.payload_reader();
    let load = Box::new(move || {
        let (bytes, _) = reader.read(id).map_err(|e| bad("asset_read", e))?;
        let loaded = regia_asset::load_mesh_bytes(&bytes).map_err(|e| bad("bad_mesh", e))?;
        TriMesh::from_indices(
            loaded.mesh.positions.into_iter().map(Vec3::from_array).collect(),
            &loaded.mesh.indices,
        )
        .map_err(|e| bad("bad_mesh", e))
    });
    Ok((load, request.params))
}

#[derive(Resource, Default)]
struct ActiveCook(Arc<AtomicBool>);

struct Permit(Arc<AtomicBool>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Defers the hulls/stats reply while an owned mesh is cooked off the protocol thread.
/// One active worker per world bounds concurrent memory and CPU work.
pub(crate) fn decompose_deferred(
    world: &mut World,
    value: &Value,
    reply: crate::extension::DeferredReply,
) -> Result<(), RpcError> {
    let (load, params) = prepare(world, value)?;
    let active = world
        .get_resource_or_insert_with::<ActiveCook>(Default::default)
        .0
        .clone();
    if active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(bad(
            "decompose_busy",
            "another collision decomposition is still running",
        ));
    }
    let permit = Permit(active.clone());
    let _worker = std::thread::Builder::new()
        .name("collision-decompose".into())
        .spawn(move || {
            // The worker owns its input and never borrows the world; an unwind only drops local state.
            let output = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                load().and_then(|mesh| result(&mesh, &params))
            }))
            .unwrap_or_else(|_| {
                Err(crate::protocol::RpcError::internal(
                    "physics.decompose: worker panicked [decompose_worker]",
                ))
            });
            drop(permit);
            reply.send(output);
        })
        .map_err(|e| {
            active.store(false, Ordering::Release);
            crate::protocol::RpcError::internal(format!(
                "physics.decompose: cannot start worker: {e} [decompose_worker]"
            ))
        })?;
    Ok(())
}

#[cfg(test)]
fn decompose(world: &World, value: &Value) -> Result<Value, RpcError> {
    let (load, params) = prepare(world, value)?;
    result(&load()?, &params)
}

/// Structured parameter schemas for discovery and the protocol snapshot.
pub(crate) fn param_shape(name: &str) -> Option<Value> {
    let p = Params::default();
    let integer = |min: u32, max: u32, default: u32| json!({"type":"integer","minimum":min,"maximum":max,"default":default});
    match name {
        "mesh" => Some(json!({
            "type":"object", "additionalProperties":false, "required":["vertices","triangles"],
            "properties": {
                "vertices":{"type":"array","maxItems":100000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"number"}}},
                "triangles":{"type":"array","maxItems":200000,"items":{"type":"array","minItems":3,"maxItems":3,"items":{"type":"integer","minimum":0,"maximum":u32::MAX}}}
            }
        })),
        "params" => Some(json!({
            "type":"object", "additionalProperties":false,
            "properties": {
                "threshold":{"type":"number","exclusiveMinimum":0.0,"maximum":1.0,"default":p.threshold},
                "max_hulls":integer(1,64,p.max_hulls),
                "resolution":integer(32,16384,p.resolution),
                "seed":{"type":"integer","minimum":0,"maximum":u64::MAX,"default":p.seed},
                "mcts_iterations":integer(1,512,p.mcts_iterations),
                "mcts_nodes":integer(1,16,p.mcts_nodes),
                "mcts_depth":integer(1,6,p.mcts_depth),
                "max_depth":integer(1,16,p.max_depth),
                "merge":{"type":"boolean","default":p.merge}
            }
        })),
        _ => None,
    }
}

pub(crate) fn fuzz_fixture() -> String {
    json!({"mesh":{"vertices":[[0,0,0],[1,0,0],[0,1,0],[0,0,1]],"triangles":[[0,2,1],[0,1,3],[0,3,2],[1,2,3]]},
        "params":{"resolution":32,"mcts_iterations":1,"max_hulls":1}}).to_string()
}

pub(crate) fn fuzz_load(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let request = request(&value).map_err(|e| e.message)?;
    let mesh = request
        .mesh
        .as_ref()
        .ok_or_else(|| "inline mesh required".to_string())?;
    let tri = TriMesh::new(
        mesh.vertices.iter().copied().map(Vec3::from_array).collect(),
        mesh.triangles.clone(),
    )
    .map_err(|e| e.to_string())?;
    collision_aware::decompose(&tri, &request.params).map_err(|e| e.to_string())?;
    serde_json::to_string(&request).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::fuzz::{FuzzRng, mutate_text, mutate_text_values};

    #[test]
    fn collision_decompose_reads_a_cooked_asset_by_path_and_id() {
        use regia_asset::{
            AssetId, AssetManifest, AssetServerSettings, AssetTypeTag, CookedHeader, ManifestEntry,
        };
        let root = regia_test_utils::unique_temp_dir("collision-decompose-asset");
        let cache = regia_asset::cooked_cache_dir(&root, "linux");
        std::fs::create_dir_all(&cache).expect("cache");
        let id = AssetId::new_random();
        AssetManifest {
            entries: vec![ManifestEntry {
                path: "assets/tetra.mesh".into(),
                id,
                type_path: "regia_asset::CpuMesh".into(),
            }],
        }
        .write_to_cache(&cache)
        .expect("manifest");
        let request: Request = serde_json::from_str(&fuzz_fixture()).expect("fixture");
        let mesh = request.mesh.expect("mesh");
        let count = mesh.vertices.len();
        let cpu = regia_asset::CpuMesh {
            positions: mesh.vertices,
            normals: vec![[0.0, 1.0, 0.0]; count],
            uvs: vec![[0.0, 0.0]; count],
            indices: mesh.triangles.into_iter().flatten().collect(),
            ..Default::default()
        };
        let payload = cpu.to_postcard().expect("payload");
        let header = CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::mesh_legacy_cpu().0,
            asset_id: id,
            importer_version: 1,
            dependencies: vec![],
            payload_len: payload.len() as u64,
        };
        let bytes = regia_asset::encode_cooked_file(&header, &payload).expect("cooked");
        let file = cache.join(regia_asset::cooked_file_name(id));
        let temporary = cache.join("tetra.pending");
        std::fs::write(&temporary, &bytes).expect("write");
        std::fs::rename(&temporary, &file).expect("atomic publish");
        let server = AssetServer::open(AssetServerSettings {
            project_root: root.clone(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("server");
        let mut world = World::new();
        world.insert_resource(server);
        let a = decompose(&world, &json!({"asset":"tetra.mesh"})).expect("path");
        let b = decompose(&world, &json!({"asset":id.to_string()})).expect("id");
        assert_eq!(a, b);
        assert_eq!(a["stats"]["hull_count"], 1);
        assert_eq!(std::fs::read(&file).expect("read unchanged"), bytes);
        drop(world);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    fn dispatched(world: &mut World, value: Value) -> Value {
        let crate::dispatch::LocalReply::Pending(reply) =
            crate::dispatch::call_local(world, "physics.decompose", value, None)
        else {
            panic!("cooking must defer its reply");
        };
        let response = reply.recv().expect("worker reply");
        assert!(response.error.is_none(), "{:?}", response.error);
        response.result.expect("result")
    }

    #[test]
    fn collision_decompose_busy_gate_is_coded_and_released() {
        let mut world = World::new();
        let active = Arc::new(AtomicBool::new(true));
        world.insert_resource(ActiveCook(active.clone()));
        let value: Value = serde_json::from_str(&fuzz_fixture()).expect("fixture");
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let reply = crate::extension::DeferredReply::new(json!(1), tx);
        assert!(
            decompose_deferred(&mut world, &value, reply)
                .expect_err("busy")
                .message
                .contains("[decompose_busy]")
        );
        drop(Permit(active.clone()));
        assert!(!active.load(Ordering::Acquire));
        assert_eq!(dispatched(&mut world, value)["stats"]["hull_count"], 1);
        assert!(!active.load(Ordering::Acquire));
    }

    #[test]
    fn collision_decompose_dispatch_and_discovery() {
        let mut world = World::new();
        let value: Value = serde_json::from_str(&fuzz_fixture()).expect("fixture");
        let out = dispatched(&mut world, value.clone());
        assert_eq!(out["stats"]["hull_count"], 1);
        assert_eq!(out["stats"]["threshold_met"], true);
        assert_eq!(
            out["hulls"][0]["triangles"].as_array().expect("triangles").len(),
            4
        );
        assert_eq!(out, dispatched(&mut world, value));
        assert!(crate::guide_mentions("physics.decompose"));
        let schema = crate::schema::method("physics.decompose")
            .expect("schema")
            .params_json_schema();
        assert_eq!(
            schema["properties"]["params"]["properties"]["resolution"]["minimum"],
            32
        );
        assert_eq!(
            schema["properties"]["mesh"]["properties"]["triangles"]["maxItems"],
            200000
        );
        assert_eq!(
            crate::contract::contract("physics.decompose")
                .expect("contract")
                .cost,
            crate::contract::Cost::Heavy
        );
    }

    #[test]
    fn collision_decompose_bad_indices_and_parameters_are_coded() {
        let world = World::new();
        let mut value: Value = serde_json::from_str(&fuzz_fixture()).expect("fixture");
        value["mesh"]["triangles"][0][0] = json!(9999);
        let err = decompose(&world, &value).expect_err("indices");
        assert!(err.message.contains("[bad_mesh]"));
        assert!(
            decompose(&world, &json!({"params":{"resolution":0}}))
                .expect_err("bad params")
                .message
                .contains("[bad_params]")
        );
        assert!(
            decompose(&world, &json!({}))
                .expect_err("no source")
                .message
                .contains("[bad_source]")
        );
    }

    #[test]
    fn collision_decompose_seeded_mesh_fuzz() {
        let fixture = fuzz_fixture();
        assert!(fuzz_load(&fixture).is_ok());
        let mut rng = FuzzRng::new(0xc0ac_d123);
        let mut rejected = 0;
        let mut accepted = 0;
        for i in 0u32..256 {
            let text = if i.is_multiple_of(2) {
                mutate_text_values(&fixture, &mut rng)
            } else {
                mutate_text(&fixture, &mut rng)
            };
            match fuzz_load(&text) {
                Ok(canonical) => {
                    assert_eq!(fuzz_load(&canonical).expect("roundtrip"), canonical);
                    accepted += 1;
                }
                Err(_) => rejected += 1,
            }
        }
        assert!(accepted > 0 && rejected > 0);
    }
}
