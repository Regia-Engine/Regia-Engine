// SPDX-License-Identifier: MPL-2.0
//! Isolated fixed-step authoring preview using the camera runtime evaluator.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_framework::camera::asset::{CameraAsset, DirectorDef, ParamValue, Severity, TargetRef, VarValue};
use regia_framework::camera::director::CameraHooks;
use regia_framework::camera::nodes::{CameraPose, CameraWorld};
use regia_framework::camera::runtime::DriverCore;
use regia_scene::prelude::{GlobalTransform, Name, Transform};
use regia_scene::spline::{Spline, SplineCurve};
use serde_json::{Value, json};

use super::reason_error;
use regia_agent::protocol::RpcError;

/// One solid collider copied at Reset. `radius` is the sphere radius, or the radius of a sphere
/// that contains any other shape. `layer` is `None` when the world had no layer table.
struct Solid {
    center: Vec3,
    radius: f32,
    layer: Option<String>,
}

#[derive(Default)]
struct Scene {
    targets: BTreeMap<String, (Vec3, Quat)>,
    rails: BTreeMap<String, Arc<SplineCurve>>,
    target: Option<(Vec3, Quat)>,
    solids: Vec<Solid>,
    missing: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl CameraWorld for Scene {
    fn target(&self, target: &TargetRef) -> Option<(Vec3, Quat)> {
        let pose = match target {
            TargetRef::DriveTarget => self.target,
            TargetRef::Entity(name) => self.targets.get(name).copied(),
            TargetRef::Point(point) => Some((Vec3::from(*point), Quat::IDENTITY)),
        };
        if pose.is_none()
            && let TargetRef::Entity(name) = target
        {
            self.missing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(tr!(
                    "ed-camera-panel-canvas-missing-target",
                    "Preview target is absent from the captured scene: { $name }",
                    name = name.as_str()
                ));
        }
        pose
    }

    fn cast_sphere(
        &self,
        from: Vec3,
        dir: Vec3,
        max: f32,
        radius: f32,
        layer_names: &[String],
    ) -> Option<f32> {
        // Same early-outs as the runtime cast: a zero direction, a negative reach, or a
        // non-finite input hits nothing.
        if dir.length_squared() < 1.0e-8
            || !from.is_finite()
            || !dir.is_finite()
            || !radius.is_finite()
            || radius < 0.0
            || !max.is_finite()
            || max < 0.0
        {
            return None;
        }
        let dir = dir.normalize();
        let mut best: Option<f32> = None;
        for solid in &self.solids {
            if !solid_on_layers(solid, layer_names) {
                continue;
            }
            let Some(toi) = sweep_spheres(from, dir, max, radius, solid.center, solid.radius) else {
                continue;
            };
            best = Some(best.map_or(toi, |kept| kept.min(toi)));
        }
        best
    }

    fn rail(&self, name: &str) -> Option<Arc<SplineCurve>> {
        let rail = self.rails.get(name).cloned();
        if rail.is_none() {
            self.missing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(tr!(
                    "ed-camera-panel-canvas-missing-rail",
                    "Preview rail is absent from the captured scene: { $name }",
                    name = name
                ));
        }
        rail
    }
}

/// An empty name list hits every solid. A listed name hits a solid whose captured layer name
/// equals one of the names. A solid captured without a layer table (`layer` is `None`) is hit
/// by every list, matching a runtime cast that has no layer table to resolve against.
fn solid_on_layers(solid: &Solid, names: &[String]) -> bool {
    if names.is_empty() {
        return true;
    }
    match &solid.layer {
        None => true,
        Some(layer) => names.iter().any(|name| name == layer),
    }
}

/// Time along a unit `dir` until a query sphere of `query_radius` first touches a solid sphere.
///
/// The solid is grown by `query_radius` (Minkowski sum of the two radii) and the ray is tested
/// against that sphere. With `m = from - center`, `b = m · dir` and `c = m · m - R²`, the nearer
/// root is `-b - sqrt(b² - c)`. `c <= 0` means the spheres already overlap, so the time is 0.
/// A ray that starts outside and points away (`c > 0` and `b > 0`), a negative discriminant, or
/// a root past `max_distance` misses.
fn sweep_spheres(
    from: Vec3,
    dir: Vec3,
    max_distance: f32,
    query_radius: f32,
    center: Vec3,
    solid_radius: f32,
) -> Option<f32> {
    let combined = query_radius + solid_radius;
    if !combined.is_finite() || combined < 0.0 {
        return None;
    }
    let offset = from - center;
    let c = offset.length_squared() - combined * combined;
    let b = offset.dot(dir);
    if c <= 0.0 {
        return Some(0.0);
    }
    if b > 0.0 {
        return None;
    }
    let discr = b * b - c;
    if discr < 0.0 || !discr.is_finite() {
        return None;
    }
    let toi = -b - discr.sqrt();
    if !toi.is_finite() || toi > max_distance {
        return None;
    }
    Some(toi.max(0.0))
}

/// Radius of a sphere at the shape's origin that contains the shape. A sphere uses its own
/// radius. Every other shape uses the smallest such sphere this function knows (a box corner,
/// a capsule pole, a hull point, and so on), so a cast against those shapes is conservative.
fn shape_bound(shape: &regia_physics::ColliderShape) -> f32 {
    match shape {
        regia_physics::ColliderShape::Sphere { radius } => *radius,
        regia_physics::ColliderShape::Box { half_extents } => half_extents.length(),
        regia_physics::ColliderShape::Capsule {
            half_height, radius, ..
        } => *half_height + *radius,
        regia_physics::ColliderShape::Cylinder {
            half_height, radius, ..
        }
        | regia_physics::ColliderShape::Cone {
            half_height, radius, ..
        } => (half_height * half_height + radius * radius).sqrt(),
        regia_physics::ColliderShape::ConvexHull { points } => points
            .iter()
            .fold(0.0_f32, |kept, point| kept.max(point.length())),
        regia_physics::ColliderShape::TriMesh { vertices, .. } => vertices
            .iter()
            .fold(0.0_f32, |kept, point| kept.max(point.length())),
        regia_physics::ColliderShape::HeightField { scale, .. } => 0.5 * scale.length(),
        regia_physics::ColliderShape::Compound { shapes } => {
            shapes.iter().fold(0.0_f32, |kept, (pose, child)| {
                let child_radius = shape_bound(child) * scale_factor(pose.scale);
                kept.max(pose.translation.length() + child_radius)
            })
        }
    }
}

/// Largest absolute axis of `scale`, so a scaled shape's bound grows with it. A zero or
/// non-finite scale contributes nothing.
fn scale_factor(scale: Vec3) -> f32 {
    if !scale.is_finite() {
        return 0.0;
    }
    scale.x.abs().max(scale.y.abs()).max(scale.z.abs())
}

/// Scale, rotation and translation of `global`. A zero scale leaves no rotation in the matrix: the
/// rotation is then `local`'s (none without it) and the scale the length of each axis.
fn finite_parts(global: &GlobalTransform, local: Option<&Transform>) -> (Vec3, Quat, Vec3) {
    if global.0.matrix3.determinant().abs() > 1e-12 {
        let (scale, rotation, translation) = global.0.to_scale_rotation_translation();
        if scale.is_finite() && rotation.is_finite() {
            return (scale, rotation, translation);
        }
    }
    let axes = &global.0.matrix3;
    let scale = Vec3::new(axes.x_axis.length(), axes.y_axis.length(), axes.z_axis.length());
    let rotation = local.map_or(Quat::IDENTITY, |local| local.rotation);
    (scale, rotation, Vec3::from(global.0.translation))
}

fn pose_of(global: Option<&GlobalTransform>, local: Option<&Transform>) -> Option<(Vec3, Quat)> {
    if let Some(global) = global {
        let (_, rotation, position) = finite_parts(global, local);
        Some((position, rotation))
    } else {
        local.map(|local| (local.translation, local.rotation))
    }
}

/// A collider row gathered before the physics world is borrowed.
struct HeldSolid {
    entity: Entity,
    offset: Transform,
    radius: f32,
    layer_index: u16,
    fallback: Option<(Vec3, Quat)>,
}

fn push_solid(
    solids: &mut Vec<Solid>,
    pos: Vec3,
    rot: Quat,
    item: &HeldSolid,
    layer_names: &Option<Vec<String>>,
) {
    let center = pos + rot * item.offset.translation;
    if !center.is_finite() {
        return;
    }
    let layer = match layer_names {
        None => None,
        Some(names) => {
            let name = names
                .get(usize::from(item.layer_index))
                .map(String::as_str)
                .unwrap_or("");
            if name.is_empty() {
                return;
            }
            Some(name.to_owned())
        }
    };
    solids.push(Solid {
        center,
        radius: item.radius,
        layer,
    });
}

fn snapshot_transform(local: &Transform, global: Option<&GlobalTransform>) -> Transform {
    match global {
        Some(global) => {
            let (scale, rotation, translation) = finite_parts(global, Some(local));
            Transform {
                translation,
                rotation,
                scale,
            }
        }
        None => *local,
    }
}

#[derive(Default)]
pub(super) struct Preview {
    core: Option<DriverCore>,
    params: BTreeMap<String, ParamValue>,
    vars: BTreeMap<String, VarValue>,
    inputs: BTreeMap<String, [f32; 2]>,
    scene: Scene,
    render_world: Option<World>,
    pub running: bool,
    pub stale: bool,
    pub live: bool,
    pub entity: Option<u64>,
    pub tick: u64,
    pub seed: u64,
    pub evaluated_revision: u64,
    pub steps: u64,
    pub pose: CameraPose,
    pub diagnostics: Vec<String>,
    pub trace_states: BTreeMap<String, BTreeMap<usize, bool>>,
    pub texture: Option<egui::TextureHandle>,
    last_render: Option<(u64, u64)>,
    warm: crate::preview_worker::AsyncPreview<()>,
    instance: Option<u64>,
    view: Option<crate::views::ViewCamera>,
}

fn has_hook(director: &DirectorDef) -> Option<&str> {
    match director {
        DirectorDef::Hook(name) => Some(name),
        DirectorDef::Ranked(ranks) => ranks.iter().find_map(|rank| has_hook(&rank.director)),
        _ => None,
    }
}

impl Preview {
    pub fn validate(asset: &CameraAsset) -> Result<(), RpcError> {
        let issues = asset.validate(&|_| true);
        if issues.iter().any(|issue| issue.severity == Severity::Error) {
            return Err(reason_error("camera_asset_invalid", format!("{issues:?}")));
        }
        if let Some(hook) = has_hook(&asset.director) {
            return Err(reason_error(
                "camera_canvas_preview_unavailable",
                tr!(
                    "ed-camera-panel-canvas-hook-unavailable",
                    "Unresolved preview hook: { $hook }",
                    hook = hook
                ),
            ));
        }
        Ok(())
    }

