// SPDX-License-Identifier: MPL-2.0
//! Collision from mesh (ADR-13310): fits a collider to the geometry of a mesh entity (a box, a
//! sphere, a capsule, one convex hull, or a convex split into several hulls), shows it as a
//! preview in the viewport, and writes it as [`Collider`] components in one undo step.
//!
//! The fit is made in the mesh's model space, like runtime mesh colliders: the physics bodies
//! take an entity's translation and rotation, not its scale. The preview ([`CollisionPreview`]) is
//! view state and stays off the undo stack; only *Apply* is an edit ([`SetMeshColliders`]). An
//! entity that already has a `Collider` keeps its material, layer and events: only the shape and
//! the offset change.
//!
//! The agent surface is `editor.mesh_collision` (`book/agents/mesh-collision.md`); the window is
//! opened from the Outliner's context menu (*Collision from mesh…*).

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Vec3};
use regia_core::mesh_query::TriMesh;
use regia_ecs::prelude::*;
use regia_physics::convex_decomposition::{self, DecompositionParams};
use regia_physics::{Collider, ColliderShape, ShapeAxis};
use regia_render::{CpuMesh, MeshRenderer, MeshSource, Primitive};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, UndoStack};
use crate::mesh_source::{MeshLibrary, ResolvedMesh, ResolvedPrimitive};

const HINT: &str = "see book/agents/mesh-collision.md";

/// Smallest half-extent or radius a fit answers, meters: a flat or point-like mesh still gets a
/// collider the physics can build.
pub const MIN_EXTENT: f32 = 0.001;

/// Most preview outline segments drawn in one frame.
pub const PREVIEW_SEGMENT_CAP: usize = 20_000;

/// Which collider a fit makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CollisionFit {
    /// The axis-aligned bounding box of the mesh.
    #[default]
    Box,
    /// The smallest sphere around the bounding-box center that holds every vertex.
    Sphere,
    /// A capsule along the longest bounding-box axis that holds every vertex.
    Capsule,
    /// One convex hull of the vertices (at most `max_hull_vertices` of them).
    Hull,
    /// A convex split: several hulls that follow the mesh's concave parts.
    ConvexSplit,
}

impl CollisionFit {
    /// Every fit, in menu order.
    pub const ALL: [Self; 5] = [
        Self::Box,
        Self::Sphere,
        Self::Capsule,
        Self::Hull,
        Self::ConvexSplit,
    ];

    /// The agent name: `box`, `sphere`, `capsule`, `hull` or `convex_split`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Sphere => "sphere",
            Self::Capsule => "capsule",
            Self::Hull => "hull",
            Self::ConvexSplit => "convex_split",
        }
    }

    /// The fit an agent name stands for.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|fit| fit.name() == name)
    }

    /// The registered UI action that picks this fit in the window.
    #[must_use]
    pub fn action(self) -> &'static crate::agent_parity::EditorAction {
        match self {
            Self::Box => &crate::agent_parity::MESH_COLLISION_FIT_BOX,
            Self::Sphere => &crate::agent_parity::MESH_COLLISION_FIT_SPHERE,
            Self::Capsule => &crate::agent_parity::MESH_COLLISION_FIT_CAPSULE,
            Self::Hull => &crate::agent_parity::MESH_COLLISION_FIT_HULL,
            Self::ConvexSplit => &crate::agent_parity::MESH_COLLISION_FIT_SPLIT,
        }
    }
}

/// The triangles of a mesh in model space, every part merged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MeshGeometry {
    /// Vertex positions.
    pub positions: Vec<Vec3>,
    /// Index triples into `positions`.
    pub indices: Vec<u32>,
}

impl MeshGeometry {
    /// Appends `mesh`'s vertices and its triangles (indices offset past the vertices already
    /// here). False when the merged vertex count no longer fits a `u32` index.
    pub fn append(&mut self, mesh: &CpuMesh) -> bool {
        let Ok(base) = u32::try_from(self.positions.len()) else {
            return false;
        };
        if u32::try_from(self.positions.len() + mesh.vertices.len()).is_err() {
            return false;
        }
        self.positions
            .extend(mesh.vertices.iter().map(|v| Vec3::from_array(v.position)));
        self.indices.extend(mesh.indices.iter().map(|i| i + base));
        true
    }

