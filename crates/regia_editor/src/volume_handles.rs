// SPDX-License-Identifier: MIT
// Portions ported from Godot (https://github.com/godotengine/godot, commit ed1daf0bf001b61586d9930840f2f1394092c079),
// editor/scene/3d/gizmos/gizmo_3d_helper.cpp (the six-face box handle layout and one-sided /
// Alt-symmetric box face resize).
// Copyright (c) 2014-present Godot Engine contributors (see AUTHORS.md).
// Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur.
// MIT licence (see docs/ported-sources.toml):
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Shared box handles for every volume-like component (GIZ-07, ADR-14141): post volumes
//! (`PostVolume`), fog volumes (`FogVolumeComponent`), reflection probes (`LocalCapture`), decals
//! (`StaticDecal`), triggers and box colliders (`Collider`), audio reverb zones
//! (`AudioReverbZone`), and exposure zones (`ExposureZone`).
//!
//! Every volume kind builds its six face grips and twelve wireframe edges through the shared
//! helpers [`box_face_handles`], [`box_outline_segments`], [`resize_box_face`], and
//! [`draw_box_handles`]. Dragging a face grip resizes only that side by default (the opposite face
//! stays fixed and the center shifts by half the delta); holding Alt resizes both sides
//! symmetrically about the initial center. Every drag previews live and pushes one undo command
//! when released.
//!
//! Agent surface: `editor.volume_handles` and `editor.volume_handle_drag`
//! (`book/agents/viewport-tools.md`).

use regia::audio::{AudioReverbZone, ReverbZoneShape};
use regia::physics::{Collider, ColliderShape};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Affine3A, Isometry, Quat, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_render::{
    ExposureZone, ExposureZoneShape, FogVolumeComponent, FogVolumeShape, LocalCapture, PostVolume,
    PostVolumeShape,
};
use regia_scene::GlobalTransform;
use regia_scene::prelude::{FeedOwned, Transform};
use regia_vfx::StaticDecal;
use serde_json::{Value, json};

use crate::collider_handles::{ColliderHandleTool, MIN_COLLIDER_SIZE};
use crate::command::{EditorCommand, UndoStack, resolve_entity};
use crate::handles::{DragPhase, Handle, HandleDrag, SnapSet};
use crate::hierarchy_ops::world_affine;
use crate::overlays::OverlayShape;
use crate::selection::Selection;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// The smallest half-extent a volume box grip leaves, meters.
pub const MIN_VOLUME_HALF_EXTENT: f32 = 1.0e-3;
/// The fraction of the way from a box center to its face where a face grip arrow begins.
pub const GRIP_START: f32 = 0.75;
/// Fallback half-size for a [`StaticDecal`] whose prefab is not loaded in [`regia_vfx::DecalLibrary`].
const DEFAULT_DECAL_HALF_SIZE: Vec3 = Vec3::splat(0.5);

/// One face of an oriented box: local axis (`0` = X, `1` = Y, `2` = Z) and sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BoxFace {
    /// Local axis index (`0` = X, `1` = Y, `2` = Z).
    pub axis: u8,
    /// `true` for the positive face (`+`), `false` for the negative face (`-`).
    pub positive: bool,
}

impl BoxFace {
    /// All six box faces in stable order (`extent_x+`, `extent_x-`, `extent_y+`, `extent_y-`,
    /// `extent_z+`, `extent_z-`).
    pub const ALL: [Self; 6] = [
        Self {
            axis: 0,
            positive: true,
        },
        Self {
            axis: 0,
            positive: false,
        },
        Self {
            axis: 1,
            positive: true,
        },
        Self {
            axis: 1,
            positive: false,
        },
        Self {
            axis: 2,
            positive: true,
        },
        Self {
            axis: 2,
            positive: false,
        },
    ];

    /// Unit normal of this face in box-local space.
    #[must_use]
    pub fn unit(self) -> Vec3 {
        let base = match self.axis {
            0 => Vec3::X,
            1 => Vec3::Y,
            _ => Vec3::Z,
        };
        if self.positive { base } else { -base }
    }

    /// Stable wire name: `extent_x+`, `extent_x-`, `extent_y+`, `extent_y-`, `extent_z+`,
    /// `extent_z-`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match (self.axis, self.positive) {
            (0, true) => "extent_x+",
            (0, false) => "extent_x-",
            (1, true) => "extent_y+",
            (1, false) => "extent_y-",
            (_, true) => "extent_z+",
            (_, false) => "extent_z-",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|face| face.name() == text)
    }
}

/// An oriented box in world space: center, orientation, and positive half-extents.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxFrame {
    /// World-space center of the box.
    pub center: Vec3,
    /// World-space orientation of the box's local axes (identity for axis-aligned volumes).
    pub rotation: Quat,
    /// Positive half-extents along local X, Y, Z, meters.
    pub half_extents: Vec3,
}

/// One box-face grip: which face it edits and its world-space arrow handle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxFaceGrip {
    /// The box face this grip edits.
    pub face: BoxFace,
    /// World-space arrow handle whose tip sits on the face center.
    pub handle: Handle,
}

/// Builds the six world-space face grips of `frame`. Each arrow starts [`GRIP_START`] of the way
/// from the center to the face and ends on the face center (the handle anchor).
#[must_use]
pub fn box_face_handles(frame: BoxFrame) -> [BoxFaceGrip; 6] {
    BoxFace::ALL.map(|face| {
        let dir = frame.rotation * face.unit();
        let half = frame.half_extents[usize::from(face.axis.min(2))].max(0.0);
        BoxFaceGrip {
            face,
            handle: Handle::Arrow {
                origin: frame.center + dir * (half * GRIP_START),
                dir: dir * (half * (1.0 - GRIP_START)),
            },
        }
    })
}