    pub fn bind(&mut self, asset: &CameraAsset, revision: u64) -> Result<(), RpcError> {
        Self::validate(asset)?;
        self.running = false;
        self.tick = 0;
        self.evaluated_revision = revision;
        self.stale = false;
        self.core = Some(DriverCore::new(Arc::new(asset.clone()), self.seed, 0));
        self.params.clear();
        self.vars.clear();
        self.inputs.clear();
        self.pose = CameraPose::default();
        self.trace_states.clear();
        self.texture = None;
        self.last_render = None;
        Ok(())
    }

    pub fn set_param(&mut self, name: &str, value: ParamValue) -> Result<(), RpcError> {
        self.core_mut()?
            .set_param(name, value.clone())
            .map_err(|e| reason_error(e.code(), e.to_string()))?;
        self.params.insert(name.to_owned(), value);
        Ok(())
    }

    pub fn set_var(&mut self, name: &str, value: VarValue) -> Result<(), RpcError> {
        self.core_mut()?
            .set_var(name, value)
            .map_err(|e| reason_error(e.code(), e.to_string()))?;
        self.vars.insert(name.to_owned(), value);
        Ok(())
    }

    pub fn set_input(&mut self, name: &str, value: [f32; 2]) -> Result<(), RpcError> {
        self.core_mut()?
            .set_input(name, value)
            .map_err(|e| reason_error(e.code(), e.to_string()))?;
        self.inputs.insert(name.to_owned(), value);
        Ok(())
    }