    /// The axis-aligned bounds (minimum, maximum); `None` without vertices or with a non-finite
    /// one.
    #[must_use]
    pub fn bounds(&self) -> Option<(Vec3, Vec3)> {
        let first = *self.positions.first()?;
        let (min, max) = self
            .positions
            .iter()
            .fold((first, first), |(min, max), p| (min.min(*p), max.max(*p)));
        (min.is_finite() && max.is_finite()).then_some((min, max))
    }
}

fn geometry_of(meshes: impl IntoIterator<Item = std::sync::Arc<CpuMesh>>) -> Option<MeshGeometry> {
    let mut geometry = MeshGeometry::default();
    for mesh in meshes {
        if !geometry.append(&mesh) {
            return None;
        }
    }
    (!geometry.positions.is_empty()).then_some(geometry)
}

/// The model-space geometry `entity` draws: its resolved mesh asset, else its `MeshSource` loaded
/// through the editor's mesh library, else its primitive (resolved part or meshed here), else its
/// own `MeshRenderer`. `None` when the entity has no mesh with vertices.
#[must_use]
pub fn mesh_geometry(world: &World, entity: Entity) -> Option<MeshGeometry> {
    if let Some(model) = world.get::<ResolvedMesh>(entity).and_then(|r| r.model.clone())
        && let Some(geometry) = geometry_of(model.parts.iter().map(|part| part.mesh.clone()))
    {
        return Some(geometry);
    }
    if let Some(source) = world.get::<MeshSource>(entity)
        && !source.mesh.is_empty()
    {
        let library = world.get_resource::<MeshLibrary>().cloned().unwrap_or_default();
        let root = crate::mesh_source::project_root(world);
        if let Ok(model) = library.model(root.as_deref(), &source.mesh)
            && let Some(geometry) = geometry_of(model.parts.iter().map(|part| part.mesh.clone()))
        {
            return Some(geometry);
        }
    }
    if let Some(part) = world.get::<ResolvedPrimitive>(entity).and_then(|r| r.part)
        && let Some(renderer) = world.get::<MeshRenderer>(part)
        && let Some(geometry) = geometry_of([renderer.mesh.clone()])
    {
        return Some(geometry);
    }
    if let Some(primitive) = world.get::<Primitive>(entity)
        && let Ok(primitive) = primitive.clone().migrate()
        && let Ok(mesh) = primitive.shape.mesh()
        && let Some(geometry) = geometry_of([std::sync::Arc::new(mesh)])
    {
        return Some(geometry);
    }
    world
        .get::<MeshRenderer>(entity)
        .and_then(|renderer| geometry_of([renderer.mesh.clone()]))
}

/// Why a fit failed: a stable lowercase reason and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitError {
    /// `mesh_collision_degenerate_mesh` or `mesh_collision_decompose_failed`.
    pub reason: &'static str,
    /// What went wrong.
    pub message: String,
}

fn degenerate(message: impl Into<String>) -> FitError {
    FitError {
        reason: "mesh_collision_degenerate_mesh",
        message: message.into(),
    }
}

/// A fitted collider shape, its offset in the entity's space, and how many convex hulls it has
/// (0 for the analytic shapes).
#[derive(Debug, Clone, PartialEq)]
pub struct Fitted {
    /// The shape.
    pub shape: ColliderShape,
    /// Where the shape sits in the entity's space.
    pub offset: Transform,
    /// Convex hulls in the shape.
    pub hulls: usize,
}

