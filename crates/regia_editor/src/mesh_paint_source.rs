// SPDX-License-Identifier: MPL-2.0
//! Writing mesh paint back into the source model (`book/agents/mesh-paint.md`).
//!
//! `editor.mesh_paint_bake_source` moves a placement's [`MeshPaint`] into the `COLOR_0` vertex
//! colors of the `.gltf` or `.glb` it draws: every placement of the model, and the cooked model a
//! game loads, then has the paint. The rest of the file is kept, and the result is loaded and
//! compared with the drawn paint before the source is replaced.
//!
//! The file and the component change in one undo step. Undo and redo refuse, changing nothing,
//! when the file on disk is neither version the step knows: an export from another tool is never
//! overwritten.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::mesh_paint::{MeshPaint, PaintFrame, ResolvedPaint, pack_rgba8, resolve_paint};
use regia_render::{CpuMesh, LabVertex, MeshSource};
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, StepFailure, UndoStack, resolve_entity};
use crate::gltf_patch::GltfPatch;
use crate::mesh_paint::{ENTITY_PARAM, refresh, refused, supported_paint, target_entity};
use crate::mesh_source::{
    GltfSource, LoadedModel, MeshLibrary, PartLayout, load_gltf_model, project_root, resolve_asset_path,
    resolve_mesh_sources,
};
use crate::viewport_agent::Handler;

/// One file a paint step rewrites, with both of its versions.
pub(crate) struct FileEdit {
    pub(crate) full: PathBuf,
    /// The project-relative path shown to users.
    pub(crate) rel: String,
    pub(crate) before: Vec<u8>,
    pub(crate) after: Vec<u8>,
}

impl FileEdit {
    /// The bytes a step starts from and ends at.
    fn versions(&self, undo: bool) -> (&[u8], &[u8]) {
        if undo {
            (&self.after, &self.before)
        } else {
            (&self.before, &self.after)
        }
    }
}

/// `path`'s hidden sibling with `prefix` before its name; the extension stays, and relative URIs
/// in it resolve as they do in `path`.
fn sibling(path: &Path, prefix: &str) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no usable file name", path.display()))?;
    Ok(path.with_file_name(format!("{prefix}{name}")))
}

/// Reserve the sibling before writing so collisions and dangling links stay untouched.
fn write_sibling(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    let mut file = std::fs::File::create_new(path)?;
    let result = file.write_all(bytes);
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Replaces an existing file's bytes in one step: a reader sees the old file or the new one, and a
/// failure leaves the old one.
fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let error = |err: std::io::Error| format!("{}: {err}", path.display());
    // Renaming over a symlink would replace the link and leave the file it names unchanged.
    let target = if path.is_symlink() {
        path.canonicalize().map_err(error)?
    } else {
        path.to_path_buf()
    };
    let permissions = std::fs::metadata(&target).map_err(error)?.permissions();
    if permissions.readonly() {
        return Err(format!("{} is read-only", path.display()));
    }
    let temp = sibling(&target, ".regia-write-")?;
    write_sibling(&temp, bytes).map_err(error)?;
    let written = std::fs::set_permissions(&temp, permissions).and_then(|()| std::fs::rename(&temp, &target));
    written.map_err(|err| {
        let _ = std::fs::remove_file(&temp);
        error(err)
    })
}

/// Rewrites source files and, for a source bake, moves the placement's [`MeshPaint`] into them.
pub(crate) struct PaintFilesCommand {
    /// The undo history label.
    pub(crate) label: &'static str,
    /// The painted entity (bits).
    pub(crate) entity: u64,
    pub(crate) files: Vec<FileEdit>,
    /// The paint the step moves into the files: removed by the step, restored by its undo.
    pub(crate) moved_paint: Option<MeshPaint>,
    /// The direction whose files are already replaced (`true`: undo), and which files that was.
    prepared: Option<(bool, Vec<usize>)>,
}