/// The twelve world-space edges of the oriented box `frame`.
#[must_use]
pub fn box_outline_segments(frame: BoxFrame) -> [(Vec3, Vec3); 12] {
    let h = frame.half_extents.abs();
    let corner = |i: usize| {
        let local = Vec3::new(
            if i & 1 == 0 { -h.x } else { h.x },
            if i & 2 == 0 { -h.y } else { h.y },
            if i & 4 == 0 { -h.z } else { h.z },
        );
        frame.center + frame.rotation * local
    };
    const PAIRS: [(usize, usize); 12] = [
        (0, 1),
        (2, 3),
        (4, 5),
        (6, 7),
        (0, 2),
        (1, 3),
        (4, 6),
        (5, 7),
        (0, 4),
        (1, 5),
        (2, 6),
        (3, 7),
    ];
    PAIRS.map(|(a, b)| (corner(a), corner(b)))
}

/// Resizes `initial` when `face` is dragged to the world point `point`.
///
/// - When `symmetric` is `false` (default), only the dragged face moves: the opposite face stays
///   pinned at its position in `initial`, and the center shifts by half the size change along the
///   face's axis.
/// - When `symmetric` is `true` (modifier held), both faces on that axis move equally and the
///   center stays at `initial.center`.
///
/// The resulting half-extent never drops below `min_half_extent`. Returns `None` when `point` or
/// `min_half_extent` is not finite.
#[must_use]
pub fn resize_box_face(
    initial: BoxFrame,
    face: BoxFace,
    point: Vec3,
    symmetric: bool,
    min_half_extent: f32,
) -> Option<BoxFrame> {
    if !point.is_finite() || !min_half_extent.is_finite() {
        return None;
    }
    let min_half = min_half_extent.max(1.0e-5);
    let local = initial.rotation.inverse() * (point - initial.center);
    if !local.is_finite() {
        return None;
    }
    let axis = usize::from(face.axis.min(2));
    let h0 = initial.half_extents[axis].abs();
    let mut half_extents = initial.half_extents.abs();
    if symmetric {
        let sign = if face.positive { 1.0 } else { -1.0 };
        half_extents[axis] = (local[axis] * sign).max(min_half);
        return Some(BoxFrame {
            center: initial.center,
            rotation: initial.rotation,
            half_extents,
        });
    }
    let neg_end = -h0;
    let pos_end = h0;
    let raw_size = if face.positive {
        local[axis] - neg_end
    } else {
        pos_end - local[axis]
    };
    let new_size = raw_size.max(2.0 * min_half);
    let new_half = new_size * 0.5;
    let center_offset = if face.positive {
        neg_end + new_half
    } else {
        pos_end - new_half
    };
    let axis_vec = match axis {
        0 => Vec3::X,
        1 => Vec3::Y,
        _ => Vec3::Z,
    };
    let center = initial.center + initial.rotation * (axis_vec * center_offset);
    half_extents[axis] = new_half;
    Some(BoxFrame {
        center,
        rotation: initial.rotation,
        half_extents,
    })
}

/// Paints the twelve wireframe edges of `frame` into `rect` using `color`.
pub fn paint_box_outline(
    ui: &egui::Ui,
    view: &ViewCamera,
    rect: egui::Rect,
    frame: BoxFrame,
    color: egui::Color32,
) {
    let size = Vec2::new(rect.width(), rect.height());
    let painter = ui.painter_at(rect);
    let stroke = egui::Stroke::new(1.5, color);
    for (a, b) in box_outline_segments(frame) {
        if let (Some(a), Some(b)) = (view.project(a, size), view.project(b, size)) {
            painter.line_segment(
                [
                    egui::pos2(rect.min.x + a.x, rect.min.y + a.y),
                    egui::pos2(rect.min.x + b.x, rect.min.y + b.y),
                ],
                stroke,
            );
        }
    }
}

/// Shared viewport box-handle widget: paints `frame`'s outline in `outline_color`, draws its six
/// face grips through [`crate::handles::handles`], and returns `(face, drag_event, symmetric)` when
/// a grip is hovered or dragged (`symmetric` is `true` while Alt is held).
pub fn draw_box_handles(
    ui: &mut egui::Ui,
    view: &ViewCamera,
    rect: egui::Rect,
    id: egui::Id,
    frame: BoxFrame,
    outline_color: egui::Color32,
) -> Option<(BoxFace, HandleDrag, bool)> {
    paint_box_outline(ui, view, rect, frame, outline_color);
    let grips = box_face_handles(frame);
    let shapes = grips.map(|g| g.handle);
    let event = crate::handles::handles(ui, view, rect, id, &shapes, &SnapSet::empty())?;
    let face = grips.get(event.handle)?.face;
    let symmetric = ui.input(|i| i.modifiers.alt);
    Some((face, event, symmetric))
}

// ---------------------------------------------------------------------------------------------
// Volume kinds, detection, and atomic undo
// ---------------------------------------------------------------------------------------------

/// Every volume-like component that supports shared box handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VolumeKind {
    /// Non-sensor box [`Collider`].
    Collider,
    /// Sensor box [`Collider`] (trigger volume).
    TriggerVolume,
    /// Reflection probe ([`LocalCapture`]).
    ReflectionCapture,
    /// Box [`PostVolume`].
    PostVolume,
    /// Box [`FogVolumeComponent`].
    FogVolume,
    /// Projected [`StaticDecal`] volume.
    Decal,
    /// Box [`AudioReverbZone`].
    AudioZone,
    /// Box [`ExposureZone`].
    ExposureZone,
}

