// SPDX-License-Identifier: MPL-2.0
//! One-click conversion of mesh sources to virtual geometry (cooked meshlets, `.fmlt`).
//!
//! A mesh source opts into virtual geometry with `meshlets: true` in its glTF `.meta` settings
//! (`GltfImporterSettings::meshlets`), which `regia cook` turns into one `.fmlt` sub-asset per
//! primitive for the visibility-buffer path (`docs/specs/27` § 4.2 stage 3). This module writes
//! that flag for every eligible mesh of a selection (or the whole level) as one undo step, then
//! re-cooks the project in the background through the existing job service.
//!
//! A mesh is eligible when it is a glTF/GLB source that has been imported once (has a `.meta`),
//! has at least [`DEFAULT_TRIANGLE_THRESHOLD`] triangles, is not skinned, and does not already
//! ask for meshlets. Everything else is skipped with a reason in the result.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::agent_ext::EditorProject;
use crate::command::{CommandTouch, EditorCommand};
use crate::editor_jobs::WorkerJob;
use crate::selection::Selection;
use crate::viewport_agent::Handler;

/// Default triangle threshold below which a mesh is left in the classic forward path. This is a
/// starting point (as `DenseSceneSelect::DEFAULT` is), not a measured crossover: below it a mesh's
/// cluster hierarchy costs more to cook and cull than the few draws it saves. The command's
/// `threshold` parameter overrides it.
pub const DEFAULT_TRIANGLE_THRESHOLD: u64 = 10_000;

/// Why a mesh source is left out of the conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// A built-in primitive, not a glTF source.
    Builtin,
    /// Too few triangles for cluster LOD to help.
    BelowThreshold,
    /// A skinned mesh (the visibility path draws rigid opaque meshes).
    Skinned,
    /// The `.meta` already asks for meshlets.
    AlreadyConverted,
    /// The source has no `.meta` (it was never imported).
    NotImported,
    /// The glTF cannot be opened or read.
    Unreadable,
    /// The source has no triangles.
    Empty,
}

impl SkipReason {
    /// The protocol name (`builtin`, `below_threshold`, ...).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::BelowThreshold => "below_threshold",
            Self::Skinned => "skinned",
            Self::AlreadyConverted => "already_converted",
            Self::NotImported => "not_imported",
            Self::Unreadable => "unreadable",
            Self::Empty => "empty",
        }
    }
}

/// The triangle count and skin state of one glTF source.
struct MeshInfo {
    /// Total triangles over every primitive of every mesh.
    triangles: u64,
    /// Any node references a skin.
    skinned: bool,
}

/// Reads the triangle count and skin state of a glTF/GLB document without reading external buffers
/// or decoding images. Only `TRIANGLES` primitives are counted (matching `gltf_import`).
fn read_mesh_info(full: &Path) -> Result<MeshInfo, SkipReason> {
    let bytes = regia_agent::confined_fs::read(full).map_err(|_| SkipReason::Unreadable)?;
    let gltf = regia_asset_pipeline::parse_gltf_document(&bytes).map_err(|_| SkipReason::Unreadable)?;
    let document = &gltf.document;
    let mut triangles: u64 = 0;
    for mesh in document.meshes() {
        for primitive in mesh.primitives() {
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let count = match primitive.indices() {
                Some(indices) => (indices.count() / 3) as u64,
                None => primitive
                    .get(&gltf::Semantic::Positions)
                    .map_or(0, |accessor| (accessor.count() / 3) as u64),
            };
            triangles = triangles.checked_add(count).ok_or(SkipReason::Unreadable)?;
        }
    }
    if triangles == 0 {
        return Err(SkipReason::Empty);
    }
    let skinned = document.nodes().any(|node| node.skin().is_some());
    Ok(MeshInfo { triangles, skinned })
}

/// The existing `.meta` settings with `meshlets: true` merged in, as canonical RON text. Every
/// other field (and its order) is preserved.
fn merged_meshlet_settings(existing: Option<&str>) -> Result<String, String> {
    let mut object = regia_asset::import_rules::SettingsObject::parse(existing.unwrap_or("()"))
        .map_err(|e| e.to_string())?;
    let patch =
        regia_asset::import_rules::SettingsObject::parse("(meshlets: true)").map_err(|e| e.to_string())?;
    object.merge(&patch);
    Ok(object.to_ron())
}

/// One `.meta` rewrite, ready to apply and to revert.
struct MetaWrite {
    /// The source, project-relative (`assets/...`), for the result and the undo label.
    rel: String,
    /// The `.meta` absolute path.
    meta_path: PathBuf,
    /// The bytes before the write.
    old: Vec<u8>,
    /// The bytes the write puts in place.
    new: Vec<u8>,
}

/// The conversion as one reversible edit: every `.meta` write applies together, and undo writes
/// the old bytes back. The meshlet cook itself is derived data, so the re-cook is not part of the
/// undo entry (a re-cook rebuilds the clusters from whatever the `.meta` says now).
struct EnableVirtualGeometryCommand {
    /// The writes, in apply order.
    writes: Vec<MetaWrite>,
}

