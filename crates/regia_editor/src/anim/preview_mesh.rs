// SPDX-License-Identifier: MPL-2.0
//! Session mesh choices and prepared geometry for the animation viewports.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{NOT_FOUND, RpcError};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Mat3, Mat4, Vec3};
use regia_ecs::prelude::*;
use regia_render::{CpuMesh, JointMatrix, LabVertex, MeshRenderer};
use serde_json::{Value, json};

use crate::preview_worker::AsyncPreview;

use super::{PreviewRig, RigSource};

const MAX_VERTICES: usize = 500_000;
const MAX_INDICES: usize = 3_000_000;
const MAX_PARTS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum View {
    Graph,
    Clip,
    BlendSpace,
    Montage,
    RetargetSource,
    RetargetTarget,
}

impl View {
    pub(crate) fn canvas_name(self) -> String {
        match self {
            Self::RetargetSource => tr!(
                "ed-anim-preview-retarget-source",
                "Retarget preview source. Arrow keys orbit, plus and minus zoom."
            ),
            Self::RetargetTarget => tr!(
                "ed-anim-preview-retarget-target",
                "Retarget preview target. Arrow keys orbit, plus and minus zoom."
            ),
            _ => tr!(
                "ed-anim-preview-orbit",
                "Character preview. Arrow keys orbit, plus and minus zoom."
            ),
        }
    }

    fn bones_name(self) -> String {
        match self {
            Self::RetargetSource => tr!("ed-anim-preview-source-bones", "Source bones"),
            Self::RetargetTarget => tr!("ed-anim-preview-target-bones", "Target bones"),
            _ => tr!("ed-anim-preview-bones", "Bones"),
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "graph" => Self::Graph,
            "clip" => Self::Clip,
            "blend_space" => Self::BlendSpace,
            "montage" => Self::Montage,
            "retarget_source" => Self::RetargetSource,
            "retarget_target" => Self::RetargetTarget,
            _ => return None,
        })
    }
}

pub(crate) enum MeshSource {
    Demo,
    Gltf(PathBuf),
    Entity(Vec<Arc<CpuMesh>>),
    None,
}

impl MeshSource {
    pub(crate) fn for_rig(world: &World, rig: &PreviewRig) -> Self {
        match &rig.source {
            RigSource::Demo => Self::Demo,
            RigSource::Gltf(path) => Self::Gltf(path.clone()),
            RigSource::Entity(bits) => {
                Entity::try_from_bits(*bits).map_or(Self::None, |entity| Self::for_entity(world, entity))
            }
        }
    }

    pub(crate) fn for_entity(world: &World, entity: Entity) -> Self {
        let Some(binding) = world.get::<regia_animation::SkinnedMesh>(entity) else {
            return Self::None;
        };
        let same_rig = |part| {
            world
                .get::<regia_animation::SkinnedMesh>(part)
                .is_some_and(|skin| {
                    Arc::ptr_eq(&binding.skeleton, &skin.skeleton) && binding.joints == skin.joints
                })
        };
        let root = world
            .get::<ChildOf>(entity)
            .map(ChildOf::parent)
            .filter(|&parent| world.get::<MeshRenderer>(parent).is_some() && same_rig(parent))
            .unwrap_or(entity);
        let children = world
            .get::<Children>(root)
            .into_iter()
            .flat_map(|children| children.iter());
        let mut parts: Vec<_> = std::iter::once(root)
            .chain(children.take(MAX_PARTS + 1).filter(|&child| same_rig(child)))
            .filter_map(|part| {
                world
                    .get::<MeshRenderer>(part)
                    .map(|renderer| renderer.mesh.clone())
            })
            .collect();
        if root != entity
            && parts.len() <= MAX_PARTS
            && let Some(renderer) = world.get::<MeshRenderer>(entity)
            && !parts.iter().any(|mesh| Arc::ptr_eq(mesh, &renderer.mesh))
        {
            parts.push(renderer.mesh.clone());
        }
        if parts.is_empty() {
            Self::None
        } else {
            Self::Entity(parts)
        }
    }

