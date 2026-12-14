// SPDX-License-Identifier: MPL-2.0
//! The read-only prefab an imported model generates (P-166, ADR-10191 (5), ADR-13582,
//! `docs/formats/model-prefab.md`), and **Create prefab from**, which derives an editable
//! `.prefab.ron` from it.
//!
//! Every model import writes a `prefab/model` sub-asset ([`regia_asset::ModelPrefab`]). It
//! instantiates as a viewport drop of the model does: one root entity named for the source file's
//! stem ([`regia_asset::ModelPrefab::root_name_for`]) with an identity `Transform` and a
//! `MeshSource` that draws the whole model. [`model_prefab_scene`] builds that scene;
//! [`open_model_prefab`] opens it in prefab edit mode, read-only
//! ([`crate::prefab_edit::PREFAB_READ_ONLY`]): the import rewrites the sub-asset on every
//! re-import, so nothing saves over it. [`create_prefab_from_model`] writes the same scene as a
//! user prefab under `assets/`, with its own `.meta` id and fresh entity guids.
//!
//! Agent surface: `editor.open_prefab { path }` with a model source opens the read-only prefab,
//! `editor.prefab_mode` reports `read_only`, and `editor.prefab_from_model { source, path?, open? }`
//! is **Create prefab from** (`book/agents/prefab-create.md`).

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_ecs::reflect::TypePath;
use regia_scene::prelude::{SceneEntity, SceneFile, Transform};
use serde_json::{Value, json};

use crate::prefab_create::PREFAB_SUFFIX;
use crate::viewport_agent::Handler;

/// Source extensions whose import writes a model prefab (the glTF importer and the importers that
/// convert to glTF).
pub const MODEL_SOURCE_EXTENSIONS: &[&str] = &[
    "glb", "gltf", "fbx", "obj", "ply", "stl", "usd", "usda", "usdc", "usdz",
];

/// Sub-asset path of the generated root entity's guid under the prefab's id: the generated scene
/// is the same on every open.
const ROOT_GUID_SUB_PATH: &str = "root";

/// Whether `path` is a model source whose import generates a prefab ([`MODEL_SOURCE_EXTENSIONS`]).
#[must_use]
pub fn is_model_source(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with("builtin:") {
        return false;
    }
    Path::new(&lower)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| MODEL_SOURCE_EXTENSIONS.contains(&ext))
}

/// The asset id of `source`'s generated prefab: the `prefab/model` entry of its `.meta`, else the
/// id the next import gives it (`AssetId::sub_asset(<source id>, "prefab/model")`, a source not
/// re-imported since model prefabs exist).
///
/// # Errors
///
/// The source has no `.meta` (never imported), or the `.meta` cannot be read or parsed.
pub fn model_prefab_id(source: &Path) -> Result<regia_asset::AssetId, String> {
    let meta_path = regia_asset::meta_path_for(source);
    let bytes = std::fs::read(&meta_path).map_err(|e| {
        format!(
            "{} has no import record ({}: {e}); import it first",
            source.display(),
            meta_path.display()
        )
    })?;
    let meta = regia_asset::MetaSidecar::from_ron(&bytes)
        .map_err(|e| format!("cannot parse {}: {e}", meta_path.display()))?;
    Ok(meta
        .sub_assets
        .iter()
        .find(|entry| entry.path == regia_asset::MODEL_PREFAB_SUB_PATH)
        .map(|entry| entry.id)
        .unwrap_or_else(|| regia_asset::AssetId::sub_asset(meta.id, regia_asset::MODEL_PREFAB_SUB_PATH)))
}

