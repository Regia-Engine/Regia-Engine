// SPDX-License-Identifier: MPL-2.0
//! Mesh tools over the shared geometry kernels, with background work and snapshot undo.

use crate::editor_jobs::WorkerJob;
use crate::engine::ecs::prelude::*;
use crate::l10n::EdStr;
use crate::modeling::{ModelSelection, ModelingDocument, ModelingMode};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_gen::edit::EditMesh;
use serde_json::{Value, json};

const OPS: [(&str, EdStr); 7] = [
    (
        "remesh_uniform",
        ed_str!("ed-geometry-processing-op-remesh-uniform", "Uniform remesh"),
    ),
    (
        "remesh_adaptive",
        ed_str!("ed-geometry-processing-op-remesh-adaptive", "Adaptive remesh"),
    ),
    ("fair", ed_str!("ed-geometry-processing-op-fair", "Fair surface")),
    (
        "fill_holes",
        ed_str!("ed-geometry-processing-op-fill-holes", "Fill holes"),
    ),
    (
        "curvature",
        ed_str!("ed-geometry-processing-op-curvature", "Curvature"),
    ),
    (
        "geodesic",
        ed_str!("ed-geometry-processing-op-geodesic", "Geodesic distance"),
    ),
    (
        "decimate",
        ed_str!("ed-geometry-processing-op-decimate", "Decimate"),
    ),
];
fn refusal(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "see agents/geometry-processing")
}
fn analysis(op: &str) -> bool {
    matches!(op, "curvature" | "geodesic")
}
fn topology_change(op: &str) -> bool {
    !analysis(op) && op != "fair"
}

#[derive(Debug)]
struct Pending {
    identity: u64,
    revision: u64,
    op: String,
    job: WorkerJob<Result<Value, RpcError>>,
}
#[derive(Resource, Debug, Default)]
struct State {
    pending: Option<Pending>,
    last: Option<Result<Value, String>>,
    last_op: String,
}

/// Start one mesh-tool job on the open modeling document. The operation ids match
/// `regia_agent::geometry_processing::run`. Poll `agent.job_status` for result statistics.
///
/// # Errors
/// `model_no_document`, `geometry_busy`, `geometry_attributes_locked`, `geometry_invalid_params`
/// or `job_start_failed`. Jobs can fail with kernel codes or `geometry_stale_document`.
pub fn start(world: &mut World, op: &str, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("editor_geometry_start", operation = op).entered();
    tick(world);
    if !OPS.iter().any(|(id, _)| *id == op) {
        return Err(refusal("geometry_invalid_params", "unknown mesh tool"));
    }
    if world.get_resource::<State>().is_some_and(|s| s.pending.is_some())
        || world
            .get_resource::<ModelingMode>()
            .is_some_and(ModelingMode::dragging)
    {
        return Err(refusal(
            "geometry_busy",
            "finish the running mesh operation or drag",
        ));
    }
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(|| refusal("model_no_document", "open a modeling document"))?;
    if topology_change(op) && (!doc.extra_uv_channels().is_empty() || !doc.uv_data().seams.is_empty()) {
        return Err(refusal(
            "geometry_attributes_locked",
            "topology tools require a single UV channel and no marked seams; preserve the original document before processing",
        ));
    }
    let (identity, revision, mesh) = (doc.identity(), doc.revision(), doc.mesh_arc());
    let opts = params.get("options").cloned().unwrap_or_else(|| json!({}));
    if !opts.is_object() {
        return Err(refusal("geometry_invalid_params", "options must be an object"));
    }
    let operation = op.to_owned();
    let worker_op = operation.clone();
    let job = WorkerJob::spawn(
        world,
        "geometry",
        "geometry",
        format!("Mesh {op}"),
        "regia-geometry",
        move |cx| {
            if cx.cancelled() {
                return Ok(json!({}));
            }
            cx.progress(Some(0.1), "Processing mesh");
            regia_agent::geometry_processing::run(&worker_op, &mesh, &opts)
        },
    )
    .map_err(|e| refusal("job_start_failed", e))?;
    let id = job.id.clone();
    world.get_resource_or_insert_with(State::default).pending = Some(Pending {
        identity,
        revision,
        op: operation,
        job,
    });
    Ok(json!({"job":id}))
}