impl VolumeKind {
    /// All supported volume kinds in detection priority order.
    pub const ALL: [Self; 8] = [
        Self::TriggerVolume,
        Self::Collider,
        Self::ReflectionCapture,
        Self::PostVolume,
        Self::FogVolume,
        Self::Decal,
        Self::AudioZone,
        Self::ExposureZone,
    ];

    /// Stable wire name of this volume kind.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Collider => "collider",
            Self::TriggerVolume => "trigger_volume",
            Self::ReflectionCapture => "reflection_capture",
            Self::PostVolume => "post_volume",
            Self::FogVolume => "fog_volume",
            Self::Decal => "decal",
            Self::AudioZone => "audio_zone",
            Self::ExposureZone => "exposure_zone",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == text)
    }

    /// Theme overlay color for this volume kind's wireframe box.
    #[must_use]
    pub fn outline_color(self, world: &World) -> egui::Color32 {
        let overlay = &crate::theme::tokens(world).overlay;
        match self {
            Self::Collider | Self::TriggerVolume => overlay.gizmo_y,
            Self::ReflectionCapture => overlay.gizmo_ring,
            Self::PostVolume => overlay.bounds,
            Self::FogVolume => overlay.icon_camera,
            Self::Decal => overlay.icon_decal,
            Self::AudioZone => overlay.reverb_zone,
            Self::ExposureZone => overlay.icon_light,
        }
    }

    /// Minimum half-extent allowed for this kind, meters.
    #[must_use]
    pub fn min_half_extent(self) -> f32 {
        match self {
            Self::ReflectionCapture => crate::capture_helper::MIN_CAPTURE_HALF_EXTENT,
            Self::Collider | Self::TriggerVolume => MIN_COLLIDER_SIZE,
            Self::PostVolume | Self::FogVolume | Self::Decal | Self::AudioZone | Self::ExposureZone => {
                MIN_VOLUME_HALF_EXTENT
            }
        }
    }
}

/// Parent's world affine (`Affine3A::IDENTITY` for root entities).
pub(crate) fn parent_world_affine(world: &World, entity: Entity) -> Affine3A {
    world
        .get::<ChildOf>(entity)
        .map_or(Affine3A::IDENTITY, |parent| world_affine(world, parent.parent()))
}

/// Writes `transform` to `entity` and keeps its [`GlobalTransform`] in sync if present.
pub(crate) fn write_transform(world: &mut World, entity: Entity, transform: Transform) {
    let parent = parent_world_affine(world, entity);
    let global = GlobalTransform(parent * transform.compute_affine());
    let has_global = world.get::<GlobalTransform>(entity).is_some();
    let mut e = world.entity_mut(entity);
    e.insert(transform);
    if has_global {
        e.insert(global);
    }
}

/// Computes a new local [`Transform`] whose world translation is `world_center`.
pub(crate) fn transform_with_world_center(
    world: &World,
    entity: Entity,
    base: Transform,
    world_center: Vec3,
) -> Transform {
    let parent = parent_world_affine(world, entity);
    let mut next = base;
    next.translation = parent.inverse().transform_point3(world_center);
    next
}

fn safe_scale(scale: Vec3) -> Vec3 {
    Vec3::new(
        if scale.x.abs() > 1.0e-6 {
            scale.x.abs()
        } else {
            1.0
        },
        if scale.y.abs() > 1.0e-6 {
            scale.y.abs()
        } else {
            1.0
        },
        if scale.z.abs() > 1.0e-6 {
            scale.z.abs()
        } else {
            1.0
        },
    )
}

fn decal_base_half_size(world: &World, decal: &StaticDecal) -> Vec3 {
    if let Some(lib) = world.get_resource::<regia_vfx::DecalLibrary>()
        && let Some(prefab) = lib.get(&decal.prefab)
    {
        return Vec3::from(prefab.half_size).abs().max(Vec3::splat(1.0e-4));
    }
    if !decal.prefab.is_empty()
        && let Some(prefab) = regia_vfx::builtin_prefab(&decal.prefab)
    {
        return Vec3::from(prefab.half_size).abs().max(Vec3::splat(1.0e-4));
    }
    DEFAULT_DECAL_HALF_SIZE
}

fn decal_box_rotation(world_rotation: Quat, yaw: f32) -> Quat {
    let identity = world_rotation.dot(Quat::IDENTITY).abs() > 1.0 - 1.0e-4;
    if identity {
        regia_vfx::align_to_normal(Vec3::Y, yaw)
    } else {
        world_rotation * Quat::from_rotation_z(yaw)
    }
}