    pub fn refresh(&mut self, world: &mut World, asset: &CameraAsset, revision: u64) -> Result<(), RpcError> {
        Self::validate(asset)?;
        let params = self.params.clone();
        let vars = self.vars.clone();
        let inputs = self.inputs.clone();
        let mut candidate = DriverCore::new(Arc::new(asset.clone()), self.seed, 0);
        for (key, value) in &params {
            candidate
                .set_param(key, value.clone())
                .map_err(|e| reason_error(e.code(), e.to_string()))?;
        }
        for (key, value) in &vars {
            candidate
                .set_var(key, *value)
                .map_err(|e| reason_error(e.code(), e.to_string()))?;
        }
        for (key, value) in &inputs {
            candidate
                .set_input(key, *value)
                .map_err(|e| reason_error(e.code(), e.to_string()))?;
        }
        self.reset(world, asset, revision, self.seed)?;
        self.core = Some(candidate);
        self.params = params;
        self.vars = vars;
        self.inputs = inputs;
        Ok(())
    }

    pub fn reset(
        &mut self,
        world: &mut World,
        asset: &CameraAsset,
        revision: u64,
        seed: u64,
    ) -> Result<(), RpcError> {
        Self::validate(asset)?;
        let _span = tracing::debug_span!("camera_canvas_preview").entered();
        self.seed = seed;
        self.bind(asset, revision)?;
        self.params.clear();
        self.vars.clear();
        self.inputs.clear();
        self.scene = Scene::default();
        let selected = world
            .get_resource::<crate::selection::Selection>()
            .and_then(|selection| selection.primary());
        let mut named: Vec<(Entity, String, (Vec3, Quat))> = Vec::new();
        let mut drive: Option<(Entity, (Vec3, Quat))> = None;
        for (entity, name, global, local) in world
            .query::<(
                Entity,
                Option<&Name>,
                Option<&GlobalTransform>,
                Option<&Transform>,
            )>()
            .iter(world)
        {
            let Some(pose) = pose_of(global, local) else {
                continue;
            };
            if let Some(name) = name {
                named.push((entity, name.0.to_string(), pose));
            }
            if Some(entity) == selected {
                drive = Some((entity, pose));
            }
        }
        let mut held: Vec<HeldSolid> = Vec::new();
        for (entity, collider, global, local) in world
            .query::<(
                Entity,
                &regia_physics::Collider,
                Option<&GlobalTransform>,
                Option<&Transform>,
            )>()
            .iter(world)
        {
            let Some(role) = collider.effective_role() else {
                continue;
            };
            if role == regia_physics::ColliderRole::Sensor {
                continue;
            }
            let radius = shape_bound(&collider.shape) * scale_factor(collider.offset.scale);
            if !(radius.is_finite() && radius > 0.0) {
                continue;
            }
            held.push(HeldSolid {
                entity,
                offset: collider.offset,
                radius,
                layer_index: collider.layer.index,
                fallback: pose_of(global, local),
            });
        }
        let layer_names = world
            .get_resource::<regia_physics::PhysicsLayers>()
            .map(|layers| layers.names.clone());
        let has_physics_world = world.get_resource::<regia_physics::PhysicsWorld>().is_some();
        if let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() {
            for (entity, _, pose) in &mut named {
                if let Some(body) = regia_physics::pd::body_pose(physics, *entity) {
                    *pose = body;
                }
            }
            if let Some((entity, pose)) = &mut drive
                && let Some(body) = regia_physics::pd::body_pose(physics, *entity)
            {
                *pose = body;
            }
            for item in &held {
                let Some(pose) = regia_physics::pd::body_pose(physics, item.entity).or(item.fallback) else {
                    continue;
                };
                push_solid(&mut self.scene.solids, pose.0, pose.1, item, &layer_names);
            }
        } else {
            for item in &held {
                let Some(pose) = item.fallback else {
                    continue;
                };
                push_solid(&mut self.scene.solids, pose.0, pose.1, item, &layer_names);
            }
        }
        for (_, name, pose) in named {
            self.scene.targets.insert(name, pose);
        }
        self.scene.target = drive.map(|(_, pose)| pose);
        for (name, spline, global) in world
            .query::<(&Name, &Spline, Option<&GlobalTransform>)>()
            .iter(world)
        {
            if spline.validate().is_ok() {
                self.scene.rails.insert(
                    name.0.to_string(),
                    Arc::new(SplineCurve::new(spline, global.map(|g| &g.0))),
                );
            }
        }
        let mut render_world = World::new();
        for (mesh, local, global) in world
            .query::<(&regia_render::MeshRenderer, &Transform, Option<&GlobalTransform>)>()
            .iter(world)
        {
            let pose = snapshot_transform(local, global);
            render_world.spawn((mesh.clone(), pose, GlobalTransform(pose.compute_affine())));
        }
        for light in world.query::<&regia_render::DirectionalLight>().iter(world) {
            render_world.spawn(light.clone());
        }
        for (light, transform, global) in world
            .query::<(&regia_render::PointLight, &Transform, &GlobalTransform)>()
            .iter(world)
        {
            let pose = snapshot_transform(transform, Some(global));
            render_world.spawn((light.clone(), pose, GlobalTransform(pose.compute_affine())));
        }
        for (light, transform, global) in world
            .query::<(&regia_render::SpotLight, &Transform, &GlobalTransform)>()
            .iter(world)
        {
            let pose = snapshot_transform(transform, Some(global));
            render_world.spawn((light.clone(), pose, GlobalTransform(pose.compute_affine())));
        }
        self.render_world = Some(render_world);
        // A physics world, or any solid collider, is a snapshot: casts miss when nothing is in
        // the way, and the no-physics diagnostic stays only when neither is present.
        self.diagnostics = Vec::new();
        if !has_physics_world && self.scene.solids.is_empty() {
            self.diagnostics.push(tr!(
                "ed-camera-panel-canvas-no-physics",
                "Preview has no physics snapshot; collision uses the camera framework's no-physics behavior."
            ));
        }
        if self.scene.target.is_none() {
            self.diagnostics.push(tr!(
                "ed-camera-panel-canvas-no-target",
                "Select a scene target and Reset to capture its pose."
            ));
        }
        self.texture = None;
        self.last_render = None;
        Ok(())
    }

