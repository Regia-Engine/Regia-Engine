// SPDX-License-Identifier: MPL-2.0
//! Session-only Catmull-Clark modifier, crease edits, preview and agent methods.
//! Settings are scoped to the current document identity and cage revision. A cage edit
//! resets the modifier because its vertex indices may have changed. Saved documents and
//! exports retain the authored cage. See `book/agents/subdivision.md` and ADR-15483.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_gen::subdivision::{
    BoundaryRule, EdgeCrease, Subdivision, SubdivisionOptions, UvInterpolation, VertexCrease, subdivide,
};
use regia_render::LabVertex;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::modeling::{ModelingDocument, PreviewMesh};

static NEXT_PREVIEW: AtomicU64 = AtomicU64::new(1);

/// Modifier settings kept only in the current editor session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubdivisionSettings {
    /// Whether the viewport shows the modifier instead of the cage.
    pub enabled: bool,
    /// Uniform level, boundary behavior, UV interpolation and crease assignments.
    pub options: SubdivisionOptions,
}

#[derive(Resource, Default)]
struct Session {
    document: u64,
    revision: u64,
    settings: SubdivisionSettings,
    cache: Option<Cache>,
    error: Option<String>,
    crease_value: f32,
    crease_infinite: bool,
}
struct Cache {
    surface: Arc<Subdivision>,
    mesh: PreviewMesh,
    key: u64,
    hash: String,
    uv_scale_bits: u32,
}

pub(crate) fn clear_document(world: &mut World) {
    world.remove_resource::<Session>();
}

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, "See book/agents/subdivision.md")
}
fn invalid(message: impl Into<String>) -> RpcError {
    refused("model_invalid_input", message)
}
fn from_gen(error: regia_gen::GenError) -> RpcError {
    let code = if matches!(error, regia_gen::GenError::TooLarge { .. }) {
        "model_limit_reached"
    } else {
        "model_invalid_input"
    };
    refused(code, error.to_string())
}
fn ensure_current(world: &mut World) -> Result<(), RpcError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(|| refused("model_no_document", "no modeling document is open"))?;
    let (document, revision) = (doc.identity(), doc.revision());
    let current = world
        .get_resource::<Session>()
        .is_some_and(|s| s.document == document && s.revision == revision);
    if !current {
        world.insert_resource(Session {
            document,
            revision,
            ..Default::default()
        });
    }
    Ok(())
}

/// Current modifier settings; resets stale state after a cage edit or document replacement.
///
/// # Errors
/// `model_no_document` when no modeling document is open.
pub fn settings(world: &mut World) -> Result<SubdivisionSettings, RpcError> {
    ensure_current(world)?;
    Ok(world.resource::<Session>().settings.clone())
}

#[derive(Clone)]
struct SettingsEdit {
    document: u64,
    revision: u64,
    before: SubdivisionSettings,
    after: SubdivisionSettings,
    label: String,
}
impl SettingsEdit {
    fn install(&self, world: &mut World, settings: &SubdivisionSettings) {
        if world
            .get_resource::<ModelingDocument>()
            .is_some_and(|d| d.identity() == self.document && d.revision() == self.revision)
        {
            world.insert_resource(Session {
                document: self.document,
                revision: self.revision,
                settings: settings.clone(),
                ..Default::default()
            });
        }
    }
}
impl EditorCommand for SettingsEdit {
    fn apply(&mut self, world: &mut World) {
        self.install(world, &self.after);
    }
    fn revert(&mut self, world: &mut World) {
        self.install(world, &self.before);
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        false
    }
    fn description(&self) -> String {
        self.label.clone()
    }
}

fn validate_level(level: u8) -> Result<(), RpcError> {
    if !(1..=4).contains(&level) {
        Err(invalid("preview level must be 1 through 4"))
    } else {
        Ok(())
    }
}