/// The scene a model prefab instantiates for the project-relative `source` (`assets/...`): one
/// root entity with guid `root`, named for the source's stem, with an identity `Transform` and a
/// `MeshSource` drawing `source` with its own materials.
///
/// # Errors
///
/// A component value does not form RON (not expected: the path is quoted by the RON writer).
pub fn model_prefab_scene(source: &str, root: Guid) -> Result<SceneFile, String> {
    let mesh = ron::to_string(source).map_err(|e| format!("mesh path: {e}"))?;
    let transform = "(translation: (0.0, 0.0, 0.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))";
    let mesh_source = format!("(mesh: {mesh}, material: \"\")");
    let raw = |text: String| {
        ron::value::RawValue::from_boxed_ron(text.into_boxed_str()).map_err(|e| format!("component RON: {e}"))
    };
    let mut components = std::collections::BTreeMap::new();
    components.insert(Transform::type_path().to_string(), raw(transform.to_string())?);
    components.insert(
        regia_render::MeshSource::type_path().to_string(),
        raw(mesh_source)?,
    );
    let mut scene = SceneFile::new();
    scene.entities.push(SceneEntity {
        guid: root,
        name: Some(regia_asset::ModelPrefab::root_name_for(source)),
        parent: None,
        components,
        prefab_instance: None,
    });
    Ok(scene)
}

/// The project-relative form (`assets/...`, `/` separators) of `full` under `root`.
fn project_relative(root: &Path, full: &Path) -> String {
    full.strip_prefix(root)
        .unwrap_or(full)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Opens the read-only prefab `source` generates (an absolute path inside the project `root`) in
/// prefab edit mode: the level is stashed as for any prefab, the session is never dirty, and a
/// save is refused with [`crate::prefab_edit::PREFAB_READ_ONLY`].
///
/// # Errors
///
/// `source` is not a model source or was never imported, prefab edit mode or play-in-editor is
/// running, or the scene does not spawn.
pub fn open_model_prefab(world: &mut World, root: &Path, source: &Path) -> Result<(), String> {
    let rel = project_relative(root, source);
    if !is_model_source(&rel) {
        return Err(format!(
            "{rel} is not a model source ({})",
            MODEL_SOURCE_EXTENSIONS.join(", ")
        ));
    }
    if !source.is_file() {
        return Err(format!("{rel} does not exist"));
    }
    let id = model_prefab_id(source)?;
    let scene = model_prefab_scene(&rel, regia_asset::AssetId::sub_asset(id, ROOT_GUID_SUB_PATH).0)?;
    let text = scene
        .to_ron_string()
        .map_err(|e| format!("generated prefab: {e}"))?;
    crate::prefab_edit::enter_generated_prefab(world, source, id.0, &text)
}

/// The default path **Create prefab from** offers for `source`: `assets/prefabs/<stem>.prefab.ron`
/// (lowercase, `_` for anything but letters and digits).
#[must_use]
pub fn default_prefab_path_for(source: &str) -> String {
    let stem = regia_asset::ModelPrefab::root_name_for(source);
    let mut slug: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    slug = slug.trim_matches('_').to_string();
    if slug.is_empty() {
        slug = "model".to_string();
    }
    format!("assets/prefabs/{slug}{PREFAB_SUFFIX}")
}

/// What [`create_prefab_from_model`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedFromModel {
    /// The new `.prefab.ron` (absolute).
    pub path: PathBuf,
    /// Its asset id (its new `.meta`).
    pub asset: regia_asset::AssetId,
    /// The guid of its root entity.
    pub root: Guid,
}

