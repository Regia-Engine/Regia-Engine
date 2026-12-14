// SPDX-License-Identifier: MPL-2.0
//! `foliage.auto_rig` and `foliage.adopt` (spec 141 § 9.1, § 11.2, § 12; ADR-10995;
//! `book/agents/foliage-dynamics.md`).
//!
//! - `foliage.auto_rig { mesh, root?, bone_budget? }` (heavy, read-only): the skeleton the auto-rig
//!   finds in a project-relative `.glb` / `.gltf` and its report. Nothing is written.
//! - `foliage.adopt { mesh, entity?, preset?, sway?, root?, bone_budget?, out_dir? }`: the
//!   migrator. Rigs the mesh, picks the preset that matches the sway (the entity's
//!   `FoliageSway`, else `sway`, else the default sway), writes `<stem>.plantdyn.ron` and
//!   `<stem>.plantdyn.bin` beside the mesh (or in `out_dir`), and only then drops the entity
//!   material's sway stage (the surface stays). A failed adopt leaves the material untouched.
//!
//! The agent crate ships in runtime builds and must not depend on the asset pipeline: the rig and
//! the cook run through [`FoliageRigHook`], which a host that links the pipeline installs (the
//! editor, with `regia_asset_pipeline::plant_dynamics::host`). Without it both methods answer
//! `F0003` (`data.reason` `no_pipeline`).
//!
//! Errors: `F0002` (`data.reason` `missing_param`, `bad_path`, `out_of_range`, `wrong_type`),
//! `F0003` (`not_found`: no mesh file, or an entity without a `MeshRenderer`; `no_pipeline`),
//! `F0012` (passing `entity` to `foliage.adopt` without the `edit_scene` permission),
//! `foliage_not_a_plant` (not a glTF, no triangle primitive, or no woody body), `foliage_no_rig`,
//! `foliage_unknown_preset`, `plantdyn_cook_write`, and the cook's own codes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::foliage_dynamics::MAX_PLANT_BONES;
use regia_render::{FoliageSway, MeshRenderer};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const AUTO_RIG: &str = "foliage.auto_rig";
const ADOPT: &str = "foliage.adopt";
const HINT: &str = "see book/agents/foliage-dynamics.md";

fn refused(method: &str, param: &str, reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("param".into(), json!(param));
        data.insert("method".into(), json!(method));
    }
    error
}

fn not_found(message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(protocol::NOT_FOUND, "F0003", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!("not_found"));
    }
    error
}