/// Reads the world-space [`BoxFrame`] for a specific `kind` on `entity`, if present.
#[must_use]
pub fn box_frame_for(world: &World, entity: Entity, kind: VolumeKind) -> Option<BoxFrame> {
    let affine = world_affine(world, entity);
    let (scale, rotation, translation) = affine.to_scale_rotation_translation();
    let rotation = rotation.normalize();
    let scale_abs = safe_scale(scale);
    match kind {
        VolumeKind::Collider | VolumeKind::TriggerVolume => {
            let collider = world.get::<Collider>(entity)?;
            let want_sensor = kind == VolumeKind::TriggerVolume;
            if collider.sensor != want_sensor {
                return None;
            }
            let ColliderShape::Box { half_extents } = collider.shape else {
                return None;
            };
            let body = Isometry::from_affine(&affine);
            let frame = body * Isometry::new(collider.offset.rotation, collider.offset.translation);
            Some(BoxFrame {
                center: frame.translation,
                rotation: frame.rotation,
                half_extents: half_extents.abs(),
            })
        }
        VolumeKind::ReflectionCapture => {
            let capture = world.get::<LocalCapture>(entity)?;
            Some(BoxFrame {
                center: translation,
                rotation: Quat::IDENTITY,
                half_extents: Vec3::from_array(capture.half_extent).abs(),
            })
        }
        VolumeKind::PostVolume => {
            let volume = world.get::<PostVolume>(entity)?;
            let PostVolumeShape::Box { half_extents } = volume.shape else {
                return None;
            };
            Some(BoxFrame {
                center: translation,
                rotation,
                half_extents: Vec3::from_array(half_extents).abs() * scale_abs,
            })
        }
        VolumeKind::FogVolume => {
            let fog = world.get::<FogVolumeComponent>(entity)?;
            let FogVolumeShape::Box { half_extents } = fog.shape else {
                return None;
            };
            Some(BoxFrame {
                center: translation,
                rotation: Quat::IDENTITY,
                half_extents: Vec3::from_array(half_extents).abs() * scale_abs,
            })
        }
        VolumeKind::Decal => {
            let decal = world.get::<StaticDecal>(entity)?;
            let base = decal_base_half_size(world, decal);
            Some(BoxFrame {
                center: translation,
                rotation: decal_box_rotation(rotation, decal.yaw),
                half_extents: base * scale_abs,
            })
        }
        VolumeKind::AudioZone => {
            let zone = world.get::<AudioReverbZone>(entity)?;
            let ReverbZoneShape::Box { half_extents } = zone.shape else {
                return None;
            };
            Some(BoxFrame {
                center: translation,
                rotation,
                half_extents: half_extents.abs(),
            })
        }
        VolumeKind::ExposureZone => {
            let zone = world.get::<ExposureZone>(entity)?;
            let ExposureZoneShape::Box { half_extents } = zone.shape else {
                return None;
            };
            Some(BoxFrame {
                center: translation,
                rotation,
                half_extents: Vec3::from_array(half_extents).abs() * scale_abs,
            })
        }
    }
}

/// Detects the primary box-volume component on `entity` (or the requested `filter` kind).
#[must_use]
pub fn detect_volume(
    world: &World,
    entity: Entity,
    filter: Option<VolumeKind>,
) -> Option<(VolumeKind, BoxFrame)> {
    if let Some(kind) = filter {
        return box_frame_for(world, entity, kind).map(|frame| (kind, frame));
    }
    for kind in VolumeKind::ALL {
        if let Some(frame) = box_frame_for(world, entity, kind) {
            return Some((kind, frame));
        }
    }
    None
}

/// Component + transform snapshot for one atomic volume undo step.
#[derive(Clone, PartialEq)]
enum VolumeSnapshot {
    Collider(Collider),
    ReflectionCapture {
        capture: LocalCapture,
        transform: Option<Transform>,
    },
    PostVolume {
        volume: Box<PostVolume>,
        transform: Option<Transform>,
    },
    FogVolume {
        fog: FogVolumeComponent,
        transform: Option<Transform>,
    },
    Decal {
        transform: Transform,
    },
    AudioZone {
        zone: AudioReverbZone,
        transform: Option<Transform>,
    },
    ExposureZone {
        zone: ExposureZone,
        transform: Option<Transform>,
    },
}

impl VolumeSnapshot {
    fn read(world: &World, entity: Entity, kind: VolumeKind) -> Option<Self> {
        let transform = world.get::<Transform>(entity).copied();
        match kind {
            VolumeKind::Collider | VolumeKind::TriggerVolume => {
                Some(Self::Collider(world.get::<Collider>(entity)?.clone()))
            }
            VolumeKind::ReflectionCapture => Some(Self::ReflectionCapture {
                capture: *world.get::<LocalCapture>(entity)?,
                transform,
            }),
            VolumeKind::PostVolume => Some(Self::PostVolume {
                volume: Box::new(world.get::<PostVolume>(entity)?.clone()),
                transform,
            }),
            VolumeKind::FogVolume => Some(Self::FogVolume {
                fog: *world.get::<FogVolumeComponent>(entity)?,
                transform,
            }),
            VolumeKind::Decal => Some(Self::Decal {
                transform: transform.unwrap_or_default(),
            }),
            VolumeKind::AudioZone => Some(Self::AudioZone {
                zone: world.get::<AudioReverbZone>(entity)?.clone(),
                transform,
            }),
            VolumeKind::ExposureZone => Some(Self::ExposureZone {
                zone: *world.get::<ExposureZone>(entity)?,
                transform,
            }),
        }
    }

    fn write(&self, world: &mut World, entity: Entity) {
        match self {
            Self::Collider(c) => {
                world.entity_mut(entity).insert(c.clone());
            }
            Self::ReflectionCapture { capture, transform } => {
                world.entity_mut(entity).insert(*capture);
                if let Some(t) = transform {
                    write_transform(world, entity, *t);
                }
            }
            Self::PostVolume { volume, transform } => {
                world.entity_mut(entity).insert((**volume).clone());
                if let Some(t) = transform {
                    write_transform(world, entity, *t);
                }
            }
            Self::FogVolume { fog, transform } => {
                world.entity_mut(entity).insert(*fog);
                if let Some(t) = transform {
                    write_transform(world, entity, *t);
                }
            }
            Self::Decal { transform } => {
                write_transform(world, entity, *transform);
            }
            Self::AudioZone { zone, transform } => {
                world.entity_mut(entity).insert(zone.clone());
                if let Some(t) = transform {
                    write_transform(world, entity, *t);
                }
            }
            Self::ExposureZone { zone, transform } => {
                world.entity_mut(entity).insert(*zone);
                if let Some(t) = transform {
                    write_transform(world, entity, *t);
                }
            }
        }
    }
}

