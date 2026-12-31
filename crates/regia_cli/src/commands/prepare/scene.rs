// SPDX-License-Identifier: MPL-2.0
//! The maps of `regia prepare --scene` (ADR-8453): a level source turned into the frame its
//! pipelines come from.
//!
//! The level is spawned headless (the scene plugin and the render types, no device), and each
//! distinct `MeshSource` material gets a stand-in quad in front of the camera. A pipeline depends on the vertex
//! layout (every static mesh is a `LabVertex` mesh), the material's kind (alpha mode, double
//! sided, transmission, unlit, its graph) and the frame's settings, never on the geometry or the
//! pixels of a texture, so the stand-in quad and 1×1 stand-in textures build the same pipelines
//! as the map's own meshes and images. `regia_render::extract_frame` then gives the frame, with
//! the level's lights, cameras, fog and environment.
//!
//! A glTF source with a skin or morph targets (read from its JSON: `skins`, a primitive's
//! `targets`) adds a skinned or a morphed stand-in quad with its material (one joint, one target),
//! so the skinned and morphed pipelines are built too (KI-RN-020).
//!
//! What this loader does not see (the game's own loader does, through
//! `regia_render::prepare::run_on`): content the game spawns from code, a glTF's own materials
//! (an empty `material` warms the default one), terrain and effects that a level does not carry
//! as components.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia::prelude::*;
use regia_core::id::Guid;
use regia_render::hard_surface::{AuthoredSurfaceMaps, ResolvedBaseMaps};
use regia_render::{
    ALPHA_BLEND, ALPHA_MASK, ALPHA_OPAQUE, CpuMaterial, CpuMesh, ExtractedFrame, LabMaterial, LabTexture,
    LabVertex, MeshRenderer, MeshSource, ThinFilmFactors,
};
use regia_scene::level::{Level, LevelId, LevelLibrary, LoadMode, open_level};
use regia_scene::{GlobalTransform, Transform};
use serde::Deserialize;

/// A level or project scene prepared for `regia prepare`, with its extracted warm frame and
/// whether non-mesh terrain or effects (VFX/decals) pipelines must also be warmed.
pub(super) struct PreparedScene {
    pub(super) frame: ExtractedFrame,
    pub(super) has_terrain: bool,
    pub(super) has_effects: bool,
}

/// Minimal serde mirror of `MeshSource` for extracting mesh/material references from prefab RON.
#[derive(Debug, Default, Deserialize)]
struct MeshSourceRon {
    #[serde(default)]
    mesh: String,
    #[serde(default)]
    material: String,
}

fn scene_has_terrain(scene: &regia_scene::format::SceneFile) -> bool {
    scene
        .resources
        .get(regia_scene::level::LEVEL_SETTINGS_PATH)
        .is_some_and(|raw| {
            let text = raw.get_ron();
            text.contains("terrain: Some(") || text.contains("terrain:Some(")
        })
}

/// Optional declarative manifest (`prepare-content.ron`) listing code-spawned content (materials,
/// glTF meshes, prefabs, terrain and effects) that levels do not reference directly.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrepareContentManifest {
    #[serde(default)]
    materials: Vec<String>,
    #[serde(default)]
    meshes: Vec<String>,
    #[serde(default)]
    prefabs: Vec<String>,
    #[serde(default)]
    terrain: bool,
    #[serde(default)]
    effects: bool,
}

/// Directories skipped during project discovery walks.
const SKIP_DIRS: &[&str] = &["target", ".git", ".regia", "cache", "build", "node_modules"];

/// The suffixes a level source carries.
const LEVEL_SUFFIXES: [&str; 2] = [".level.ron", ".level.d"];

/// The map's name in the unit list: the level's path under `project` (or its file name), `/`
/// separated, without the level suffix.
pub(super) fn map_name(project: &Path, path: &Path) -> String {
    let shown = path.strip_prefix(project).unwrap_or(path);
    let mut name = shown.to_string_lossy().replace('\\', "/");
    if (path.is_absolute() || path.has_root()) && shown == path {
        name = path
            .file_name()
            .map_or_else(|| name.clone(), |file| file.to_string_lossy().to_string());
    }
    for suffix in LEVEL_SUFFIXES {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem.trim_start_matches("./").to_string();
        }
    }
    name.trim_start_matches("./").to_string()
}

