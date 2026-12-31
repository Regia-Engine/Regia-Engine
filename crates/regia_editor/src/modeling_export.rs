// SPDX-License-Identifier: MPL-2.0
//! The modeling document's agent surface and its export to a mesh asset (spec 127 § 10 and § 11,
//! `book/agents/polygon-modeling.md`).
//!
//! - `editor.model_new` opens a new document seeded from a primitive, a blockout group, a glTF
//!   asset or a scene entity's mesh (§ 5.9), optionally linked to the scene entity it edits.
//! - `editor.model_status` reports the open document.
//! - `editor.model_select` sets the selection by element lists or an edge ring (§ 5.4's walk).
//! - `editor.model_edit` runs one kernel op (§ 5, § 7) as one undo step.
//! - `editor.model_close` closes the document (refusing unsaved changes unless `discard`).
//! - `editor.model_export` writes the document as a GLB under `assets/` on a cancellable worker
//!   job (`model:<n>`, polled through `agent.job_status`): one primitive per material slot with
//!   the glTF material index equal to the slot, flat normals and UV0 when present
//!   (`regia_asset_pipeline::modeling_document::model_glb`), so re-opening the file as a "from
//!   asset" seed gives the document back in welded form (§ 10.4).
//!
//! The export snapshots the mesh when it starts, writes a temporary sibling on the worker and
//! publishes it with a no-replace hard link on the editor thread: an existing file is never
//! overwritten (`model_existing_file`, checked at the start and again at publication). The file
//! gets a `.meta` of import-settings defaults (§ 10.2). Writing the asset alone is not a document
//! edit and adds no undo entry; placing it (`replace_entity` swaps the linked entity's
//! `MeshSource`, `collider` adds a static triangle-mesh collider) is one undo step that leaves
//! the file in place (§ 10.3). An export of the document's current revision marks it saved: the
//! exported file is the document's file, which [`autosave`] keeps current (§ 6).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::modeling_document::{
    ModelSeed, ModelingDocumentFile, PrimitiveShape, check_export_path, model_glb_with_uv_channels,
    seed_from_gltf_with_uv_channels,
};
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_gen::edit::{self, Connectivity, DeleteSelection, EditMesh, NO_EDGE, UvProjection};
use regia_gen::{Axis, Plane};
use regia_render::MeshSource;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::atomic_write::{CheckedSaveError, DiskBase, save_checked};
use crate::command::{AddComponent, CommandGroup, EditorCommand, SpawnEntities, resolve_entity};
use crate::editor_jobs::WorkerJob;
use crate::modeling::{ModelSelection, ModelingDocument, ModelingError, SelectMode, codes};

/// The agent job kind and background-task id of a model export.
pub const EXPORT_JOB_KIND: &str = "model";

/// The folder an export without `out` lands in.
pub const DEFAULT_EXPORT_DIR: &str = "assets/models";

/// The importer the exported file's `.meta` names (the glTF importer's id).
pub const EXPORT_IMPORTER: &str = "gltf";

/// The name of the entity an export with `collider` and without `replace_entity` places.
pub const PLACED_ENTITY_NAME: &str = "Modeled mesh";

/// The book page every refusal points at.
const HINT: &str = "See book/agents/polygon-modeling.md";

/// What the worker returns: the triangle count it wrote, or why it stopped.
type ExportOutcome = Result<usize, String>;

/// A running export.
struct Pending {
    /// The document the export snapshot came from.
    document: u64,
    /// The document revision of the snapshot.
    revision: u64,
    /// The project-relative output path (`assets/….glb`).
    relative: String,
    /// The resolved output path.
    out: PathBuf,
    /// The temporary sibling the worker writes.
    temp: PathBuf,
    /// The snapshot (the collider is built from it).
    mesh: Arc<EditMesh>,
    /// Add a static triangle-mesh collider.
    collider: bool,
    /// The linked entity whose `MeshSource` swaps to the file (entity bits).
    replace: Option<u64>,
    job: WorkerJob<ExportOutcome>,
}

/// The export state: at most one export runs at a time.
#[derive(Resource, Default)]
struct ExportState {
    pending: Option<Pending>,
    /// The scene entity the open document edits: (document identity, entity bits).
    link: Option<(u64, u64)>,
    /// The files exports of each document created this session: (document identity, path, the file
    /// as this session last wrote it). Autosave writes only these.
    created: Vec<(u64, String, DiskBase)>,
}

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(regia_agent::protocol::INVALID_PARAMS, code, message, HINT)
}

fn from_modeling(err: ModelingError) -> RpcError {
    refused(err.code, err.message)
}

fn no_document() -> RpcError {
    refused(codes::NO_DOCUMENT, "no modeling document is open")
}

fn bad_selection(message: impl Into<String>) -> RpcError {
    refused(codes::BAD_SELECTION, message)
}

fn invalid(message: impl Into<String>) -> RpcError {
    refused(codes::INVALID_INPUT, message)
}

/// The scene entity the open document is linked to (`editor.model_new { entity }`), while it
/// exists.
#[must_use]
pub fn linked_entity(world: &World) -> Option<Entity> {
    let document = world.get_resource::<ModelingDocument>()?.identity();
    let (linked, bits) = world.get_resource::<ExportState>()?.link?;
    if linked == document {
        resolve_entity(world, bits)
    } else {
        None
    }
}

/// The open document's status (`editor.model_status`).
///
/// # Errors
///
/// `model_no_document` when no document is open.
pub fn status(world: &World) -> Result<Value, RpcError> {
    let doc = world.get_resource::<ModelingDocument>().ok_or_else(no_document)?;
    let mesh = doc.mesh();
    let materials: BTreeSet<u32> = mesh.materials.iter().copied().collect();
    Ok(json!({
        "doc": doc.identity(),
        "vertices": mesh.positions.len(),
        "triangles": mesh.triangles.len(),
        "materials": materials.into_iter().collect::<Vec<_>>(),
        "revision": doc.revision(),
        "dirty": doc.dirty(),
        "has_uvs": !mesh.uvs.is_empty(),
        "export": doc.export_path(),
        "exporting": running(world),
        "entity": linked_entity(world).map(Entity::to_bits),
    }))
}

/// What `editor.model_new` seeds the document from.
#[derive(Debug, Clone, PartialEq)]
pub enum NewSeed {
    /// A `regia_gen` primitive with its full extents (spec 127 § 5.9).
    Primitive(PrimitiveShape, [f32; 3]),
    /// A glTF or GLB file under the project, by its project-relative path.
    Asset(String),
    /// The baked surface of a blockout group, by group name (ADR-7809's evaluation).
    Blockout(String),
    /// The glTF or GLB file of an entity's `MeshSource`; the document is linked to the entity.
    Entity(Entity),
}

/// Opens a new modeling document from `seed` (`editor.model_new`), replacing the open one. A dirty
/// open document is kept unless `discard`. Opening a document is not a document edit: it adds no
/// undo entry, and the edits of the replaced document stop applying (their entries name it).
///
/// # Errors
///
/// As [`new_linked_document`].
pub fn new_document(world: &mut World, seed: &NewSeed, discard: bool) -> Result<Value, RpcError> {
    new_linked_document(world, seed, discard, None)
}

/// [`new_document`] linked to the scene entity `entity` (a [`NewSeed::Entity`] seed links to its
/// own entity): `editor.model_export { replace_entity }` swaps that entity's `MeshSource`.
///
/// # Errors
///
/// `model_job_busy` while an export runs; `model_invalid_input` for a dirty open document without
/// `discard`, a bad size, an asset that does not open, an entity without a glTF `MeshSource`, or
/// a blockout group that is missing or evaluates to nothing; `model_limit_reached` above the seed
/// limits; `model_skinned_refused` for a skinned or morphing asset; `path_outside_project` for an
/// asset path outside the project.
pub fn new_linked_document(
    world: &mut World,
    seed: &NewSeed,
    discard: bool,
    entity: Option<Entity>,
) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("regia_editor::modeling_export::new_document").entered();
    if let Some(job) = running(world) {
        return Err(refused(
            codes::JOB_BUSY,
            format!("wait for the export {job} before opening another document"),
        ));
    }
    if !discard
        && world
            .get_resource::<ModelingDocument>()
            .is_some_and(ModelingDocument::dirty)
    {
        return Err(invalid(
            "the open modeling document has unsaved changes; pass discard: true to replace it",
        ));
    }
    let mut link = entity;
    let document = match seed {
        NewSeed::Primitive(shape, size) => ModelingDocument::seed(*shape, *size).map_err(from_modeling)?,
        NewSeed::Asset(asset) => open_asset(world, "asset", asset)?,
        NewSeed::Entity(e) => {
            let mesh = world
                .get::<MeshSource>(*e)
                .map(|m| m.mesh.clone())
                .filter(|m| !m.is_empty() && !m.starts_with("builtin:"))
                .ok_or_else(|| invalid("the entity has no MeshSource with a glTF or GLB mesh file"))?;
            link = Some(*e);
            open_asset(world, "entity", &mesh)?
        }
        NewSeed::Blockout(group) => {
            let mesh =
                crate::blockout::group_mesh(world, group).map_err(|e| invalid(format!("{group}: {e}")))?;
            let edit = EditMesh {
                positions: mesh
                    .positions
                    .iter()
                    .map(|p| [p.x as f32, p.y as f32, p.z as f32])
                    .collect(),
                uvs: Vec::new(),
                triangles: mesh.triangles,
                materials: mesh.materials,
            };
            let file = ModelingDocumentFile::new(ModelSeed::Blockout { group: group.clone() }, None, edit);
            ModelingDocument::from_file(file).map_err(from_modeling)?
        }
    };
    crate::modeling::open_document(world, document);
    let doc = world.get_resource::<ModelingDocument>().ok_or_else(no_document)?;
    let identity = doc.identity();
    let result = json!({
        "doc": identity,
        "vertices": doc.mesh().positions.len(),
        "triangles": doc.mesh().triangles.len(),
    });
    world.get_resource_or_insert_with(ExportState::default).link = link.map(|e| (identity, e.to_bits()));
    Ok(result)
}

/// A document from the project glTF or GLB file `asset` (parameter `param` names it in errors).
fn open_asset(world: &World, param: &str, asset: &str) -> Result<ModelingDocument, RpcError> {
    let path = regia_agent::req_path::project_file(world, param, asset)?;
    let (file, extra_uvs) =
        seed_from_gltf_with_uv_channels(asset, &path).map_err(|e| from_modeling(e.into()))?;
    ModelingDocument::from_file_with_uv(file, extra_uvs).map_err(from_modeling)
}

/// Closes the open document (`editor.model_close`). Closing is not an edit: it adds no undo
/// entry, and the closed document's entries stop applying.
///
/// # Errors
///
/// `model_no_document`; `model_job_busy` while an export runs; `model_invalid_input` for a
/// document with unsaved changes without `discard`.
pub fn close(world: &mut World, discard: bool) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("regia_editor::modeling_export::close").entered();
    let doc = world.get_resource::<ModelingDocument>().ok_or_else(no_document)?;
    if let Some(job) = running(world) {
        return Err(refused(
            codes::JOB_BUSY,
            format!("wait for the export {job} before closing the document"),
        ));
    }
    if doc.dirty() && !discard {
        return Err(invalid(
            "the modeling document has unsaved changes; export it or pass discard: true",
        ));
    }
    crate::modeling::close_document(world);
    if let Some(mut state) = world.get_resource_mut::<ExportState>() {
        state.link = None;
    }
    Ok(json!({}))
}

