// SPDX-License-Identifier: MPL-2.0
//! Session mesh choices and prepared geometry for the animation viewports.

use std::collections::{BTreeMap, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{NOT_FOUND, RpcError};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_core::math::{Mat3, Mat4, Vec3};
use regia_ecs::prelude::*;
use regia_render::{CpuMesh, JointMatrix, LabVertex, MeshRenderer, MorphTargets};
use serde_json::{Value, json};

use crate::preview_worker::AsyncPreview;

use super::{PreviewRig, RigSource};

const MAX_VERTICES: usize = 500_000;
const MAX_INDICES: usize = 3_000_000;
const MAX_PARTS: usize = 128;
/// Morph targets the slider list shows for one preview mesh; a mesh past it lists the first ones.
const MAX_MORPH_TARGETS: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum View {
    Graph,
    Clip,
    BlendSpace,
    Montage,
    RetargetSource,
    RetargetTarget,
    VideoCapture,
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
            "video_capture" => Self::VideoCapture,
            _ => return None,
        })
    }
}

pub(crate) enum MeshSource {
    Demo,
    Gltf(PathBuf),
    Entity(Vec<GltfPart>),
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
                world.get::<MeshRenderer>(part).map(|renderer| {
                    let morphs = world
                        .get::<regia_render::MeshMorphTargets>(part)
                        .map(|morphs| morphs.targets.clone());
                    (renderer.mesh.clone(), morphs)
                })
            })
            .collect();
        if root != entity
            && parts.len() <= MAX_PARTS
            && let Some(renderer) = world.get::<MeshRenderer>(entity)
            && !parts.iter().any(|(mesh, _)| Arc::ptr_eq(mesh, &renderer.mesh))
        {
            let morphs = world
                .get::<regia_render::MeshMorphTargets>(entity)
                .map(|morphs| morphs.targets.clone());
            parts.push((renderer.mesh.clone(), morphs));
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
                for (part, morphs) in parts {
                    let key = regia_render::runtime::mesh_key(part);
                    key.hash(&mut hash);
                    regia_render::runtime::mesh_content_revision(key).hash(&mut hash);
                    morphs.as_ref().map(Arc::as_ptr).hash(&mut hash);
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
            Self::Entity(parts) => {
                let (parts, morphs): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
                PreviewMesh::new(
                    parts,
                    skeleton
                        .inverse_bind_matrices
                        .iter()
                        .copied()
                        .enumerate()
                        .collect(),
                )
                .map(|mesh| mesh.with_morphs(morphs))
            }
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
        if matches!(source, MeshSource::None) {
            // No request runs for such a rig. The last key is forgotten too, so the rig it belongs
            // to loads its mesh again when it comes back.
            self.result = None;
            self.job.forget();
            return None;
        }
        if self.job.requested() != Some(key) {
            self.result = None;
        }
        if let Some((id, result)) = self.job.take()
            && id == key
        {
            self.result = Some(result);
        }
        self.job
            .request(key, ctx, move || source.prepare(&skeleton).map(Arc::new));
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
    /// Morph preview weights per view, by target name: view state, so they survive a mesh
    /// change and stay off the undo stack.
    weights: HashMap<View, BTreeMap<String, f32>>,
    context: Option<egui::Context>,
}

impl PreviewMeshes {
    /// The mesh the view draws now: the accepted session choice, else the rig's own mesh.
    fn current(&mut self, view: View, key: u64) -> Option<Arc<PreviewMesh>> {
        if let Some(choice) = self.choices.get_mut(&key) {
            choice.poll();
            if let Some((_, mesh)) = &choice.asset {
                return Some(mesh.clone());
            }
        }
        self.automatic
            .get(&view)
            .and_then(|automatic| automatic.result.as_ref())
            .and_then(|result| result.as_ref().ok())
            .cloned()
    }

    /// The view's weights in `mesh`'s slider order (zero for a name never set).
    fn weights_for(&self, view: View, mesh: Option<&PreviewMesh>) -> Arc<[f32]> {
        let set = self.weights.get(&view);
        mesh.map_or(&[][..], PreviewMesh::morph_names)
            .iter()
            .map(|name| set.and_then(|set| set.get(name)).copied().unwrap_or(0.0))
            .collect()
    }
}

pub(crate) struct Appearance {
    pub(crate) view: View,
    pub(crate) mesh: Option<Arc<PreviewMesh>>,
    pub(crate) bones: bool,
    /// Morph weights, one per `mesh`'s [`PreviewMesh::morph_names`] entry.
    pub(crate) morph_weights: Arc<[f32]>,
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
            crate::controls::floor_singleline(ui, &mut path)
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
        if let Some((path, _)) = &choice.asset {
            ui.weak(path);
        }
    }
    let chosen = state
        .choices
        .get(&key)
        .and_then(|choice| choice.asset.as_ref())
        .map(|(_, mesh)| mesh.clone());
    let mesh = if chosen.is_some() {
        chosen
    } else {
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
        mesh
    };
    if let Some(mesh) = &mesh {
        morph_controls(ui, &mut state, view, mesh);
    }
    let morph_weights = state.weights_for(view, mesh.as_deref());
    Appearance {
        view,
        mesh,
        bones,
        ghosts: Vec::new(),
        morph_weights,
    }
}

