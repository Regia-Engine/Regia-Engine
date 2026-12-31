// SPDX-License-Identifier: MPL-2.0
//! Per-object limit on motion blur.
//!
//! [`ObjectMotionBlur`] on an entity scales how much that entity and its descendants blur while
//! the camera's motion blur keeps blurring everything else: a hero vehicle stays sharp against a
//! streaking road, and its wheels can keep the blur of their own spin.
//!
//! The velocity target keeps the object's true motion, because the temporal resolve, the
//! upscalers and frame generation reproject with it. An object with a limit is only tagged there:
//! its velocity alpha is `1 + code` instead of 1, and `motion_blur.wgsl` looks the code up in a
//! small table (`ObjectBlurTable`) and scales the motion it blurs along. Objects without a
//! limit write alpha 1, and a frame without any limit samples exactly as before.
//!
//! Extraction: [`extract_object_motion_blur`] (a `Render` system after [`crate::extract_frame`])
//! fills [`crate::ExtractedFrame::object_blur`]. A host that renders an
//! [`crate::ExtractedFrame`] itself passes [`ExtractedObjectBlur::keys`] to
//! [`crate::FrameRenderer::set_object_motion_blur`] every frame (an empty list clears them).

use std::collections::HashMap;

use regia_app::prelude::*;
use regia_core::glam::{Affine3A, DMat4, DQuat, Mat4};
use regia_scene::GlobalTransform;

use crate::runtime::ExtractedFrame;

/// Most distinct limits one frame draws with ([`ObjectBlurTable`]). `MAX_OBJECT_BLURS` in
/// `shaders/motion_blur.wgsl`.
pub(crate) const MAX_OBJECT_BLURS: usize = 128;
/// Deepest hierarchy a limit is inherited through (a malformed hierarchy must end).
const MAX_DEPTH: u16 = 256;
/// `1 - |dot|` of two rotations below which the object did not spin (about 0.001 degrees).
const STILL_SPIN: f64 = 1.0e-10;

/// Which part of an object's motion on screen [`ObjectMotionBlur::scale`] applies to.
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
#[reflect(Default, Clone)]
#[type_path = "regia_render::object_motion_blur"]
pub enum MotionBlurScope {
    /// All of it, the camera's part included: at scale 0 the object is sharp whatever moves.
    #[default]
    WholeMotion,
    /// Only what the object moves by itself. The blur a camera move puts on it stays, as if the
    /// object stood still in the world.
    OwnMotion,
}

/// Limits the motion blur of one entity and its descendants.
///
/// The component applies to every mesh below the entity (`ChildOf`) down to the next entity with
/// a component of its own; [`ObjectMotionBlur::default`] there restores full blur. It changes
/// pixels only where the view has motion blur ([`crate::PhysicalCamera`]). Alpha-blended meshes
/// write no motion, so they blur with what is behind them.
///
/// # Example
///
/// ```
/// use regia_render::{MotionBlurScope, ObjectMotionBlur};
///
/// // A hero car that stays sharp, and its wheels, which keep the blur of their own spin.
/// let body = ObjectMotionBlur::sharp();
/// let wheel = ObjectMotionBlur { keep_spin: 1.0, ..body };
/// assert_eq!(body.scale, 0.0);
/// assert_eq!(body.scope, MotionBlurScope::WholeMotion);
/// assert!(!wheel.is_identity());
/// assert!(ObjectMotionBlur::default().is_identity());
/// ```
///
/// Saved in scene files as the reflected component
/// `regia_render::object_motion_blur::ObjectMotionBlur`.
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component, Default, Clone)]
#[type_path = "regia_render::object_motion_blur"]
pub struct ObjectMotionBlur {
    /// How much of the motion in [`Self::scope`] blurs, 0 (sharp) to 1 (as without the
    /// component). Values outside are clamped; a non-finite one reads as 1.
    #[reflect(@regia_ecs::attrs::Range(0.0..=1.0))]
    pub scale: f32,
    /// What [`Self::scale`] applies to.
    pub scope: MotionBlurScope,
    /// How much the entity's own spin (the change of its rotation relative to its parent) blurs,
    /// 0 to 1, when that is more than [`Self::scale`]: a wheel or rotor at scale 0 with
    /// `keep_spin: 1.0` loses the blur of the body's travel and keeps the blur of its turning.
    /// Values outside are clamped; a non-finite one reads as 0.
    #[reflect(@regia_ecs::attrs::Range(0.0..=1.0))]
    pub keep_spin: f32,
}