impl PaintFilesCommand {
    pub(crate) fn new(
        label: &'static str,
        entity: Entity,
        files: Vec<FileEdit>,
        moved_paint: Option<MeshPaint>,
    ) -> Self {
        Self {
            label,
            entity: entity.to_bits(),
            files,
            moved_paint,
            prepared: None,
        }
    }

    /// Replaces every file, or none. A file that already has the wanted bytes is left alone; one
    /// with bytes this step never wrote stops the step. Returns the files replaced.
    fn replace_files(&self, undo: bool) -> Result<Vec<usize>, String> {
        let mut moves = Vec::new();
        for (index, file) in self.files.iter().enumerate() {
            let (from, to) = file.versions(undo);
            let disk = std::fs::read(&file.full).map_err(|err| format!("{}: {err}", file.rel))?;
            if disk == to {
                continue;
            }
            if disk != from {
                return Err(format!("{} changed on disk since it was painted", file.rel));
            }
            // Before any file moves; `restore` skips this, so a cancelled step can always be put back.
            crate::atomic_write::guard_direct_write(&file.full)?;
            moves.push(index);
        }
        for (done, &index) in moves.iter().enumerate() {
            let file = &self.files[index];
            if let Err(err) = replace_file(&file.full, file.versions(undo).1) {
                self.restore(undo, &moves[..done]);
                return Err(err);
            }
        }
        Ok(moves)
    }

    /// Whether every file on disk has the painted bytes. A file that cannot be read does not.
    fn files_are_painted(&self) -> bool {
        self.files
            .iter()
            .all(|file| std::fs::read(&file.full).is_ok_and(|disk| disk == file.after))
    }

    /// Puts back files [`Self::replace_files`] replaced.
    fn restore(&self, undo: bool, moved: &[usize]) {
        for &index in moved {
            let file = &self.files[index];
            if let Err(err) = replace_file(&file.full, file.versions(undo).0) {
                tracing::error!(target: "regia_editor", "a cancelled paint step could not restore a file: {err}");
            }
        }
    }

    fn prepare(&mut self, undo: bool) -> Result<(), StepFailure> {
        self.unprepare();
        self.prepared = Some((undo, self.replace_files(undo).map_err(StepFailure::new)?));
        Ok(())
    }

    fn step(&mut self, world: &mut World, undo: bool) {
        if self
            .prepared
            .as_ref()
            .is_some_and(|(direction, _)| *direction == undo)
        {
            self.prepared = None;
        } else {
            self.unprepare();
            if let Err(err) = self.replace_files(undo) {
                tracing::warn!(target: "regia_editor", "{} did not run: {err}", self.label);
                // An aborted transaction drops this command after the call, and with it the last copy
                // of the moved paint unless every file still has the painted bytes.
                if !undo || self.moved_paint.is_none() || self.files_are_painted() {
                    return;
                }
            }
        }
        if let Some(paint) = &self.moved_paint {
            match resolve_entity(world, self.entity).and_then(|entity| world.get_entity_mut(entity).ok()) {
                Some(mut entry) if undo => {
                    entry.insert(paint.clone());
                }
                Some(mut entry) => {
                    entry.remove::<MeshPaint>();
                }
                None => {
                    tracing::warn!(target: "regia_editor", "{}: entity {} is gone", self.label, self.entity);
                }
            }
        }
        if let Some(library) = world.get_resource::<MeshLibrary>() {
            for file in &self.files {
                if is_gltf(&file.full) {
                    library.forget_model(&file.full);
                } else {
                    library.forget_files();
                }
            }
        }
        crate::content_index::invalidate(world);
        resolve_mesh_sources(world);
    }
}

impl EditorCommand for PaintFilesCommand {
    fn apply(&mut self, world: &mut World) {
        self.step(world, false);
    }

    fn revert(&mut self, world: &mut World) {
        self.step(world, true);
    }

    fn prepare_apply(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.prepare(false)
    }

    fn prepare_revert(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.prepare(true)
    }

