// SPDX-License-Identifier: MPL-2.0
//! Object wetness (spec 99 § 18.6): an entity with a `regia_scene::weather::ObjectWetness` above 0
//! draws, with its descendants, as wet as the larger of that value and the surface-weather
//! wetness, through the same shading (darker albedo, lower roughness).
//!
//! [`extract_object_wetness`] (a `Render` system after [`crate::extract_frame`]) fills
//! [`crate::ExtractedFrame::object_wetness`]; [`crate::FrameRenderer::set_object_wetness`] takes it
//! every frame. The value rides the object block's override lanes (`with_wetness`), so a wet
//! instance needs no bind group and draws through the forward pass like an overridden one, and an
//! instance with no wetness keeps its zero lanes and its usual path.

use std::collections::HashMap;

use regia_app::prelude::*;
use regia_scene::weather::ObjectWetness;

use crate::render_override::{OVERRIDE_ACTIVE, OVERRIDE_BLEND};
use crate::runtime::ExtractedFrame;

/// Object `skin.w` bit: the alpha byte of `skin.z` holds the object's wetness (unorm8) instead of
/// the override's coverage. Never set with [`OVERRIDE_BLEND`]. Without [`OVERRIDE_ACTIVE`] the
/// instance is wet and carries no render override.
pub(crate) const OVERRIDE_WET: u32 = 64;
// Bits 8–31 of `skin.w` are the emissive color; the other flags end at 32.
const _: () = assert!(OVERRIDE_WET < 256 && OVERRIDE_WET > crate::render_override::OVERRIDE_UNLIT_FOG);

/// Override lanes with the object's wetness added. A ghost or x-ray instance needs its coverage
/// byte and is returned unchanged: it shows no object wetness. With `forward_trim`
/// ([`crate::shader_workarounds::sun_shadow_pcf_only`]) neither does any instance with a render
/// override: `override_tint` reads the byte as coverage under `FORWARD_TRIM`.
pub(crate) fn with_wetness(over: [u32; 2], wet: f32, forward_trim: bool) -> [u32; 2] {
    let wet = (ObjectWetness(wet).amount() * 255.0).round() as u32;
    let needs_coverage = if forward_trim {
        OVERRIDE_ACTIVE | OVERRIDE_BLEND
    } else {
        OVERRIDE_BLEND
    };
    if wet == 0 || over[1] & needs_coverage != 0 {
        return over;
    }
    let tint = if over[1] & OVERRIDE_ACTIVE == 0 {
        u32::MAX
    } else {
        over[0]
    };
    [(tint & 0x00ff_ffff) | (wet << 24), over[1] | OVERRIDE_WET]
}

/// The wet objects of one extracted frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtractedObjectWetness {
    /// Object key ([`crate::FrameMesh::object_key`]) and wetness (above 0, at most 1) of each wet
    /// mesh, in mesh order.
    pub keys: Vec<(u64, f32)>,
    /// Some entity carries an [`ObjectWetness`], wet or not: a wet object may appear, so the
    /// renderer builds the pipelines for one ahead of time.
    pub receivers: bool,
}

/// Buffers of [`extract_object_wetness`], kept so a steady frame allocates nothing.
#[derive(Default)]
pub struct WetWalk {
    reach: HashMap<Entity, f32>,
    stack: Vec<Entity>,
}