    fn key(&self, skeleton: u64) -> u64 {
        let mut hash = DefaultHasher::new();
        skeleton.hash(&mut hash);
        std::mem::discriminant(self).hash(&mut hash);
        match self {
            Self::Gltf(path) => path.hash(&mut hash),
            Self::Entity(parts) => {
                for part in parts {
                    let key = regia_render::runtime::mesh_key(part);
                    key.hash(&mut hash);
                    regia_render::runtime::mesh_content_revision(key).hash(&mut hash);
                }
            }
            _ => {}
        }
        hash.finish()
    }

    pub(super) fn prepare(self, skeleton: &Skeleton) -> Result<PreviewMesh, String> {
        match self {
            Self::Demo => demo_mesh(skeleton),
            Self::Gltf(path) => load_gltf(&path, skeleton),
            Self::Entity(parts) => PreviewMesh::new(
                parts,
                skeleton
                    .inverse_bind_matrices
                    .iter()
                    .copied()
                    .enumerate()
                    .collect(),
            ),
            Self::None => Err(tr!(
                "ed-anim-preview-mesh-missing",
                "The rig has no skinned geometry."
            )),
        }
    }
}

fn bind_matrix(bind: &LocalBind) -> Mat4 {
    Mat4::from_scale_rotation_translation(bind.scale, bind.rotation, bind.translation)
}

fn skeleton_key(world: &World, skeleton: &Skeleton) -> u64 {
    let mut hash = DefaultHasher::new();
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_ref())
        .hash(&mut hash);
    skeleton.joint_names.hash(&mut hash);
    skeleton.parents.hash(&mut hash);
    for bind in &skeleton.bind_pose {
        for value in bind_matrix(bind).to_cols_array() {
            value.to_bits().hash(&mut hash);
        }
    }
    hash.finish()
}

type MeshResult = Result<Arc<PreviewMesh>, String>;

#[derive(Default)]
struct Choice {
    asset: Option<(String, Arc<PreviewMesh>)>,
    requested: Option<String>,
    error: Option<String>,
    job: AsyncPreview<MeshResult>,
    next_request: u64,
}

impl Choice {
    fn request(
        &mut self,
        path: String,
        asset: PathBuf,
        skeleton: Arc<Skeleton>,
        ctx: Option<&egui::Context>,
    ) {
        self.next_request = self.next_request.wrapping_add(1);
        self.error = None;
        self.requested = Some(path);
        self.job.request(self.next_request, ctx, move || {
            load_gltf(&asset, &skeleton).map(Arc::new)
        });
    }

    fn poll(&mut self) {
        if let Some((id, result)) = self.job.take()
            && id == self.next_request
            && let Some(path) = self.requested.take()
        {
            match result {
                Ok(mesh) => self.asset = Some((path, mesh)),
                Err(error) => self.error = Some(error),
            }
        }
    }
}

#[derive(Default)]
struct AutomaticMesh {
    job: AsyncPreview<MeshResult>,
    result: Option<MeshResult>,
}

impl AutomaticMesh {
    fn get(
        &mut self,
        key: u64,
        source: MeshSource,
        skeleton: Arc<Skeleton>,
        ctx: Option<&egui::Context>,
    ) -> Option<Arc<PreviewMesh>> {
        if self.job.requested() != Some(key) {
            self.result = None;
        }
        if let Some((id, result)) = self.job.take()
            && id == key
        {
            self.result = Some(result);
        }
        if !matches!(source, MeshSource::None) {
            self.job
                .request(key, ctx, move || source.prepare(&skeleton).map(Arc::new));
        }
        self.result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .cloned()
    }
}

#[derive(Resource, Default)]
struct PreviewMeshes {
    views: HashMap<View, bool>,
    choices: HashMap<u64, Choice>,
    automatic: HashMap<View, AutomaticMesh>,
    context: Option<egui::Context>,
}