/// Poll the geometry worker without waiting. A changed document rejects the result;
/// successful edits become one undo entry. Cancelled results never modify the document.
pub fn tick(world: &mut World) {
    let Some(mut pending) = world
        .get_resource_mut::<State>()
        .and_then(|mut s| s.pending.take())
    else {
        return;
    };
    let _span = tracing::info_span!("editor_geometry_publish").entered();
    pending
        .job
        .sync_row(world, "Mesh processing", pending.job.context().fraction());
    let Some(outcome) = pending.job.take() else {
        world.get_resource_or_insert_with(State::default).pending = Some(pending);
        return;
    };
    if pending.job.context().cancelled() {
        pending.job.end(world, Ok((json!({}), true)));
        return;
    }
    let result = outcome
        .map_err(|e| refusal("gen_invalid_input", e))
        .and_then(|r| r)
        .and_then(|out| {
            let doc = world
                .get_resource::<ModelingDocument>()
                .ok_or_else(|| refusal("geometry_stale_document", "document closed while processing"))?;
            if doc.identity() != pending.identity
                || doc.revision() != pending.revision
                || world
                    .get_resource::<ModelingMode>()
                    .is_some_and(ModelingMode::dragging)
            {
                return Err(refusal(
                    "geometry_stale_document",
                    "document changed while processing; run the tool again",
                ));
            }
            if !analysis(&pending.op) {
                let mesh: EditMesh = serde_json::from_value(out["mesh"].clone())
                    .map_err(|e| RpcError::internal(format!("geometry mesh: {e}")))?;
                let selection = if pending.op == "fair" {
                    doc.selection.clone()
                } else {
                    ModelSelection::default()
                };
                crate::modeling::commit(world, format!("Mesh {}", pending.op), mesh, selection);
            }
            Ok(out)
        });
    match result {
        Ok(out) => {
            pending.job.end(world, Ok((out.clone(), false)));
            let mut state = world.get_resource_or_insert_with(State::default);
            state.last = Some(Ok(out));
            state.last_op = pending.op;
        }
        Err(err) => {
            let code = err
                .data
                .as_ref()
                .and_then(|d| d["code"].as_str())
                .unwrap_or("gen_invalid_input");
            pending.job.end(world, Err((code, err.message.clone())));
            let mut state = world.get_resource_or_insert_with(State::default);
            state.last = Some(Err(err.message));
            state.last_op = pending.op;
        }
    }
}

const METHOD_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "options",
    kind: "object",
    required: false,
    description: "Operation parameters; see agents/geometry-processing. Defaults to an empty object.",
}];

fn method_schema(name: &'static str, tool: &'static str, read_only: bool) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description: "Process the open modeling mesh in a background job. Poll agent.job_status for statistics and the result; successful edits are one undo step. See agents/geometry-processing.",
        params: METHOD_PARAMS,
        result: "{ job }",
        mutating: !read_only,
        permission: if read_only {
            Permission::Read
        } else {
            Permission::EditScene
        },
    }
}

/// The seven editor mesh-tool contracts. Each starts a cancellable `geometry:<n>` job.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![
        (
            method_schema("editor.model_remesh_uniform", "model_remesh_uniform", false),
            |world, p| start(world, "remesh_uniform", p),
        ),
        (
            method_schema("editor.model_remesh_adaptive", "model_remesh_adaptive", false),
            |world, p| start(world, "remesh_adaptive", p),
        ),
        (
            method_schema("editor.model_fair", "model_fair", false),
            |world, p| start(world, "fair", p),
        ),
        (
            method_schema("editor.model_fill_holes", "model_fill_holes", false),
            |world, p| start(world, "fill_holes", p),
        ),
        (
            method_schema("editor.model_curvature", "model_curvature", true),
            |world, p| start(world, "curvature", p),
        ),
        (
            method_schema("editor.model_geodesic", "model_geodesic", true),
            |world, p| start(world, "geodesic", p),
        ),
        (
            method_schema("editor.model_decimate", "model_decimate", false),
            |world, p| start(world, "decimate", p),
        ),
    ]
}