/// Fills [`ExtractedFrame::object_wetness`] with the meshes of every wet entity and its
/// descendants. A descendant with its own [`ObjectWetness`] keeps that one, also when it is dry.
pub fn extract_object_wetness(
    mut extracted: ResMut<ExtractedFrame>,
    wet: Query<(Entity, &ObjectWetness)>,
    children: Query<&Children>,
    mut walk: Local<WetWalk>,
) {
    let extracted = &mut *extracted;
    extracted.object_wetness.keys.clear();
    extracted.object_wetness.receivers = !wet.is_empty();
    let WetWalk { reach, stack } = &mut *walk;
    reach.clear();
    for (root, wetness) in &wet {
        let amount = wetness.amount();
        if amount <= 0.0 {
            continue;
        }
        reach.insert(root, amount);
        stack.clear();
        stack.push(root);
        while let Some(entity) = stack.pop() {
            let Ok(kids) = children.get(entity) else {
                continue;
            };
            for &kid in kids {
                if !wet.contains(kid) && reach.insert(kid, amount).is_none() {
                    stack.push(kid);
                }
            }
        }
    }
    if reach.is_empty() {
        return;
    }
    let _span = tracing::debug_span!("extract_object_wetness", meshes = extracted.meshes.len()).entered();
    for mesh in &extracted.meshes {
        if let Some(&amount) = reach.get(&mesh.entity) {
            let key = crate::render_override::object_key(mesh);
            extracted.object_wetness.keys.push((key, amount));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::render_override::{RenderOverride, with_unlit_fog};
    use crate::runtime::ExtractedMesh;

    fn bare_mesh(entity: Entity) -> ExtractedMesh {
        ExtractedMesh {
            entity,
            mesh: Arc::new(crate::CpuMesh {
                vertices: Vec::new(),
                indices: Vec::new(),
            }),
            material: Arc::new(crate::CpuMaterial::default()),
            layer: 0,
            model: [[0.0; 4]; 4],
            joints: Vec::new(),
            decal_layer: 0,
            uv1: None,
            shadow: crate::ShadowCast::Off,
            draw_indices: None,
            lod_key: 0,
            object_key_xor: 0,
            gi_proxy: true,
            lod_dither: 0.0,
            is_static: false,
        }
    }

    #[test]
    fn wetness_takes_the_coverage_byte_and_keeps_the_other_lanes() {
        assert_eq!(
            with_wetness([0, 0], 0.0, false),
            [0, 0],
            "a dry object keeps its zero lanes"
        );
        assert_eq!(with_wetness([0, 0], f32::NAN, false), [0, 0]);
        assert_eq!(with_wetness([0, 0], 1.0, false), [u32::MAX, OVERRIDE_WET]);
        assert_eq!(with_wetness([0, 0], 0.5, false), [0x80ff_ffff, OVERRIDE_WET]);
        let glow = RenderOverride {
            tint: Some([0.0, 1.0, 0.0, 1.0]),
            emissive: Some([1.0, 0.5, 0.0]),
            ..RenderOverride::default()
        }
        .pack();
        let wet = with_wetness(glow, 1.0, false);
        assert_eq!(
            wet,
            [glow[0], glow[1] | OVERRIDE_WET],
            "tint, emissive and flags stay"
        );
        let ghost = RenderOverride::ghost(0.5).pack();
        assert_eq!(
            with_wetness(ghost, 1.0, false),
            ghost,
            "a ghost keeps its coverage"
        );
        let fog = with_unlit_fog([0, 0]);
        assert_eq!(with_wetness(fog, 1.0, false)[1], fog[1] | OVERRIDE_WET);
    }

    /// Under `FORWARD_TRIM` the shader takes the byte of an overridden instance as its coverage.
    #[test]
    fn the_trimmed_forward_wets_only_instances_without_an_override() {
        let trim = |over| with_wetness(over, 0.5, true);
        assert_eq!(trim([0, 0]), with_wetness([0, 0], 0.5, false));
        let fog = with_unlit_fog([0, 0]);
        // Unlit fog activates the override even with an identity tint. Its alpha is coverage
        // in the trimmed shader, so it must stay opaque when the object is half wet.
        assert_ne!(fog[1] & OVERRIDE_ACTIVE, 0);
        assert_eq!(trim(fog), fog);
        assert_eq!(
            with_wetness(fog, 0.5, false),
            [0x80ff_ffff, fog[1] | OVERRIDE_WET]
        );
        let tinted = RenderOverride {
            tint: Some([0.0, 1.0, 0.0, 1.0]),
            ..RenderOverride::default()
        }
        .pack();
        assert_eq!(trim(tinted), tinted);
        let glowing = RenderOverride {
            emissive: Some([0.5, 0.25, 1.0]),
            ..RenderOverride::default()
        }
        .pack();
        assert_eq!(trim(glowing), glowing);
        let ghost = RenderOverride::ghost(0.5).pack();
        assert_eq!(trim(ghost), ghost);
    }

    /// The flag the packing sets is the one the shaders test.
    #[test]
    fn the_wet_bit_matches_the_shader() {
        let util = include_str!("../shaders/forward_util.wgsl");
        assert!(util.contains(&format!("const OVERRIDE_WET: u32 = {OVERRIDE_WET}u;")));
        for source in [
            include_str!("../shaders/lab_forward.wgsl"),
            include_str!("../shaders/forward_mobile.wgsl"),
        ] {
            assert!(source.contains("override_wetness(in.overrides)"));
        }
    }

    #[test]
    fn a_wet_entity_wets_its_descendants_until_one_has_its_own_value() {
        let mut app = App::new();
        app.init_resource::<ExtractedFrame>();
        app.add_systems(Render, extract_object_wetness);
        let world = app.world_mut();
        let root = world.spawn(ObjectWetness(0.75)).id();
        let child = world.spawn(ChildOf(root)).id();
        let grandchild = world.spawn(ChildOf(child)).id();
        let own = world.spawn((ChildOf(root), ObjectWetness(0.0))).id();
        let under_own = world.spawn(ChildOf(own)).id();
        let other = world.spawn_empty().id();
        let set_meshes = |app: &mut App| {
            let mut extracted = app.world_mut().resource_mut::<ExtractedFrame>();
            extracted.meshes = [root, child, grandchild, own, under_own, other]
                .map(bare_mesh)
                .into();
        };
        set_meshes(&mut app);
        app.update();
        let wet = &app.world().resource::<ExtractedFrame>().object_wetness;
        assert!(wet.receivers);
        assert_eq!(
            wet.keys,
            [root, child, grandchild].map(|entity| (entity.to_bits(), 0.75))
        );

        app.world_mut().entity_mut(root).insert(ObjectWetness(0.0));
        app.update();
        let wet = &app.world().resource::<ExtractedFrame>().object_wetness;
        assert!(
            wet.receivers && wet.keys.is_empty(),
            "dry, but it can get wet again"
        );
        app.world_mut().despawn(root);
        app.update();
        assert!(!app.world().resource::<ExtractedFrame>().object_wetness.receivers);
    }
}