/// An answer of the pipeline half, or its stable error code and message.
pub type FoliageHookAnswer = Result<Value, (&'static str, String)>;

/// The adopt half's signature: `(mesh, mesh_name, preset, [stiffness, height_m], root, bone_budget,
/// out_dir)`.
pub type FoliageAdoptFn = fn(
    &Path,
    &str,
    Option<&str>,
    Option<[f32; 2]>,
    Option<[f32; 3]>,
    u32,
    Option<&Path>,
) -> FoliageHookAnswer;

/// The pipeline half of `foliage.auto_rig` and `foliage.adopt`, installed by a host that links the
/// asset pipeline (the editor installs `regia_asset_pipeline::plant_dynamics::host::{auto_rig_answer,
/// adopt_answer}`): the agent crate ships in runtime builds and must not depend on it.
#[derive(Resource, Clone, Copy)]
pub struct FoliageRigHook {
    /// Rigs the mesh file: `(mesh, root, bone_budget)` → `{ vertices, bones, report }`.
    pub auto_rig: fn(&Path, Option<[f32; 3]>, u32) -> FoliageHookAnswer,
    /// Adopts the mesh file: `(mesh, mesh_name, preset, [stiffness, height_m], root, bone_budget,
    /// out_dir)` → `{ source_file, cooked_file, preset, candidates, bone_count, first_mode_hz, modes,
    /// band, band_warning, sway, report }`, both files written before `Ok`.
    pub adopt: FoliageAdoptFn,
}

fn hook(world: &World, method: &str) -> Result<FoliageRigHook, RpcError> {
    world.get_resource::<FoliageRigHook>().copied().ok_or_else(|| {
        let mut error = RpcError::new(
            protocol::NOT_FOUND,
            "F0003",
            format!("{method}: no asset pipeline in this build"),
            "run it in the editor (or a host that installs regia_agent::FoliageRigHook)",
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("reason".into(), json!("no_pipeline"));
        }
        error
    })
}

fn cook_error(method: &str, (code, message): (&'static str, String)) -> RpcError {
    let hint = match code {
        "foliage_not_a_plant" => "pass a glTF plant mesh with a stem (leaf cards alone are not a plant)",
        "foliage_no_rig" => "the mesh has no triangles to rig",
        "foliage_unknown_preset" => "use a preset from book/agents/foliage-dynamics.md",
        "plantdyn_cook_write" => "check that the output folder exists and is writable",
        _ => HINT,
    };
    RpcError::new(
        protocol::INVALID_PARAMS,
        code,
        format!("{method}: {message}"),
        hint,
    )
}

fn project_root(world: &World) -> PathBuf {
    crate::req_path::project_root(world)
}

fn string_param(
    method: &str,
    params: &Value,
    name: &str,
    required: bool,
) -> Result<Option<String>, RpcError> {
    match params.get(name) {
        Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
        None | Some(Value::Null) if !required => Ok(None),
        None | Some(Value::Null) => Err(refused(
            method,
            name,
            "missing_param",
            format!("{method}: `{name}` (a project-relative path) is required"),
        )),
        Some(_) => Err(refused(
            method,
            name,
            "wrong_type",
            format!("{method}: `{name}` must be a string"),
        )),
    }
}

fn bad_path(
    method: &str,
    name: &str,
    rel: &str,
    err: &regia_core::project_path::ProjectPathError,
) -> RpcError {
    refused(
        method,
        name,
        "bad_path",
        format!("{method}: {rel:?} is not a project-relative path inside the project ({err})"),
    )
}

fn mesh_param(world: &World, method: &str, params: &Value) -> Result<(String, PathBuf), RpcError> {
    let Some(rel) = string_param(method, params, "mesh", true)? else {
        return Err(refused(
            method,
            "mesh",
            "missing_param",
            format!("{method}: `mesh` is required"),
        ));
    };
    let clean =
        regia_core::project_path::check_relative(&rel).map_err(|e| bad_path(method, "mesh", &rel, &e))?;
    let lower = rel.to_ascii_lowercase();
    if !(lower.ends_with(".glb") || lower.ends_with(".gltf")) {
        return Err(cook_error(
            method,
            (
                "foliage_not_a_plant",
                format!("{rel}: a plant mesh is a .glb or .gltf file"),
            ),
        ));
    }
    let root = project_root(world);
    let full = match regia_core::project_path::resolve_read(&root, &rel) {
        Ok(path) => path,
        Err(regia_core::project_path::ProjectPathError::Io(_)) => {
            // A dangling symlink or symlinked ancestor leading out of the project is a bad_path
            // refusal, not a missing-file probe.
            let joined = root.join(&clean);
            if let Err(e @ regia_core::project_path::ProjectPathError::Escapes) =
                regia_core::project_path::check_under_root(&root, &joined)
            {
                return Err(bad_path(method, "mesh", &rel, &e));
            }
            return Err(not_found(
                format!("{method}: {rel}: no such file"),
                "check the path with assets.list",
            ));
        }
        Err(e) => return Err(bad_path(method, "mesh", &rel, &e)),
    };
    if !std::fs::metadata(&full).is_ok_and(|m| m.is_file()) {
        return Err(not_found(
            format!("{method}: {rel}: no such file"),
            "check the path with assets.list",
        ));
    }
    Ok((rel, full))
}

fn out_dir_param(world: &World, params: &Value) -> Result<Option<PathBuf>, RpcError> {
    let Some(rel) = string_param(ADOPT, params, "out_dir", false)? else {
        return Ok(None);
    };
    if crate::golden_tools::names_golden(&rel) {
        return Err(crate::golden_tools::golden_path_denied(&rel));
    }
    let root = project_root(world);
    let resolved = regia_core::project_path::resolve_write(&root, &rel)
        .map_err(|e| bad_path(ADOPT, "out_dir", &rel, &e))?;
    if crate::golden_tools::under_goldens(&root, &resolved) {
        return Err(crate::golden_tools::golden_path_denied(&rel));
    }
    Ok(Some(resolved))
}

/// Checks the output folder and the derived `<stem>.plantdyn.ron` and `<stem>.plantdyn.bin`
/// targets stay inside the project root before any directory is created or file is written.
fn check_adopt_outputs(root: &Path, mesh_file: &Path, out_dir: Option<&Path>) -> Result<(), RpcError> {
    let name = mesh_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plant".into());
    let lower = name.to_ascii_lowercase();
    let stem = [".glb", ".gltf"]
        .iter()
        .find(|s| lower.ends_with(*s))
        .map_or(name.as_str(), |s| &name[..name.len() - s.len()]);
    let dir = out_dir
        .map(Path::to_path_buf)
        .or_else(|| mesh_file.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let ron = dir.join(format!(
        "{stem}{}",
        regia_render::foliage_dynamics::PLANTDYN_RON_SUFFIX
    ));
    let bin = dir.join(format!(
        "{stem}{}",
        regia_render::foliage_dynamics::PLANTDYN_BIN_SUFFIX
    ));
    let param = if out_dir.is_some() { "out_dir" } else { "mesh" };
    for path in [&dir, &ron, &bin] {
        let shown = relative(root, path);
        if let Err(e) = regia_core::project_path::check_under_root(root, path) {
            return Err(bad_path(ADOPT, param, &shown, &e));
        }
        if crate::golden_tools::under_goldens(root, path) {
            return Err(crate::golden_tools::golden_path_denied(&shown));
        }
    }
    Ok(())
}

fn require_edit_scene(world: &mut World) -> Result<(), RpcError> {
    if let Some(scope) = crate::scope::current_caller(world)
        && !scope.allows_permission(crate::schema::Permission::EditScene)
    {
        return Err(scope.denied_error(ADOPT, crate::schema::Permission::EditScene));
    }
    let permissions = world
        .get_resource_or_insert_with::<crate::safety::AgentPermissions>(Default::default)
        .clone();
    if !permissions.allows(crate::schema::Permission::EditScene) {
        return Err(permissions.denied_error(crate::schema::Permission::EditScene));
    }
    Ok(())
}

fn budget_param(method: &str, params: &Value) -> Result<u32, RpcError> {
    match params.get("bone_budget") {
        None | Some(Value::Null) => Ok(regia_render::foliage_dynamics::DEFAULT_BONE_BUDGET),
        Some(v) => match v.as_u64() {
            Some(n) if (1..=MAX_PLANT_BONES as u64).contains(&n) => Ok(n as u32),
            Some(_) => Err(refused(
                method,
                "bone_budget",
                "out_of_range",
                format!("{method}: `bone_budget` must be within 1..={MAX_PLANT_BONES}"),
            )),
            None => Err(refused(
                method,
                "bone_budget",
                "wrong_type",
                format!("{method}: `bone_budget` must be an integer"),
            )),
        },
    }
}

fn root_param(method: &str, params: &Value) -> Result<Option<[f32; 3]>, RpcError> {
    match params.get("root") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) if a.len() == 3 => {
            let mut out = [0.0f32; 3];
            for (slot, v) in out.iter_mut().zip(a) {
                let x = v.as_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                    refused(
                        method,
                        "root",
                        "wrong_type",
                        format!("{method}: `root` must be three finite numbers"),
                    )
                })?;
                let y = x as f32;
                if !y.is_finite() {
                    return Err(refused(
                        method,
                        "root",
                        "out_of_range",
                        format!("{method}: `root` coordinates must fit finite f32 values"),
                    ));
                }
                *slot = y;
            }
            Ok(Some(out))
        }
        Some(_) => Err(refused(
            method,
            "root",
            "wrong_type",
            format!("{method}: `root` must be [x, y, z] in meters"),
        )),
    }
}