/// One volume box-handle edit: restores both component extents and entity transform atomically.
/// Never merges, so each drag is one undo step.
pub struct SetVolumeBox {
    /// Target entity (bits).
    pub entity: u64,
    old: VolumeSnapshot,
    new: VolumeSnapshot,
}

impl SetVolumeBox {
    /// Creates an undo command for a reflection capture whose box and transform both changed.
    pub(crate) fn reflection_capture(
        entity: Entity,
        old_capture: LocalCapture,
        old_transform: Option<Transform>,
        new_capture: LocalCapture,
        new_transform: Option<Transform>,
    ) -> Self {
        Self {
            entity: entity.to_bits(),
            old: VolumeSnapshot::ReflectionCapture {
                capture: old_capture,
                transform: old_transform,
            },
            new: VolumeSnapshot::ReflectionCapture {
                capture: new_capture,
                transform: new_transform,
            },
        }
    }

    fn apply_snapshot(&self, world: &mut World, snapshot: &VolumeSnapshot) {
        let Some(entity) = resolve_entity(world, self.entity) else {
            tracing::warn!(target: "regia_editor", "SetVolumeBox: entity {} is gone", self.entity);
            return;
        };
        snapshot.write(world, entity);
    }
}

impl EditorCommand for SetVolumeBox {
    fn apply(&mut self, world: &mut World) {
        self.apply_snapshot(world, &self.new);
    }

    fn revert(&mut self, world: &mut World) {
        self.apply_snapshot(world, &self.old);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Volume handle".to_owned()
    }
}

#[derive(Clone)]
struct ActiveVolumeDrag {
    entity: Entity,
    kind: VolumeKind,
    face: BoxFace,
    initial_frame: BoxFrame,
    initial_snapshot: VolumeSnapshot,
    body_isometry: Isometry,
    world_scale: Vec3,
    parent_affine: Affine3A,
    decal_base: Vec3,
}

/// Active drag state for [`viewport_input`] and [`begin_drag`] / [`update_drag`] / [`end_drag`].
#[derive(Resource, Clone, Default)]
pub struct VolumeHandleDrag {
    drag: Option<ActiveVolumeDrag>,
}

