// SPDX-License-Identifier: MPL-2.0
//! Runtime weathering of an existing material, and the material's bent-normal map (ADR-16670).
//!
//! A material that binds a **weathering mask** ([`crate::LabMaterial::weathering_mask`]) can age at
//! run time: three scalars blend its surface toward three layers, each through one mask channel.
//!
//! | Mask | Scalar | Layer |
//! |---|---|---|
//! | R, edge wear | [`WeatheringFactors::wear`] | bare metal, metallic 1 |
//! | G, cavity dirt | [`WeatheringFactors::dirt`] | grime, metallic 0 |
//! | B, dust | [`WeatheringFactors::age`] | dust, metallic 0 |
//!
//! The layers apply in that order, so grime covers worn metal and dust covers both. Each blends the
//! base color, the metallic and the perceptual roughness by `mask × scalar`; the normal, coverage
//! and emission stay the material's. A weight of 0 leaves the surface bit-exact, so a masked
//! material with all three scalars at 0 draws as the same material without the mask. The mask's A
//! is reserved. [`weathered`] is the CPU mirror.
//!
//! **Per entity.** The material holds the default scalars; a [`Weathering`] component on a mesh
//! entity replaces them for that entity, so a game ages one unit over time without cloning its
//! material. The renderer keeps one uniform block ([`WEATHERING_BLOCK_BYTES`]) and one bind group
//! per such entity and rewrites the block only when a value changes: no allocation, no pipeline
//! change and no texture upload.
//!
//! **Bent normal.** [`crate::LabMaterial::bent_normal_map`] is the mean unoccluded direction in
//! tangent space (+Y, like the normal map). With it, the specular occlusion of the material's
//! occlusion texture is the share of the reflection cone inside the visibility cone around that
//! direction (`cone_specular_occlusion`, Jimenez et al. 2016 § 5) in place of the form that only
//! knows how much is blocked. A material whose occlusion texture is absent keeps the reflection.
//!
//! **Cost.** Nothing for a material with neither map: it draws through the standard pipelines and
//! its uniform block is byte for byte unchanged. The others draw through the `WEATHERING` variant
//! of the forward shader from the CPU color loop (not the GPU-driven batches or the visibility
//! buffer), with their own group 3. While the variant builds mid-play they keep the plain surface
//! ([`WeatheringStats::fallback`]); warm frames build it ahead of time.
//!
//! **Refused draws.** A material graph, a transmissive surface, a subsurface-scattering surface,
//! an instance with [`crate::MaskDecals`], a lightmap receiver, a filmed material, an x-ray
//! override and an opaque surface on a Mobile lite tier draw without the feature and count in
//! [`WeatheringStats::unsupported`]. Screen-space reflections, baked light and the path tracer read
//! the unweathered surface.

use regia_ecs::attrs::{Range, Tooltip};
use regia_ecs::prelude::*;

use crate::runtime::{ExtractedFrame, ExtractedMesh};

/// Bytes of one uniform block (`WeatheringBlock` in `lab_forward.wgsl`).
pub const WEATHERING_BLOCK_BYTES: usize = std::mem::size_of::<WeatheringBlock>();

/// A material's weathering: the default scalars and what the three layers look like. Drawn only
/// with a [`crate::LabMaterial::weathering_mask`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatheringFactors {
    /// Edge wear, `0..=1`; scales the mask's R.
    pub wear: f32,
    /// Cavity dirt, `0..=1`; scales the mask's G.
    pub dirt: f32,
    /// Dust, `0..=1`; scales the mask's B.
    pub age: f32,
    /// Colors (linear RGB) and roughness of the three layers.
    pub worn: regia_asset::WornSurfaceParams,
}

impl WeatheringFactors {
    /// No weathering, over the format's default layers.
    pub const OFF: Self = Self {
        wear: 0.0,
        dirt: 0.0,
        age: 0.0,
        worn: regia_asset::WornSurfaceParams::DEFAULT,
    };

