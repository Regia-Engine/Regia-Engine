// SPDX-License-Identifier: MPL-2.0
//! Interactive 3D UV projection gizmo handles, wireframe cage painting and undo integration
//! (ADR-16593, KIR-445).
//!
//! Connects a 3D projection frame ([`ProjectionFrame`]: origin, XYZ Euler rotation in degrees,
//! extents) and 10 interactive 3D gizmo handles ([`ProjectionGizmoHandle`]: center, move X/Y/Z,
//! rotate X/Y/Z, scale X/Y/Z) directly to [`crate::modeling::ModelingDocument`] and the existing
//! [`UvProjectMode`] (`Planar`, `Box`, `Cylinder`) model.
//!
//! - [`paint_projection_gizmo_overlay`] draws the oriented 3D planar/box/cylinder cage and grip
//!   handles over the 3D viewport in theme tokens and returns a [`ProjectionGizmoDrawReport`] of
//!   projected cage segments and handle screen points.
//! - [`handle_projection_gizmo_pointer`] / [`viewport_projection_gizmo_input`] hit-tests handles,
//!   live-reprojects from the drag-start snapshot on pointer drags (so dragging never accumulates
//!   drift or duplicate seam splits), cancels cleanly on Escape/Alt, and commits ONE sealed
//!   [`EditorCommand`] entry on release that restores both mesh/UVs and the gizmo frame on undo
//!   and redo.

use std::collections::BTreeSet;
use std::sync::Arc;

use regia_core::math::{EulerRot, Quat, Vec2, Vec3, det};
use regia_ecs::prelude::*;
use regia_gen::edit::EditMesh;

use crate::command::{EditorCommand, UndoStack};
use crate::modeling::{ModelSelection, ModelingDocument, PointerInput};
use crate::viewport::{EditorCamera, project_to_screen};

use super::ops::{channel_mut, channel_ref, split_mesh_by_triangle_groups};
use super::tools::fit_uvs_to_unit_square;
use super::{ModelUvData, UvEditorState, UvError, UvProjectMode};

/// Minimum allowed extent along any projection frame axis.
pub const MIN_PROJECTION_SCALE: f32 = 1e-4;

/// Default screen-space hit radius (logical pixels) for 3D projection gizmo handles.
pub const PROJECTION_GIZMO_PICK_RADIUS_PX: f32 = 12.0;

/// Degrees of rotation per logical pixel dragged along a rotation handle.
const ROTATE_DEG_PER_PX: f32 = 0.5;

/// 3D projection frame controlling planar, box or cylinder UV projection in object space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectionFrame {
    /// Center of the projection cage in object/world space, metres.
    pub origin: [f32; 3],
    /// Intrinsic XYZ Euler orientation in degrees.
    pub euler_deg: [f32; 3],
    /// Full extents along local `(u, v, n)` axes, metres (each finite and `>= MIN_PROJECTION_SCALE`).
    pub scale: [f32; 3],
}

impl Default for ProjectionFrame {
    fn default() -> Self {
        Self {
            origin: [0.0, 0.0, 0.0],
            euler_deg: [0.0, 0.0, 0.0],
            scale: [1.0, 1.0, 1.0],
        }
    }
}

impl ProjectionFrame {
    /// Validates that origin, rotation and scale are finite and scale is strictly positive.
    ///
    /// # Errors
    ///
    /// [`super::codes::INVALID_INPUT`] when any component is non-finite or scale is below
    /// [`MIN_PROJECTION_SCALE`].
    pub fn validate(&self) -> Result<(), UvError> {
        if !self.origin.iter().all(|v| v.is_finite()) {
            return Err(UvError::invalid_input("projection origin must be finite"));
        }
        if !self.euler_deg.iter().all(|v| v.is_finite()) {
            return Err(UvError::invalid_input("projection rotation must be finite"));
        }
        if !self
            .scale
            .iter()
            .all(|v| v.is_finite() && *v >= MIN_PROJECTION_SCALE)
        {
            return Err(UvError::invalid_input(format!(
                "projection scale components must be finite and >= {MIN_PROJECTION_SCALE}"
            )));
        }
        Ok(())
    }

    /// Computes the right-handed orthonormal local axes `(u_axis, v_axis, n_axis)` of this frame.
    #[must_use]
    pub fn axes(&self) -> (Vec3, Vec3, Vec3) {
        let q = Quat::from_euler(
            EulerRot::XYZ,
            self.euler_deg[0].to_radians(),
            self.euler_deg[1].to_radians(),
            self.euler_deg[2].to_radians(),
        );
        (q * Vec3::X, q * Vec3::Y, q * Vec3::Z)
    }