    pub fn step(&mut self, count: usize) -> Result<(), RpcError> {
        let _span = tracing::debug_span!("camera_canvas_preview").entered();
        if self.live || self.stale {
            return Err(reason_error(
                "camera_canvas_preview_unavailable",
                tr!(
                    "ed-camera-panel-canvas-error-preview-inactive",
                    "Preview is stale or in Live driver mode."
                ),
            ));
        }
        let core = self.core.as_mut().ok_or_else(|| {
            reason_error(
                "camera_canvas_preview_unavailable",
                tr!(
                    "ed-camera-panel-canvas-error-reset-the-preview-before-stepping",
                    "Reset the preview before stepping."
                ),
            )
        })?;
        self.scene
            .missing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        for _ in 0..count {
            self.pose = core.step(1.0 / 60.0, &self.scene, &CameraHooks::default(), self.pose);
            self.tick = self.tick.saturating_add(1);
            self.steps = self.steps.saturating_add(1);
        }
        self.trace_states = core
            .rig_infos()
            .into_iter()
            .map(|rig| {
                (
                    rig.name,
                    rig.trace
                        .into_iter()
                        .map(|node| (node.index, node.skipped))
                        .collect(),
                )
            })
            .collect();
        Ok(())
    }

    pub fn core_mut(&mut self) -> Result<&mut DriverCore, RpcError> {
        if self.live || self.stale {
            return Err(reason_error(
                "camera_canvas_preview_unavailable",
                tr!(
                    "ed-camera-panel-canvas-error-overrides-unbound",
                    "Reset a valid Preview before setting overrides."
                ),
            ));
        }
        self.core.as_mut().ok_or_else(|| {
            reason_error(
                "camera_canvas_preview_unavailable",
                tr!(
                    "ed-camera-panel-canvas-error-reset-the-preview-first",
                    "Reset the preview first."
                ),
            )
        })
    }