/// Installs modifier settings atomically and records one undo step. The cage is untouched.
/// Validation evaluates the proposed surface before changing the current settings.
///
/// # Errors
/// `model_no_document`, `model_invalid_input` or `model_limit_reached`.
pub fn set_settings(world: &mut World, proposed: SubdivisionSettings) -> Result<(), RpcError> {
    let _span = tracing::debug_span!("regia_editor::subdivision_settings").entered();
    ensure_current(world)?;
    validate_level(proposed.options.level)?;
    let before = world.resource::<Session>().settings.clone();
    if before == proposed {
        return Ok(());
    }
    let surface =
        subdivide(world.resource::<ModelingDocument>().mesh(), &proposed.options).map_err(from_gen)?;
    let current = world.resource::<Session>();
    let mut edit = SettingsEdit {
        document: current.document,
        revision: current.revision,
        before,
        after: proposed,
        label: "Subdivision modifier".into(),
    };
    edit.apply(world);
    let uv_scale = crate::uv_editor::preview_uv_settings(world).1;
    let cache = make_cache(surface, uv_scale);
    world.resource_mut::<Session>().cache = Some(cache);
    let mut undo = world.get_resource_or_insert_with(UndoStack::new);
    undo.seal();
    undo.push(Box::new(edit));
    undo.seal();
    Ok(())
}

fn make_cache(surface: Subdivision, uv_scale: f32) -> Cache {
    let cpu = surface.limit_mesh();
    let hash = regia_gen::mesh_hash(&cpu);
    let vertices = cpu
        .positions
        .iter()
        .zip(&cpu.normals)
        .enumerate()
        .map(|(i, (&p, &n))| {
            LabVertex::from_pos_normal_uv(
                p,
                n,
                cpu.uvs.get(i).copied().unwrap_or([0.; 2]).map(|x| x * uv_scale),
            )
        })
        .collect();
    Cache {
        surface: Arc::new(surface),
        hash,
        uv_scale_bits: uv_scale.to_bits(),
        mesh: Arc::new((vertices, cpu.indices)),
        key: 0x5355_4244_0000_0000 ^ NEXT_PREVIEW.fetch_add(1, Ordering::Relaxed),
    }
}
fn cached(world: &mut World) -> Result<(), RpcError> {
    ensure_current(world)?;
    if world.resource::<Session>().cache.is_none() {
        let _span = tracing::debug_span!("regia_editor::subdivision_preview").entered();
        let opts = world.resource::<Session>().settings.options.clone();
        let surface = subdivide(world.resource::<ModelingDocument>().mesh(), &opts).map_err(from_gen)?;
        let uv_scale = crate::uv_editor::preview_uv_settings(world).1;
        let cache = make_cache(surface, uv_scale);
        world.resource_mut::<Session>().cache = Some(cache);
    }
    Ok(())
}

/// The enabled modifier's cached viewport mesh. Errors are displayed in its toolbar.
/// No work runs while disabled or without a document; unchanged settings and checker scale reuse the mesh.
#[must_use]
pub fn viewport_preview(world: &mut World) -> Option<(u64, PreviewMesh)> {
    let _span = tracing::trace_span!("regia_editor::subdivision_viewport").entered();
    if !world.contains_resource::<ModelingDocument>() {
        return None;
    }
    if ensure_current(world).is_err() || !world.resource::<Session>().settings.enabled {
        return None;
    }
    if let Err(error) = cached(world) {
        world.resource_mut::<Session>().error = Some(error.message);
        return None;
    }
    let uv_scale = crate::uv_editor::preview_uv_settings(world).1;
    let bits = uv_scale.to_bits();
    let mut session = world.resource_mut::<Session>();
    let cache = session.cache.as_mut()?;
    if cache.uv_scale_bits != bits {
        let (old_vertices, indices) = cache.mesh.as_ref();
        let mut vertices = old_vertices.clone();
        for (i, vertex) in vertices.iter_mut().enumerate() {
            vertex.uv = cache
                .surface
                .mesh
                .uvs
                .get(i)
                .copied()
                .unwrap_or([0.; 2])
                .map(|x| x * uv_scale);
        }
        let indices = indices.clone();
        cache.mesh = Arc::new((vertices, indices));
        cache.uv_scale_bits = bits;
    }
    Some((
        cache.key ^ u64::from(bits).rotate_left(17),
        Arc::clone(&cache.mesh),
    ))
}