    fn unprepare(&mut self) {
        if let Some((undo, moved)) = self.prepared.take() {
            self.restore(undo, &moved);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        self.moved_paint.is_some()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        if self.moved_paint.is_some() {
            vec![CommandTouch::entity(self.entity, Some("MeshPaint".into()))]
        } else {
            Vec::new()
        }
    }

    fn description(&self) -> String {
        self.label.to_string()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        let files = self.files.iter().map(|file| file.rel.clone()).collect();
        (vec![self.entity], files)
    }
}

/// Runs `command` for the first time as one undo step. When its files cannot be replaced nothing
/// changes and nothing is pushed.
pub(crate) fn commit_files(world: &mut World, mut command: PaintFilesCommand) -> Result<(), RpcError> {
    command.prepare(false).map_err(|failure| {
        refused(
            "mesh_paint_write_failed",
            failure.reason,
            "make the file writable and paint again",
        )
    })?;
    crate::mesh_brush::commit_stroke(world, command);
    Ok(())
}

/// The project folder a request may change files in.
pub(crate) fn paint_root(world: &World) -> PathBuf {
    project_root(world).unwrap_or_else(|| crate::agent_ext::agent_root(world))
}

/// `full` relative to the project, with `/` separators.
pub(crate) fn project_relative(root: &Path, full: &Path) -> String {
    let rel = full.strip_prefix(root).unwrap_or(full);
    rel.to_string_lossy().replace('\\', "/")
}

/// Whether `path` names a glTF file.
pub(crate) fn is_gltf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gltf") || e.eq_ignore_ascii_case("glb"))
}

pub(crate) fn unsupported(message: impl Into<String>) -> RpcError {
    refused(
        "mesh_paint_source_unsupported",
        message,
        "keep the paint on the entity (it is saved with the level), or export the model without that feature",
    )
}

/// Loads `bytes` as if they were the glTF at `path`, through a file next to it that is removed
/// again, so relative URIs and every loader rule apply.
pub(crate) fn load_staged(path: &Path, bytes: &[u8], library: &MeshLibrary) -> Result<LoadedModel, String> {
    let stage = sibling(path, ".regia-paint-")?;
    write_sibling(&stage, bytes).map_err(|err| format!("{}: {err}", stage.display()))?;
    let loaded = load_gltf_model(&stage, &library.default_material());
    let _ = std::fs::remove_file(&stage);
    loaded
}

fn packed_colors(vertices: &[LabVertex]) -> Vec<u32> {
    vertices.iter().map(|vertex| pack_rgba8(vertex.color)).collect()
}

/// The new colors of each glTF primitive (mesh, primitive) whose paint differs from its source.
fn primitive_colors(
    model: &LoadedModel,
    layouts: &[PartLayout],
    resolved: &ResolvedPaint,
) -> Result<BTreeMap<(usize, usize), Vec<u32>>, RpcError> {
    let fits = model.parts.len() == layouts.len()
        && model
            .parts
            .iter()
            .zip(layouts)
            .all(|(part, layout)| part.mesh.vertices.len() == layout.vertex_count());
    if !fits {
        return Err(unsupported("the model's parts do not match its glTF primitives"));
    }
    let mut out: BTreeMap<(usize, usize), Vec<u32>> = BTreeMap::new();
    let mut unchanged = Vec::new();
    for ((part, layout), applied) in model.parts.iter().zip(layouts).zip(&resolved.parts) {
        let Some(applied) = applied else { continue };
        let base = packed_colors(&part.mesh.vertices);
        for copy in &layout.copies {
            let range = copy.start..copy.start + copy.count;
            let (Some(colors), Some(base)) = (applied.colors.get(range.clone()), base.get(range)) else {
                return Err(unsupported("the paint does not cover the model's vertices"));
            };
            let key = (copy.mesh, copy.primitive);
            match out.get(&key) {
                Some(other) if other != colors => {
                    return Err(refused(
                        "mesh_paint_shared_primitive",
                        format!(
                            "mesh {} of the source is drawn more than once in the model and the paint differs between the copies",
                            copy.mesh
                        ),
                        "paint every copy the same, keep the paint on the entity, or export the copies as separate meshes",
                    ));
                }
                Some(_) => {}
                None => {
                    out.insert(key, colors.to_vec());
                    if colors == base {
                        unchanged.push(key);
                    }
                }
            }
        }
    }
    // A primitive that already has the painted colors keeps its accessor and its precision.
    for key in unchanged {
        out.remove(&key);
    }
    Ok(out)
}