/// A hash of the level's files (every file of a `.level.d`, in path order), the material files
/// they name, the JSON chunks of referenced glTF/GLB meshes, and project prefabs/effects/terrain
/// manifests (blake3, hex). A changed level, material, glTF material, prefab or manifest gives
/// another fingerprint.
pub(super) fn fingerprint(project: &Path, path: &Path) -> Result<String, String> {
    let mut files = level_files(path)?;
    if files.is_empty() {
        return Err(format!("{}: no level source here", path.display()));
    }
    files.sort();
    let mut hasher = blake3::Hasher::new();
    let mut materials = BTreeSet::new();
    let mut gltfs = BTreeSet::new();
    for file in &files {
        let bytes = std::fs::read(file).map_err(|err| format!("{}: {err}", file.display()))?;
        hash_entry(
            &mut hasher,
            &file.strip_prefix(path).unwrap_or(file).to_string_lossy(),
            &bytes,
        );
        let text = String::from_utf8_lossy(&bytes);
        materials.extend(material_refs(&text));
        gltfs.extend(gltf_refs(&text));
    }
    let project_assets = scan_project_auxiliary(project);
    for prefab in &project_assets.prefabs {
        if let Ok(bytes) = std::fs::read(prefab) {
            let rel = rel_key(project, prefab);
            hash_entry(&mut hasher, &format!("prefab:{rel}"), &bytes);
            let text = String::from_utf8_lossy(&bytes);
            materials.extend(material_refs(&text));
            gltfs.extend(gltf_refs(&text));
        }
    }
    if let Some(manifest_path) = find_content_manifest(project) {
        let bytes =
            std::fs::read(&manifest_path).map_err(|err| format!("{}: {err}", manifest_path.display()))?;
        hash_entry(&mut hasher, "prepare-content.ron", &bytes);
        let manifest = parse_content_manifest(&manifest_path, &bytes)?;
        for m in manifest.materials {
            materials.insert(m);
        }
        for mesh in manifest.meshes {
            gltfs.insert(mesh);
        }
        for prefab in manifest.prefabs {
            let full = resolve_asset(project, &prefab);
            let pbytes = std::fs::read(&full).map_err(|err| format!("{}: {err}", full.display()))?;
            hash_entry(&mut hasher, &format!("manifest-prefab:{prefab}"), &pbytes);
            let text = String::from_utf8_lossy(&pbytes);
            materials.extend(material_refs(&text));
            gltfs.extend(gltf_refs(&text));
        }
    }
    for material in materials {
        let file = resolve_asset(project, &material);
        // A missing material is the loader's error to report; the hash notes its absence.
        let bytes = std::fs::read(&file).unwrap_or_default();
        hash_entry(&mut hasher, &material, &bytes);
    }
    for mesh in gltfs {
        let file = resolve_asset(project, &mesh);
        let json = gltf_json(&file).unwrap_or_default();
        hash_entry(&mut hasher, &format!("gltf:{mesh}"), &json);
    }
    for vfx in &project_assets.vfx {
        let bytes = std::fs::read(vfx).unwrap_or_default();
        hash_entry(&mut hasher, &format!("vfx:{}", rel_key(project, vfx)), &bytes);
    }
    for terrain in &project_assets.terrains {
        let bytes = std::fs::read(terrain).unwrap_or_default();
        hash_entry(
            &mut hasher,
            &format!("terrain:{}", rel_key(project, terrain)),
            &bytes,
        );
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn hash_entry(hasher: &mut blake3::Hasher, name: &str, bytes: &[u8]) {
    hasher.update(&(name.len() as u64).to_le_bytes());
    hasher.update(name.as_bytes());
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The level's own files: the file itself, or every file under a `.level.d` directory.
fn level_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(format!("{}: no such level", path.display()));
    }
    let mut out = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("{}: {err}", dir.display()))?;
            let child = entry.path();
            if child.is_dir() {
                stack.push(child);
            } else {
                out.push(child);
            }
        }
    }
    Ok(out)
}

/// Material paths a level's text names (`"...material.ron"`, `.matgraph.ron`, `.matinst.ron`).
fn material_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for quoted in text.split('"').skip(1).step_by(2) {
        let lower = quoted.to_ascii_lowercase();
        if [".material.ron", ".matgraph.ron", ".matinst.ron"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        {
            out.push(quoted.to_string());
        }
    }
    out
}

/// Quoted glTF/GLB mesh paths in a level or prefab's text.
fn gltf_refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for quoted in text.split('"').skip(1).step_by(2) {
        let lower = quoted.to_ascii_lowercase();
        if lower.ends_with(".gltf") || lower.ends_with(".glb") {
            out.push(quoted.to_string());
        }
    }
    out
}

/// Auxiliary project assets (prefabs, effects, terrain) discovered under `project`.
#[derive(Default)]
struct ProjectAuxiliary {
    prefabs: Vec<PathBuf>,
    vfx: Vec<PathBuf>,
    terrains: Vec<PathBuf>,
    materials: Vec<PathBuf>,
    gltfs: Vec<PathBuf>,
}

fn rel_key(project: &Path, path: &Path) -> String {
    path.strip_prefix(project)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn is_skipped_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| SKIP_DIRS.contains(&name))
}

fn scan_project_auxiliary(project: &Path) -> ProjectAuxiliary {
    let mut out = ProjectAuxiliary::default();
    if !project.is_dir() {
        return out;
    }
    for entry in walkdir::WalkDir::new(project)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_type().is_dir() || !is_skipped_dir(e.path()))
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.into_path();
        let lower = path.to_string_lossy().to_ascii_lowercase();
        if lower.ends_with(".prefab.ron") {
            out.prefabs.push(path);
        } else if lower.ends_with(".vfx.ron") {
            out.vfx.push(path);
        } else if lower.ends_with(".terrain.ron") {
            out.terrains.push(path);
        } else if lower.ends_with(".material.ron")
            || lower.ends_with(".matgraph.ron")
            || lower.ends_with(".matinst.ron")
        {
            out.materials.push(path);
        } else if lower.ends_with(".gltf") || lower.ends_with(".glb") {
            out.gltfs.push(path);
        }
    }
    out.prefabs.sort();
    out.vfx.sort();
    out.terrains.sort();
    out.materials.sort();
    out.gltfs.sort();
    out
}