/// The running export's job id, if any.
fn running(world: &World) -> Option<String> {
    world
        .get_resource::<ExportState>()
        .and_then(|s| s.pending.as_ref())
        .map(|p| p.job.id.clone())
}

/// Whether an export worker is currently running.
pub(crate) fn is_exporting(world: &World) -> bool {
    world
        .get_resource::<ExportState>()
        .is_some_and(|s| s.pending.is_some())
}

/// A default output path: a new file under [`DEFAULT_EXPORT_DIR`].
fn default_out() -> String {
    format!("{DEFAULT_EXPORT_DIR}/model-{}.glb", Guid::new_random())
}

/// What `editor.model_export` writes and places.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportOptions {
    /// A new project-relative `assets/….glb` path; `None` picks a new `assets/models/` file.
    pub out: Option<String>,
    /// Add a static triangle-mesh collider built from the exported mesh (spec 127 § 10.3).
    pub collider: bool,
    /// Swap the linked entity's `MeshSource` to the exported file (spec 127 § 10.3).
    pub replace_entity: bool,
}

/// Starts exporting the open document to `out` (`editor.model_export`; a new
/// `assets/models/model-<guid>.glb` when `None`) and returns the job id (`model:<n>`). The worker
/// writes from the mesh as it is now; the editor's job tick publishes the file and records the
/// path on the document when the worker ends.
///
/// # Errors
///
/// As [`export_with`].
pub fn export(world: &mut World, out: Option<&str>) -> Result<String, RpcError> {
    export_with(
        world,
        &ExportOptions {
            out: out.map(str::to_owned),
            ..ExportOptions::default()
        },
    )
}

/// Starts an export with [`ExportOptions`] and returns the job id (`model:<n>`).
///
/// # Errors
///
/// `model_no_document`; `model_job_busy` while another export runs; `model_invalid_input` for an
/// empty document, an `out` that is not a `.glb` path inside `assets/`, or `replace_entity`
/// without a linked entity; `path_outside_project` when `out` leads outside the project;
/// `model_existing_file` when a file is already there.
pub fn export_with(world: &mut World, options: &ExportOptions) -> Result<String, RpcError> {
    let _span = tracing::info_span!("regia_editor::modeling_export::export").entered();
    let doc = world.get_resource::<ModelingDocument>().ok_or_else(no_document)?;
    let (document, revision, mesh, uv_data): (u64, u64, Arc<EditMesh>, Arc<crate::uv_editor::ModelUvData>) =
        (doc.identity(), doc.revision(), doc.mesh_arc(), doc.uv_data_arc());
    if let Some(job) = running(world) {
        return Err(refused(
            codes::JOB_BUSY,
            format!("wait for the export {job} before starting another"),
        ));
    }
    if mesh.triangles.is_empty() {
        return Err(invalid("the document has no triangles to export"));
    }
    let replace = if options.replace_entity {
        let entity = linked_entity(world).ok_or_else(|| {
            invalid("replace_entity needs a document linked to a live entity (editor.model_new { entity })")
        })?;
        Some(entity.to_bits())
    } else {
        None
    };
    let relative = options.out.clone().unwrap_or_else(default_out);
    check_export_path(&relative).map_err(|e| invalid(e.to_string()))?;
    let path = regia_agent::req_path::project_path(world, "out", &relative)?;
    if path.exists() {
        return Err(refused(
            codes::EXISTING_FILE,
            format!("{relative} already exists; choose a new asset path"),
        ));
    }
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("model")
        .to_owned();
    let temp = path.with_file_name(format!(".model-export-{}.glb.tmp", Guid::new_random()));
    let root = regia_agent::req_path::project_root(world);
    regia_agent::req_path::check_derived(&root, "out", &path)?;
    regia_agent::req_path::check_derived(&root, "out", &temp)?;
    let worker_temp = temp.clone();
    let worker_mesh = Arc::clone(&mesh);
    let worker_uvs = Arc::clone(&uv_data);
    let job = WorkerJob::spawn(
        world,
        EXPORT_JOB_KIND,
        EXPORT_JOB_KIND,
        format!("Export {relative}"),
        "regia-model-export",
        move |cx| -> ExportOutcome {
            let _span = tracing::info_span!("regia_editor::modeling_export::worker").entered();
            if cx.cancelled() {
                return Err("cancelled".into());
            }
            cx.progress(Some(0.1), "Writing mesh");
            let bytes = model_glb_with_uv_channels(&name, &worker_mesh, &worker_uvs.extra_channels)
                .map_err(|e| e.to_string())?;
            if cx.cancelled() {
                return Err("cancelled".into());
            }
            regia_asset_pipeline::scene_export::write_glb(&worker_temp, &bytes).map_err(|e| e.to_string())?;
            cx.progress(Some(0.9), "Publishing");
            Ok(worker_mesh.triangles.len())
        },
    )
    .map_err(invalid)?;
    let id = job.id.clone();
    world.get_resource_or_insert_with(ExportState::default).pending = Some(Pending {
        document,
        revision,
        relative,
        out: path,
        temp,
        mesh,
        collider: options.collider,
        replace,
        job,
    });
    Ok(id)
}

/// The static triangle-mesh collider of `mesh`: every triangle kept, so cavities stay open.
fn trimesh_collider(mesh: &EditMesh) -> regia_physics::Collider {
    regia_physics::Collider {
        shape: regia_physics::ColliderShape::TriMesh {
            vertices: mesh.positions.iter().map(|&p| Vec3::from_array(p)).collect(),
            indices: mesh.triangles.clone(),
        },
        ..Default::default()
    }
}

/// The undo command that places the published file, built before publication so a refusal
/// leaves no file: `MeshSource` (and the collider) on the linked entity, or a new entity with
/// the mesh and its collider. `None` when the export places nothing.
fn placement(world: &World, pending: &Pending) -> Result<Option<(CommandGroup, Option<Guid>)>, String> {
    let mesh_source = |material: String| MeshSource::new(pending.relative.clone(), material);
    if let Some(bits) = pending.replace {
        let entity = resolve_entity(world, bits).ok_or("the linked entity was removed during the export")?;
        let material = world
            .get::<MeshSource>(entity)
            .map(|m| m.material.clone())
            .unwrap_or_default();
        let mut group = CommandGroup::new("Replace mesh with exported model");
        group.push(Box::new(
            AddComponent::capture(world, entity, "MeshSource", Box::new(mesh_source(material)))
                .map_err(|e| e.to_string())?,
        ));
        if pending.collider {
            group.push(Box::new(
                AddComponent::capture(
                    world,
                    entity,
                    "Collider",
                    Box::new(trimesh_collider(&pending.mesh)),
                )
                .map_err(|e| e.to_string())?,
            ));
        }
        return Ok(Some((group, None)));
    }
    if !pending.collider {
        return Ok(None);
    }
    let guid = Guid::new_random();
    let spawn = SpawnEntities::new_entity(world, guid, PLACED_ENTITY_NAME, Transform::default())
        .and_then(|cmd| cmd.with_component(world, &mesh_source(String::new())))
        .and_then(|cmd| cmd.with_component(world, &trimesh_collider(&pending.mesh)))
        .map_err(|e| e.to_string())?;
    let mut group = CommandGroup::new("Place exported model with collider");
    group.push(Box::new(spawn));
    Ok(Some((group, Some(guid))))
}

/// Publishes the worker's file: a no-replace hard link from the temporary sibling, the `.meta`,
/// then the placement as one undo step.
fn publish(world: &mut World, pending: &Pending, triangles: usize) -> Result<Value, (&'static str, String)> {
    let root = regia_agent::req_path::project_root(world);
    regia_agent::req_path::check_derived(&root, "out", &pending.out)
        .map_err(|e| (codes::INVALID_INPUT, e.message))?;
    let placement = placement(world, pending).map_err(|e| (codes::INVALID_INPUT, e))?;
    std::fs::hard_link(&pending.temp, &pending.out).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            (
                codes::EXISTING_FILE,
                format!(
                    "{} appeared during the export; choose a new asset path",
                    pending.relative
                ),
            )
        } else {
            (codes::INVALID_INPUT, format!("{}: {e}", pending.relative))
        }
    })?;
    // What autosave compares the file with: the worker's bytes.
    let written = DiskBase {
        path: pending.out.clone(),
        bytes: std::fs::read(&pending.temp).ok(),
    };
    // Import-settings defaults with a new id; a `.meta` already next to the path is kept (its id
    // may be referenced). The importer creates the same sidecar when this write fails.
    if let Err(e) = regia_asset_pipeline::AssetDatabase::load_or_create_meta(&pending.out, EXPORT_IMPORTER) {
        tracing::warn!(target: "regia_editor", "model export: {}: .meta not written: {e}", pending.relative);
    }
    let mut entity = Value::Null;
    if let Some((mut command, spawned)) = placement {
        command.apply_or_unwind(world);
        crate::undo_agent::push_discrete(world, Box::new(command));
        let placed = match spawned {
            Some(guid) => crate::hierarchy_ops::guid_entity(world, guid),
            None => pending.replace.and_then(|bits| resolve_entity(world, bits)),
        };
        entity = placed.map_or(Value::Null, |e| json!(e.to_bits()));
    }
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
        && doc.identity() == pending.document
    {
        doc.record_export(pending.relative.clone());
        if doc.revision() == pending.revision {
            doc.mark_saved();
        }
    }
    world
        .get_resource_or_insert_with(ExportState::default)
        .created
        .push((pending.document, pending.relative.clone(), written));
    Ok(json!({
        "out": pending.relative,
        "entity": entity,
        "triangles": triangles,
        "collider": pending.collider,
    }))
}

/// Polls the running export and ends it when its worker returns: publishes the file (or not, after
/// a cancel or a failure), ends the job and removes the temporary file. The editor's job tick runs
/// it every frame.
pub fn tick(world: &mut World) {
    let Some(mut pending) = world
        .get_resource_mut::<ExportState>()
        .and_then(|mut s| s.pending.take())
    else {
        return;
    };
    let _span = tracing::info_span!("regia_editor::modeling_export::tick").entered();
    pending
        .job
        .sync_row(world, "Model export", pending.job.context().fraction());
    let Some(outcome) = pending.job.take() else {
        world.get_resource_or_insert_with(ExportState::default).pending = Some(pending);
        return;
    };
    let result = if pending.job.context().cancelled() {
        Ok((json!({ "out": Value::Null }), true))
    } else {
        match outcome.and_then(|r| r) {
            Ok(triangles) => publish(world, &pending, triangles).map(|v| (v, false)),
            Err(e) => Err((codes::INVALID_INPUT, e)),
        }
    };
    pending.job.end(world, result);
    let _ = std::fs::remove_file(&pending.temp);
}

/// The Modeling tool strip's export row: the staged `editor.model_export` parameters and the
/// last start or refusal message shown under it.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelExportForm {
    /// The typed output path; empty picks a new `assets/models/` file.
    pub out: String,
    /// Add a triangle-mesh collider.
    pub collider: bool,
    /// Swap the linked entity's mesh.
    pub replace_entity: bool,
    /// The job id of the last started export, or the last refusal's message.
    pub message: Option<Result<String, String>>,
}

impl ModelExportForm {
    /// The [`ExportOptions`] the form describes.
    #[must_use]
    pub fn options(&self) -> ExportOptions {
        let out = self.out.trim();
        ExportOptions {
            out: (!out.is_empty()).then(|| out.to_owned()),
            collider: self.collider,
            replace_entity: self.replace_entity,
        }
    }
}