/// `foliage.auto_rig { mesh, root?, bone_budget? }`: `{ mesh, vertices, bones: [{ parent, branch,
/// pivot, tip, radius_m }], report: { ... } }`.
///
/// # Errors
///
/// `F0002`, `F0003`, `foliage_not_a_plant`, `foliage_no_rig`, `plantdyn_cook_input`.
pub fn auto_rig(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_agent", "foliage_auto_rig").entered();
    let (rel, full) = mesh_param(world, AUTO_RIG, params)?;
    let bone_budget = budget_param(AUTO_RIG, params)?;
    let root = root_param(AUTO_RIG, params)?;
    let pipeline = hook(world, AUTO_RIG)?;
    let answer = (pipeline.auto_rig)(&full, root, bone_budget).map_err(|e| cook_error(AUTO_RIG, e))?;
    Ok(json!({
        "mesh": rel,
        "vertices": answer["vertices"],
        "bone_budget": bone_budget,
        "bones": answer["bones"],
        "report": answer["report"],
    }))
}

fn sway_param(params: &Value) -> Result<Option<[f32; 2]>, RpcError> {
    let Some(v) = params.get("sway").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Value::Object(map) = v else {
        return Err(refused(
            ADOPT,
            "sway",
            "wrong_type",
            "foliage.adopt: `sway` must be { stiffness, height_m }",
        ));
    };
    let field = |name: &str, default: f32, max: f64| -> Result<f32, RpcError> {
        match map.get(name) {
            None => Ok(default),
            Some(x) => match x.as_f64() {
                Some(f) if f.is_finite() && (0.0..=max).contains(&f) => Ok(f as f32),
                _ => Err(refused(
                    ADOPT,
                    "sway",
                    "out_of_range",
                    format!("foliage.adopt: `sway.{name}` must be a number within 0..{max}"),
                )),
            },
        }
    };
    let base = FoliageSway::default();
    let sway = [
        field("stiffness", base.stiffness, 1.0)?,
        field("height_m", base.height_m, 200.0)?,
    ];
    if sway[1] <= 0.0 {
        return Err(refused(
            ADOPT,
            "sway",
            "out_of_range",
            "foliage.adopt: `sway.height_m` must be above 0",
        ));
    }
    Ok(Some(sway))
}