/// Fits `fit` to `geometry` (model space). `params` bound the hull and convex-split fits.
///
/// # Errors
///
/// `mesh_collision_degenerate_mesh` when the geometry has no finite bounds or no hull (all
/// vertices on one plane); `mesh_collision_decompose_failed` when the convex split refuses the
/// mesh (the message carries the decomposition's own code).
pub fn fit_geometry(
    fit: CollisionFit,
    geometry: &MeshGeometry,
    params: &DecompositionParams,
) -> Result<Fitted, FitError> {
    let _span = tracing::info_span!("mesh_collision_fit", fit = fit.name()).entered();
    let (min, max) = geometry
        .bounds()
        .ok_or_else(|| degenerate("the mesh has no finite vertices"))?;
    let center = (min + max) * 0.5;
    let at_center = Transform::from_translation(center);
    match fit {
        CollisionFit::Box => Ok(Fitted {
            shape: ColliderShape::Box {
                half_extents: ((max - min) * 0.5).max(Vec3::splat(MIN_EXTENT)),
            },
            offset: at_center,
            hulls: 0,
        }),
        CollisionFit::Sphere => {
            let radius = geometry
                .positions
                .iter()
                .map(|p| p.distance(center))
                .fold(0.0_f32, f32::max);
            Ok(Fitted {
                shape: ColliderShape::Sphere {
                    radius: radius.max(MIN_EXTENT),
                },
                offset: at_center,
                hulls: 0,
            })
        }
        CollisionFit::Capsule => {
            let extent = max - min;
            // The longest axis; a tie goes to Y (the capsule's default up), then X.
            let (axis, along) = if extent.y >= extent.x && extent.y >= extent.z {
                (ShapeAxis::Y, Vec3::Y)
            } else if extent.x >= extent.z {
                (ShapeAxis::X, Vec3::X)
            } else {
                (ShapeAxis::Z, Vec3::Z)
            };
            // (distance along the axis, squared distance from the axis) per vertex.
            let split: Vec<(f32, f32)> = geometry
                .positions
                .iter()
                .map(|p| {
                    let d = *p - center;
                    let t = d.dot(along);
                    (t, (d - along * t).length_squared())
                })
                .collect();
            let radius = split
                .iter()
                .map(|(_, r2)| r2.sqrt())
                .fold(0.0_f32, f32::max)
                .max(MIN_EXTENT);
            // The cylinder half-height that puts every vertex inside one of the end caps or the
            // cylinder: a vertex at distance t along the axis and r from it needs
            // half_height >= |t| - sqrt(radius² - r²).
            let half_height = split
                .iter()
                .map(|(t, r2)| t.abs() - (radius * radius - r2).max(0.0).sqrt())
                .fold(0.0_f32, f32::max);
            Ok(Fitted {
                shape: ColliderShape::Capsule {
                    half_height,
                    radius,
                    axis,
                },
                offset: at_center,
                hulls: 0,
            })
        }
        CollisionFit::Hull => {
            let hull =
                convex_decomposition::convex_hull_of_points(&geometry.positions, params.max_hull_vertices)
                    .ok_or_else(|| degenerate("the vertices span no volume (they lie on one plane)"))?;
            Ok(Fitted {
                shape: hull.to_collider_shape(),
                offset: Transform::IDENTITY,
                hulls: 1,
            })
        }
        CollisionFit::ConvexSplit => {
            let mesh = TriMesh::from_indices(geometry.positions.clone(), &geometry.indices)
                .map_err(|e| degenerate(format!("the mesh's triangles are not usable: {e}")))?;
            let hulls = convex_decomposition::decompose(&mesh, params).map_err(|e| FitError {
                reason: "mesh_collision_decompose_failed",
                message: format!("the convex split refused the mesh ({}): {e}", e.code()),
            })?;
            let count = hulls.len();
            let shape = convex_decomposition::compound_shape(&hulls)
                .ok_or_else(|| degenerate("the convex split made no hulls"))?;
            Ok(Fitted {
                shape,
                offset: Transform::IDENTITY,
                hulls: count,
            })
        }
    }
}

/// One entity's collider in the preview.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewEntry {
    /// The entity the collider is for.
    pub entity: Entity,
    /// The collider *Apply* writes (the entity's own collider settings with the fitted shape).
    pub collider: Collider,
    /// Convex hulls in the shape (0 for the analytic shapes).
    pub hulls: usize,
}

/// The collision preview: fitted colliders not written yet (view state, off the undo stack).
#[derive(Resource, Debug, Clone, Default)]
pub struct CollisionPreview {
    /// The fit the entries were made with.
    pub fit: CollisionFit,
    /// The hull and convex-split bounds the entries were made with.
    pub params: DecompositionParams,
    /// One entry per target entity; empty when no preview is shown.
    pub entries: Vec<PreviewEntry>,
}

impl CollisionPreview {
    /// Whether a preview is shown.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.entries.is_empty()
    }
}

