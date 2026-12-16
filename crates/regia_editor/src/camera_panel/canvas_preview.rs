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

#[derive(Default)]
struct Scene {
    targets: BTreeMap<String, (Vec3, Quat)>,
    rails: BTreeMap<String, Arc<SplineCurve>>,
    target: Option<(Vec3, Quat)>,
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

    fn cast_sphere(&self, _: Vec3, _: Vec3, _: f32, _: f32, _: &[String]) -> Option<f32> {
        None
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

fn snapshot_transform(local: &Transform, global: Option<&GlobalTransform>) -> Transform {
    match global {
        Some(global) => {
            let (scale, rotation, translation) = global.0.to_scale_rotation_translation();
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
        for (entity, name, global, local) in world
            .query::<(
                Entity,
                Option<&Name>,
                Option<&GlobalTransform>,
                Option<&Transform>,
            )>()
            .iter(world)
        {
            let pose = global
                .map(|global| {
                    let (_, rotation, position) = global.0.to_scale_rotation_translation();
                    (position, rotation)
                })
                .or_else(|| local.map(|local| (local.translation, local.rotation)));
            if let Some(pose) = pose {
                if let Some(name) = name {
                    self.scene.targets.insert(name.0.to_string(), pose);
                }
                if Some(entity) == selected {
                    self.scene.target = Some(pose);
                }
            }
        }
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
        self.diagnostics = vec![tr!(
            "ed-camera-panel-canvas-no-physics",
            "Preview has no physics snapshot; collision uses the camera framework's no-physics behavior."
        )];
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
            ParamValue::Name(v) => ui.text_edit_singleline(v),
            ParamValue::Vec3(_) => unreachable!("vector handled above"),
        };
        response.labelled_by(label.id).changed()
    })
    .inner
}