fn find_content_manifest(project: &Path) -> Option<PathBuf> {
    [
        project.join("prepare-content.ron"),
        project.join("assets/prepare-content.ron"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

fn parse_content_manifest(path: &Path, bytes: &[u8]) -> Result<PrepareContentManifest, String> {
    let text = std::str::from_utf8(bytes).map_err(|err| format!("{}: {err}", path.display()))?;
    ron::from_str::<PrepareContentManifest>(text)
        .map_err(|err| format!("{}: invalid prepare-content manifest: {err}", path.display()))
}

/// Whether `project` looks like a Regia game/packaged project (has `Regia.toml` or
/// `build_info.json`) so automatic project map and uncatalogued material discovery applies.
pub(super) fn has_project_marker(project: &Path) -> bool {
    project.join("Regia.toml").is_file() || project.join("build_info.json").is_file()
}

/// Discovers every level source (`.level.ron` / `.level.d`) in `project`: `build_info.json`'s
/// `prepare_maps` entries first (in packaged order), then any additional levels found under
/// `project` sorted deterministically.
pub(super) fn discover_project_scenes(project: &Path) -> Result<Vec<PathBuf>, String> {
    if !has_project_marker(project) {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let build_info = project.join("build_info.json");
    if build_info.is_file() {
        let bytes = std::fs::read(&build_info).map_err(|err| format!("{}: {err}", build_info.display()))?;
        let doc: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|err| format!("{}: invalid JSON: {err}", build_info.display()))?;
        if let Some(entries) = doc.get("prepare_maps").and_then(serde_json::Value::as_array) {
            for entry in entries {
                if let Some(rel) = entry.get("path").and_then(serde_json::Value::as_str) {
                    let path = resolve_asset(project, rel);
                    if path.exists() {
                        let key = rel_key(project, &path);
                        if seen.insert(key) {
                            found.push(path);
                        }
                    }
                }
            }
        }
    }
    let mut walked = Vec::new();
    for entry in walkdir::WalkDir::new(project)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                if is_skipped_dir(e.path()) {
                    return false;
                }
                // Do not descend inside a `.level.d` directory itself (it is one level source).
                if e.path()
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".level.d"))
                {
                    return false;
                }
            }
            true
        })
        .flatten()
    {
        let p = entry.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if (entry.file_type().is_file() && name.ends_with(".level.ron"))
            || (entry.file_type().is_dir() && name.ends_with(".level.d"))
        {
            walked.push(p.to_path_buf());
        }
    }
    walked.sort();
    for path in walked {
        let key = rel_key(project, &path);
        if seen.insert(key) {
            found.push(path);
        }
    }
    Ok(found)
}

/// Builds a synthetic project-wide map covering any uncatalogued materials, glTFs, prefabs,
/// non-level terrain and non-level effects found in `project` when `project` has a project marker.
pub(super) fn uncatalogued_project_map(
    project: &Path,
    load_frames: bool,
) -> Result<Option<(String, String, Option<PreparedScene>)>, String> {
    if !has_project_marker(project) {
        return Ok(None);
    }
    let aux = scan_project_auxiliary(project);
    let manifest_opt = match find_content_manifest(project) {
        Some(path) => {
            let bytes = std::fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            Some((path.clone(), parse_content_manifest(&path, &bytes)?))
        }
        None => None,
    };
    let has_content = !aux.materials.is_empty()
        || !aux.gltfs.is_empty()
        || !aux.prefabs.is_empty()
        || !aux.terrains.is_empty()
        || !aux.vfx.is_empty()
        || manifest_opt.is_some();
    if !has_content {
        return Ok(None);
    }
    let mut hasher = blake3::Hasher::new();
    for list in [&aux.materials, &aux.prefabs, &aux.terrains, &aux.vfx] {
        for p in list {
            let bytes = std::fs::read(p).unwrap_or_default();
            hash_entry(&mut hasher, &rel_key(project, p), &bytes);
        }
    }
    for p in &aux.gltfs {
        let json = gltf_json(p).unwrap_or_default();
        hash_entry(&mut hasher, &format!("gltf:{}", rel_key(project, p)), &json);
    }
    if let Some((path, _)) = &manifest_opt {
        let bytes = std::fs::read(path).unwrap_or_default();
        hash_entry(&mut hasher, "prepare-content.ron", &bytes);
    }
    let fp = hasher.finalize().to_hex().to_string();
    if !load_frames {
        return Ok(Some(("project/content".to_string(), fp, None)));
    }

    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    regia_render::register_render_types(&mut app);
    app.init_resource::<ExtractedFrame>();
    app.add_systems(
        Render,
        (regia_render::extract_frame, regia_render::extract_morphs).chain(),
    );
    ensure_camera(app.world_mut());
    app.update();

    let mut extra_sources: Vec<(String, String)> = Vec::new();
    for m in &aux.materials {
        extra_sources.push((rel_key(project, m), String::new()));
    }
    for g in &aux.gltfs {
        extra_sources.push((String::new(), rel_key(project, g)));
    }
    let mut has_terrain = !aux.terrains.is_empty();
    let mut has_effects = !aux.vfx.is_empty();
    collect_prefab_sources(
        project,
        &aux.prefabs,
        &mut extra_sources,
        &mut has_terrain,
        &mut has_effects,
    )?;
    if let Some((_, manifest)) = &manifest_opt {
        apply_manifest_sources(
            project,
            manifest,
            &mut extra_sources,
            &mut has_terrain,
            &mut has_effects,
        )?;
    }

    spawn_stand_ins(app.world_mut(), project, extra_sources, BTreeMap::new())?;
    app.update();
    let frame = app.world().resource::<ExtractedFrame>().clone();
    Ok(Some((
        "project/content".to_string(),
        fp,
        Some(PreparedScene {
            frame,
            has_terrain,
            has_effects,
        }),
    )))
}

/// An asset path from a level: absolute stays, else under the project (then `project/assets`).
fn resolve_asset(project: &Path, path: &str) -> PathBuf {
    let normalized = path.replace('\\', "/");
    let raw = Path::new(&normalized);
    if raw.is_absolute() {
        return raw.to_path_buf();
    }
    let direct = project.join(raw);
    if direct.exists() {
        return direct;
    }
    let under_assets = project.join("assets").join(raw);
    if under_assets.exists() {
        under_assets
    } else {
        direct
    }
}

/// Spawns the level headless and returns its extracted frame (one window view; a level without
/// a camera gets one looking at the origin).
#[cfg(test)]
pub(super) fn frame_of(project: &Path, path: &Path) -> Result<ExtractedFrame, String> {
    load_scene(project, path).map(|scene| scene.frame)
}

