// SPDX-License-Identifier: MPL-2.0
//! Asynchronous solid booleans over loaded assets and scene mesh snapshots.
use std::collections::HashSet;
use std::sync::Arc;

use regia_app::prelude::*;
use regia_asset::{AssetId, AssetServer, CpuMesh};
use regia_core::math::{Affine3A, Vec3};
use regia_gen::{BoolOp, CsgResult};
use regia_render::{LabVertex, MeshRenderer};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

use crate::jobs::{JobHandle, JobRegistry};
use crate::protocol::RpcError;

fn error(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        crate::protocol::INVALID_PARAMS,
        code,
        message,
        "see agents/mesh-boolean; supply closed rigid meshes in a shared coordinate frame",
    )
}

#[doc(hidden)]
#[derive(Resource)]
pub struct Pending {
    pub receiver: crossbeam_channel::Receiver<Result<Completed, regia_gen::GenError>>,
    pub _worker: Option<std::thread::JoinHandle<()>>,
    pub job: JobHandle,
    pub operands: Value,
}

#[doc(hidden)]
pub struct Completed {
    mesh: regia_render::CpuMesh,
    triangles: usize,
    seam_edges: usize,
    from_a: usize,
    hash: String,
}

#[tracing::instrument(skip_all)]
fn prepare(output: CsgResult) -> Completed {
    Completed {
        triangles: output.sources.len(),
        seam_edges: output.seam_edges.len(),
        from_a: output.sources.iter().filter(|source| source.operand == 0).count(),
        hash: regia_gen::mesh_hash(&output.mesh),
        mesh: render_mesh(output.mesh),
    }
}

fn loaded_mesh(world: &World, id: AssetId) -> Result<CpuMesh, RpcError> {
    let mesh = world.get_resource::<AssetServer>().and_then(|server| {
        let handle = server.meshes().handle_for_id(id)?;
        server.meshes().get(&handle)
    });
    if let Some(mesh) = mesh {
        check_size(mesh.positions.len(), mesh.indices.len())?;
    }
    mesh.cloned().ok_or_else(|| {
        error(
            "mesh_boolean_asset",
            format!("mesh {id} is not loaded; call assets.load first"),
        )
    })
}

fn world_transform(world: &World, entity: Entity) -> Result<Affine3A, RpcError> {
    let mut transform = Affine3A::IDENTITY;
    let mut cursor = Some(entity);
    let mut seen = HashSet::new();
    while let Some(e) = cursor {
        if !seen.insert(e) {
            return Err(error("mesh_boolean_input", "cyclic scene hierarchy"));
        }
        if let Some(local) = world.get::<Transform>(e) {
            transform = local.compute_affine() * transform;
        } else if let Some(global) = world.get::<GlobalTransform>(e) {
            // A global-only ancestor already includes the remaining parent chain.
            transform = global.0 * transform;
            break;
        }
        cursor = world.get::<ChildOf>(e).map(ChildOf::parent);
    }
    Ok(transform)
}