impl Default for ObjectMotionBlur {
    fn default() -> Self {
        Self {
            scale: 1.0,
            scope: MotionBlurScope::WholeMotion,
            keep_spin: 0.0,
        }
    }
}

impl ObjectMotionBlur {
    /// No motion blur at all on the entity.
    #[must_use]
    pub fn sharp() -> Self {
        Self {
            scale: 0.0,
            ..Self::default()
        }
    }

    /// Whether this changes nothing (it still stops inheritance from a parent).
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.sanitized().scale >= 1.0
    }

    /// The values the renderer uses: clamped to 0–1, non-finite ones at their defaults.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let unit = |v: f32, otherwise: f32| {
            if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                otherwise
            }
        };
        Self {
            scale: unit(self.scale, 1.0),
            scope: self.scope,
            keep_spin: unit(self.keep_spin, 0.0),
        }
    }
}

/// One object's motion blur limit as the renderer takes it
/// ([`crate::FrameRenderer::set_object_motion_blur`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjectBlur {
    /// The component's values.
    pub limit: ObjectMotionBlur,
    /// Column-major world matrix that takes a point of the object back to where it was before
    /// this frame's spin. `None` when the object did not spin or its spin is not kept.
    pub spin: Option<[[f32; 4]; 4]>,
}

impl From<ObjectMotionBlur> for ObjectBlur {
    fn from(limit: ObjectMotionBlur) -> Self {
        Self { limit, spin: None }
    }
}

/// This frame's motion blur limits, filled by [`extract_object_motion_blur`].
#[derive(Debug, Clone, Default)]
pub struct ExtractedObjectBlur {
    /// `(object key, limit)` ([`crate::FrameMesh::object_key`]) of every extracted mesh that
    /// draws with one.
    pub keys: Vec<(u64, ObjectBlur)>,
    /// Every entity under a limit, meshes or not.
    reach: HashMap<Entity, ObjectBlur>,
    /// Rotation relative to the parent of each entity that keeps its spin, as last extracted.
    spins: HashMap<Entity, DQuat>,
}

impl ExtractedObjectBlur {
    /// Adds the meshes whose entity is under no limit itself but stands for one that is:
    /// `owner_of` names the entity a mesh's entity stands for (the editor draws a model through
    /// hidden part entities).
    pub fn inherit(&mut self, meshes: &[crate::ExtractedMesh], owner_of: impl Fn(Entity) -> Option<Entity>) {
        if self.reach.is_empty() {
            return;
        }
        for mesh in meshes {
            if self.reach.contains_key(&mesh.entity) {
                continue;
            }
            if let Some(blur) = owner_of(mesh.entity).and_then(|owner| self.reach.get(&owner)) {
                self.keys.push((object_key(mesh), *blur));
            }
        }
    }
}

/// The object key [`ExtractedFrame::frame_scene`] gives an extracted mesh.
fn object_key(mesh: &crate::ExtractedMesh) -> u64 {
    mesh.entity.to_bits() ^ mesh.object_key_xor
}

/// `transform`'s rotation relative to `parent` and its pivot frame (`parent` with the origin at
/// the entity), `None` when either is degenerate.
fn local_spin(parent: Affine3A, transform: Affine3A) -> Option<(DQuat, DMat4)> {
    let parent = Mat4::from(parent).as_dmat4();
    let local = parent.inverse() * Mat4::from(transform).as_dmat4();
    if !local.is_finite() {
        return None;
    }
    let (_, rotation, translation) = local.to_scale_rotation_translation();
    rotation
        .is_finite()
        .then(|| (rotation, parent * DMat4::from_translation(translation)))
}

/// The world matrix that undoes the turn from `prev` to `now` about the pivot `frame`; `None`
/// when there was none.
fn unspin(frame: DMat4, prev: DQuat, now: DQuat) -> Option<[[f32; 4]; 4]> {
    if 1.0 - prev.dot(now).abs() < STILL_SPIN {
        return None;
    }
    let undo = frame * DMat4::from_quat(prev * now.inverse()) * frame.inverse();
    let undo = undo.as_mat4();
    undo.is_finite().then(|| undo.to_cols_array_2d())
}

