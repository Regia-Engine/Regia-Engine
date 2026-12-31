// SPDX-License-Identifier: MPL-2.0
//! Per-entity render overrides: tint, ghost, x-ray, unlit.
//!
//! A [`RenderOverride`] component changes how one entity draws without touching its material:
//! the shared [`crate::CpuMaterial`] `Arc` (and its GPU bind group) stays the one every other
//! instance uses. The override rides the instance's object data instead: the two unused lanes
//! of the object block's `skin` vector (`skin.z`, `skin.w`, `lab_forward.wgsl`), written with
//! the model matrix. An entity without an override writes zeros there, which the shader reads
//! as "no override", so frames without overrides are unchanged.
//!
//! - **tint** multiplies the surface's base colour (linear RGB, 0–1); its alpha multiplies the
//!   coverage like [`RenderOverride::alpha`].
//! - **alpha** (ghost) below 1 draws the instance through the alpha-blend pass, sorted with the
//!   other blended draws. It casts no shadow and leaves the depth buffer alone.
//! - **xray** draws through the blend pass with the depth test off, so the instance shows
//!   through whatever is in front of it.
//! - **unlit** shows the (tinted) base colour without lighting, like `KHR_materials_unlit`.
//! - **emissive** adds a display-referred colour (0–1) on top of the lit result, divided by the
//!   frame's exposure, so a highlight reads the same in a dark and a bright scene.
//!
//! An override applies to its entity and every descendant (`ChildOf`) without one of its own,
//! so overriding a glTF node also covers its material parts; [`RenderOverride::default`] (no
//! change) on a child stops the inheritance there.
//!
//! Extraction: [`extract_render_overrides`] (a `Render` system after
//! [`crate::extract_frame`]) fills [`ExtractedRenderOverrides`] with the object keys of the
//! frame's extracted meshes. A host that renders an [`crate::ExtractedFrame`] itself passes
//! [`ExtractedRenderOverrides::keys`] to [`crate::FrameRenderer::set_render_overrides`] every
//! frame (an empty list clears them). The packing is Regia Engine-original (`docs/provenance.md`).

use std::collections::HashSet;

use regia_app::prelude::*;

use crate::runtime::{ExtractedFrame, ExtractedMesh};

/// Object `skin.w` bit: this instance carries an override (`skin.z` holds its tint).
pub(crate) const OVERRIDE_ACTIVE: u32 = 1;
/// Object `skin.w` bit: shade unlit.
pub(crate) const OVERRIDE_UNLIT: u32 = 2;
/// Object `skin.w` bit: drawn with the depth test off (x-ray).
pub(crate) const OVERRIDE_XRAY: u32 = 4;
/// Object `skin.w` bit: drawn through the blend pass (coverage below 1, or x-ray).
pub(crate) const OVERRIDE_BLEND: u32 = 8;
/// Object `skin.w` bit: bits 8–31 hold an emissive colour (unorm8 R, G, B).
pub(crate) const OVERRIDE_EMISSIVE: u32 = 16;
/// Object `skin.w` bit: shade unlit and fog the result ([`UnlitFog`]). Set with
/// [`OVERRIDE_UNLIT`] and [`OVERRIDE_ACTIVE`].
pub(crate) const OVERRIDE_UNLIT_FOG: u32 = 32;
// The flags share `skin.w` with the emissive color in bits 8–31; bit 64 is
// `object_wetness::OVERRIDE_WET`.
const _: () = assert!(OVERRIDE_UNLIT_FOG < 256);