/// Starts the export the tool strip's [`ModelExportForm`] describes and records the job id or
/// the refusal on the form; returns the job id.
///
/// # Errors
///
/// As [`export_with`].
pub fn export_from_form(world: &mut World) -> Result<String, RpcError> {
    let options = world
        .get_resource_or_insert_with(ModelExportForm::default)
        .options();
    let result = export_with(world, &options);
    world.resource_mut::<ModelExportForm>().message = Some(match &result {
        Ok(job) => Ok(job.clone()),
        Err(e) => Err(e.message.clone()),
    });
    result
}

/// Waits for the running export's worker (tests and blocking callers); [`tick`] then ends it.
pub fn wait_for_worker(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<ExportState>()
        && let Some(pending) = &mut state.pending
    {
        pending.job.wait();
    }
}

/// The document autosave (spec 127 § 6): while the open document is dirty and its export path is
/// a file an export of this document created this session, rewrites that file from the current
/// mesh and marks the document saved. Before the first export, while an export runs, or for a
/// file the document did not create, it writes nothing. Returns the path written. The editor's
/// autosave tick calls it on its interval.
///
/// # Errors
///
/// `model_invalid_input` when the mesh does not encode, the file cannot be written, or it changed on
/// disk since this session wrote it (it is left alone; an export writes a new file).
pub fn autosave(world: &mut World) -> Result<Option<String>, RpcError> {
    let Some(doc) = world.get_resource::<ModelingDocument>() else {
        return Ok(None);
    };
    if !doc.dirty() || running(world).is_some() {
        return Ok(None);
    }
    let Some(target) = doc.export_path().map(str::to_owned) else {
        return Ok(None);
    };
    let identity = doc.identity();
    let created = |s: &ExportState| {
        // The newest export of the path: an earlier one describes a file it replaced.
        s.created
            .iter()
            .rposition(|(d, p, _)| *d == identity && *p == target)
    };
    let Some((index, base)) = world
        .get_resource::<ExportState>()
        .and_then(|s| created(s).map(|index| (index, s.created[index].2.clone())))
    else {
        return Ok(None);
    };
    let _span = tracing::info_span!("regia_editor::modeling_export::autosave").entered();
    let mesh = doc.mesh_arc();
    let uv_data = doc.uv_data_arc();
    let path = regia_agent::req_path::project_path(world, "out", &target)?;
    let root = regia_agent::req_path::project_root(world);
    regia_agent::req_path::check_derived(&root, "out", &path)?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("model")
        .to_owned();
    let bytes = model_glb_with_uv_channels(&name, &mesh, &uv_data.extra_channels)
        .map_err(|e| invalid(e.to_string()))?;
    let saved = save_checked(&path, Some(&base), Some(&bytes), false).map_err(|e| {
        invalid(match e {
            CheckedSaveError::Conflict { .. } => format!(
                "{target} changed on disk since the last export; autosave left it alone (export the model again \
                 to write a new file)"
            ),
            _ => format!("{target}: {e}"),
        })
    })?;
    if let Some(mut state) = world.get_resource_mut::<ExportState>()
        && let Some(entry) = state.created.get_mut(index)
    {
        entry.2 = saved.base;
    }
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
        && doc.identity() == identity
        && Arc::ptr_eq(&doc.mesh_arc(), &mesh)
    {
        doc.mark_saved();
    }
    Ok(Some(target))
}

// ---------------------------------------------------------------------------------------------
// Selection and edits

/// An `editor.model_select` request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectRequest {
    /// The selection mode.
    pub mode: SelectMode,
    /// Add to the selection instead of replacing it.
    pub add: bool,
    /// Vertex indices.
    pub vertices: Vec<u32>,
    /// Edges as vertex index pairs.
    pub edges: Vec<(u32, u32)>,
    /// Triangle indices.
    pub faces: Vec<u32>,
    /// An edge whose quad ring (spec 127 § 5.4's loop-cut walk) joins the edge selection.
    pub ring_of: Option<(u32, u32)>,
}

/// The canonical edge of each welded position pair (the viewport's edge list representative).
fn edge_representatives(mesh: &EditMesh, conn: &Connectivity) -> HashMap<(u32, u32), (u32, u32)> {
    crate::modeling::edge_list(mesh, conn)
        .into_iter()
        .map(|(a, b)| {
            let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
            ((wa.min(wb), wa.max(wb)), (a, b))
        })
        .collect()
}

/// The canonical form of edge `(a, b)`, or `None` when it is not an edge of the mesh.
fn canonical_edge(
    mesh: &EditMesh,
    conn: &Connectivity,
    reps: &HashMap<(u32, u32), (u32, u32)>,
    (a, b): (u32, u32),
) -> Option<(u32, u32)> {
    let n = mesh.positions.len();
    if a as usize >= n || b as usize >= n {
        return None;
    }
    let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
    reps.get(&(wa.min(wb), wa.max(wb))).copied()
}

/// The quad ring through the welded edge `(wa, wb)`: the half-edges the loop-cut walk crosses
/// (the hint first) in both directions until it closes or reaches a boundary or a triangle
/// face, and whether it stopped before closing.
fn ring_walk(conn: &Connectivity, wa: u32, wb: u32) -> Result<(Vec<u32>, bool), RpcError> {
    let start = conn
        .find_edge(wa, wb)
        .or_else(|| conn.find_edge(wb, wa))
        .ok_or_else(|| bad_selection("ring_of is not an edge of the mesh"))?;
    let twin = conn.opposite[start as usize];
    let mut ring = vec![start];
    let mut visited = BTreeSet::new();
    let mut stopped = false;
    for first in [start, twin] {
        if first == NO_EDGE {
            stopped = true;
            continue;
        }
        let mut h = first;
        loop {
            let face = conn.face_of[Connectivity::triangle(h) as usize];
            let Some(lp) = conn.faces.get(face as usize).filter(|l| l.len() == 4) else {
                stopped = true;
                break;
            };
            let Some(i) = lp.iter().position(|&x| x == h) else {
                return Err(bad_selection("ring_of lies inside a quad (its diagonal)"));
            };
            if !visited.insert(face) {
                stopped = true;
                break;
            }
            let across = lp[(i + 2) % 4];
            if across == twin || across == start {
                return Ok((ring, false));
            }
            ring.push(across);
            if visited.len() > edit::MAX_RING_FACES {
                return Err(refused(codes::LIMIT_REACHED, "the ring is too long"));
            }
            let back = conn.opposite[across as usize];
            if back == NO_EDGE {
                stopped = true;
                break;
            }
            h = back;
        }
    }
    Ok((ring, stopped))
}

/// The vertex index pair of half-edge `h`.
fn half_edge_vertices(mesh: &EditMesh, h: u32) -> Option<(u32, u32)> {
    let tri = mesh.triangles.get(Connectivity::triangle(h) as usize)?;
    let k = (h % 3) as usize;
    Some((tri[k], tri[(k + 1) % 3]))
}

/// Sets the selection (`editor.model_select`): replaces it (or adds to it with `add`) with the
/// listed elements and the ring of `ring_of`, and selects `mode`. Selecting is not an edit: it
/// adds no undo entry. Returns `{ mode, selected, stopped }`: the size of the mode's set and,
/// for `ring_of`, whether the walk stopped at a boundary or a triangle face.
///
/// # Errors
///
/// `model_no_document`; `model_bad_selection` for an index out of range, a pair that is not an
/// edge, or a `ring_of` that is not an edge or lies inside a quad.
pub fn select(world: &mut World, request: &SelectRequest) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("regia_editor::modeling_export::select").entered();
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(no_document)?;
    let mesh = doc.mesh_arc();
    let (v, t) = (mesh.positions.len() as u32, mesh.triangles.len() as u32);
    if let Some(bad) = request.vertices.iter().find(|&&i| i >= v) {
        return Err(bad_selection(format!("vertex {bad} is out of range (0..{v})")));
    }
    if let Some(bad) = request.faces.iter().find(|&&f| f >= t) {
        return Err(bad_selection(format!("face {bad} is out of range (0..{t})")));
    }
    let mut edges = BTreeSet::new();
    let mut stopped = Value::Null;
    if !request.edges.is_empty() || request.ring_of.is_some() {
        let conn = doc.connectivity().map_err(from_modeling)?;
        let reps = edge_representatives(&mesh, &conn);
        for &e in &request.edges {
            let edge = canonical_edge(&mesh, &conn, &reps, e)
                .ok_or_else(|| bad_selection(format!("[{}, {}] is not an edge of the mesh", e.0, e.1)))?;
            edges.insert(edge);
        }
        if let Some(hint) = request.ring_of {
            let (a, b) = canonical_edge(&mesh, &conn, &reps, hint)
                .ok_or_else(|| bad_selection("ring_of is not an edge of the mesh"))?;
            let (ring, end) = ring_walk(&conn, conn.welded[a as usize], conn.welded[b as usize])?;
            for h in ring {
                if let Some(pair) = half_edge_vertices(&mesh, h)
                    && let Some(edge) = canonical_edge(&mesh, &conn, &reps, pair)
                {
                    edges.insert(edge);
                }
            }
            stopped = Value::Bool(end);
        }
    }
    let selection = &mut doc.selection;
    if !request.add {
        selection.clear();
    }
    selection.mode = request.mode;
    selection.vertices.extend(request.vertices.iter().copied());
    selection.faces.extend(request.faces.iter().copied());
    selection.edges.extend(edges);
    Ok(json!({
        "mode": request.mode.id(),
        "selected": selection.len(),
        "stopped": stopped,
    }))
}

/// One `editor.model_edit` op (spec 127 § 5, § 7) with its parameters. Element lists left `None`
/// take the current selection (faces, edges or vertices; `transform` takes every vertex the
/// selection touches), except `uv_project`, where `None` projects the whole mesh.
#[derive(Debug, Clone, PartialEq)]
pub enum EditOp {
    /// Extrude faces by `offset`, or by `distance` along their summed normal.
    ExtrudeFaces {
        /// Triangles.
        faces: Option<Vec<u32>>,
        /// An explicit offset.
        offset: Option<[f32; 3]>,
        /// A distance along the faces' summed normal (used without `offset`).
        distance: Option<f32>,
        /// The side faces' slot (default: the source triangle's).
        material: Option<u32>,
    },
    /// Extrude boundary edges by `offset`.
    ExtrudeEdges {
        /// Edges.
        edges: Option<Vec<(u32, u32)>>,
        /// The offset.
        offset: [f32; 3],
        /// The new faces' slot.
        material: Option<u32>,
    },
    /// Bevel edges.
    BevelEdges {
        /// Edges.
        edges: Option<Vec<(u32, u32)>>,
        /// The bevel width, meters.
        width: f32,
        /// Segments, default 1.
        segments: u32,
        /// The bevel faces' slot.
        material: Option<u32>,
    },
    /// Insert `cuts` edge loops across the ring of `edge`.
    LoopCut {
        /// The hint edge.
        edge: (u32, u32),
        /// Where a single cut sits along each ring edge (default the midpoint).
        t: Option<f32>,
        /// The number of loops.
        cuts: u32,
    },
    /// Delete triangles.
    DeleteFaces {
        /// Triangles.
        faces: Option<Vec<u32>>,
    },
    /// Delete vertices with their triangles.
    DeleteVertices {
        /// Vertices.
        vertices: Option<Vec<u32>>,
    },
    /// Transform vertices by a row-major 4×4 matrix.
    Transform {
        /// Vertices.
        vertices: Option<Vec<u32>>,
        /// The matrix, row-major.
        matrix: [f32; 16],
    },
    /// Cut the mesh with a plane and cap the cut.
    PlaneCut {
        /// The kept side's plane.
        plane: Plane,
        /// The cap's slot.
        material: u32,
    },
    /// Keep the intersection with a convex set of half-spaces.
    ConvexIntersect {
        /// The planes.
        planes: Vec<Plane>,
        /// The caps' slot.
        material: u32,
    },
    /// Project UV0.
    UvProject {
        /// Triangles; `None` projects the whole mesh.
        faces: Option<Vec<u32>>,
        /// The projection.
        mode: UvProjection,
        /// UV units per meter.
        scale: f32,
        /// Added after scaling.
        offset: [f32; 2],
    },
}