impl VolumeHandleDrag {
    /// Whether a volume handle drag is currently in progress.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Whether the viewport shows volume handles directly through this module for `entity`: the handle
/// tool is on, `entity` is not hidden or feed-owned, has neither a [`Collider`] nor a
/// [`LocalCapture`] (those run their own input loops with the shared box helper), and carries a
/// supported box volume component.
#[must_use]
pub fn handles_show(world: &World, entity: Entity) -> bool {
    world
        .get_resource::<ColliderHandleTool>()
        .is_some_and(|tool| tool.enabled)
        && world.get::<Collider>(entity).is_none()
        && world.get::<LocalCapture>(entity).is_none()
        && world.get::<FeedOwned>(entity).is_none()
        && !crate::visibility::is_hidden(world, entity)
        && detect_volume(world, entity, None).is_some()
}

/// Starts a drag of `face` on `entity`'s `kind` volume. Returns `false` when the entity does not
/// carry that box volume. A repeated begin for the same `(entity, kind, face)` (second egui pass
/// of the same frame) keeps the drag already in progress.
pub fn begin_drag(world: &mut World, entity: Entity, kind: VolumeKind, face: BoxFace) -> bool {
    let Some(initial_frame) = box_frame_for(world, entity, kind) else {
        return false;
    };
    let Some(initial_snapshot) = VolumeSnapshot::read(world, entity, kind) else {
        return false;
    };
    let affine = world_affine(world, entity);
    let (scale, _, _) = affine.to_scale_rotation_translation();
    let world_scale = safe_scale(scale);
    let parent_affine = parent_world_affine(world, entity);
    let body_isometry = Isometry::from_affine(&affine);
    let decal_base = world
        .get::<StaticDecal>(entity)
        .map_or(DEFAULT_DECAL_HALF_SIZE, |d| decal_base_half_size(world, d));

    let mut state = world.get_resource_or_insert_with(VolumeHandleDrag::default);
    if state
        .drag
        .as_ref()
        .is_some_and(|d| d.entity == entity && d.kind == kind && d.face == face)
    {
        return true;
    }
    state.drag = Some(ActiveVolumeDrag {
        entity,
        kind,
        face,
        initial_frame,
        initial_snapshot,
        body_isometry,
        world_scale,
        parent_affine,
        decal_base,
    });
    true
}

/// Computes the updated snapshot from `drag` when its face moves to `resized`.
fn snapshot_from_resized(drag: &ActiveVolumeDrag, resized: BoxFrame) -> VolumeSnapshot {
    let moved_center = (resized.center - drag.initial_frame.center).length_squared() > 1.0e-12;
    let moved_transform = |base: Option<Transform>| -> Option<Transform> {
        if !moved_center {
            return base;
        }
        let mut t = base.unwrap_or_default();
        t.translation = drag.parent_affine.inverse().transform_point3(resized.center);
        Some(t)
    };
    let min_half = drag.kind.min_half_extent();
    match &drag.initial_snapshot {
        VolumeSnapshot::Collider(old) => {
            let mut next = old.clone();
            next.shape = ColliderShape::Box {
                half_extents: resized.half_extents.max(Vec3::splat(min_half)),
            };
            if moved_center {
                next.offset.translation = drag.body_isometry.inverse().transform_point(resized.center);
            }
            VolumeSnapshot::Collider(next)
        }
        VolumeSnapshot::ReflectionCapture { capture, transform } => {
            let mut next = *capture;
            next.half_extent = resized.half_extents.max(Vec3::splat(min_half)).to_array();
            VolumeSnapshot::ReflectionCapture {
                capture: next,
                transform: moved_transform(*transform),
            }
        }
        VolumeSnapshot::PostVolume { volume, transform } => {
            let mut next = (**volume).clone();
            let local_half = (resized.half_extents / drag.world_scale).max(Vec3::splat(min_half));
            next.shape = PostVolumeShape::Box {
                half_extents: local_half.to_array(),
            };
            VolumeSnapshot::PostVolume {
                volume: Box::new(next),
                transform: moved_transform(*transform),
            }
        }
        VolumeSnapshot::FogVolume { fog, transform } => {
            let mut next = *fog;
            let local_half = (resized.half_extents / drag.world_scale).max(Vec3::splat(min_half));
            next.shape = FogVolumeShape::Box {
                half_extents: local_half.to_array(),
            };
            VolumeSnapshot::FogVolume {
                fog: next,
                transform: moved_transform(*transform),
            }
        }
        VolumeSnapshot::Decal { transform } => {
            let mut next = *transform;
            let parent_scale = safe_scale(drag.parent_affine.to_scale_rotation_translation().0);
            let denom = (drag.decal_base * parent_scale).max(Vec3::splat(1.0e-4));
            let abs_scale = (resized.half_extents / denom).max(Vec3::splat(min_half));
            next.scale = Vec3::new(
                abs_scale
                    .x
                    .copysign(if transform.scale.x < 0.0 { -1.0 } else { 1.0 }),
                abs_scale
                    .y
                    .copysign(if transform.scale.y < 0.0 { -1.0 } else { 1.0 }),
                abs_scale
                    .z
                    .copysign(if transform.scale.z < 0.0 { -1.0 } else { 1.0 }),
            );
            if moved_center {
                next.translation = drag.parent_affine.inverse().transform_point3(resized.center);
            }
            VolumeSnapshot::Decal { transform: next }
        }
        VolumeSnapshot::AudioZone { zone, transform } => {
            let mut next = zone.clone();
            next.shape = ReverbZoneShape::Box {
                half_extents: resized.half_extents.max(Vec3::splat(min_half)),
            };
            VolumeSnapshot::AudioZone {
                zone: next,
                transform: moved_transform(*transform),
            }
        }
        VolumeSnapshot::ExposureZone { zone, transform } => {
            let mut next = *zone;
            let local_half = (resized.half_extents / drag.world_scale).max(Vec3::splat(min_half));
            next.shape = ExposureZoneShape::Box {
                half_extents: local_half.to_array(),
            };
            VolumeSnapshot::ExposureZone {
                zone: next,
                transform: moved_transform(*transform),
            }
        }
    }
}

/// Moves the active volume face grip to `point`, previewing live on the entity. When `symmetric`
/// is `false`, only the dragged face moves; when `true`, both sides resize symmetrically about the
/// initial center. Returns whether the volume changed.
pub fn update_drag(world: &mut World, point: Vec3, symmetric: bool) -> bool {
    let Some(drag) = world
        .get_resource::<VolumeHandleDrag>()
        .and_then(|d| d.drag.clone())
    else {
        return false;
    };
    let Some(resized) = resize_box_face(
        drag.initial_frame,
        drag.face,
        point,
        symmetric,
        drag.kind.min_half_extent(),
    ) else {
        return false;
    };
    let Some(current) = VolumeSnapshot::read(world, drag.entity, drag.kind) else {
        return false;
    };
    let next = snapshot_from_resized(&drag, resized);
    if next == current {
        return false;
    }
    next.write(world, drag.entity);
    true
}

/// Ends the active drag: pushes one [`SetVolumeBox`] onto [`UndoStack`] when the volume ended
/// different from where it started. Returns whether an undo entry was pushed.
pub fn end_drag(world: &mut World) -> bool {
    let Some(drag) = world
        .get_resource_mut::<VolumeHandleDrag>()
        .and_then(|mut state| state.drag.take())
    else {
        return false;
    };
    let Some(new) = VolumeSnapshot::read(world, drag.entity, drag.kind) else {
        return false;
    };
    if new == drag.initial_snapshot {
        return false;
    }
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(SetVolumeBox {
            entity: drag.entity.to_bits(),
            old: drag.initial_snapshot,
            new,
        }));
    true
}

/// Draws the primary selection's volume box grips over `rect` and drives their drags through
/// [`draw_box_handles`]. Returns whether the grips own the pointer this frame.
pub fn viewport_input(
    ui: &mut egui::Ui,
    world: &mut World,
    view: &ViewCamera,
    rect: egui::Rect,
    pane: usize,
) -> bool {
    let _span = tracing::info_span!(target: "regia_editor", "volume_handles").entered();
    let primary = world.get_resource::<Selection>().and_then(Selection::primary);
    let dragged = world
        .get_resource::<VolumeHandleDrag>()
        .and_then(|state| state.drag.as_ref().map(|d| d.entity));
    if dragged.is_some_and(|e| Some(e) != primary || !handles_show(world, e)) {
        end_drag(world);
    }
    let Some(entity) = primary else {
        return false;
    };
    if !handles_show(world, entity) {
        return false;
    }
    let Some((kind, frame)) = detect_volume(world, entity, None) else {
        return false;
    };
    let color = kind.outline_color(world);
    let id = ui.id().with(("volume-handles", entity.to_bits(), pane));
    let Some((face, event, symmetric)) = draw_box_handles(ui, view, rect, id, frame, color) else {
        return false;
    };
    match event.phase {
        DragPhase::Hover => {}
        DragPhase::Begin => {
            begin_drag(world, entity, kind, face);
        }
        DragPhase::Drag => {
            update_drag(world, event.position, symmetric);
        }
        DragPhase::End => {
            update_drag(world, event.position, symmetric);
            end_drag(world);
        }
    }
    true
}