/// Marks a mesh entity to draw unlit but fogged: base color × vertex color × base-color
/// texture, with no lighting, then the view's fog or aerial perspective (and falling weather's
/// extinction) like a lit surface at that distance. The look of baked (vertex-lit) scenes that
/// recede into the fog.
///
/// - Near the eye the surface reads its color as an unlit material does (`CpuMaterial::unlit`):
///   linear, not exposed or tonemapped. Deep in the fog it reads what the view's fog reads on a
///   lit surface there, the display transform of [`crate::FogSettings::color`], which is also
///   what a [`crate::ClearMode::Color`] of the same color reads (ADR-14510).
/// - It applies to the entity it is on only, not to its children. It combines with a
///   [`RenderOverride`] (tint, ghost, x-ray, emissive).
/// - A material with its fog off ([`crate::CpuMaterial`] `fog: false`) stays unfogged.
/// - A marked instance draws through the forward pass, like any overridden instance (not the
///   visibility buffer), and without subsurface scattering.
/// - In a linear HDR frame (post stack or temporal upscaler on) the fog's far end reads as in a
///   lit frame; the near color keeps the unlit path's existing HDR behavior (exposed and
///   tonemapped by the post stack).
/// - On Adreno GPUs the trimmed forward shader (`FORWARD_TRIM`) compiles the fog out: the
///   surface draws as a plain unlit one, because the fogged path does not fit the shader size
///   that links there (ADR-15016). The lite forward shader of the Mobile tiers keeps it.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnlitFog;

/// `pack` lanes with [`UnlitFog`] added: unlit and fogged, an identity tint when the instance
/// has no other override.
pub(crate) fn with_unlit_fog(over: [u32; 2]) -> [u32; 2] {
    let tint = if over == [0, 0] { u32::MAX } else { over[0] };
    [
        tint,
        over[1] | OVERRIDE_ACTIVE | OVERRIDE_UNLIT | OVERRIDE_UNLIT_FOG,
    ]
}

/// How one entity draws, on top of its material (see the module docs).
#[derive(Component, Debug, Clone, Copy, PartialEq, Default)]
pub struct RenderOverride {
    /// Draw order for ordinary blended meshes: lower values draw first, then back-to-front
    /// within each order. Zero preserves depth sorting. Opaque and sky-layer draws ignore it.
    pub sort_bias: i32,
    /// Base-colour multiplier, linear RGBA in 0–1 (alpha multiplies the coverage).
    pub tint: Option<[f32; 4]>,
    /// Added display-referred colour, linear RGB in 0–1 (exposure-independent).
    pub emissive: Option<[f32; 3]>,
    /// Coverage (ghost) in 0–1. Below 1 the instance draws alpha-blended.
    pub alpha: Option<f32>,
    /// Draw on top of everything (depth test off), alpha-blended.
    pub xray: bool,
    /// Shade unlit: the (tinted) base colour as is.
    pub unlit: bool,
}

impl RenderOverride {
    /// A tint (linear RGBA multiplier).
    #[must_use]
    pub fn tinted(tint: [f32; 4]) -> Self {
        Self {
            tint: Some(tint),
            ..Self::default()
        }
    }

    /// A ghost: the instance at `alpha` coverage.
    #[must_use]
    pub fn ghost(alpha: f32) -> Self {
        Self {
            alpha: Some(alpha),
            ..Self::default()
        }
    }

    /// X-ray at `alpha` coverage: visible through what is in front of it.
    #[must_use]
    pub fn xray(alpha: f32) -> Self {
        Self {
            alpha: Some(alpha),
            xray: true,
            ..Self::default()
        }
    }

    /// The final coverage multiplier: the tint's alpha times [`Self::alpha`], in 0–1.
    #[must_use]
    pub fn coverage(&self) -> f32 {
        let tint = self.tint.map_or(1.0, |t| unit(t[3]));
        tint * self.alpha.map_or(1.0, unit)
    }

    /// Whether the instance draws through the blend pass (coverage below 1, or x-ray).
    #[must_use]
    pub fn blends(&self) -> bool {
        self.xray || self.coverage() < 1.0
    }

    /// Whether this override changes nothing (it still stops inheritance from a parent).
    #[must_use]
    pub fn is_identity(&self) -> bool {
        self.sort_bias == 0 && self.pack() == [0, 0]
    }