/// The project-relative form of `path` under `root` (forward slashes), else the path as written.
fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

/// `foliage.adopt { mesh, entity?, preset?, sway?, root?, bone_budget?, out_dir? }`: `{ mesh, source,
/// cooked, preset, sway: { stiffness, height_m, from }, candidates: [{ preset, tip_deflection_m,
/// sway_offset_m, score }], bone_count, first_mode_hz, modes: [{ hz, zeta }], band: { low_hz,
/// cantilever_hz, high_hz, inside }, band_warning, entity, sway_dropped, report }`.
///
/// # Errors
///
/// `F0002`, `F0003`, `F0012` (when `entity` is set without `edit_scene`), `foliage_not_a_plant`,
/// `foliage_no_rig`, `foliage_unknown_preset`, `plantdyn_cook_write` and the cook's codes. On any
/// error the entity's material is unchanged.
pub fn adopt(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_agent", "foliage_adopt").entered();
    let wants_entity = params.get("entity").is_some_and(|v| !v.is_null());
    if wants_entity {
        require_edit_scene(world)?;
    }
    let (rel, full) = mesh_param(world, ADOPT, params)?;
    let bone_budget = budget_param(ADOPT, params)?;
    let root = root_param(ADOPT, params)?;
    let preset = match params.get("preset") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return Err(refused(
                ADOPT,
                "preset",
                "wrong_type",
                "foliage.adopt: `preset` must be a string",
            ));
        }
    };
    let out_dir = out_dir_param(world, params)?;
    let root_dir = project_root(world);
    check_adopt_outputs(&root_dir, &full, out_dir.as_deref())?;
    // The sway to match: the entity's material, else `sway`, else the default.
    let entity = if wants_entity {
        let e = crate::scene::entity_from(params)?;
        if world.get::<MeshRenderer>(e).is_none() {
            return Err(not_found(
                format!("{ADOPT}: entity {} has no MeshRenderer", e.to_bits()),
                "pass the mesh entity whose material sways (scene.query_entities)",
            ));
        }
        Some(e)
    } else {
        None
    };
    let entity_sway = entity
        .and_then(|e| world.get::<MeshRenderer>(e))
        .and_then(|r| FoliageSway::of_material(&r.material));
    let (sway, from) = match (entity_sway, sway_param(params)?) {
        (Some(s), _) => (Some([s.stiffness, s.height_m]), "entity"),
        (None, Some(s)) => (Some(s), "param"),
        (None, None) => (None, "default"),
    };
    let pipeline = hook(world, ADOPT)?;
    // Writes both files or nothing; the material changes only after `Ok`.
    let answer = (pipeline.adopt)(
        &full,
        &rel,
        preset.as_deref(),
        sway,
        root,
        bone_budget,
        out_dir.as_deref(),
    )
    .map_err(|e| cook_error(ADOPT, e))?;
    let mut sway_dropped = false;
    if let Some(e) = entity
        && let Some(mut renderer) = world.get_mut::<MeshRenderer>(e)
        && FoliageSway::of_material(&renderer.material).is_some()
    {
        renderer.material = Arc::new(FoliageSway::still(&renderer.material));
        sway_dropped = true;
    }
    let path_of = |key: &str| relative(&root_dir, Path::new(answer[key].as_str().unwrap_or_default()));
    Ok(json!({
        "mesh": rel,
        "source": path_of("source_file"),
        "cooked": path_of("cooked_file"),
        "preset": answer["preset"],
        "sway": { "stiffness": answer["sway"][0], "height_m": answer["sway"][1], "from": from },
        "candidates": answer["candidates"],
        "bone_count": answer["bone_count"],
        "first_mode_hz": answer["first_mode_hz"],
        "modes": answer["modes"],
        "band": answer["band"],
        "band_warning": answer["band_warning"],
        "entity": entity.map(Entity::to_bits),
        "sway_dropped": sway_dropped,
        "report": answer["report"],
    }))
}

#[cfg(test)]
mod tests {
    use regia_render::{CpuMaterial, CpuMesh, LabVertex};

    use super::*;