pub(crate) struct Appearance {
    pub(crate) view: View,
    pub(crate) mesh: Option<Arc<PreviewMesh>>,
    pub(crate) bones: bool,
    /// Translucent poses drawn with the mesh, such as onion skins.
    pub(crate) ghosts: Vec<Ghost>,
}

/// One translucent copy of the preview mesh in another pose.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ghost {
    /// Object-space joint matrices of the pose.
    pub(crate) globals: Arc<[Mat4]>,
    /// Opaque theme color of the ghost.
    pub(crate) color: egui::Color32,
    /// Coverage in `0..=1`.
    pub(crate) alpha: f32,
}

#[tracing::instrument(target = "regia_editor", skip_all, name = "anim_preview_controls")]
pub(crate) fn controls(
    ui: &mut egui::Ui,
    world: &mut World,
    view: View,
    skeleton: &Arc<Skeleton>,
    source: MeshSource,
) -> Appearance {
    let key = skeleton_key(world, skeleton);
    let id = ui.make_persistent_id(("animation_preview_path", view, key));
    let (mut path, mut bones) = {
        let state = world.get_resource_or_init::<PreviewMeshes>();
        (
            ui.ctx().data(|d| d.get_temp::<String>(id)).unwrap_or_default(),
            state.views.get(&view).copied().unwrap_or(false),
        )
    };
    let mut apply = false;
    let mut reset = false;
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut bones, view.bones_name());
        let label = tr!("ed-anim-preview-mesh-path", "Preview mesh path");
        let text = ui.add(
            egui::TextEdit::singleline(&mut path)
                .id(id)
                .hint_text(label.clone()),
        );
        crate::a11y_audit::name(text, egui::WidgetType::TextEdit, &label);
        apply = ui
            .add_enabled(
                !path.trim().is_empty(),
                egui::Button::new(tr!("ed-anim-preview-use-mesh", "Use mesh")),
            )
            .clicked();
        reset = ui
            .button(tr!("ed-anim-preview-use-rig-mesh", "Use rig mesh"))
            .clicked();
    });
    let resolved = apply.then(|| super::graph_panel::agent_path(world, "path", path.trim()));
    let mut state = world.resource_mut::<PreviewMeshes>();
    state.context.get_or_insert_with(|| ui.ctx().clone());
    state.views.insert(view, bones);
    if reset {
        path.clear();
        state.choices.remove(&key);
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, path.clone()));
    if let Some(resolved) = resolved {
        let choice = state.choices.entry(key).or_default();
        match resolved {
            Ok(full) => choice.request(path.trim().into(), full, skeleton.clone(), Some(ui.ctx())),
            Err(error) => choice.error = Some(error.message),
        }
    }
    if let Some(choice) = state.choices.get_mut(&key) {
        choice.poll();
        if choice.requested.is_some() {
            ui.weak(tr!("ed-anim-preview-loading-mesh", "Loading preview mesh…"));
        }
        if let Some(error) = &choice.error {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).error,
                tr!(
                    "ed-anim-preview-mesh-error",
                    "Preview mesh could not load: { $error }",
                    error = error.clone()
                ),
            );
        }
        if let Some((path, mesh)) = &choice.asset {
            ui.weak(path);
            return Appearance {
                view,
                mesh: Some(mesh.clone()),
                bones,
                ghosts: Vec::new(),
            };
        }
    }
    let missing_source = matches!(source, MeshSource::None);
    let automatic = state.automatic.entry(view).or_default();
    let mesh = automatic.get(source.key(key), source, skeleton.clone(), Some(ui.ctx()));
    if let Some(Err(error)) = &automatic.result {
        ui.weak(tr!(
            "ed-anim-preview-mesh-error",
            "Preview mesh could not load: { $error }",
            error = error.clone()
        ));
    } else if mesh.is_none() && !missing_source {
        ui.weak(tr!("ed-anim-preview-loading-mesh", "Loading preview mesh…"));
    }
    Appearance {
        view,
        mesh,
        bones,
        ghosts: Vec::new(),
    }
}