/// **Create prefab from**: writes the scene `source`'s generated prefab instantiates to `dest` (an
/// absolute `.prefab.ron` path the caller confined to the project) as an editable user prefab,
/// with a fresh root guid and its own `.meta`. Nothing in the world changes.
///
/// # Errors
///
/// `source` is not an imported model source, `dest` does not end in `.prefab.ron`, `dest` or its
/// `.meta` already exists, or a write fails. Each message starts with its agent reason
/// (`prefab_from_model_bad_source`, `prefab_from_model_bad_path`, `prefab_from_model_exists`,
/// `prefab_from_model_io`).
pub fn create_prefab_from_model(root: &Path, source: &Path, dest: &Path) -> Result<CreatedFromModel, String> {
    let rel = project_relative(root, source);
    if !is_model_source(&rel) || !source.is_file() {
        return Err(format!(
            "prefab_from_model_bad_source: {rel} is not a model source in the project"
        ));
    }
    regia_asset::meta_path_for(source)
        .is_file()
        .then_some(())
        .ok_or_else(|| format!("prefab_from_model_bad_source: {rel} was never imported (no .meta)"))?;
    if !dest.to_string_lossy().ends_with(PREFAB_SUFFIX) {
        return Err(format!(
            "prefab_from_model_bad_path: {} must end in {PREFAB_SUFFIX}",
            dest.display()
        ));
    }
    if dest.exists() || regia_asset::meta_path_for(dest).exists() {
        return Err(format!(
            "prefab_from_model_exists: {} already exists",
            project_relative(root, dest)
        ));
    }
    let root_guid = Guid::new_random();
    let scene = model_prefab_scene(&rel, root_guid).map_err(|e| format!("prefab_from_model_io: {e}"))?;
    let text = scene
        .to_ron_string()
        .map_err(|e| format!("prefab_from_model_io: {e}"))?;
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("prefab_from_model_io: cannot create {}: {e}", dir.display()))?;
    }
    crate::level_io::write_atomic(dest, text.as_bytes()).map_err(|e| format!("prefab_from_model_io: {e}"))?;
    let asset = crate::content::prefab_asset_id(dest).map_err(|e| format!("prefab_from_model_io: {e}"))?;
    Ok(CreatedFromModel {
        path: dest.to_path_buf(),
        asset,
        root: root_guid,
    })
}

/// The first free path for a copy of `source`'s generated prefab (project-relative `source`):
/// [`default_prefab_path_for`], else `<base>_2.prefab.ron`, `<base>_3.prefab.ron`, … (a path is
/// free when neither it nor its `.meta` exists). The menu and the prefab bar use it; the agent
/// method takes the default path and refuses an existing file instead.
///
/// # Errors
///
/// The default path and its numbered copies up to 999 all exist (`prefab_from_model_exists`).
pub fn free_prefab_path_for(root: &Path, source: &str) -> Result<PathBuf, String> {
    let first = default_prefab_path_for(source);
    let base = first.strip_suffix(PREFAB_SUFFIX).unwrap_or(&first).to_string();
    std::iter::once(root.join(&first))
        .chain((2..1000).map(|n| root.join(format!("{base}_{n}{PREFAB_SUFFIX}"))))
        .find(|path| !path.exists() && !regia_asset::meta_path_for(path).exists())
        .ok_or_else(|| format!("prefab_from_model_exists: {first} and its numbered copies exist"))
}

/// The banner's **Create prefab from** while the read-only prefab of a model is open: writes the
/// copy to the first free `assets/prefabs/<stem>[_N].prefab.ron`, closes the read-only prefab and
/// opens the copy. Returns the new file.
///
/// # Errors
///
/// No read-only model prefab is open, no project is open, or the write or the open failed.
pub fn create_from_open(world: &mut World) -> Result<PathBuf, String> {
    if !crate::prefab_edit::prefab_read_only(world) {
        return Err("no read-only model prefab is open".to_string());
    }
    let source = world
        .get_resource::<crate::prefab_edit::PrefabEditMode>()
        .and_then(|mode| mode.editing().map(Path::to_path_buf))
        .ok_or_else(|| "no read-only model prefab is open".to_string())?;
    let root = crate::mesh_source::project_root(world).ok_or_else(|| "no project is open".to_string())?;
    let dest = free_prefab_path_for(&root, &project_relative(&root, &source))?;
    let created = create_prefab_from_model(&root, &source, &dest)?;
    crate::prefab_edit::exit_prefab_edit(world, false)?;
    crate::prefab_edit::enter_prefab_edit(world, &created.path)?;
    Ok(created.path)
}

/// The protocol error for a [`create_prefab_from_model`] message: `invalid_params` with the
/// message's leading reason in `data.reason`.
fn create_error(message: String) -> RpcError {
    let reason = message
        .split_once(':')
        .map(|(reason, _)| reason.to_string())
        .unwrap_or_else(|| "prefab_from_model_io".to_string());
    let mut err = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason));
    }
    err
}