fn status(world: &mut World) -> Result<Value, RpcError> {
    ensure_current(world)?;
    let session = world.resource::<Session>();
    let s = &session.settings;
    let sharp = |s: f32| if s.is_infinite() { json!("inf") } else { json!(s) };
    Ok(json!({"enabled":s.enabled,"level":s.options.level,
        "boundary":match s.options.boundary { BoundaryRule::Edges=>"edges",BoundaryRule::EdgesAndCorners=>"edges_and_corners" },
        "uv_interpolation":match s.options.uv_interpolation { UvInterpolation::Linear=>"linear",UvInterpolation::SmoothBoundary=>"smooth_boundary" },
        "edges":s.options.edges.iter().map(|e|json!({"vertices":e.vertices,"sharpness":sharp(e.sharpness)})).collect::<Vec<_>>(),
        "vertices":s.options.vertices.iter().map(|v|json!({"vertex":v.vertex,"sharpness":sharp(v.sharpness)})).collect::<Vec<_>>(),
        "session_only":true,"document":session.document,"revision":session.revision}))
}
fn bool_param(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    params
        .get(key)
        .map(|v| {
            v.as_bool()
                .ok_or_else(|| invalid(format!("{key} must be a boolean")))
        })
        .transpose()
}
fn subdivision_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut s = settings(world)?;
    if let Some(level) = params.get("level") {
        s.options.level = level
            .as_u64()
            .and_then(|n| u8::try_from(n).ok())
            .ok_or_else(|| invalid("level must be an integer 1 through 4"))?;
    }
    if let Some(enabled) = bool_param(params, "enabled")? {
        s.enabled = enabled;
    }
    if let Some(value) = params.get("boundary") {
        s.options.boundary = match value.as_str() {
            Some("edges") => BoundaryRule::Edges,
            Some("edges_and_corners") => BoundaryRule::EdgesAndCorners,
            _ => return Err(invalid("boundary must be edges or edges_and_corners")),
        };
    }
    if let Some(value) = params.get("uv_interpolation") {
        s.options.uv_interpolation = match value.as_str() {
            Some("linear") => UvInterpolation::Linear,
            Some("smooth_boundary") => UvInterpolation::SmoothBoundary,
            _ => return Err(invalid("uv_interpolation must be linear or smooth_boundary")),
        };
    }
    if bool_param(params, "clear_creases")? == Some(true) {
        s.options.edges.clear();
        s.options.vertices.clear();
    }
    set_settings(world, s)?;
    status(world)
}
fn crease_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut s = settings(world)?;
    let value = params
        .get("sharpness")
        .ok_or_else(|| invalid("sharpness is required"))?;
    let sharpness = if value.as_str() == Some("inf") {
        f32::INFINITY
    } else {
        let n = value
            .as_f64()
            .ok_or_else(|| invalid("sharpness must be a number or inf"))?;
        if !(0. ..=64.).contains(&n) {
            return Err(invalid("finite sharpness must be 0 through 64"));
        }
        n as f32
    };
    let edges: Vec<[u32; 2]> = params
        .get("edges")
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| invalid("edges must be vertex-index pairs")))
        .transpose()?
        .unwrap_or_default();
    let vertices: Vec<u32> = params
        .get("vertices")
        .map(|v| serde_json::from_value(v.clone()).map_err(|_| invalid("vertices must be vertex indices")))
        .transpose()?
        .unwrap_or_default();
    if edges.is_empty() && vertices.is_empty() {
        return Err(invalid("at least one edge or vertex is required"));
    }
    // Replace all welded aliases so zero sharpness can clear a crease through a UV seam.
    let mesh = world.resource::<ModelingDocument>().mesh();
    let conn = regia_gen::edit::connectivity(mesh).map_err(from_gen)?;
    let welded = |v: u32| {
        conn.welded
            .get(v as usize)
            .copied()
            .ok_or_else(|| invalid("crease vertex is out of range"))
    };
    for [a, b] in edges {
        let (wa, wb) = (welded(a)?, welded(b)?);
        s.options.edges.retain(|e| {
            let x = conn.welded[e.vertices[0] as usize];
            let y = conn.welded[e.vertices[1] as usize];
            (x.min(y), x.max(y)) != (wa.min(wb), wa.max(wb))
        });
        s.options.edges.push(EdgeCrease {
            vertices: [a, b],
            sharpness,
        });
    }
    for vertex in vertices {
        let w = welded(vertex)?;
        s.options.vertices.retain(|c| conn.welded[c.vertex as usize] != w);
        s.options.vertices.push(VertexCrease { vertex, sharpness });
    }
    set_settings(world, s)?;
    status(world)
}
fn preview_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let include = bool_param(params, "include_mesh")?.unwrap_or(false);
    cached(world)?;
    let session = world.resource::<Session>();
    let Some(cache) = session.cache.as_ref() else {
        return Err(invalid("subdivision preview is unavailable"));
    };
    let surface = &cache.surface;
    let mut value = json!({"level":session.settings.options.level,"quads":surface.quads.len(),"vertices":surface.mesh.positions.len(),"triangles":surface.mesh.triangles.len(),"mesh_hash":cache.hash,"session_only":true});
    if include {
        let cpu = surface.limit_mesh();
        value["positions"] = json!(cpu.positions);
        value["normals"] = json!(cpu.normals);
        value["tangents"] = json!(cpu.tangents);
        value["uvs"] = json!(cpu.uvs);
        value["indices"] = json!(cpu.indices);
        value["materials"] = json!(surface.mesh.materials);
    }
    Ok(value)
}