/// Why a preview or an apply was refused: a stable lowercase reason and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeshCollisionError {
    /// The reason (`mesh_collision_*`, `book/agents/mesh-collision.md`).
    pub reason: &'static str,
    /// What went wrong.
    pub message: String,
}

impl MeshCollisionError {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

impl From<FitError> for MeshCollisionError {
    fn from(err: FitError) -> Self {
        Self::new(err.reason, err.message)
    }
}

/// Every entity whose `MeshSource` names `asset`, in spawn order.
#[must_use]
pub fn instances_of(world: &mut World, asset: &str) -> Vec<Entity> {
    let mut found: Vec<Entity> = world
        .query::<(Entity, &MeshSource)>()
        .iter(world)
        .filter(|(_, source)| source.mesh == asset)
        .map(|(entity, _)| entity)
        .collect();
    found.sort_by_key(|entity| entity.index_u32());
    found
}

/// Fits `fit` to every target and shows the result as the preview (replacing any earlier one).
/// Nothing is written to the entities. All or nothing: one target without a usable mesh refuses
/// the whole preview and leaves the earlier one.
///
/// # Errors
///
/// `mesh_collision_no_target` for no targets, `mesh_collision_bad_params` for out-of-range
/// bounds, `mesh_collision_no_mesh` for a target without mesh geometry, and the [`FitError`]
/// reasons.
pub fn preview<'w>(
    world: &'w mut World,
    targets: &[Entity],
    fit: CollisionFit,
    params: DecompositionParams,
) -> Result<&'w CollisionPreview, MeshCollisionError> {
    let _span = tracing::info_span!("mesh_collision_preview", targets = targets.len()).entered();
    if targets.is_empty() {
        return Err(MeshCollisionError::new(
            "mesh_collision_no_target",
            "no target: select mesh entities, or pass `entities` or `asset`",
        ));
    }
    params
        .validate()
        .map_err(|e| MeshCollisionError::new("mesh_collision_bad_params", format!("{} ({})", e, e.code())))?;
    let mut entries = Vec::with_capacity(targets.len());
    for &entity in targets {
        let geometry = mesh_geometry(world, entity).ok_or_else(|| {
            MeshCollisionError::new(
                "mesh_collision_no_mesh",
                format!("entity {} has no mesh to fit", entity.to_bits()),
            )
        })?;
        let fitted = fit_geometry(fit, &geometry, &params)?;
        let mut collider = world.get::<Collider>(entity).cloned().unwrap_or_default();
        collider.shape = fitted.shape;
        collider.offset = fitted.offset;
        entries.push(PreviewEntry {
            entity,
            collider,
            hulls: fitted.hulls,
        });
    }
    let mut state = world.get_resource_or_insert_with(CollisionPreview::default);
    *state = CollisionPreview { fit, params, entries };
    Ok(world.resource::<CollisionPreview>())
}

/// Drops the preview.
pub fn cancel(world: &mut World) {
    if let Some(mut state) = world.get_resource_mut::<CollisionPreview>() {
        state.entries.clear();
    }
}

/// Writes the preview's colliders as one undo step and drops the preview. Entities despawned
/// since the preview are left out. Returns how many entities got a collider.
///
/// # Errors
///
/// `mesh_collision_no_preview` when no preview is shown or none of its entities is left.
pub fn apply(world: &mut World) -> Result<usize, MeshCollisionError> {
    let Some(state) = world.get_resource::<CollisionPreview>().filter(|s| s.is_active()) else {
        return Err(MeshCollisionError::new(
            "mesh_collision_no_preview",
            "no collision preview to apply: preview a fit first",
        ));
    };
    let fit = state.fit;
    let entries: Vec<ColliderChange> = state
        .entries
        .iter()
        .filter(|entry| world.get_entity(entry.entity).is_ok())
        .map(|entry| ColliderChange {
            entity: entry.entity.to_bits(),
            before: world.get::<Collider>(entry.entity).cloned(),
            after: entry.collider.clone(),
        })
        .collect();
    if entries.is_empty() {
        cancel(world);
        return Err(MeshCollisionError::new(
            "mesh_collision_no_preview",
            "the preview's entities are gone",
        ));
    }
    let count = entries.len();
    let mut command = SetMeshColliders { fit, entries };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    cancel(world);
    Ok(count)
}