impl EditOp {
    /// The op's id in `editor.model_edit { op }`.
    #[must_use]
    pub fn id(&self) -> &'static str {
        match self {
            Self::ExtrudeFaces { .. } => "extrude_faces",
            Self::ExtrudeEdges { .. } => "extrude_edges",
            Self::BevelEdges { .. } => "bevel_edges",
            Self::LoopCut { .. } => "loop_cut",
            Self::DeleteFaces { .. } => "delete_faces",
            Self::DeleteVertices { .. } => "delete_vertices",
            Self::Transform { .. } => "transform",
            Self::PlaneCut { .. } => "plane_cut",
            Self::ConvexIntersect { .. } => "convex_intersect",
            Self::UvProject { .. } => "uv_project",
        }
    }
}

/// The op ids of `editor.model_edit`, in spec order.
pub const EDIT_OPS: [&str; 10] = [
    "extrude_faces",
    "extrude_edges",
    "bevel_edges",
    "loop_cut",
    "delete_faces",
    "delete_vertices",
    "transform",
    "plane_cut",
    "convex_intersect",
    "uv_project",
];

fn nonempty<T>(list: Vec<T>, what: &str) -> Result<Vec<T>, RpcError> {
    if list.is_empty() {
        Err(bad_selection(format!(
            "no {what}: select some or pass them in the request"
        )))
    } else {
        Ok(list)
    }
}

fn faces_or_selection(
    faces: Option<&Vec<u32>>,
    selection: &ModelSelection,
    mesh: &EditMesh,
) -> Result<Vec<u32>, RpcError> {
    let faces = nonempty(
        faces
            .cloned()
            .unwrap_or_else(|| selection.faces.iter().copied().collect()),
        "faces",
    )?;
    let t = mesh.triangles.len() as u32;
    match faces.iter().find(|&&f| f >= t) {
        Some(bad) => Err(bad_selection(format!("face {bad} is out of range (0..{t})"))),
        None => Ok(faces),
    }
}

fn vertices_in_range(vertices: Vec<u32>, mesh: &EditMesh) -> Result<Vec<u32>, RpcError> {
    let v = mesh.positions.len() as u32;
    match vertices.iter().find(|&&i| i >= v) {
        Some(bad) => Err(bad_selection(format!("vertex {bad} is out of range (0..{v})"))),
        None => Ok(vertices),
    }
}

/// Runs one op on the open document as one undo step (`editor.model_edit`). Returns
/// `{ op, vertices, triangles, report }`: the new counts and, for `loop_cut`, `{ cut_edges,
/// stopped }` (else `null`). Ops that renumber the mesh (bevel, loop cut, delete, plane cut,
/// convex intersect) clear the selection.
///
/// # Errors
///
/// `model_no_document`; `model_bad_selection` for an empty or out-of-range element list or a
/// pair that is not an edge; the kernel's refusals (`model_invalid_input`,
/// `model_bevel_too_wide`, `model_cut_not_closed`, `model_limit_reached`).
pub fn edit_document(world: &mut World, op: &EditOp) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("regia_editor::modeling_export::edit", op = op.id()).entered();
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(no_document)?;
    let mesh = doc.mesh_arc();
    let selection = doc.selection.clone();
    let mut edges_of = |edges: Option<&Vec<(u32, u32)>>| -> Result<Vec<(u32, u32)>, RpcError> {
        let list = nonempty(
            edges
                .cloned()
                .unwrap_or_else(|| selection.edges.iter().copied().collect()),
            "edges",
        )?;
        let conn = doc.connectivity().map_err(from_modeling)?;
        let reps = edge_representatives(&mesh, &conn);
        list.into_iter()
            .map(|e| {
                canonical_edge(&mesh, &conn, &reps, e)
                    .ok_or_else(|| bad_selection(format!("[{}, {}] is not an edge of the mesh", e.0, e.1)))
            })
            .collect()
    };
    let gen_err = |e: regia_gen::GenError| from_modeling(e.into());
    let mut report = Value::Null;
    let mut keep_selection = false;
    let (label, after) = match op {
        EditOp::ExtrudeFaces {
            faces,
            offset,
            distance,
            material,
        } => {
            let faces = faces_or_selection(faces.as_ref(), &selection, &mesh)?;
            let offset = match (offset, distance) {
                (Some(o), _) => *o,
                (None, Some(d)) => {
                    crate::modeling::extrude_offset(&mesh, &faces, *d).map_err(from_modeling)?
                }
                (None, None) => return Err(invalid("extrude_faces needs offset or distance")),
            };
            keep_selection = true;
            (
                format!("extrude faces ×{}", faces.len()),
                edit::extrude_faces(&mesh, &faces, offset, *material).map_err(gen_err)?,
            )
        }
        EditOp::ExtrudeEdges {
            edges,
            offset,
            material,
        } => {
            let edges = edges_of(edges.as_ref())?;
            keep_selection = true;
            (
                format!("extrude edges ×{}", edges.len()),
                edit::extrude_edges(&mesh, &edges, *offset, *material).map_err(gen_err)?,
            )
        }
        EditOp::BevelEdges {
            edges,
            width,
            segments,
            material,
        } => {
            let edges = edges_of(edges.as_ref())?;
            (
                format!("bevel edges ×{}", edges.len()),
                edit::bevel_edges(&mesh, &edges, *width, *segments, *material).map_err(gen_err)?,
            )
        }
        EditOp::LoopCut { edge, t, cuts } => {
            let hint = edges_of(Some(&vec![*edge]))?[0];
            let (after, cut) = edit::loop_cut(&mesh, hint, *t, *cuts).map_err(gen_err)?;
            report = json!({ "cut_edges": cut.cut_edges, "stopped": cut.stopped });
            (format!("loop cut ×{cuts}"), after)
        }
        EditOp::DeleteFaces { faces } => {
            let faces = faces_or_selection(faces.as_ref(), &selection, &mesh)?;
            (
                format!("delete faces ×{}", faces.len()),
                edit::delete(&mesh, &DeleteSelection::Faces(faces)).map_err(gen_err)?,
            )
        }
        EditOp::DeleteVertices { vertices } => {
            let vertices = vertices_in_range(
                nonempty(
                    vertices
                        .clone()
                        .unwrap_or_else(|| selection.vertices.iter().copied().collect()),
                    "vertices",
                )?,
                &mesh,
            )?;
            (
                format!("delete vertices ×{}", vertices.len()),
                edit::delete(&mesh, &DeleteSelection::Vertices(vertices)).map_err(gen_err)?,
            )
        }
        EditOp::Transform { vertices, matrix } => {
            let vertices = vertices_in_range(
                nonempty(
                    vertices
                        .clone()
                        .unwrap_or_else(|| selection.touched_vertices(&mesh)),
                    "vertices",
                )?,
                &mesh,
            )?;
            keep_selection = true;
            (
                format!("transform ×{}", vertices.len()),
                edit::transform_selection(&mesh, &vertices, *matrix).map_err(gen_err)?,
            )
        }
        EditOp::PlaneCut { plane, material } => (
            "plane cut".to_owned(),
            edit::plane_cut(&mesh, *plane, *material).map_err(gen_err)?,
        ),
        EditOp::ConvexIntersect { planes, material } => {
            if planes.is_empty() {
                return Err(invalid("convex_intersect needs at least one plane"));
            }
            (
                format!("convex intersect ×{}", planes.len()),
                edit::convex_intersect(&mesh, planes, *material).map_err(gen_err)?,
            )
        }
        EditOp::UvProject {
            faces,
            mode,
            scale,
            offset,
        } => {
            let faces = match faces {
                Some(f) => Some(faces_or_selection(Some(f), &selection, &mesh)?),
                None => None,
            };
            keep_selection = true;
            (
                "uv project".to_owned(),
                edit::uv_project(&mesh, faces.as_deref(), *mode, *scale, *offset).map_err(gen_err)?,
            )
        }
    };
    let mut selection_after = selection;
    if !keep_selection {
        selection_after.clear();
    }
    let (vertices, triangles) = (after.positions.len(), after.triangles.len());
    crate::modeling::commit(world, label, after, selection_after);
    Ok(json!({
        "op": op.id(),
        "vertices": vertices,
        "triangles": triangles,
        "report": report,
    }))
}

// ---------------------------------------------------------------------------------------------
// Parameters

fn opt_str<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .ok_or_else(|| invalid(format!("{key} must be a string")))
        })
        .transpose()
}

fn opt_bool(p: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| invalid(format!("{key} must be a boolean")))
        })
        .transpose()
}

fn opt_f32(p: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_f64()
                .map(|x| x as f32)
                .ok_or_else(|| invalid(format!("{key} must be a number")))
        })
        .transpose()
}

fn opt_u32(p: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_u64()
                .and_then(|x| u32::try_from(x).ok())
                .ok_or_else(|| invalid(format!("{key} must be a non-negative integer")))
        })
        .transpose()
}

fn floats<const N: usize>(v: &Value, key: &str) -> Result<[f32; N], RpcError> {
    v.as_array()
        .filter(|a| a.len() == N)
        .and_then(|a| a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>())
        .map(|a| std::array::from_fn(|i| a[i] as f32))
        .ok_or_else(|| invalid(format!("{key} must be {N} numbers")))
}

fn opt_floats<const N: usize>(p: &Value, key: &str) -> Result<Option<[f32; N]>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| floats::<N>(v, key))
        .transpose()
}

fn opt_indices(p: &Value, key: &str) -> Result<Option<Vec<u32>>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_array()
                .and_then(|a| {
                    a.iter()
                        .map(|x| x.as_u64().and_then(|x| u32::try_from(x).ok()))
                        .collect::<Option<Vec<u32>>>()
                })
                .ok_or_else(|| invalid(format!("{key} must be a list of indices")))
        })
        .transpose()
}

fn edge_pair(v: &Value, key: &str) -> Result<(u32, u32), RpcError> {
    v.as_array()
        .filter(|a| a.len() == 2)
        .and_then(|a| {
            let i = |x: &Value| x.as_u64().and_then(|x| u32::try_from(x).ok());
            Some((i(&a[0])?, i(&a[1])?))
        })
        .ok_or_else(|| invalid(format!("{key} must be a pair of vertex indices")))
}

fn opt_edges(p: &Value, key: &str) -> Result<Option<Vec<(u32, u32)>>, RpcError> {
    p.get(key)
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_array()
                .ok_or_else(|| invalid(format!("{key} must be a list of vertex index pairs")))?
                .iter()
                .map(|e| edge_pair(e, key))
                .collect()
        })
        .transpose()
}