#[derive(Resource, Clone)]
struct Form {
    op: usize,
    length: f64,
    min: f64,
    max: f64,
    error: f64,
    iterations: u32,
    project: bool,
    curvature: bool,
    hole_edges: usize,
    material: u32,
    refine: bool,
    refine_iterations: u32,
    source: u32,
    target: usize,
    frame: Option<u64>,
    message: String,
}
impl Default for Form {
    fn default() -> Self {
        Self {
            op: 0,
            length: 0.1,
            min: 0.05,
            max: 0.2,
            error: 0.01,
            iterations: 5,
            project: true,
            curvature: false,
            hole_edges: 256,
            material: 0,
            refine: true,
            refine_iterations: 5,
            source: 0,
            target: 1000,
            frame: None,
            message: String::new(),
        }
    }
}
impl Form {
    fn options(&self) -> Value {
        match OPS[self.op].0 {
            "remesh_uniform" => {
                json!({"edge_length":self.length,"iterations":self.iterations,"project":self.project})
            }
            "remesh_adaptive" => {
                json!({"min_edge_length":self.min,"max_edge_length":self.max,"approx_error":self.error,"iterations":self.iterations,"project":self.project})
            }
            "fair" => json!({"objective":if self.curvature {"curvature"} else {"area"}}),
            "fill_holes" => {
                json!({"max_edges":self.hole_edges,"material":self.material,"refine":self.refine,"refinement_iterations":self.refine_iterations})
            }
            "geodesic" => json!({"sources":[self.source]}),
            "decimate" => json!({"target_triangles":self.target}),
            _ => json!({}),
        }
    }
}