/// One entity's collider before and after a [`SetMeshColliders`].
#[derive(Debug, Clone, PartialEq)]
pub struct ColliderChange {
    /// The entity id at edit time (resolved through respawns).
    pub entity: u64,
    /// Its collider before; `None` when it had none (undo removes the new one).
    pub before: Option<Collider>,
    /// The fitted collider.
    pub after: Collider,
}

/// Writes fitted colliders on several entities as one undo entry.
#[derive(Debug, Clone)]
pub struct SetMeshColliders {
    /// The fit the colliders were made with.
    pub fit: CollisionFit,
    /// The entities and their colliders.
    pub entries: Vec<ColliderChange>,
}

impl EditorCommand for SetMeshColliders {
    fn apply(&mut self, world: &mut World) {
        for change in &self.entries {
            if let Some(entity) = crate::command::resolve_entity(world, change.entity)
                && let Ok(mut entity) = world.get_entity_mut(entity)
            {
                entity.insert(change.after.clone());
            }
        }
    }

    fn revert(&mut self, world: &mut World) {
        for change in &self.entries {
            if let Some(entity) = crate::command::resolve_entity(world, change.entity)
                && let Ok(mut entity) = world.get_entity_mut(entity)
            {
                match &change.before {
                    Some(before) => {
                        entity.insert(before.clone());
                    }
                    None => {
                        entity.remove::<Collider>();
                    }
                }
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.entries
            .iter()
            .map(|change| CommandTouch::entity(change.entity, Some("Collider".into())))
            .collect()
    }

    fn description(&self) -> String {
        format!(
            "Collision from mesh: {} on {} entit{}",
            self.fit.name(),
            self.entries.len(),
            if self.entries.len() == 1 { "y" } else { "ies" }
        )
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (
            self.entries.iter().map(|change| change.entity).collect(),
            Vec::new(),
        )
    }
}

/// The preview's outlines in world space, in `color` (the viewport draws them over the scene).
#[must_use]
pub fn preview_segments(world: &World, color: [u8; 4]) -> Vec<regia_agent::seeing_overlays::OverlaySegment> {
    let _span = tracing::trace_span!("mesh_collision_preview_segments").entered();
    let mut out = Vec::new();
    let Some(state) = world.get_resource::<CollisionPreview>() else {
        return out;
    };
    for entry in &state.entries {
        let Some(matrix) = crate::mesh_source::world_matrix(world, entry.entity) else {
            continue;
        };
        let to_world = Affine3A::from_mat4(matrix) * entry.collider.offset.compute_affine();
        out.extend(regia_agent::seeing_overlays::collider_shape_segments(
            &entry.collider.shape,
            to_world,
            color,
        ));
        if out.len() >= PREVIEW_SEGMENT_CAP {
            out.truncate(PREVIEW_SEGMENT_CAP);
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Agent method
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut rpc = RpcError::new(protocol::INVALID_PARAMS, "F0002", message, HINT);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    rpc
}

impl From<MeshCollisionError> for RpcError {
    fn from(err: MeshCollisionError) -> Self {
        refused(err.reason, err.message)
    }
}

fn shape_json(shape: &ColliderShape) -> Value {
    match shape {
        ColliderShape::Box { half_extents } => {
            json!({"kind": "box", "half_extents": half_extents.to_array()})
        }
        ColliderShape::Sphere { radius } => json!({"kind": "sphere", "radius": radius}),
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => json!({
            "kind": "capsule",
            "half_height": half_height,
            "radius": radius,
            "axis": match axis {
                ShapeAxis::X => "x",
                ShapeAxis::Y => "y",
                ShapeAxis::Z => "z",
            },
        }),
        ColliderShape::ConvexHull { points } => json!({"kind": "convex_hull", "points": points.len()}),
        ColliderShape::Compound { shapes } => json!({"kind": "compound", "parts": shapes.len()}),
        _ => json!({"kind": "other"}),
    }
}

fn params_json(params: &DecompositionParams) -> Value {
    json!({
        "max_hulls": params.max_hulls,
        "resolution": params.resolution,
        "max_concavity": params.max_concavity,
        "max_hull_vertices": params.max_hull_vertices,
    })
}

/// The preview as the agent reads it.
#[must_use]
pub fn state_json(world: &World) -> Value {
    let default = CollisionPreview::default();
    let state = world.get_resource::<CollisionPreview>().unwrap_or(&default);
    let entries: Vec<Value> = state
        .entries
        .iter()
        .map(|entry| {
            json!({
                "entity": entry.entity.to_bits(),
                "shape": shape_json(&entry.collider.shape),
                "offset": entry.collider.offset.translation.to_array(),
                "hulls": entry.hulls,
            })
        })
        .collect();
    json!({
        "ok": true,
        "preview": state.is_active(),
        "fit": state.fit.name(),
        "params": params_json(&state.params),
        "entries": entries,
    })
}

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                refused(
                    "mesh_collision_bad_params",
                    format!("`{key}` must be a non-negative integer"),
                )
            }),
    }
}

