// SPDX-License-Identifier: MPL-2.0
//! Draws the meshes a level names (ADR-16819, `book/agents/scene-render.md`).
//!
//! A level stores [`MeshSource`]: a path, not geometry. [`resolve`] turns every one into
//! [`MeshRenderer`]s: the built-in shapes from their generators, a glTF through the project's cooked
//! cache. What it cannot draw is an error that names the entity's mesh, never a missing object in the
//! picture.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use regia::prelude::*;
use regia_asset::{AssetId, AssetServer, AssetServerSettings};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};
use regia_core::math::{Mat4, Vec3};
use regia_ecs::prelude::{ChildOf, Without};
use regia_render::cooked_model::{load_cooked_model, load_cooked_standard_material};
use regia_render::lightmap::MeshPartOf;
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshRenderer, MeshSource, box_mesh, uv_sphere};
use regia_scene::layers::LayerParked;
use regia_scene::{GlobalTransform, Transform};

/// Why a level's meshes cannot be drawn: a lowercase code of `book/agents/scene-render.md` and the
/// reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshError {
    /// `scene_mesh_not_found`, `scene_mesh_unsupported`, `scene_material_not_found`,
    /// `scene_material_unsupported` or `scene_cook_failed`.
    pub code: &'static str,
    /// What is wrong.
    pub message: String,
}

impl MeshError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// One drawable piece of a model: its geometry, its own material and its place in the model.
#[derive(Clone)]
struct Part {
    mesh: Arc<CpuMesh>,
    material: Arc<CpuMaterial>,
    place: Mat4,
}

/// The models and materials loaded so far, by the path the level gives.
struct Library {
    /// Open once something is read from the cooked cache.
    server: Option<AssetServer>,
    /// What the cook could not import, by source path.
    cook_errors: Vec<(String, String)>,
    models: BTreeMap<String, Vec<Part>>,
    materials: BTreeMap<String, Arc<CpuMaterial>>,
}

/// Gives every [`MeshSource`] of `world` its renderers. A part is a child of its owner, so it
/// follows the owner's transform and visibility. Cooks the project first when a source is a file.
///
/// # Errors
/// The first mesh or material that is missing, does not load, or is of a kind this process does not
/// draw.
pub fn resolve(world: &mut World, project: &Path) -> Result<(), MeshError> {
    // A parked layer is hidden, so its meshes are not loaded.
    let mut query = world.query_filtered::<(Entity, &MeshSource), Without<LayerParked>>();
    let mut sources: Vec<(Entity, MeshSource)> = query
        .iter(world)
        .map(|(owner, source)| (owner, source.clone()))
        .collect();
    // An empty reference draws nothing in the editor either.
    sources.retain(|(_, source)| !source.mesh.trim().is_empty());
    let mut library = Library {
        server: None,
        cook_errors: Vec::new(),
        models: BTreeMap::new(),
        materials: BTreeMap::new(),
    };
    for (owner, source) in sources {
        let parts = library.model(project, &source.mesh)?;
        let material = library.material(project, &source.material)?;
        for (index, part) in parts.into_iter().enumerate() {
            let (scale, rotation, translation) = part.place.to_scale_rotation_translation();
            let place = Transform {
                translation,
                rotation,
                scale,
            };
            world.spawn((
                MeshRenderer::new(part.mesh, material.clone().unwrap_or(part.material)),
                place,
                GlobalTransform::default(),
                regia_scene::components::Visibility::Inherited,
                MeshPartOf {
                    owner,
                    part: u32::try_from(index).unwrap_or(u32::MAX),
                },
                ChildOf(owner),
            ));
        }
    }
    Ok(())
}

impl Library {
    fn model(&mut self, project: &Path, path: &str) -> Result<Vec<Part>, MeshError> {
        if let Some(parts) = self.models.get(path) {
            return Ok(parts.clone());
        }
        let parts = match built_in(path) {
            Some(mesh) => vec![Part {
                mesh: Arc::new(mesh),
                material: Arc::default(),
                place: Mat4::IDENTITY,
            }],
            None => self.cooked_model(project, path)?,
        };
        self.models.insert(path.to_string(), parts.clone());
        Ok(parts)
    }