/// Draw the modeling toolbar's Mesh tools menu. Parameters are session-only; each
/// Apply uses the same operation and options as the corresponding editor agent method.
pub fn menu(world: &mut World, ui: &mut egui::Ui) {
    let mut form = world.get_resource_or_insert_with(Form::default).clone();
    let mut apply = false;
    let busy = world.get_resource::<State>().is_some_and(|s| s.pending.is_some());
    ui.menu_button(tr!("ed-geometry-processing-menu", "Mesh tools"), |ui| {
        egui::ComboBox::from_id_salt("mesh_processing_op")
            .selected_text(OPS[form.op].1.text())
            .show_ui(ui, |ui| {
                for (i, (_, label)) in OPS.iter().enumerate() {
                    ui.selectable_value(&mut form.op, i, label.text());
                }
            });
        match OPS[form.op].0 {
            "remesh_uniform" => {
                ui.label(tr!("ed-geometry-processing-edge-length", "Edge length"));
                ui.add(
                    egui::DragValue::new(&mut form.length)
                        .speed(0.01)
                        .range(0.0001..=1e6),
                );
            }
            "remesh_adaptive" => {
                ui.label(tr!(
                    "ed-geometry-processing-min-edge-length",
                    "Minimum edge length"
                ));
                ui.add(
                    egui::DragValue::new(&mut form.min)
                        .speed(0.01)
                        .range(0.0001..=1e6),
                );
                ui.label(tr!(
                    "ed-geometry-processing-max-edge-length",
                    "Maximum edge length"
                ));
                ui.add(
                    egui::DragValue::new(&mut form.max)
                        .speed(0.01)
                        .range(0.0001..=1e6),
                );
                ui.label(tr!(
                    "ed-geometry-processing-approximation-error",
                    "Approximation error"
                ));
                ui.add(
                    egui::DragValue::new(&mut form.error)
                        .speed(0.001)
                        .range(0.000001..=1e6),
                );
            }
            "fair" => {
                ui.checkbox(
                    &mut form.curvature,
                    tr!(
                        "ed-geometry-processing-minimize-curvature",
                        "Minimize curvature (off: area)"
                    ),
                );
                ui.label(tr!(
                    "ed-geometry-processing-anchor-hint",
                    "Select anchor vertices for a closed surface."
                ));
            }
            "fill_holes" => {
                ui.label(tr!("ed-geometry-processing-max-hole-edges", "Maximum hole edges"));
                ui.add(egui::DragValue::new(&mut form.hole_edges).range(3..=256));
                ui.label(tr!(
                    "ed-geometry-processing-new-material",
                    "New triangle material"
                ));
                ui.add(egui::DragValue::new(&mut form.material).range(0..=255));
                ui.checkbox(
                    &mut form.refine,
                    tr!("ed-geometry-processing-refine-patch", "Refine and fair patch"),
                );
                if form.refine {
                    ui.label(tr!(
                        "ed-geometry-processing-refinement-passes",
                        "Refinement passes"
                    ));
                    ui.add(egui::DragValue::new(&mut form.refine_iterations).range(1..=10));
                }
            }
            "geodesic" => {
                ui.label(tr!("ed-geometry-processing-source-vertex", "Source vertex"));
                ui.add(egui::DragValue::new(&mut form.source));
            }
            "decimate" => {
                ui.label(tr!("ed-geometry-processing-target-triangles", "Target triangles"));
                ui.add(egui::DragValue::new(&mut form.target).range(4..=65536));
            }
            _ => {}
        }
        if form.op < 2 {
            ui.label(tr!("ed-geometry-processing-iterations", "Iterations"));
            ui.add(egui::DragValue::new(&mut form.iterations).range(1..=16));
            ui.checkbox(
                &mut form.project,
                tr!("ed-geometry-processing-project", "Project to original surface"),
            );
        }
        apply = ui
            .add_enabled(
                !busy,
                egui::Button::new(tr!("ed-geometry-processing-run", "Run mesh tool")),
            )
            .clicked();
        if !form.message.is_empty() {
            ui.label(&form.message);
        }
        if let Some(last) = world.get_resource::<State>().and_then(|s| s.last.as_ref()) {
            match last {
                Ok(out) => {
                    let stats = &out["stats"];
                    if let Some(triangles) = stats["triangles"].as_u64() {
                        ui.label(tr!(
                            "ed-geometry-processing-mesh-counts",
                            "{ $vertices ->\n    [one] { $vertices } vertex\n   *[other] { $vertices } vertices\n}, { $triangles ->\n    [one] { $triangles } triangle\n   *[other] { $triangles } triangles\n}",
                            vertices = stats["vertices"],
                            triangles = triangles
                        ));
                        ui.label(tr!(
                            "ed-geometry-processing-edge-lengths",
                            "Edge lengths: { $min } to { $max }",
                            min = stats["min_edge_length"],
                            max = stats["max_edge_length"]
                        ));
                        let op = world
                            .get_resource::<State>()
                            .map(|s| s.last_op.as_str())
                            .unwrap_or("");
                        match op {
                            "remesh_uniform" | "remesh_adaptive" => {
                                ui.label(tr!(
                                    "ed-geometry-processing-edges-in-band",
                                    "{ $in_band } / { $edges } edges in target band",
                                    in_band = stats["edges_in_band"],
                                    edges = stats["edges"]
                                ));
                            }
                            "fill_holes" => {
                                ui.label(tr!(
                                    "ed-geometry-processing-holes-filled",
                                    "{ $holes ->\n    [one] { $holes } hole filled\n   *[other] { $holes } holes filled\n}",
                                    holes = stats["holes_filled"]
                                ));
                            }
                            "decimate" => {
                                ui.label(if stats["target_reached"] == true {
                                    tr!("ed-geometry-processing-target-reached", "Triangle target reached")
                                } else {
                                    tr!(
                                        "ed-geometry-processing-target-prevented",
                                        "Constraints prevented the triangle target"
                                    )
                                });
                            }
                            _ => {}
                        }
                    } else {
                        ui.label(tr!(
                            "ed-geometry-processing-vertices-analyzed",
                            "{ $vertices ->\n    [one] { $vertices } vertex analyzed\n   *[other] { $vertices } vertices analyzed\n}",
                            vertices = stats["vertices"]
                        ));
                    }
                }
                Err(message) => {
                    ui.label(message);
                }
            }
        }
    });
    let frame = ui.ctx().cumulative_frame_nr();
    if apply && form.frame != Some(frame) {
        form.frame = Some(frame);
        let mut options = form.options();
        if OPS[form.op].0 == "fair"
            && let Some(doc) = world.get_resource::<ModelingDocument>()
        {
            options["locked_vertices"] = json!(doc.selection.touched_vertices(doc.mesh()));
        }
        let params = json!({"options":options});
        form.message = match start(world, OPS[form.op].0, &params) {
            Ok(out) => format!("Job {}", out["job"]),
            Err(e) => e.message,
        };
    }
    world.insert_resource(form);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn world() -> World {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        crate::agent_ext::install(app.world_mut());
        crate::modeling_export::new_document(
            app.world_mut(),
            &crate::modeling_export::NewSeed::Primitive(
                regia_asset_pipeline::modeling_document::PrimitiveShape::Box,
                [1., 1., 1.],
            ),
            true,
        )
        .expect("document");
        std::mem::take(app.world_mut())
    }
    fn finish_job(world: &mut World) {
        if let Some(mut state) = world.get_resource_mut::<State>()
            && let Some(p) = state.pending.as_mut()
        {
            p.job.wait();
        }
        tick(world);
    }
    #[test]
    fn geometry_analysis_is_read_only_and_edits_undo() {
        let mut world = world();
        let mesh = EditMesh {
            positions: vec![[1., 1., 1.], [-1., -1., 1.], [-1., 1., -1.], [1., -1., -1.]],
            uvs: Vec::new(),
            triangles: vec![[0, 1, 3], [0, 3, 2], [1, 2, 3]],
            materials: vec![0, 0, 0],
        };
        let file = regia_asset_pipeline::modeling_document::ModelingDocumentFile::new(
            regia_asset_pipeline::modeling_document::ModelSeed::Empty,
            None,
            mesh,
        );
        crate::modeling::open_document(
            &mut world,
            ModelingDocument::from_file(file).expect("open tetrahedron"),
        );
        let before = world.resource::<ModelingDocument>().mesh().hash();
        start(&mut world, "curvature", &json!({})).expect("analysis");
        finish_job(&mut world);
        assert_eq!(before, world.resource::<ModelingDocument>().mesh().hash());
        assert!(world.resource::<State>().last.as_ref().expect("result").is_ok());
        start(&mut world, "fill_holes", &json!({})).expect("edit");
        finish_job(&mut world);
        assert!(world.resource::<State>().last.as_ref().expect("result").is_ok());
        let after = world.resource::<ModelingDocument>().mesh().hash();
        assert_ne!(before, after);
        assert!(regia_gen::mesh_stats(&world.resource::<ModelingDocument>().mesh().to_cpu_mesh()).watertight);
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(before, world.resource::<ModelingDocument>().mesh().hash());
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(after, world.resource::<ModelingDocument>().mesh().hash());
    }
    #[test]
    fn geometry_rejects_stale_results_and_cancelled_work() {
        let mut world = world();
        start(&mut world, "curvature", &json!({})).expect("analysis");
        let m = world.resource::<ModelingDocument>().mesh().clone();
        crate::modeling::commit(&mut world, "another edit".into(), m, ModelSelection::default());
        finish_job(&mut world);
        assert!(world.resource::<State>().last.as_ref().expect("stale").is_err());
        start(&mut world, "curvature", &json!({})).expect("analysis");
        world
            .resource::<State>()
            .pending
            .as_ref()
            .expect("pending")
            .job
            .cancel();
        finish_job(&mut world);
        assert!(world.resource::<State>().pending.is_none());
    }
    #[test]
    fn geometry_editor_methods_dispatch_and_publish_job_results() {
        for (method, options) in [
            ("editor.model_remesh_uniform", json!({"edge_length":1})),
            ("editor.model_remesh_adaptive", json!({})),
            ("editor.model_fair", json!({})),
            ("editor.model_fill_holes", json!({})),
            ("editor.model_curvature", json!({})),
            ("editor.model_geodesic", json!({"sources":[0]})),
            ("editor.model_decimate", json!({"target_triangles":4})),
        ] {
            let mut world = world();
            let regia_agent::LocalReply::Done(result) =
                regia_agent::call_local(&mut world, method, json!({"options":options}), None)
            else {
                panic!("job start is immediate")
            };
            assert!(
                result.expect("start")["job"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("geometry:"))
            );
            finish_job(&mut world);
            assert!(
                world
                    .resource::<State>()
                    .last
                    .as_ref()
                    .expect("completed")
                    .is_ok(),
                "{method}: {:?}",
                world.resource::<State>().last
            );
        }
    }
    #[test]
    fn geometry_topology_tools_refuse_extra_attributes_and_fairing_retains_them() {
        let mut world = world();
        let mesh = world.resource::<ModelingDocument>().mesh().clone();
        let uv = mesh.uvs.clone();
        assert!(!uv.is_empty());
        let file = regia_asset_pipeline::modeling_document::ModelingDocumentFile::new_with_uv(
            regia_asset_pipeline::modeling_document::ModelSeed::Empty,
            None,
            mesh,
            vec![uv],
            vec![[0, 1]],
        );
        crate::modeling::open_document(
            &mut world,
            ModelingDocument::from_file(file).expect("UV document"),
        );
        let before = world.resource::<ModelingDocument>().uv_data().clone();
        let error = start(&mut world, "remesh_uniform", &json!({})).expect_err("protected side data");
        assert_eq!(
            error.data.as_ref().expect("code")["code"],
            "geometry_attributes_locked"
        );
        start(&mut world, "fair", &json!({})).expect("position-only edit");
        finish_job(&mut world);
        assert!(
            world
                .resource::<State>()
                .last
                .as_ref()
                .expect("fair result")
                .is_ok()
        );
        assert_eq!(&before, world.resource::<ModelingDocument>().uv_data());
    }
}