/// `editor.prefab_from_model { source, path?, open? }`.
fn editor_prefab_from_model(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let source = params
        .get("source")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            RpcError::invalid_params("`source` (project-relative model under assets/) is required")
        })?;
    let root = crate::agent_ext::project_root(world)?;
    let source_full = crate::agent_ext::assets_request_path(&root, "source", source)?;
    let source_rel = project_relative(&root, &source_full);
    let dest = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| default_prefab_path_for(&source_rel));
    let dest_full = crate::prefab_create::confined_prefab_path(&root, &dest)?;
    let open = params.get("open").and_then(Value::as_bool).unwrap_or(false);
    let created = create_prefab_from_model(&root, &source_full, &dest_full).map_err(create_error)?;
    let rel = project_relative(&root, &created.path);
    let mut opened = false;
    if open {
        // The read-only prefab, when it is the one open, closes first.
        if crate::prefab_edit::prefab_read_only(world) {
            crate::prefab_edit::exit_prefab_edit(world, false).map_err(create_error)?;
        }
        crate::prefab_edit::enter_prefab_edit(world, &created.path)
            .map_err(|e| create_error(format!("prefab_from_model_io: written, but cannot open: {e}")))?;
        opened = true;
    }
    Ok(json!({
        "path": rel,
        "asset": created.asset.to_string(),
        "root": created.root.to_string(),
        "opened": opened,
    }))
}