    /// Builds a projection frame centered on the 3D bounding box of `triangles` (or the whole
    /// `mesh` when `None`).
    #[must_use]
    pub fn from_mesh_bounds(mesh: &EditMesh, triangles: Option<&[u32]>) -> Self {
        let mut bmin = Vec3::splat(f32::INFINITY);
        let mut bmax = Vec3::splat(f32::NEG_INFINITY);
        let mut any = false;
        let visit_tri = |tri: [u32; 3], bmin: &mut Vec3, bmax: &mut Vec3, any: &mut bool| {
            for &vi in &tri {
                if let Some(&p) = mesh.positions.get(vi as usize) {
                    let v = Vec3::from_array(p);
                    *bmin = bmin.min(v);
                    *bmax = bmax.max(v);
                    *any = true;
                }
            }
        };
        match triangles {
            Some(list) if !list.is_empty() => {
                for &ti in list {
                    if let Some(&tri) = mesh.triangles.get(ti as usize) {
                        visit_tri(tri, &mut bmin, &mut bmax, &mut any);
                    }
                }
            }
            _ => {
                for &tri in &mesh.triangles {
                    visit_tri(tri, &mut bmin, &mut bmax, &mut any);
                }
            }
        }
        if !any {
            return Self::default();
        }
        let center = 0.5 * (bmin + bmax);
        let ext = (bmax - bmin).max(Vec3::splat(1e-3));
        Self {
            origin: center.to_array(),
            euler_deg: [0.0, 0.0, 0.0],
            scale: ext.to_array(),
        }
    }
}

/// Interactive handle on the 3D UV projection gizmo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectionGizmoHandle {
    /// Center translation grip at the frame origin.
    Center,
    /// Translate along the projection frame's local +X (`u`) axis.
    MoveX,
    /// Translate along the projection frame's local +Y (`v`) axis.
    MoveY,
    /// Translate along the projection frame's local +Z (`n`) axis.
    MoveZ,
    /// Rotate around the projection frame's local X axis (degrees).
    RotateX,
    /// Rotate around the projection frame's local Y axis (degrees).
    RotateY,
    /// Rotate around the projection frame's local Z axis (degrees).
    RotateZ,
    /// Adjust extent along the projection frame's local X axis.
    ScaleX,
    /// Adjust extent along the projection frame's local Y axis.
    ScaleY,
    /// Adjust extent along the projection frame's local Z axis.
    ScaleZ,
}

impl ProjectionGizmoHandle {
    /// Every handle in deterministic draw and hit-test order.
    pub const ALL: [Self; 10] = [
        Self::Center,
        Self::MoveX,
        Self::MoveY,
        Self::MoveZ,
        Self::ScaleX,
        Self::ScaleY,
        Self::ScaleZ,
        Self::RotateX,
        Self::RotateY,
        Self::RotateZ,
    ];

    /// Stable lowercase identifier for the agent protocol (`move_x`, `rotate_z`, `scale_y`, ...).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Center => "center",
            Self::MoveX => "move_x",
            Self::MoveY => "move_y",
            Self::MoveZ => "move_z",
            Self::RotateX => "rotate_x",
            Self::RotateY => "rotate_y",
            Self::RotateZ => "rotate_z",
            Self::ScaleX => "scale_x",
            Self::ScaleY => "scale_y",
            Self::ScaleZ => "scale_z",
        }
    }

    /// Parses a handle identifier.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.id() == id)
    }

    /// 3D world/object-space grip position of this handle on `frame`.
    #[must_use]
    pub fn world_position(self, frame: &ProjectionFrame) -> Vec3 {
        let origin = Vec3::from_array(frame.origin);
        let (u, v, n) = frame.axes();
        let max_ext = frame.scale[0].max(frame.scale[1]).max(frame.scale[2]).max(0.25);
        let arrow = 0.35 * max_ext;
        let ring = 0.65 * max_ext;
        match self {
            Self::Center => origin,
            Self::MoveX => origin + u * (0.5 * frame.scale[0] + arrow),
            Self::MoveY => origin + v * (0.5 * frame.scale[1] + arrow),
            Self::MoveZ => origin + n * (0.5 * frame.scale[2] + arrow),
            Self::ScaleX => origin + u * (0.5 * frame.scale[0]),
            Self::ScaleY => origin + v * (0.5 * frame.scale[1]),
            Self::ScaleZ => origin + n * (0.5 * frame.scale[2]),
            Self::RotateX => origin + (v + n).normalize() * ring,
            Self::RotateY => origin + (u + n).normalize() * ring,
            Self::RotateZ => origin + (u + v).normalize() * ring,
        }
    }

    /// Applies a scalar handle drag `delta` (metres for move/scale, degrees for rotate) to `frame`.
    ///
    /// # Errors
    ///
    /// [`super::codes::INVALID_INPUT`] when `delta` is non-finite.
    pub fn apply_delta(self, frame: &ProjectionFrame, delta: f32) -> Result<ProjectionFrame, UvError> {
        if !delta.is_finite() {
            return Err(UvError::invalid_input("projection gizmo delta must be finite"));
        }
        let mut next = *frame;
        let (u, v, n) = frame.axes();
        let origin = Vec3::from_array(frame.origin);
        match self {
            Self::Center | Self::MoveX => next.origin = (origin + u * delta).to_array(),
            Self::MoveY => next.origin = (origin + v * delta).to_array(),
            Self::MoveZ => next.origin = (origin + n * delta).to_array(),
            Self::RotateX => next.euler_deg[0] += delta,
            Self::RotateY => next.euler_deg[1] += delta,
            Self::RotateZ => next.euler_deg[2] += delta,
            Self::ScaleX => next.scale[0] = (next.scale[0] + delta).max(MIN_PROJECTION_SCALE),
            Self::ScaleY => next.scale[1] = (next.scale[1] + delta).max(MIN_PROJECTION_SCALE),
            Self::ScaleZ => next.scale[2] = (next.scale[2] + delta).max(MIN_PROJECTION_SCALE),
        }
        next.validate()?;
        Ok(next)
    }
}