/// Rows the morph list shows before it scrolls.
const MORPH_VISIBLE_ROWS: usize = 8;

/// The collapsible slider list of `mesh`'s morph targets: one slider per target driving the
/// view's weight, and a reset. Only the visible rows are laid out.
fn morph_controls(ui: &mut egui::Ui, state: &mut PreviewMeshes, view: View, mesh: &PreviewMesh) {
    let names = mesh.morph_names();
    if names.is_empty() {
        return;
    }
    let title = tr!(
        "ed-anim-preview-morphs",
        "Morph targets ({ $count })",
        count = names.len()
    );
    egui::CollapsingHeader::new(title)
        .id_salt(("anim_preview_morphs", view))
        .default_open(true)
        .show(ui, |ui| {
            let weights = state.weights.entry(view).or_default();
            if ui
                .add_enabled(
                    weights.values().any(|&w| w != 0.0),
                    egui::Button::new(tr!("ed-anim-preview-morphs-reset", "Reset morph weights")),
                )
                .clicked()
            {
                weights.clear();
            }
            // `show_rows` takes the row height without spacing and adds `item_spacing.y` itself.
            let row = ui.spacing().interact_size.y;
            let gap = ui.spacing().item_spacing.y;
            let visible = MORPH_VISIBLE_ROWS as f32;
            egui::ScrollArea::vertical()
                .id_salt(("anim_preview_morph_rows", view))
                .max_height(row * visible + gap * (visible - 1.0))
                .auto_shrink([false, true])
                .show_rows(ui, row, names.len(), |ui, rows| {
                    for name in &names[rows] {
                        let mut weight = weights.get(name).copied().unwrap_or(0.0);
                        let label = tr!(
                            "ed-anim-preview-morph-weight",
                            "Morph target { $name } weight",
                            name = name.clone()
                        );
                        let response = crate::a11y_audit::name(
                            ui.add(egui::Slider::new(&mut weight, 0.0..=1.0).text(name.as_str())),
                            egui::WidgetType::Slider,
                            &label,
                        );
                        if response.changed() {
                            set_weight(weights, name, weight);
                        }
                    }
                });
        });
}