fn decomposition_params(params: &Value, base: DecompositionParams) -> Result<DecompositionParams, RpcError> {
    let mut out = base;
    if let Some(n) = opt_u32(params, "max_hulls")? {
        out.max_hulls = n;
    }
    if let Some(n) = opt_u32(params, "resolution")? {
        out.resolution = n;
    }
    if let Some(n) = opt_u32(params, "max_hull_vertices")? {
        out.max_hull_vertices = n;
    }
    match params.get("max_concavity") {
        None | Some(Value::Null) => {}
        Some(value) => {
            out.max_concavity = value
                .as_f64()
                .map(|v| v as f32)
                .filter(|v| v.is_finite())
                .ok_or_else(|| refused("mesh_collision_bad_params", "`max_concavity` must be a number"))?;
        }
    }
    Ok(out)
}

fn targets_param(world: &mut World, params: &Value) -> Result<Vec<Entity>, RpcError> {
    match params.get("asset") {
        None | Some(Value::Null) => {}
        Some(Value::String(asset)) => {
            if params.get("entities").is_some_and(|v| !v.is_null()) {
                return Err(refused(
                    "mesh_collision_bad_params",
                    "pass `entities` or `asset`, not both",
                ));
            }
            let found = instances_of(world, asset);
            if found.is_empty() {
                return Err(refused(
                    "mesh_collision_no_target",
                    format!("no entity in the level uses the mesh `{asset}`"),
                ));
            }
            return Ok(found);
        }
        Some(_) => {
            return Err(refused(
                "mesh_collision_bad_params",
                "`asset` must be a mesh path",
            ));
        }
    }
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    for entity in &entities {
        if world.get_entity(*entity).is_err() {
            return Err(refused(
                "mesh_collision_no_target",
                format!("entity {} does not exist", entity.to_bits()),
            ));
        }
    }
    Ok(entities)
}

/// Whether the call names what to fit (then `apply` previews it first).
fn names_a_fit(params: &Value) -> bool {
    ["fit", "entities", "asset"]
        .iter()
        .any(|key| params.get(key).is_some_and(|v| !v.is_null()))
}

fn preview_from_params(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let fit = match params.get("fit") {
        None | Some(Value::Null) => CollisionFit::default(),
        Some(Value::String(name)) => CollisionFit::parse(name).ok_or_else(|| {
            refused(
                "mesh_collision_unknown_fit",
                format!("unknown fit `{name}`: box, sphere, capsule, hull or convex_split"),
            )
        })?,
        Some(_) => return Err(refused("mesh_collision_unknown_fit", "`fit` must be a string")),
    };
    let decomposition = decomposition_params(params, DecompositionParams::default())?;
    let targets = targets_param(world, params)?;
    preview(world, &targets, fit, decomposition)?;
    Ok(())
}

/// `editor.mesh_collision { action?, fit?, entities?, asset?, max_hulls?, resolution?,
/// max_concavity?, max_hull_vertices? }`.
fn editor_mesh_collision(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "state",
        Some(Value::String(action)) => action.as_str(),
        Some(_) => return Err(refused("mesh_collision_bad_params", "`action` must be a string")),
    };
    match action {
        "state" => Ok(state_json(world)),
        "preview" => {
            preview_from_params(world, params)?;
            Ok(state_json(world))
        }
        "apply" => {
            if names_a_fit(params) {
                preview_from_params(world, params)?;
            }
            let applied = apply(world)?;
            let mut out = state_json(world);
            out["applied"] = json!(applied);
            Ok(out)
        }
        "cancel" => {
            cancel(world);
            Ok(state_json(world))
        }
        other => Err(refused(
            "mesh_collision_bad_params",
            format!("unknown action `{other}`: state, preview, apply or cancel"),
        )),
    }
}