    fn diagnostics(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .cloned()
            .chain(
                self.scene
                    .missing
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .cloned(),
            )
            .collect()
    }

    pub fn json(&self, revision: u64, live: Option<&Value>) -> Value {
        let trace: Vec<Value> = if self.stale || self.live {
            Vec::new()
        } else {
            self.core.as_ref().into_iter().flat_map(|core| {
                let graph = super::camera_graph::rig_graph(core.asset());
                core.rig_infos().into_iter().map(move |rig| {
                    let definition = graph.rigs.iter().find(|r| r.name == rig.name);
                    json!({"rig":rig.name, "weight":rig.weight, "nodes":rig.trace.iter().map(|node| json!({
                        "index":node.index, "kind":node.kind, "skipped":node.skipped,
                        "path":definition.and_then(|r| r.nodes.get(node.index)).map(|n| &n.path),
                        "pose":{"position":node.pose.position.to_array(), "yaw":node.pose.yaw, "pitch":node.pose.pitch, "roll":node.pose.roll, "fov_deg":node.pose.fov_deg}
                    })).collect::<Vec<_>>()})
                })
            }).collect()
        };
        json!({
            "mode": if self.live { "live_driver" } else { "preview" }, "running": self.running,
            "tick": self.tick, "seed": self.seed, "source_revision": revision,
            "evaluated_revision": self.evaluated_revision, "stale": self.stale,
            "status": if self.stale { "stale" } else if self.core.is_some() { "ready" } else { "unbound" },
            "pose": { "position": self.pose.position.to_array(), "yaw": self.pose.yaw, "pitch": self.pose.pitch,
                "roll": self.pose.roll, "fov_deg": self.pose.fov_deg, "aim": self.pose.aim.map(|a| a.to_array()) },
            "trace": trace, "diagnostics": self.diagnostics(), "evaluation_steps": self.steps,
            "overrides": {
                "params": self.params.iter().map(|(key,value)| (key, super::param_json(value))).collect::<BTreeMap<_,_>>(),
                "variables": self.vars.iter().map(|(key,value)| (key, super::var_json(value))).collect::<BTreeMap<_,_>>(),
                "inputs": self.inputs,
            },
            "live": if self.live { live.cloned().unwrap_or(Value::Null) } else { Value::Null },
        })
    }