/// Spawns the level headless, enumerates its materials (including each glTF's own materials when
/// `MeshSource.material` is empty, project prefabs and any `prepare-content.ron` manifest) and
/// reports whether terrain and effects pipelines must also be warmed.
pub(super) fn load_scene(project: &Path, path: &Path) -> Result<PreparedScene, String> {
    let _span = tracing::info_span!("prepare_scene_load", path = %path.display()).entered();
    let scene = regia_scene::level_dir::read_level_source(path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let level_has_terrain = scene_has_terrain(&scene);
    let level_has_effects = scene.entities.iter().any(|entity| {
        entity.components.keys().any(|ty| {
            ty.contains("StaticDecal")
                || ty.contains("VfxEmitter")
                || ty.contains("ParticleEmitter")
                || ty.contains("Decal")
        })
    });
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    regia_render::register_render_types(&mut app);
    app.init_resource::<ExtractedFrame>();
    app.add_systems(
        Render,
        (regia_render::extract_frame, regia_render::extract_morphs).chain(),
    );
    let id = LevelId(Guid::from_u128(0x7072_6570_6172_655f_6d61_7073));
    app.world_mut()
        .resource_mut::<LevelLibrary>()
        .insert(Level::from_scene_file(id, scene));
    open_level(app.world_mut(), id, LoadMode::Replace).map_err(|err| format!("{}: {err}", path.display()))?;
    ensure_camera(app.world_mut());
    app.update();
    let world_has_terrain = app
        .world()
        .get_resource::<regia_scene::level::LevelSettings>()
        .is_some_and(|s| s.terrain.is_some());

    let aux = scan_project_auxiliary(project);
    let mut has_terrain = level_has_terrain || world_has_terrain || !aux.terrains.is_empty();
    let mut has_effects = level_has_effects || !aux.vfx.is_empty();
    let mut extra_sources: Vec<(String, String)> = Vec::new();
    collect_prefab_sources(
        project,
        &aux.prefabs,
        &mut extra_sources,
        &mut has_terrain,
        &mut has_effects,
    )?;
    if let Some(manifest_path) = find_content_manifest(project) {
        let bytes =
            std::fs::read(&manifest_path).map_err(|err| format!("{}: {err}", manifest_path.display()))?;
        let manifest = parse_content_manifest(&manifest_path, &bytes)?;
        apply_manifest_sources(
            project,
            &manifest,
            &mut extra_sources,
            &mut has_terrain,
            &mut has_effects,
        )?;
    }

    resolve_meshes(app.world_mut(), project, extra_sources)?;
    app.update();
    let frame = app.world().resource::<ExtractedFrame>().clone();
    if frame.window_views().is_empty() {
        return Err(format!("{}: the level draws no window view", path.display()));
    }
    Ok(PreparedScene {
        frame,
        has_terrain,
        has_effects,
    })
}

fn apply_manifest_sources(
    project: &Path,
    manifest: &PrepareContentManifest,
    sources: &mut Vec<(String, String)>,
    has_terrain: &mut bool,
    has_effects: &mut bool,
) -> Result<(), String> {
    *has_terrain |= manifest.terrain;
    *has_effects |= manifest.effects;
    for mat in &manifest.materials {
        let resolved = resolve_asset(project, mat);
        if !resolved.is_file() {
            return Err(format!("prepare-content.ron: missing material {mat}"));
        }
        sources.push((mat.clone(), String::new()));
    }
    for mesh in &manifest.meshes {
        let resolved = resolve_asset(project, mesh);
        if !resolved.is_file() {
            return Err(format!("prepare-content.ron: missing mesh {mesh}"));
        }
        sources.push((String::new(), mesh.clone()));
    }
    let prefab_paths: Vec<PathBuf> = manifest
        .prefabs
        .iter()
        .map(|rel| {
            let resolved = resolve_asset(project, rel);
            if !resolved.is_file() {
                return Err(format!("prepare-content.ron: missing prefab {rel}"));
            }
            Ok(resolved)
        })
        .collect::<Result<_, String>>()?;
    collect_prefab_sources(project, &prefab_paths, sources, has_terrain, has_effects)
}

fn collect_prefab_sources(
    project: &Path,
    prefabs: &[PathBuf],
    sources: &mut Vec<(String, String)>,
    has_terrain: &mut bool,
    has_effects: &mut bool,
) -> Result<(), String> {
    for prefab in prefabs {
        let Ok(text) = std::fs::read_to_string(prefab) else {
            continue;
        };
        if let Ok(scene) = regia_scene::format::SceneFile::from_ron_str(&text) {
            if scene_has_terrain(&scene) {
                *has_terrain = true;
            }
            for entity in &scene.entities {
                for (ty, val) in &entity.components {
                    if ty.contains("StaticDecal")
                        || ty.contains("VfxEmitter")
                        || ty.contains("ParticleEmitter")
                        || ty.contains("Decal")
                    {
                        *has_effects = true;
                    }
                    if ty.ends_with("MeshSource")
                        && let Ok(ms) = ron::from_str::<MeshSourceRon>(val.get_ron())
                    {
                        sources.push((ms.material, ms.mesh));
                    }
                }
            }
        } else {
            // Best-effort fallback for non-SceneFile prefab wrappers: extract quoted refs.
            for mat in material_refs(&text) {
                if resolve_asset(project, &mat).is_file() {
                    sources.push((mat, String::new()));
                }
            }
            for mesh in gltf_refs(&text) {
                if resolve_asset(project, &mesh).is_file() {
                    sources.push((String::new(), mesh));
                }
            }
        }
    }
    Ok(())
}

/// One stand-in quad per distinct `MeshSource` material (or each glTF's own materials when
/// `MeshSource.material` is empty), unparented, 5 m in front of the first camera, so every
/// material is in view of the warm frame whatever the level's layout. Skinned and morphed glTFs
/// also spawn skinned and morphed stand-ins for each of their materials.
fn resolve_meshes(
    world: &mut World,
    project: &Path,
    extra_sources: Vec<(String, String)>,
) -> Result<(), String> {
    let mut query = world.query_filtered::<
        (&MeshSource, Option<&regia_scene::entity_data::EmbeddedAssets>),
        Without<MeshRenderer>,
    >();
    // An `embedded:<name>` material is text stored in its own entity, so two entities can hold the
    // same name with different text: each distinct text gets its own key.
    let mut embedded: BTreeMap<String, String> = BTreeMap::new();
    let mut sources: Vec<(String, String)> = query
        .iter(world)
        .map(|(source, assets)| {
            let material = match regia_scene::entity_data::embedded_name(&source.material) {
                Some(name) => {
                    let text = assets.and_then(|a| a.get(name)).unwrap_or_default();
                    let key = embedded
                        .iter()
                        .find(|(key, known)| {
                            known.as_str() == text
                                && key.rsplit_once('#').map(|(material, _)| material)
                                    == Some(source.material.as_str())
                        })
                        .map(|(key, _)| key.clone())
                        .unwrap_or_else(|| format!("{}#{}", source.material, embedded.len()));
                    embedded.insert(key.clone(), text.to_owned());
                    key
                }
                None => source.material.clone(),
            };
            (material, source.mesh.clone())
        })
        .collect();
    sources.extend(extra_sources);
    spawn_stand_ins(world, project, sources, embedded)
}

fn spawn_stand_ins(
    world: &mut World,
    project: &Path,
    sources: Vec<(String, String)>,
    embedded: BTreeMap<String, String>,
) -> Result<(), String> {
    let quad = Arc::new(stand_in_quad());
    let skinned_quad = Arc::new(skinned(stand_in_quad()));
    let mut names = BTreeSet::new();
    let mut skinned_names = BTreeSet::new();
    let mut morphed_names = BTreeSet::new();
    let mut gltf_cache: BTreeMap<String, GltfInfo> = BTreeMap::new();
    let mut gltf_materials: BTreeMap<String, Arc<CpuMaterial>> = BTreeMap::new();

    for (material, mesh) in sources {
        let info = gltf_cache
            .entry(mesh.clone())
            .or_insert_with(|| gltf_inspect(project, &mesh));
        let skin = info.skinned;
        let morph = info.morphed;
        if material.is_empty() && !info.materials.is_empty() {
            for (idx, mat) in info.materials.iter().enumerate() {
                let key = format!("gltf:{mesh}#{idx}");
                gltf_materials
                    .entry(key.clone())
                    .or_insert_with(|| Arc::clone(mat));
                if skin {
                    skinned_names.insert(key.clone());
                }
                if morph {
                    morphed_names.insert(key.clone());
                }
                names.insert(key);
            }
        } else {
            if skin {
                skinned_names.insert(material.clone());
            }
            if morph {
                morphed_names.insert(material.clone());
            }
            names.insert(material);
        }
    }

    let anchor = anchor_in_view(world);
    let mut materials: BTreeMap<String, Arc<CpuMaterial>> = BTreeMap::new();
    let mut material = |name: &str| -> Result<Arc<CpuMaterial>, String> {
        if let Some(m) = gltf_materials.get(name) {
            return Ok(Arc::clone(m));
        }
        if let Some(m) = materials.get(name) {
            return Ok(Arc::clone(m));
        }
        let m = Arc::new(match embedded.get(name) {
            Some(text) if text.is_empty() => LabMaterial::default(),
            Some(text) => standard_material(name, text.as_bytes())?,
            None if name.is_empty() => LabMaterial::default(),
            None => load_material(project, name)?,
        });
        materials.insert(name.to_owned(), Arc::clone(&m));
        Ok(m)
    };
    // Side by side, 0.1 m apart: all in view, none hiding another's draw.
    let place = |index: usize| {
        let transform =
            Transform::from_translation(anchor + regia_core::math::Vec3::new(index as f32 * 0.1, 0.0, 0.0));
        (transform, GlobalTransform(transform.compute_affine()))
    };
    let mut index = 0usize;
    for name in &names {
        let (transform, global) = place(index);
        index += 1;
        world.spawn((
            transform,
            global,
            MeshRenderer::new(Arc::clone(&quad), material(name)?),
        ));
    }
    for name in &skinned_names {
        let (transform, global) = place(index);
        index += 1;
        world.spawn((
            transform,
            global,
            MeshRenderer::new(Arc::clone(&skinned_quad), material(name)?),
            regia_render::SkinJoints {
                palette: vec![regia_render::JointMatrix::identity()],
            },
        ));
    }
    if !morphed_names.is_empty() {
        let target = regia_asset::CpuMorphTarget {
            name: "stand_in".into(),
            vertex_indices: vec![0],
            position_deltas: vec![[0.0, 0.1, 0.0]],
            normal_deltas: Vec::new(),
            tangent_deltas: Vec::new(),
        };
        let targets = Arc::new(
            regia_render::MorphTargets::new(&quad.vertices, &[target])
                .map_err(|err| format!("stand-in morph target: {err}"))?,
        );
        for name in &morphed_names {
            let (transform, global) = place(index);
            index += 1;
            world.spawn((
                transform,
                global,
                MeshRenderer::new(Arc::clone(&quad), material(name)?),
                regia_render::MeshMorphTargets::new(Arc::clone(&targets)),
                regia_scene::components::MorphWeights(vec![1.0]),
            ));
        }
    }
    Ok(())
}

/// Deformation flags and deduplicated pipeline-relevant materials parsed from a glTF/GLB JSON.
#[derive(Default)]
struct GltfInfo {
    skinned: bool,
    morphed: bool,
    materials: Vec<Arc<CpuMaterial>>,
}

/// Reads skinning, morph targets, and distinct glTF materials from a `.gltf` or `.glb` JSON
/// chunk without decoding external buffers or images.
fn gltf_inspect(project: &Path, mesh: &str) -> GltfInfo {
    if mesh.is_empty() || mesh.starts_with("builtin:") {
        return GltfInfo::default();
    }
    let Some(json) = gltf_json(&resolve_asset(project, mesh)) else {
        return GltfInfo::default();
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&json) else {
        return GltfInfo::default();
    };
    let non_empty = |v: Option<&serde_json::Value>| {
        v.and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty())
    };
    let skinned = non_empty(doc.get("skins"));
    let morphed = doc
        .get("meshes")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|meshes| {
            meshes.iter().any(|m| {
                m.get("primitives")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|ps| ps.iter().any(|p| non_empty(p.get("targets"))))
            })
        });
    let mut materials = Vec::new();
    let mut seen_signatures = BTreeSet::new();
    if let Some(mats) = doc.get("materials").and_then(serde_json::Value::as_array) {
        for entry in mats {
            let mat = gltf_json_material(entry);
            let sig = material_pipeline_signature(&mat);
            if seen_signatures.insert(sig) {
                materials.push(Arc::new(mat));
            }
        }
    }
    GltfInfo {
        skinned,
        morphed,
        materials,
    }
}