fn plane(v: &Value, key: &str) -> Result<Plane, RpcError> {
    let normal = v
        .get("normal")
        .ok_or_else(|| invalid(format!("{key} needs normal")))
        .and_then(|n| floats::<3>(n, "normal"))?;
    let offset = opt_f32(v, "offset")?.unwrap_or(0.0);
    Ok(Plane { normal, offset })
}

/// The seed of an `editor.model_new` request (the entity parameter resolved by the caller).
fn parse_seed(p: &Value, entity: Option<Entity>) -> Result<NewSeed, RpcError> {
    let seed = opt_str(p, "seed")?.ok_or_else(|| invalid("seed is required"))?;
    match seed {
        "from_asset" => {
            let asset = opt_str(p, "asset")?.ok_or_else(|| invalid("seed from_asset needs asset"))?;
            return Ok(NewSeed::Asset(asset.to_owned()));
        }
        "from_blockout" => {
            let group = opt_str(p, "group")?.ok_or_else(|| invalid("seed from_blockout needs group"))?;
            return Ok(NewSeed::Blockout(group.to_owned()));
        }
        "from_entity" => {
            return entity
                .map(NewSeed::Entity)
                .ok_or_else(|| invalid("seed from_entity needs entity"));
        }
        _ => {}
    }
    let shape = PrimitiveShape::from_name(seed).ok_or_else(|| {
        invalid(format!(
            "unknown seed `{seed}` (box, rounded_box, cylinder, annulus, tube, sweep_rounded_rect, from_blockout, from_asset or from_entity)"
        ))
    })?;
    let size = opt_floats::<3>(p, "size")?.unwrap_or([1.0; 3]);
    Ok(NewSeed::Primitive(shape, size))
}

/// The `editor.model_edit` op of a request.
fn parse_op(p: &Value) -> Result<EditOp, RpcError> {
    let op = opt_str(p, "op")?.ok_or_else(|| invalid("op is required"))?;
    let material = opt_u32(p, "material")?;
    Ok(match op {
        "extrude_faces" => EditOp::ExtrudeFaces {
            faces: opt_indices(p, "faces")?,
            offset: opt_floats::<3>(p, "offset")?,
            distance: opt_f32(p, "distance")?,
            material,
        },
        "extrude_edges" => EditOp::ExtrudeEdges {
            edges: opt_edges(p, "edges")?,
            offset: opt_floats::<3>(p, "offset")?.ok_or_else(|| invalid("extrude_edges needs offset"))?,
            material,
        },
        "bevel_edges" => EditOp::BevelEdges {
            edges: opt_edges(p, "edges")?,
            width: opt_f32(p, "width")?.ok_or_else(|| invalid("bevel_edges needs width"))?,
            segments: opt_u32(p, "segments")?.unwrap_or(1),
            material,
        },
        "loop_cut" => EditOp::LoopCut {
            edge: p
                .get("edge")
                .filter(|v| !v.is_null())
                .ok_or_else(|| invalid("loop_cut needs edge"))
                .and_then(|v| edge_pair(v, "edge"))?,
            t: opt_f32(p, "t")?,
            cuts: opt_u32(p, "cuts")?.unwrap_or(1),
        },
        "delete_faces" => EditOp::DeleteFaces {
            faces: opt_indices(p, "faces")?,
        },
        "delete_vertices" => EditOp::DeleteVertices {
            vertices: opt_indices(p, "vertices")?,
        },
        "transform" => {
            let matrix = match (opt_floats::<16>(p, "matrix")?, opt_floats::<3>(p, "translate")?) {
                (Some(m), _) => m,
                (None, Some([x, y, z])) => [
                    1.0, 0.0, 0.0, x, //
                    0.0, 1.0, 0.0, y, //
                    0.0, 0.0, 1.0, z, //
                    0.0, 0.0, 0.0, 1.0,
                ],
                (None, None) => return Err(invalid("transform needs matrix or translate")),
            };
            EditOp::Transform {
                vertices: opt_indices(p, "vertices")?,
                matrix,
            }
        }
        "plane_cut" => EditOp::PlaneCut {
            plane: plane(p, "plane_cut")?,
            material: material.unwrap_or(0),
        },
        "convex_intersect" => EditOp::ConvexIntersect {
            planes: p
                .get("planes")
                .and_then(Value::as_array)
                .ok_or_else(|| invalid("convex_intersect needs planes"))?
                .iter()
                .map(|v| plane(v, "planes"))
                .collect::<Result<_, _>>()?,
            material: material.unwrap_or(0),
        },
        "uv_project" => EditOp::UvProject {
            faces: opt_indices(p, "faces")?,
            mode: match opt_str(p, "mode")?.unwrap_or("box") {
                "box" => UvProjection::Box,
                "x" => UvProjection::Planar(Axis::X),
                "y" => UvProjection::Planar(Axis::Y),
                "z" => UvProjection::Planar(Axis::Z),
                other => return Err(invalid(format!("unknown uv mode `{other}` (box, x, y or z)"))),
            },
            scale: opt_f32(p, "scale")?.unwrap_or(1.0),
            offset: opt_floats::<2>(p, "uv_offset")?.unwrap_or([0.0, 0.0]),
        },
        other => {
            return Err(invalid(format!("unknown op `{other}` ({})", EDIT_OPS.join(", "))));
        }
    })
}

fn new_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let entity = match p.get("entity").filter(|v| !v.is_null()) {
        Some(_) => Some(crate::undo_agent::live_entity(world, p, "entity")?),
        None => None,
    };
    let seed = parse_seed(p, entity)?;
    let discard = opt_bool(p, "discard")?.unwrap_or(false);
    new_linked_document(world, &seed, discard, entity)
}

fn status_method(world: &mut World, _p: &Value) -> Result<Value, RpcError> {
    status(world)
}

fn select_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let mode = opt_str(p, "mode")?.ok_or_else(|| invalid("mode is required"))?;
    let mode = SelectMode::from_id(mode)
        .ok_or_else(|| invalid(format!("unknown mode `{mode}` (vertex, edge or face)")))?;
    let request = SelectRequest {
        mode,
        add: opt_bool(p, "add")?.unwrap_or(false),
        vertices: opt_indices(p, "vertices")?.unwrap_or_default(),
        edges: opt_edges(p, "edges")?.unwrap_or_default(),
        faces: opt_indices(p, "faces")?.unwrap_or_default(),
        ring_of: p
            .get("ring_of")
            .filter(|v| !v.is_null())
            .map(|v| edge_pair(v, "ring_of"))
            .transpose()?,
    };
    select(world, &request)
}

fn edit_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let op = parse_op(p)?;
    edit_document(world, &op)
}

fn close_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    close(world, opt_bool(p, "discard")?.unwrap_or(false))
}

fn export_method(world: &mut World, p: &Value) -> Result<Value, RpcError> {
    let options = ExportOptions {
        out: opt_str(p, "out")?.map(str::to_owned),
        collider: opt_bool(p, "collider")?.unwrap_or(false),
        replace_entity: opt_bool(p, "replace_entity")?.unwrap_or(false),
    };
    export_with(world, &options).map(|job| json!({ "job": job }))
}