/// Snapshot captured when a 3D projection gizmo handle drag begins so every drag frame
/// re-projects cleanly from the original topology and cancels cleanly on Escape.
#[derive(Debug, Clone)]
struct ProjectionGizmoDrag {
    document_id: u64,
    mesh_start: Arc<EditMesh>,
    uv_start: Arc<ModelUvData>,
    selection_start: ModelSelection,
    frame_start: ProjectionFrame,
    handle: ProjectionGizmoHandle,
    press_screen: Vec2,
    changed: bool,
}

/// Interactive 3D UV projection gizmo state stored on [`UvEditorState`].
#[derive(Debug, Clone)]
pub struct UvProjectionGizmo {
    /// Whether the 3D projection gizmo cage and handles are active in the 3D viewport.
    pub active: bool,
    /// Projection geometry (`Planar`, `Box`, `Cylinder`).
    pub mode: UvProjectMode,
    /// Target UV channel (`0..MAX_UV_CHANNELS`).
    pub channel: usize,
    /// Optional target triangle indices (`None` = whole mesh).
    pub triangles: Option<Vec<u32>>,
    /// 3D projection frame (origin, Euler rotation, extents).
    pub frame: ProjectionFrame,
    /// Normalize projected UVs to `[0, 1]^2` after projection (`false` lets handles shift/scale
    /// UVs across tiles 1001, 1002, ...).
    pub fit: bool,
    /// Currently hovered 3D handle under the viewport pointer.
    pub hover_handle: Option<ProjectionGizmoHandle>,
    /// Currently dragged 3D handle while a pointer drag is in progress.
    pub active_handle: Option<ProjectionGizmoHandle>,
    drag: Option<ProjectionGizmoDrag>,
}

impl Default for UvProjectionGizmo {
    fn default() -> Self {
        Self {
            active: false,
            mode: UvProjectMode::Planar,
            channel: 0,
            triangles: None,
            frame: ProjectionFrame::default(),
            fit: false,
            hover_handle: None,
            active_handle: None,
            drag: None,
        }
    }
}