/// Schemas and handlers installed by the editor.
#[must_use]
pub fn methods() -> [(MethodSchema, AgentHandler); 1] {
    const PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "action",
            kind: "string",
            required: false,
            description: "state (default; reads the preview), preview (fit and show, writes nothing), apply (writes the preview's colliders as one undo step; with fit, entities or asset it previews first) or cancel (drops the preview).",
        },
        ParamSchema {
            name: "fit",
            kind: "string",
            required: false,
            description: "box (default), sphere, capsule, hull (one convex hull) or convex_split (several hulls). Fit in the mesh's model space; entity scale is not applied, as for runtime mesh colliders.",
        },
        ParamSchema {
            name: "entities",
            kind: "array",
            required: false,
            description: "Entity ids to fit. Omitted means the selection.",
        },
        ParamSchema {
            name: "asset",
            kind: "string",
            required: false,
            description: "A mesh path (or builtin:cube, builtin:sphere, builtin:plane): fits every entity whose MeshSource uses it. Not with entities.",
        },
        ParamSchema {
            name: "max_hulls",
            kind: "integer",
            required: false,
            description: "convex_split: most hulls, 1-64 (default 16).",
        },
        ParamSchema {
            name: "resolution",
            kind: "integer",
            required: false,
            description: "convex_split: voxel cells along the longest side, 8-256 (default 64).",
        },
        ParamSchema {
            name: "max_concavity",
            kind: "number",
            required: false,
            description: "convex_split: concavity a hull may keep, as a fraction of the mesh size, 0-1 (default 0.01).",
        },
        ParamSchema {
            name: "max_hull_vertices",
            kind: "integer",
            required: false,
            description: "hull and convex_split: most vertices per hull, 0 (no limit) or 4-4096 (default 64).",
        },
    ];
    [(
        MethodSchema {
            name: "editor.mesh_collision",
            tool: "editor_mesh_collision",
            description: "Collision from mesh (ADR-13310): fit a box, sphere, capsule, convex hull or convex split to mesh entities, preview the colliders in the viewport (view state, off the undo stack), then apply them as Collider components in one undo step. An existing Collider keeps its material, layer and events. Errors carry data.reason: mesh_collision_no_target, mesh_collision_no_mesh, mesh_collision_unknown_fit, mesh_collision_bad_params, mesh_collision_degenerate_mesh, mesh_collision_decompose_failed, mesh_collision_no_preview.",
            params: PARAMS,
            result: "{ok, preview, fit, params: {max_hulls, resolution, max_concavity, max_hull_vertices}, entries: [{entity, shape: {kind, half_extents?, radius?, half_height?, axis?, points?, parts?}, offset, hulls}], applied?}",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_mesh_collision,
    )]
}

// ---------------------------------------------------------------------------------------------
// Window
// ---------------------------------------------------------------------------------------------

const PENDING_OPEN: &str = "mesh-collision-open";

/// The *Collision from mesh* window: its targets and the fit being set up (view state).
#[derive(Resource, Debug, Clone, Default)]
pub struct MeshCollisionWindow {
    /// Whether the window is shown.
    pub open: bool,
    /// The entities the window fits.
    pub targets: Vec<Entity>,
    /// The chosen fit.
    pub fit: CollisionFit,
    /// The hull and convex-split bounds.
    pub params: DecompositionParams,
    /// The last refusal, shown under the buttons.
    pub error: Option<String>,
}

/// The Outliner context-menu entry: *Collision from mesh…* opens the window on `targets`.
pub fn outliner_row_menu(ui: &mut egui::Ui, targets: &[Entity]) {
    if crate::agent_parity::action_enabled(
        ui,
        !targets.is_empty(),
        &crate::agent_parity::OUTLINER_MESH_COLLISION,
        None,
    )
    .clicked()
    {
        let targets = targets.to_vec();
        ui.ctx()
            .data_mut(|d| d.insert_temp(egui::Id::new(PENDING_OPEN), targets));
        ui.close();
    }
}