/// Checks that `written` is `model` with the paint as its own colors.
fn same_but_painted(model: &LoadedModel, written: &LoadedModel, resolved: &ResolvedPaint) -> bool {
    let positions = |mesh: &CpuMesh| -> Vec<[u32; 3]> {
        mesh.vertices
            .iter()
            .map(|vertex| vertex.position.map(f32::to_bits))
            .collect()
    };
    model.parts.len() == written.parts.len()
        && model
            .parts
            .iter()
            .zip(&written.parts)
            .zip(&resolved.parts)
            .all(|((old, new), applied)| {
                old.mesh.indices == new.mesh.indices
                    && positions(&old.mesh) == positions(&new.mesh)
                    && match applied {
                        Some(applied) => packed_colors(&new.mesh.vertices) == applied.colors,
                        None => old
                            .mesh
                            .vertices
                            .iter()
                            .zip(&new.mesh.vertices)
                            .all(|(a, b)| a.color == b.color),
                    }
            })
}

/// `editor.mesh_paint_bake_source`.
fn bake_source_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "mesh_paint_bake_source").entered();
    let owner = target_entity(world, params)?;
    refresh(world);
    let paint = world
        .get::<MeshPaint>(owner)
        .filter(|paint| paint.parts.iter().any(|part| !part.colors.is_empty()))
        .cloned()
        .ok_or_else(|| {
            refused(
                "mesh_paint_no_paint",
                "the entity has no vertex paint to write",
                "paint it with editor.mesh_paint_stroke first",
            )
        })?;
    supported_paint(world, owner)?;
    let root = paint_root(world);
    let not_gltf = || {
        refused(
            "mesh_paint_source_not_gltf",
            "the entity's mesh is not a .gltf or .glb file",
            "only a MeshSource with a glTF model has a source file to write; other meshes keep the paint on the entity",
        )
    };
    let mesh = world
        .get::<MeshSource>(owner)
        .map(|source| source.mesh.clone())
        .filter(|mesh| !mesh.starts_with("builtin:"))
        .ok_or_else(not_gltf)?;
    let project = project_root(world);
    let full = resolve_asset_path(project.as_deref(), &mesh);
    if !is_gltf(&full) {
        return Err(not_gltf());
    }
    regia_agent::req_path::check_derived(&root, "entity", &full)?;
    let library = world
        .get_resource::<MeshLibrary>()
        .cloned()
        .ok_or_else(|| unsupported("the editor has no mesh library"))?;
    let model = library.model(project.as_deref(), &mesh).map_err(unsupported)?;
    let layouts = GltfSource::open(&full)
        .and_then(|source| source.part_layouts())
        .map_err(unsupported)?;
    let meshes: Vec<(usize, &CpuMesh)> = model.parts.iter().map(|part| &*part.mesh).enumerate().collect();
    let resolved = resolve_paint(&paint, &meshes, PaintFrame::Source);
    if !resolved.stale.is_empty() {
        return Err(refused(
            "mesh_paint_stale",
            format!(
                "paint layers {:?} were made on geometry the model no longer has",
                resolved.stale
            ),
            "editor.mesh_paint_clear, then paint the current model",
        ));
    }
    let colors = primitive_colors(&model, &layouts, &resolved)?;
    let rel = project_relative(&root, &full);
    let before = std::fs::read(&full).map_err(|err| unsupported(format!("{rel}: {err}")))?;
    let mut files = Vec::new();
    let mut bytes = before.len();
    if !colors.is_empty() {
        let after = GltfPatch::parse(&before)
            .and_then(|mut patch| {
                for ((mesh, primitive), colors) in &colors {
                    patch.set_vertex_colors(*mesh, *primitive, colors)?;
                }
                patch.encode()
            })
            .map_err(|err| unsupported(format!("{rel}: {err}")))?;
        let written = load_staged(&full, &after, &library).map_err(|err| {
            refused(
                "mesh_paint_write_failed",
                format!("the painted model could not be checked: {err}"),
                "the source was not changed",
            )
        })?;
        if !same_but_painted(&model, &written, &resolved) {
            return Err(unsupported(format!(
                "{rel}: the painted file does not load as the same model"
            )));
        }
        bytes = after.len();
        files.push(FileEdit {
            full,
            rel: rel.clone(),
            before,
            after,
        });
    }
    let vertices: usize = colors.values().map(Vec::len).sum();
    commit_files(
        world,
        PaintFilesCommand::new("Write paint to source", owner, files, Some(paint)),
    )?;
    Ok(json!({
        "entity": owner.to_bits(),
        "path": rel,
        "vertices": vertices,
        "primitives": colors.len(),
        "bytes": bytes,
        "undo_depth": undo_depth(world),
    }))
}