impl EditorCommand for EnableVirtualGeometryCommand {
    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (
            Vec::new(),
            self.writes.iter().map(|write| write.rel.clone()).collect(),
        )
    }

    fn apply(&mut self, _world: &mut World) {
        for write in &self.writes {
            if let Err(err) = crate::atomic_write::write_atomic(&write.meta_path, &write.new) {
                tracing::warn!(
                    target: "regia_editor",
                    path = %write.meta_path.display(),
                    "virtual geometry apply failed: {err}"
                );
            }
        }
    }

    fn revert(&mut self, _world: &mut World) {
        for write in self.writes.iter().rev() {
            if let Err(err) = crate::atomic_write::write_atomic(&write.meta_path, &write.old) {
                tracing::warn!(
                    target: "regia_editor",
                    path = %write.meta_path.display(),
                    "virtual geometry revert failed: {err}"
                );
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        // A `.meta` rewrite changes the project's asset files, not the open level.
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.writes
            .iter()
            .map(|write| CommandTouch::asset(write.rel.clone(), Some("settings.meshlets".into())))
            .collect()
    }

    fn description(&self) -> String {
        "Enable virtual geometry".into()
    }
}

/// A running background re-cook of the project after a conversion (an edit-world resource).
#[derive(Resource)]
pub struct VirtualGeometryCook {
    /// The worker job (`virtual_geometry:<n>`).
    pub job: WorkerJob<Result<regia_asset_pipeline::CookReport, String>>,
}

/// Whether a virtual-geometry background cook is currently running.
#[must_use]
pub fn is_cook_running(world: &World) -> bool {
    world.contains_resource::<VirtualGeometryCook>()
}

/// Polls the background re-cook: when the worker returns it finalizes the job (failing it on any
/// cook error, or invalidating the content index on success) and drops the resource. Runs from
/// the editor's job tick each frame.
pub fn tick(world: &mut World) {
    if !world
        .get_resource::<VirtualGeometryCook>()
        .is_some_and(|cook| cook.job.worker_done())
    {
        return;
    }
    let Some(mut cook) = world.remove_resource::<VirtualGeometryCook>() else {
        return;
    };
    let Some(outcome) = cook.job.take() else {
        world.insert_resource(cook);
        return;
    };
    let _span = tracing::info_span!("virtual_geometry_cook_complete").entered();
    match outcome {
        Ok(Ok(report)) if report.errors.is_empty() => {
            crate::content_index::invalidate(world);
            crate::asset_ops_agent::IMPORT_SETTINGS_WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let result = json!({
                "cooked": report.cooked,
                "skipped": report.skipped,
                "errors": [],
            });
            cook.job.end(world, Ok((result, false)));
        }
        Ok(Ok(report)) => {
            let summary = report
                .errors
                .iter()
                .map(|(path, err)| format!("{path}: {err}"))
                .collect::<Vec<_>>()
                .join("; ");
            cook.job
                .end(world, Err(("virtual_geometry_cook_failed", summary)));
        }
        Ok(Err(message)) | Err(message) => {
            cook.job
                .end(world, Err(("virtual_geometry_cook_failed", message)));
        }
    }
}

/// Starts the project re-cook as a background job after the `.meta` writes are in place.
fn start_background_cook(world: &mut World, root: &Path) -> Result<String, RpcError> {
    let root = root.to_path_buf();
    let job = WorkerJob::spawn(
        world,
        "virtual_geometry",
        "virtual_geometry",
        "cooking meshlets".to_string(),
        "regia-virtual-geometry",
        move |_cx| {
            let _span = tracing::info_span!("virtual_geometry_cook").entered();
            crate::asset_ops_agent::cook_for_job(&root)
        },
    )
    .map_err(|message| RpcError::internal(format!("cannot start the cook: {message}")))?;
    let id = job.id.clone();
    world.insert_resource(VirtualGeometryCook { job });
    Ok(id)
}

/// Collects the distinct mesh source paths of `entities` (deduplicated, in first-seen order). An
/// entity without a `MeshSource` is skipped; a built-in primitive stays (the classifier reports
/// it as `builtin`).
fn mesh_paths_of(world: &World, entities: &[Entity]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    for &entity in entities {
        let Some(source) = world.get::<regia_render::MeshSource>(entity) else {
            continue;
        };
        if !source.mesh.is_empty() && seen.insert(source.mesh.clone()) {
            paths.push(source.mesh.clone());
        }
    }
    paths
}

/// Classifies one resolved mesh source and, when eligible, builds its rewrite plan. `Ok` carries
/// the write and the triangle count for the result.
fn classify(
    root: &Path,
    full: &Path,
    rel: &str,
    threshold: u64,
) -> Result<(MetaWrite, u64), (String, SkipReason)> {
    if !full.is_file() {
        return Err((rel.to_string(), SkipReason::Unreadable));
    }
    let meta_path = regia_asset::meta_path_for(full);
    let meta_bytes =
        regia_agent::confined_fs::read(&meta_path).map_err(|_| (rel.to_string(), SkipReason::NotImported))?;
    let meta = regia_asset::MetaSidecar::from_ron(&meta_bytes)
        .map_err(|_| (rel.to_string(), SkipReason::Unreadable))?;
    if meta.importer != "gltf" {
        return Err((rel.to_string(), SkipReason::Unreadable));
    }
    if regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref()).meshlets {
        return Err((rel.to_string(), SkipReason::AlreadyConverted));
    }
    let info = read_mesh_info(full).map_err(|reason| (rel.to_string(), reason))?;
    if info.skinned {
        return Err((rel.to_string(), SkipReason::Skinned));
    }
    if info.triangles < threshold {
        return Err((rel.to_string(), SkipReason::BelowThreshold));
    }
    let settings = merged_meshlet_settings(meta.settings.as_deref())
        .map_err(|_| (rel.to_string(), SkipReason::Unreadable))?;
    let plan = crate::asset_ops_agent::plan_import_settings(root, rel, Some(settings.as_str()))
        .map_err(|_| (rel.to_string(), SkipReason::Unreadable))?;
    let write = MetaWrite {
        rel: plan.rel,
        meta_path: plan.meta_path,
        old: plan.old_meta,
        new: plan.new_meta,
    };
    Ok((write, info.triangles))
}

