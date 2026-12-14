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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia::prelude::*;
use regia_core::id::Guid;
use regia_render::hard_surface::{AuthoredSurfaceMaps, ResolvedBaseMaps};
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, LabMaterial, LabTexture, LabVertex, MeshRenderer, MeshSource,
};
use regia_scene::level::{Level, LevelId, LevelLibrary, LoadMode, open_level};
use regia_scene::{GlobalTransform, Transform};

/// The suffixes a level source carries.
const LEVEL_SUFFIXES: [&str; 2] = [".level.ron", ".level.d"];

/// The map's name in the unit list: the level's path under `project` (or its file name), `/`
/// separated, without the level suffix.
pub(super) fn map_name(project: &Path, path: &Path) -> String {
    let shown = path.strip_prefix(project).unwrap_or(path);
    let mut name = shown.to_string_lossy().replace('\\', "/");
    if path.is_absolute() && shown == path {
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

/// A hash of the level's files (every file of a `.level.d`, in path order) and of the material
/// files they name (blake3, hex). A changed level or material gives another fingerprint.
pub(super) fn fingerprint(project: &Path, path: &Path) -> Result<String, String> {
    let mut files = level_files(path)?;
    if files.is_empty() {
        return Err(format!("{}: no level source here", path.display()));
    }
    files.sort();
    let mut hasher = blake3::Hasher::new();
    let mut materials = std::collections::BTreeSet::new();
    for file in &files {
        let bytes = std::fs::read(file).map_err(|err| format!("{}: {err}", file.display()))?;
        hash_entry(
            &mut hasher,
            &file.strip_prefix(path).unwrap_or(file).to_string_lossy(),
            &bytes,
        );
        materials.extend(material_refs(&String::from_utf8_lossy(&bytes)));
    }
    for material in materials {
        let file = resolve_asset(project, &material);
        // A missing material is the loader's error to report; the hash notes its absence.
        let bytes = std::fs::read(&file).unwrap_or_default();
        hash_entry(&mut hasher, &material, &bytes);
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
pub(super) fn frame_of(project: &Path, path: &Path) -> Result<ExtractedFrame, String> {
    let _span = tracing::info_span!("prepare_scene_load", path = %path.display()).entered();
    let scene = regia_scene::level_dir::read_level_source(path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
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
    resolve_meshes(app.world_mut(), project)?;
    app.update();
    let frame = app.world().resource::<ExtractedFrame>().clone();
    if frame.window_views().is_empty() {
        return Err(format!("{}: the level draws no window view", path.display()));
    }
    Ok(frame)
}

/// One stand-in quad per distinct `MeshSource` material, unparented, 5 m in front of the first
/// camera, so every material is in view of the warm frame whatever the level's layout (a mesh the
/// frame culls would not build its material's pipelines). A material whose glTF source is skinned
/// or morphed also gets a skinned or a morphed quad ([`gltf_deforms`]). The level's own entities
/// keep no renderer.
fn resolve_meshes(world: &mut World, project: &Path) -> Result<(), String> {
    let quad = Arc::new(stand_in_quad());
    let skinned_quad = Arc::new(skinned(stand_in_quad()));
    let mut query = world.query_filtered::<
        (&MeshSource, Option<&regia_scene::entity_data::EmbeddedAssets>),
        Without<MeshRenderer>,
    >();
    // An `embedded:<name>` material is text stored in its own entity, so two entities can hold the
    // same name with different text: each distinct text gets its own key.
    let mut embedded: BTreeMap<String, String> = BTreeMap::new();
    let sources: Vec<(String, String)> = query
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
    let mut names = std::collections::BTreeSet::new();
    let mut skinned_names = std::collections::BTreeSet::new();
    let mut morphed_names = std::collections::BTreeSet::new();
    let mut deforms: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for (material, mesh) in sources {
        let (skin, morph) = *deforms
            .entry(mesh.clone())
            .or_insert_with(|| gltf_deforms(project, &mesh));
        if skin {
            skinned_names.insert(material.clone());
        }
        if morph {
            morphed_names.insert(material.clone());
        }
        names.insert(material);
    }
    let anchor = anchor_in_view(world);
    let mut materials: BTreeMap<String, Arc<CpuMaterial>> = BTreeMap::new();
    let mut material = |name: &str| -> Result<Arc<CpuMaterial>, String> {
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

/// Whether a `MeshSource` mesh is skinned and whether it is morphed: `(skins, morph targets)`
/// from its glTF JSON (`skins`; a primitive's `targets`). Built-ins, unreadable files and other
/// formats read as rigid (a warm that misses them is what the loader did before).
fn gltf_deforms(project: &Path, mesh: &str) -> (bool, bool) {
    if mesh.is_empty() || mesh.starts_with("builtin:") {
        return (false, false);
    }
    let Some(json) = gltf_json(&resolve_asset(project, mesh)) else {
        return (false, false);
    };
    let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&json) else {
        return (false, false);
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
    (skinned, morphed)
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