    fn world_in(dir: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(FoliageRigHook {
            auto_rig: regia_asset_pipeline::plant_dynamics::host::auto_rig_answer,
            adopt: regia_asset_pipeline::plant_dynamics::host::adopt_answer,
        });
        let server = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: dir.to_path_buf(),
            platform: std::env::consts::OS.to_string(),
            content_dir: None,
        })
        .expect("opens");
        world.insert_resource(server);
        world
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    fn reason(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn review_root_rejects_finite_json_numbers_that_overflow_f32() {
        let result = root_param(AUTO_RIG, &json!({ "root": [1e100, 0.0, 0.0] }));
        assert!(
            result.is_err(),
            "a finite JSON number must not become an infinite root: {result:?}"
        );
    }

    /// A project with the asset pipeline's static shrub fixture at `plants/shrub.gltf`.
    fn project(label: &str) -> PathBuf {
        let dir = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(dir.join("plants")).expect("dir");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../regia_asset_pipeline/tests/fixtures/plants/static_shrub.gltf");
        std::fs::copy(fixture, dir.join("plants/shrub.gltf")).expect("fixture");
        dir
    }

    fn swaying_entity(world: &mut World) -> Entity {
        let plain = CpuMaterial {
            base_color: [0.2, 0.5, 0.1, 1.0],
            ..CpuMaterial::default()
        };
        let sway = FoliageSway {
            stiffness: 0.03,
            height_m: 1.4,
            ..FoliageSway::default()
        };
        let material = sway.adopt(&plain).expect("sways");
        let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
        world
            .spawn(MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices,
                    indices: vec![0, 1, 2],
                }),
                Arc::new(material),
            ))
            .id()
    }

    #[test]
    fn review_adopt_requires_scene_permission_to_remove_entity_sway() {
        let dir = project("review_adopt_scene_permission");
        let mut world = world_in(&dir);
        let entity = swaying_entity(&mut world);
        let before = world
            .get::<MeshRenderer>(entity)
            .expect("renderer")
            .material
            .clone();
        let mut permissions = crate::AgentPermissions::default();
        permissions.config.permissions = ["read", "assets"].into_iter().map(str::to_string).collect();
        world.insert_resource(permissions);
        // Removing this entity's sway through the material method is a scene edit.
        let crate::dispatch::LocalReply::Done(Err(denied)) = crate::dispatch::call_local(
            &mut world,
            "material.set_sway",
            json!({ "entity": entity.to_bits(), "sway": null }),
            None,
        ) else {
            panic!("the edit_scene control must be denied");
        };
        assert_eq!(code(&denied), "F0012");
        // Assets may be cooked, but this route must not bypass the same scene-edit grant.
        let reply = crate::dispatch::call_local(
            &mut world,
            ADOPT,
            json!({
                "mesh": "plants/shrub.gltf", "entity": entity.to_bits(),
                "preset": "shrub", "bone_budget": 16, "out_dir": "converted"
            }),
            None,
        );
        let unchanged = Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(entity).expect("renderer").material,
        );
        let dropped = match &reply {
            crate::dispatch::LocalReply::Done(Ok(value)) => value["sway_dropped"].as_bool(),
            _ => None,
        };
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            unchanged,
            "an assets-only caller must not remove entity sway when edit_scene is denied (sway_dropped={dropped:?})"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_auto_rig_refuses_mesh_symlink_outside_project() {
        let dir = project("review_auto_rig_link");
        let outside = project("review_auto_rig_external");
        std::os::unix::fs::symlink(
            outside.join("plants/shrub.gltf"),
            dir.join("plants/external.gltf"),
        )
        .expect("mesh link");
        let mut world = world_in(&dir);
        let result = auto_rig(&mut world, &json!({ "mesh": "plants/external.gltf" }));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(
            result.is_err(),
            "a project-relative spelling must not permit reading an outside mesh"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_adopt_refuses_output_symlink_outside_project() {
        let dir = project("review_adopt_link");
        let outside = regia_test_utils::unique_temp_dir("review_adopt_external");
        std::os::unix::fs::symlink(&outside, dir.join("external")).expect("output link");
        let mut world = world_in(&dir);
        let entity = swaying_entity(&mut world);
        let result = adopt(
            &mut world,
            &json!({
                "mesh": "plants/shrub.gltf", "out_dir": "external/new",
                "preset": "shrub", "bone_budget": 16, "entity": entity.to_bits()
            }),
        );
        let escaped = outside.join("new/shrub.plantdyn.bin").exists();
        let sway_kept = world
            .get::<MeshRenderer>(entity)
            .and_then(|r| FoliageSway::of_material(&r.material))
            .is_some();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
        assert!(
            result.is_err() && !escaped && sway_kept,
            "outside output must be refused before writing or dropping sway: result={result:?}, escaped={escaped}, sway_kept={sway_kept}"
        );
    }

    #[test]
    fn fix_agent_paths_reject_traversal_absolute_and_derived_escapes() {
        let dir = project("fix_agent_paths");
        let mut world = world_in(&dir);
        let entity = swaying_entity(&mut world);
        let before = world
            .get::<MeshRenderer>(entity)
            .expect("renderer")
            .material
            .clone();
        for bad_mesh in ["../shrub.gltf", "/tmp/shrub.gltf", "C:\\shrub.gltf"] {
            let err = auto_rig(&mut world, &json!({ "mesh": bad_mesh })).expect_err(bad_mesh);
            assert_eq!((code(&err), reason(&err)), ("F0002".into(), "bad_path".into()));
            let err = adopt(
                &mut world,
                &json!({ "mesh": bad_mesh, "entity": entity.to_bits() }),
            )
            .expect_err(bad_mesh);
            assert_eq!((code(&err), reason(&err)), ("F0002".into(), "bad_path".into()));
        }
        for bad_out in ["../outside", "/tmp/outside", "C:\\outside"] {
            let err = adopt(
                &mut world,
                &json!({
                    "mesh": "plants/shrub.gltf",
                    "out_dir": bad_out,
                    "entity": entity.to_bits()
                }),
            )
            .expect_err(bad_out);
            assert_eq!((code(&err), reason(&err)), ("F0002".into(), "bad_path".into()));
        }
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(entity).expect("renderer").material
        ));
        #[cfg(unix)]
        {
            let outside = regia_test_utils::unique_temp_dir("fix_agent_derived_outside");
            let victim = outside.join("victim.bin");
            std::fs::write(&victim, b"keep").expect("victim");
            std::os::unix::fs::symlink(&victim, dir.join("plants/shrub.plantdyn.bin")).expect("derived link");
            let err = adopt(
                &mut world,
                &json!({
                    "mesh": "plants/shrub.gltf",
                    "preset": "shrub",
                    "bone_budget": 16,
                    "entity": entity.to_bits()
                }),
            )
            .expect_err("derived output symlink outside project must be refused");
            assert_eq!((code(&err), reason(&err)), ("F0002".into(), "bad_path".into()));
            assert_eq!(std::fs::read(&victim).expect("victim"), b"keep");
            assert!(Arc::ptr_eq(
                &before,
                &world.get::<MeshRenderer>(entity).expect("renderer").material
            ));
            let _ = std::fs::remove_dir_all(&outside);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_adopt_scene_permission_gate_and_assets_only_without_entity() {
        let dir = project("fix_adopt_perm_gate");
        let mut world = world_in(&dir);
        let entity = swaying_entity(&mut world);
        let before = world
            .get::<MeshRenderer>(entity)
            .expect("renderer")
            .material
            .clone();
        let mut permissions = crate::AgentPermissions::default();
        permissions.config.permissions = ["read", "assets"].into_iter().map(str::to_string).collect();
        world.insert_resource(permissions);
        // With `entity`, missing `edit_scene` must return F0012 without writing files or touching the material.
        let crate::dispatch::LocalReply::Done(Err(denied)) = crate::dispatch::call_local(
            &mut world,
            ADOPT,
            json!({
                "mesh": "plants/shrub.gltf",
                "entity": entity.to_bits(),
                "preset": "shrub",
                "bone_budget": 16,
                "out_dir": "denied_out"
            }),
            None,
        ) else {
            panic!("adopt with entity must be refused without edit_scene");
        };
        assert_eq!(code(&denied), "F0012");
        assert!(!dir.join("denied_out").exists(), "no files written on F0012");
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(entity).expect("renderer").material
        ));
        // Without `entity`, Assets alone suffices.
        let crate::dispatch::LocalReply::Done(Ok(ok)) = crate::dispatch::call_local(
            &mut world,
            ADOPT,
            json!({
                "mesh": "plants/shrub.gltf",
                "preset": "shrub",
                "bone_budget": 16,
                "out_dir": "assets_only_out"
            }),
            None,
        ) else {
            panic!("adopt without entity must succeed with assets permission alone");
        };
        assert_eq!(ok["sway_dropped"], false);
        assert!(dir.join("assets_only_out/shrub.plantdyn.bin").is_file());
        // A scoped tool caller with Assets (even when AgentPermissions allows edit_scene) must still be refused when entity is set.
        world.insert_resource(crate::AgentPermissions::default());
        world.insert_resource(crate::scope::AgentCaller(Arc::new(crate::scope::ToolScope::new(
            "asset-tool",
            [crate::schema::Permission::Read, crate::schema::Permission::Assets],
            vec!["foliage.*".into()],
        ))));
        let crate::dispatch::LocalReply::Done(Err(scoped_denied)) = crate::dispatch::call_local(
            &mut world,
            ADOPT,
            json!({
                "mesh": "plants/shrub.gltf",
                "entity": entity.to_bits(),
                "preset": "shrub",
                "bone_budget": 16,
                "out_dir": "scoped_denied_out"
            }),
            None,
        ) else {
            panic!("scoped caller without edit_scene must be refused when entity is set");
        };
        assert_eq!(code(&scoped_denied), crate::scope::TOOL_SCOPE_DENIED);
        assert!(!dir.join("scoped_denied_out").exists());
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(entity).expect("renderer").material
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fix_dispatch_overflow_root_returns_f0002_without_panic() {
        let dir = project("fix_dispatch_root_overflow");
        let mut world = world_in(&dir);
        let entity = swaying_entity(&mut world);
        let before = world
            .get::<MeshRenderer>(entity)
            .expect("renderer")
            .material
            .clone();
        for bad in [1e39_f64, -1e100_f64] {
            let crate::dispatch::LocalReply::Done(Err(err)) = crate::dispatch::call_local(
                &mut world,
                AUTO_RIG,
                json!({ "mesh": "plants/shrub.gltf", "root": [bad, 0.0, 0.0] }),
                None,
            ) else {
                panic!("auto_rig with root {bad} must return an error, not Ok or panic");
            };
            assert_eq!(
                (code(&err), reason(&err)),
                ("F0002".into(), "out_of_range".into())
            );
            let crate::dispatch::LocalReply::Done(Err(err)) = crate::dispatch::call_local(
                &mut world,
                ADOPT,
                json!({
                    "mesh": "plants/shrub.gltf",
                    "entity": entity.to_bits(),
                    "root": [0.0, bad, 0.0],
                    "out_dir": "overflow_out"
                }),
                None,
            ) else {
                panic!("adopt with root {bad} must return an error");
            };
            assert_eq!(
                (code(&err), reason(&err)),
                ("F0002".into(), "out_of_range".into())
            );
        }
        assert!(!dir.join("overflow_out").exists());
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(entity).expect("renderer").material
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foliage_auto_rig_defaults_and_codes() {
        let dir = project("foliage-auto-rig");
        let mut world = world_in(&dir);
        let out = auto_rig(&mut world, &json!({ "mesh": "plants/shrub.gltf" })).expect("rigs");
        crate::contract::assert_result_named(AUTO_RIG, &out);
        assert_eq!(out["bone_budget"], 64, "default budget");
        let bones = out["bones"].as_array().expect("bones").len();
        assert!(bones > 0 && bones <= 64, "{bones}");
        assert_eq!(out["report"]["bone_count"], bones);
        assert_eq!(out["report"]["unbound_vertices"], 0);
        assert_eq!(out["report"]["leaf_clusters"], 69);
        assert_eq!(out["report"]["hints"], false);
        assert_eq!(out["bones"][0]["parent"], Value::Null);
        let small = auto_rig(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "bone_budget": 16 }),
        )
        .expect("rigs");
        assert!(small["bones"].as_array().expect("bones").len() <= 16);
        // Codes.
        let err = auto_rig(&mut world, &json!({})).expect_err("no mesh");
        assert_eq!(
            (code(&err), reason(&err)),
            ("F0002".into(), "missing_param".into())
        );
        let err = auto_rig(&mut world, &json!({ "mesh": "../x.glb" })).expect_err("escape");
        assert_eq!(reason(&err), "bad_path");
        let err = auto_rig(&mut world, &json!({ "mesh": "plants/none.glb" })).expect_err("missing");
        assert_eq!((code(&err), reason(&err)), ("F0003".into(), "not_found".into()));
        crate::contract::assert_listed(AUTO_RIG, "F0003");
        let err = auto_rig(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "bone_budget": 0 }),
        )
        .expect_err("budget");
        assert_eq!(reason(&err), "out_of_range");
        let err = auto_rig(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "root": [0, 1] }),
        )
        .expect_err("root");
        assert_eq!(reason(&err), "wrong_type");
        std::fs::write(dir.join("plants/notes.glb"), b"not a mesh").expect("write");
        let err = auto_rig(&mut world, &json!({ "mesh": "plants/notes.glb" })).expect_err("not glTF");
        assert_eq!(code(&err), "foliage_not_a_plant");
        crate::contract::assert_listed(AUTO_RIG, "foliage_not_a_plant");
        let err = auto_rig(&mut world, &json!({ "mesh": "plants/shrub.plantdyn.ron" })).expect_err("suffix");
        assert_eq!(code(&err), "foliage_not_a_plant");
        // A runtime build without the pipeline: F0003 no_pipeline.
        world.remove_resource::<FoliageRigHook>();
        let err = auto_rig(&mut world, &json!({ "mesh": "plants/shrub.gltf" })).expect_err("no pipeline");
        assert_eq!((code(&err), reason(&err)), ("F0003".into(), "no_pipeline".into()));
        let err = adopt(&mut world, &json!({ "mesh": "plants/shrub.gltf" })).expect_err("no pipeline");
        assert_eq!((code(&err), reason(&err)), ("F0003".into(), "no_pipeline".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foliage_adopt_keeps_sway_until_written() {
        let dir = project("foliage-adopt");
        let mut world = world_in(&dir);
        let e = swaying_entity(&mut world);
        let sways = |world: &World| {
            world
                .get::<MeshRenderer>(e)
                .and_then(|r| FoliageSway::of_material(&r.material))
        };
        assert!(sways(&world).is_some());
        let before = world.get::<MeshRenderer>(e).expect("renderer").material.clone();
        // A failed write (the output folder is a file): the material is untouched.
        std::fs::write(dir.join("plants/blocked"), b"a file").expect("blocker");
        let err = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "entity": e.to_bits(), "out_dir": "plants/blocked" }),
        )
        .expect_err("cannot write");
        assert_eq!(code(&err), "plantdyn_cook_write");
        crate::contract::assert_listed(ADOPT, "plantdyn_cook_write");
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(e).expect("renderer").material
        ));
        // A failed rig (not a glTF), an unknown preset: untouched too.
        std::fs::write(dir.join("plants/notes.glb"), b"not a mesh").expect("write");
        let err = adopt(
            &mut world,
            &json!({ "mesh": "plants/notes.glb", "entity": e.to_bits() }),
        )
        .expect_err("bad");
        assert_eq!(code(&err), "foliage_not_a_plant");
        crate::contract::assert_listed(ADOPT, "foliage_not_a_plant");
        let err = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "entity": e.to_bits(), "preset": "baobab" }),
        )
        .expect_err("preset");
        assert_eq!(code(&err), "foliage_unknown_preset");
        crate::contract::assert_listed(ADOPT, "foliage_unknown_preset");
        assert!(Arc::ptr_eq(
            &before,
            &world.get::<MeshRenderer>(e).expect("renderer").material
        ));
        assert!(!dir.join("plants/shrub.plantdyn.ron").exists());
        // A good adopt writes both files, then drops the sway stage (the surface stays a graph).
        let out = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "entity": e.to_bits() }),
        )
        .expect("adopts");
        crate::contract::assert_result_named(ADOPT, &out);
        assert_eq!(out["source"], "plants/shrub.plantdyn.ron");
        assert_eq!(out["cooked"], "plants/shrub.plantdyn.bin");
        assert_eq!(out["sway"]["from"], "entity");
        assert_eq!(out["sway_dropped"], true);
        assert!(dir.join("plants/shrub.plantdyn.ron").is_file());
        assert!(dir.join("plants/shrub.plantdyn.bin").is_file());
        assert!(
            sways(&world).is_none(),
            "the sway stage is dropped once the model is written"
        );
        assert!(
            world
                .get::<MeshRenderer>(e)
                .expect("renderer")
                .material
                .surface_graph
                .is_some(),
            "the material is kept"
        );
        assert!(out["candidates"].as_array().is_some_and(|c| !c.is_empty()));
        // The written files read back through foliage.plant.
        let plant =
            crate::foliage_dynamics::plant(&mut world, &json!({ "asset": "plants/shrub.plantdyn.ron" }))
                .expect("reads");
        assert_eq!(plant["source"]["binding"], "auto_rig");
        assert_eq!(plant["cooked"], true);
        // Defaults: no entity and no sway match the default sway; a given preset is used.
        let out = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "preset": "dense_shrub", "out_dir": "dyn" }),
        )
        .expect("adopts");
        assert_eq!(out["preset"], "dense_shrub");
        assert_eq!(out["sway"]["from"], "default");
        assert_eq!(out["entity"], Value::Null);
        assert_eq!(out["sway_dropped"], false);
        assert_eq!(out["source"], "dyn/shrub.plantdyn.ron");
        let err = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "sway": { "stiffness": 5 } }),
        )
        .expect_err("range");
        assert_eq!(reason(&err), "out_of_range");
        let gone = world.spawn_empty().id();
        world.despawn(gone);
        let err = adopt(
            &mut world,
            &json!({ "mesh": "plants/shrub.gltf", "entity": gone.to_bits() }),
        )
        .expect_err("entity");
        assert_eq!(code(&err), "F0003");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