/// Pipeline-affecting signature of a [`LabMaterial`] for deduplicating glTF stand-in quads.
fn material_pipeline_signature(mat: &LabMaterial) -> (u32, bool, bool, bool, bool, bool, u8) {
    let tex_bits = u8::from(mat.albedo.is_some())
        | (u8::from(mat.normal_map.is_some()) << 1)
        | (u8::from(mat.occlusion_map.is_some()) << 2)
        | (u8::from(mat.emissive_map.is_some()) << 3);
    (
        mat.alpha_mode,
        mat.double_sided,
        mat.unlit,
        mat.transmission > 0.0,
        mat.thin_film.is_on(),
        mat.hard_surface.clearcoat > 0.0,
        tex_bits,
    )
}

/// Converts a glTF 2.0 material JSON object into a [`LabMaterial`] with 1×1 stand-in textures,
/// preserving every pipeline-selecting property (alpha mode, culling, unlit, transmission,
/// thin-film iridescence, clearcoat and texture slots).
fn gltf_json_material(entry: &serde_json::Value) -> LabMaterial {
    let mut mat = LabMaterial::default();
    if let Some(mode) = entry.get("alphaMode").and_then(serde_json::Value::as_str) {
        mat.alpha_mode = match mode {
            "MASK" => ALPHA_MASK,
            "BLEND" => ALPHA_BLEND,
            _ => ALPHA_OPAQUE,
        };
    }
    if let Some(cutoff) = entry.get("alphaCutoff").and_then(serde_json::Value::as_f64) {
        mat.alpha_cutoff = cutoff as f32;
    }
    if let Some(ds) = entry.get("doubleSided").and_then(serde_json::Value::as_bool) {
        mat.double_sided = ds;
    }
    if let Some(pbr) = entry.get("pbrMetallicRoughness") {
        if let Some(color) = pbr.get("baseColorFactor").and_then(serde_json::Value::as_array)
            && color.len() == 4
        {
            for (i, v) in color.iter().enumerate() {
                if let Some(f) = v.as_f64() {
                    mat.base_color[i] = f as f32;
                }
            }
        }
        if let Some(m) = pbr.get("metallicFactor").and_then(serde_json::Value::as_f64) {
            mat.metallic = m as f32;
        }
        if let Some(r) = pbr.get("roughnessFactor").and_then(serde_json::Value::as_f64) {
            mat.roughness = r as f32;
        }
        if pbr.get("baseColorTexture").is_some() {
            mat.albedo = Some(stand_in_texture());
        }
        if pbr.get("metallicRoughnessTexture").is_some() {
            mat.occlusion_map = Some(stand_in_texture());
            mat.orm_packed = true;
        }
    }
    if entry.get("normalTexture").is_some() {
        mat.normal_map = Some(stand_in_texture());
    }
    if entry.get("occlusionTexture").is_some() && mat.occlusion_map.is_none() {
        mat.occlusion_map = Some(stand_in_texture());
    }
    if entry.get("emissiveTexture").is_some() {
        mat.emissive_map = Some(stand_in_texture());
    }
    if let Some(em) = entry.get("emissiveFactor").and_then(serde_json::Value::as_array)
        && em.len() == 3
    {
        for (i, v) in em.iter().enumerate() {
            if let Some(f) = v.as_f64() {
                mat.emissive[i] = f as f32;
            }
        }
    }
    if let Some(ext) = entry.get("extensions") {
        if ext.get("KHR_materials_unlit").is_some() {
            mat.unlit = true;
        }
        if let Some(trans) = ext.get("KHR_materials_transmission") {
            let factor = trans
                .get("transmissionFactor")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32;
            let has_tex = trans.get("transmissionTexture").is_some();
            if factor > 0.0 || has_tex {
                mat.transmission = factor.max(0.5);
            }
        }
        if let Some(ior_ext) = ext.get("KHR_materials_ior")
            && let Some(ior) = ior_ext.get("ior").and_then(serde_json::Value::as_f64)
        {
            mat.ior = ior as f32;
        }
        if let Some(irid) = ext.get("KHR_materials_iridescence") {
            let factor = irid
                .get("iridescenceFactor")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32;
            let has_tex = irid.get("iridescenceTexture").is_some();
            if factor > 0.0 || has_tex {
                let ior = irid
                    .get("iridescenceIor")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(1.3) as f32;
                let tmin = irid
                    .get("iridescenceThicknessMinimum")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(100.0) as f32;
                let tmax = irid
                    .get("iridescenceThicknessMaximum")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(400.0) as f32;
                mat.thin_film = ThinFilmFactors {
                    factor: factor.max(0.5),
                    ior,
                    thickness_min: tmin,
                    thickness_max: tmax,
                };
            }
        }
        if let Some(cc) = ext.get("KHR_materials_clearcoat") {
            let factor = cc
                .get("clearcoatFactor")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32;
            let has_tex = cc.get("clearcoatTexture").is_some();
            if factor > 0.0 || has_tex {
                mat.hard_surface.clearcoat = factor.max(0.5);
            }
        }
    }
    mat
}