    /// These layers with an entity's scalars.
    #[must_use]
    pub fn with_scalars(self, scalars: Weathering) -> Self {
        Self {
            wear: scalars.wear,
            dirt: scalars.dirt,
            age: scalars.age,
            ..self
        }
    }

    /// The three scalars.
    #[must_use]
    pub fn scalars(&self) -> Weathering {
        Weathering {
            wear: self.wear,
            dirt: self.dirt,
            age: self.age,
        }
    }

    /// The shader's block. A scalar or a layer value outside `0..=1` clamps; one that is not
    /// finite reads as 0.
    #[must_use]
    pub(crate) fn pack(&self, bent_normal: bool) -> WeatheringBlock {
        let layer = |rgb: [f32; 3], roughness: f32| [rgb[0], rgb[1], rgb[2], roughness].map(unit);
        WeatheringBlock {
            weights: [
                unit(self.wear),
                unit(self.dirt),
                unit(self.age),
                if bent_normal { 1.0 } else { 0.0 },
            ],
            metal: layer(self.worn.metal_color, self.worn.worn_roughness),
            grime: layer(self.worn.grime_color, self.worn.grime_roughness),
            dust: layer(self.worn.dust_color, self.worn.dust_roughness),
        }
    }
}

impl Default for WeatheringFactors {
    fn default() -> Self {
        Self::OFF
    }
}

impl crate::LabMaterial {
    /// The material draws through the `WEATHERING` variant: it binds a weathering mask or a
    /// bent-normal map. The scalars do not matter, so changing them never changes a pipeline.
    #[must_use]
    pub fn has_weathering(&self) -> bool {
        self.weathering_mask.is_some() || self.bent_normal_map.is_some()
    }
}

/// `value` in `0..=1`; 0 when it is not finite.
fn unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// How weathered one mesh entity is: replaces its material's three scalars
/// ([`WeatheringFactors`]). It shows on a material with a weathering mask and does nothing on any
/// other.
///
/// # Example
///
/// ```
/// use regia_render::Weathering;
///
/// // A unit that has seen some service.
/// let worn = Weathering { wear: 0.6, dirt: 0.4, age: 0.2 };
/// assert_ne!(worn, Weathering::default());
/// ```
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq, Default)]
#[reflect(Component, Default, Clone)]
pub struct Weathering {
    /// Edge wear: bare metal where the mask's R is.
    #[reflect(@Range(0.0..=1.0), @Tooltip("Bare metal on worn edges (mask R)"))]
    pub wear: f32,
    /// Cavity dirt: grime where the mask's G is.
    #[reflect(@Range(0.0..=1.0), @Tooltip("Grime in cavities (mask G)"))]
    pub dirt: f32,
    /// Dust where the mask's B is.
    #[reflect(@Range(0.0..=1.0), @Tooltip("Settled dust (mask B)"))]
    pub age: f32,
}

/// One weathered draw: an entity's scalars for one [`crate::FrameMesh::object_key`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WeatheringInstance {
    /// The draw this applies to.
    pub object_key: u64,
    /// Its scalars.
    pub weathering: Weathering,
}

/// `WeatheringBlock` in `lab_forward.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct WeatheringBlock {
    /// Wear, dirt, age; 1 in the last lane with a bent-normal map.
    pub(crate) weights: [f32; 4],
    /// Bare metal: linear RGB, roughness.
    pub(crate) metal: [f32; 4],
    /// Grime: linear RGB, roughness.
    pub(crate) grime: [f32; 4],
    /// Dust: linear RGB, roughness.
    pub(crate) dust: [f32; 4],
}