/// The agent method `editor.enable_virtual_geometry` (and the menu commands). With `dry_run` it
/// reports what the conversion would do without writing anything; otherwise it writes every
/// eligible `.meta` as one undo step and starts the background re-cook.
fn run(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("virtual_geometry_convert").entered();
    if !params.is_object() && !params.is_null() {
        return Err(RpcError::invalid_params(
            "parameters must be an object of named fields",
        ));
    }
    let dry_run = match params.get("dry_run") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(RpcError::invalid_params("`dry_run` must be a boolean")),
    };
    let all = match params.get("all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(RpcError::invalid_params("`all` must be a boolean")),
    };
    let threshold = match params.get("threshold") {
        None | Some(Value::Null) => DEFAULT_TRIANGLE_THRESHOLD,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| RpcError::invalid_params("`threshold` must be a non-negative integer"))?,
    };
    let root = project_root(world)?;

    if !dry_run {
        tick(world);
        if is_cook_running(world) {
            return Err(crate::asset_ops_agent::reasoned(
                "virtual_geometry_cook_running",
                "a virtual-geometry cook is already running; poll agent.job_status until it ends",
            ));
        }
    }

    let entities = if all {
        world
            .query::<(Entity, &regia_render::MeshSource)>()
            .iter(world)
            .map(|(entity, _)| entity)
            .collect::<Vec<_>>()
    } else {
        match params.get("entities") {
            None | Some(Value::Null) => world
                .get_resource::<Selection>()
                .map(|selection| selection.entities().to_vec())
                .unwrap_or_default(),
            Some(Value::Array(list)) => {
                let mut out = Vec::with_capacity(list.len());
                for item in list {
                    let bits = item
                        .as_u64()
                        .ok_or_else(|| RpcError::invalid_params("`entities` entries must be entity ids"))?;
                    out.push(crate::command::resolve_entity(world, bits).ok_or_else(|| {
                        RpcError::not_found(
                            format!("entity {bits} does not exist"),
                            "use scene.query_entities",
                        )
                    })?);
                }
                out
            }
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "`entities` must be an array of entity ids",
                ));
            }
        }
    };

    let mut converted: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    let mut writes: Vec<MetaWrite> = Vec::new();
    let mut seen_rel: BTreeSet<String> = BTreeSet::new();
    for mesh_path in mesh_paths_of(world, &entities) {
        if mesh_path.starts_with("builtin:") {
            skipped.push(json!({ "path": mesh_path, "reason": SkipReason::Builtin.as_str() }));
            continue;
        }
        let full = match crate::asset_ops_agent::assets_request_path(&root, "mesh", &mesh_path) {
            Ok(full) => full,
            Err(_) => {
                skipped.push(json!({ "path": mesh_path, "reason": SkipReason::Unreadable.as_str() }));
                continue;
            }
        };
        let rel = crate::content::slash_path(full.strip_prefix(&root).unwrap_or(&full));
        if !seen_rel.insert(rel.clone()) {
            continue;
        }
        match classify(&root, &full, &rel, threshold) {
            Ok((write, triangles)) => {
                converted.push(json!({ "path": write.rel, "triangles": triangles }));
                writes.push(write);
            }
            Err((path, reason)) => skipped.push(json!({ "path": path, "reason": reason.as_str() })),
        }
    }

    if dry_run {
        return Ok(json!({
            "converted": converted,
            "skipped": skipped,
            "dry_run": true,
            "threshold": threshold,
        }));
    }

    if writes.is_empty() {
        return Ok(json!({
            "converted": converted,
            "skipped": skipped,
            "dry_run": false,
            "threshold": threshold,
            "job": Value::Null,
        }));
    }

    for (written, write) in writes.iter().enumerate() {
        if let Err(err) = crate::atomic_write::write_atomic(&write.meta_path, &write.new) {
            for done in writes[..written].iter().rev() {
                if let Err(rollback_error) = crate::atomic_write::write_atomic(&done.meta_path, &done.old) {
                    tracing::warn!(
                        target: "regia_editor",
                        path = %done.meta_path.display(),
                        "virtual geometry rollback failed: {rollback_error}"
                    );
                }
            }
            return Err(RpcError::internal(format!(
                "cannot write {}: {err}",
                write.meta_path.display()
            )));
        }
    }
    let command = EnableVirtualGeometryCommand { writes };
    crate::undo_agent::push_discrete(world, Box::new(command));

    let job = start_background_cook(world, &root)?;
    Ok(json!({
        "converted": converted,
        "skipped": skipped,
        "dry_run": false,
        "threshold": threshold,
        "job": job,
    }))
}

/// Runs the method and formats a one-line summary for the menu toast.
fn invoke(world: &mut World, params: &Value) -> String {
    match run(world, params) {
        Ok(result) => {
            let converted = result["converted"].as_array().map_or(0, Vec::len);
            let skipped = result["skipped"].as_array().map_or(0, Vec::len);
            if result["dry_run"].as_bool() == Some(true) {
                format!("Virtual geometry: {converted} eligible, {skipped} skipped")
            } else if let Some(job) = result["job"].as_str() {
                format!("Enabled virtual geometry on {converted} mesh source(s); cooking ({job})")
            } else {
                format!("Virtual geometry: {converted} converted, {skipped} skipped")
            }
        }
        Err(error) => error.message,
    }
}

/// Object ▸ Enable Virtual Geometry: converts the selection's eligible meshes in one undo step and
/// starts the background cook. Answers the toast line.
pub fn object_menu(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    let enabled = crate::menus::action_enabled(world, &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY);
    if crate::agent_parity::action_enabled(
        ui,
        enabled,
        &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY,
        None,
    )
    .clicked()
    {
        return Some(invoke(world, &json!({})));
    }
    None
}

/// Tools ▸ Rendering ▸ Convert Scene to Virtual Geometry: converts every eligible mesh in the open
/// level (`all: true`) in one undo step and starts the background cook. Answers the toast line.
pub fn convert_scene_menu_item(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    let enabled =
        crate::menus::action_enabled(world, &crate::agent_parity::TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY);
    if crate::agent_parity::action_enabled(
        ui,
        enabled,
        &crate::agent_parity::TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY,
        None,
    )
    .clicked()
    {
        return Some(invoke(world, &json!({ "all": true })));
    }
    None
}

/// The project root, or a refusal when no project is open.
fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    world
        .get_resource::<EditorProject>()
        .and_then(|project| project.root.clone())
        .ok_or_else(|| RpcError::not_found("no project is open", "open a project first"))
}