    pub fn overrides_ui(&self, ui: &mut egui::Ui, asset: &CameraAsset) -> Option<Value> {
        let mut command = None;
        egui::CollapsingHeader::new(tr!(
            "ed-camera-panel-canvas-overrides", "Preview overrides"
        )).show(ui, |ui| {
            ui.add_enabled_ui(self.core.is_some() && !self.stale && !self.live, |ui| {
                let row_height = ui.spacing().interact_size.y;
                let count = asset.params.len() + asset.variables.len() + asset.inputs.len();
                egui::ScrollArea::vertical().id_salt("camera-preview-overrides")
                    .max_height(row_height * 8.0)
                    .show_rows(ui, row_height, count, |ui, range| {
                        for index in range {
                            ui.push_id(index, |ui| {
                                if index < asset.params.len() {
                                    if let Some((name, default)) = asset.params.iter().nth(index) {
                                        let mut value = self.params.get(name).unwrap_or(default).clone();
                                        if override_param(ui, name, &mut value) {
                                            command = Some(json!({"op":"set_param", "name":name, "value":super::param_json(&value)}));
                                        }
                                    }
                                } else if let Some(variable) = asset.variables.get(index - asset.params.len()) {
                                    let mut value = self.vars.get(&variable.name).copied().unwrap_or(variable.default);
                                    let mut param = match value {
                                        VarValue::Bool(v) => ParamValue::Bool(v),
                                        VarValue::Float(v) => ParamValue::Float(v),
                                        VarValue::Vec3(v) => ParamValue::Vec3(v),
                                        VarValue::YawPitch(yaw, pitch) => ParamValue::Vec3([yaw, pitch, 0.0]),
                                    };
                                    let changed = if let VarValue::YawPitch(yaw, pitch) = &mut value {
                                        override_axes(ui, &variable.name, &mut [yaw, pitch])
                                    } else {
                                        let changed = override_param(ui, &variable.name, &mut param);
                                        value = match param {
                                            ParamValue::Bool(v) => VarValue::Bool(v),
                                            ParamValue::Float(v) => VarValue::Float(v),
                                            ParamValue::Vec3(v) => VarValue::Vec3(v),
                                            _ => value,
                                        };
                                        changed
                                    };
                                    if changed {
                                        command = Some(json!({"op":"set_var", "name":variable.name, "value":super::var_json(&value)}));
                                    }
                                } else {
                                    let slot = index - asset.params.len() - asset.variables.len();
                                    if let Some(input) = asset.inputs.get(slot) {
                                        let [mut x, mut y] = self.inputs.get(&input.name).copied().unwrap_or([0.0;2]);
                                        let changed = match input.kind {
                                            regia_framework::camera::asset::SlotKind::Axis1 => override_axes(ui, &input.name, &mut [&mut x]),
                                            regia_framework::camera::asset::SlotKind::Axis2 => override_axes(ui, &input.name, &mut [&mut x, &mut y]),
                                        };
                                        if changed {
                                            command = Some(json!({"op":"set_input", "slot":input.name, "value":[x,y]}));
                                        }
                                    }
                                }
                            });
                        }
                    });
            });
        });
        command
    }

    pub fn draw(&mut self, ui: &mut egui::Ui, device: Option<&regia_render::RenderDevice>, revision: u64) {
        static NEXT_INSTANCE: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(u64::MAX - 0x0043_0000);
        let instance_id = *self
            .instance
            .get_or_insert_with(|| NEXT_INSTANCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let context_key = egui::Id::new(("camera-preview-context", instance_id));
        let seen = ui.ctx().data_mut(|data| {
            let seen = data.get_temp::<bool>(context_key).unwrap_or(false);
            data.insert_temp(context_key, true);
            seen
        });
        if !seen {
            self.texture = None;
            self.last_render = None;
        }
        let key = (revision, self.tick);
        if !self.live
            && self.last_render != Some(key)
            && let (Some(device), Some(world)) = (device, self.render_world.as_mut())
        {
            if !crate::render::instance_renderer_warm(instance_id, 0, device) {
                if self.warm.requested() != Some(device.device_id()) {
                    let job = crate::render::warm_instance_renderer_job(device, world, instance_id, 0);
                    self.warm.request(device.device_id(), Some(ui.ctx()), job);
                }
                let label = tr!("ed-camera-panel-canvas-warming", "Preparing preview renderer…");
                let _ =
                    crate::brand_motion::working(ui, ("camera-preview-warming", instance_id), Some(&label));
                return;
            }
            let mut camera = crate::viewport_pilot::camera_at(
                &crate::viewport::EditorCamera::default(),
                self.pose.position,
                self.pose.rotation(),
            );
            camera.fov_deg = self.pose.fov_deg;
            let instance = crate::viewport_instance::ViewportInstance {
                id: instance_id,
                camera: camera.clone(),
                layout: crate::views::ViewportLayout {
                    game_view: true,
                    ..Default::default()
                },
                settings: Default::default(),
                link: None,
            };
            let request = crate::render::PaneRequest {
                pane: 0,
                kind: crate::views::ViewKind::Perspective,
                camera,
                width: 320,
                height: 180,
                ids: false,
                warm_frames: 0,
                debug_view: regia_render::DebugViewMode::Lit,
                reference: None,
            };
            if let Some(frame) = crate::render::render_instance_pane(device, world, &instance, &request) {
                self.view = Some(frame.view);
                self.texture = Some(ui.ctx().load_texture(
                    "camera-canvas-preview",
                    frame.image,
                    egui::TextureOptions::LINEAR,
                ));
                self.last_render = Some(key);
            }
        }
        match self.texture.as_ref().filter(|_| !self.live) {
            Some(texture) => {
                let width = (crate::graph_kit::preview::NODE_SWATCH_SIDE * 6.0).min(ui.available_width());
                let response = ui.image((texture.id(), egui::vec2(width, width * 9.0 / 16.0)));
                if let (Some(core), Some(view)) = (&self.core, &self.view) {
                    let mut guides = regia_render::gizmos::GizmoBuffer::<
                        regia_render::gizmos::DefaultGizmoConfigGroup,
                    >::new();
                    for rig in &core.rig_infos() {
                        regia_framework::camera::debug::draw_rig(&mut guides, rig);
                    }
                    let vertices = guides.buffer();
                    let size = regia_core::math::Vec2::new(response.rect.width(), response.rect.height());
                    let painter = ui.painter().with_clip_rect(response.rect);
                    let stroke = egui::Stroke::new(
                        crate::theme::FOCUS_RING_WIDTH,
                        crate::theme::ui_tokens(ui.ctx()).signal,
                    );
                    let draw = |a: Vec3, b: Vec3| {
                        if a.is_finite()
                            && b.is_finite()
                            && let (Some(a), Some(b)) = (view.project(a, size), view.project(b, size))
                        {
                            painter.line_segment(
                                [
                                    response.rect.min + egui::vec2(a.x, a.y),
                                    response.rect.min + egui::vec2(b.x, b.y),
                                ],
                                stroke,
                            );
                        }
                    };
                    for &[a, b] in vertices.list_positions.as_chunks::<2>().0 {
                        draw(a, b);
                    }
                    for pair in vertices.strip_positions.windows(2) {
                        draw(pair[0], pair[1]);
                    }
                }
            }
            None => {
                crate::graph_kit::preview::show(
                    ui,
                    crate::graph_kit::preview::Slot::Failed(&tr!(
                        "ed-camera-panel-canvas-preview-no-picture",
                        "A preview picture requires a render device and a bound Preview."
                    )),
                    crate::graph_kit::preview::NODE_SWATCH_SIDE,
                );
            }
        }
        ui.label(tr!(
            "ed-camera-panel-canvas-pose",
            "Tick { $tick }, position { $position }, field of view { $fov }°",
            tick = self.tick,
            position = format!("{:?}", self.pose.position.to_array()),
            fov = self.pose.fov_deg
        ));
        for diagnostic in self.diagnostics() {
            ui.weak(diagnostic);
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        if let Some(instance) = self.instance {
            crate::render::release_instance_renderers(instance);
        }
    }
}

fn override_axes(ui: &mut egui::Ui, name: &str, axes: &mut [&mut f32]) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let label = ui.label(name);
        for (index, value) in axes.iter_mut().enumerate() {
            let response = ui.add(egui::DragValue::new(&mut **value).speed(0.01));
            let response = crate::a11y_audit::name(
                response,
                egui::WidgetType::DragValue,
                &tr!(
                    "ed-camera-panel-canvas-override-axis",
                    "{ $name }, axis { $axis }",
                    name = name,
                    axis = index + 1
                ),
            );
            changed |= response.labelled_by(label.id).changed();
        }
    });
    changed
}