pub(super) fn agent(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::data_panels::{opt_bool, str_param};
    let view = View::parse(str_param(params, "view")?)
        .ok_or_else(|| RpcError::invalid_params("unknown animation preview view"))?;
    let path = match params.get("path") {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => Some(path.as_str()),
        Some(_) => return Err(RpcError::wrong_type("path", "a string")),
    };
    let bones = opt_bool(params, "bones")?;
    let skeleton = view_skeleton(world, view).ok_or_else(|| {
        RpcError::new(
            NOT_FOUND,
            "anim_preview_no_rig",
            "the animation preview view has no rig",
            "open or select a rig for this view",
        )
    })?;
    let resolved = path
        .filter(|path| !path.is_empty())
        .map(|path| super::graph_panel::agent_path(world, "path", path))
        .transpose()?;
    let key = skeleton_key(world, &skeleton);
    let mut state = world.get_resource_or_init::<PreviewMeshes>();
    if let Some(bones) = bones {
        state.views.insert(view, bones);
    }
    let bones = state.views.get(&view).copied().unwrap_or(false);
    if path == Some("") {
        state.choices.remove(&key);
    }
    let context = state.context.clone();
    let choice = state.choices.entry(key).or_default();
    if let (Some(path), Some(full)) = (path, resolved) {
        choice.request(path.to_owned(), full, skeleton, context.as_ref());
    }
    choice.poll();
    Ok(json!({
        "mesh": choice.asset.as_ref().map_or("rig", |(path, _)| path.as_str()),
        "bones": bones,
        "loading": choice.requested.is_some(),
        "error": choice.error,
    }))
}

fn view_skeleton(world: &mut World, view: View) -> Option<Arc<Skeleton>> {
    match view {
        View::Graph | View::Clip | View::BlendSpace => Some(
            world
                .get_resource_or_init::<super::AnimEditor>()
                .rig_or_demo()
                .skeleton
                .clone(),
        ),
        View::Montage => {
            let rig = world.get_resource::<crate::montage_panel::MontagePanel>()?.rig?;
            Some(world.get::<regia_animation::SkinnedMesh>(rig)?.skeleton.clone())
        }
        View::RetargetSource | View::RetargetTarget => {
            let panel = world.get_resource::<super::retarget_panel::RetargetPanel>()?;
            let rig = if view == View::RetargetSource {
                &panel.source
            } else {
                &panel.target
            };
            Some(rig.as_ref()?.skeleton.clone())
        }
    }
}

/// A part's vertex joint ids index the mesh's palette, which maps into the viewed rig.
pub(crate) struct PreviewMesh {
    pub(crate) generation: u64,
    pub(crate) parts: Vec<Arc<CpuMesh>>,
    binding: Vec<(usize, Mat4)>,
    joint_bounds: Vec<Bounds>,
    unweighted: Bounds,
}

#[derive(Clone, Copy)]
struct Bounds {
    min: Vec3,
    max: Vec3,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            min: Vec3::splat(f32::INFINITY),
            max: Vec3::splat(f32::NEG_INFINITY),
        }
    }
}

impl Bounds {
    fn include(&mut self, point: Vec3) {
        self.min = self.min.min(point);
        self.max = self.max.max(point);
    }

    fn transformed(self, matrix: Mat4) -> Self {
        if self.min.x > self.max.x {
            return Self::default();
        }
        let centre = matrix.transform_point3((self.min + self.max) * 0.5);
        let half = (self.max - self.min) * 0.5;
        let extent = matrix.x_axis.truncate().abs() * half.x
            + matrix.y_axis.truncate().abs() * half.y
            + matrix.z_axis.truncate().abs() * half.z;
        Self {
            min: centre - extent,
            max: centre + extent,
        }
    }
}