/// The registered agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.enable_virtual_geometry",
            tool: "enable_virtual_geometry",
            description: "Enable virtual geometry (meshlets) for every eligible mesh of the selection (or of the whole level with all: true). A mesh is eligible when it is an imported glTF/GLB source with at least `threshold` triangles (default 10000), not skinned and not already converted. dry_run: true reports the eligible and skipped lists without writing. The `.meta` writes are one undo step; the meshlet cook runs in the background (job virtual_geometry:<n>). Refuses with `virtual_geometry_cook_running` while a cook runs; fails the job with `virtual_geometry_cook_failed` on cook errors. See book/agents/virtual-geometry.md.",
            params: &[
                ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "Entity ids to convert; defaults to the current selection.",
                },
                ParamSchema {
                    name: "all",
                    kind: "boolean",
                    required: false,
                    description: "Convert every mesh source in the level (overrides entities and selection).",
                },
                ParamSchema {
                    name: "dry_run",
                    kind: "boolean",
                    required: false,
                    description: "Report the eligible and skipped lists without writing anything.",
                },
                ParamSchema {
                    name: "threshold",
                    kind: "integer",
                    required: false,
                    description: "Minimum triangle count (default 10000).",
                },
            ],
            result: "{ converted: [{ path, triangles }], skipped: [{ path, reason }], dry_run, threshold, job }",
            mutating: true,
            permission: Permission::Assets,
        },
        run as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch project (pid + counter, never the source tree) with the project resource.
    fn project(label: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let mut world = World::new();
        world.insert_resource(EditorProject {
            root: Some(root.clone()),
        });
        (world, root)
    }

    /// Writes a `.meta` sidecar for `assets/<rel>` with the glTF importer.
    fn write_meta(root: &Path, rel: &str) {
        let meta = regia_asset::MetaSidecar::new("gltf", regia_asset::AssetId::new_random());
        let text = meta.to_ron_string().expect("meta ron");
        std::fs::write(root.join(format!("assets/{rel}.meta")), text).expect("meta write");
    }

    /// Writes an indexed triangle-list glTF (`assets/<rel>.gltf` + a `.bin`) with `triangles`
    /// triangles, optionally skinned (a node referencing a one-joint skin).
    fn write_mesh(root: &Path, rel: &str, triangles: usize, skinned: bool) {
        let mut positions: Vec<f32> = Vec::with_capacity(triangles * 9);
        let mut indices: Vec<u16> = Vec::with_capacity(triangles * 3);
        for i in 0..triangles {
            let x = (i * 3) as f32;
            positions.extend_from_slice(&[x, 0.0, 0.0, x + 1.0, 0.0, 0.0, x, 1.0, 0.0]);
            let base = (i * 3) as u16;
            indices.extend_from_slice(&[base, base + 1, base + 2]);
        }
        let mut bin: Vec<u8> = Vec::new();
        for position in &positions {
            bin.extend_from_slice(&position.to_le_bytes());
        }
        while !bin.len().is_multiple_of(4) {
            bin.push(0);
        }
        let indices_byte_offset = bin.len();
        for index in &indices {
            bin.extend_from_slice(&index.to_le_bytes());
        }
        let bin_name = format!("{rel}.bin");
        std::fs::write(root.join(format!("assets/{bin_name}")), &bin).expect("bin write");
        let positions_len = positions.len() * 4;
        let indices_len = indices.len() * 2;
        let mesh_node = if skinned {
            r#"{"mesh":0,"skin":0}"#
        } else {
            r#"{"mesh":0}"#
        };
        let nodes = if skinned {
            format!(r#"[{mesh_node},{{"name":"joint"}}]"#)
        } else {
            format!("[{mesh_node}]")
        };
        let scene_nodes = if skinned { "[0,1]" } else { "[0]" };
        let skins = if skinned {
            r#","skins":[{"joints":[1]}]"#
        } else {
            ""
        };
        let gltf = format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":{scene_nodes}}}],"nodes":{nodes},"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1}}]}}],"buffers":[{{"uri":"{bin_name}","byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{positions_len}}},{{"buffer":0,"byteOffset":{indices_byte_offset},"byteLength":{indices_len}}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":{},"type":"VEC3","min":[0,0,0],"max":[100,1,0]}},{{"bufferView":1,"componentType":5123,"count":{},"type":"SCALAR"}}]{skins}}}"#,
            bin.len(),
            positions.len() / 3,
            indices.len()
        );
        std::fs::write(root.join(format!("assets/{rel}.gltf")), gltf).expect("gltf write");
    }

    /// Spawns a mesh entity with the given source path.
    fn spawn_mesh(world: &mut World, path: &str) -> Entity {
        world.spawn(regia_render::MeshSource::new(path, "")).id()
    }

    #[test]
    fn merged_settings_keep_other_fields_and_set_meshlets() {
        let merged =
            merged_meshlet_settings(Some("(scale: 0.01, generate_lods: Some((count: 2)))")).expect("merge");
        let parsed = regia_asset_pipeline::GltfImporterSettings::from_meta_string(Some(merged.as_str()));
        assert!(parsed.meshlets, "meshlets is set");
        assert!((parsed.scale - 0.01).abs() < f32::EPSILON, "scale is kept");
        assert_eq!(parsed.generate_lods.map(|l| l.count), Some(2), "lods kept");
    }

    #[test]
    fn dry_run_lists_eligible_and_skipped() {
        let (mut world, root) = project("vgeo-dry-run");
        write_mesh(&root, "rock", 4, false);
        write_mesh(&root, "hero", 4, true);
        write_mesh(&root, "pebble", 1, false);
        write_meta(&root, "rock.gltf");
        write_meta(&root, "hero.gltf");
        write_meta(&root, "pebble.gltf");
        let rock = spawn_mesh(&mut world, "assets/rock.gltf");
        let hero = spawn_mesh(&mut world, "assets/hero.gltf");
        let pebble = spawn_mesh(&mut world, "assets/pebble.gltf");
        let cube = spawn_mesh(&mut world, "builtin:cube");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[rock, hero, pebble, cube]);

        let out = run(&mut world, &json!({ "dry_run": true, "threshold": 2 })).expect("dry run");
        assert_eq!(out["dry_run"], true);
        let converted = out["converted"].as_array().expect("converted");
        assert_eq!(converted.len(), 1, "only the large rigid mesh converts");
        assert_eq!(converted[0]["path"], "assets/rock.gltf");
        assert_eq!(converted[0]["triangles"], 4);
        let skipped = out["skipped"].as_array().expect("skipped");
        let reasons: Vec<&str> = skipped
            .iter()
            .map(|entry| entry["reason"].as_str().unwrap_or_default())
            .collect();
        assert!(reasons.contains(&"skinned"), "{reasons:?}");
        assert!(reasons.contains(&"below_threshold"), "{reasons:?}");
        assert!(reasons.contains(&"builtin"), "{reasons:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_registered_method_answers_a_dry_run_by_name() {
        let (mut world, root) = project("vgeo-method");
        write_mesh(&root, "rock", 4, false);
        write_meta(&root, "rock.gltf");
        spawn_mesh(&mut world, "assets/rock.gltf");
        let (schema, handler) = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.enable_virtual_geometry")
            .expect("the method is registered");
        assert!(schema.mutating, "the conversion writes .meta files");
        let out = handler(
            &mut world,
            &json!({ "all": true, "dry_run": true, "threshold": 2 }),
        )
        .expect("dry run through the handler");
        assert_eq!(out["dry_run"], true);
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 1, "{out}");
        let meta = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&meta).expect("meta parses");
        let settings = regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref());
        assert!(!settings.meshlets, "a dry run writes nothing");
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn conversion_is_one_undo_step_and_undo_restores() {
        let (mut world, root) = project("vgeo-convert");
        write_mesh(&root, "rock", 4, false);
        write_meta(&root, "rock.gltf");
        let rock = spawn_mesh(&mut world, "assets/rock.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[rock]);

        let out = run(&mut world, &json!({ "threshold": 2 })).expect("convert");
        assert_eq!(out["dry_run"], false);
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 1);
        assert!(out["job"].is_string(), "the cook runs in the background");

        // Wait for the background cook before undoing so it does not race on the `.meta` file.
        if let Some(mut cook) = world.remove_resource::<VirtualGeometryCook>() {
            cook.job.wait();
            world.insert_resource(cook);
        }
        tick(&mut world);

        // The .meta now asks for meshlets.
        let meta_bytes = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&meta_bytes).expect("meta parses");
        let settings = regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref());
        assert!(settings.meshlets, "meshlets: true is written");

        // One undo restores the old .meta bytes.
        assert!(crate::command::undo_world(&mut world), "undo");
        let restored = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&restored).expect("meta parses");
        let settings = regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref());
        assert!(!settings.meshlets, "undo restores the previous settings");

        // Redo re-applies it.
        assert!(crate::command::redo_world(&mut world), "redo");
        let redone = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&redone).expect("meta parses");
        let settings = regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref());
        assert!(settings.meshlets, "redo re-applies meshlets");

        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn already_converted_is_skipped() {
        let (mut world, root) = project("vgeo-skip");
        write_mesh(&root, "rock", 4, false);
        write_meta(&root, "rock.gltf");
        // Mark it already converted.
        let meta_bytes = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta");
        let mut meta = regia_asset::MetaSidecar::from_ron(&meta_bytes).expect("meta parses");
        meta.settings = Some("(meshlets: true)".to_string());
        std::fs::write(
            root.join("assets/rock.gltf.meta"),
            meta.to_ron_string().expect("ron"),
        )
        .expect("write");
        let rock = spawn_mesh(&mut world, "assets/rock.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[rock]);

        let out = run(&mut world, &json!({ "dry_run": true, "threshold": 2 })).expect("dry run");
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 0);
        let skipped = out["skipped"].as_array().expect("skipped");
        assert_eq!(skipped[0]["reason"], "already_converted");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn scene_conversion_restores_all_sources_in_one_clean_undo_step() {
        let (mut world, root) = project("vgeo-scene-undo");
        std::fs::write(root.join("Regia.toml"), "[project]\nname = \"vgeo\"\n").expect("manifest");
        let mut originals = Vec::new();
        for name in ["rock", "wall"] {
            write_mesh(&root, name, 4, false);
            write_meta(&root, &format!("{name}.gltf"));
            let path = root.join(format!("assets/{name}.gltf.meta"));
            originals.push((path.clone(), std::fs::read(path).expect("original meta")));
            spawn_mesh(&mut world, &format!("assets/{name}.gltf"));
        }
        world.init_resource::<crate::command::UndoStack>();
        world.init_resource::<Selection>();
        let params = json!({ "all": true, "threshold": 2, "dry_run": true });
        let preview = call_agent(&mut world, "editor.enable_virtual_geometry", params).expect("preview");
        assert_eq!(preview["converted"].as_array().map_or(0, Vec::len), 2);
        assert!(!is_cook_running(&world));
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        for (path, bytes) in &originals {
            assert_eq!(&std::fs::read(path).expect("preview meta"), bytes);
        }

        let result = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "all": true, "threshold": 2 }),
        )
        .expect("scene conversion with no selection");
        assert_eq!(result["converted"].as_array().map_or(0, Vec::len), 2);
        if let Some(mut cook) = world.remove_resource::<VirtualGeometryCook>() {
            cook.job.wait();
            world.insert_resource(cook);
        }
        tick(&mut world);
        let stack = world.resource::<crate::command::UndoStack>();
        assert_eq!(stack.undo_depth(), 1);
        assert!(!stack.is_dirty(), "asset settings do not dirty the level");
        assert!(crate::command::undo_world(&mut world));
        for (path, bytes) in &originals {
            assert_eq!(&std::fs::read(path).expect("undone meta"), bytes);
        }
        assert!(!crate::command::undo_world(&mut world));
        assert!(crate::command::redo_world(&mut world));
        for (path, _) in originals {
            let bytes = std::fs::read(path).expect("redone meta");
            let meta = regia_asset::MetaSidecar::from_ron(&bytes).expect("parse meta");
            assert!(
                regia_asset_pipeline::GltfImporterSettings::from_meta_string(meta.settings.as_deref())
                    .meshlets
            );
        }
        std::fs::remove_dir_all(root).expect("remove project");
    }

    #[test]
    fn later_write_failure_restores_earlier_sidecars_without_history_or_cook() {
        let (mut world, root) = project("vgeo-rollback");
        let mut originals = Vec::new();
        let mut entities = Vec::new();
        for name in ["rock", "wall"] {
            write_mesh(&root, name, 4, false);
            write_meta(&root, &format!("{name}.gltf"));
            let path = root.join(format!("assets/{name}.gltf.meta"));
            originals.push((path.clone(), std::fs::read(path).expect("original meta")));
            entities.push(spawn_mesh(&mut world, &format!("assets/{name}.gltf")).to_bits());
        }
        world.init_resource::<crate::command::UndoStack>();
        crate::atomic_write::set_locked_by_others(
            &root,
            std::collections::BTreeMap::from([("assets/wall.gltf.meta".into(), "other".into())]),
        );
        let result = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "entities": entities, "threshold": 2 }),
        );
        crate::atomic_write::set_locked_by_others(&root, Default::default());
        let error = result.expect_err("the second sidecar write is locked");
        assert!(error.message.contains("locked_by_other"), "{error:?}");
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        assert!(!is_cook_running(&world));
        for (path, bytes) in originals {
            assert_eq!(std::fs::read(path).expect("rolled back meta"), bytes);
        }
        std::fs::remove_dir_all(root).expect("remove project");
    }

    /// Dispatches a registered editor agent method through `AgentExtension`.
    fn call_agent(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let mut extension = world
            .get_resource::<regia_agent::extension::AgentExtension>()
            .cloned()
            .unwrap_or_default();
        for (schema, handler) in methods() {
            extension.register(schema, handler);
        }
        world.insert_resource(extension);
        let extension = world.resource::<regia_agent::extension::AgentExtension>().clone();
        let (_, handler) = extension
            .method(method)
            .unwrap_or_else(|| panic!("{method} is not registered"));
        handler(world, &params)
    }

    #[test]
    fn non_triangle_primitives_are_not_counted_as_triangles() {
        let (mut world, root) = project("vgeo-lines");
        // 6 vertices / 6 indices with mode = 1 (LINES) — zero triangles.
        let positions: [f32; 18] = [
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 3.0, 0.0, 0.0, 4.0, 0.0, 0.0, 5.0, 0.0, 0.0,
        ];
        let indices: [u16; 6] = [0, 1, 2, 3, 4, 5];
        let mut bin = Vec::new();
        for v in positions {
            bin.extend_from_slice(&v.to_le_bytes());
        }
        let idx_off = bin.len();
        for i in indices {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        std::fs::write(root.join("assets/lines.bin"), &bin).expect("bin");
        let gltf = format!(
            r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1,"mode":1}}]}}],"buffers":[{{"uri":"lines.bin","byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{}}},{{"buffer":0,"byteOffset":{idx_off},"byteLength":{}}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":6,"type":"VEC3","min":[0,0,0],"max":[5,0,0]}},{{"bufferView":1,"componentType":5123,"count":6,"type":"SCALAR"}}]}}"#,
            bin.len(),
            positions.len() * 4,
            indices.len() * 2,
        );
        std::fs::write(root.join("assets/lines.gltf"), gltf).expect("gltf");
        write_meta(&root, "lines.gltf");
        let entity = spawn_mesh(&mut world, "assets/lines.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[entity]);

        let out = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "dry_run": true, "threshold": 1 }),
        )
        .expect("dry run");
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 0, "{out}");
        assert_eq!(out["skipped"][0]["reason"], "empty", "{out}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn read_mesh_info_does_not_decode_external_images() {
        let (mut world, root) = project("vgeo-no-image-decode");
        // Valid 4-triangle mesh that references a missing external texture URI.
        // Classification must read the glTF document header without decoding images.
        write_mesh(&root, "textured", 4, false);
        let path = root.join("assets/textured.gltf");
        let text = std::fs::read_to_string(&path).expect("read gltf");
        let patched = text.replacen(
            r#""asset":{"version":"2.0"}"#,
            r#""asset":{"version":"2.0"},"images":[{"uri":"does_not_exist.png"}]"#,
            1,
        );
        std::fs::write(&path, patched).expect("patch gltf");
        write_meta(&root, "textured.gltf");
        let entity = spawn_mesh(&mut world, "assets/textured.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[entity]);

        let out = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "dry_run": true, "threshold": 2 }),
        )
        .expect("dry run");
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 1, "{out}");
        assert_eq!(out["converted"][0]["triangles"], 4, "{out}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_cook_is_refused_without_orphaning_running_job() {
        let (mut world, root) = project("vgeo-concurrent");
        write_mesh(&root, "rock", 4, false);
        write_meta(&root, "rock.gltf");
        let rock = spawn_mesh(&mut world, "assets/rock.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[rock]);

        let (release, gate) = std::sync::mpsc::channel::<()>();
        let job = WorkerJob::spawn(
            &mut world,
            "virtual_geometry",
            "virtual_geometry",
            "cooking meshlets".to_string(),
            "regia-vgeo-test",
            move |_cx| {
                let _ = gate.recv();
                Ok(regia_asset_pipeline::CookReport::default())
            },
        )
        .expect("spawn");
        let running_id = job.id.clone();
        world.insert_resource(VirtualGeometryCook { job });

        let err = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "threshold": 2 }),
        )
        .expect_err("must refuse while a cook runs");
        let reason = err
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_eq!(reason, "virtual_geometry_cook_running", "{err:?}");
        assert_eq!(
            world.resource::<VirtualGeometryCook>().job.id,
            running_id,
            "the running job resource must not be replaced"
        );
        // Menu items are also disabled while the cook runs.
        assert!(!crate::menus::action_enabled(
            &world,
            &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY
        ));
        assert!(!crate::menus::action_enabled(
            &world,
            &crate::agent_parity::TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY
        ));

        release.send(()).expect("release");
        if let Some(mut cook) = world.remove_resource::<VirtualGeometryCook>() {
            cook.job.wait();
            world.insert_resource(cook);
        }
        tick(&mut world);
        assert!(world.get_resource::<VirtualGeometryCook>().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_cook_fails_the_job_instead_of_reporting_done() {
        let mut world = World::new();
        let mut job = WorkerJob::spawn(
            &mut world,
            "virtual_geometry",
            "virtual_geometry",
            "cooking meshlets".to_string(),
            "regia-vgeo-fail-test",
            |_cx| Err("simulated cook failure".to_string()),
        )
        .expect("spawn");
        let id = job.id.clone();
        job.wait();
        world.insert_resource(VirtualGeometryCook { job });
        tick(&mut world);

        let handle = world
            .resource::<crate::editor_jobs::EditorJobs>()
            .get(&id)
            .expect("registered job");
        assert_eq!(
            handle.state(),
            regia_agent::jobs::JobState::Failed,
            "a failed cook must fail the job"
        );

        let mut job2 = WorkerJob::spawn(
            &mut world,
            "virtual_geometry",
            "virtual_geometry",
            "cooking meshlets".to_string(),
            "regia-vgeo-err-test",
            |_cx| {
                Ok(regia_asset_pipeline::CookReport {
                    cooked: 0,
                    skipped: 0,
                    errors: vec![("assets/bad.gltf".to_string(), "meshlet build failed".to_string())],
                    ..Default::default()
                })
            },
        )
        .expect("spawn");
        let id2 = job2.id.clone();
        job2.wait();
        world.insert_resource(VirtualGeometryCook { job: job2 });
        tick(&mut world);

        let handle2 = world
            .resource::<crate::editor_jobs::EditorJobs>()
            .get(&id2)
            .expect("registered job");
        assert_eq!(
            handle2.state(),
            regia_agent::jobs::JobState::Failed,
            "cook report with errors must fail the job"
        );
    }

    #[test]
    fn duplicate_paths_invalid_params_and_classification_order() {
        let (mut world, root) = project("vgeo-edge-cases");
        write_mesh(&root, "rock", 4, false);
        write_meta(&root, "rock.gltf");
        write_mesh(&root, "unimported", 1, false);
        write_mesh(&root, "done", 1, false);
        write_meta(&root, "done.gltf");
        let done_bytes = std::fs::read(root.join("assets/done.gltf.meta")).expect("meta");
        let mut done_meta = regia_asset::MetaSidecar::from_ron(&done_bytes).expect("parse");
        done_meta.settings = Some("(meshlets: true)".to_string());
        std::fs::write(
            root.join("assets/done.gltf.meta"),
            done_meta.to_ron_string().expect("ron"),
        )
        .expect("write");

        let a = spawn_mesh(&mut world, "assets/rock.gltf");
        let b = spawn_mesh(&mut world, "rock.gltf");
        let u = spawn_mesh(&mut world, "assets/unimported.gltf");
        let d = spawn_mesh(&mut world, "assets/done.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[a, b, u, d]);

        // Duplicate resolved paths collapse to one converted entry, and not_imported /
        // already_converted win over below_threshold.
        let out = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "dry_run": true, "threshold": 2 }),
        )
        .expect("dry run");
        assert_eq!(out["converted"].as_array().map_or(0, Vec::len), 1, "{out}");
        let skipped = out["skipped"].as_array().expect("skipped");
        let by_path: std::collections::BTreeMap<&str, &str> = skipped
            .iter()
            .map(|e| {
                (
                    e["path"].as_str().unwrap_or_default(),
                    e["reason"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            by_path.get("assets/unimported.gltf"),
            Some(&"not_imported"),
            "{out}"
        );
        assert_eq!(
            by_path.get("assets/done.gltf"),
            Some(&"already_converted"),
            "{out}"
        );

        // Invalid param types must be rejected instead of falling back silently.
        assert!(
            call_agent(
                &mut world,
                "editor.enable_virtual_geometry",
                json!({ "entities": "not-an-array" })
            )
            .is_err()
        );
        assert!(
            call_agent(
                &mut world,
                "editor.enable_virtual_geometry",
                json!({ "threshold": -5 })
            )
            .is_err()
        );
        assert!(
            call_agent(
                &mut world,
                "editor.enable_virtual_geometry",
                json!({ "dry_run": "yes" })
            )
            .is_err()
        );

        // threshold: 0 converts any non-empty mesh (must not silently revert to 10_000).
        let out_zero = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "entities": [a.to_bits()], "dry_run": true, "threshold": 0 }),
        )
        .expect("threshold 0");
        assert_eq!(out_zero["threshold"], 0, "{out_zero}");
        assert_eq!(
            out_zero["converted"].as_array().map_or(0, Vec::len),
            1,
            "{out_zero}"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn malformed_parameters_all_return_invalid_params() {
        let (mut world, root) = project("vgeo-invalid-parameters");
        let cases = [
            json!([]),
            json!("not-an-object"),
            json!(true),
            json!(5),
            json!({ "dry_run": "yes" }),
            json!({ "all": "yes" }),
            json!({ "entities": "not-an-array" }),
            json!({ "entities": ["not-an-id"] }),
            json!({ "threshold": -1 }),
            json!({ "threshold": 1.5 }),
        ];
        let expected = RpcError::invalid_params("").code;
        let outcomes: Vec<_> = cases
            .iter()
            .map(|params| {
                call_agent(&mut world, "editor.enable_virtual_geometry", params.clone())
                    .err()
                    .map(|error| error.code)
            })
            .collect();
        assert_eq!(outcomes, vec![Some(expected); cases.len()]);
        let defaults = call_agent(&mut world, "editor.enable_virtual_geometry", Value::Null)
            .expect("omitted parameter defaults");
        assert_eq!(defaults["threshold"], DEFAULT_TRIANGLE_THRESHOLD);
        assert!(!world.contains_resource::<VirtualGeometryCook>());
        std::fs::remove_dir_all(root).expect("remove project");
    }

    #[test]
    fn convert_cooks_real_fmlt_meshlet_sub_asset_and_undo_restores() {
        let (mut world, root) = project("vgeo-real-cook");
        std::fs::write(root.join("Regia.toml"), "[project]\nname = \"vgeo\"\n").expect("manifest");
        write_mesh(&root, "rock", 4, false);
        // Cook once first without meshlets so `.meta` is created by the real cooker and incremental
        // re-cook is proven to run when `meshlets: true` is added.
        let initial =
            regia_asset_pipeline::cook_project(regia_asset_pipeline::CookOptions::for_host(root.clone()))
                .expect("initial cook");
        assert!(initial.errors.is_empty(), "{:?}", initial.errors);
        let cache = regia_asset::cooked_cache_dir(&root, regia_asset_pipeline::host_platform());
        let manifest_before = regia_asset::AssetManifest::read_from_cache(&cache)
            .expect("manifest read")
            .expect("manifest present");
        assert!(
            manifest_before
                .entries
                .iter()
                .all(|e| e.type_path != regia_render::visbuffer::MESHLET_TYPE_PATH),
            "no meshlets before conversion"
        );
        let meta_before = std::fs::read(root.join("assets/rock.gltf.meta")).expect("meta before");

        let rock = spawn_mesh(&mut world, "assets/rock.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[rock]);

        let writes_before =
            crate::asset_ops_agent::IMPORT_SETTINGS_WRITES.load(std::sync::atomic::Ordering::Relaxed);
        let out = call_agent(
            &mut world,
            "editor.enable_virtual_geometry",
            json!({ "threshold": 2 }),
        )
        .expect("convert");
        let job_id = out["job"].as_str().expect("job id").to_string();

        // Wait for the background cook to finish BEFORE undoing (no file race) and pump `tick`.
        if let Some(mut cook) = world.remove_resource::<VirtualGeometryCook>() {
            cook.job.wait();
            world.insert_resource(cook);
        }
        tick(&mut world);

        let handle = world
            .resource::<crate::editor_jobs::EditorJobs>()
            .get(&job_id)
            .expect("job registered");
        assert_eq!(
            handle.state(),
            regia_agent::jobs::JobState::Done,
            "background cook finished cleanly"
        );
        assert!(
            crate::asset_ops_agent::IMPORT_SETTINGS_WRITES.load(std::sync::atomic::Ordering::Relaxed)
                > writes_before,
            "successful cook bumps IMPORT_SETTINGS_WRITES"
        );

        // Verify a real `.fmlt` meshlet sub-asset was cooked and decodes into valid clusters.
        let manifest_after = regia_asset::AssetManifest::read_from_cache(&cache)
            .expect("manifest read")
            .expect("manifest present");
        let meshlet_entry = manifest_after
            .entries
            .iter()
            .find(|e| e.type_path == regia_render::visbuffer::MESHLET_TYPE_PATH)
            .expect("a cooked meshlet sub-asset is in the manifest");
        let cooked_bytes = std::fs::read(cache.join(regia_asset::cooked_file_name(meshlet_entry.id)))
            .expect("cooked .fmlt file exists");
        let meshlet_mesh =
            regia_render::MeshletMesh::from_cooked_file(&cooked_bytes).expect("cooked .fmlt decodes");
        assert!(
            !meshlet_mesh.meshlets.is_empty(),
            "decoded meshlet mesh has clusters"
        );

        assert_eq!(meshlet_mesh.source_index_count, 12);
        assert_eq!(
            meshlet_mesh
                .meshlets
                .iter()
                .filter(|meshlet| meshlet.level == 0)
                .map(|meshlet| meshlet.triangle_count)
                .sum::<u32>(),
            4,
            "full-detail clusters preserve every source triangle"
        );

        // One undo restores the exact pre-conversion `.meta` bytes; redo re-applies `meshlets: true`.
        assert!(crate::command::undo_world(&mut world), "undo");
        let restored = std::fs::read(root.join("assets/rock.gltf.meta")).expect("restored meta");
        assert_eq!(restored, meta_before, "undo restores pre-conversion meta bytes");
        assert!(crate::command::redo_world(&mut world), "redo");
        let redone = std::fs::read(root.join("assets/rock.gltf.meta")).expect("redone meta");
        let redone_meta = regia_asset::MetaSidecar::from_ron(&redone).expect("parse redone");
        assert!(
            regia_asset_pipeline::GltfImporterSettings::from_meta_string(redone_meta.settings.as_deref())
                .meshlets
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn menu_items_respect_enabled_state() {
        let mut world = World::new();
        assert!(!crate::menus::action_enabled(
            &world,
            &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY
        ));
        assert!(!crate::menus::action_enabled(
            &world,
            &crate::agent_parity::TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY
        ));
        let root = regia_test_utils::unique_temp_dir("vgeo-menu-enabled");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        world.insert_resource(EditorProject {
            root: Some(root.clone()),
        });
        assert!(!crate::menus::action_enabled(
            &world,
            &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY
        ));
        assert!(crate::menus::action_enabled(
            &world,
            &crate::agent_parity::TOOLS_CONVERT_SCENE_VIRTUAL_GEOMETRY
        ));
        let entity = spawn_mesh(&mut world, "assets/rock.gltf");
        world
            .get_resource_or_insert_with(Selection::default)
            .select_only(&[entity]);
        assert!(crate::menus::action_enabled(
            &world,
            &crate::agent_parity::OBJECT_ENABLE_VIRTUAL_GEOMETRY
        ));

        // Draw both menu items headless to verify they do not trigger without clicks.
        let ctx = egui::Context::default();
        let raw = egui::RawInput::default();
        let mut out = ctx.run_ui(raw, |ui| {
            assert!(object_menu(ui, &mut world).is_none());
            assert!(convert_scene_menu_item(ui, &mut world).is_none());
        });
        out.textures_delta.clear();
        let _ = std::fs::remove_dir_all(root);
    }
}