/// The primary selected volume's box outline and face grips as overlay shapes for viewport
/// captures (`overlays::paint_capture_overlays_for`). Empty unless [`handles_show`] holds.
#[must_use]
pub fn volume_grip_shapes(world: &World, view: &ViewCamera, size: Vec2) -> Vec<OverlayShape> {
    let mut out = Vec::new();
    let Some(entity) = world.get_resource::<Selection>().and_then(Selection::primary) else {
        return out;
    };
    if !handles_show(world, entity) {
        return out;
    }
    let Some((kind, frame)) = detect_volume(world, entity, None) else {
        return out;
    };
    let box_color = kind.outline_color(world);
    let grip_color = crate::theme::tokens(world).overlay.gizmo_ring;
    for (a, b) in box_outline_segments(frame) {
        crate::overlays::push_line(&mut out, view, size, a, b, box_color);
    }
    for grip in box_face_handles(frame) {
        let Handle::Arrow { origin, dir } = grip.handle else {
            continue;
        };
        crate::overlays::push_line(&mut out, view, size, origin, origin + dir, grip_color);
        if let Some(tip) = view.project(origin + dir, size) {
            for radius in [1.0, 2.0, 3.0, 4.0] {
                out.push(OverlayShape::Circle {
                    center: tip,
                    radius,
                    color: grip_color,
                });
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------------------------

fn refused(reason: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, hint)
}

fn parse_kind_filter(params: &Value) -> Result<Option<VolumeKind>, RpcError> {
    let Some(raw) = params.get("kind").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = raw
        .as_str()
        .ok_or_else(|| RpcError::invalid_params("`kind` must be a volume kind string"))?;
    VolumeKind::parse(text).map(Some).ok_or_else(|| {
        refused(
            "volume_kind_unknown",
            format!("unknown volume kind {text:?}"),
            "use one of: trigger_volume, collider, reflection_capture, post_volume, fog_volume, decal, audio_zone, exposure_zone",
        )
    })
}

fn volume_entity(
    world: &World,
    params: &Value,
    filter: Option<VolumeKind>,
) -> Result<(Entity, VolumeKind, BoxFrame), RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let Some((kind, frame)) = detect_volume(world, entity, filter) else {
        return Err(refused(
            "volume_missing",
            "the entity has no supported box volume component",
            "name an entity with a box Collider, LocalCapture, PostVolume, FogVolumeComponent, StaticDecal, AudioReverbZone, or ExposureZone",
        ));
    };
    Ok((entity, kind, frame))
}

/// `editor.volume_handles`.
fn volume_handles_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(on) = params.get("enabled").and_then(Value::as_bool) {
        world
            .get_resource_or_insert_with(ColliderHandleTool::default)
            .enabled = on;
    }
    let enabled = world
        .get_resource::<ColliderHandleTool>()
        .is_some_and(|tool| tool.enabled);
    let filter = parse_kind_filter(params)?;
    if params.get("entity").is_none_or(Value::is_null) {
        return Ok(json!({ "enabled": enabled }));
    }
    let (entity, kind, frame) = volume_entity(world, params, filter)?;
    let handles: Vec<Value> = box_face_handles(frame)
        .iter()
        .map(|grip| json!({ "name": grip.face.name(), "position": grip.handle.anchor().to_array() }))
        .collect();
    let shown =
        enabled && world.get::<FeedOwned>(entity).is_none() && !crate::visibility::is_hidden(world, entity);
    Ok(json!({
        "enabled": enabled,
        "entity": entity.to_bits(),
        "shown": shown,
        "kind": kind.name(),
        "center": frame.center.to_array(),
        "rotation": frame.rotation.to_array(),
        "half_extents": frame.half_extents.to_array(),
        "handles": handles,
    }))
}

/// `editor.volume_handle_drag`.
fn volume_handle_drag_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let filter = parse_kind_filter(params)?;
    let (entity, kind, frame) = volume_entity(world, params, filter)?;
    if world.get::<FeedOwned>(entity).is_some() {
        return Err(refused(
            "volume_feed_owned",
            "the DCC feed owns this entity",
            "edit it in the DCC tool",
        ));
    }
    let name = params
        .get("handle")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`handle` (extent_x+ .. extent_z-) is required"))?;
    let face = BoxFace::parse(name).ok_or_else(|| {
        refused(
            "volume_handle_unknown",
            format!("no box face handle named {name:?}"),
            "use one of: extent_x+, extent_x-, extent_y+, extent_y-, extent_z+, extent_z-",
        )
    })?;
    let to = crate::handles::vec3_param(params, "to")?;
    if !to.is_finite() {
        return Err(RpcError::invalid_params("`to` must be finite"));
    }
    let symmetric = params.get("symmetric").and_then(Value::as_bool).unwrap_or(false);
    let steps = params
        .get("steps")
        .and_then(Value::as_u64)
        .map_or(4, |s| s.clamp(1, 240)) as u32;
    let start = box_face_handles(frame)
        .into_iter()
        .find(|g| g.face == face)
        .map_or(to, |g| g.handle.anchor());

    begin_drag(world, entity, kind, face);
    for step in 1..=steps {
        update_drag(world, start.lerp(to, step as f32 / steps as f32), symmetric);
    }
    let changed = end_drag(world);
    let after = box_frame_for(world, entity, kind).unwrap_or(frame);
    Ok(json!({
        "entity": entity.to_bits(),
        "kind": kind.name(),
        "symmetric": symmetric,
        "changed": changed,
        "center": after.center.to_array(),
        "half_extents": after.half_extents.to_array(),
    }))
}