impl UvProjectionGizmo {
    /// True while a pointer drag is actively manipulating a 3D projection handle.
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Deterministic screen-space draw report produced by [`paint_projection_gizmo_overlay`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectionGizmoDrawReport {
    /// Projected 2D screen segments forming the 3D projection cage and axes.
    pub cage_segments: Vec<([f32; 2], [f32; 2])>,
    /// Projected 2D screen positions of every visible interactive handle.
    pub handles: Vec<(ProjectionGizmoHandle, [f32; 2])>,
}

/// Projects `triangles` (all when `None`) in `channel` using `mode` and the explicit 3D `frame`,
/// splitting vertices across all UV channels in lockstep along box face transitions or the
/// cylinder seam.
///
/// # Errors
///
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`],
/// [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn run_project_with_frame(
    mesh: &EditMesh,
    uv_data: &ModelUvData,
    channel: usize,
    triangles: Option<&[u32]>,
    mode: UvProjectMode,
    frame: ProjectionFrame,
    fit: bool,
) -> Result<(EditMesh, ModelUvData, usize), UvError> {
    let _span = tracing::debug_span!("regia_editor::uv_editor::project_with_frame").entered();
    frame.validate()?;
    let _ = channel_ref(mesh, uv_data, channel)?;
    if mesh.triangles.is_empty() {
        return Err(UvError::bad_selection("the mesh has no triangles to project"));
    }
    let n_tris = mesh.triangles.len();
    let target_tris: Vec<usize> = match triangles {
        None => (0..n_tris).collect(),
        Some(list) => {
            if list.is_empty() {
                return Err(UvError::bad_selection("no triangles provided to project"));
            }
            let mut set = BTreeSet::new();
            for &t in list {
                if t as usize >= n_tris {
                    return Err(UvError::bad_selection(format!(
                        "triangle {t} is out of range (0..{n_tris})"
                    )));
                }
                set.insert(t as usize);
            }
            set.into_iter().collect()
        }
    };

    let origin = Vec3::from_array(frame.origin);
    let (u_axis, v_axis, n_axis) = frame.axes();
    let sx = frame.scale[0].max(MIN_PROJECTION_SCALE);
    let sy = frame.scale[1].max(MIN_PROJECTION_SCALE);
    let sz = frame.scale[2].max(MIN_PROJECTION_SCALE);
    let to_local = |p: [f32; 3]| -> Vec3 {
        let d = Vec3::from_array(p) - origin;
        Vec3::new(d.dot(u_axis), d.dot(v_axis), d.dot(n_axis))
    };

    let mut group_of_tri = vec![0usize; n_tris];
    for &t in &target_tris {
        let tri = mesh.triangles[t];
        let p0 = to_local(mesh.positions[tri[0] as usize]);
        let p1 = to_local(mesh.positions[tri[1] as usize]);
        let p2 = to_local(mesh.positions[tri[2] as usize]);
        let cross = (p1 - p0).cross(p2 - p0);
        group_of_tri[t] = match mode {
            UvProjectMode::Planar => 1,
            UvProjectMode::Box => {
                let na = cross.abs();
                if na.x >= na.y && na.x >= na.z {
                    1
                } else if na.y >= na.z {
                    2
                } else {
                    3
                }
            }
            UvProjectMode::Cylinder => {
                let a0 = det::atan2(p0.y / sy, p0.x / sx);
                let a1 = det::atan2(p1.y / sy, p1.x / sx);
                let a2 = det::atan2(p2.y / sy, p2.x / sx);
                let max_diff = (a0 - a1).abs().max((a1 - a2).abs()).max((a2 - a0).abs());
                if max_diff > std::f32::consts::PI { 2 } else { 1 }
            }
        };
    }

    let (mut next_mesh, mut next_uv) = split_mesh_by_triangle_groups(mesh, uv_data, &group_of_tri)?;
    let positions = next_mesh.positions.clone();
    let tris = next_mesh.triangles.clone();
    let mut touched_verts = BTreeSet::new();

    {
        let target = channel_mut(&mut next_mesh, &mut next_uv, channel)?;
        match mode {
            UvProjectMode::Planar => {
                for &t in &target_tris {
                    for &v in &tris[t] {
                        let lp = to_local(positions[v as usize]);
                        target[v as usize] = [lp.x / sx + 0.5, lp.y / sy + 0.5];
                        touched_verts.insert(v);
                    }
                }
            }
            UvProjectMode::Box => {
                for &t in &target_tris {
                    let g = group_of_tri[t];
                    for &v in &tris[t] {
                        let lp = to_local(positions[v as usize]);
                        target[v as usize] = match g {
                            1 => [lp.z / sz + 0.5, lp.y / sy + 0.5],
                            2 => [lp.x / sx + 0.5, lp.z / sz + 0.5],
                            _ => [lp.x / sx + 0.5, lp.y / sy + 0.5],
                        };
                        touched_verts.insert(v);
                    }
                }
            }
            UvProjectMode::Cylinder => {
                let two_pi = std::f32::consts::TAU;
                for &t in &target_tris {
                    let wrap_fix = group_of_tri[t] == 2;
                    for &v in &tris[t] {
                        let lp = to_local(positions[v as usize]);
                        let mut u = det::atan2(lp.y / sy, lp.x / sx) / two_pi + 0.5;
                        if wrap_fix && u < 0.5 {
                            u += 1.0;
                        }
                        let v_coord = lp.z / sz + 0.5;
                        target[v as usize] = [u, v_coord];
                        touched_verts.insert(v);
                    }
                }
            }
        }
        if fit {
            let verts: Vec<u32> = touched_verts.iter().copied().collect();
            fit_uvs_to_unit_square(target, &verts);
        }
    }

    let count = target_tris.len();
    Ok((next_mesh, next_uv, count))
}

/// Undo command recording one 3D projection gizmo transform + UV re-projection step so undo and
/// redo restore both the mesh/UV channels and the gizmo's 3D frame atomically.
struct ProjectionGizmoUndo {
    document_id: u64,
    before_mesh: Arc<EditMesh>,
    after_mesh: Arc<EditMesh>,
    before_uv: Arc<ModelUvData>,
    after_uv: Arc<ModelUvData>,
    before_sel: ModelSelection,
    after_sel: ModelSelection,
    before_frame: ProjectionFrame,
    after_frame: ProjectionFrame,
    label: String,
}

impl EditorCommand for ProjectionGizmoUndo {
    fn apply(&mut self, world: &mut World) {
        crate::modeling::restore_document_uv_state(
            world,
            self.document_id,
            Arc::clone(&self.after_mesh),
            Arc::clone(&self.after_uv),
            self.after_sel.clone(),
        );
        if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
            state.projection_gizmo.frame = self.after_frame;
        }
    }

    fn revert(&mut self, world: &mut World) {
        crate::modeling::restore_document_uv_state(
            world,
            self.document_id,
            Arc::clone(&self.before_mesh),
            Arc::clone(&self.before_uv),
            self.before_sel.clone(),
        );
        if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
            state.projection_gizmo.frame = self.before_frame;
        }
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

fn push_gizmo_undo(world: &mut World, cmd: ProjectionGizmoUndo) {
    let mut undo = world.get_resource_or_insert_with(UndoStack::new);
    undo.seal();
    undo.push(Box::new(cmd));
    undo.seal();
}

/// True when a modeling document is open and the 3D UV projection gizmo is active.
#[must_use]
pub fn is_projection_gizmo_live(world: &World) -> bool {
    world.contains_resource::<ModelingDocument>()
        && world
            .get_resource::<UvEditorState>()
            .is_some_and(|s| s.projection_gizmo.active)
}

/// Activates the 3D UV projection gizmo on the open modeling document, initializing its frame
/// from the target triangles' 3D bounding box. View state only — adds no undo entry.
///
/// # Errors
///
/// [`super::codes::NO_DOCUMENT`], [`super::codes::INVALID_CHANNEL`].
pub fn open_projection_gizmo(
    world: &mut World,
    mode: UvProjectMode,
    channel: Option<usize>,
    triangles: Option<Vec<u32>>,
    fit: bool,
) -> Result<UvProjectionGizmo, UvError> {
    let (frame, ch) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let count = doc.uv_channel_count();
        let ch = channel.unwrap_or_else(|| {
            world
                .get_resource::<UvEditorState>()
                .map_or(0, |s| s.active_channel)
        });
        if ch >= count {
            return Err(UvError::invalid_channel(ch, count));
        }
        let frame = ProjectionFrame::from_mesh_bounds(doc.mesh(), triangles.as_deref());
        (frame, ch)
    };
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.projection_gizmo = UvProjectionGizmo {
        active: true,
        mode,
        channel: ch,
        triangles,
        frame,
        fit,
        hover_handle: None,
        active_handle: None,
        drag: None,
    };
    Ok(state.projection_gizmo.clone())
}

/// Deactivates the 3D UV projection gizmo (cancelling any in-progress drag cleanly).
pub fn close_projection_gizmo(world: &mut World) {
    cancel_projection_gizmo_drag(world);
    if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
        state.projection_gizmo.active = false;
        state.projection_gizmo.hover_handle = None;
        state.projection_gizmo.active_handle = None;
    }
}

/// Cancels an active 3D projection gizmo drag and restores the drag-start mesh, UVs and frame
/// without adding an undo entry.
pub fn cancel_projection_gizmo_drag(world: &mut World) {
    let drag = world.get_resource_mut::<UvEditorState>().and_then(|mut s| {
        s.projection_gizmo.active_handle = None;
        s.projection_gizmo.drag.take()
    });
    if let Some(drag) = drag {
        crate::modeling::restore_document_uv_state(
            world,
            drag.document_id,
            drag.mesh_start,
            drag.uv_start,
            drag.selection_start,
        );
        if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
            state.projection_gizmo.frame = drag.frame_start;
        }
    }
}

/// Projects `triangles` (all when `None`) with an explicit 3D `frame` as one undo step, updating
/// the projection gizmo's frame in lockstep.
///
/// # Errors
///
/// [`super::codes::NO_DOCUMENT`], [`super::codes::READ_ONLY`], [`super::codes::INVALID_CHANNEL`],
/// [`super::codes::BAD_SELECTION`], [`super::codes::INVALID_INPUT`], [`super::codes::LIMIT_REACHED`].
pub fn project_with_frame(
    world: &mut World,
    channel: Option<usize>,
    triangles: Option<&[u32]>,
    mode: UvProjectMode,
    frame: ProjectionFrame,
    fit: bool,
) -> Result<usize, UvError> {
    if world.get_resource::<UvEditorState>().is_some_and(|s| s.read_only) {
        return Err(UvError::read_only());
    }
    frame.validate()?;
    let (doc_id, before_mesh, before_uv, before_sel, ch, before_frame) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let count = doc.uv_channel_count();
        let ch = channel.unwrap_or_else(|| {
            world
                .get_resource::<UvEditorState>()
                .map_or(0, |s| s.active_channel)
        });
        if ch >= count {
            return Err(UvError::invalid_channel(ch, count));
        }
        let bf = world
            .get_resource::<UvEditorState>()
            .map_or(frame, |s| s.projection_gizmo.frame);
        (
            doc.identity(),
            doc.mesh_arc(),
            doc.uv_data_arc(),
            doc.selection.clone(),
            ch,
            bf,
        )
    };

    let (after_mesh, after_uv, count) =
        run_project_with_frame(&before_mesh, &before_uv, ch, triangles, mode, frame, fit)?;
    let after_mesh = Arc::new(after_mesh);
    let after_uv = Arc::new(after_uv);

    crate::modeling::restore_document_uv_state(
        world,
        doc_id,
        Arc::clone(&after_mesh),
        Arc::clone(&after_uv),
        before_sel.clone(),
    );
    let after_sel = world
        .get_resource::<ModelingDocument>()
        .map_or_else(|| before_sel.clone(), |d| d.selection.clone());
    if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
        state.projection_gizmo.mode = mode;
        state.projection_gizmo.channel = ch;
        state.projection_gizmo.frame = frame;
        state.projection_gizmo.fit = fit;
    }
    push_gizmo_undo(
        world,
        ProjectionGizmoUndo {
            document_id: doc_id,
            before_mesh,
            after_mesh,
            before_uv,
            after_uv,
            before_sel,
            after_sel,
            before_frame,
            after_frame: frame,
            label: format!("UV project ({})", mode.id()),
        },
    );
    Ok(count)
}

/// Applies one programmatic drag of `handle` by `delta` (metres for move/scale, degrees for
/// rotate) on the active 3D projection gizmo, re-projecting the mesh as ONE undo step.
///
/// # Errors
///
/// [`super::codes::NO_DOCUMENT`], [`super::codes::READ_ONLY`], [`super::codes::INVALID_INPUT`],
/// [`super::codes::INVALID_CHANNEL`], [`super::codes::BAD_SELECTION`].
pub fn drag_projection_gizmo_handle(
    world: &mut World,
    handle: ProjectionGizmoHandle,
    delta: f32,
) -> Result<(ProjectionFrame, usize), UvError> {
    if world.get_resource::<UvEditorState>().is_some_and(|s| s.read_only) {
        return Err(UvError::read_only());
    }
    let gizmo = world
        .get_resource::<UvEditorState>()
        .map(|s| s.projection_gizmo.clone())
        .unwrap_or_default();
    if !gizmo.active {
        return Err(UvError::invalid_input(
            "3D UV projection gizmo is not active (enable it with editor.uv_view { projection_gizmo: true })",
        ));
    }
    let next_frame = handle.apply_delta(&gizmo.frame, delta)?;
    let count = project_with_frame(
        world,
        Some(gizmo.channel),
        gizmo.triangles.as_deref(),
        gizmo.mode,
        next_frame,
        gizmo.fit,
    )?;
    Ok((next_frame, count))
}

/// Hit-tests `screen_pos` (pane-local pixels) against the projected 3D gizmo handles.
#[must_use]
pub fn pick_projection_gizmo_handle(
    frame: &ProjectionFrame,
    camera: &EditorCamera,
    size: Vec2,
    screen_pos: Vec2,
    radius_px: f32,
) -> Option<ProjectionGizmoHandle> {
    let mut best: Option<(ProjectionGizmoHandle, f32)> = None;
    for handle in ProjectionGizmoHandle::ALL {
        let world_pos = handle.world_position(frame);
        let Some(p) = project_to_screen(camera, world_pos, size) else {
            continue;
        };
        let dist = p.distance(screen_pos);
        if dist <= radius_px && best.is_none_or(|(_, d)| dist < d) {
            best = Some((handle, dist));
        }
    }
    best.map(|(h, _)| h)
}

/// Computes the 3D cage line segments for `mode` and `frame` in object/world space.
fn cage_lines_3d(mode: UvProjectMode, frame: &ProjectionFrame) -> Vec<(Vec3, Vec3)> {
    let o = Vec3::from_array(frame.origin);
    let (u, v, n) = frame.axes();
    let hx = 0.5 * frame.scale[0];
    let hy = 0.5 * frame.scale[1];
    let hz = 0.5 * frame.scale[2];
    let mut segs = Vec::new();
    match mode {
        UvProjectMode::Planar => {
            let c00 = o - u * hx - v * hy;
            let c10 = o + u * hx - v * hy;
            let c11 = o + u * hx + v * hy;
            let c01 = o - u * hx + v * hy;
            segs.extend_from_slice(&[(c00, c10), (c10, c11), (c11, c01), (c01, c00)]);
            // Orientation normal arrow and U-direction tick.
            segs.push((o, o + n * hz.max(0.25)));
            segs.push((o, o + u * hx));
        }
        UvProjectMode::Box => {
            let corner = |sx: f32, sy: f32, sz: f32| o + u * (sx * hx) + v * (sy * hy) + n * (sz * hz);
            let b00 = corner(-1.0, -1.0, -1.0);
            let b10 = corner(1.0, -1.0, -1.0);
            let b11 = corner(1.0, 1.0, -1.0);
            let b01 = corner(-1.0, 1.0, -1.0);
            let t00 = corner(-1.0, -1.0, 1.0);
            let t10 = corner(1.0, -1.0, 1.0);
            let t11 = corner(1.0, 1.0, 1.0);
            let t01 = corner(-1.0, 1.0, 1.0);
            segs.extend_from_slice(&[
                (b00, b10),
                (b10, b11),
                (b11, b01),
                (b01, b00),
                (t00, t10),
                (t10, t11),
                (t11, t01),
                (t01, t00),
                (b00, t00),
                (b10, t10),
                (b11, t11),
                (b01, t01),
            ]);
        }
        UvProjectMode::Cylinder => {
            const SEGS: usize = 24;
            let ring_pt = |i: usize, z_sign: f32| -> Vec3 {
                let a = (i as f32 / SEGS as f32) * std::f32::consts::TAU;
                o + u * (hx * a.cos()) + v * (hy * a.sin()) + n * (z_sign * hz)
            };
            for i in 0..SEGS {
                let next = (i + 1) % SEGS;
                segs.push((ring_pt(i, -1.0), ring_pt(next, -1.0)));
                segs.push((ring_pt(i, 1.0), ring_pt(next, 1.0)));
            }
            // Four longitudinal ribs (including the -U seam rib at i = SEGS / 2).
            for quarter in 0..4 {
                let idx = quarter * (SEGS / 4);
                segs.push((ring_pt(idx, -1.0), ring_pt(idx, 1.0)));
            }
        }
    }
    // Axis stalks from origin to MoveX/MoveY/MoveZ tips.
    segs.push((o, ProjectionGizmoHandle::MoveX.world_position(frame)));
    segs.push((o, ProjectionGizmoHandle::MoveY.world_position(frame)));
    segs.push((o, ProjectionGizmoHandle::MoveZ.world_position(frame)));
    segs
}

/// Paints the 3D UV projection gizmo wireframe cage and interactive handle grips over a
/// perspective viewport pane in theme tokens. Returns `None` when the gizmo is inactive.
pub fn paint_projection_gizmo_overlay(
    ui: &egui::Ui,
    world: &World,
    camera: &EditorCamera,
    rect: egui::Rect,
) -> Option<ProjectionGizmoDrawReport> {
    if !is_projection_gizmo_live(world) {
        return None;
    }
    let _span = tracing::trace_span!(target: "regia_editor", "uv_editor.paint_projection_gizmo").entered();
    let gizmo = &world.resource::<UvEditorState>().projection_gizmo;
    let tokens = crate::theme::tokens(world);
    let size = Vec2::new(rect.width(), rect.height());
    let painter = ui.painter_at(rect);

    let cage_stroke = egui::Stroke::new(1.5, tokens.accents.select);
    let active_stroke = egui::Stroke::new(2.5, tokens.accents.active);
    let mut report = ProjectionGizmoDrawReport::default();

    for (a3, b3) in cage_lines_3d(gizmo.mode, &gizmo.frame) {
        if let (Some(sa), Some(sb)) = (
            project_to_screen(camera, a3, size),
            project_to_screen(camera, b3, size),
        ) {
            let pa = rect.left_top() + egui::vec2(sa.x, sa.y);
            let pb = rect.left_top() + egui::vec2(sb.x, sb.y);
            painter.line_segment([pa, pb], cage_stroke);
            report.cage_segments.push(([sa.x, sa.y], [sb.x, sb.y]));
        }
    }

    for handle in ProjectionGizmoHandle::ALL {
        let p3 = handle.world_position(&gizmo.frame);
        let Some(sp) = project_to_screen(camera, p3, size) else {
            continue;
        };
        let pos = rect.left_top() + egui::vec2(sp.x, sp.y);
        let highlighted = gizmo.active_handle == Some(handle) || gizmo.hover_handle == Some(handle);
        let radius = if highlighted { 6.5 } else { 4.5 };
        let fill = if highlighted {
            tokens.accents.active
        } else {
            match handle {
                ProjectionGizmoHandle::MoveX
                | ProjectionGizmoHandle::RotateX
                | ProjectionGizmoHandle::ScaleX => tokens.accents.unsaved,
                ProjectionGizmoHandle::MoveY
                | ProjectionGizmoHandle::RotateY
                | ProjectionGizmoHandle::ScaleY => tokens.accents.select,
                ProjectionGizmoHandle::MoveZ
                | ProjectionGizmoHandle::RotateZ
                | ProjectionGizmoHandle::ScaleZ => tokens.overlay.selection_outline,
                ProjectionGizmoHandle::Center => tokens.accents.active,
            }
        };
        match handle {
            ProjectionGizmoHandle::ScaleX | ProjectionGizmoHandle::ScaleY | ProjectionGizmoHandle::ScaleZ => {
                let half = egui::vec2(radius, radius);
                painter.rect_filled(egui::Rect::from_center_size(pos, half * 2.0), 1.0, fill);
                if highlighted {
                    painter.rect_stroke(
                        egui::Rect::from_center_size(pos, (half + egui::vec2(2.0, 2.0)) * 2.0),
                        1.0,
                        active_stroke,
                        egui::StrokeKind::Outside,
                    );
                }
            }
            _ => {
                painter.circle_filled(pos, radius, fill);
                if highlighted {
                    painter.circle_stroke(pos, radius + 2.0, active_stroke);
                }
            }
        }
        report.handles.push((handle, [sp.x, sp.y]));
    }

    Some(report)
}

/// Computes the drag scalar delta from a pointer movement `screen_delta` along `handle`.
fn pointer_drag_delta(
    handle: ProjectionGizmoHandle,
    frame: &ProjectionFrame,
    camera: &EditorCamera,
    size: Vec2,
    screen_delta: Vec2,
) -> f32 {
    match handle {
        ProjectionGizmoHandle::RotateX | ProjectionGizmoHandle::RotateY | ProjectionGizmoHandle::RotateZ => {
            screen_delta.x * ROTATE_DEG_PER_PX
        }
        _ => {
            let origin = Vec3::from_array(frame.origin);
            let (u, v, n) = frame.axes();
            let axis = match handle {
                ProjectionGizmoHandle::Center
                | ProjectionGizmoHandle::MoveX
                | ProjectionGizmoHandle::ScaleX => u,
                ProjectionGizmoHandle::MoveY | ProjectionGizmoHandle::ScaleY => v,
                ProjectionGizmoHandle::MoveZ | ProjectionGizmoHandle::ScaleZ => n,
                _ => u,
            };
            if let (Some(p0), Some(p1)) = (
                project_to_screen(camera, origin, size),
                project_to_screen(camera, origin + axis, size),
            ) {
                let screen_axis = p1 - p0;
                let len_sq = screen_axis.length_squared();
                if len_sq > 1e-4 {
                    return screen_delta.dot(screen_axis) / len_sq;
                }
            }
            screen_delta.x * 0.01
        }
    }
}

/// Handles one frame of 3D viewport pointer input for the interactive 3D UV projection gizmo.
/// Returns `true` when the projection gizmo owns the pointer this frame.
pub fn handle_projection_gizmo_pointer(
    world: &mut World,
    camera: &EditorCamera,
    size: Vec2,
    input: PointerInput,
) -> bool {
    if !is_projection_gizmo_live(world) {
        return false;
    }
    let _span = tracing::trace_span!(target: "regia_editor", "uv_editor.projection_gizmo_pointer").entered();
    if input.alt {
        cancel_projection_gizmo_drag(world);
        return false;
    }
    let read_only = world.resource::<UvEditorState>().read_only;
    if read_only {
        return false;
    }

    let pick_radius = crate::modeling::pick_radius_of(world).max(PROJECTION_GIZMO_PICK_RADIUS_PX);

    let (frame, dragging) = {
        let g = &world.resource::<UvEditorState>().projection_gizmo;
        (g.frame, g.drag.is_some())
    };

    if !dragging {
        let hovered = input
            .pos
            .and_then(|pos| pick_projection_gizmo_handle(&frame, camera, size, pos, pick_radius));
        world
            .resource_mut::<UvEditorState>()
            .projection_gizmo
            .hover_handle = hovered;

        if input.pressed
            && let (Some(handle), Some(pos)) = (hovered, input.pos)
        {
            let doc = world.resource::<ModelingDocument>();
            let drag = ProjectionGizmoDrag {
                document_id: doc.identity(),
                mesh_start: doc.mesh_arc(),
                uv_start: doc.uv_data_arc(),
                selection_start: doc.selection.clone(),
                frame_start: frame,
                handle,
                press_screen: pos,
                changed: false,
            };
            let mut state = world.resource_mut::<UvEditorState>();
            state.projection_gizmo.active_handle = Some(handle);
            state.projection_gizmo.drag = Some(drag);
            return true;
        }
        return hovered.is_some();
    }

    // Active drag in progress.
    if input.down
        && let Some(pos) = input.pos
    {
        let snapshot = world.resource::<UvEditorState>().projection_gizmo.drag.clone();
        if let Some(drag) = snapshot {
            let screen_delta = pos - drag.press_screen;
            if screen_delta.length_squared() > 1.0 {
                let delta = pointer_drag_delta(drag.handle, &drag.frame_start, camera, size, screen_delta);
                let (mode, ch, tris, fit) = {
                    let g = &world.resource::<UvEditorState>().projection_gizmo;
                    (g.mode, g.channel, g.triangles.clone(), g.fit)
                };
                if let Ok(next_frame) = drag.handle.apply_delta(&drag.frame_start, delta)
                    && let Ok((next_mesh, next_uv, _)) = run_project_with_frame(
                        &drag.mesh_start,
                        &drag.uv_start,
                        ch,
                        tris.as_deref(),
                        mode,
                        next_frame,
                        fit,
                    )
                {
                    crate::modeling::restore_document_uv_state(
                        world,
                        drag.document_id,
                        Arc::new(next_mesh),
                        Arc::new(next_uv),
                        drag.selection_start.clone(),
                    );
                    let mut state = world.resource_mut::<UvEditorState>();
                    state.projection_gizmo.frame = next_frame;
                    if let Some(d) = state.projection_gizmo.drag.as_mut() {
                        d.changed = true;
                    }
                }
            }
        }
    }

    if input.released {
        let finished = {
            let mut state = world.resource_mut::<UvEditorState>();
            state.projection_gizmo.active_handle = None;
            state.projection_gizmo.drag.take()
        };
        if let Some(drag) = finished
            && drag.changed
        {
            let (after_mesh, after_uv, after_sel, after_frame, mode) = {
                let doc = world.resource::<ModelingDocument>();
                let g = &world.resource::<UvEditorState>().projection_gizmo;
                (
                    doc.mesh_arc(),
                    doc.uv_data_arc(),
                    doc.selection.clone(),
                    g.frame,
                    g.mode,
                )
            };
            push_gizmo_undo(
                world,
                ProjectionGizmoUndo {
                    document_id: drag.document_id,
                    before_mesh: drag.mesh_start,
                    after_mesh,
                    before_uv: drag.uv_start,
                    after_uv,
                    before_sel: drag.selection_start,
                    after_sel,
                    before_frame: drag.frame_start,
                    after_frame,
                    label: format!("UV projection gizmo ({})", mode.id()),
                },
            );
        }
    }
    true
}

/// Bridges an egui 3D viewport pane response into [`handle_projection_gizmo_pointer`], cancelling
/// an active drag on Escape.
pub fn viewport_projection_gizmo_input(
    ui: &egui::Ui,
    world: &mut World,
    response: &egui::Response,
    camera: &EditorCamera,
    size: Vec2,
) -> bool {
    if !is_projection_gizmo_live(world) {
        return false;
    }
    let dragging = world.resource::<UvEditorState>().projection_gizmo.is_dragging();
    if dragging && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        cancel_projection_gizmo_drag(world);
        return true;
    }
    let pos = response
        .hover_pos()
        .map(|p| p - response.rect.left_top())
        .map(|d| Vec2::new(d.x, d.y));
    let (pressed, down, released, shift, ctrl, alt) = ui.input(|i| {
        (
            i.pointer.primary_pressed() && response.hovered(),
            i.pointer.primary_down(),
            i.pointer.primary_released(),
            i.modifiers.shift,
            i.modifiers.ctrl || i.modifiers.mac_cmd,
            i.modifiers.alt,
        )
    });
    handle_projection_gizmo_pointer(
        world,
        camera,
        size,
        PointerInput {
            pos,
            pressed,
            down,
            released,
            shift,
            ctrl,
            alt,
        },
    )
}