impl PreviewMesh {
    fn new(parts: Vec<Arc<CpuMesh>>, binding: Vec<(usize, Mat4)>) -> Result<Self, String> {
        if binding.is_empty() || binding.len() > regia_render::MAX_JOINTS_PER_SKIN {
            return Err(tr!(
                "ed-anim-preview-mesh-joint-count",
                "The mesh has more joints than the preview renderer supports, or no joints."
            ));
        }
        let mut joint_bounds = vec![Bounds::default(); binding.len()];
        let mut unweighted = Bounds::default();
        let mut vertex_count = 0;
        let mut index_count = 0;
        let mut skinned = false;
        for part in &parts {
            vertex_count += part.vertices.len();
            index_count += part.indices.len();
            check_budget(vertex_count, index_count, parts.len())?;
            if part.indices.is_empty()
                || !part.indices.len().is_multiple_of(3)
                || part.indices.iter().any(|&i| i as usize >= part.vertices.len())
            {
                return Err(tr!(
                    "ed-anim-preview-mesh-triangles",
                    "The preview mesh has invalid triangles."
                ));
            }
            for vertex in &part.vertices {
                let point = Vec3::from(vertex.position);
                let sum: f32 = vertex.weights.iter().sum();
                if !point.is_finite() || !sum.is_finite() || vertex.weights.iter().any(|&w| w < 0.0) {
                    return Err(tr!(
                        "ed-anim-preview-mesh-weights",
                        "The preview mesh has invalid positions or weights."
                    ));
                }
                if sum <= 1e-5 {
                    unweighted.include(point);
                    continue;
                }
                for (&joint, &weight) in vertex.joints.iter().zip(&vertex.weights) {
                    let bounds = joint_bounds.get_mut(joint as usize).ok_or_else(|| {
                        tr!(
                            "ed-anim-preview-mesh-joint-index",
                            "The preview mesh has a joint index outside its skin."
                        )
                    })?;
                    if weight > 0.0 {
                        bounds.include(point);
                        skinned = true;
                    }
                }
            }
        }
        if !skinned {
            return Err(tr!(
                "ed-anim-preview-mesh-unweighted",
                "The preview mesh has no weighted triangles."
            ));
        }
        static NEXT_MESH: AtomicU64 = AtomicU64::new(1);
        Ok(Self {
            generation: NEXT_MESH.fetch_add(1, Ordering::Relaxed),
            parts,
            binding,
            joint_bounds,
            unweighted,
        })
    }

    pub(crate) fn palette(&self, globals: &[Mat4]) -> Option<Vec<JointMatrix>> {
        self.binding
            .iter()
            .map(|&(joint, inverse)| Some(JointMatrix::from_mat4(*globals.get(joint)? * inverse)))
            .collect()
    }

    pub(crate) fn bounds(&self, globals: &[Mat4]) -> Option<(Vec3, Vec3)> {
        let mut bounds = self.unweighted;
        for (&(joint, inverse), local) in self.binding.iter().zip(&self.joint_bounds) {
            let posed = local.transformed(*globals.get(joint)? * inverse);
            bounds.min = bounds.min.min(posed.min);
            bounds.max = bounds.max.max(posed.max);
        }
        (bounds.min.is_finite() && bounds.max.is_finite()).then_some((bounds.min, bounds.max))
    }
}

fn check_budget(vertices: usize, indices: usize, parts: usize) -> Result<(), String> {
    if vertices > MAX_VERTICES || indices > MAX_INDICES || parts > MAX_PARTS {
        return Err(tr!(
            "ed-anim-preview-mesh-limit",
            "The preview mesh exceeds the vertex, triangle, or part limit."
        ));
    }
    Ok(())
}

fn compatible_binding(rig: &Skeleton, mesh: &Skeleton) -> Option<Vec<(usize, Mat4)>> {
    if rig.len() != mesh.len() || rig.is_empty() || rig.len() > regia_render::MAX_JOINTS_PER_SKIN {
        return None;
    }
    let mapping = mesh
        .joint_names
        .iter()
        .map(|name| rig.joint_index(name).map(|id| id as usize))
        .collect::<Option<Vec<_>>>()?;
    mesh.inverse_bind_matrices
        .iter()
        .enumerate()
        .map(|(joint, &inverse)| {
            let target = mapping[joint];
            let parent = mesh.parents[joint].map(|parent| mapping[parent as usize]);
            let matched_parent = rig.parents[target].map(|id| id as usize);
            let rest = bind_matrix(&mesh.bind_pose[joint]);
            let matched_rest = bind_matrix(&rig.bind_pose[target]);
            (parent == matched_parent && rest.abs_diff_eq(matched_rest, 1e-4) && inverse.is_finite())
                .then_some((target, inverse))
        })
        .collect()
}