/// The volume box-handle agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.volume_handles",
                tool: "volume_handles",
                description: "Lists a volume entity's six box face handles (extent_x+ .. extent_z-) with their world positions for post volumes, fog volumes, reflection captures, decals, triggers, box colliders, audio reverb zones, and exposure zones, and reads or sets the viewport's handle tool. Refusals: volume_missing, volume_kind_unknown.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: false,
                        description: "Entity with a box volume component. Omitted: only the tool state.",
                    },
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: false,
                        description: "Turn the viewport's handle tool on or off.",
                    },
                    ParamSchema {
                        name: "kind",
                        kind: "string",
                        required: false,
                        description: "Optional volume kind filter (trigger_volume, collider, reflection_capture, post_volume, fog_volume, decal, audio_zone, exposure_zone).",
                    },
                ],
                result: "{ enabled, entity?, shown?, kind?, center?, rotation?, half_extents?, handles?: [{ name, position }] }",
                mutating: false,
                permission: Permission::Read,
            },
            volume_handles_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.volume_handle_drag",
                tool: "volume_handle_drag",
                description: "Drags a volume box face handle to a world point through the shared box-handle helper: resizes one side by default (pinning the opposite face and shifting the center), or both sides symmetrically when symmetric is true (Alt in the viewport); the whole drag is one undo step. Refusals: volume_missing, volume_kind_unknown, volume_handle_unknown, volume_feed_owned.",
                params: &[
                    ParamSchema {
                        name: "entity",
                        kind: "number",
                        required: true,
                        description: "Entity with a box volume component.",
                    },
                    ParamSchema {
                        name: "handle",
                        kind: "string",
                        required: true,
                        description: "Face handle name: extent_x+, extent_x-, extent_y+, extent_y-, extent_z+, extent_z-.",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "array",
                        required: true,
                        description: "[x, y, z] world point the face handle ends on.",
                    },
                    ParamSchema {
                        name: "symmetric",
                        kind: "boolean",
                        required: false,
                        description: "Resize both sides symmetrically about the initial center (default false = one side).",
                    },
                    ParamSchema {
                        name: "steps",
                        kind: "number",
                        required: false,
                        description: "Intermediate positions of the drag (default 4, cap 240).",
                    },
                    ParamSchema {
                        name: "kind",
                        kind: "string",
                        required: false,
                        description: "Optional volume kind filter when an entity carries multiple volume components.",
                    },
                ],
                result: "{ entity, kind, symmetric, changed, center, half_extents }",
                mutating: true,
                permission: Permission::EditScene,
            },
            volume_handle_drag_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_face_names_round_trip() {
        for face in BoxFace::ALL {
            assert_eq!(BoxFace::parse(face.name()), Some(face));
        }
        for bad in ["", "extent_w+", "extent_x", "EXTENT_X+", "margin_x+"] {
            assert_eq!(BoxFace::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn resize_box_face_one_sided_pins_opposite_face_and_clamps() {
        let initial = BoxFrame {
            center: Vec3::new(1.0, 2.0, 3.0),
            rotation: Quat::IDENTITY,
            half_extents: Vec3::new(1.0, 1.0, 1.0),
        };
        let pos_x = BoxFace {
            axis: 0,
            positive: true,
        };
        // Drag +X face from x = 2 to x = 4: -X stays at x = 0, center moves to x = 2, half_x = 2.
        let grown = resize_box_face(initial, pos_x, Vec3::new(4.0, 2.0, 3.0), false, 0.01).expect("grown");
        assert!(grown.center.abs_diff_eq(Vec3::new(2.0, 2.0, 3.0), 1e-5));
        assert!(grown.half_extents.abs_diff_eq(Vec3::new(2.0, 1.0, 1.0), 1e-5));

        // Drag +X face past -X (to x = -5): clamps to 2 * min_half with -X still pinned at x = 0.
        let clamped =
            resize_box_face(initial, pos_x, Vec3::new(-5.0, 2.0, 3.0), false, 0.01).expect("clamped");
        assert!((clamped.half_extents.x - 0.01).abs() < 1e-6);
        assert!(((clamped.center.x - clamped.half_extents.x) - 0.0).abs() < 1e-5);

        // Symmetric resize keeps center fixed and sets half_x = 4 - 1 = 3.
        let sym = resize_box_face(initial, pos_x, Vec3::new(4.0, 2.0, 3.0), true, 0.01).expect("sym");
        assert!(sym.center.abs_diff_eq(initial.center, 1e-5));
        assert!(sym.half_extents.abs_diff_eq(Vec3::new(3.0, 1.0, 1.0), 1e-5));
    }

    #[test]
    fn resize_box_face_respects_rotation() {
        // Turned 90 degrees about Y: local +X is world -Z.
        let initial = BoxFrame {
            center: Vec3::ZERO,
            rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
            half_extents: Vec3::ONE,
        };
        let pos_x = BoxFace {
            axis: 0,
            positive: true,
        };
        // Drag local +X face (world -Z) from z = -1 to z = -3.
        let one_side =
            resize_box_face(initial, pos_x, Vec3::new(0.0, 0.0, -3.0), false, 0.01).expect("rotated");
        assert!(one_side.center.abs_diff_eq(Vec3::new(0.0, 0.0, -1.0), 1e-4));
        assert!(one_side.half_extents.abs_diff_eq(Vec3::new(2.0, 1.0, 1.0), 1e-4));
        assert_eq!(resize_box_face(initial, pos_x, Vec3::NAN, false, 0.01), None);
    }

    #[test]
    fn schema_descriptions_have_no_whitespace_runs() {
        for (schema, _) in methods() {
            assert!(!schema.description.contains("  ") && !schema.description.contains('\n'));
            for p in schema.params {
                assert!(!p.description.contains("  ") && !p.description.contains('\n'));
            }
        }
    }
}