    /// The object-data lanes (`skin.z`, `skin.w`): `[0, 0]` when nothing changes.
    ///
    /// `skin.z` is the tint as unorm8 RGBA (A = [`Self::coverage`]); `skin.w` holds the flags in
    /// its low byte and the emissive colour as unorm8 RGB in bytes 1–3.
    #[must_use]
    pub fn pack(&self) -> [u32; 2] {
        let tint = self.tint.unwrap_or([1.0; 4]);
        let coverage = self.coverage();
        let emissive = self
            .emissive
            .map(|e| e.map(unit))
            .filter(|e| e.iter().any(|c| *c > 0.0));
        let changes_colour = tint[..3].iter().any(|c| unit(*c) < 1.0);
        let mut flags = 0;
        if self.unlit {
            flags |= OVERRIDE_UNLIT;
        }
        if self.xray {
            flags |= OVERRIDE_XRAY;
        }
        if self.blends() {
            flags |= OVERRIDE_BLEND;
        }
        let mut high = 0;
        if let Some(e) = emissive {
            flags |= OVERRIDE_EMISSIVE;
            high = (u32::from(unorm8(e[0])) << 8)
                | (u32::from(unorm8(e[1])) << 16)
                | (u32::from(unorm8(e[2])) << 24);
        }
        if flags == 0 && !changes_colour {
            return [0, 0];
        }
        let z = u32::from_le_bytes([
            unorm8(tint[0]),
            unorm8(tint[1]),
            unorm8(tint[2]),
            unorm8(coverage),
        ]);
        [z, flags | OVERRIDE_ACTIVE | high]
    }
}