#[tracing::instrument(skip_all)]
fn snapshot(world: &World, selector: &Value) -> Result<CpuMesh, RpcError> {
    let object = selector.as_object().ok_or_else(|| {
        error(
            "mesh_boolean_input",
            "operand must be {asset: path_or_id} or {entity: id}",
        )
    })?;
    if object.len() != 1 {
        return Err(error(
            "mesh_boolean_input",
            "operand must contain exactly one of asset or entity",
        ));
    }
    if let Some(asset) = object.get("asset") {
        let asset = asset
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error("mesh_boolean_input", "asset must be a nonempty string"))?;
        let id = asset
            .parse::<AssetId>()
            .ok()
            .or_else(|| {
                let server = world.get_resource::<AssetServer>()?;
                server
                    .id_for_path(asset)
                    .or_else(|| server.id_for_path(&format!("assets/{asset}")))
            })
            .ok_or_else(|| error("mesh_boolean_asset", format!("unknown loaded asset {asset}")))?;
        return rigid(loaded_mesh(world, id)?);
    }
    if !object.contains_key("entity") {
        return Err(error(
            "mesh_boolean_input",
            "operand must contain asset or entity",
        ));
    }
    let entity = crate::scene::entity_from(selector).map_err(|e| error("mesh_boolean_input", e.message))?;
    let renderer = world
        .get::<MeshRenderer>(entity)
        .ok_or_else(|| error("mesh_boolean_entity", "entity has no mesh renderer"))?;
    check_size(renderer.mesh.vertices.len(), renderer.mesh.indices.len())?;
    let mut mesh = if let Some(id) = regia_render::counted_mesh_id(&renderer.mesh) {
        loaded_mesh(world, id)?
    } else {
        if renderer
            .mesh
            .vertices
            .iter()
            .any(|v| v.weights.iter().any(|&w| w != 0.))
        {
            return Err(error(
                "mesh_boolean_input",
                "skinned meshes require a rigid baked snapshot",
            ));
        }
        CpuMesh {
            positions: renderer.mesh.vertices.iter().map(|v| v.position).collect(),
            normals: renderer.mesh.vertices.iter().map(|v| v.normal).collect(),
            uvs: renderer.mesh.vertices.iter().map(|v| v.uv).collect(),
            indices: renderer.mesh.indices.clone(),
            ..Default::default()
        }
    };
    mesh = rigid(mesh)?;
    let transform = world_transform(world, entity)?;
    let determinant = transform.matrix3.determinant();
    if !transform.is_finite() || !determinant.is_finite() || determinant == 0. {
        return Err(error(
            "mesh_boolean_input",
            "scene transform must be finite and invertible",
        ));
    }
    let normal_transform = transform.matrix3.inverse().transpose();
    for p in &mut mesh.positions {
        *p = transform.transform_point3(Vec3::from_array(*p)).to_array();
    }
    for n in &mut mesh.normals {
        let transformed = normal_transform * Vec3::from_array(*n);
        // Preserve invalid values so operand validation can refuse them on the worker.
        *n = if transformed.is_finite() {
            transformed.normalize_or_zero()
        } else {
            transformed
        }
        .to_array();
    }
    if determinant < 0. {
        for t in mesh.indices.as_chunks_mut::<3>().0 {
            t.swap(1, 2);
        }
    }
    Ok(mesh)
}

fn check_size(vertices: usize, indices: usize) -> Result<(), RpcError> {
    if indices / 3 > regia_gen::MAX_BOOLEAN_TRIANGLES || vertices > regia_gen::MAX_VERTICES {
        return Err(error(
            "mesh_boolean_limit",
            "operand exceeds the triangle or vertex budget",
        ));
    }
    Ok(())
}

fn rigid(mesh: CpuMesh) -> Result<CpuMesh, RpcError> {
    if mesh.skin.is_some() || !mesh.morph_targets.is_empty() {
        return Err(error(
            "mesh_boolean_input",
            "skin and morph targets require a rigid baked snapshot",
        ));
    }
    if mesh.indices.len() / 3 > regia_gen::MAX_BOOLEAN_TRIANGLES {
        return Err(error(
            "mesh_boolean_limit",
            "operand exceeds MAX_BOOLEAN_TRIANGLES",
        ));
    }
    Ok(mesh)
}

#[doc(hidden)]
pub fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    tick(world);
    if world.contains_resource::<Pending>() {
        return Err(error("mesh_boolean_busy", "a mesh boolean is already running"));
    }
    let bad_op = || {
        error(
            "mesh_boolean_input",
            "op must be union, difference or intersection",
        )
    };
    let op = match params.get("op").and_then(Value::as_str).ok_or_else(bad_op)? {
        "union" => BoolOp::Union,
        "difference" => BoolOp::Difference,
        "intersection" => BoolOp::Intersection,
        _ => return Err(bad_op()),
    };
    let a = snapshot(world, &params["a"])?;
    let b = snapshot(world, &params["b"])?;
    let (id, job) = world
        .get_resource_or_insert_with::<JobRegistry>(Default::default)
        .start("mesh_boolean", "mesh.boolean", true);
    let (send, receiver) = crossbeam_channel::bounded(1);
    let worker = match std::thread::Builder::new()
        .name("mesh-boolean".into())
        .spawn(move || {
            let _ = send.send(regia_gen::boolean_with_provenance(&a, &b, op).map(prepare));
        }) {
        Ok(worker) => worker,
        Err(e) => {
            job.fail("mesh_boolean_failed", e.to_string());
            return Err(error("mesh_boolean_failed", format!("cannot start worker: {e}")));
        }
    };
    world.insert_resource(Pending {
        receiver,
        _worker: Some(worker),
        job,
        operands: json!({"a": params["a"], "b": params["b"], "op": params["op"]}),
    });
    Ok(json!({"job": id}))
}