    fn cooked_model(&mut self, project: &Path, path: &str) -> Result<Vec<Part>, MeshError> {
        let id = self.id(project, "mesh", path)?;
        let cook_error = self.cook_error(path);
        let draws = load_cooked_model(self.server(project)?, id).map_err(|e| {
            MeshError::new(
                "scene_mesh_not_found",
                format!("mesh {path}: {}", cook_error.unwrap_or_else(|| e.to_string())),
            )
        })?;
        let materials: Vec<Arc<CpuMaterial>> = draws.materials.into_iter().map(Arc::new).collect();
        let mut parts = Vec::with_capacity(draws.meshes.len());
        for mesh in draws.meshes {
            if !mesh.joints.is_empty() {
                return Err(MeshError::new(
                    "scene_mesh_unsupported",
                    format!("mesh {path} is skinned; the headless scene render draws rigid meshes"),
                ));
            }
            parts.push(Part {
                material: materials.get(mesh.material).cloned().unwrap_or_default(),
                place: Mat4::from_cols_array_2d(&mesh.model),
                mesh: Arc::new(CpuMesh {
                    vertices: mesh.vertices,
                    indices: mesh.indices,
                }),
            });
        }
        Ok(parts)
    }

    /// The override a source names; `None` keeps the model's own materials.
    fn material(&mut self, project: &Path, path: &str) -> Result<Option<Arc<CpuMaterial>>, MeshError> {
        if path.trim().is_empty() {
            return Ok(None);
        }
        if let Some(material) = self.materials.get(path) {
            return Ok(Some(Arc::clone(material)));
        }
        if !path.ends_with(".material.ron") {
            return Err(MeshError::new(
                "scene_material_unsupported",
                format!("material {path}: the headless scene render draws .material.ron materials"),
            ));
        }
        let id = self.id(project, "material", path)?;
        let cook_error = self.cook_error(path);
        let material = load_cooked_standard_material(self.server(project)?, id).map_err(|e| {
            MeshError::new(
                "scene_material_not_found",
                format!("material {path}: {}", cook_error.unwrap_or_else(|| e.to_string())),
            )
        })?;
        let material = Arc::new(material);
        self.materials.insert(path.to_string(), Arc::clone(&material));
        Ok(Some(material))
    }

    /// The asset a level's path names. Levels store it from the project root or from `assets/`.
    fn id(&mut self, project: &Path, kind: &str, path: &str) -> Result<AssetId, MeshError> {
        let cook_error = {
            self.server(project)?;
            self.cook_error(path)
        };
        let server = self.server(project)?;
        server
            .id_for_path(path)
            .or_else(|| server.id_for_path(&format!("assets/{path}")))
            .ok_or_else(|| {
                let code = if kind == "mesh" {
                    "scene_mesh_not_found"
                } else {
                    "scene_material_not_found"
                };
                let why = cook_error.unwrap_or_else(|| "no such asset in the project".to_string());
                MeshError::new(code, format!("{kind} {path}: {why}"))
            })
    }

    fn cook_error(&self, path: &str) -> Option<String> {
        self.cook_errors
            .iter()
            .find(|(source, _)| source.trim_start_matches("assets/") == path.trim_start_matches("assets/"))
            .map(|(_, error)| error.clone())
    }