pub(crate) fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

/// The source write methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.mesh_paint_bake_source",
            tool: "editor_mesh_paint_bake_source",
            description: "Write a placed mesh's vertex paint into its .gltf/.glb source as COLOR_0 and remove the paint from the entity, as one undo step. Every placement of the model and its cooked version then have the paint. The painted file is loaded and compared before it replaces the source; undo and redo refuse when another tool changed the file since",
            params: &[ENTITY_PARAM],
            result: "{entity, path, vertices, primitives, bytes, undo_depth}",
            mutating: true,
            permission: Permission::EditScene,
        },
        bake_source_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(dir: &Path, name: &str, before: &[u8], after: &[u8]) -> FileEdit {
        let full = dir.join(name);
        std::fs::write(&full, before).expect("fixture");
        FileEdit {
            full,
            rel: name.into(),
            before: before.to_vec(),
            after: after.to_vec(),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("dir")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn kib_vertex_paint_persistence_preserves_existing_stage_sibling() {
        let dir = regia_test_utils::unique_temp_dir("paint-stage-collision");
        std::fs::create_dir_all(&dir).expect("dir");
        let stage = edit(&dir, ".regia-paint-panel.gltf", b"foreign", b"");
        assert!(load_staged(&dir.join("panel.gltf"), b"{}", &MeshLibrary::default()).is_err());
        assert_eq!(std::fs::read(stage.full).expect("stage"), b"foreign");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn kib_vertex_paint_persistence_preserves_existing_write_sibling() {
        let dir = regia_test_utils::unique_temp_dir("paint-write-collision");
        std::fs::create_dir_all(&dir).expect("dir");
        let source = edit(&dir, "panel.bin", b"original", b"paint");
        let sibling = edit(&dir, ".regia-write-panel.bin", b"foreign", b"");
        assert!(replace_file(&source.full, b"paint").is_err());
        assert_eq!(std::fs::read(source.full).expect("source"), b"original");
        assert_eq!(std::fs::read(sibling.full).expect("sibling"), b"foreign");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn kib_vertex_paint_persistence_a_failed_write_restores_every_file() {
        let dir = regia_test_utils::unique_temp_dir("paint-files-rollback");
        std::fs::create_dir_all(&dir).expect("dir");
        let files = vec![
            edit(&dir, "a.bin", b"a0", b"a1"),
            edit(&dir, "b.bin", b"b0", b"b1"),
        ];
        // A folder under the second file's temporary name makes its write fail.
        std::fs::create_dir(dir.join(".regia-write-b.bin")).expect("obstacle");
        let mut world = World::new();
        let entity = world.spawn(MeshPaint::default()).id();
        let mut command = PaintFilesCommand::new("test", entity, files, Some(MeshPaint::default()));
        assert!(command.prepare_apply(&mut world).is_err());
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a0");
        assert_eq!(std::fs::read(dir.join("b.bin")).expect("b"), b"b0");
        let error = commit_files(&mut world, command).expect_err("still blocked");
        assert_eq!(error.data.expect("data")["code"], "mesh_paint_write_failed");
        assert!(
            world.get::<MeshPaint>(entity).is_some(),
            "the paint stays on the entity"
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_paint_step_refuses_a_file_someone_else_locks() {
        let dir = regia_test_utils::unique_temp_dir("paint-files-locked");
        std::fs::create_dir_all(&dir).expect("dir");
        let files = vec![
            edit(&dir, "a.bin", b"a0", b"a1"),
            edit(&dir, "b.bin", b"b0", b"b1"),
        ];
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut command = PaintFilesCommand::new("test", entity, files, None);
        let lock = |owner: Option<&str>| {
            let locked = owner.map(|owner| ("b.bin".to_owned(), owner.to_owned()));
            crate::atomic_write::set_locked_by_others(&dir, locked.into_iter().collect());
        };
        lock(Some("Jane Doe"));
        assert!(command.prepare_apply(&mut world).is_err(), "the write is refused");
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a0");
        assert_eq!(std::fs::read(dir.join("b.bin")).expect("b"), b"b0");
        lock(None);
        command.prepare_apply(&mut world).expect("free again");
        command.apply(&mut world);
        // A lock taken since then also stops the undo.
        lock(Some("Jane Doe"));
        assert!(command.prepare_revert(&mut world).is_err(), "the undo is refused");
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a1");
        assert_eq!(std::fs::read(dir.join("b.bin")).expect("b"), b"b1");
        lock(None);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn kib_vertex_paint_persistence_a_step_never_overwrites_a_foreign_change() {
        let dir = regia_test_utils::unique_temp_dir("paint-files-conflict");
        std::fs::create_dir_all(&dir).expect("dir");
        let files = vec![
            edit(&dir, "a.bin", b"a0", b"a1"),
            edit(&dir, "b.bin", b"b0", b"b1"),
        ];
        let mut world = World::new();
        let entity = world.spawn_empty().id();
        let mut command = PaintFilesCommand::new("test", entity, files, None);
        command.prepare_apply(&mut world).expect("first write");
        command.apply(&mut world);
        assert_eq!(std::fs::read(dir.join("b.bin")).expect("b"), b"b1");
        std::fs::write(dir.join("b.bin"), b"exported again").expect("foreign");
        assert!(command.prepare_revert(&mut world).is_err());
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a1");
        assert_eq!(std::fs::read(dir.join("b.bin")).expect("b"), b"exported again");
        // Cancelling a prepared step puts its files back.
        std::fs::write(dir.join("b.bin"), b"b1").expect("restored");
        command.prepare_revert(&mut world).expect("prepared");
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a0");
        command.unprepare();
        assert_eq!(std::fs::read(dir.join("a.bin")).expect("a"), b"a1");
        assert_eq!(names(&dir), ["a.bin", "b.bin"], "no temporary file is left");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn an_abort_that_cannot_restore_the_files_keeps_the_paint() {
        let dir = regia_test_utils::unique_temp_dir("paint-abort-conflict");
        std::fs::create_dir_all(&dir).expect("dir");
        // The model file is untouched; only the buffer with the colors is exported again.
        let files = vec![
            edit(&dir, "panel.gltf", b"model", b"painted model"),
            edit(&dir, "panel.bin", b"colors", b"painted colors"),
        ];
        let mut world = World::new();
        let paint = MeshPaint::default();
        let entity = world.spawn(paint.clone()).id();
        let mut command = PaintFilesCommand::new("test", entity, files, Some(paint.clone()));
        command.apply(&mut world);
        assert!(
            world.get::<MeshPaint>(entity).is_none(),
            "the bake moves the paint"
        );

        std::fs::write(dir.join("panel.bin"), b"another export").expect("export");
        // An aborted transaction reverts without preparing first.
        command.revert(&mut world);
        assert_eq!(world.get::<MeshPaint>(entity), Some(&paint));
        assert_eq!(
            std::fs::read(dir.join("panel.bin")).expect("buffer"),
            b"another export"
        );
        assert_eq!(
            std::fs::read(dir.join("panel.gltf")).expect("model"),
            b"painted model"
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