/// `Render`: fills [`ExtractedFrame::object_blur`] for the frame [`crate::extract_frame`] just
/// extracted. Walks only the hierarchies below a limit; without a component it does nothing.
pub fn extract_object_motion_blur(
    mut extracted: ResMut<ExtractedFrame>,
    limits: Query<(Entity, &ObjectMotionBlur)>,
    children: Query<&Children>,
    parents: Query<&ChildOf>,
    transforms: Query<&GlobalTransform>,
) {
    let extracted = &mut *extracted;
    let blur = &mut extracted.object_blur;
    blur.keys.clear();
    blur.reach.clear();
    if limits.is_empty() {
        blur.spins.clear();
        return;
    }
    let _span = tracing::info_span!("extract_object_motion_blur").entered();
    let last = std::mem::take(&mut blur.spins);
    let mut stack: Vec<(Entity, u16)> = Vec::new();
    for (owner, limit) in &limits {
        let limit = limit.sanitized();
        if limit.is_identity() {
            continue;
        }
        let mut spin = None;
        if limit.keep_spin > limit.scale
            && let Ok(transform) = transforms.get(owner)
        {
            let parent = parents
                .get(owner)
                .ok()
                .and_then(|child_of| transforms.get(child_of.parent()).ok())
                .map_or(Affine3A::IDENTITY, |parent| parent.0);
            if let Some((now, frame)) = local_spin(parent, transform.0) {
                blur.spins.insert(owner, now);
                spin = last.get(&owner).and_then(|prev| unspin(frame, *prev, now));
            }
        }
        let resolved = ObjectBlur { limit, spin };
        stack.push((owner, 0));
        while let Some((entity, depth)) = stack.pop() {
            if depth > MAX_DEPTH
                || (entity != owner && limits.contains(entity))
                || blur.reach.insert(entity, resolved).is_some()
            {
                continue;
            }
            if let Ok(list) = children.get(entity) {
                stack.extend(list.iter().map(|child| (child, depth + 1)));
            }
        }
    }
    if blur.reach.is_empty() {
        return;
    }
    for mesh in &extracted.meshes {
        if let Some(resolved) = blur.reach.get(&mesh.entity) {
            blur.keys.push((object_key(mesh), *resolved));
        }
    }
}

/// One row of the shader's table (`ObjectBlurEntry`).
#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ObjectBlurEntry {
    /// [`ObjectBlur::spin`]; zero without one.
    spin: [[f32; 4]; 4],
    /// Scale, 1 for [`MotionBlurScope::OwnMotion`], blur weight of the spin, 1 with a spin.
    params: [f32; 4],
}

impl ObjectBlurEntry {
    fn new(blur: &ObjectBlur) -> Self {
        let limit = blur.limit.sanitized();
        let spin = blur
            .spin
            .filter(|m| limit.keep_spin > limit.scale && m.as_flattened().iter().all(|v| v.is_finite()));
        Self {
            spin: spin.unwrap_or_default(),
            params: [
                limit.scale,
                f32::from(u8::from(limit.scope == MotionBlurScope::OwnMotion)),
                if spin.is_some() { limit.keep_spin } else { 0.0 },
                f32::from(u8::from(spin.is_some())),
            ],
        }
    }

    /// The same limit without the kept spin.
    fn without_spin(self) -> Self {
        Self {
            spin: [[0.0; 4]; 4],
            params: [self.params[0], self.params[1], 0.0, 0.0],
        }
    }

    /// The same scale on the whole motion, without the kept spin.
    fn whole(self) -> Self {
        Self {
            spin: [[0.0; 4]; 4],
            params: [self.params[0], 0.0, 0.0, 0.0],
        }
    }
}

/// The frame's limits as the passes use them: a code per object key, and the row of each code.
///
/// Code `c` names row `c - 1`, and the velocity alpha of a tagged object is `1 + c`: every
/// integer up to 2048 is exact in the target's 16-bit float, and every other reader of that
/// alpha only asks whether it is above 0.5. Objects with equal limits share a row.
#[derive(Default)]
pub(crate) struct ObjectBlurTable {
    codes: HashMap<u64, u32>,
    rows: Vec<ObjectBlurEntry>,
    index: HashMap<[u32; 20], u32>,
    warned_full: bool,
}