/// The modeling agent contract and its dispatcher handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    const fn p(
        name: &'static str,
        kind: &'static str,
        required: bool,
        description: &'static str,
    ) -> ParamSchema {
        ParamSchema {
            name,
            kind,
            required,
            description,
        }
    }
    const NEW_FIELDS: &[ParamSchema] = &[
        p(
            "seed",
            "string",
            true,
            "box, rounded_box, cylinder, annulus, tube, sweep_rounded_rect, from_blockout, from_asset or from_entity",
        ),
        p(
            "size",
            "array",
            false,
            "Full X/Y/Z extents of a primitive, default 1 meter",
        ),
        p(
            "asset",
            "string",
            false,
            "Project-relative glTF or GLB path for from_asset",
        ),
        p("group", "string", false, "Blockout group name for from_blockout"),
        p(
            "entity",
            "integer",
            false,
            "Scene entity the document edits (replace_entity swaps its mesh); from_entity reads its mesh",
        ),
        p(
            "discard",
            "boolean",
            false,
            "Replace a document with unsaved changes, default false",
        ),
    ];
    const SELECT_FIELDS: &[ParamSchema] = &[
        p("mode", "string", true, "vertex, edge or face"),
        p(
            "add",
            "boolean",
            false,
            "Add to the selection instead of replacing it, default false",
        ),
        p("vertices", "array", false, "Vertex indices"),
        p("edges", "array", false, "Edges as [a, b] vertex index pairs"),
        p("faces", "array", false, "Triangle indices"),
        p(
            "ring_of",
            "array",
            false,
            "An edge [a, b]: its quad ring (the loop-cut walk) joins the edge selection",
        ),
    ];
    const EDIT_FIELDS: &[ParamSchema] = &[
        p(
            "op",
            "string",
            true,
            "extrude_faces, extrude_edges, bevel_edges, loop_cut, delete_faces, delete_vertices, transform, plane_cut, convex_intersect or uv_project",
        ),
        p(
            "faces",
            "array",
            false,
            "Triangle indices; default the selected faces (uv_project: the whole mesh)",
        ),
        p(
            "edges",
            "array",
            false,
            "Edges as [a, b] pairs; default the selected edges",
        ),
        p(
            "vertices",
            "array",
            false,
            "Vertex indices; default the selected vertices (transform: every vertex the selection touches)",
        ),
        p("edge", "array", false, "loop_cut: the hint edge [a, b]"),
        p(
            "offset",
            "array|number",
            false,
            "extrude_faces/extrude_edges: [x, y, z] offset; plane_cut: the plane offset (number)",
        ),
        p(
            "distance",
            "number",
            false,
            "extrude_faces: distance along the faces' summed normal",
        ),
        p("width", "number", false, "bevel_edges: width in meters"),
        p("segments", "integer", false, "bevel_edges: segments, default 1"),
        p(
            "t",
            "number",
            false,
            "loop_cut: position of a single cut along each ring edge, default 0.5",
        ),
        p("cuts", "integer", false, "loop_cut: number of loops, default 1"),
        p("matrix", "array", false, "transform: 16 numbers, row-major 4x4"),
        p("translate", "array", false, "transform: [x, y, z] translation"),
        p("normal", "array", false, "plane_cut: plane normal [x, y, z]"),
        p(
            "planes",
            "array",
            false,
            "convex_intersect: [{ normal, offset }] half-spaces kept",
        ),
        p(
            "material",
            "integer",
            false,
            "Material slot of new faces (extrude, bevel) or caps (plane_cut, convex_intersect, default 0)",
        ),
        p("mode", "string", false, "uv_project: box (default), x, y or z"),
        p(
            "scale",
            "number",
            false,
            "uv_project: UV units per meter, default 1",
        ),
        p(
            "uv_offset",
            "array",
            false,
            "uv_project: [u, v] added after scaling, default [0, 0]",
        ),
    ];
    const CLOSE_FIELDS: &[ParamSchema] = &[p(
        "discard",
        "boolean",
        false,
        "Close a document with unsaved changes, default false",
    )];
    const EXPORT_FIELDS: &[ParamSchema] = &[
        p(
            "out",
            "string",
            false,
            "New assets/ path ending in .glb; defaults to a new assets/models path",
        ),
        p(
            "collider",
            "boolean",
            false,
            "Add a static triangle-mesh collider, default false",
        ),
        p(
            "replace_entity",
            "boolean",
            false,
            "Swap the linked entity's MeshSource to the file in one undo step, default false",
        ),
    ];
    vec![
        (
            MethodSchema {
                name: "editor.model_new",
                tool: "model_new",
                description: "Open a new polygon-modeling document seeded from a primitive, a blockout group, a glTF asset or an entity's mesh, replacing the open one.",
                params: NEW_FIELDS,
                result: "{ doc, vertices, triangles }",
                mutating: true,
                permission: Permission::EditScene,
            },
            new_method,
        ),
        (
            MethodSchema {
                name: "editor.model_status",
                tool: "model_status",
                description: "Report the open polygon-modeling document: counts, material slots, revision, dirty flag, UVs, export path, a running export and the linked entity.",
                params: &[],
                result: "{ doc, vertices, triangles, materials, revision, dirty, has_uvs, export, exporting, entity }",
                mutating: false,
                permission: Permission::Read,
            },
            status_method,
        ),
        (
            MethodSchema {
                name: "editor.model_select",
                tool: "model_select",
                description: "Set the polygon-modeling selection from vertex, edge or face lists or an edge's quad ring.",
                params: SELECT_FIELDS,
                result: "{ mode, selected, stopped }",
                mutating: true,
                permission: Permission::EditScene,
            },
            select_method,
        ),
        (
            MethodSchema {
                name: "editor.model_edit",
                tool: "model_edit",
                description: "Run one polygon-modeling op (extrude, bevel, loop cut, delete, transform, plane cut, convex intersect, UV projection) on the open document as one undo step.",
                params: EDIT_FIELDS,
                result: "{ op, vertices, triangles, report }",
                mutating: true,
                permission: Permission::EditScene,
            },
            edit_method,
        ),
        (
            MethodSchema {
                name: "editor.model_close",
                tool: "model_close",
                description: "Close the open polygon-modeling document; refuses unsaved changes unless discard.",
                params: CLOSE_FIELDS,
                result: "{}",
                mutating: true,
                permission: Permission::EditScene,
            },
            close_method,
        ),
        (
            MethodSchema {
                name: "editor.model_export",
                tool: "model_export",
                description: "Export the open polygon-modeling document as a new GLB under assets/ (one primitive per material slot, flat normals, UV0) with a .meta on a cancellable job, optionally swapping the linked entity's mesh and adding a collider; poll agent.job_status.",
                params: EXPORT_FIELDS,
                result: "{ job }",
                mutating: true,
                permission: Permission::Assets,
            },
            export_method,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset_pipeline::modeling_document::ModelWeldedForm;

    fn app(root: &std::path::Path) -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        crate::agent_ext::install(app.world_mut());
        app.world_mut().insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        app
    }

    fn code(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn undo_depth(world: &World) -> usize {
        world
            .get_resource::<crate::command::UndoStack>()
            .map_or(0, crate::command::UndoStack::undo_depth)
    }

    fn job_result(world: &mut World, job: &str) -> Value {
        regia_agent::jobs::job_status(world, &json!({ "job": job }), &mut |_, _, _| {
            Err(RpcError::invalid_params("no nested calls"))
        })
        .expect("job status")
    }

    fn finish(world: &mut World) {
        wait_for_worker(world);
        tick(world);
    }

    /// FX-11 / P-232 (spec 127 § 10, § 10.4, § 11): `editor.model_new` seeds a document,
    /// `editor.model_export` writes it under `assets/` on a `model:<n>` job, the job ends `done`
    /// with `{ out, entity, triangles, collider }`, the document records the path, the file
    /// gets a `.meta`, and the published GLB re-opens through `editor.model_new { seed: from_asset }` to the same welded
    /// form. The export adds no undo entry.
    #[test]
    fn model_export_job_publishes_a_glb_that_reopens_in_welded_form() {
        let root = regia_test_utils::unique_temp_dir("model_export_round_trip");
        let mut app = app(&root);
        let world = app.world_mut();
        let new =
            new_method(world, &json!({ "seed": "rounded_box", "size": [1.0, 2.0, 0.5] })).expect("model_new");
        let triangles = new["triangles"].as_u64().expect("triangles");
        assert!(triangles > 0);
        let before = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
        let undo_before = undo_depth(world);

        let job = export_method(world, &json!({ "out": "assets/models/column.glb" })).expect("export");
        let job = job["job"].as_str().expect("job id").to_owned();
        assert!(job.starts_with("model:"), "{job}");
        assert_eq!(status(world).expect("status")["exporting"], json!(job));
        finish(world);
        let ended = job_result(world, &job);
        assert_eq!(ended["state"], "done", "{ended}");
        assert_eq!(ended["result"]["out"], "assets/models/column.glb");
        assert_eq!(ended["result"]["triangles"], json!(triangles));
        assert_eq!(ended["result"]["entity"], Value::Null);
        assert_eq!(ended["result"]["collider"], false);
        let st = status(world).expect("status");
        assert_eq!(st["export"], "assets/models/column.glb");
        assert_eq!(st["exporting"], Value::Null);
        assert_eq!(undo_depth(world), undo_before, "an export is not an undo step");
        let mut files: Vec<_> = std::fs::read_dir(root.join("assets/models"))
            .expect("folder")
            .map(|e| e.expect("entry").file_name())
            .collect();
        files.sort();
        assert_eq!(
            files,
            vec![
                std::ffi::OsString::from("column.glb"),
                std::ffi::OsString::from("column.glb.meta"),
            ],
            "the temporary file is gone and the asset has its .meta"
        );

        new_method(
            world,
            &json!({ "seed": "from_asset", "asset": "assets/models/column.glb" }),
        )
        .expect("reopen");
        let after = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
        assert_eq!(after, before, "the exported file reopens to the same welded form");
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 10.1, § 11): an existing file is refused with `model_existing_file` and
    /// left as it is; a second export while one runs is `model_job_busy`; a path outside
    /// `assets/` or not `.glb` is `model_invalid_input`; no document is `model_no_document`.
    #[test]
    fn model_export_refuses_existing_files_bad_paths_and_a_second_job() {
        let root = regia_test_utils::unique_temp_dir("model_export_refusals");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        std::fs::write(root.join("assets/kept.glb"), b"existing asset").expect("existing");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = export(world, None).expect_err("no document");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        new_method(world, &json!({ "seed": "box" })).expect("model_new");

        let err = export(world, Some("assets/kept.glb")).expect_err("existing");
        assert_eq!(code(&err), codes::EXISTING_FILE);
        assert_eq!(
            std::fs::read(root.join("assets/kept.glb")).expect("kept"),
            b"existing asset"
        );
        for bad in [
            "models/x.glb",
            "assets/x.gltf",
            "assets/../x.glb",
            "assets\\x.glb",
        ] {
            let err = export(world, Some(bad)).expect_err(bad);
            assert_eq!(code(&err), codes::INVALID_INPUT, "{bad}");
        }

        let first = export(world, None).expect("default path");
        let err = export(world, Some("assets/second.glb")).expect_err("busy");
        assert_eq!(code(&err), codes::JOB_BUSY);
        let err = new_method(world, &json!({ "seed": "box", "discard": true })).expect_err("busy");
        assert_eq!(code(&err), codes::JOB_BUSY);
        finish(world);
        assert_eq!(job_result(world, &first)["state"], "done");
        let out = status(world).expect("status")["export"]
            .as_str()
            .expect("recorded")
            .to_owned();
        assert!(
            out.starts_with("assets/models/model-") && out.ends_with(".glb"),
            "{out}"
        );
        assert!(root.join(&out).is_file());
        assert!(!root.join("assets/second.glb").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 9, § 11): a cancelled export ends `cancelled`, publishes nothing and
    /// removes its temporary file; the document's recorded export path is unchanged.
    #[test]
    fn model_export_cancel_publishes_nothing() {
        let root = regia_test_utils::unique_temp_dir("model_export_cancel");
        let mut app = app(&root);
        let world = app.world_mut();
        new_method(world, &json!({ "seed": "cylinder" })).expect("model_new");
        let job = export(world, Some("assets/cancelled.glb")).expect("export");
        // The worker has returned before the cancel: the end still honors a cancel asked before
        // publication.
        wait_for_worker(world);
        crate::editor_jobs::cancel_job(world, &json!({ "id": job })).expect("cancel");
        tick(world);
        assert_eq!(job_result(world, &job)["state"], "cancelled");
        assert!(!root.join("assets/cancelled.glb").exists());
        let leftovers = std::fs::read_dir(root.join("assets")).map_or(0, Iterator::count);
        assert_eq!(leftovers, 0, "no temporary file stays");
        assert_eq!(status(world).expect("status")["export"], Value::Null);
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 5.9, § 11): `editor.model_new` refuses to replace a dirty document
    /// unless `discard`, refuses unknown seeds and bad sizes with `model_invalid_input`, and
    /// `editor.model_status` without a document is `model_no_document`.
    #[test]
    fn model_new_and_status_refusals() {
        let root = regia_test_utils::unique_temp_dir("model_new_refusals");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = status_method(world, &json!({})).expect_err("no document");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        for bad in [
            json!({}),
            json!({ "seed": "teapot" }),
            json!({ "seed": "box", "size": [1.0, 0.0, 1.0] }),
            json!({ "seed": "box", "size": [1.0, 1.0] }),
            json!({ "seed": "from_asset" }),
        ] {
            let err = new_method(world, &bad).expect_err("refused");
            assert_eq!(code(&err), codes::INVALID_INPUT, "{bad}");
        }
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        let st = status(world).expect("status");
        assert_eq!(st["dirty"], false);
        assert_eq!(st["materials"], json!([0]));
        assert_eq!(st["has_uvs"], true);
        world.resource_mut::<ModelingDocument>().selection.faces = [0].into();
        crate::modeling::delete_selection(world).expect("an edit");
        assert_eq!(status(world).expect("status")["dirty"], true);
        let err = new_method(world, &json!({ "seed": "tube" })).expect_err("dirty");
        assert_eq!(code(&err), codes::INVALID_INPUT);
        new_method(world, &json!({ "seed": "tube", "discard": true })).expect("discard");
        assert_eq!(status(world).expect("status")["dirty"], false);
        let _ = std::fs::remove_dir_all(root);
    }

    fn export_and_finish(world: &mut World, params: Value) -> Value {
        let job = export_method(world, &params).expect("export");
        let job = job["job"].as_str().expect("job id").to_owned();
        finish(world);
        let ended = job_result(world, &job);
        assert_eq!(ended["state"], "done", "{ended}");
        ended["result"].clone()
    }

    fn spawn_mesh_entity(world: &mut World, mesh: &str, material: &str) -> Entity {
        world
            .spawn((
                regia_scene::prelude::EntityGuid(Guid::new_random()),
                Transform::default(),
                MeshSource::new(mesh, material),
            ))
            .id()
    }

    fn trimesh_triangles(world: &World, entity: Entity) -> Option<usize> {
        match &world.get::<regia_physics::Collider>(entity)?.shape {
            regia_physics::ColliderShape::TriMesh { indices, .. } => Some(indices.len()),
            _ => None,
        }
    }

    fn delete_one_face(world: &mut World) {
        world.resource_mut::<ModelingDocument>().selection.faces = [0].into();
        crate::modeling::delete_selection(world).expect("an edit");
    }

    /// FX-11 (spec 127 § 10.3): `editor.model_export { replace_entity, collider }` swaps the
    /// linked entity's `MeshSource` to the file (keeping its material) and adds a triangle-mesh
    /// collider of the document's triangles in one undo step; the undo restores the old mesh and
    /// removes the collider but leaves the file. Without a linked entity `replace_entity` is
    /// `model_invalid_input` and writes nothing.
    #[test]
    fn model_export_replace_entity_swaps_mesh_source_in_one_undo_step() {
        let root = regia_test_utils::unique_temp_dir("model_export_replace");
        let mut app = app(&root);
        let world = app.world_mut();
        let entity = spawn_mesh_entity(world, MeshSource::BUILTIN_CUBE, "materials/brick.mat");
        let new =
            new_method(world, &json!({ "seed": "box", "entity": entity.to_bits() })).expect("model_new");
        let triangles = new["triangles"].as_u64().expect("triangles") as usize;
        assert_eq!(status(world).expect("status")["entity"], json!(entity.to_bits()));
        let undo_before = undo_depth(world);

        let result = export_and_finish(
            world,
            json!({ "out": "assets/models/swap.glb", "replace_entity": true, "collider": true }),
        );
        assert_eq!(result["entity"], json!(entity.to_bits()));
        assert_eq!(result["collider"], true);
        let source = world.get::<MeshSource>(entity).expect("mesh source").clone();
        assert_eq!(source.mesh, "assets/models/swap.glb");
        assert_eq!(source.material, "materials/brick.mat");
        assert_eq!(trimesh_triangles(world, entity), Some(triangles));
        assert_eq!(
            undo_depth(world),
            undo_before + 1,
            "the placement is one undo step"
        );

        assert!(crate::command::undo_world(world));
        let source = world.get::<MeshSource>(entity).expect("mesh source");
        assert_eq!(source.mesh, MeshSource::BUILTIN_CUBE);
        assert!(world.get::<regia_physics::Collider>(entity).is_none());
        assert!(
            root.join("assets/models/swap.glb").is_file(),
            "undo leaves the file"
        );

        new_method(world, &json!({ "seed": "box", "discard": true })).expect("unlinked");
        assert_eq!(status(world).expect("status")["entity"], Value::Null);
        let err = export_method(
            world,
            &json!({ "out": "assets/models/none.glb", "replace_entity": true }),
        )
        .expect_err("no link");
        assert_eq!(code(&err), codes::INVALID_INPUT);
        assert!(!root.join("assets/models/none.glb").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 10.3): `collider` without `replace_entity` places a new entity with the
    /// file's `MeshSource` and a triangle-mesh collider of every document triangle, as one undo
    /// step whose undo removes the entity and keeps the file.
    #[test]
    fn model_export_collider_entity_has_document_triangles() {
        let root = regia_test_utils::unique_temp_dir("model_export_collider");
        let mut app = app(&root);
        let world = app.world_mut();
        let new = new_method(world, &json!({ "seed": "tube" })).expect("model_new");
        let triangles = new["triangles"].as_u64().expect("triangles") as usize;
        let undo_before = undo_depth(world);
        let result = export_and_finish(
            world,
            json!({ "out": "assets/models/pipe.glb", "collider": true }),
        );
        let entity = resolve_entity(world, result["entity"].as_u64().expect("entity")).expect("placed");
        assert_eq!(
            world.get::<MeshSource>(entity).map(|m| m.mesh.as_str()),
            Some("assets/models/pipe.glb")
        );
        assert_eq!(trimesh_triangles(world, entity), Some(triangles));
        assert_eq!(undo_depth(world), undo_before + 1);
        assert!(crate::command::undo_world(world));
        assert!(resolve_entity(world, result["entity"].as_u64().expect("entity")).is_none());
        assert!(root.join("assets/models/pipe.glb").is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 6, § 10.2): an export writes the asset's `.meta` (glTF importer
    /// defaults) and, when the document did not change while it ran, marks the document saved.
    #[test]
    fn model_export_writes_a_meta_sidecar_and_marks_the_document_saved() {
        let root = regia_test_utils::unique_temp_dir("model_export_meta");
        let mut app = app(&root);
        let world = app.world_mut();
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        delete_one_face(world);
        assert_eq!(status(world).expect("status")["dirty"], true);
        export_and_finish(world, json!({ "out": "assets/models/saved.glb" }));
        assert_eq!(status(world).expect("status")["dirty"], false);
        let meta = std::fs::read_to_string(root.join("assets/models/saved.glb.meta")).expect("meta");
        assert!(meta.contains(EXPORT_IMPORTER), "{meta}");

        // An edit while the export runs keeps the document dirty: the file holds the snapshot.
        let job = export(world, Some("assets/models/snapshot.glb")).expect("export");
        delete_one_face(world);
        finish(world);
        assert_eq!(job_result(world, &job)["state"], "done");
        assert_eq!(status(world).expect("status")["dirty"], true);
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 6): autosave rewrites only a file this document's export created this
    /// session, only while the document is dirty, and the rewritten file reopens to the current
    /// welded form; a recorded path the document did not create is left untouched.
    #[test]
    fn model_autosave_writes_only_this_documents_export() {
        let root = regia_test_utils::unique_temp_dir("model_autosave");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        std::fs::write(root.join("assets/kept.glb"), b"someone else's asset").expect("kept");
        let mut app = app(&root);
        let world = app.world_mut();
        assert_eq!(autosave(world).expect("no document"), None);
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        delete_one_face(world);
        assert_eq!(autosave(world).expect("no export yet"), None);

        export_and_finish(world, json!({ "out": "assets/models/auto.glb" }));
        assert_eq!(autosave(world).expect("clean"), None);
        delete_one_face(world);
        assert_eq!(
            autosave(world).expect("autosave").as_deref(),
            Some("assets/models/auto.glb")
        );
        assert_eq!(status(world).expect("status")["dirty"], false);
        let current = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());

        new_method(world, &json!({ "seed": "box" })).expect("second document");
        world
            .resource_mut::<ModelingDocument>()
            .record_export("assets/kept.glb".into());
        delete_one_face(world);
        assert_eq!(autosave(world).expect("not created here"), None);
        assert_eq!(
            std::fs::read(root.join("assets/kept.glb")).expect("kept"),
            b"someone else's asset"
        );

        new_method(
            world,
            &json!({ "seed": "from_asset", "asset": "assets/models/auto.glb", "discard": true }),
        )
        .expect("reopen");
        let reopened = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
        assert_eq!(reopened, current, "autosave wrote the current mesh");
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 6, § 11): `editor.model_close` refuses without a document, while an
    /// export runs, and with unsaved changes unless `discard`; closing adds no undo entry.
    #[test]
    fn model_close_refuses_dirty_unless_discard() {
        let root = regia_test_utils::unique_temp_dir("model_close");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = close_method(world, &json!({})).expect_err("no document");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        close_method(world, &json!({})).expect("clean close");
        assert_eq!(code(&status(world).expect_err("closed")), codes::NO_DOCUMENT);

        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        delete_one_face(world);
        let undo_before = undo_depth(world);
        let err = close_method(world, &json!({})).expect_err("dirty");
        assert_eq!(code(&err), codes::INVALID_INPUT);
        let job = export(world, Some("assets/models/busy.glb")).expect("export");
        let err = close_method(world, &json!({ "discard": true })).expect_err("busy");
        assert_eq!(code(&err), codes::JOB_BUSY);
        finish(world);
        assert_eq!(job_result(world, &job)["state"], "done");
        delete_one_face(world);
        let undo_before_close = undo_depth(world);
        close_method(world, &json!({ "discard": true })).expect("discard");
        assert_eq!(
            undo_depth(world),
            undo_before_close,
            "closing is not an undo step"
        );
        assert!(undo_before_close > undo_before);
        assert!(world.get_resource::<ModelingDocument>().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The first edge of the open document whose ring closes, with the ring's size.
    fn closed_ring_edge(world: &mut World) -> ((u32, u32), u64) {
        let edges = {
            let mut doc = world.resource_mut::<ModelingDocument>();
            let mesh = doc.mesh_arc();
            let conn = doc.connectivity().expect("connectivity");
            crate::modeling::edge_list(&mesh, &conn)
        };
        for (a, b) in edges {
            if let Ok(r) = select_method(world, &json!({ "mode": "edge", "ring_of": [a, b] }))
                && r["stopped"] == false
            {
                return ((a, b), r["selected"].as_u64().expect("count"));
            }
        }
        panic!("the box has a closed ring");
    }

    /// FX-11 (spec 127 § 4, § 5.4, § 11): `editor.model_select` replaces or adds to the
    /// selection, refuses out-of-range indices and non-edges with `model_bad_selection`, refuses
    /// a quad diagonal as a ring hint, walks an edge ring that crosses the same edges the loop
    /// cut cuts, and adds no undo entry.
    #[test]
    fn model_select_validates_and_walks_rings() {
        let root = regia_test_utils::unique_temp_dir("model_select");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = select_method(world, &json!({ "mode": "face" })).expect_err("no document");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        let undo_before = undo_depth(world);
        let r = select_method(world, &json!({ "mode": "face", "faces": [0, 1] })).expect("faces");
        assert_eq!(r["selected"], 2);
        assert_eq!(r["stopped"], Value::Null);
        let r = select_method(world, &json!({ "mode": "face", "faces": [2], "add": true })).expect("add");
        assert_eq!(r["selected"], 3);
        let r = select_method(world, &json!({ "mode": "face", "faces": [2] })).expect("replace");
        assert_eq!(r["selected"], 1);
        let (v, t) = {
            let doc = world.resource::<ModelingDocument>();
            (
                doc.mesh().positions.len() as u32,
                doc.mesh().triangles.len() as u32,
            )
        };
        for bad in [
            json!({ "mode": "vertex", "vertices": [v] }),
            json!({ "mode": "face", "faces": [t] }),
            json!({ "mode": "edge", "edges": [[0, 0]] }),
            json!({ "mode": "edge", "edges": [[0, v]] }),
        ] {
            let err = select_method(world, &bad).expect_err("bad");
            assert_eq!(code(&err), codes::BAD_SELECTION, "{bad}");
        }
        let err = select_method(world, &json!({ "mode": "corner" })).expect_err("mode");
        assert_eq!(code(&err), codes::INVALID_INPUT);
        assert_eq!(
            world.resource::<ModelingDocument>().selection.faces,
            [2].into(),
            "a refused request leaves the selection"
        );

        let (edge, ring) = closed_ring_edge(world);
        assert!(ring >= 4, "{ring}");
        assert_eq!(world.resource::<ModelingDocument>().selection.faces.len(), 0);
        let report =
            edit_method(world, &json!({ "op": "loop_cut", "edge": [edge.0, edge.1] })).expect("loop cut");
        assert_eq!(report["report"]["cut_edges"], json!(ring), "{report}");
        assert_eq!(report["report"]["stopped"], false);
        assert_eq!(
            undo_depth(world),
            undo_before + 1,
            "only the loop cut is an undo step"
        );

        // A diagonal of a quad (an edge with a ring that is refused or not an edge of a quad
        // loop) is refused as a ring hint.
        new_method(world, &json!({ "seed": "box", "discard": true })).expect("fresh box");
        let diagonal = {
            let mut doc = world.resource_mut::<ModelingDocument>();
            let mesh = doc.mesh_arc();
            let conn = doc.connectivity().expect("connectivity");
            crate::modeling::edge_list(&mesh, &conn)
                .into_iter()
                .find(|&(a, b)| {
                    let h = conn
                        .find_edge(conn.welded[a as usize], conn.welded[b as usize])
                        .or_else(|| conn.find_edge(conn.welded[b as usize], conn.welded[a as usize]))
                        .expect("edge");
                    let face = conn.face_of[Connectivity::triangle(h) as usize] as usize;
                    conn.faces[face].len() == 4 && !conn.faces[face].contains(&h)
                })
        };
        let (a, b) = diagonal.expect("a box quad has a diagonal");
        let err = select_method(world, &json!({ "mode": "edge", "ring_of": [a, b] })).expect_err("diagonal");
        assert_eq!(code(&err), codes::BAD_SELECTION);
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 5, § 7, § 11): every `editor.model_edit` op that succeeds is one undo
    /// step whose undo restores the mesh; a refused op adds none; element lists default to the
    /// selection, and an empty one is `model_bad_selection`.
    #[test]
    fn model_edit_ops_are_one_undo_step_each() {
        let root = regia_test_utils::unique_temp_dir("model_edit_ops");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = edit_method(world, &json!({ "op": "delete_faces", "faces": [0] })).expect_err("no doc");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        let ops = [
            json!({ "op": "extrude_faces", "faces": [0], "distance": 0.25 }),
            json!({ "op": "extrude_faces", "faces": [0], "offset": [0.0, 0.5, 0.0], "material": 1 }),
            json!({ "op": "delete_faces", "faces": [0] }),
            json!({ "op": "delete_vertices", "vertices": [0] }),
            json!({ "op": "transform", "vertices": [0], "translate": [0.0, 0.25, 0.0] }),
            json!({ "op": "transform", "vertices": [0, 1], "matrix": [
                2.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0
            ] }),
            json!({ "op": "plane_cut", "normal": [0.0, 1.0, 0.0], "offset": 0.1 }),
            json!({ "op": "convex_intersect", "planes": [
                { "normal": [1.0, 0.0, 0.0], "offset": 0.25 },
                { "normal": [0.0, 1.0, 0.0], "offset": 0.25 }
            ], "material": 2 }),
            json!({ "op": "uv_project", "mode": "z", "scale": 2.0 }),
            json!({ "op": "uv_project", "faces": [0, 1] }),
        ];
        for params in ops {
            new_method(world, &json!({ "seed": "box", "discard": true })).expect("box");
            let before = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
            let depth = undo_depth(world);
            let r = edit_method(world, &params).unwrap_or_else(|e| panic!("{params}: {e:?}"));
            assert_eq!(r["op"], params["op"]);
            assert_eq!(undo_depth(world), depth + 1, "{params}");
            assert!(status(world).expect("status")["dirty"] == true, "{params}");
            assert!(crate::command::undo_world(world), "{params}");
            let undone = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
            assert_eq!(undone, before, "{params}");
        }

        // Ring-based ops on a known ring edge, and the edge ops through the selection.
        new_method(world, &json!({ "seed": "box", "discard": true })).expect("box");
        let (edge, _) = closed_ring_edge(world);
        let depth = undo_depth(world);
        edit_method(
            world,
            &json!({ "op": "bevel_edges", "edges": [[edge.0, edge.1]], "width": 0.05 }),
        )
        .expect("bevel");
        assert_eq!(undo_depth(world), depth + 1);
        new_method(world, &json!({ "seed": "box", "discard": true })).expect("box");
        let (edge, ring) = closed_ring_edge(world);
        let depth = undo_depth(world);
        let r = edit_method(
            world,
            &json!({ "op": "loop_cut", "edge": [edge.0, edge.1], "cuts": 2 }),
        )
        .expect("cuts");
        assert_eq!(r["report"]["cut_edges"], json!(ring));
        assert_eq!(undo_depth(world), depth + 1);

        new_method(world, &json!({ "seed": "box", "discard": true })).expect("box");
        let depth = undo_depth(world);
        for params in [
            json!({ "op": "delete_faces" }),
            json!({ "op": "bevel_edges", "width": 0.1 }),
            json!({ "op": "transform", "translate": [0.0, 1.0, 0.0] }),
            json!({ "op": "delete_faces", "faces": [100000] }),
            json!({ "op": "bevel_edges", "edges": [[0, 0]], "width": 0.1 }),
        ] {
            let err = edit_method(world, &params).expect_err("bad selection");
            assert_eq!(code(&err), codes::BAD_SELECTION, "{params}");
        }
        for params in [
            json!({ "op": "spin" }),
            json!({}),
            json!({ "op": "extrude_faces", "faces": [0] }),
            json!({ "op": "transform", "vertices": [0] }),
            json!({ "op": "convex_intersect", "planes": [] }),
            json!({ "op": "uv_project", "mode": "w" }),
        ] {
            let err = edit_method(world, &params).expect_err("invalid");
            assert_eq!(code(&err), codes::INVALID_INPUT, "{params}");
        }
        // The kernel's own refusal (a bevel wider than the box) is an undo-free refusal too.
        let (edge, _) = closed_ring_edge(world);
        let err = edit_method(
            world,
            &json!({ "op": "bevel_edges", "edges": [[edge.0, edge.1]], "width": 50.0 }),
        )
        .expect_err("too wide");
        assert!(!code(&err).is_empty());
        assert_eq!(undo_depth(world), depth, "refusals add no undo entry");

        select_method(world, &json!({ "mode": "face", "faces": [0, 1] })).expect("select");
        let r = edit_method(world, &json!({ "op": "extrude_faces", "distance": 0.1 })).expect("selection");
        assert_eq!(r["op"], "extrude_faces");
        assert_eq!(
            world.resource::<ModelingDocument>().selection.faces.len(),
            2,
            "extrude keeps the selection"
        );
        edit_method(world, &json!({ "op": "transform", "translate": [0.0, 0.1, 0.0] })).expect("touched");
        edit_method(world, &json!({ "op": "delete_faces" })).expect("delete selection");
        assert!(world.resource::<ModelingDocument>().selection.faces.is_empty());
        assert_eq!(undo_depth(world), depth + 3);

        // `extrude_edges` requires an open boundary edge; delete one face first.
        new_method(world, &json!({ "seed": "box", "discard": true })).expect("box");
        delete_one_face(world);
        let boundary_edge = {
            let mut doc = world.resource_mut::<ModelingDocument>();
            let mesh = doc.mesh_arc();
            let conn = doc.connectivity().expect("connectivity");
            (0..conn.opposite.len() as u32)
                .find(|&h| conn.opposite[h as usize] == NO_EDGE)
                .and_then(|h| half_edge_vertices(&mesh, h))
                .expect("open box has a boundary edge")
        };
        let before = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
        let before_tris = world.resource::<ModelingDocument>().mesh().triangles.len();
        let depth = undo_depth(world);
        let r = edit_method(
            world,
            &json!({
                "op": "extrude_edges",
                "edges": [[boundary_edge.0, boundary_edge.1]],
                "offset": [0.0, 0.25, 0.0],
                "material": 1
            }),
        )
        .expect("extrude_edges");
        assert_eq!(r["op"], "extrude_edges");
        assert_eq!(r["triangles"], json!(before_tris + 2));
        assert_eq!(undo_depth(world), depth + 1);
        assert!(crate::command::undo_world(world));
        assert_eq!(
            ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh()),
            before
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 10, § 11): the tool strip's [`ModelExportForm`] records both refusals
    /// and started job ids and exports to the default `assets/models/` directory when `out` is
    /// blank.
    #[test]
    fn model_export_form_starts_job_and_records_refusal() {
        let root = regia_test_utils::unique_temp_dir("model_export_form");
        let mut app = app(&root);
        let world = app.world_mut();
        let err = export_from_form(world).expect_err("no document");
        assert_eq!(code(&err), codes::NO_DOCUMENT);
        assert!(
            matches!(world.resource::<ModelExportForm>().message, Some(Err(_))),
            "refusal message recorded on form"
        );

        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        world.resource_mut::<ModelExportForm>().out = "   ".to_owned();
        let job = export_from_form(world).expect("export from form");
        assert_eq!(world.resource::<ModelExportForm>().message, Some(Ok(job.clone())));
        finish(world);
        let ended = job_result(world, &job);
        assert_eq!(ended["state"], "done", "{ended}");
        let out = ended["result"]["out"].as_str().expect("out path");
        assert!(root.join(out).is_file());
        let _ = std::fs::remove_dir_all(root);
    }

    /// FX-11 (spec 127 § 5.9): `from_entity` opens an entity's glTF mesh and links the document
    /// to it; a builtin mesh or a missing entity parameter is `model_invalid_input`.
    /// `from_blockout` opens a blockout group's evaluated surface; an unknown group is
    /// `model_invalid_input`.
    #[test]
    fn model_new_from_entity_and_from_blockout() {
        let root = regia_test_utils::unique_temp_dir("model_new_seeds");
        let mut app = app(&root);
        let world = app.world_mut();
        let new = new_method(world, &json!({ "seed": "cylinder" })).expect("cylinder");
        export_and_finish(world, json!({ "out": "assets/models/source.glb" }));
        let before = ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh());
        let entity = spawn_mesh_entity(world, "assets/models/source.glb", "");
        let opened = new_method(
            world,
            &json!({ "seed": "from_entity", "entity": entity.to_bits() }),
        )
        .expect("from_entity");
        assert_eq!(opened["triangles"], new["triangles"]);
        assert_eq!(status(world).expect("status")["entity"], json!(entity.to_bits()));
        assert_eq!(
            ModelWeldedForm::of(world.resource::<ModelingDocument>().mesh()),
            before
        );
        let builtin = spawn_mesh_entity(world, MeshSource::BUILTIN_CUBE, "");
        for bad in [
            json!({ "seed": "from_entity" }),
            json!({ "seed": "from_entity", "entity": builtin.to_bits() }),
            json!({ "seed": "from_blockout" }),
            json!({ "seed": "from_blockout", "group": "no such group" }),
        ] {
            let err = new_method(world, &bad).expect_err("refused");
            assert_eq!(code(&err), codes::INVALID_INPUT, "{bad}");
        }

        let brush = crate::blockout::BlockoutBrush::default();
        let group = brush.group.clone();
        crate::blockout::add(world, brush, Vec3::ZERO).expect("brush");
        let opened =
            new_method(world, &json!({ "seed": "from_blockout", "group": group })).expect("blockout");
        assert!(opened["triangles"].as_u64().expect("triangles") >= 12);
        let st = status(world).expect("status");
        assert_eq!(st["entity"], Value::Null);
        assert_eq!(st["has_uvs"], false);
        let _ = std::fs::remove_dir_all(root);
    }

    /// An exported file changed on disk since this session wrote it is not replaced by the
    /// autosave; the document stays dirty.
    #[test]
    fn model_autosave_keeps_an_export_changed_on_disk() {
        let root = regia_test_utils::unique_temp_dir("model_autosave_changed");
        let mut app = app(&root);
        let world = app.world_mut();
        new_method(world, &json!({ "seed": "box" })).expect("model_new");
        export_and_finish(world, json!({ "out": "assets/models/auto.glb" }));
        let file = root.join("assets/models/auto.glb");
        for _ in 0..2 {
            delete_one_face(world);
            assert!(
                autosave(world)
                    .expect("the file is as this session wrote it")
                    .is_some()
            );
        }
        delete_one_face(world);
        std::fs::write(&file, b"another tool's model").expect("outside change");
        let err = autosave(world).expect_err("the file changed on disk");
        assert!(err.message.contains("changed on disk"), "{}", err.message);
        assert_eq!(std::fs::read(&file).expect("file"), b"another tool's model");
        assert_eq!(status(world).expect("status")["dirty"], true);
        std::fs::remove_file(&file).expect("outside delete");
        autosave(world).expect_err("the file is gone");
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