fn override_param(ui: &mut egui::Ui, name: &str, value: &mut ParamValue) -> bool {
    if let ParamValue::Vec3([x, y, z]) = value {
        return override_axes(ui, name, &mut [x, y, z]);
    }
    ui.horizontal(|ui| {
        let label = ui.label(name);
        let response = match value {
            ParamValue::Bool(v) => ui.checkbox(v, name),
            ParamValue::Int(v) => ui.add(egui::DragValue::new(v)),
            ParamValue::Float(v) => ui.add(egui::DragValue::new(v).speed(0.01)),
            ParamValue::Name(v) => ui.add(crate::controls::floor_text_line(ui, v)),
            ParamValue::Vec3(_) => unreachable!("vector handled above"),
        };
        response.labelled_by(label.id).changed()
    })
    .inner
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_app::prelude::{App, MinimalPlugins, TimeUpdateStrategy};
    use regia_physics::{
        Collider, ColliderRole, ColliderShape, PhysicsWorld, QueryFilter, RigidBody, WorldQueries,
    };
    use regia_scene::prelude::Name;

    use super::*;

    /// A synced static sphere whose rapier pose has moved off its authored `Transform`, plus a
    /// closer sensor that queries must ignore.
    fn moved_solid() -> (App, regia_ecs::prelude::Entity, Vec3, f32) {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins)
            .add_plugins((regia_scene::ScenePlugin, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                1.0 / 60.0,
            )));
        app.update();
        let authored = Vec3::new(0.0, 0.0, 4.0);
        let moved = Vec3::new(0.0, 0.0, 8.0);
        let solid = app
            .world_mut()
            .spawn((
                Name::new("mover"),
                Transform::from_translation(authored),
                RigidBody::static_body(),
                Collider {
                    shape: ColliderShape::Sphere { radius: 0.5 },
                    ..Collider::default()
                },
            ))
            .id();
        app.world_mut().spawn((
            Name::new("trigger"),
            Transform::from_translation(Vec3::new(0.0, 0.0, 2.0)),
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                sensor: true,
                role: ColliderRole::Sensor,
                ..Collider::default()
            },
        ));
        let mut selection = crate::selection::Selection::default();
        selection.select(solid, crate::selection::SelectMode::Replace);
        app.world_mut().insert_resource(selection);
        let mut ready = false;
        for _ in 0..4 {
            app.update();
            ready = app.world().get::<regia_physics::BodyHandle>(solid).is_some();
            if ready {
                break;
            }
        }
        assert!(ready, "physics sync did not attach the solid");
        {
            let handle = *app.world().get::<regia_physics::BodyHandle>(solid).expect("body");
            let mut physics = app.world_mut().resource_mut::<PhysicsWorld>();
            let (_, rotation) = physics.body_pose(handle).expect("body pose");
            assert!(physics.set_body_pose(handle, moved, rotation, true));
        }
        app.world_mut()
            .resource_mut::<PhysicsWorld>()
            .step_simulation(Vec3::ZERO, 1.0 / 60.0);
        let query_radius = 0.25;
        (app, solid, moved, query_radius)
    }

    #[test]
    fn kib_camera_runtime_preview_physics_snapshot_matches_moved_body() {
        let (mut app, solid, moved, query_radius) = moved_solid();
        let body_pos = regia_physics::pd::body_pose(app.world().resource::<PhysicsWorld>(), solid)
            .expect("body pose")
            .0;
        assert!(
            (body_pos - moved).length() < 1.0e-3,
            "setup: the rapier body is at {body_pos:?}, not the authored transform"
        );
        let query_toi = {
            let world = app.world();
            let physics = world.resource::<PhysicsWorld>();
            WorldQueries {
                world: physics,
                layers: world.get_resource(),
            }
            .shapecast(
                &ColliderShape::Sphere { radius: query_radius },
                Transform {
                    translation: Vec3::ZERO,
                    ..Transform::default()
                },
                Vec3::Z,
                20.0,
                QueryFilter::new().exclude_sensors(),
            )
            .map(|hit| hit.time_of_impact)
            .expect("the source world hits the moved solid and skips the sensor")
        };
        let asset = super::super::edit::new_asset("preview");
        let mut preview = Preview::default();
        preview.reset(app.world_mut(), &asset, 1, 0).expect("reset");
        let captured = preview.scene.target.expect("selected drive target").0;
        assert!(
            (captured - moved).length() < 1.0e-3,
            "preview target {captured:?} follows the physics pose {moved:?}"
        );
        let named = preview
            .scene
            .targets
            .get("mover")
            .copied()
            .expect("named mover")
            .0;
        assert!((named - moved).length() < 1.0e-3, "named target {named:?}");
        assert!(
            preview
                .diagnostics
                .iter()
                .all(|line| !line.contains("no physics snapshot")),
            "a world with physics is not the no-physics fallback: {:?}",
            preview.diagnostics
        );
        let cast = preview
            .scene
            .cast_sphere(Vec3::ZERO, Vec3::Z, 20.0, query_radius, &[])
            .expect("preview collision hits the captured solid");
        assert!(
            (cast - query_toi).abs() < 1.0e-3,
            "preview toi {cast} matches the source capture {query_toi}"
        );
        assert!(
            preview
                .scene
                .cast_sphere(Vec3::ZERO, Vec3::ZERO, 20.0, query_radius, &[])
                .is_none()
        );
    }

    #[test]
    fn kib_camera_runtime_preview_without_physics_keeps_the_fallback() {
        let mut world = World::new();
        let asset = super::super::edit::new_asset("preview");
        let mut preview = Preview::default();
        preview.reset(&mut world, &asset, 1, 0).expect("reset");
        assert!(
            preview
                .diagnostics
                .iter()
                .any(|line| line.contains("no physics snapshot")),
            "{:?}",
            preview.diagnostics
        );
        assert!(
            preview
                .scene
                .cast_sphere(Vec3::ZERO, Vec3::Z, 4.0, 0.25, &[])
                .is_none()
        );
    }

    #[test]
    fn a_zero_scale_entity_has_a_finite_pose() {
        let turn = Quat::from_rotation_y(0.5);
        for scale in [Vec3::ZERO, Vec3::new(1.0, 0.0, 1.0)] {
            let local = Transform {
                translation: Vec3::ONE,
                rotation: turn,
                scale,
            };
            let global = GlobalTransform(local.compute_affine());
            let (position, rotation) = pose_of(Some(&global), Some(&local)).expect("pose");
            assert_eq!(position, Vec3::ONE);
            assert!(rotation.angle_between(turn) < 1e-3, "{scale}: {rotation}");
            assert!(
                pose_of(Some(&global), None).expect("pose").1.is_finite(),
                "{scale}"
            );
            let shown = snapshot_transform(&local, Some(&global));
            assert!(
                shown.translation.is_finite() && shown.rotation.is_finite() && shown.scale.is_finite(),
                "{shown:?}"
            );
            assert!((shown.scale - scale).length() < 1e-5, "{shown:?}");
        }
    }
}