/// What the forward pass did with weathered materials in the last frame
/// ([`crate::FrameRenderer::weathering_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WeatheringStats {
    /// Materials with a mask or a bent-normal map that have a GPU entry.
    pub materials: usize,
    /// Entities with their own scalars ([`Weathering`]) set for the frame.
    pub instances: usize,
    /// Per-entity GPU entries resident (one uniform block and one bind group each).
    pub gpu_entries: usize,
    /// Visible draws shaded with the feature.
    pub drawn: usize,
    /// Visible draws that kept the plain surface while the variant builds.
    pub fallback: usize,
    /// Draws the variant cannot shade (see the module docs).
    pub unsupported: usize,
    /// Per-entity blocks created since the renderer started (one per entity, never per change).
    pub blocks_created: u64,
    /// Per-entity blocks rewritten in the last frame.
    pub block_writes: usize,
}

/// The surface `(base color, metallic, perceptual roughness)` of one texel under `factors`, for a
/// linear `mask` sample. Mirrors `weathered_surface` in `lab_forward.wgsl`.
#[must_use]
pub fn weathered(
    base: [f32; 3],
    metallic: f32,
    roughness: f32,
    mask: [f32; 3],
    factors: &WeatheringFactors,
) -> ([f32; 3], f32, f32) {
    let block = factors.pack(false);
    let mix = |a: f32, b: f32, w: f32| a * (1.0 - w) + b * w;
    let mut out = (base, metallic, roughness);
    let layers = [(block.metal, 1.0), (block.grime, 0.0), (block.dust, 0.0)];
    for (i, (layer, layer_metallic)) in layers.into_iter().enumerate() {
        let w = unit(mask[i] * block.weights[i]);
        for (c, color) in out.0.iter_mut().zip(layer) {
            *c = mix(*c, color, w);
        }
        out.1 = mix(out.1, layer_metallic, w);
        out.2 = mix(out.2, layer[3], w);
    }
    out
}

/// `Render`: fills [`ExtractedFrame::weathering`] for the meshes [`crate::extract_frame`] just
/// extracted, one entry per draw of an entity that carries [`Weathering`] (a LOD cross-fade pair
/// gets one per copy). The list keeps its capacity between frames.
pub fn extract_weathering(mut extracted: ResMut<ExtractedFrame>, query: Query<&Weathering>) {
    if query.is_empty() {
        if !extracted.weathering.is_empty() {
            extracted.weathering.clear();
        }
        return;
    }
    let _span = tracing::info_span!("extract_weathering").entered();
    let ExtractedFrame {
        meshes, weathering, ..
    } = &mut *extracted;
    collect_weathering(meshes, |entity| query.get(entity).ok().copied(), weathering);
}