/// Largest glTF JSON the loader reads (a binary glTF's buffers are never read).
const MAX_GLTF_JSON: u64 = 64 << 20;

/// The JSON of a glTF file: a `.gltf` file's text, or a binary glTF's JSON chunk (12-byte header
/// `glTF`/version/length, then the chunk's length, `JSON` and the text), read without its buffers.
fn gltf_json(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = Vec::with_capacity(20);
    (&mut file).take(20).read_to_end(&mut header).ok()?;
    if header.len() == 20 && header[0..4] == *b"glTF" {
        if header[16..20] != *b"JSON" {
            return None;
        }
        let len = u64::from(u32::from_le_bytes([
            header[12], header[13], header[14], header[15],
        ]));
        if len > MAX_GLTF_JSON {
            return None;
        }
        let mut json = Vec::new();
        file.take(len).read_to_end(&mut json).ok()?;
        return Some(json);
    }
    let mut text = header;
    file.take(MAX_GLTF_JSON).read_to_end(&mut text).ok()?;
    Some(text)
}

/// `mesh` with every vertex bound to joint 0 at full weight (the skinned vertex path).
fn skinned(mut mesh: CpuMesh) -> CpuMesh {
    for v in &mut mesh.vertices {
        v.joints = [0; 4];
        v.weights = [1.0, 0.0, 0.0, 0.0];
    }
    mesh
}