/// The methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.prefab_from_model",
            tool: "prefab_from_model",
            description: "Create prefab from a model (P-166): write the scene the model's read-only generated \
                prefab instantiates (one root named for the source's stem, identity Transform, MeshSource \
                drawing the model) as a new editable .prefab.ron with its own .meta id and a fresh root guid. \
                The level is not changed; open: true also opens the new prefab in prefab edit mode (closing \
                the read-only one first when it is open). Refusals carry data.reason: \
                prefab_from_model_bad_source, prefab_from_model_bad_path, prefab_from_model_exists, \
                prefab_from_model_io, or path_outside_project.",
            params: &[
                ParamSchema {
                    name: "source",
                    kind: "string",
                    required: true,
                    description: "Project-relative model source under assets/ (.glb, .gltf, .fbx, .obj, .ply, .stl, .usd*), already imported.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative .prefab.ron to write under assets/ (default assets/prefabs/<stem>.prefab.ron).",
                },
                ParamSchema {
                    name: "open",
                    kind: "boolean",
                    required: false,
                    description: "Open the new prefab in prefab edit mode (default false).",
                },
            ],
            result: "{ path, asset, root, opened }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_prefab_from_model as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;
    use regia_app::prelude::App;
    use regia_scene::prelude::Name;

    fn temp_project(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-editor-{label}-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("assets/props")).expect("dir");
        dir
    }

    /// An imported model source: the file and a `.meta` with a `prefab/model` entry.
    fn imported_model(dir: &Path) -> (PathBuf, regia_asset::AssetId) {
        let source = dir.join("assets/props/Crate.glb");
        std::fs::write(&source, b"glb").expect("source");
        let mut meta = regia_asset::MetaSidecar::new("gltf", regia_asset::AssetId::new_random());
        let prefab = regia_asset::AssetId::new_random();
        meta.sub_assets.push(regia_asset::SubAssetEntry {
            path: regia_asset::MODEL_PREFAB_SUB_PATH.to_string(),
            id: prefab,
            type_path: regia_asset::MODEL_PREFAB_TYPE_PATH.to_string(),
        });
        std::fs::write(
            regia_asset::meta_path_for(&source),
            meta.to_ron_string().expect("meta"),
        )
        .expect("meta");
        (source, prefab)
    }

    fn app_with_level(dir: &Path) -> App {
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<regia_render::MeshSource>();
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.to_path_buf()),
        });
        let open = crate::level_io::new_level(app.world_mut());
        app.world_mut().insert_resource(open);
        app.insert_resource(UndoStack::new());
        app
    }

    #[test]
    fn model_sources_are_the_importer_extensions() {
        assert!(is_model_source("assets/props/Crate.GLB"));
        assert!(is_model_source("assets/props/rock.usdz"));
        assert!(!is_model_source("assets/props/crate.prefab.ron"));
        assert!(!is_model_source("builtin:cube.glb"));
        assert_eq!(
            default_prefab_path_for("assets/props/Old Crate.v2.glb"),
            "assets/prefabs/old_crate.prefab.ron"
        );
    }

    #[test]
    fn the_generated_scene_draws_the_whole_model() {
        let root = Guid::new_random();
        let scene = model_prefab_scene("assets/props/Crate \"A\".glb", root).expect("scene");
        assert_eq!(scene.entities.len(), 1);
        let entity = &scene.entities[0];
        assert_eq!(entity.guid, root);
        assert_eq!(entity.name.as_deref(), Some("Crate \"A\""));
        let mesh = entity
            .components
            .get(regia_render::MeshSource::type_path())
            .expect("mesh source");
        // `MeshSource` reflects but has no serde impl: read its fields back as a plain struct.
        #[derive(serde::Deserialize)]
        struct Fields {
            mesh: String,
            material: String,
        }
        let value: Fields = ron::from_str(mesh.get_ron()).expect("mesh source RON");
        assert_eq!(value.mesh, "assets/props/Crate \"A\".glb");
        assert!(value.material.is_empty());
        // The text form reads back.
        let text = scene.to_ron_string().expect("ron");
        assert_eq!(SceneFile::from_ron_str(&text).expect("parse").entities.len(), 1);
    }

    #[test]
    fn the_prefab_id_is_the_meta_entry_else_the_derived_one() {
        let dir = temp_project("model-prefab-id");
        let (source, prefab) = imported_model(&dir);
        assert_eq!(model_prefab_id(&source).expect("id"), prefab);
        let plain = dir.join("assets/props/plain.glb");
        std::fs::write(&plain, b"glb").expect("source");
        let meta = regia_asset::MetaSidecar::new("gltf", regia_asset::AssetId::new_random());
        std::fs::write(
            regia_asset::meta_path_for(&plain),
            meta.to_ron_string().expect("meta"),
        )
        .expect("meta");
        assert_eq!(
            model_prefab_id(&plain).expect("derived"),
            regia_asset::AssetId::sub_asset(meta.id, regia_asset::MODEL_PREFAB_SUB_PATH)
        );
        let never = dir.join("assets/props/never.glb");
        std::fs::write(&never, b"glb").expect("source");
        assert!(model_prefab_id(&never).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_generated_prefab_opens_read_only_and_never_saves() {
        let dir = temp_project("model-prefab-open");
        let (source, prefab) = imported_model(&dir);
        let mut app = app_with_level(&dir);
        let world = app.world_mut();
        open_model_prefab(world, &dir, &source).expect("open");
        assert!(crate::prefab_edit::in_prefab_mode(world));
        assert!(crate::prefab_edit::prefab_read_only(world));
        let mode = world.resource::<crate::prefab_edit::PrefabEditMode>().clone();
        assert!(mode.read_only());
        assert_eq!(mode.editing(), Some(source.as_path()));
        let names: Vec<String> = world
            .query::<&Name>()
            .iter(world)
            .map(|name| name.as_str().to_string())
            .collect();
        assert!(names.iter().any(|name| name == "Crate"), "{names:?}");
        // An edit leaves it clean: nothing would save it.
        world.resource_mut::<UndoStack>().mark_dirty();
        assert!(!crate::prefab_edit::is_dirty(world));
        let error = crate::prefab_edit::save_prefab(world).expect_err("read-only");
        assert!(error.starts_with(crate::prefab_edit::PREFAB_READ_ONLY), "{error}");
        // The source and its meta are untouched; closing with a save is a plain close.
        assert_eq!(std::fs::read(&source).expect("source"), b"glb");
        crate::prefab_edit::exit_prefab_edit(world, true).expect("close");
        assert!(!crate::prefab_edit::in_prefab_mode(world));
        assert_eq!(model_prefab_id(&source).expect("id"), prefab);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_free_path_skips_taken_files_and_orphan_metas() {
        let dir = temp_project("model-prefab-free");
        let (model, _) = imported_model(&dir);
        let prefabs = dir.join("assets/prefabs");
        std::fs::create_dir_all(&prefabs).expect("dir");
        let source = "assets/props/Crate.glb";
        assert_eq!(
            free_prefab_path_for(&dir, source).expect("free"),
            prefabs.join("crate.prefab.ron")
        );
        std::fs::write(prefabs.join("crate.prefab.ron"), "taken").expect("taken");
        // A `.meta` left without its file still holds the id: the path is not reused.
        std::fs::write(
            regia_asset::meta_path_for(&prefabs.join("crate_2.prefab.ron")),
            "orphan",
        )
        .expect("orphan meta");
        assert_eq!(
            free_prefab_path_for(&dir, source).expect("free"),
            prefabs.join("crate_3.prefab.ron")
        );
        let orphan = create_prefab_from_model(&dir, &model, &prefabs.join("crate_2.prefab.ron"));
        assert!(
            orphan
                .as_ref()
                .is_err_and(|e| e.starts_with("prefab_from_model_exists")),
            "{orphan:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_banner_create_opens_an_editable_copy() {
        let dir = temp_project("model-prefab-banner");
        let (source, _) = imported_model(&dir);
        std::fs::create_dir_all(dir.join("assets/prefabs")).expect("dir");
        std::fs::write(dir.join("assets/prefabs/crate.prefab.ron"), "taken").expect("taken");
        let mut app = app_with_level(&dir);
        let world = app.world_mut();
        assert!(create_from_open(world).is_err(), "nothing open");
        open_model_prefab(world, &dir, &source).expect("open");
        let path = create_from_open(world).expect("create");
        assert_eq!(path, dir.join("assets/prefabs/crate_2.prefab.ron"));
        let mode = world.resource::<crate::prefab_edit::PrefabEditMode>().clone();
        assert_eq!(mode.editing(), Some(path.as_path()));
        assert!(!mode.read_only());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_prefab_from_writes_an_editable_prefab() {
        let dir = temp_project("model-prefab-create");
        let (source, _) = imported_model(&dir);
        let dest = dir.join(default_prefab_path_for("assets/props/Crate.glb"));
        let created = create_prefab_from_model(&dir, &source, &dest).expect("create");
        assert_eq!(created.path, dest);
        let text = std::fs::read_to_string(&dest).expect("written");
        let scene = SceneFile::from_ron_str(&text).expect("parse");
        assert_eq!(scene.entities.len(), 1);
        assert_eq!(scene.entities[0].guid, created.root);
        assert_eq!(scene.entities[0].name.as_deref(), Some("Crate"));
        assert_eq!(
            crate::content::prefab_asset_id(&dest).expect("meta"),
            created.asset
        );
        // A second create refuses to overwrite; a bad source and a bad path are refused by reason.
        let again = create_prefab_from_model(&dir, &source, &dest).expect_err("exists");
        assert!(again.starts_with("prefab_from_model_exists"), "{again}");
        let bad = create_prefab_from_model(&dir, &dest, &dir.join("assets/prefabs/x.prefab.ron"))
            .expect_err("not a model");
        assert!(bad.starts_with("prefab_from_model_bad_source"), "{bad}");
        let bad =
            create_prefab_from_model(&dir, &source, &dir.join("assets/prefabs/x.ron")).expect_err("suffix");
        assert!(bad.starts_with("prefab_from_model_bad_path"), "{bad}");
        // The written prefab opens editable.
        let mut app = app_with_level(&dir);
        crate::prefab_edit::enter_prefab_edit(app.world_mut(), &dest).expect("open");
        assert!(!crate::prefab_edit::prefab_read_only(app.world()));
        crate::prefab_edit::save_prefab(app.world_mut()).expect("an editable prefab saves");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