fn load_gltf(path: &Path, skeleton: &Skeleton) -> Result<PreviewMesh, String> {
    use regia_asset_pipeline::gltf_anim::{GltfAnimSettings, import_skin_binding};
    use regia_asset_pipeline::open_gltf_checked;

    if !path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("glb") || ext.eq_ignore_ascii_case("gltf"))
    {
        return Err(tr!(
            "ed-anim-preview-mesh-format",
            "Use a skinned .glb or .gltf mesh."
        ));
    }
    if !path.is_file() {
        return Err(tr!(
            "ed-anim-preview-mesh-file",
            "The preview mesh path is missing or is not a regular file."
        ));
    }
    let (document, buffers) = open_gltf_checked(path)?;
    skeleton.validate().map_err(|err| err.to_string())?;
    for skin in document
        .skins()
        .filter(|skin| skin.joints().len() == skeleton.len())
    {
        // Imported preview rigs use the project forward axis. Scene hierarchy imports retain
        // glTF facing so skinned and rigid parts of a scene agree.
        for forward in [
            regia_asset_pipeline::Forward::Convert,
            regia_asset_pipeline::Forward::Keep,
        ] {
            let settings = GltfAnimSettings {
                forward,
                ..GltfAnimSettings::default()
            };
            let imported = import_skin_binding(&document, skin.clone(), &buffers, &settings)
                .map_err(|err| err.to_string())?;
            let Some(binding) = compatible_binding(skeleton, &imported.skeleton) else {
                continue;
            };
            let parts = gltf_parts(
                &document,
                &buffers,
                skin.index(),
                &imported.slot_joints,
                imported.vertex_basis,
            )?;
            if !parts.is_empty() {
                return PreviewMesh::new(parts, binding);
            }
        }
    }
    Err(tr!(
        "ed-anim-preview-mesh-incompatible",
        "No skinned triangles match the rig's joint names, hierarchy, and bind pose."
    ))
}