    /// The project's cooked assets, brought up to date the first time.
    fn server(&mut self, project: &Path) -> Result<&mut AssetServer, MeshError> {
        if self.server.is_none() {
            let failed = |e: String| MeshError::new("scene_cook_failed", e);
            // One bad asset does not stop a render that does not use it: its error is kept, and
            // reported when the level asks for that asset.
            self.cook_errors = cook_project(CookOptions::for_host(project.to_path_buf()))
                .map_err(|e| failed(e.to_string()))?
                .errors;
            let server = AssetServer::open(AssetServerSettings {
                project_root: project.to_path_buf(),
                platform: host_platform().to_string(),
                content_dir: None,
            })
            .map_err(|e| failed(e.to_string()))?;
            self.server = Some(server);
        }
        self.server
            .as_mut()
            .ok_or_else(|| MeshError::new("scene_cook_failed", "the cooked assets did not open"))
    }
}

/// A built-in shape, with the sizes [`MeshSource`] documents.
fn built_in(path: &str) -> Option<CpuMesh> {
    let (vertices, indices) = match path {
        MeshSource::BUILTIN_CUBE => box_mesh([0.5; 3]),
        MeshSource::BUILTIN_SPHERE => uv_sphere(0.5, 32, 16),
        MeshSource::BUILTIN_PLANE => {
            let corner = |x: f32, z: f32| {
                LabVertex::from_pos_normal_uv([x, 0.0, z], Vec3::Y.to_array(), [x + 0.5, z + 0.5])
            };
            (
                vec![
                    corner(-0.5, -0.5),
                    corner(-0.5, 0.5),
                    corner(0.5, 0.5),
                    corner(0.5, -0.5),
                ],
                vec![0, 1, 2, 0, 2, 3],
            )
        }
        _ => return None,
    };
    Some(CpuMesh { vertices, indices })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn world_with(mesh: &str, material: &str) -> (World, Entity) {
        let mut world = World::new();
        let owner = world
            .spawn((Transform::default(), MeshSource::new(mesh, material)))
            .id();
        (world, owner)
    }

    #[test]
    fn every_built_in_shape_gets_a_renderer_that_follows_its_owner() {
        let root = regia_test_utils::unique_temp_dir("scene-meshes-builtin");
        for shape in [
            MeshSource::BUILTIN_CUBE,
            MeshSource::BUILTIN_PLANE,
            MeshSource::BUILTIN_SPHERE,
        ] {
            let (mut world, owner) = world_with(shape, "");
            resolve(&mut world, &root).expect("a built-in shape resolves");
            let mut parts = world.query::<(&MeshRenderer, &ChildOf, &MeshPartOf)>();
            let found: Vec<_> = parts.iter(&world).collect();
            assert_eq!(found.len(), 1, "{shape}");
            let (renderer, parent, part) = found[0];
            assert_eq!((parent.parent(), part.owner, part.part), (owner, owner, 0));
            assert!(renderer.mesh.indices.len() >= 6, "{shape}");
            assert!(
                renderer
                    .mesh
                    .indices
                    .iter()
                    .all(|i| (*i as usize) < renderer.mesh.vertices.len())
            );
        }
        // Nothing was cooked for shapes that need no file.
        assert!(std::fs::read_dir(&root).map_or(true, |mut dir| dir.next().is_none()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unsupported_material_and_a_missing_mesh_are_refused_by_name() {
        let root = regia_test_utils::unique_temp_dir("scene-meshes-refused");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        let (mut world, _) = world_with(MeshSource::BUILTIN_CUBE, "materials/lava.matgraph.ron");
        let error = resolve(&mut world, &root).expect_err("a graph material");
        assert_eq!(error.code, "scene_material_unsupported");
        assert!(error.message.contains("lava.matgraph.ron"), "{error:?}");

        let (mut world, _) = world_with("meshes/gone.gltf", "");
        let error = resolve(&mut world, &root).expect_err("no such mesh");
        assert_eq!(error.code, "scene_mesh_not_found");
        assert!(error.message.contains("meshes/gone.gltf"), "{error:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_without_a_mesh_draws_nothing() {
        let root = regia_test_utils::unique_temp_dir("scene-meshes-empty");
        let (mut world, _) = world_with("", "");
        resolve(&mut world, &root).expect("nothing to resolve");
        assert_eq!(world.query::<&MeshRenderer>().iter(&world).count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}