impl ObjectBlurTable {
    /// Replaces the table. Past [`MAX_OBJECT_BLURS`] distinct rows an object gives up its kept
    /// spin (the row without it is shared), and with no such row it blurs in full.
    pub(crate) fn set(&mut self, blurs: impl IntoIterator<Item = (u64, ObjectBlur)>) {
        self.codes.clear();
        self.rows.clear();
        self.index.clear();
        for (key, blur) in blurs {
            if blur.limit.is_identity() {
                continue;
            }
            let row = ObjectBlurEntry::new(&blur);
            let code = self.intern(row).or_else(|| self.intern(row.without_spin()));
            if let Some(code) = code {
                self.codes.insert(key, code);
            }
        }
    }

    fn intern(&mut self, row: ObjectBlurEntry) -> Option<u32> {
        let bits: [u32; 20] = bytemuck::cast(row);
        if let Some(code) = self.index.get(&bits) {
            return Some(*code);
        }
        if self.rows.len() >= MAX_OBJECT_BLURS {
            if !self.warned_full {
                self.warned_full = true;
                tracing::warn!(
                    "more than {MAX_OBJECT_BLURS} distinct motion blur limits in one frame: the rest blur in full"
                );
            }
            return None;
        }
        self.rows.push(row);
        let code = self.rows.len() as u32;
        self.index.insert(bits, code);
        Some(code)
    }

    /// The object's code, 0 without a limit.
    #[inline]
    pub(crate) fn code(&self, object_key: u64) -> u32 {
        if self.codes.is_empty() {
            return 0;
        }
        self.codes.get(&object_key).copied().unwrap_or(0)
    }

    /// The code that applies the object's scale to its whole motion, 0 without a limit. For a
    /// draw whose pixels do not lie at the scene's depth (a view model): the shader cannot find
    /// their world position, so it cannot split their motion.
    pub(crate) fn whole_code(&mut self, object_key: u64) -> u32 {
        let code = self.code(object_key);
        match self.rows.get((code as usize).wrapping_sub(1)).copied() {
            Some(row) => self.intern(row.whole()).unwrap_or(0),
            None => 0,
        }
    }

    /// Tagged objects.
    pub(crate) fn len(&self) -> usize {
        self.codes.len()
    }

    /// Whether no object has a limit.
    pub(crate) fn is_empty(&self) -> bool {
        self.codes.is_empty()
    }

    /// The table's rows, code 1 first.
    pub(crate) fn rows(&self) -> &[ObjectBlurEntry] {
        &self.rows
    }
}

/// The table's uniform (`ObjectBlurTable` in `shaders/motion_blur.wgsl`).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ObjectBlurUniform {
    /// The frame's matrices and row count.
    pub(crate) head: ObjectBlurHead,
    /// Rows, the first [`ObjectBlurHead::count`] in use.
    pub(crate) entries: [ObjectBlurEntry; MAX_OBJECT_BLURS],
}

/// What the shader needs to split an object's motion into the camera's part and its own.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ObjectBlurHead {
    /// Inverse of the jittered view-projection the depth was written with.
    pub(crate) inv_view_proj: [[f32; 4]; 4],
    /// This frame's view-projection without jitter.
    pub(crate) unjittered: [[f32; 4]; 4],
    /// Last frame's view-projection without jitter.
    pub(crate) prev_view_proj: [[f32; 4]; 4],
    /// Rows in use, then padding.
    pub(crate) count: [u32; 4],
}