#[tracing::instrument(skip_all)]
#[doc(hidden)]
pub fn tick(world: &mut World) {
    let Some(pending) = world.get_resource::<Pending>() else {
        return;
    };
    let result = match pending.receiver.try_recv() {
        Ok(result) => result,
        Err(crossbeam_channel::TryRecvError::Empty) => return,
        Err(crossbeam_channel::TryRecvError::Disconnected) => {
            pending
                .job
                .fail("mesh_boolean_failed", "boolean worker ended without a result");
            world.remove_resource::<Pending>();
            return;
        }
    };
    let Some(pending) = world.remove_resource::<Pending>() else {
        return;
    };
    if pending.job.cancel_requested() {
        pending.job.finish(json!({"applied": false}));
        return;
    }
    let output = match result {
        Ok(output) => output,
        Err(e) => {
            pending.job.fail(
                if matches!(e, regia_gen::GenError::TooLarge { .. }) {
                    "mesh_boolean_limit"
                } else {
                    "mesh_boolean_failed"
                },
                e.to_string(),
            );
            return;
        }
    };
    let Completed {
        mesh,
        triangles,
        seam_edges,
        from_a,
        hash,
    } = output;
    let entity = world
        .spawn((
            MeshRenderer::new(Arc::new(mesh), Arc::new(regia_render::CpuMaterial::default())),
            Transform::default(),
            GlobalTransform::IDENTITY,
            regia_scene::components::Name("Boolean result".into()),
        ))
        .id();
    pending.job.finish_as(json!({
        "id": entity.to_bits(), "triangles": triangles, "seam_edges": seam_edges, "hash": hash,
        "provenance": {"inputs": pending.operands, "triangles_from_a": from_a, "triangles_from_b": triangles - from_a,
            "source_faces": "original_triangle_indices", "coordinate_space": "world"}
    }), false);
}