/// Replaces `out` with one [`WeatheringInstance`] for each of `meshes` whose entity `resolve` gives
/// scalars for, keyed like [`ExtractedFrame::frame_scene`] keys the draw. A host with its own
/// entity mapping (the editor gives a model's part entities their owner's component) uses this
/// instead of [`extract_weathering`].
pub fn collect_weathering(
    meshes: &[ExtractedMesh],
    resolve: impl Fn(Entity) -> Option<Weathering>,
    out: &mut Vec<WeatheringInstance>,
) {
    out.clear();
    out.extend(meshes.iter().filter_map(|mesh| {
        resolve(mesh.entity).map(|weathering| WeatheringInstance {
            object_key: mesh.entity.to_bits() ^ mesh.object_key_xor,
            weathering,
        })
    }));
}

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "lab_forward.wgsl",
        "WeatheringBlock",
        WeatheringBlock {
            weights,
            metal,
            grime,
            dust
        }
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: WeatheringFactors = WeatheringFactors {
        wear: 1.0,
        dirt: 1.0,
        age: 1.0,
        ..WeatheringFactors::OFF
    };

    #[test]
    fn zero_scalars_or_a_black_mask_leave_the_surface_exact() {
        let base = [0.123_456_7, 0.7, 0.33];
        let off = weathered(base, 0.37, 0.61, [1.0; 3], &WeatheringFactors::OFF);
        assert_eq!(off, (base, 0.37, 0.61));
        assert_eq!(weathered(base, 0.37, 0.61, [0.0; 3], &FULL), (base, 0.37, 0.61));
    }

    #[test]
    fn each_channel_reaches_its_layer() {
        let worn = FULL.worn;
        let at = |mask| weathered([0.8, 0.1, 0.1], 0.0, 0.5, mask, &FULL);
        assert_eq!(at([1.0, 0.0, 0.0]), (worn.metal_color, 1.0, worn.worn_roughness));
        assert_eq!(at([0.0, 1.0, 0.0]), (worn.grime_color, 0.0, worn.grime_roughness));
        assert_eq!(at([0.0, 0.0, 1.0]), (worn.dust_color, 0.0, worn.dust_roughness));
        assert_eq!(
            at([1.0; 3]),
            (worn.dust_color, 0.0, worn.dust_roughness),
            "dust is on top"
        );
    }

    #[test]
    fn the_scalar_scales_its_own_channel_only() {
        let half = WeatheringFactors {
            wear: 0.5,
            ..WeatheringFactors::OFF
        };
        let (base, metallic, _) = weathered([0.0; 3], 0.0, 0.5, [1.0; 3], &half);
        assert!((base[0] - half.worn.metal_color[0] * 0.5).abs() < 1e-6);
        assert!((metallic - 0.5).abs() < 1e-6);
    }

    #[test]
    fn pack_clamps_and_drops_non_finite_values() {
        let block = WeatheringFactors {
            wear: 4.0,
            dirt: f32::NAN,
            age: -1.0,
            ..WeatheringFactors::OFF
        }
        .pack(true);
        assert_eq!(block.weights, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(WeatheringFactors::OFF.pack(false).weights, [0.0; 4]);
        assert_eq!(WEATHERING_BLOCK_BYTES, 64);
    }

    #[test]
    fn extraction_keys_every_draw_and_keeps_its_allocation() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use std::sync::Arc;
        let mut world = World::new();
        let worn = Weathering {
            wear: 0.5,
            dirt: 0.25,
            age: 1.0,
        };
        let aged = world.spawn(worn).id();
        let plain = world.spawn_empty().id();
        let (vertices, indices) = crate::box_mesh([0.5; 3]);
        let mesh = Arc::new(crate::CpuMesh { vertices, indices });
        let extracted = |entity: Entity, object_key_xor: u64| crate::ExtractedMesh {
            is_static: false,
            entity,
            mesh: mesh.clone(),
            material: Arc::new(crate::CpuMaterial::default()),
            layer: 1,
            model: regia_core::glam::Mat4::IDENTITY.to_cols_array_2d(),
            joints: Vec::new(),
            decal_layer: 0,
            uv1: None,
            shadow: crate::ShadowCast::All,
            draw_indices: None,
            lod_key: 0,
            object_key_xor,
            gi_proxy: true,
            lod_dither: 0.0,
        };
        world.insert_resource(ExtractedFrame {
            meshes: vec![extracted(aged, 0), extracted(aged, 5), extracted(plain, 0)],
            ..ExtractedFrame::default()
        });
        world.run_system_once(extract_weathering).expect("system runs");
        let first = world.resource::<ExtractedFrame>().weathering.clone();
        let keys: Vec<u64> = first.iter().map(|i| i.object_key).collect();
        assert_eq!(keys, vec![aged.to_bits(), aged.to_bits() ^ 5]);
        assert!(first.iter().all(|i| i.weathering == worn));
        let pointer = world.resource::<ExtractedFrame>().weathering.as_ptr();
        world.get_mut::<Weathering>(aged).expect("component").wear = 0.75;
        world.run_system_once(extract_weathering).expect("system runs");
        let frame = world.resource::<ExtractedFrame>();
        assert_eq!(frame.weathering[0].weathering.wear, 0.75);
        assert_eq!(frame.weathering.as_ptr(), pointer, "a change allocates nothing");
        world.entity_mut(aged).remove::<Weathering>();
        world.run_system_once(extract_weathering).expect("system runs");
        assert!(world.resource::<ExtractedFrame>().weathering.is_empty());
    }
}