/// Agent schemas and handlers installed in the editor's regia_agent extension table.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    const fn p(
        name: &'static str,
        kind: &'static str,
        required: bool,
        description: &'static str,
    ) -> ParamSchema {
        ParamSchema {
            name,
            kind,
            required,
            description,
        }
    }
    const CONFIG_FIELDS: &[ParamSchema] = &[
        p("level", "integer", false, "Uniform preview level 1 through 4"),
        p(
            "enabled",
            "boolean",
            false,
            "Show limit-surface preview in the modeling viewport",
        ),
        p("boundary", "string", false, "edges or edges_and_corners"),
        p("uv_interpolation", "string", false, "linear or smooth_boundary"),
        p(
            "clear_creases",
            "boolean",
            false,
            "Clear all edge and vertex sharpness",
        ),
    ];
    const CREASE_FIELDS: &[ParamSchema] = &[
        p(
            "edges",
            "array",
            false,
            "Control-polygon edges as EditMesh vertex-index pairs",
        ),
        p("vertices", "array", false, "EditMesh corner vertex indices"),
        p(
            "sharpness",
            "number|string",
            true,
            "Nonnegative number at most 64, or inf",
        ),
    ];
    const PREVIEW_FIELDS: &[ParamSchema] = &[p(
        "include_mesh",
        "boolean",
        false,
        "Include geometry arrays; default false",
    )];
    vec![
        (
            MethodSchema {
                name: "editor.model_subdivision",
                tool: "model_subdivision",
                description: "Inspect or configure the session Catmull-Clark modifier; settings are undoable and the saved cage is unchanged.",
                params: CONFIG_FIELDS,
                result: "{ enabled, level, boundary, uv_interpolation, edges, vertices, session_only, document, revision }",
                mutating: true,
                permission: Permission::EditScene,
            },
            subdivision_method,
        ),
        (
            MethodSchema {
                name: "editor.model_crease",
                tool: "model_crease",
                description: "Set edge or vertex sharpness on the current subdivision cage in one undo step; zero clears a crease and inf is persistent.",
                params: CREASE_FIELDS,
                result: "{ enabled, level, boundary, uv_interpolation, edges, vertices, session_only, document, revision }",
                mutating: true,
                permission: Permission::EditScene,
            },
            crease_method,
        ),
        (
            MethodSchema {
                name: "editor.model_subdivision_preview",
                tool: "model_subdivision_preview",
                description: "Evaluate the limit-surface preview, returning a deterministic hash and optional positions, normals, tangents, UVs and triangles.",
                params: PREVIEW_FIELDS,
                result: "{ level, quads, vertices, triangles, mesh_hash, session_only, positions?, normals?, tangents?, uvs?, indices?, materials? }",
                mutating: false,
                permission: Permission::Read,
            },
            preview_method,
        ),
    ]
}