/// A finite value clamped to 0–1 (NaN reads as 1: no change).
fn unit(value: f32) -> f32 {
    if value.is_nan() {
        1.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

/// WGSL `pack4x8unorm` rounding for one lane.
fn unorm8(value: f32) -> u8 {
    (unit(value) * 255.0).round() as u8
}

/// The override `entity` draws with: its own, else the nearest ancestor's (`ChildOf`).
/// An identity override stops the walk (and returns `None`).
#[must_use]
pub fn resolve_render_override(world: &World, entity: Entity) -> Option<RenderOverride> {
    resolve_with(
        entity,
        |e| world.get::<RenderOverride>(e).copied(),
        |e| world.get::<ChildOf>(e).map(ChildOf::parent),
    )
}

#[cfg(test)]
thread_local! {
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static RESOLVE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn resolve_with(
    entity: Entity,
    own: impl Fn(Entity) -> Option<RenderOverride>,
    parent: impl Fn(Entity) -> Option<Entity>,
) -> Option<RenderOverride> {
    #[cfg(test)]
    RESOLVE_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
    let mut current = entity;
    // Bounded: a malformed hierarchy (a cycle) must not hang extraction.
    for _ in 0..256 {
        if let Some(found) = own(current) {
            return (!found.is_identity()).then_some(found);
        }
        current = parent(current)?;
    }
    None
}

/// The object key [`crate::ExtractedFrame::frame_scene`] gives an extracted mesh.
pub(crate) fn object_key(mesh: &ExtractedMesh) -> u64 {
    mesh.entity.to_bits() ^ mesh.object_key_xor
}

/// This frame's overrides by object key ([`crate::FrameMesh::object_key`]), filled by
/// [`extract_render_overrides`].
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct ExtractedRenderOverrides {
    /// `(object key, override)` of every extracted mesh that draws with one.
    pub keys: Vec<(u64, RenderOverride)>,
}

impl ExtractedRenderOverrides {
    /// The overrides of `meshes`, each resolved with `resolve` (entity → override).
    pub fn collect(meshes: &[ExtractedMesh], resolve: impl Fn(Entity) -> Option<RenderOverride>) -> Self {
        let keys = meshes
            .iter()
            .filter_map(|mesh| resolve(mesh.entity).map(|o| (object_key(mesh), o)))
            .collect();
        Self { keys }
    }

    /// The overrides of `meshes` in `world` ([`resolve_render_override`]).
    #[must_use]
    pub fn from_world(world: &World, meshes: &[ExtractedMesh]) -> Self {
        Self::from_world_with(world, meshes, |_| None)
    }

    /// [`Self::from_world`] where an entity with no override of its own (and no ancestor's)
    /// takes the one `fallback` names (the editor maps a model's hidden part entities to the
    /// entity that owns them).
    #[must_use]
    pub fn from_world_with(
        world: &World,
        meshes: &[ExtractedMesh],
        fallback: impl Fn(Entity) -> Option<Entity>,
    ) -> Self {
        // No `RenderOverride` was ever inserted: nothing to walk.
        if world.component_id::<RenderOverride>().is_none() {
            return Self::default();
        }
        let _span = tracing::debug_span!("world_render_overrides", meshes = meshes.len()).entered();
        Self::collect(meshes, |entity| {
            resolve_render_override(world, entity).or_else(|| {
                let owner = fallback(entity)?;
                if owner == entity {
                    return None;
                }
                resolve_render_override(world, owner)
            })
        })
    }
}

/// Scratch for the sparse override path and keyed draws. No persistent membership:
/// reparenting, removal and generation reuse take effect on the next extraction.
#[derive(Default)]
pub struct OverrideReach {
    reach: HashSet<Entity>,
    stack: Vec<Entity>,
    present: HashSet<u64>,
    runs: u8,
}

impl OverrideReach {
    /// Call before resolving this frame. Old membership can be discarded without
    /// rehashing it. Even an empty scene gets a chance to give burst storage back.
    fn sweep(&mut self, draws: usize, out: &mut ResMut<ExtractedRenderOverrides>) {
        self.runs = self.runs.wrapping_add(1);
        if self.runs != 0 {
            return;
        }
        let _span = tracing::debug_span!("trim_override_scratch").entered();
        let limit = draws.saturating_mul(4).max(256);
        if self.reach.capacity() > limit {
            self.reach = HashSet::new();
        }
        if self.stack.capacity() > limit {
            self.stack = Vec::new();
        }
        if self.present.capacity() > limit {
            self.present = HashSet::new();
        }
        let count = out.keys.len();
        if out.keys.capacity() > count.saturating_mul(4).max(256) {
            out.keys.shrink_to(count.saturating_mul(2));
        }
    }

    /// A few overrides in a large scene can skip almost all the ancestor walks. Bound
    /// both the seeds and the child edges by the extracted population: one parent
    /// with many hidden children must not turn this fast path into a world scan.
    /// On overflow the caller resolves directly from each draw instead.
    fn sparse(
        &mut self,
        draws: usize,
        overrides: &Query<(Entity, &RenderOverride)>,
        children: &Query<&Children>,
    ) -> bool {
        let mut budget = draws / 4;
        if overrides.iter().len() > budget {
            return false;
        }
        self.reach.clear();
        self.stack.clear();
        for (entity, over) in overrides {
            if !over.is_identity() {
                self.stack.push(entity);
            }
        }
        while let Some(entity) = self.stack.pop() {
            if !self.reach.insert(entity) {
                continue;
            }
            let Ok(list) = children.get(entity) else {
                continue;
            };
            let Some(left) = budget.checked_sub(list.len()) else {
                return false;
            };
            budget = left;
            // An override, including the identity, blocks inheritance. Non-identity
            // children already have a seed of their own.
            self.stack
                .extend(list.iter().filter(|&child| !overrides.contains(child)));
        }
        true
    }
}

/// `Render`: fills [`ExtractedRenderOverrides`] for the frame [`crate::extract_frame`] just
/// extracted. Keyed draws merge last, and an entity key already in the list wins (ADR-16440).
pub fn extract_render_overrides(
    extracted: Res<ExtractedFrame>,
    overrides: Query<(Entity, &RenderOverride)>,
    children: Query<&Children>,
    parents: Query<&ChildOf>,
    mut out: ResMut<ExtractedRenderOverrides>,
    mut reach: Local<OverrideReach>,
    draw_list: Option<Res<crate::draw_list::DrawList>>,
) {
    let picture = draw_list.as_deref().filter(|list| list.has_picture_overrides());
    let have_entities = !extracted.meshes.is_empty() && !overrides.is_empty();
    reach.sweep(if have_entities { extracted.meshes.len() } else { 0 }, &mut out);
    if !have_entities && picture.is_none() && out.keys.is_empty() {
        return;
    }
    let _span = tracing::info_span!("extract_render_overrides", meshes = extracted.meshes.len()).entered();
    out.keys.clear();
    if have_entities {
        let sparse = reach.sparse(extracted.meshes.len(), &overrides, &children);
        for mesh in &extracted.meshes {
            if sparse && !reach.reach.contains(&mesh.entity) {
                continue;
            }
            if let Some(over) = resolve_with(
                mesh.entity,
                |entity| overrides.get(entity).ok().map(|(_, over)| *over),
                |entity| parents.get(entity).ok().map(ChildOf::parent),
            ) {
                out.keys.push((object_key(mesh), over));
            }
        }
    }
    if let Some(list) = picture {
        reach.present.clear();
        reach.present.extend(out.keys.iter().map(|(key, _)| *key));
        list.append_render_overrides(&reach.present, &mut out.keys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlit_fog_sets_unlit_and_keeps_the_other_lanes() {
        let alone = with_unlit_fog(RenderOverride::default().pack());
        assert_eq!(alone[0], u32::MAX, "identity tint without another override");
        assert_eq!(alone[1], OVERRIDE_ACTIVE | OVERRIDE_UNLIT | OVERRIDE_UNLIT_FOG);
        let ghost = RenderOverride::ghost(0.5).pack();
        let both = with_unlit_fog(ghost);
        assert_eq!(both[0], ghost[0]);
        assert_eq!(both[1], ghost[1] | OVERRIDE_UNLIT | OVERRIDE_UNLIT_FOG);
        let glow = RenderOverride {
            emissive: Some([1.0, 0.5, 0.0]),
            ..RenderOverride::default()
        }
        .pack();
        assert_eq!(
            with_unlit_fog(glow)[1] >> 8,
            glow[1] >> 8,
            "the emissive color bits stay"
        );
    }

    #[test]
    fn unlit_fog_bit_matches_the_forward_shaders() {
        let line = format!("const OVERRIDE_UNLIT_FOG: u32 = {OVERRIDE_UNLIT_FOG}u;");
        for (name, source) in [
            ("lab_forward.wgsl", include_str!("../shaders/lab_forward.wgsl")),
            (
                "forward_mobile.wgsl",
                include_str!("../shaders/forward_mobile.wgsl"),
            ),
        ] {
            assert!(source.contains(&line), "{name} declares `{line}`");
        }
    }

    #[test]
    fn identity_packs_to_zero_and_reads_as_no_override() {
        assert_eq!(RenderOverride::default().pack(), [0, 0]);
        assert!(RenderOverride::tinted([1.0; 4]).is_identity());
        assert!(RenderOverride::ghost(1.0).is_identity());
        assert!(!RenderOverride::ghost(0.5).is_identity());
    }

    #[test]
    fn sort_only_override_inherits_without_changing_shader_lanes() {
        let mut world = World::new();
        let over = RenderOverride {
            sort_bias: -7,
            ..RenderOverride::default()
        };
        assert_eq!(over.pack(), [0, 0]);
        assert!(!over.is_identity());
        assert!(!over.blends());
        let root = world.spawn(over).id();
        let child = world.spawn(ChildOf(root)).id();
        assert_eq!(resolve_render_override(&world, child), Some(over));
    }

    #[test]
    fn tint_and_flags_pack_into_the_two_lanes() {
        let packed = RenderOverride {
            tint: Some([1.0, 0.0, 0.5, 0.5]),
            alpha: Some(0.5),
            unlit: true,
            ..RenderOverride::default()
        }
        .pack();
        assert_eq!(packed[0].to_le_bytes(), [255, 0, 128, 64]);
        let flags = packed[1];
        assert_ne!(flags & OVERRIDE_ACTIVE, 0);
        assert_ne!(flags & OVERRIDE_UNLIT, 0);
        assert_ne!(flags & OVERRIDE_BLEND, 0);
        assert_eq!(flags & OVERRIDE_XRAY, 0);
        let opaque_tint = RenderOverride::tinted([0.2, 0.4, 0.6, 1.0]);
        assert!(!opaque_tint.blends());
        assert_eq!(opaque_tint.pack()[1], OVERRIDE_ACTIVE);
        let xray = RenderOverride::xray(1.0).pack()[1];
        assert_ne!(xray & OVERRIDE_XRAY, 0);
        assert_ne!(xray & OVERRIDE_BLEND, 0, "x-ray always draws in the blend pass");
    }

    #[test]
    fn emissive_rides_the_high_bytes() {
        let packed = RenderOverride {
            emissive: Some([1.0, 0.5, 0.0]),
            ..RenderOverride::default()
        }
        .pack();
        assert_ne!(packed[1] & OVERRIDE_EMISSIVE, 0);
        assert_eq!(packed[1].to_le_bytes()[1..], [255, 128, 0]);
        assert_eq!(packed[0], u32::MAX, "no tint: white, full coverage");
    }

    #[test]
    fn nan_and_out_of_range_values_are_clamped() {
        let o = RenderOverride {
            tint: Some([f32::NAN, 2.0, -1.0, 1.0]),
            alpha: Some(f32::NAN),
            ..RenderOverride::default()
        };
        assert_eq!(o.coverage(), 1.0);
        assert_eq!(o.pack()[0].to_le_bytes(), [255, 255, 0, 255]);
    }

    #[test]
    fn overrides_inherit_down_the_hierarchy_until_one_stops_them() {
        let mut world = World::new();
        let root = world.spawn(RenderOverride::ghost(0.25)).id();
        let child = world.spawn(ChildOf(root)).id();
        let grandchild = world.spawn(ChildOf(child)).id();
        let stopper = world.spawn((ChildOf(root), RenderOverride::default())).id();
        let below_stopper = world.spawn(ChildOf(stopper)).id();
        let loose = world.spawn_empty().id();
        assert_eq!(
            resolve_render_override(&world, grandchild),
            Some(RenderOverride::ghost(0.25))
        );
        assert_eq!(resolve_render_override(&world, stopper), None);
        assert_eq!(resolve_render_override(&world, below_stopper), None);
        assert_eq!(resolve_render_override(&world, loose), None);
        let _ = child;
    }

    #[test]
    fn the_extraction_system_keys_overridden_meshes_by_object_key() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use std::sync::Arc;
        let mut world = World::new();
        world.init_resource::<ExtractedFrame>();
        world.init_resource::<ExtractedRenderOverrides>();
        let (vertices, indices) = crate::box_mesh([0.5; 3]);
        let mesh = Arc::new(crate::CpuMesh { vertices, indices });
        let material = Arc::new(crate::CpuMaterial::default());
        let renderer = || crate::MeshRenderer::new(Arc::clone(&mesh), Arc::clone(&material));
        let transform = regia_scene::GlobalTransform::IDENTITY;
        let plain = world.spawn((renderer(), transform)).id();
        let tinted = world
            .spawn((
                renderer(),
                transform,
                RenderOverride::tinted([1.0, 0.0, 0.0, 1.0]),
            ))
            .id();
        let parent = world.spawn(RenderOverride::ghost(0.5)).id();
        let child = world.spawn((renderer(), transform, ChildOf(parent))).id();
        let run = |world: &mut World| {
            world.run_system_once(crate::extract_frame).expect("extract");
            world
                .run_system_once(extract_render_overrides)
                .expect("overrides");
            let mut keys = world.resource::<ExtractedRenderOverrides>().keys.clone();
            keys.sort_by_key(|(k, _)| *k);
            keys
        };
        let mut expected = vec![
            (tinted.to_bits(), RenderOverride::tinted([1.0, 0.0, 0.0, 1.0])),
            (child.to_bits(), RenderOverride::ghost(0.5)),
        ];
        expected.sort_by_key(|(k, _)| *k);
        assert_eq!(run(&mut world), expected);
        assert!(!run(&mut world).iter().any(|(k, _)| *k == plain.to_bits()));
        // Removing every override clears the table.
        world.entity_mut(tinted).remove::<RenderOverride>();
        world.entity_mut(parent).remove::<RenderOverride>();
        assert!(run(&mut world).is_empty());
    }

    #[test]
    fn crowded_and_sparse_frames_agree_after_reparent_and_override_removal() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use std::sync::Arc;
        let mut world = World::new();
        world.init_resource::<ExtractedFrame>();
        world.init_resource::<ExtractedRenderOverrides>();
        let (vertices, indices) = crate::box_mesh([0.5; 3]);
        let renderer =
            crate::MeshRenderer::new(Arc::new(crate::CpuMesh { vertices, indices }), Arc::default());
        let root = world.spawn(RenderOverride::ghost(0.5)).id();
        let other = world.spawn(RenderOverride::ghost(0.75)).id();
        let stopper = world.spawn((ChildOf(root), RenderOverride::default())).id();
        let child = world
            .spawn((
                renderer.clone(),
                regia_scene::GlobalTransform::IDENTITY,
                ChildOf(stopper),
            ))
            .id();
        for _ in 0..31 {
            world.spawn((renderer.clone(), regia_scene::GlobalTransform::IDENTITY));
        }
        world.run_system_once(crate::extract_frame).expect("frame");
        let check = |world: &mut World, expected: Option<f32>| {
            world
                .run_system_cached(extract_render_overrides)
                .expect("overrides");
            let keys = &world.resource::<ExtractedRenderOverrides>().keys;
            assert_eq!(keys.len(), usize::from(expected.is_some()));
            if let Some(alpha) = expected {
                assert_eq!(keys[0], (child.to_bits(), RenderOverride::ghost(alpha)));
            }
            let meshes = &world.resource::<ExtractedFrame>().meshes;
            assert_eq!(*keys, ExtractedRenderOverrides::from_world(world, meshes).keys);
        };
        check(&mut world, None);
        world.entity_mut(stopper).remove::<RenderOverride>();
        check(&mut world, Some(0.5));
        // Too many descendant edges for the sparse path, even with only two owners.
        for _ in 0..64 {
            world.spawn(ChildOf(root));
        }
        world.entity_mut(stopper).insert(ChildOf(other));
        check(&mut world, Some(0.75));
        for _ in 0..64 {
            world.spawn(RenderOverride::ghost(0.25));
        }
        world.entity_mut(child).insert(RenderOverride::default());
        check(&mut world, None);
        world.entity_mut(child).remove::<RenderOverride>();
        check(&mut world, Some(0.75));
    }

    #[test]
    fn one_override_resolves_only_its_hierarchy() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use std::sync::Arc;
        let mut world = World::new();
        world.init_resource::<ExtractedFrame>();
        world.init_resource::<ExtractedRenderOverrides>();
        let (vertices, indices) = crate::box_mesh([0.5; 3]);
        let mesh = Arc::new(crate::CpuMesh { vertices, indices });
        let material = Arc::new(crate::CpuMaterial::default());
        let renderer = || crate::MeshRenderer::new(Arc::clone(&mesh), Arc::clone(&material));
        let transform = regia_scene::GlobalTransform::IDENTITY;
        let root = world.spawn(RenderOverride::ghost(0.25)).id();
        let child = world.spawn((renderer(), transform, ChildOf(root))).id();
        let stopper = world
            .spawn((renderer(), transform, ChildOf(root), RenderOverride::default()))
            .id();
        let below = world.spawn((renderer(), transform, ChildOf(stopper))).id();
        for _ in 0..40 {
            world.spawn((renderer(), transform));
        }
        let extract = |world: &mut World| {
            world.run_system_once(crate::extract_frame).expect("extract");
            RESOLVE_CALLS.with(|calls| calls.set(0));
            world
                .run_system_cached(extract_render_overrides)
                .expect("overrides");
            RESOLVE_CALLS.with(std::cell::Cell::get)
        };
        // No override at all stays a no-op: nothing is walked.
        let mut bare = World::new();
        bare.init_resource::<ExtractedFrame>();
        bare.init_resource::<ExtractedRenderOverrides>();
        for _ in 0..8 {
            bare.spawn((renderer(), transform));
        }
        assert_eq!(extract(&mut bare), 0);
        assert!(bare.resource::<ExtractedRenderOverrides>().keys.is_empty());

        let calls = extract(&mut world);
        assert_eq!(
            calls, 1,
            "unrelated meshes and a stopper's subtree must not be resolved, got {calls}"
        );
        let keys = &world.resource::<ExtractedRenderOverrides>().keys;
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, child.to_bits());
        assert!(
            keys.iter()
                .all(|(k, _)| *k != stopper.to_bits() && *k != below.to_bits())
        );

        // A mesh spawned under the override on a later frame is reached, and the walk stays on that tree.
        let grand = world.spawn((renderer(), transform, ChildOf(child))).id();
        let calls = extract(&mut world);
        assert_eq!(calls, 2, "the new child is resolved with its parent, got {calls}");
        let mut found: Vec<u64> = world
            .resource::<ExtractedRenderOverrides>()
            .keys
            .iter()
            .map(|(k, _)| *k)
            .collect();
        found.sort_unstable();
        let mut expect = vec![child.to_bits(), grand.to_bits()];
        expect.sort_unstable();
        assert_eq!(found, expect);
    }
}