/// Opens the window on what [`outliner_row_menu`] asked for and draws it. Called once per
/// Outliner draw.
pub fn outliner_frame(ctx: &egui::Context, world: &mut World) {
    let id = egui::Id::new(PENDING_OPEN);
    let pending = ctx.data_mut(|d| {
        let targets = d.get_temp::<Vec<Entity>>(id);
        d.remove::<Vec<Entity>>(id);
        targets
    });
    if let Some(targets) = pending {
        let mut window = world.get_resource_or_insert_with(MeshCollisionWindow::default);
        window.open = true;
        window.targets = targets;
        window.error = None;
    }
    if world
        .get_resource::<MeshCollisionWindow>()
        .is_some_and(|window| window.open)
    {
        draw_window(ctx, world);
    }
}

/// What the window's buttons asked for this frame.
enum WindowPick {
    Preview,
    Apply,
    Cancel,
}

fn draw_window(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::trace_span!("mesh_collision_window").entered();
    let Some(mut window) = world.remove_resource::<MeshCollisionWindow>() else {
        return;
    };
    let preview_active = world
        .get_resource::<CollisionPreview>()
        .is_some_and(CollisionPreview::is_active);
    let mut open = window.open;
    let mut pick = None;
    egui::Window::new(tr!("ed-mesh-collision-title", "Collision from mesh"))
        .id(egui::Id::new("mesh_collision_window"))
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.label(tr!(
                "ed-mesh-collision-targets",
                "Entities: { $count }",
                count = window.targets.len()
            ));
            ui.label(tr!("ed-mesh-collision-fit", "Fit"));
            ui.horizontal_wrapped(|ui| {
                for fit in CollisionFit::ALL {
                    let action = fit.action();
                    if crate::agent_parity::action_selectable(
                        ui,
                        action,
                        &action.label_text(),
                        window.fit == fit,
                    )
                    .clicked()
                    {
                        window.fit = fit;
                    }
                }
            });
            if matches!(window.fit, CollisionFit::Hull | CollisionFit::ConvexSplit) {
                ui.add(
                    egui::Slider::new(&mut window.params.max_hull_vertices, 4..=256)
                        .text(tr!("ed-mesh-collision-max-hull-vertices", "Vertices per hull")),
                );
            }
            if window.fit == CollisionFit::ConvexSplit {
                ui.add(
                    egui::Slider::new(&mut window.params.max_hulls, 1..=64)
                        .text(tr!("ed-mesh-collision-max-hulls", "Most hulls")),
                );
                ui.add(
                    egui::Slider::new(&mut window.params.resolution, 8..=256)
                        .text(tr!("ed-mesh-collision-resolution", "Resolution")),
                );
                ui.add(
                    egui::Slider::new(&mut window.params.max_concavity, 0.0..=1.0)
                        .text(tr!("ed-mesh-collision-max-concavity", "Concavity")),
                );
            }
            ui.horizontal(|ui| {
                if crate::agent_parity::action_button(ui, &crate::agent_parity::MESH_COLLISION_PREVIEW)
                    .clicked()
                {
                    pick = Some(WindowPick::Preview);
                }
                if crate::agent_parity::action_enabled(
                    ui,
                    preview_active,
                    &crate::agent_parity::MESH_COLLISION_APPLY,
                    None,
                )
                .clicked()
                {
                    pick = Some(WindowPick::Apply);
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::MESH_COLLISION_CANCEL)
                    .clicked()
                {
                    pick = Some(WindowPick::Cancel);
                }
            });
            if let Some(error) = &window.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    window.open = open;
    match pick {
        Some(WindowPick::Preview) => {
            window.error = preview(world, &window.targets, window.fit, window.params)
                .err()
                .map(|e| e.message);
        }
        Some(WindowPick::Apply) => match apply(world) {
            Ok(_) => {
                window.error = None;
                window.open = false;
            }
            Err(e) => window.error = Some(e.message),
        },
        Some(WindowPick::Cancel) => {
            cancel(world);
            window.open = false;
        }
        None => {}
    }
    if !window.open {
        // Closing the window (its x or Cancel) drops the preview with it.
        cancel(world);
    }
    world.insert_resource(window);
}

#[cfg(test)]
mod tests;