/// Draws preview level, boundary and selected-edge/vertex crease controls in the modeling toolbar.
pub fn toolbar(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("regia_editor::subdivision_toolbar").entered();
    let Ok(mut s) = settings(world) else {
        return;
    };
    let before = s.clone();
    ui.horizontal(|ui| {
        ui.checkbox(&mut s.enabled, tr!("ed-model-subdivision-enabled", "Subdivision"));
        ui.label(tr!("ed-model-subdivision-level", "Level"));
        ui.add(egui::DragValue::new(&mut s.options.level).range(1..=4));
        let mut corners = s.options.boundary == BoundaryRule::EdgesAndCorners;
        if ui
            .checkbox(
                &mut corners,
                tr!("ed-model-subdivision-pin-corners", "Pin boundary corners"),
            )
            .changed()
        {
            s.options.boundary = if corners {
                BoundaryRule::EdgesAndCorners
            } else {
                BoundaryRule::Edges
            };
        }
        let mut smooth = s.options.uv_interpolation == UvInterpolation::SmoothBoundary;
        if ui
            .checkbox(
                &mut smooth,
                tr!("ed-model-subdivision-smooth-uv", "Smooth UV interiors"),
            )
            .changed()
        {
            s.options.uv_interpolation = if smooth {
                UvInterpolation::SmoothBoundary
            } else {
                UvInterpolation::Linear
            };
        }
    });
    if s != before
        && let Err(error) = set_settings(world, s)
    {
        world.resource_mut::<Session>().error = Some(error.message);
    }
    let (mut value, mut infinite) = {
        let state = world.resource::<Session>();
        (state.crease_value, state.crease_infinite)
    };
    let mut apply = false;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-model-subdivision-crease", "Crease"));
        ui.add(egui::DragValue::new(&mut value).range(0. ..=64.).speed(0.1));
        ui.checkbox(&mut infinite, tr!("ed-model-subdivision-infinite", "Infinite"));
        apply = ui
            .button(tr!("ed-model-subdivision-set-crease", "Set selected crease"))
            .clicked();
    });
    {
        let mut state = world.resource_mut::<Session>();
        state.crease_value = value;
        state.crease_infinite = infinite;
    }
    if apply {
        let selection = world.resource::<ModelingDocument>().selection.clone();
        let params = json!({"edges":selection.edges,"vertices":selection.vertices,"sharpness":if infinite {json!("inf")} else {json!(value)}});
        if let Err(error) = crease_method(world, &params) {
            world.resource_mut::<Session>().error = Some(error.message);
        }
    }
    ui.small(tr!(
        "ed-model-subdivision-session-only",
        "Preview and creases are session only. Save and export keep the control cage."
    ));
    if let Some(error) = &world.resource::<Session>().error {
        ui.label(error);
    }
}