/// Stores one weight; zero removes the entry so the set stays as small as what was moved.
fn set_weight(weights: &mut BTreeMap<String, f32>, name: &str, weight: f32) {
    if weight == 0.0 {
        weights.remove(name);
    } else {
        weights.insert(name.to_owned(), weight);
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

/// `editor.anim_preview_morphs { view, weights?, reset? }`: reads or sets the view's morph
/// preview weights, the state the slider list edits.
pub(super) fn morphs_agent(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::data_panels::{opt_bool, str_param};
    let view = View::parse(str_param(params, "view")?)
        .ok_or_else(|| RpcError::invalid_params("unknown animation preview view"))?;
    let reset = opt_bool(params, "reset")?.unwrap_or(false);
    let requested: Vec<(String, f32)> = match params.get("weights") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| {
                let weight = value
                    .as_f64()
                    .filter(|w| (0.0..=1.0).contains(w))
                    .ok_or_else(|| {
                        RpcError::invalid_params(format!("weight of `{name}` must be a number from 0 to 1"))
                    })?;
                Ok((name.clone(), weight as f32))
            })
            .collect::<Result<_, RpcError>>()?,
        Some(_) => {
            return Err(RpcError::wrong_type(
                "weights",
                "an object of target names to numbers",
            ));
        }
    };
    let skeleton = view_skeleton(world, view).ok_or_else(|| {
        RpcError::new(
            NOT_FOUND,
            "anim_preview_no_rig",
            "the animation preview view has no rig",
            "open or select a rig for this view",
        )
    })?;
    let key = skeleton_key(world, &skeleton);
    let mut state = world.get_resource_or_init::<PreviewMeshes>();
    let mesh = state.current(view, key);
    if !requested.is_empty() {
        let Some(mesh) = &mesh else {
            return Err(RpcError::new(
                NOT_FOUND,
                "anim_preview_no_mesh",
                "the animation preview has no mesh yet",
                "open the view's panel and poll editor.anim_preview_mesh until loading is false",
            ));
        };
        if let Some((name, _)) = requested
            .iter()
            .find(|(name, _)| !mesh.morph_names().contains(name))
        {
            return Err(RpcError::new(
                NOT_FOUND,
                "anim_preview_morph_unknown",
                format!("the preview mesh has no morph target `{name}`"),
                "call editor.anim_preview_morphs with only `view` to list the targets",
            ));
        }
    }
    let weights = state.weights.entry(view).or_default();
    if reset {
        weights.clear();
    }
    for (name, weight) in &requested {
        set_weight(weights, name, *weight);
    }
    let values = state.weights_for(view, mesh.as_deref());
    let targets: Vec<Value> = mesh
        .as_deref()
        .map_or(&[][..], PreviewMesh::morph_names)
        .iter()
        .zip(values.iter())
        .map(|(name, weight)| json!({ "name": name, "weight": weight }))
        .collect();
    Ok(json!({ "mesh_ready": mesh.is_some(), "targets": targets }))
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
        View::VideoCapture => world
            .get_resource::<super::video_mocap::VideoMocap>()?
            .preview_skeleton(),
    }
}

/// Morph targets of one preview part, and each target's slider slot.
struct PartMorphs {
    targets: Arc<MorphTargets>,
    /// Index into the mesh's morph-name list. `None` is a name past the cap: it weighs nothing.
    slots: Vec<Option<usize>>,
}

/// A part's vertex joint ids index the mesh's palette, which maps into the viewed rig.
pub(crate) struct PreviewMesh {
    pub(crate) generation: u64,
    pub(crate) parts: Vec<Arc<CpuMesh>>,
    binding: Vec<(usize, Mat4)>,
    joint_bounds: Vec<Bounds>,
    unweighted: Bounds,
    /// Per part. `None` means that part has no morph targets.
    morphs: Vec<Option<PartMorphs>>,
    /// Every part's target names, first seen first; parts that share a name share its weight.
    morph_names: Vec<String>,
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
            morphs: Vec::new(),
            morph_names: Vec::new(),
        })
    }

    /// Attaches each part's morph targets (`morphs[i]` deforms `parts[i]`). A set packed against
    /// more vertices than its part has is dropped, so applying it cannot index past the part.
    /// Unique names stop at `MAX_MORPH_TARGETS`; a later name stays on its part with no slider
    /// slot and weighs nothing.
    pub(crate) fn with_morphs(mut self, morphs: Vec<Option<Arc<MorphTargets>>>) -> Self {
        let mut names: Vec<String> = Vec::new();
        let mut slots: HashMap<String, usize> = HashMap::new();
        self.morphs = self
            .parts
            .iter()
            .zip(morphs.into_iter().chain(std::iter::repeat(None)))
            .map(|(part, targets)| {
                let targets =
                    targets.filter(|t| !t.is_empty() && t.vertex_count() as usize <= part.vertices.len())?;
                let map: Vec<Option<usize>> = targets
                    .names()
                    .iter()
                    .map(|name| {
                        if let Some(&slot) = slots.get(name.as_str()) {
                            return Some(slot);
                        }
                        if names.len() >= MAX_MORPH_TARGETS {
                            return None;
                        }
                        let slot = names.len();
                        names.push(name.clone());
                        slots.insert(name.clone(), slot);
                        Some(slot)
                    })
                    .collect();
                Some(PartMorphs { targets, slots: map })
            })
            .collect();
        self.morph_names = names;
        self
    }

    /// The morph target names the preview's sliders drive, in slider order.
    pub(crate) fn morph_names(&self) -> &[String] {
        &self.morph_names
    }

    /// The parts as drawn with `weights` (one per [`Self::morph_names`] entry, missing ones
    /// zero): a part whose targets all weigh zero is shared, a deformed part is a new copy.
    pub(crate) fn posed_parts(&self, weights: &[f32]) -> Vec<Arc<CpuMesh>> {
        let _span = tracing::info_span!(target: "regia_editor", "anim_preview_morph_apply").entered();
        self.parts
            .iter()
            .enumerate()
            .map(|(index, part)| {
                let Some(Some(morph)) = self.morphs.get(index) else {
                    return part.clone();
                };
                let local: Vec<f32> = morph
                    .slots
                    .iter()
                    .map(|slot| match *slot {
                        Some(slot) => weights
                            .get(slot)
                            .copied()
                            .filter(|w| w.is_finite())
                            .unwrap_or(0.0),
                        None => 0.0,
                    })
                    .collect();
                if local.iter().all(|&w| w == 0.0)
                    || part.vertices.len() < morph.targets.vertex_count() as usize
                {
                    return part.clone();
                }
                let mut vertices = part.vertices.clone();
                morph.targets.apply(&local, &mut vertices);
                Arc::new(CpuMesh {
                    vertices,
                    indices: part.indices.clone(),
                })
            })
            .collect()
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
    // Target names live in each mesh's `extras.targetNames`, which the document model does not
    // expose; the source is read again only when a primitive has targets.
    let morph_names = if document
        .meshes()
        .any(|mesh| mesh.primitives().any(|p| p.morph_targets().len() > 0))
    {
        std::fs::read(path)
            .map(|bytes| regia_asset_pipeline::morph_target_names(&bytes))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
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
                &morph_names,
            )?;
            if !parts.is_empty() {
                let (parts, morphs): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
                return PreviewMesh::new(parts, binding).map(|mesh| mesh.with_morphs(morphs));
            }
        }
    }
    Err(tr!(
        "ed-anim-preview-mesh-incompatible",
        "No skinned triangles match the rig's joint names, hierarchy, and bind pose."
    ))
}