fn gltf_parts(
    document: &gltf::Document,
    buffers: &[gltf::buffer::Data],
    skin_index: usize,
    slots: &[u32],
    basis: Mat4,
) -> Result<Vec<Arc<CpuMesh>>, String> {
    use crate::mesh_source::read_primitive;

    let mut parts = Vec::new();
    let (mut vertices, mut indices) = (0, 0);
    let tangent_basis = Mat3::from_mat4(basis);
    let normal_basis = tangent_basis.inverse().transpose();
    let flipped = basis.determinant().is_sign_negative();
    let mut seen = std::collections::HashSet::new();
    let mut nodes: Vec<_> = document
        .default_scene()
        .or_else(|| document.scenes().next())
        .map_or_else(|| document.nodes().collect(), |scene| scene.nodes().collect());
    let mut visited = std::collections::HashSet::new();
    while let Some(node) = nodes.pop() {
        if !visited.insert(node.index()) {
            continue;
        }
        nodes.extend(node.children());
        if node.skin().is_none_or(|skin| skin.index() != skin_index)
            || node.name().is_some_and(regia_asset::is_collision_node_name)
        {
            continue;
        }
        let Some(mesh) = node.mesh().filter(|m| seen.insert(m.index())) else {
            continue;
        };
        for primitive in mesh
            .primitives()
            .filter(|p| p.mode() == gltf::mesh::Mode::Triangles)
        {
            let count = primitive.get(&gltf::Semantic::Positions).map_or(0, |a| a.count());
            vertices += count;
            indices += primitive.indices().map_or(count, |a| a.count());
            check_budget(vertices, indices, parts.len() + 1)?;
            let Some(mut data) = read_primitive(&primitive, buffers, true) else {
                continue;
            };
            if data.joints.is_empty() {
                continue;
            }
            let mut packed = Vec::with_capacity(count);
            for (i, (joints, mut weights)) in data.joints.into_iter().zip(data.weights).enumerate() {
                let mut ids = [0; 4];
                for (slot, (&joint, weight)) in joints.iter().zip(&weights).enumerate() {
                    if *weight > 0.0 {
                        ids[slot] = *slots.get(usize::from(joint)).ok_or_else(|| {
                            tr!(
                                "ed-anim-preview-mesh-joint-index",
                                "The preview mesh has a joint index outside its skin."
                            )
                        })?;
                    }
                }
                let sum: f32 = weights.iter().sum();
                if sum.is_finite() && sum > 1e-5 {
                    weights.iter_mut().for_each(|weight| *weight /= sum);
                }
                let tangent = data.tangents[i];
                let tangent_xyz =
                    (tangent_basis * Vec3::new(tangent[0], tangent[1], tangent[2])).normalize_or_zero();
                packed.push(LabVertex {
                    position: basis.transform_point3(Vec3::from(data.positions[i])).to_array(),
                    normal: (normal_basis * Vec3::from(data.normals[i]))
                        .normalize_or_zero()
                        .to_array(),
                    uv: data.uvs[i],
                    tangent: tangent_xyz
                        .extend(if flipped { -tangent[3] } else { tangent[3] })
                        .to_array(),
                    color: data.colors.get(i).copied().unwrap_or([1.0; 4]),
                    joints: ids,
                    weights,
                });
            }
            if flipped {
                for triangle in data.indices.as_chunks_mut::<3>().0 {
                    triangle.swap(1, 2);
                }
            }
            parts.push(Arc::new(CpuMesh {
                vertices: packed,
                indices: data.indices,
            }));
        }
    }
    Ok(parts)
}

fn demo_mesh(skeleton: &Skeleton) -> Result<PreviewMesh, String> {
    skeleton.validate().map_err(|err| err.to_string())?;
    if skeleton.len() > regia_render::MAX_JOINTS_PER_SKIN {
        return Err(tr!(
            "ed-anim-preview-mesh-joint-count",
            "The mesh has more joints than the preview renderer supports, or no joints."
        ));
    }
    let globals = skeleton.globals(&skeleton.bind_pose_pose(), None);
    let (_, radius) = super::preview::rig_bounds(&globals);
    let (sphere, triangles) = regia_render::uv_sphere(1.0, 12, 8);
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for (joint, parent) in skeleton.parents.iter().enumerate() {
        let Some(parent) = parent.map(|id| id as usize) else {
            continue;
        };
        let from = globals[parent].w_axis.truncate();
        let to = globals[joint].w_axis.truncate();
        let offset = to - from;
        let length = offset.length();
        if length < radius * 0.015 {
            continue;
        }
        let rotation = regia_core::math::Quat::from_rotation_arc(Vec3::Y, offset / length);
        let width = (length * 0.28).clamp(radius * 0.045, radius * 0.16);
        let scale = Vec3::new(width, length * 0.63, width);
        let base = vertices.len() as u32;
        vertices.extend(sphere.iter().map(|vertex| {
            let p = Vec3::from(vertex.position);
            let end = ((p.y + 1.0) * 0.5).clamp(0.0, 1.0);
            LabVertex {
                position: ((from + to) * 0.5 + rotation * (p * scale)).to_array(),
                normal: (rotation * (Vec3::from(vertex.normal) / scale).normalize_or_zero()).to_array(),
                joints: [parent as u32, joint as u32, 0, 0],
                weights: [1.0 - end, end, 0.0, 0.0],
                ..*vertex
            }
        }));
        indices.extend(triangles.iter().map(|i| base + i));
    }
    PreviewMesh::new(
        vec![Arc::new(CpuMesh { vertices, indices })],
        skeleton
            .inverse_bind_matrices
            .iter()
            .copied()
            .enumerate()
            .collect(),
    )
}