/// 5 m in front of the first camera (the origin without one).
fn anchor_in_view(world: &mut World) -> regia_core::math::Vec3 {
    let mut cameras = world.query::<(&regia_render::Camera, &GlobalTransform)>();
    cameras.iter(world).min_by_key(|(camera, _)| camera.order).map_or(
        regia_core::math::Vec3::ZERO,
        |(_, global)| {
            let forward = regia_core::math::Vec3::from(global.0.matrix3 * regia_core::math::Vec3A::NEG_Z);
            regia_core::math::Vec3::from(global.0.translation) + forward.normalize_or_zero() * 5.0
        },
    )
}

/// A level without a camera still warms its materials: one camera at (0, 3, 6) looking down -Z.
fn ensure_camera(world: &mut World) {
    let mut cameras = world.query::<&regia_render::Camera>();
    if cameras.iter(world).next().is_some() {
        return;
    }
    let transform = Transform::from_translation(regia_core::math::Vec3::new(0.0, 3.0, 6.0));
    world.spawn((
        transform,
        GlobalTransform(transform.compute_affine()),
        regia_render::Camera::default(),
    ));
}

/// A 2 m quad on XZ facing +Y, in the vertex layout of every static mesh.
fn stand_in_quad() -> CpuMesh {
    let corners = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
    CpuMesh {
        vertices: corners
            .into_iter()
            .zip(uvs)
            .map(|(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 1.0, 0.0], uv))
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
    }
}

/// A 1×1 stand-in image: pipelines do not depend on texture contents.
fn stand_in_texture() -> LabTexture {
    LabTexture {
        width: 1,
        height: 1,
        rgba: vec![128, 128, 255, 255],
    }
}

/// The file a `parent` reference in the instance at `naming` names: next to it when that file
/// exists, else under the project ([`resolve_asset`]).
fn instance_parent_file(project: &Path, naming: &Path, reference: &str) -> PathBuf {
    match naming.parent().map(|dir| dir.join(reference)) {
        Some(sibling) if sibling.exists() => sibling,
        _ => resolve_asset(project, reference),
    }
}

/// A standard material (`.material.ron`) from its text, with stand-in textures; `name` names it
/// in errors.
fn standard_material(name: &str, bytes: &[u8]) -> Result<CpuMaterial, String> {
    let stand_in = |present: bool| present.then(stand_in_texture);
    let asset =
        regia_asset::MaterialAssetRon::from_ron(bytes).map_err(|err| format!("material {name}: {err}"))?;
    let base = ResolvedBaseMaps {
        albedo: stand_in(asset.base.base_color_map.is_some()),
        normal: stand_in(asset.base.normal_map.is_some()),
        occlusion: stand_in(asset.base.orm_map.is_some()),
        emissive: stand_in(asset.base.emissive_map.is_some()),
    };
    let film = asset.thin_film.as_ref();
    let maps = AuthoredSurfaceMaps {
        thin_film_coverage: stand_in(film.is_some_and(|f| f.factor_map.is_some())),
        thin_film_thickness: stand_in(film.is_some_and(|f| f.thickness_map.is_some())),
        weathering_mask: stand_in(asset.weathering.as_ref().is_some_and(|w| w.mask.is_some())),
        bent_normal: stand_in(asset.bent_normal_map.is_some()),
        ..AuthoredSurfaceMaps::default()
    };
    Ok(LabMaterial::from_authored_resolved(name, &asset, base, maps))
}