/// One preview part read from a glTF primitive and its morph targets, when it has any.
type GltfPart = (Arc<CpuMesh>, Option<Arc<MorphTargets>>);

fn gltf_parts(
    document: &gltf::Document,
    buffers: &[gltf::buffer::Data],
    skin_index: usize,
    slots: &[u32],
    basis: Mat4,
    morph_names: &[Vec<String>],
) -> Result<Vec<GltfPart>, String> {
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
            let morphs = primitive_morphs(
                &primitive,
                buffers,
                &packed,
                morph_names.get(mesh.index()).map_or(&[][..], Vec::as_slice),
                (tangent_basis, normal_basis),
            );
            parts.push((
                Arc::new(CpuMesh {
                    vertices: packed,
                    indices: data.indices,
                }),
                morphs,
            ));
        }
    }
    Ok(parts)
}

/// One primitive's morph targets in the preview's vertex space: position and tangent deltas take
/// the basis's linear part, normal deltas its inverse transpose (the vertices' own transforms
/// without translation). `None` without targets or when they do not pack against `vertices`.
fn primitive_morphs(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    vertices: &[LabVertex],
    names: &[String],
    (linear, normal): (Mat3, Mat3),
) -> Option<Arc<MorphTargets>> {
    if primitive.morph_targets().len() == 0 {
        return None;
    }
    let mut targets = Vec::new();
    crate::gltf_hierarchy::add_morph_targets(&mut targets, primitive, buffers, 0, vertices.len(), names);
    targets.truncate(MAX_MORPH_TARGETS);
    let apply = |m: Mat3, deltas: &mut [[f32; 3]]| {
        for delta in deltas {
            *delta = (m * Vec3::from(*delta)).to_array();
        }
    };
    for target in &mut targets {
        apply(linear, &mut target.position_deltas);
        apply(normal, &mut target.normal_deltas);
        apply(linear, &mut target.tangent_deltas);
    }
    match MorphTargets::new(vertices, &targets) {
        Ok(packed) => Some(Arc::new(packed)),
        Err(error) => {
            tracing::warn!(target: "regia_editor", %error, "animation preview: morph targets skipped");
            None
        }
    }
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

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The demo rig's capsules with one target, `bulge`, that moves every vertex of the first
    /// part outward by a fifth of the rig's size.
    pub(in crate::anim) fn demo_with_morph(skeleton: &Skeleton) -> PreviewMesh {
        let mesh = demo_mesh(skeleton).expect("demo geometry");
        let part = &mesh.parts[0];
        let target = regia_asset::CpuMorphTarget {
            name: "bulge".into(),
            vertex_indices: (0..part.vertices.len() as u32).collect(),
            position_deltas: part
                .vertices
                .iter()
                .map(|v| (Vec3::from(v.normal) * 0.2).to_array())
                .collect(),
            normal_deltas: Vec::new(),
            tangent_deltas: Vec::new(),
        };
        let targets = MorphTargets::new(&part.vertices, &[target]).expect("pack the target");
        mesh.with_morphs(vec![Some(Arc::new(targets))])
    }

    #[test]
    fn ani_13_morph_sliders_drive_preview() {
        let mut world = World::new();
        let skeleton = view_skeleton(&mut world, View::Graph).expect("demo rig");
        let mesh = Arc::new(demo_with_morph(&skeleton));
        let base = mesh.parts[0].vertices[0].position;
        let normal = Vec3::from(mesh.parts[0].vertices[0].normal);

        // No mesh yet: listing answers no targets, setting a weight is refused.
        let listed = morphs_agent(&mut world, &json!({ "view": "graph" })).expect("list");
        assert_eq!(listed["mesh_ready"], json!(false));
        let refused = morphs_agent(
            &mut world,
            &json!({ "view": "graph", "weights": { "bulge": 1.0 } }),
        )
        .expect_err("no mesh");
        assert_eq!(
            refused.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("anim_preview_no_mesh")
        );

        world
            .resource_mut::<PreviewMeshes>()
            .automatic
            .entry(View::Graph)
            .or_default()
            .result = Some(Ok(mesh.clone()));
        let listed = morphs_agent(&mut world, &json!({ "view": "graph" })).expect("list");
        assert_eq!(listed["targets"], json!([{ "name": "bulge", "weight": 0.0 }]));

        let set = morphs_agent(
            &mut world,
            &json!({ "view": "graph", "weights": { "bulge": 0.5 } }),
        )
        .expect("set");
        assert_eq!(set["targets"], json!([{ "name": "bulge", "weight": 0.5 }]));
        let weights = world
            .resource::<PreviewMeshes>()
            .weights_for(View::Graph, Some(&mesh));
        assert_eq!(&weights[..], &[0.5]);
        let posed = mesh.posed_parts(&weights);
        let moved = Vec3::from(posed[0].vertices[0].position) - Vec3::from(base);
        assert!(
            (moved - normal * 0.1).length() < 1e-3,
            "half the target's delta moves the vertex: {moved:?}"
        );
        assert!(
            Arc::ptr_eq(&mesh.posed_parts(&[0.0])[0], &mesh.parts[0]),
            "zero weights share the part"
        );

        // Other views keep their own weights.
        let other = world
            .resource::<PreviewMeshes>()
            .weights_for(View::Clip, Some(&mesh));
        assert_eq!(&other[..], &[0.0]);

        let unknown = morphs_agent(
            &mut world,
            &json!({ "view": "graph", "weights": { "frown": 1.0 } }),
        )
        .expect_err("unknown target");
        assert_eq!(
            unknown.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("anim_preview_morph_unknown")
        );
        let out_of_range = morphs_agent(
            &mut world,
            &json!({ "view": "graph", "weights": { "bulge": 2.0 } }),
        )
        .expect_err("weight out of range");
        assert_eq!(
            out_of_range.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("F0002"),
            "a weight outside 0 to 1 is F0002"
        );
        let not_object = morphs_agent(&mut world, &json!({ "view": "graph", "weights": [1.0] }))
            .expect_err("weights not an object");
        assert_eq!(
            not_object.data.as_ref().and_then(|d| d["code"].as_str()),
            Some("F0002"),
            "weights that is not an object is F0002"
        );

        let reset = morphs_agent(&mut world, &json!({ "view": "graph", "reset": true })).expect("reset");
        assert_eq!(reset["targets"], json!([{ "name": "bulge", "weight": 0.0 }]));
    }

    /// One weighted vertex and a degenerate triangle, skinned to joint 0.
    fn point_part() -> Arc<CpuMesh> {
        let mut vertex = LabVertex::from_pos_normal_uv([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0]);
        vertex.joints = [0, 0, 0, 0];
        vertex.weights = [1.0, 0.0, 0.0, 0.0];
        Arc::new(CpuMesh {
            vertices: vec![vertex],
            indices: vec![0, 0, 0],
        })
    }

    /// One target per `names`, each moving the only vertex up by 0.1.
    fn targets_named(part: &CpuMesh, names: &[String]) -> Arc<MorphTargets> {
        let targets: Vec<regia_asset::CpuMorphTarget> = names
            .iter()
            .map(|name| regia_asset::CpuMorphTarget {
                name: name.clone(),
                vertex_indices: vec![0],
                position_deltas: vec![[0.0, 0.1, 0.0]],
                normal_deltas: Vec::new(),
                tangent_deltas: Vec::new(),
            })
            .collect();
        Arc::new(MorphTargets::new(&part.vertices, &targets).expect("pack morph targets"))
    }

    #[test]
    fn morph_name_cap_is_one_preview_mesh() {
        let part = point_part();
        let cap = MAX_MORPH_TARGETS;
        let kept: Vec<String> = (0..cap).map(|i| format!("a{i}")).collect();
        let extra = vec!["extra".to_string()];
        let mesh = PreviewMesh::new(vec![part.clone(), part.clone()], vec![(0, Mat4::IDENTITY)])
            .expect("mesh")
            .with_morphs(vec![
                Some(targets_named(&part, &kept)),
                Some(targets_named(&part, &extra)),
            ]);
        assert_eq!(
            mesh.morph_names().len(),
            cap,
            "unique names stop at {cap}, got {:?}",
            mesh.morph_names().len()
        );
        assert!(
            !mesh.morph_names().iter().any(|name| name == "extra"),
            "a name past the cap is not listed"
        );
        let weights = vec![1.0f32; cap + 8];
        let posed = mesh.posed_parts(&weights);
        let base_y = part.vertices[0].position[1];
        assert!(
            posed[0].vertices[0].position[1] > base_y + 1.0,
            "the kept targets still move the first part"
        );
        assert!(
            (posed[1].vertices[0].position[1] - base_y).abs() < 1e-4,
            "a dropped name weighs 0, so the second part stays put"
        );
    }

    #[test]
    fn ani_13_eight_morph_sliders_fit_in_the_list() {
        let part = point_part();
        // More names than the viewport, so a row past the lookahead stays unbuilt.
        let names: Vec<String> = (0..16).map(|i| format!("m{i}")).collect();
        let mesh = PreviewMesh::new(vec![part.clone()], vec![(0, Mat4::IDENTITY)])
            .expect("mesh")
            .with_morphs(vec![Some(targets_named(&part, &names))]);
        assert_eq!(mesh.morph_names().len(), 16);
        let ctx = egui::Context::default();
        let mut state = PreviewMeshes::default();
        let update = crate::canvas_keys::test_input::frame(&ctx, [480.0, 900.0], vec![], |ui| {
            morph_controls(ui, &mut state, View::Clip, &mesh);
        });
        let labels: Vec<String> = crate::a11y_audit::widget_names(&update)
            .into_iter()
            .map(|(_, name)| name)
            .collect();
        // Eight rows fit in the list. `ScrollArea::show_rows` also builds the next row.
        for i in 0..9 {
            let wanted = format!("Morph target m{i} weight");
            assert!(
                labels.iter().any(|label| label == &wanted),
                "missing {wanted}; labels: {labels:?}"
            );
        }
        let past = "Morph target m15 weight";
        assert!(
            !labels.iter().any(|label| label == past),
            "a row past the lookahead stays virtualized; labels: {labels:?}"
        );
    }

    /// Showing a rig without a mesh in between does not leave the first rig's mesh loading forever.
    #[test]
    fn a_mesh_loads_again_after_a_rig_without_one() {
        let skeleton = PreviewRig::demo().skeleton;
        let mut automatic = AutomaticMesh::default();
        let mut load = |key: u64, source: fn() -> MeshSource| {
            let first = automatic.get(key, source(), Arc::clone(&skeleton), None);
            crate::preview_worker::wait_idle();
            first.or_else(|| automatic.get(key, source(), Arc::clone(&skeleton), None))
        };
        assert!(load(1, || MeshSource::Demo).is_some());
        assert!(load(2, || MeshSource::None).is_none());
        assert!(load(1, || MeshSource::Demo).is_some());
    }
}