/// The frame's head and the rows it counts, as the lens pass takes them.
pub(crate) type ObjectBlurRows<'a> = (&'a ObjectBlurHead, &'a [ObjectBlurEntry]);

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "motion_blur.wgsl",
            "ObjectBlurEntry",
            ObjectBlurEntry { spin, params }
        ),
        crate::contract_row!(
            "motion_blur.wgsl",
            "ObjectBlurTable",
            ObjectBlurUniform {
                inv_view_proj => head.inv_view_proj,
                unjittered => head.unjittered,
                prev_view_proj => head.prev_view_proj,
                count => head.count,
                entries
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use regia_core::glam::{Quat, Vec3};
    use regia_ecs::ecs::system::RunSystemOnce;

    use super::*;

    fn spinning_wheel() -> ObjectMotionBlur {
        ObjectMotionBlur {
            keep_spin: 1.0,
            ..ObjectMotionBlur::sharp()
        }
    }

    fn world() -> World {
        let mut world = World::new();
        world.init_resource::<ExtractedFrame>();
        world
    }

    fn renderer() -> crate::MeshRenderer {
        let (vertices, indices) = crate::box_mesh([0.5; 3]);
        crate::MeshRenderer::new(
            Arc::new(crate::CpuMesh { vertices, indices }),
            Arc::new(crate::CpuMaterial::default()),
        )
    }

    fn at(rotation: Quat, translation: Vec3) -> GlobalTransform {
        GlobalTransform(Affine3A::from_rotation_translation(rotation, translation))
    }

    fn extract(world: &mut World) -> HashMap<u64, ObjectBlur> {
        world.run_system_once(crate::extract_frame).expect("extract");
        world.run_system_once(extract_object_motion_blur).expect("limits");
        world
            .resource::<ExtractedFrame>()
            .object_blur
            .keys
            .iter()
            .copied()
            .collect()
    }

    #[test]
    fn default_is_identity_and_bad_values_are_harmless() {
        assert!(ObjectMotionBlur::default().is_identity());
        let bad = ObjectMotionBlur {
            scale: f32::NAN,
            keep_spin: f32::INFINITY,
            ..ObjectMotionBlur::default()
        };
        assert_eq!(bad.sanitized(), ObjectMotionBlur::default());
        let wild = ObjectMotionBlur {
            scale: -3.0,
            keep_spin: 9.0,
            ..ObjectMotionBlur::default()
        };
        assert_eq!(wild.sanitized(), spinning_wheel());
        let mut table = ObjectBlurTable::default();
        table.set([(1, bad.into()), (2, ObjectMotionBlur::default().into())]);
        assert!(table.is_empty(), "an identity limit tags nothing");
    }

    #[test]
    fn limits_inherit_until_another_component() {
        let mut world = world();
        let root = world
            .spawn((ObjectMotionBlur::sharp(), at(Quat::IDENTITY, Vec3::ZERO)))
            .id();
        let part = world
            .spawn((ChildOf(root), renderer(), at(Quat::IDENTITY, Vec3::X)))
            .id();
        let full = world
            .spawn((
                ChildOf(root),
                ObjectMotionBlur::default(),
                renderer(),
                at(Quat::IDENTITY, Vec3::Y),
            ))
            .id();
        let below = world
            .spawn((ChildOf(full), renderer(), at(Quat::IDENTITY, Vec3::Y)))
            .id();
        let loose = world.spawn((renderer(), at(Quat::IDENTITY, Vec3::Z))).id();
        let keys = extract(&mut world);
        assert_eq!(
            keys.get(&part.to_bits()),
            Some(&ObjectBlur::from(ObjectMotionBlur::sharp()))
        );
        assert_eq!(keys.len(), 1, "{full} {below} {loose} blur in full");
        world.entity_mut(root).remove::<ObjectMotionBlur>();
        assert!(extract(&mut world).is_empty());
    }

    #[test]
    fn a_hidden_part_takes_its_owners_limit() {
        let mut world = world();
        let owner = world
            .spawn((ObjectMotionBlur::sharp(), at(Quat::IDENTITY, Vec3::ZERO)))
            .id();
        let part = world.spawn((renderer(), at(Quat::IDENTITY, Vec3::ZERO))).id();
        assert!(extract(&mut world).is_empty());
        let mut frame = world.resource_mut::<ExtractedFrame>();
        let ExtractedFrame {
            object_blur, meshes, ..
        } = &mut *frame;
        object_blur.inherit(meshes, |entity| (entity == part).then_some(owner));
        assert_eq!(object_blur.keys.len(), 1);
        assert_eq!(object_blur.keys[0].0, part.to_bits());
    }

    /// The spin matrix takes a point of the wheel back by the turn alone, about the hub, and not
    /// by the body's travel.
    #[test]
    fn spin_is_the_turn_about_the_hub_without_the_travel() {
        let mut world = world();
        let hub = Vec3::new(1.0, 0.5, 0.0);
        let body = world.spawn(at(Quat::IDENTITY, Vec3::ZERO)).id();
        let wheel = world
            .spawn((
                ChildOf(body),
                spinning_wheel(),
                renderer(),
                at(Quat::IDENTITY, hub),
            ))
            .id();
        let first = extract(&mut world);
        assert_eq!(first[&wheel.to_bits()].spin, None, "no last frame");

        // The body turned and moved, and the wheel turned about its axle by 0.4 rad.
        let turn = Quat::from_rotation_z(0.4);
        let body_now =
            Affine3A::from_rotation_translation(Quat::from_rotation_y(0.3), Vec3::new(9.0, 0.0, 2.0));
        world.entity_mut(body).insert(GlobalTransform(body_now));
        let wheel_now = body_now * Affine3A::from_rotation_translation(turn, hub);
        world.entity_mut(wheel).insert(GlobalTransform(wheel_now));
        let spin = extract(&mut world)[&wheel.to_bits()].spin.expect("it turned");
        let spin = Mat4::from_cols_array_2d(&spin);
        let rim = Vec3::new(0.0, 0.7, 0.1);
        let expected = (body_now * Affine3A::from_translation(hub)).transform_point3(rim);
        let got = spin.transform_point3(wheel_now.transform_point3(rim));
        assert!((got - expected).length() < 1.0e-4, "{got} {expected}");

        // The body moves on and the wheel stands still on it: no spin.
        let body_next = Affine3A::from_translation(Vec3::new(20.0, 0.0, 2.0)) * body_now;
        world.entity_mut(body).insert(GlobalTransform(body_next));
        world.entity_mut(wheel).insert(GlobalTransform(
            body_next * Affine3A::from_rotation_translation(turn, hub),
        ));
        assert_eq!(extract(&mut world)[&wheel.to_bits()].spin, None);
    }

    #[test]
    fn equal_limits_share_a_row_and_the_table_is_bounded() {
        let sharp = ObjectBlur::from(ObjectMotionBlur::sharp());
        let mut table = ObjectBlurTable::default();
        table.set((0..500u64).map(|key| (key, sharp)));
        assert_eq!((table.len(), table.rows().len()), (500, 1));
        assert_eq!(table.code(7), 1);
        assert_eq!(table.code(999), 0);

        // A row per spinning wheel: past the cap they share the row without spin.
        let spinning = |key: u64| {
            let mut spin = Mat4::IDENTITY.to_cols_array_2d();
            spin[3][0] = key as f32 + 1.0;
            let blur = ObjectBlur {
                limit: spinning_wheel(),
                spin: Some(spin),
            };
            (key, blur)
        };
        table.set(std::iter::once((1000, sharp)).chain((0..500).map(spinning)));
        assert_eq!(table.rows().len(), MAX_OBJECT_BLURS);
        assert_eq!(table.code(499), table.code(1000), "sharp, without its spin");
        assert_ne!(table.code(0), table.code(1));
    }

    #[test]
    fn a_view_model_code_scales_the_whole_motion() {
        let own = ObjectMotionBlur {
            scale: 0.25,
            scope: MotionBlurScope::OwnMotion,
            keep_spin: 0.0,
        };
        let mut table = ObjectBlurTable::default();
        table.set([(5, own.into())]);
        assert_eq!(table.whole_code(6), 0);
        let code = table.whole_code(5);
        assert_eq!(code, 2);
        assert_eq!(table.rows()[1].params, [0.25, 0.0, 0.0, 0.0]);
        assert_eq!(table.whole_code(5), code, "asked again, the same row");
    }

    #[test]
    fn the_shader_mirrors_the_table() {
        let source = include_str!("../shaders/motion_blur.wgsl");
        assert!(source.contains(&format!("const MAX_OBJECT_BLURS: u32 = {MAX_OBJECT_BLURS}u;")));
        // Uniform buffers of 16 KiB are the least every backend binds.
        const { assert!(std::mem::size_of::<ObjectBlurUniform>() <= 16 * 1024) };
        assert_eq!(std::mem::size_of::<ObjectBlurEntry>(), 80);
        assert_eq!(std::mem::size_of::<ObjectBlurHead>(), 208);
    }
}