/// A material file as the game draws it, with stand-in textures.
fn load_material(project: &Path, material: &str) -> Result<CpuMaterial, String> {
    let path = resolve_asset(project, material);
    let name = path.display().to_string();
    let lower = name.to_ascii_lowercase();
    let bytes = std::fs::read(&path).map_err(|err| format!("material {name}: {err}"))?;
    if lower.ends_with(".material.ron") {
        return standard_material(&name, &bytes);
    }
    let text = String::from_utf8(bytes).map_err(|err| format!("material {name}: {err}"))?;
    let (graph, instance) = if lower.ends_with(".matgraph.ron") {
        let graph = regia_matgraph::MaterialGraph::from_ron(&text)
            .map_err(|err| format!("material {name}: {err}"))?;
        (graph, None)
    } else if lower.ends_with(".matinst.ron") {
        let own = regia_matgraph::MaterialInstance::from_ron(&text)
            .map_err(|err| format!("material {name}: {err}"))?;
        // A parent that is itself an instance merges through the chain (ADR-10485; RF-024,
        // ADR-10615). Each reference resolves next to the file that names it, then under the
        // project, as the graph parent always did.
        let mut naming = path.clone();
        let instance = regia_matgraph::instance::resolve_chain(&own, &name, &mut |reference| {
            let file = instance_parent_file(project, &naming, reference);
            let loaded = std::fs::read_to_string(&file)
                .map_err(|err| err.to_string())
                .and_then(|text| {
                    regia_matgraph::MaterialInstance::from_ron(&text).map_err(|err| err.to_string())
                })
                .map_err(|message| regia_matgraph::InstanceError::Parent {
                    path: file.display().to_string(),
                    message,
                })?;
            naming = file;
            Ok(loaded)
        })
        .map_err(|err| format!("material {name}: {} ({})", err, err.code()))?;
        let parent = instance_parent_file(project, &naming, &instance.parent);
        let parent_text = std::fs::read_to_string(&parent)
            .map_err(|err| format!("material {}: {err}", parent.display()))?;
        let graph = regia_matgraph::MaterialGraph::from_ron(&parent_text)
            .map_err(|err| format!("material {}: {err}", parent.display()))?;
        (graph, Some(instance))
    } else {
        return Err(format!(
            "material {name}: not a material (.material.ron, .matgraph.ron, .matinst.ron)"
        ));
    };
    let no_switches = BTreeMap::new();
    let switches = instance.as_ref().map_or(&no_switches, |i| &i.switches);
    let compiled =
        regia_matgraph::compile_with(&graph, switches).map_err(|err| format!("material {name}: {err}"))?;
    let images: BTreeMap<String, LabTexture> = graph
        .textures
        .iter()
        .map(|decl| (decl.name.clone(), stand_in_texture()))
        .collect();
    match &instance {
        Some(instance) => regia_matgraph::instance_material(&graph, &compiled, instance, &images, 0.0),
        None => regia_matgraph::lab_material(
            &graph,
            &compiled,
            regia_matgraph::default_params(&graph, 0.0),
            &images,
        ),
    }
    .map_err(|err| format!("material {name}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_names_drop_the_project_and_the_level_suffix() {
        let project = Path::new("/game");
        assert_eq!(
            map_name(project, Path::new("/game/levels/forest.level.ron")),
            "levels/forest"
        );
        assert_eq!(
            map_name(project, Path::new("/game/levels/canyon.level.d")),
            "levels/canyon"
        );
        assert_eq!(map_name(project, Path::new("/elsewhere/bore.level.ron")), "bore");
    }

    #[test]
    fn material_refs_are_the_quoted_material_paths() {
        let text = r#"(mesh: "assets/rock.gltf", material: "assets/rock.material.ron"), (material: "g.MATGRAPH.ron")"#;
        assert_eq!(
            material_refs(text),
            vec!["assets/rock.material.ron", "g.MATGRAPH.ron"]
        );
    }

    /// RF-024 (ADR-10615): `prepare` draws an instance whose parent is another instance with the
    /// chain's graph and both levels' overrides (the child's winning); a ring is refused with
    /// `instance_cycle`. The parent instance is not parsed as a graph.
    #[test]
    fn an_instance_of_an_instance_loads_through_the_chain() {
        let root = regia_test_utils::unique_temp_dir("prepare-matinst-chain");
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("dir")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "assets/m/base.matgraph.ron",
            r#"(format_version: 2, name: "base",
                params: [(name: "tint", value: Color((0.5, 0.5, 0.5))), (name: "rough", value: Float(0.7))],
                nodes: { "tint": Param("tint"), "r": Param("rough") },
                output: (base_color: Some("tint"), roughness: Some("r")))"#,
        );
        // The parent sits next to the graph and names it as a sibling; the child lives elsewhere.
        write(
            "assets/m/warm.matinst.ron",
            r#"(format_version: 3, parent: "base.matgraph.ron",
                params: { "tint": Color((1.0, 0.0, 0.0)), "rough": Float(0.9) })"#,
        );
        write(
            "assets/props/warm_wet.matinst.ron",
            r#"(format_version: 3, parent: "assets/m/warm.matinst.ron", params: { "rough": Float(0.1) })"#,
        );
        let material =
            load_material(&root, "assets/props/warm_wet.matinst.ron").unwrap_or_else(|e| panic!("{e}"));
        let graph = material.surface_graph.as_ref().expect("a graph material");
        assert_eq!(
            graph.params[1],
            [1.0, 0.0, 0.0, 0.0],
            "the parent instance's tint"
        );
        assert_eq!(
            graph.params[2],
            [0.1, 0.0, 0.0, 0.0],
            "the child's roughness wins"
        );

        write(
            "assets/a.matinst.ron",
            r#"(format_version: 3, parent: "b.matinst.ron")"#,
        );
        write(
            "assets/b.matinst.ron",
            r#"(format_version: 3, parent: "a.matinst.ron")"#,
        );
        let err = load_material(&root, "assets/a.matinst.ron")
            .err()
            .unwrap_or_default();
        assert!(err.contains("instance_cycle"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