fn render_mesh(mesh: CpuMesh) -> regia_render::CpuMesh {
    regia_render::CpuMesh {
        vertices: mesh
            .positions
            .into_iter()
            .zip(mesh.normals)
            .zip(mesh.uvs)
            .map(|((p, n), uv)| LabVertex::from_pos_normal_uv(p, n, uv))
            .collect(),
        indices: mesh.indices,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{LocalReply, call_local};
    use crate::safety::{AgentConfig, AgentPermissions};
    // The dispatcher links its own build of this module, so its types are the ones to name.
    use regia_agent::internals::mesh_boolean::{Pending, tick};

    fn cube() -> CpuMesh {
        regia_gen::build_recipe(
            &regia_gen::Recipe {
                shape: regia_gen::Shape::Box {
                    size: [2.; 3],
                    bevel: None,
                },
                ops: vec![],
            },
            &regia_gen::RecipeLimits::default(),
        )
        .expect("cube")
    }
    fn app() -> App {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .insert_resource(AgentPermissions {
                config: AgentConfig {
                    rate_limit_per_second: 10_000,
                    heavy_rate_limit_per_second: 10_000,
                    ..Default::default()
                },
                source: None,
            })
            .init_resource::<crate::safety::AuditLog>()
            .init_resource::<crate::safety::AgentSession>();
        app
    }
    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match call_local(world, method, params, None) {
            LocalReply::Done(result) => result,
            LocalReply::Pending(_) => panic!("job start answers immediately"),
        }
    }
    fn scene_cube(world: &mut World, transform: Transform) -> Entity {
        world
            .spawn((
                MeshRenderer::new(
                    Arc::new(render_mesh(cube())),
                    Arc::new(regia_render::CpuMaterial::default()),
                ),
                transform,
            ))
            .id()
    }
    fn mesh_count(world: &mut World) -> usize {
        world
            .query_filtered::<Entity, With<MeshRenderer>>()
            .iter(world)
            .count()
    }
    fn finish_job(world: &mut World, job: Value) -> Value {
        world
            .resource_mut::<Pending>()
            ._worker
            .take()
            .expect("worker")
            .join()
            .expect("worker did not panic");
        tick(world);
        call(world, "agent.job_status", json!({"job": job})).expect("status")
    }

    #[test]
    fn mesh_boolean_protocol_scene_result_and_sources() {
        let mut app = app();
        let world = app.world_mut();
        let a = scene_cube(world, Transform::default());
        let parent = world
            .spawn(Transform {
                translation: Vec3::ONE,
                ..Default::default()
            })
            .id();
        let b = scene_cube(world, Transform::default());
        world.entity_mut(b).insert(ChildOf(parent));
        for (op, volume) in [("union", 15.), ("difference", 7.), ("intersection", 1.)] {
            let start = call(
                world,
                "mesh.boolean",
                json!({"a": {"entity": a.to_bits()}, "b": {"entity": b.to_bits()}, "op": op}),
            )
            .expect("start");
            crate::contract::assert_result_named("mesh.boolean", &start);
            let status = finish_job(world, start["job"].clone());
            assert_eq!(status["state"], "done", "{status}");
            let result = &status["result"];
            let id = result["id"].as_u64().expect("entity id");
            let mesh = snapshot(world, &json!({"entity": id})).expect("result mesh");
            let stats = regia_gen::mesh_stats(&mesh);
            assert!(stats.watertight);
            assert!((stats.volume - volume).abs() < 1e-5);
            assert_eq!(result["triangles"], stats.triangles);
            assert!(result["seam_edges"].as_u64().expect("seams") > 0);
            assert_eq!(
                result["provenance"]["triangles_from_a"].as_u64().expect("a")
                    + result["provenance"]["triangles_from_b"].as_u64().expect("b"),
                stats.triangles as u64
            );
            assert_eq!(
                world
                    .get::<MeshRenderer>(a)
                    .expect("a unchanged")
                    .mesh
                    .indices
                    .len(),
                cube().indices.len()
            );
        }
    }

    #[test]
    fn mesh_boolean_insertion_waits_for_demo_catch_up() {
        let mut app = app();
        let world = app.world_mut();
        let a = scene_cube(world, Transform::default());
        let start = call(
            world,
            "mesh.boolean",
            json!({
                "a": {"entity": a.to_bits()}, "b": {"entity": a.to_bits()}, "op": "union"
            }),
        )
        .expect("start");
        world
            .resource_mut::<Pending>()
            ._worker
            .take()
            .expect("worker")
            .join()
            .expect("complete");
        let count = mesh_count(world);
        world.insert_resource(regia_framework::demo_world::DemoCatchUp);
        crate::dispatch::process_requests(world);
        assert!(world.contains_resource::<Pending>());
        assert_eq!(mesh_count(world), count);
        world.remove_resource::<regia_framework::demo_world::DemoCatchUp>();
        crate::dispatch::process_requests(world);
        assert!(!world.contains_resource::<Pending>());
        let status = call(world, "agent.job_status", json!({"job": start["job"]})).expect("status");
        assert_eq!(status["state"], "done", "{status}");
        assert_eq!(mesh_count(world), count + 1);
    }

    #[test]
    fn mesh_boolean_empty_difference_returns_a_zero_count_result() {
        let mut app = app();
        let world = app.world_mut();
        let a = scene_cube(world, Transform::default());
        let start = call(
            world,
            "mesh.boolean",
            json!({
                "a": {"entity": a.to_bits()}, "b": {"entity": a.to_bits()}, "op": "difference"
            }),
        )
        .expect("start");
        let status = finish_job(world, start["job"].clone());
        assert_eq!(status["state"], "done", "{status}");
        assert_eq!(status["result"]["triangles"], 0);
        assert_eq!(status["result"]["seam_edges"], 0);
        let mesh = snapshot(world, &json!({"entity": status["result"]["id"]})).expect("empty result entity");
        assert!(mesh.positions.is_empty() && mesh.indices.is_empty());
        assert!(world.get::<MeshRenderer>(a).is_some());
    }

    #[test]
    fn mesh_boolean_cancel_and_invalid_mesh_do_not_insert() {
        let mut app = app();
        let world = app.world_mut();
        let a = scene_cube(world, Transform::default());
        let params = json!({"a": {"entity": a.to_bits()}, "b": {"entity": a.to_bits()}, "op": "union"});
        let count = mesh_count(world);
        let start = call(world, "mesh.boolean", params.clone()).expect("start");
        call(world, "agent.job_cancel", json!({"job": start["job"]})).expect("cancel");
        let status = finish_job(world, start["job"].clone());
        assert_eq!(status["state"], "cancelled", "{status}");
        assert_eq!(mesh_count(world), count);
        let mut mesh = cube();
        mesh.indices.truncate(3);
        world.entity_mut(a).insert(MeshRenderer::new(
            Arc::new(render_mesh(mesh)),
            Arc::new(regia_render::CpuMaterial::default()),
        ));
        let start = call(world, "mesh.boolean", params).expect("start invalid");
        let status = finish_job(world, start["job"].clone());
        assert_eq!(status["state"], "failed", "{status}");
        assert_eq!(status["error"]["reason"], "mesh_boolean_failed");
        assert_eq!(mesh_count(world), count);
        let mut mesh = cube();
        mesh.normals[0][0] = f32::NAN;
        world.entity_mut(a).insert(MeshRenderer::new(
            Arc::new(render_mesh(mesh)),
            Arc::new(regia_render::CpuMaterial::default()),
        ));
        let start = call(
            world,
            "mesh.boolean",
            json!({
                "a": {"entity": a.to_bits()}, "b": {"entity": a.to_bits()}, "op": "union"
            }),
        )
        .expect("start invalid normals");
        let status = finish_job(world, start["job"].clone());
        assert_eq!(status["state"], "failed", "{status}");
        assert_eq!(mesh_count(world), count);
    }

    #[test]
    fn mesh_boolean_permissions_and_bad_selectors() {
        let mut app = app();
        let world = app.world_mut();
        let params = json!({"a": {"asset": "missing.glb"}, "b": {"entity": 1}, "op": "union"});
        let err = call(world, "mesh.boolean", params.clone()).expect_err("missing asset");
        assert_eq!(err.data.as_ref().expect("data")["code"], "mesh_boolean_asset");
        world.resource_mut::<AgentPermissions>().config = AgentConfig::fail_closed();
        let err = call(world, "mesh.boolean", params).expect_err("read only");
        assert_eq!(err.data.as_ref().expect("data")["code"], "F0012");
        assert!(!world.contains_resource::<Pending>());
    }

    #[test]
    fn mesh_boolean_mirror_transform_keeps_outward_winding() {
        let mut app = app();
        let world = app.world_mut();
        let a = scene_cube(
            world,
            Transform {
                scale: Vec3::new(-2., 1., 1.),
                ..Default::default()
            },
        );
        let mesh = snapshot(world, &json!({"entity": a.to_bits()})).expect("mirrored");
        assert!(regia_gen::mesh_stats(&mesh).watertight);
        assert!((regia_gen::mesh_stats(&mesh).volume - 16.).abs() < 1e-6);
        world.entity_mut(a).insert(Transform {
            scale: Vec3::ZERO,
            ..Default::default()
        });
        assert!(snapshot(world, &json!({"entity": a.to_bits()})).is_err());
    }

    #[test]
    fn mesh_boolean_contract_and_bounded_refusals() {
        for code in [
            "mesh_boolean_input",
            "mesh_boolean_asset",
            "mesh_boolean_entity",
            "mesh_boolean_limit",
            "mesh_boolean_busy",
            "mesh_boolean_failed",
        ] {
            crate::contract::assert_listed("mesh.boolean", code);
            assert!(crate::discovery::errors_explain(&json!({"code": code})).is_ok());
        }
        let mut app = app();
        let world = app.world_mut();
        let missing = world.spawn_empty().id();
        let params =
            json!({"a": {"entity": missing.to_bits()}, "b": {"entity": missing.to_bits()}, "op": "union"});
        let err = call(world, "mesh.boolean", params.clone()).expect_err("no mesh");
        assert_eq!(err.data.expect("data")["code"], "mesh_boolean_entity");
        assert_eq!(
            check_size(1, (regia_gen::MAX_BOOLEAN_TRIANGLES + 1) * 3)
                .expect_err("budget")
                .data
                .expect("data")["code"],
            "mesh_boolean_limit"
        );
        let (_sender, receiver) = crossbeam_channel::bounded(1);
        let (_, job) = world
            .get_resource_or_insert_with::<JobRegistry>(Default::default)
            .start("mesh_boolean", "mesh.boolean", true);
        world.insert_resource(Pending {
            receiver,
            _worker: None,
            job,
            operands: Value::Null,
        });
        let err = call(world, "mesh.boolean", params).expect_err("pending worker");
        assert_eq!(err.data.expect("data")["code"], "mesh_boolean_busy");
    }

    #[test]
    fn mesh_boolean_loaded_asset_and_scene_operands() {
        use regia_asset::{AssetManifest, AssetServerSettings, AssetTypeTag, CookedHeader, ManifestEntry};
        let root = regia_test_utils::unique_temp_dir("mesh-boolean-assets");
        let cache = regia_asset::cooked_cache_dir(&root, "linux");
        std::fs::create_dir_all(&cache).expect("cache");
        let id = AssetId::new_random();
        AssetManifest {
            entries: vec![ManifestEntry {
                path: "assets/cube.glb".into(),
                id,
                type_path: "regia_asset::CpuMesh".into(),
            }],
        }
        .write_to_cache(&cache)
        .expect("manifest");
        let payload = cube().to_postcard().expect("payload");
        let header = CookedHeader {
            format_version: regia_asset::COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::mesh_legacy_cpu().0,
            asset_id: id,
            importer_version: regia_asset::pack_importer_version(1, 0, 0),
            dependencies: vec![],
            payload_len: payload.len() as u64,
        };
        let file = regia_asset::encode_cooked_file(&header, &payload).expect("encode");
        let tmp = cache.join("cube.tmp");
        std::fs::write(&tmp, file).expect("write");
        std::fs::rename(tmp, cache.join(regia_asset::cooked_file_name(id))).expect("publish");
        let server = AssetServer::open(AssetServerSettings {
            project_root: root.clone(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("server");
        let mut app = app();
        let world = app.world_mut();
        world.insert_resource(server);
        let b = scene_cube(
            world,
            Transform {
                translation: Vec3::ONE,
                ..Default::default()
            },
        );
        assert!(snapshot(world, &json!({"asset": id.to_string()})).is_err());
        world.resource_mut::<AssetServer>().load_mesh(id).expect("load");
        for selector in [json!({"asset": id.to_string()}), json!({"asset": "cube.glb"})] {
            let start = call(
                world,
                "mesh.boolean",
                json!({"a": selector, "b": {"entity": b.to_bits()}, "op": "intersection"}),
            )
            .expect("start");
            let status = finish_job(world, start["job"].clone());
            assert_eq!(status["state"], "done", "{status}");
            let mesh = snapshot(world, &json!({"entity": status["result"]["id"]})).expect("result");
            assert!((regia_gen::mesh_stats(&mesh).volume - 1.).abs() < 1e-5);
        }
        drop(app);
        std::fs::remove_dir_all(root).expect("cleanup");
    }
}
