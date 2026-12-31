// SPDX-License-Identifier: MPL-2.0
//! `.material.ron` authoring format v9 (`docs/specs/12-assets.md` § 4a, `docs/specs/13-renderer.md` § 7,
//! layered row in `docs/specs/26-terrain-vfx-highend.md` § 4). [`MATERIAL_FORMAT_VERSION`] is 9.
//!
//! v1 files still load: the built-in migration inserts [`HardSurfaceParams::default`]. v2 files load
//! with the v3 defaults (emissive strength 1, packed ORM, IOR 1.5, no transmission, alpha cutoff 0.5).
//! v3 files load with no thin film. v4 files load with the default weather response. v5 files load
//! with no subsurface scattering. v6 files load with no transmission roughness (clear glass). v7
//! files load with the default dielectric reflectance and no sheen. v8 stores
//! [`MaterialAssetRon::specular`] and [`MaterialAssetRon::sheen`]. v9 adds optional
//! [`MaterialAssetRon::real_size_mm`], [`MaterialAssetRon::card_maps`] (T2 strand and T3 flow
//! slots; T0 color+alpha reuses [`StandardMaterialParams::base_color_map`] and T1 normal XY reuses
//! [`StandardMaterialParams::normal_map`], ADR-15797), [`MaterialAssetRon::mesh_blend_px`]
//! (ADR-16524), the [`MaterialAssetRon::silhouette_pom`] block (ADR-16683; absent keeps the previous
//! march), [`MaterialAssetRon::weathering`] and [`MaterialAssetRon::bent_normal_map`] (ADR-16670).
//! Cooked payloads are a separate postcard document at [`COOKED_MATERIAL_VERSION`]:
//! texture slots are externally tagged there, because postcard cannot decode an untagged enum.

use std::str::FromStr;

use regia_core::version::{self, VersionStep};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::id::AssetId;

/// Current `.material.ron` format version.
///
/// v1 is the M4 document. v2 appends [`MaterialAssetRon::hard_surface`]. v3 appends the glTF
/// material extensions the hero assets use: [`StandardMaterialParams::emissive_strength`],
/// [`StandardMaterialParams::orm_packed`], [`StandardMaterialParams::ior`],
/// [`MaterialAssetRon::transmission`] and [`MaterialRenderState::alpha_cutoff`]. v4 appends
/// [`MaterialAssetRon::thin_film`] (`KHR_materials_iridescence`). v5 appends
/// [`MaterialAssetRon::weather`] (spec 99 § 7.3). v6 appends [`MaterialAssetRon::subsurface`]. v7
/// appends [`MaterialAssetRon::transmission_roughness`] (frosted glass, ADR-2075). v8 appends
/// [`MaterialAssetRon::specular`] and [`MaterialAssetRon::sheen`] (`KHR_materials_specular`,
/// `KHR_materials_sheen`, ADR-14859). v9 appends [`MaterialAssetRon::real_size_mm`],
/// [`MaterialAssetRon::card_maps`] (ADR-15797), [`MaterialAssetRon::mesh_blend_px`] (ADR-16524),
/// [`MaterialAssetRon::silhouette_pom`] (ADR-16683), [`MaterialAssetRon::weathering`] and
/// [`MaterialAssetRon::bent_normal_map`] (ADR-16670). The last three are folded into v9 because a
/// release steps a format once (ADR-7724). Older files migrate on load; a newer version is rejected.
pub const MATERIAL_FORMAT_VERSION: u32 = 9;

/// Cooked standard-material payload version stored in the postcard blob.
///
/// Version 1 was the implicit layout that postcard-encoded [`MaterialAssetRon`]
/// directly, with an untagged [`TextureSlot`]. Postcard refuses that enum
/// (`WontImplement`), so any cooked material that referenced a texture failed
/// to load. Version 2 is the first integer of the blob and tags each slot.
/// Version 3 appends the v2 hard-surface fields to that body. Version 4 carries the v3
/// fields (emissive strength, packed-ORM flag, IOR, transmission, alpha cutoff). Version 5
/// appends the v4 thin film. Version 6 appends the v5 weather response. Version 7 appends the v6
/// subsurface scattering. Version 8 appends the v7 transmission roughness. Version 9 appends the v8
/// specular and sheen blocks. Version 10 appends the v9 real-world tile size, baked card-map
/// slots, and mesh-blend width. Version 11 appends the silhouette-POM block (ADR-16683). Version 12
/// appends the weathering block and bent-normal map (ADR-16670).
/// [`CookedStandardMaterial::from_postcard`] also reads versions 11, 10, 9, 8, 7, 6, 5 and 4 (every
/// pak shipped so far), which migrate with no weathering and no bent normal, no silhouette block, no
/// physical size, no card-map slots, no mesh blend, the default dielectric reflectance and no sheen,
/// clear glass, no subsurface scattering, the default weather response (and, from 4, no film).
/// Loaders reject every other value so the cooker rebuilds the cache instead of surfacing a decode
/// error.
pub const COOKED_MATERIAL_VERSION: u32 = 12;

/// An older cooked version: its body is the current one without the trailing film, weather,
/// subsurface, roughness, specular, sheen, physical size, card-map slots, mesh-blend
/// width, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_FILM: u32 = 4;

/// An older cooked version: its body is the current one without the trailing weather, subsurface,
/// roughness, specular, sheen, physical size, card-map slots, mesh-blend
/// width, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_WEATHER: u32 = 5;

/// An older cooked version: its body is the current one without the trailing subsurface, roughness,
/// specular, sheen, physical size, card-map slots, mesh-blend
/// width, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_SUBSURFACE: u32 = 6;

/// An older cooked version: its body is the current one without the trailing roughness, specular,
/// sheen, physical size, card-map slots, mesh-blend
/// width, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_ROUGHNESS: u32 = 7;

/// An older cooked version: its body is the current one without the trailing specular, sheen,
/// physical size, card-map slots, mesh-blend width, silhouette-POM block, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_SPECULAR: u32 = 8;

/// An older cooked version: its body is the current one without the trailing physical size,
/// card-map slots, mesh-blend width, silhouette-POM block, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_V9_EXTRAS: u32 = 9;

/// An older cooked version: its body is the current one without the trailing silhouette-POM
/// block, weathering and bent normal.
const COOKED_MATERIAL_VERSION_NO_SILHOUETTE: u32 = 10;

/// The previous cooked version: its body is the current one without the trailing weathering and
/// bent normal.
const COOKED_MATERIAL_VERSION_NO_WEATHERING: u32 = 11;

/// Maximum masked overlay layers (paint, dust, wear, wetness) in the standard shader.
pub const MAX_MATERIAL_LAYERS: usize = 4;

/// Convert a material's physical tile size in millimetres (`[width_mm, height_mm]`) into a
/// world-space UV scale in tiles per metre (`[1000 / width_mm, 1000 / height_mm]`), for
/// world-aligned or triplanar texture projections on geometry in metres (ADR-15974).
///
/// A 500 mm × 500 mm material produces `[2.0, 2.0]`, so a 1 m × 1 m world-aligned plane spans
/// `0.0..=2.0` in U and V and tiles exactly twice in each direction.
///
/// Returns `None` when either component is non-finite, zero, negative, or so small that its
/// reciprocal overflows `f32`.
#[must_use]
pub fn real_size_mm_to_uv_scale(size_mm: [f32; 2]) -> Option<[f32; 2]> {
    let [w, h] = size_mm;
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
        return None;
    }
    let scale = [1000.0 / w, 1000.0 / h];
    (scale[0].is_finite() && scale[1].is_finite()).then_some(scale)
}

/// Authored material asset on disk.
///
/// [`Serialize`] omits empty optionals only for human-readable formats. Postcard
/// is positional, so the binary form always writes every field.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct MaterialAssetRon {
    /// Format version.
    pub format_version: u32,
    /// Display name.
    #[serde(default)]
    pub name: Option<String>,
    /// `Standard` or a custom shader asset id.
    pub shader: MaterialShaderRef,
    /// Base PBR parameters.
    pub base: StandardMaterialParams,
    /// Optional clearcoat extension.
    #[serde(default)]
    pub clearcoat: Option<ClearcoatParams>,
    /// Optional anisotropy extension.
    #[serde(default)]
    pub anisotropy: Option<AnisotropyParams>,
    /// Up to four masked overlay layers.
    #[serde(default)]
    pub layers: Vec<MaterialLayer>,
    /// Render state overrides.
    #[serde(default)]
    pub render_state: MaterialRenderState,
    /// Optional parent material for instance overrides.
    #[serde(default)]
    pub parent: Option<AssetId>,
    /// Detail maps, clearcoat-adjacent response, parallax, and edge wear (v2).
    ///
    /// Absent on a v1 file until [`migrate_material_v1_to_v2`] runs.
    #[serde(default)]
    pub hard_surface: Option<HardSurfaceParams>,
    /// Thin-dielectric transmission and volume absorption (v3; glTF
    /// `KHR_materials_transmission` and `KHR_materials_volume`). `None` is opaque.
    #[serde(default)]
    pub transmission: Option<TransmissionParams>,
    /// Thin-film interference over the base specular (v4; glTF `KHR_materials_iridescence`).
    /// `None` is no film.
    #[serde(default)]
    pub thin_film: Option<ThinFilmParams>,
    /// How rain and snow change this material (v5; spec 99 § 6.2). `None` is the default
    /// response: porosity from roughness and metallic, full wetness and snow, no puddles.
    #[serde(default)]
    pub weather: Option<MaterialWeatherParams>,
    /// Screen-space subsurface scattering of the diffuse light (v6). `None` is no scattering.
    #[serde(default)]
    pub subsurface: Option<SubsurfaceParams>,
    /// How far a transmissive surface spreads what it shows behind it, perceptual roughness
    /// `0..=1` (v7, ADR-2075: frosted glass, a scuffed visor, ice). `None` and 0 are clear glass.
    /// It takes effect with [`Self::transmission`] above 0. It is separate from
    /// [`StandardMaterialParams::roughness`], which keeps shaping the reflection alone.
    #[serde(default)]
    pub transmission_roughness: Option<f32>,
    /// Dielectric specular reflectance scale and tint (v8; glTF `KHR_materials_specular`).
    /// `None` is the extension's defaults (factor 1, white), which is the plain `ior` response.
    #[serde(default)]
    pub specular: Option<SpecularParams>,
    /// Fabric sheen lobe (v8; glTF `KHR_materials_sheen`). `None` is no sheen.
    #[serde(default)]
    pub sheen: Option<SheenParams>,
    /// Physical real-world dimensions of one UV tile in millimeters `[width_mm, height_mm]`
    /// (v9, ADR-15797). Both components must be finite and strictly positive when present.
    /// `None` means no physical size is authored.
    #[serde(default)]
    pub real_size_mm: Option<[f32; 2]>,
    /// Optional baked card-map texture slots for hair, grass, fur and feather cards (v9,
    /// ADR-15797): T2 card strand and T3 flow. T0 color+alpha reuses
    /// [`StandardMaterialParams::base_color_map`] and T1 normal XY reuses
    /// [`StandardMaterialParams::normal_map`]. `None` when not a mapped card material.
    #[serde(default)]
    pub card_maps: Option<CardMapSlots>,
    /// Screen-space blend width in pixels (v9, ADR-16524). `None` and `0` do not blend.
    /// `1..=16` is the width. A value above 16 is rejected.
    #[serde(default)]
    pub mesh_blend_px: Option<u32>,
    /// Silhouette-clipped parallax occlusion (v9, ADR-16683). `None` keeps the previous
    /// march: desktop profiles still displace when the height scale is set, with the default
    /// 12 m / 24 m fade, and mobile and web stay on the geometric surface until `opt_in`.
    #[serde(default)]
    pub silhouette_pom: Option<SilhouettePomParams>,
    /// Runtime wear, dirt and dust over the base surface (v9; glTF `extras.regia_weathering`).
    /// `None`, or a block without a mask, draws the base surface.
    #[serde(default)]
    pub weathering: Option<WeatheringParams>,
    /// Bent-normal map (v9; glTF `extras.regia_bent_normal`): tangent space, +Y, linear, on the
    /// base UV, the same convention as the normal map. The direction is the mean unoccluded one;
    /// with the occlusion map it forms the cone that occludes reflections. `None` keeps the
    /// occlusion map's scalar response.
    #[serde(default)]
    pub bent_normal_map: Option<TextureSlot>,
}

/// Runtime weathering of a standard material, v9 (glTF `extras.regia_weathering`).
///
/// The mask is a linear 8-bit texture on the base UV. Each channel times its scalar is the weight
/// of one layer, applied in this order:
///
/// | Mask channel | Scalar | Layer |
/// |---|---|---|
/// | R, edge wear | [`Self::wear`] | bare metal: [`WornSurfaceParams::metal_color`], metallic 1 |
/// | G, cavity dirt | [`Self::dirt`] | grime: [`WornSurfaceParams::grime_color`], metallic 0 |
/// | B, dust | [`Self::age`] | dust: [`WornSurfaceParams::dust_color`], metallic 0 |
///
/// A is reserved and ignored. With all three scalars 0 the surface is the authored one. The
/// scalars are the material's defaults; a game overrides them per entity at run time.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct WeatheringParams {
    /// Edge-wear strength, `0..=1`; scales the mask's R.
    #[serde(default)]
    pub wear: f32,
    /// Dust strength, `0..=1`; scales the mask's B.
    #[serde(default)]
    pub age: f32,
    /// Cavity-dirt strength, `0..=1`; scales the mask's G.
    #[serde(default)]
    pub dirt: f32,
    /// The mask texture. Without it the block draws nothing.
    #[serde(default)]
    pub mask: Option<TextureSlot>,
    /// What the three layers look like.
    #[serde(default)]
    pub worn: WornSurfaceParams,
}

/// Look of the three weathering layers ([`WeatheringParams::worn`]), v9. Colours are linear RGB
/// `0..=1`, roughness is perceptual `0..=1`. The defaults are bare steel, dark grime and pale dust.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WornSurfaceParams {
    /// Reflectance of the bare metal under worn edges.
    pub metal_color: [f32; 3],
    /// Base colour of the grime in cavities.
    pub grime_color: [f32; 3],
    /// Base colour of the settled dust.
    pub dust_color: [f32; 3],
    /// Roughness of the bare metal.
    pub worn_roughness: f32,
    /// Roughness of the grime.
    pub grime_roughness: f32,
    /// Roughness of the dust.
    pub dust_roughness: f32,
}

impl WornSurfaceParams {
    /// Bare steel, dark grime and pale dust.
    pub const DEFAULT: Self = Self {
        metal_color: [0.56, 0.57, 0.58],
        grime_color: [0.03, 0.025, 0.02],
        dust_color: [0.35, 0.3, 0.24],
        worn_roughness: 0.35,
        grime_roughness: 0.85,
        dust_roughness: 0.95,
    };
}

impl Default for WornSurfaceParams {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl WeatheringParams {
    /// The first value outside `0..=1` (or not finite), with its name.
    fn invalid_param(&self) -> Option<(&'static str, f32)> {
        let worn = &self.worn;
        let scalars = [
            ("weathering_wear", self.wear),
            ("weathering_age", self.age),
            ("weathering_dirt", self.dirt),
            ("weathering_worn_roughness", worn.worn_roughness),
            ("weathering_grime_roughness", worn.grime_roughness),
            ("weathering_dust_roughness", worn.dust_roughness),
        ];
        let colors = [
            ("weathering_metal_color", worn.metal_color),
            ("weathering_grime_color", worn.grime_color),
            ("weathering_dust_color", worn.dust_color),
        ];
        scalars
            .into_iter()
            .chain(colors.into_iter().flat_map(|(name, c)| c.map(|v| (name, v))))
            .find(|(_, v)| !(0.0..=1.0).contains(v))
    }
}

/// Dielectric specular response authored with `KHR_materials_specular`, v8.
///
/// The dielectric F0 is `min(((ior − 1) / (ior + 1))² · color · color_map.rgb, 1) · factor ·
/// factor_map.a`, and the grazing reflectance F90 is `factor · factor_map.a`; a metal keeps its
/// base-colour F0. The defaults are the extension's, so a block with no field set draws as no block.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SpecularParams {
    /// Strength of the dielectric reflection (`specularFactor`); 0 removes it, 1 is the `ior`
    /// response. The extension allows values above 1 (F0 still clamps at 1).
    #[serde(default = "default_specular_factor")]
    pub factor: f32,
    /// Strength texture, read from A and multiplied into [`Self::factor`] (`specularTexture`).
    #[serde(default)]
    pub factor_map: Option<TextureSlot>,
    /// Tint of the dielectric F0, linear RGB (`specularColorFactor`).
    #[serde(default = "default_white")]
    pub color: [f32; 3],
    /// Tint texture, sRGB RGB multiplied into [`Self::color`] (`specularColorTexture`).
    #[serde(default)]
    pub color_map: Option<TextureSlot>,
}

fn default_specular_factor() -> f32 {
    1.0
}

impl Default for SpecularParams {
    fn default() -> Self {
        Self {
            factor: default_specular_factor(),
            factor_map: None,
            color: default_white(),
            color_map: None,
        }
    }
}

impl SpecularParams {
    /// This block changes nothing: factor 1, white tint, no textures.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Fabric sheen authored with `KHR_materials_sheen`, v8: a soft retro-reflective lobe over the
/// base layer.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct SheenParams {
    /// Sheen tint, linear RGB `0..=1` (`sheenColorFactor`). Black is no sheen.
    #[serde(default)]
    pub color: [f32; 3],
    /// Tint texture, sRGB RGB multiplied into [`Self::color`] (`sheenColorTexture`).
    #[serde(default)]
    pub color_map: Option<TextureSlot>,
    /// Perceptual roughness of the lobe, `0..=1` (`sheenRoughnessFactor`).
    #[serde(default)]
    pub roughness: f32,
    /// Roughness texture, read from A and multiplied into [`Self::roughness`]
    /// (`sheenRoughnessTexture`).
    #[serde(default)]
    pub roughness_map: Option<TextureSlot>,
}

impl Default for SheenParams {
    fn default() -> Self {
        Self {
            color: [0.0; 3],
            color_map: None,
            roughness: 0.0,
            roughness_map: None,
        }
    }
}

impl SheenParams {
    /// The block draws a sheen lobe: a non-black tint, or a tint texture that supplies one.
    #[must_use]
    pub fn is_on(&self) -> bool {
        self.color_map.is_some() || self.color.iter().any(|&c| c > 0.0)
    }
}

/// Optional baked card-map texture slots (v9, ADR-15797).
///
/// Follows the four-texture card export contract:
/// - **T0** (color + alpha, sRGB RGB / linear A): reuses
///   [`StandardMaterialParams::base_color_map`].
/// - **T1** (normal XY, linear): reuses [`StandardMaterialParams::normal_map`].
/// - **T2** (card strand, linear RGBA: R root-to-tip, G optical depth, B strand ID,
///   A perceptual roughness): [`Self::strand_map`].
/// - **T3** (tangent-space flow XY, linear, `encoded = direction * 0.5 + 0.5`):
///   [`Self::flow_map`].
///
/// Empty slots are omitted from `.material.ron`; postcard always writes every field.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
pub struct CardMapSlots {
    /// T2 packed linear RGBA card strand map (R root-to-tip, G optical depth, B strand ID,
    /// A perceptual roughness).
    #[serde(default)]
    pub strand_map: Option<TextureSlot>,
    /// T3 linear XY tangent-space flow direction map (`encoded = direction * 0.5 + 0.5`).
    #[serde(default)]
    pub flow_map: Option<TextureSlot>,
}

fn default_pom_fade_start() -> f32 {
    12.0
}

fn default_pom_fade_end() -> f32 {
    24.0
}

/// Distance fade, mobile opt-in, silhouette clip and curvature cook opt-in for parallax occlusion
/// (ADR-16683, ADR-16822).
///
/// The height map, scale and step counts stay on [`ParallaxParams`]. This block adds the clip and
/// the optional cook-time curvature fit. A fade of `(0, 0)` means 12 m and 24 m. A negative
/// `fade_end` leaves the relief on at every distance. `opt_in` is what mobile and web profiles
/// read; desktop profiles from Medium upward march whenever the parallax scale is set.
/// `compute_curvature` is stored for tools; the cook does not read it, because a mesh is cooked
/// without loading the materials assigned to it. The mesh's import settings hold the option that
/// fits `CURVATURE`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SilhouettePomParams {
    /// Distance in metres where the relief starts to fade.
    #[serde(default = "default_pom_fade_start")]
    pub fade_start: f32,
    /// Distance in metres where the relief is off. Negative skips the distance fade.
    #[serde(default = "default_pom_fade_end")]
    pub fade_end: f32,
    /// March on mobile and web, which leave the profile flag off.
    #[serde(default)]
    pub opt_in: bool,
    /// Also reject a hit where the height map's green channel is below one half.
    #[serde(default)]
    pub clip_mask: bool,
    /// Wish for a per-vertex `CURVATURE` fit on meshes using this material (ADR-16822). Stored
    /// only: the mesh's import settings decide the fit. Default `false`.
    #[serde(default)]
    pub compute_curvature: bool,
}

impl Default for SilhouettePomParams {
    fn default() -> Self {
        Self {
            fade_start: default_pom_fade_start(),
            fade_end: default_pom_fade_end(),
            opt_in: false,
            clip_mask: false,
            compute_curvature: false,
        }
    }
}

/// Which measured or authored diffusion profile a material's light scatters with, v6.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubsurfaceProfileKind {
    /// Human skin: the six Gaussians of d'Eon & Luebke 2007 (red reaches furthest).
    #[default]
    Skin,
    /// Leaves and thin plant tissue: an authored two-Gaussian mixture (green reaches furthest).
    Foliage,
}

/// Light scattering under the surface (skin, leaves), v6: the diffuse lighting spreads over
/// [`Self::radius`] on screen and the albedo is applied after it, so texture detail stays sharp.
///
/// `specs/13` § 7 and `book/agents/subsurface.md` describe the frame side. A material with this
/// block draws without it where the frame cannot scatter (no render profile asks for it, MSAA, a
/// frame without an HDR target).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubsurfaceParams {
    /// The diffusion profile.
    #[serde(default)]
    pub profile: SubsurfaceProfileKind,
    /// Reach of the scattering in millimeters on a world in meters. `0` takes the profile's
    /// measured or authored reach.
    #[serde(default)]
    pub radius: f32,
    /// Share of the light that scatters per channel, `0..=1` (linear RGB). The rest stays where
    /// it landed; black is no scattering.
    #[serde(default = "default_white")]
    pub tint: [f32; 3],
}

impl Default for SubsurfaceParams {
    fn default() -> Self {
        Self {
            profile: SubsurfaceProfileKind::Skin,
            radius: 0.0,
            tint: default_white(),
        }
    }
}

/// How the weather changes a material (spec 99 § 6.2), v5. Every field has the default
/// response's value, so `weather: Some(())` is the same as no block.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub struct MaterialWeatherParams {
    /// Porosity `0..=1`: how much a wet surface darkens. `None` derives it from roughness and
    /// metallic (`(1 - metallic) · clamp((roughness - 0.25) / 0.5, 0, 1)`).
    #[serde(default)]
    pub porosity: Option<f32>,
    /// Scales the wetness, `0..=1` (0: rain never wets it).
    #[serde(default = "default_weather_scale")]
    pub wet: f32,
    /// Scales the snow cover, `0..=1` (0: snow never settles on it).
    #[serde(default = "default_weather_scale")]
    pub snow: f32,
    /// Flat, upward parts of this material may hold puddles.
    #[serde(default)]
    pub puddles: bool,
}

impl Default for MaterialWeatherParams {
    fn default() -> Self {
        Self {
            porosity: None,
            wet: default_weather_scale(),
            snow: default_weather_scale(),
            puddles: false,
        }
    }
}

fn default_weather_scale() -> f32 {
    1.0
}

impl MaterialWeatherParams {
    /// Every value finite and in `0..=1`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let unit = |v: f32| (0.0..=1.0).contains(&v);
        self.porosity.is_none_or(unit) && unit(self.wet) && unit(self.snow)
    }
}

/// A thin dielectric film over the base specular (soap film, oil slick, beetle shell, bird
/// feather), v4: the reflected colour shifts with the view angle and the film's thickness.
///
/// The fields and their defaults are `KHR_materials_iridescence`'s. The film covers
/// `factor × factor_map.r` of the surface and is
/// `mix(thickness_min, thickness_max, thickness_map.g)` nanometres thick;
/// without a thickness map it is [`Self::thickness_max`] thick everywhere.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ThinFilmParams {
    /// Share of the surface the film covers, `0..=1` (`iridescenceFactor`). `0` is no film.
    #[serde(default)]
    pub factor: f32,
    /// Coverage texture, read from R and multiplied into [`Self::factor`] (`iridescenceTexture`).
    #[serde(default)]
    pub factor_map: Option<TextureSlot>,
    /// Index of refraction of the film (`iridescenceIor`).
    #[serde(default = "default_film_ior")]
    pub ior: f32,
    /// Thickness in nanometres where the thickness map reads 0
    /// (`iridescenceThicknessMinimum`).
    #[serde(default = "default_film_thickness_min")]
    pub thickness_min: f32,
    /// Thickness in nanometres where the thickness map reads 1, and everywhere without a map
    /// (`iridescenceThicknessMaximum`).
    #[serde(default = "default_film_thickness_max")]
    pub thickness_max: f32,
    /// Thickness texture, read from G (`iridescenceThicknessTexture`).
    #[serde(default)]
    pub thickness_map: Option<TextureSlot>,
}

impl Default for ThinFilmParams {
    fn default() -> Self {
        Self {
            factor: 0.0,
            factor_map: None,
            ior: default_film_ior(),
            thickness_min: default_film_thickness_min(),
            thickness_max: default_film_thickness_max(),
            thickness_map: None,
        }
    }
}

fn default_film_ior() -> f32 {
    1.3
}

fn default_film_thickness_min() -> f32 {
    100.0
}

fn default_film_thickness_max() -> f32 {
    400.0
}

/// Light passing through a dielectric surface (glass, visors, ice), v3.
///
/// The transmitted light is tinted by the base colour (glTF transmission) and, inside the
/// volume, by `attenuation_color` per `attenuation_distance` over `thickness` metres
/// (Beer–Lambert, `KHR_materials_volume`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TransmissionParams {
    /// Fraction of light transmitted, `0..=1`.
    #[serde(default)]
    pub factor: f32,
    /// Thickness of the volume behind the surface, metres. `0` is a thin wall (no absorption).
    #[serde(default)]
    pub thickness: f32,
    /// Colour white light has after travelling [`Self::attenuation_distance`] (linear RGB).
    #[serde(default = "default_white")]
    pub attenuation_color: [f32; 3],
    /// Distance at which light reaches [`Self::attenuation_color`], metres. `0` or less means
    /// infinite (no absorption).
    #[serde(default)]
    pub attenuation_distance: f32,
}

impl Default for TransmissionParams {
    fn default() -> Self {
        Self {
            factor: 0.0,
            thickness: 0.0,
            attenuation_color: default_white(),
            attenuation_distance: 0.0,
        }
    }
}

fn default_white() -> [f32; 3] {
    [1.0, 1.0, 1.0]
}

fn default_ior() -> f32 {
    1.5
}

/// Hard-surface response authored on top of the standard material.
///
/// The v1 → v2 migrator inserts [`HardSurfaceParams::default`], which turns on
/// energy-conserving multi-scatter and specular occlusion and leaves detail,
/// parallax, and edge wear off. A partial v2 document that names `hard_surface`
/// but omits the bools gets the same defaults (`true`), because a bare `bool`
/// with `#[serde(default)]` would otherwise deserialise as `false`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HardSurfaceParams {
    /// Tiling detail maps. `None` disables them.
    #[serde(default)]
    pub detail: Option<DetailMapParams>,
    /// Parallax occlusion mapping. `None` disables it (the profile gate is separate).
    #[serde(default)]
    pub parallax: Option<ParallaxParams>,
    /// Curvature or ambient-occlusion edge wear. `None` disables it.
    #[serde(default)]
    pub edge_wear: Option<EdgeWearParams>,
    /// Energy-conserving multi-scatter specular (Fdez-Agüera, Kulla & Conty).
    #[serde(default = "default_true")]
    pub multi_scatter: bool,
    /// Specular occlusion derived from ambient occlusion (Lagarde & de Rousiers).
    #[serde(default = "default_true")]
    pub specular_occlusion: bool,
}

impl Default for HardSurfaceParams {
    fn default() -> Self {
        Self {
            detail: None,
            parallax: None,
            edge_wear: None,
            multi_scatter: true,
            specular_occlusion: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_one() -> f32 {
    1.0
}

fn default_detail_uv_scale() -> [f32; 2] {
    [4.0, 4.0]
}

fn default_pom_scale() -> f32 {
    0.04
}

fn default_min_steps() -> u32 {
    4
}

fn default_max_steps() -> u32 {
    16
}

fn default_edge_tint() -> [f32; 3] {
    [0.75, 0.76, 0.78]
}

fn default_edge_bias() -> f32 {
    0.5
}

fn default_edge_contrast() -> f32 {
    4.0
}

/// Tiling detail albedo, normal, and roughness blended over the base.
///
/// Albedo is a mid-grey (0.5) multiply. `fade_end == 0` disables distance fade.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DetailMapParams {
    /// Detail albedo. RGB is centred on 0.5; the shader multiplies by two.
    #[serde(default)]
    pub albedo: Option<TextureSlot>,
    /// Detail normal, tangent space.
    #[serde(default)]
    pub normal: Option<TextureSlot>,
    /// Detail roughness, linear 0..1.
    #[serde(default)]
    pub roughness: Option<TextureSlot>,
    /// Blend mask. White applies the detail at full strength.
    #[serde(default)]
    pub mask: Option<TextureSlot>,
    /// Detail UV scale relative to the base UV (after parallax).
    #[serde(default = "default_detail_uv_scale")]
    pub uv_scale: [f32; 2],
    /// Albedo blend strength.
    #[serde(default = "default_one")]
    pub albedo_strength: f32,
    /// Normal blend strength (whiteout blend).
    #[serde(default = "default_one")]
    pub normal_strength: f32,
    /// Roughness blend strength.
    #[serde(default = "default_one")]
    pub roughness_strength: f32,
    /// Camera distance where the detail weight is still 1.
    #[serde(default)]
    pub fade_start: f32,
    /// Camera distance where the detail weight reaches 0. `0` disables the fade.
    #[serde(default)]
    pub fade_end: f32,
}

impl Default for DetailMapParams {
    fn default() -> Self {
        Self {
            albedo: None,
            normal: None,
            roughness: None,
            mask: None,
            uv_scale: default_detail_uv_scale(),
            albedo_strength: 1.0,
            normal_strength: 1.0,
            roughness_strength: 1.0,
            fade_start: 0.0,
            fade_end: 0.0,
        }
    }
}

/// Parallax occlusion mapping for panel lines and bolts.
///
/// The shader caps the march at 16 steps. Authored `max_steps` above that is
/// clamped at upload, not rejected here. Height is 1 at the geometric surface
/// (no offset) and 0 at maximum depth. The renderer also requires the desktop
/// High/Ultra profile gate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParallaxParams {
    /// Height map. R = 1 is the geometric surface.
    #[serde(default)]
    pub height_map: Option<TextureSlot>,
    /// Depth scale in UV units.
    #[serde(default = "default_pom_scale")]
    pub scale: f32,
    /// Steps when the view faces the surface.
    #[serde(default = "default_min_steps")]
    pub min_steps: u32,
    /// Steps at grazing angles, before the shader's cap of 16.
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
}

impl Default for ParallaxParams {
    fn default() -> Self {
        Self {
            height_map: None,
            scale: default_pom_scale(),
            min_steps: default_min_steps(),
            max_steps: default_max_steps(),
        }
    }
}

/// Channel the edge-wear mask is read from. Nothing is baked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeWearSource {
    /// Curvature map: 0.5 is flat, greater than 0.5 is convex.
    #[default]
    Curvature,
    /// Ambient occlusion: high values are exposed edges.
    Ao,
}

/// Edge wear driven by a curvature or ambient-occlusion channel.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeWearParams {
    /// Which channel supplies the mask.
    #[serde(default)]
    pub source: EdgeWearSource,
    /// Curvature texture when [`source`](Self::source) is [`EdgeWearSource::Curvature`].
    #[serde(default)]
    pub curvature_map: Option<TextureSlot>,
    /// Mask strength. `0` disables the effect.
    #[serde(default = "default_one")]
    pub intensity: f32,
    /// Added to roughness where the mask is 1. Negative values polish the edge.
    #[serde(default)]
    pub roughness_bias: f32,
    /// Added to metallic where the mask is 1 (paint chipping toward bare metal).
    #[serde(default)]
    pub metallic_bias: f32,
    /// Albedo mixed in where the mask is 1.
    #[serde(default = "default_edge_tint")]
    pub tint: [f32; 3],
    /// Sample value treated as zero wear (0.5 for a centred curvature map).
    #[serde(default = "default_edge_bias")]
    pub bias: f32,
    /// Contrast applied after the bias.
    #[serde(default = "default_edge_contrast")]
    pub contrast: f32,
}

impl Default for EdgeWearParams {
    fn default() -> Self {
        Self {
            source: EdgeWearSource::Curvature,
            curvature_map: None,
            intensity: 1.0,
            roughness_bias: 0.0,
            metallic_bias: 0.0,
            tint: default_edge_tint(),
            bias: default_edge_bias(),
            contrast: default_edge_contrast(),
        }
    }
}

/// Shader selection.
///
/// Written as `standard` / `custom(asset_id)` (the v1 wire spelling every saved material uses);
/// the frozen example in `docs/formats/material.example.ron` spells them `Standard` / `Custom`,
/// which is accepted too.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterialShaderRef {
    /// Built-in metallic-roughness standard shader.
    #[serde(alias = "Standard")]
    Standard,
    /// Custom WGSL shader asset.
    #[serde(alias = "Custom")]
    Custom(AssetId),
}

/// Shared PBR parameters for base and layers.
///
/// Texture slots are omitted from `.material.ron` when absent. The postcard form
/// always writes them.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct StandardMaterialParams {
    /// Base colour factor (linear RGBA).
    #[serde(default = "default_base_color")]
    pub base_color: [f32; 4],
    /// Metallic factor.
    #[serde(default)]
    pub metallic: f32,
    /// Perceptual roughness.
    #[serde(default = "default_roughness")]
    pub roughness: f32,
    /// Normal map texture path or asset id string (resolved at cook).
    #[serde(default)]
    pub normal_map: Option<TextureSlot>,
    /// ORM packed map (occlusion R, roughness G, metallic B).
    #[serde(default)]
    pub orm_map: Option<TextureSlot>,
    /// Base colour texture.
    #[serde(default)]
    pub base_color_map: Option<TextureSlot>,
    /// Emissive colour factor.
    #[serde(default)]
    pub emissive: [f32; 3],
    /// Emissive texture.
    #[serde(default)]
    pub emissive_map: Option<TextureSlot>,
    /// Emissive scale (`KHR_materials_emissive_strength`), v3: luminance is
    /// `emissive × emissive_strength × texture` in nits.
    #[serde(default = "default_one")]
    pub emissive_strength: f32,
    /// [`Self::orm_map`] also carries the glTF metallic-roughness channels: G scales
    /// [`Self::roughness`] and B scales [`Self::metallic`] (glTF 2.0 § 3.9.2), v3. `false` reads
    /// occlusion only.
    #[serde(default = "default_true")]
    pub orm_packed: bool,
    /// Index of refraction of the dielectric (`KHR_materials_ior`), v3. Sets the normal-incidence
    /// reflectance `((ior − 1) / (ior + 1))²`; 1.5 is the glTF default (0.04).
    #[serde(default = "default_ior")]
    pub ior: f32,
}

fn default_base_color() -> [f32; 4] {
    [1.0, 1.0, 1.0, 1.0]
}

fn default_roughness() -> f32 {
    1.0
}

/// One masked overlay layer (terrain paint / wear / wetness).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct MaterialLayer {
    /// Layer label (paint, dust, wear, wetness, ...).
    pub name: String,
    /// Blend mask texture (single channel or alpha).
    pub mask: TextureSlot,
    /// Layer albedo tint.
    #[serde(default = "default_base_color")]
    pub base_color: [f32; 4],
    /// Layer roughness multiplier.
    #[serde(default = "default_roughness")]
    pub roughness: f32,
    /// Layer metallic multiplier.
    #[serde(default)]
    pub metallic: f32,
    /// Optional triplanar mapping for this layer.
    #[serde(default)]
    pub triplanar: bool,
    /// Optional normal map for the layer.
    #[serde(default)]
    pub normal_map: Option<TextureSlot>,
}

/// Texture reference by project-relative path or cooked id.
///
/// In `.material.ron` (and any other human-readable format) this is a bare
/// string, matching the frozen v1 example: a string that parses as a GUID is
/// [`TextureSlot::Asset`], anything else is [`TextureSlot::Path`]. A project
/// path must not be a bare GUID.
///
/// In postcard the slot is an externally tagged enum. Variant order is the
/// discriminant (`Path` = 0, `Asset` = 1) and must not change.
#[derive(Clone, Debug, PartialEq)]
pub enum TextureSlot {
    /// Path under `assets/`.
    Path(String),
    /// Already-imported texture asset.
    Asset(AssetId),
}

/// Postcard form of [`TextureSlot`]. Discriminant order is load-bearing.
#[derive(Serialize, Deserialize)]
enum TextureSlotBin {
    Path(String),
    Asset(AssetId),
}

impl Serialize for TextureSlot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            match self {
                TextureSlot::Path(path) => serializer.serialize_str(path),
                TextureSlot::Asset(id) => serializer.collect_str(id),
            }
        } else {
            let bin = match self {
                TextureSlot::Path(path) => TextureSlotBin::Path(path.clone()),
                TextureSlot::Asset(id) => TextureSlotBin::Asset(*id),
            };
            bin.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for TextureSlot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let text = String::deserialize(deserializer)?;
            Ok(texture_slot_from_text(&text))
        } else {
            Ok(match TextureSlotBin::deserialize(deserializer)? {
                TextureSlotBin::Path(path) => TextureSlot::Path(path),
                TextureSlotBin::Asset(id) => TextureSlot::Asset(id),
            })
        }
    }
}

/// A GUID string is an asset id. Every other string is a project-relative path.
fn texture_slot_from_text(text: &str) -> TextureSlot {
    match AssetId::from_str(text) {
        Ok(id) => TextureSlot::Asset(id),
        Err(_) => TextureSlot::Path(text.to_owned()),
    }
}

/// Clearcoat BRDF extension parameters.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ClearcoatParams {
    /// Clearcoat strength 0..1.
    pub factor: f32,
    /// Clearcoat roughness.
    pub roughness: f32,
    /// Optional clearcoat normal map.
    #[serde(default)]
    pub normal_map: Option<TextureSlot>,
}

/// Anisotropic specular extension.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnisotropyParams {
    /// Anisotropy strength -1..1.
    pub strength: f32,
    /// Direction in tangent space (xy).
    pub direction: [f32; 2],
}

/// Raster state overrides carried into the cooked material.
///
/// `cull_mode: Some(None)` is glTF's `doubleSided`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct MaterialRenderState {
    /// Alpha mode.
    #[serde(default)]
    pub alpha_mode: AlphaMode,
    /// Cull mode override.
    #[serde(default)]
    pub cull_mode: Option<CullMode>,
    /// Depth write override.
    #[serde(default)]
    pub depth_write: Option<bool>,
    /// Render queue offset.
    #[serde(default)]
    pub queue_offset: i32,
    /// Coverage below which [`AlphaMode::Mask`] discards (glTF `alphaCutoff`), v3.
    #[serde(default = "default_alpha_cutoff")]
    pub alpha_cutoff: f32,
}

impl Default for MaterialRenderState {
    fn default() -> Self {
        Self {
            alpha_mode: AlphaMode::default(),
            cull_mode: None,
            depth_write: None,
            queue_offset: 0,
            alpha_cutoff: default_alpha_cutoff(),
        }
    }
}

fn default_alpha_cutoff() -> f32 {
    0.5
}

/// Alpha blending mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlphaMode {
    /// Opaque surface.
    #[default]
    Opaque,
    /// Alpha cutout.
    Mask,
    /// Alpha blend.
    Blend,
}

/// Face culling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CullMode {
    /// Cull back faces.
    Back,
    /// Cull front faces.
    Front,
    /// No culling.
    None,
}

/// `.material.ron` drops `None` so files stay small. Postcard cannot skip a field.
fn serialize_optional_field<S, T>(
    state: &mut S,
    human_readable: bool,
    name: &'static str,
    value: &Option<T>,
) -> Result<(), S::Error>
where
    S: SerializeStruct,
    T: Serialize,
{
    if human_readable && value.is_none() {
        state.skip_field(name)
    } else {
        state.serialize_field(name, value)
    }
}

/// `.material.ron` drops an empty layer list. Postcard always writes it.
fn serialize_vec_field<S, T>(
    state: &mut S,
    human_readable: bool,
    name: &'static str,
    value: &[T],
) -> Result<(), S::Error>
where
    S: SerializeStruct,
    T: Serialize,
{
    if human_readable && value.is_empty() {
        state.skip_field(name)
    } else {
        state.serialize_field(name, value)
    }
}

impl Serialize for MaterialAssetRon {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("MaterialAssetRon", 23)?;
        state.serialize_field("format_version", &self.format_version)?;
        serialize_optional_field(&mut state, human_readable, "name", &self.name)?;
        state.serialize_field("shader", &self.shader)?;
        state.serialize_field("base", &self.base)?;
        serialize_optional_field(&mut state, human_readable, "clearcoat", &self.clearcoat)?;
        serialize_optional_field(&mut state, human_readable, "anisotropy", &self.anisotropy)?;
        serialize_vec_field(&mut state, human_readable, "layers", &self.layers)?;
        state.serialize_field("render_state", &self.render_state)?;
        serialize_optional_field(&mut state, human_readable, "parent", &self.parent)?;
        serialize_optional_field(&mut state, human_readable, "hard_surface", &self.hard_surface)?;
        serialize_optional_field(&mut state, human_readable, "transmission", &self.transmission)?;
        serialize_optional_field(&mut state, human_readable, "thin_film", &self.thin_film)?;
        serialize_optional_field(&mut state, human_readable, "weather", &self.weather)?;
        serialize_optional_field(&mut state, human_readable, "subsurface", &self.subsurface)?;
        serialize_optional_field(
            &mut state,
            human_readable,
            "transmission_roughness",
            &self.transmission_roughness,
        )?;
        serialize_optional_field(&mut state, human_readable, "specular", &self.specular)?;
        serialize_optional_field(&mut state, human_readable, "sheen", &self.sheen)?;
        serialize_optional_field(&mut state, human_readable, "real_size_mm", &self.real_size_mm)?;
        serialize_optional_field(&mut state, human_readable, "card_maps", &self.card_maps)?;
        serialize_optional_field(&mut state, human_readable, "mesh_blend_px", &self.mesh_blend_px)?;
        serialize_optional_field(&mut state, human_readable, "silhouette_pom", &self.silhouette_pom)?;
        serialize_optional_field(&mut state, human_readable, "weathering", &self.weathering)?;
        serialize_optional_field(
            &mut state,
            human_readable,
            "bent_normal_map",
            &self.bent_normal_map,
        )?;
        state.end()
    }
}

impl Serialize for WeatheringParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("WeatheringParams", 5)?;
        state.serialize_field("wear", &self.wear)?;
        state.serialize_field("age", &self.age)?;
        state.serialize_field("dirt", &self.dirt)?;
        serialize_optional_field(&mut state, human_readable, "mask", &self.mask)?;
        state.serialize_field("worn", &self.worn)?;
        state.end()
    }
}

impl Serialize for SpecularParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("SpecularParams", 4)?;
        state.serialize_field("factor", &self.factor)?;
        serialize_optional_field(&mut state, human_readable, "factor_map", &self.factor_map)?;
        state.serialize_field("color", &self.color)?;
        serialize_optional_field(&mut state, human_readable, "color_map", &self.color_map)?;
        state.end()
    }
}

impl Serialize for SheenParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("SheenParams", 4)?;
        state.serialize_field("color", &self.color)?;
        serialize_optional_field(&mut state, human_readable, "color_map", &self.color_map)?;
        state.serialize_field("roughness", &self.roughness)?;
        serialize_optional_field(&mut state, human_readable, "roughness_map", &self.roughness_map)?;
        state.end()
    }
}

impl Serialize for CardMapSlots {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("CardMapSlots", 2)?;
        serialize_optional_field(&mut state, human_readable, "strand_map", &self.strand_map)?;
        serialize_optional_field(&mut state, human_readable, "flow_map", &self.flow_map)?;
        state.end()
    }
}

impl Serialize for MaterialWeatherParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("MaterialWeatherParams", 4)?;
        serialize_optional_field(&mut state, human_readable, "porosity", &self.porosity)?;
        state.serialize_field("wet", &self.wet)?;
        state.serialize_field("snow", &self.snow)?;
        state.serialize_field("puddles", &self.puddles)?;
        state.end()
    }
}

impl Serialize for ThinFilmParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("ThinFilmParams", 6)?;
        state.serialize_field("factor", &self.factor)?;
        serialize_optional_field(&mut state, human_readable, "factor_map", &self.factor_map)?;
        state.serialize_field("ior", &self.ior)?;
        state.serialize_field("thickness_min", &self.thickness_min)?;
        state.serialize_field("thickness_max", &self.thickness_max)?;
        serialize_optional_field(&mut state, human_readable, "thickness_map", &self.thickness_map)?;
        state.end()
    }
}

impl Serialize for StandardMaterialParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("StandardMaterialParams", 11)?;
        state.serialize_field("base_color", &self.base_color)?;
        state.serialize_field("metallic", &self.metallic)?;
        state.serialize_field("roughness", &self.roughness)?;
        serialize_optional_field(&mut state, human_readable, "normal_map", &self.normal_map)?;
        serialize_optional_field(&mut state, human_readable, "orm_map", &self.orm_map)?;
        serialize_optional_field(&mut state, human_readable, "base_color_map", &self.base_color_map)?;
        state.serialize_field("emissive", &self.emissive)?;
        serialize_optional_field(&mut state, human_readable, "emissive_map", &self.emissive_map)?;
        state.serialize_field("emissive_strength", &self.emissive_strength)?;
        state.serialize_field("orm_packed", &self.orm_packed)?;
        state.serialize_field("ior", &self.ior)?;
        state.end()
    }
}

impl Serialize for MaterialLayer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("MaterialLayer", 7)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("mask", &self.mask)?;
        state.serialize_field("base_color", &self.base_color)?;
        state.serialize_field("roughness", &self.roughness)?;
        state.serialize_field("metallic", &self.metallic)?;
        state.serialize_field("triplanar", &self.triplanar)?;
        serialize_optional_field(&mut state, human_readable, "normal_map", &self.normal_map)?;
        state.end()
    }
}

impl Serialize for ClearcoatParams {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("ClearcoatParams", 3)?;
        state.serialize_field("factor", &self.factor)?;
        state.serialize_field("roughness", &self.roughness)?;
        serialize_optional_field(&mut state, human_readable, "normal_map", &self.normal_map)?;
        state.end()
    }
}

impl Serialize for MaterialRenderState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let human_readable = serializer.is_human_readable();
        let mut state = serializer.serialize_struct("MaterialRenderState", 5)?;
        state.serialize_field("alpha_mode", &self.alpha_mode)?;
        serialize_optional_field(&mut state, human_readable, "cull_mode", &self.cull_mode)?;
        serialize_optional_field(&mut state, human_readable, "depth_write", &self.depth_write)?;
        state.serialize_field("queue_offset", &self.queue_offset)?;
        state.serialize_field("alpha_cutoff", &self.alpha_cutoff)?;
        state.end()
    }
}

/// Cooked standard material payload (postcard in the cooked file).
///
/// The first postcard integer is [`version`](Self::version). It is not part of
/// `.material.ron`. Version 1 caches (whose first integer is
/// [`MaterialAssetRon::format_version`], always 1) are rejected by
/// [`CookedStandardMaterial::from_postcard`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CookedStandardMaterial {
    /// [`COOKED_MATERIAL_VERSION`].
    pub version: u32,
    /// Mirrored parameters ready for GPU upload (texture ids resolved).
    pub authored: MaterialAssetRon,
}

impl CookedStandardMaterial {
    /// Cook `authored` at [`COOKED_MATERIAL_VERSION`].
    pub fn new(authored: MaterialAssetRon) -> Self {
        Self {
            version: COOKED_MATERIAL_VERSION,
            authored,
        }
    }

    /// Serialize to postcard bytes (version integer, then the authored material).
    ///
    /// # Errors
    ///
    /// Returns a postcard error if the value exceeds postcard's size limits.
    pub fn to_postcard(&self) -> Result<Vec<u8>, postcard::Error> {
        postcard::to_allocvec(self)
    }

    /// Deserialize a cooked payload at [`COOKED_MATERIAL_VERSION`], or at version 11 (migrated to no
    /// weathering and no bent normal), 10 (also no silhouette block), 9 (also no physical size,
    /// card-map slots, or mesh blend), 8 (also default dielectric reflectance and no sheen), 7 (also
    /// clear glass), 6 (also no subsurface scattering), 5 (also the default weather response) or 4
    /// (also no film), and reject any other version.
    ///
    /// The version integer is checked before the rest of the blob, so a version-1
    /// cache (untagged texture slots) returns [`MaterialLoadError::UnsupportedVersion`]
    /// instead of postcard's `WontImplement`.
    ///
    /// # Errors
    ///
    /// * [`MaterialLoadError::UnsupportedVersion`] — the leading version is not current.
    /// * [`MaterialLoadError::Postcard`] — the bytes are not a current cooked payload.
    /// * [`MaterialLoadError::Invalid`] — the authored material fails validation.
    pub fn from_postcard(bytes: &[u8]) -> Result<Self, MaterialLoadError> {
        let (version, _) = postcard::take_from_bytes::<u32>(bytes)?;
        // Postcard is positional and the fields a version lacks are the last ones: the body is a
        // current one short of their `None` bytes.
        let missing_fields = match version {
            COOKED_MATERIAL_VERSION_NO_FILM => 12,
            COOKED_MATERIAL_VERSION_NO_WEATHER => 11,
            COOKED_MATERIAL_VERSION_NO_SUBSURFACE => 10,
            COOKED_MATERIAL_VERSION_NO_ROUGHNESS => 9,
            COOKED_MATERIAL_VERSION_NO_SPECULAR => 8,
            COOKED_MATERIAL_VERSION_NO_V9_EXTRAS => 6,
            COOKED_MATERIAL_VERSION_NO_SILHOUETTE => 3,
            COOKED_MATERIAL_VERSION_NO_WEATHERING => 2,
            _ => 0,
        };
        if missing_fields > 0 {
            let mut padded = Vec::with_capacity(bytes.len() + missing_fields);
            padded.extend_from_slice(bytes);
            padded.resize(bytes.len() + missing_fields, 0);
            // An old body that does not decode is no cook this build reads: a truncated one, or a
            // bare `.material.ron` postcard (its leading format version may read the same). Both
            // get the recook advice, as every other old version does.
            let Ok(mut cooked) = postcard::from_bytes::<Self>(&padded) else {
                return Err(MaterialLoadError::UnsupportedVersion {
                    found: version,
                    supported: COOKED_MATERIAL_VERSION,
                });
            };
            cooked.version = COOKED_MATERIAL_VERSION;
            // The authored document inside carries its own older format version, or a current one
            // with empty new fields: either way the chain brings it to the latest.
            cooked.authored.migrate_to_latest()?;
            cooked.authored.validate()?;
            return Ok(cooked);
        }
        if version != COOKED_MATERIAL_VERSION {
            return Err(MaterialLoadError::UnsupportedVersion {
                found: version,
                supported: COOKED_MATERIAL_VERSION,
            });
        }
        let cooked: Self = postcard::from_bytes(bytes)?;
        cooked.authored.validate()?;
        Ok(cooked)
    }
}

impl MaterialAssetRon {
    /// Parse from RON bytes using the built-in migration chain.
    ///
    /// The `format_version` field is peeked before the full deserialise, so a *newer* version is
    /// rejected even when its body no longer matches the current struct. RON's `IMPLICIT_SOME`
    /// extension is enabled so the frozen v1 example's bare optionals (`name: "x"` rather than
    /// `name: Some("x")`) load.
    pub fn from_ron(bytes: &[u8]) -> Result<Self, MaterialError> {
        Self::from_ron_with_steps(bytes, builtin_migrations())
    }

    /// Parse from RON bytes with a caller-supplied migration chain.
    ///
    /// This is the full loader path — version peek, deserialise, migration, validation — with
    /// `steps` used instead of the built-in chain. Tests inject a step here to prove the loader
    /// actually applies it (not a side-channel call to [`regia_core::version::migrate`]).
    pub fn from_ron_with_steps(bytes: &[u8], steps: &[VersionStep<Self>]) -> Result<Self, MaterialError> {
        let s = std::str::from_utf8(bytes).map_err(|e| MaterialError::Ron(e.to_string()))?;
        let version =
            regia_core::version::peek_ron_version(s).map_err(|e| MaterialError::Ron(e.to_string()))?;
        if version > MATERIAL_FORMAT_VERSION {
            return Err(MaterialError::UnsupportedVersion {
                found: version,
                supported: MATERIAL_FORMAT_VERSION,
            });
        }
        let opts = ron::Options::default().with_default_extension(ron::extensions::Extensions::IMPLICIT_SOME);
        let mut mat: Self = opts.from_str(s).map_err(|e| MaterialError::Ron(e.to_string()))?;
        mat.migrate_to_latest_with(steps)?;
        mat.validate()?;
        Ok(mat)
    }

    /// Serialize to pretty RON.
    pub fn to_ron_string(&self) -> Result<String, MaterialError> {
        self.validate()?;
        ron::ser::to_string_pretty(self, regia_core::ron_pretty())
            .map_err(|e| MaterialError::Ron(e.to_string()))
    }

    /// Validate version and layer count.
    pub fn validate(&self) -> Result<(), MaterialError> {
        if self.format_version != MATERIAL_FORMAT_VERSION {
            return Err(MaterialError::UnsupportedVersion {
                found: self.format_version,
                supported: MATERIAL_FORMAT_VERSION,
            });
        }
        if self.layers.len() > MAX_MATERIAL_LAYERS {
            return Err(MaterialError::TooManyLayers {
                count: self.layers.len(),
                max: MAX_MATERIAL_LAYERS,
            });
        }
        if let Some(weather) = &self.weather
            && !weather.is_valid()
        {
            return Err(MaterialError::InvalidWeather(*weather));
        }
        if let Some(r) = self.transmission_roughness
            && !(0.0..=1.0).contains(&r)
        {
            return Err(MaterialError::TransmissionRoughness(r));
        }
        if let Some(specular) = &self.specular {
            let non_negative = |v: f32| v.is_finite() && v >= 0.0;
            if !non_negative(specular.factor) {
                return Err(MaterialError::InvalidParam {
                    name: "specular_factor",
                    value: specular.factor,
                });
            }
            if let Some(&bad) = specular.color.iter().find(|&&c| !non_negative(c)) {
                return Err(MaterialError::InvalidParam {
                    name: "specular_color",
                    value: bad,
                });
            }
        }
        if let Some(sheen) = &self.sheen {
            let unit = |v: f32| (0.0..=1.0).contains(&v);
            if let Some(&bad) = sheen.color.iter().find(|&&c| !unit(c)) {
                return Err(MaterialError::InvalidParam {
                    name: "sheen_color",
                    value: bad,
                });
            }
            if !unit(sheen.roughness) {
                return Err(MaterialError::InvalidParam {
                    name: "sheen_roughness",
                    value: sheen.roughness,
                });
            }
        }
        if let Some([w, h]) = self.real_size_mm {
            for value in [w, h] {
                if !(value.is_finite() && value > 0.0) {
                    return Err(MaterialError::InvalidParam {
                        name: "real_size_mm",
                        value,
                    });
                }
            }
        }
        if let Some(width) = self.mesh_blend_px
            && width > 16
        {
            return Err(MaterialError::InvalidParam {
                name: "mesh_blend_px",
                value: width as f32,
            });
        }
        if let Some(block) = &self.silhouette_pom {
            if !block.fade_start.is_finite() {
                return Err(MaterialError::InvalidParam {
                    name: "pom_fade_start",
                    value: block.fade_start,
                });
            }
            if !block.fade_end.is_finite() {
                return Err(MaterialError::InvalidParam {
                    name: "pom_fade_end",
                    value: block.fade_end,
                });
            }
        }
        if let Some((name, value)) = self.weathering.as_ref().and_then(WeatheringParams::invalid_param) {
            return Err(MaterialError::InvalidParam { name, value });
        }
        let b = &self.base;
        let unit = |name: &'static str, v: f32| {
            if (0.0..=1.0).contains(&v) {
                Ok(())
            } else {
                Err(MaterialError::InvalidParam { name, value: v })
            }
        };
        unit("roughness", b.roughness)?;
        unit("metallic", b.metallic)?;
        if !(b.ior.is_finite() && b.ior >= 1.0) {
            return Err(MaterialError::InvalidParam {
                name: "ior",
                value: b.ior,
            });
        }
        if !(b.emissive_strength.is_finite() && b.emissive_strength >= 0.0) {
            return Err(MaterialError::InvalidParam {
                name: "emissive_strength",
                value: b.emissive_strength,
            });
        }
        Ok(())
    }

    /// Reject a newer version, or run the built-in migrator chain to bring an older file up to
    /// [`MATERIAL_FORMAT_VERSION`] (`docs/specs/12-assets.md` § 4a).
    pub fn migrate_to_latest(&mut self) -> Result<u32, MaterialError> {
        self.migrate_to_latest_with(builtin_migrations())
    }

    /// [`migrate_to_latest`](Self::migrate_to_latest) against a caller-supplied step chain.
    ///
    /// The version is still rejected when it exceeds [`MATERIAL_FORMAT_VERSION`]; an older version
    /// is stepped up through `steps` (a missing step is a [`MaterialError::Migration`]). This is the
    /// hook the migration-chain unit tests and a future project upgrader use to inject a real step.
    pub fn migrate_to_latest_with(&mut self, steps: &[VersionStep<Self>]) -> Result<u32, MaterialError> {
        if self.format_version > MATERIAL_FORMAT_VERSION {
            return Err(MaterialError::UnsupportedVersion {
                found: self.format_version,
                supported: MATERIAL_FORMAT_VERSION,
            });
        }
        if self.format_version < MATERIAL_FORMAT_VERSION {
            let to = version::migrate(self, self.format_version, steps, MATERIAL_FORMAT_VERSION)
                .map_err(|e| MaterialError::Migration(e.to_string()))?;
            self.format_version = to;
        }
        Ok(self.format_version)
    }

    /// World-space UV scale in tiles per metre derived from [`Self::real_size_mm`]
    /// (`[1000 / width_mm, 1000 / height_mm]`), for world-aligned or triplanar mapping
    /// (ADR-15974). Returns `None` when [`Self::real_size_mm`] is absent or invalid.
    #[must_use]
    pub fn world_uv_scale(&self) -> Option<[f32; 2]> {
        self.real_size_mm.and_then(real_size_mm_to_uv_scale)
    }

    /// Default grey standard material.
    pub fn default_standard() -> Self {
        Self {
            format_version: MATERIAL_FORMAT_VERSION,
            name: Some("Default".to_string()),
            shader: MaterialShaderRef::Standard,
            base: StandardMaterialParams {
                base_color: default_base_color(),
                metallic: 0.0,
                roughness: default_roughness(),
                normal_map: None,
                orm_map: None,
                base_color_map: None,
                emissive: [0.0, 0.0, 0.0],
                emissive_map: None,
                emissive_strength: 1.0,
                orm_packed: true,
                ior: default_ior(),
            },
            clearcoat: None,
            anisotropy: None,
            layers: Vec::new(),
            render_state: MaterialRenderState::default(),
            parent: None,
            hard_surface: Some(HardSurfaceParams::default()),
            transmission: None,
            thin_film: None,
            weather: None,
            subsurface: None,
            transmission_roughness: None,
            specular: None,
            sheen: None,
            real_size_mm: None,
            card_maps: None,
            mesh_blend_px: None,
            silhouette_pom: None,
            weathering: None,
            bent_normal_map: None,
        }
    }
}

/// v1 → v2: insert [`HardSurfaceParams::default`] when the block is absent.
///
/// Detail, parallax, and edge wear stay off. Multi-scatter and specular occlusion
/// turn on. `regia upgrade-project` rewrites the file through
/// [`migrate_material_ron_bytes`].
pub fn migrate_material_v1_to_v2(mat: &mut MaterialAssetRon) -> Result<(), String> {
    if mat.hard_surface.is_none() {
        mat.hard_surface = Some(HardSurfaceParams::default());
    }
    Ok(())
}

/// v2 → v3: the v3 fields take their defaults (serde fills them while reading a v2 body):
/// emissive strength 1, packed ORM on (the renderer scales roughness and metallic by the
/// ORM's G and B since ADR-069, which a v2 `orm_map` already meant), IOR 1.5 (F0 0.04, as
/// before), no transmission, alpha cutoff 0.5. Nothing a v2 file says changes meaning.
pub fn migrate_material_v2_to_v3(mat: &mut MaterialAssetRon) -> Result<(), String> {
    if !mat.base.ior.is_finite() || mat.base.ior < 1.0 {
        mat.base.ior = default_ior();
    }
    Ok(())
}

/// v3 → v4: [`MaterialAssetRon::thin_film`] is absent (no film), which is what a v3 file drew.
/// Nothing a v3 file says changes meaning.
pub fn migrate_material_v3_to_v4(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v3 file cannot hold the v4 block: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing it would lose data silently.
    if mat.thin_film.is_some() {
        return Err(
            "a v3 material has a `thin_film` block, which format version 4 added; \
             fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// v4 → v5: [`MaterialAssetRon::weather`] is absent (the default response), which is what a v4
/// file shaded with since the weather landed. Nothing a v4 file says changes meaning.
pub fn migrate_material_v4_to_v5(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v4 file cannot hold the v5 block: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing it would lose data silently.
    if mat.weather.is_some() {
        return Err(
            "a v4 material has a `weather` block, which format version 5 added; \
             fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// v5 → v6: [`MaterialAssetRon::subsurface`] is absent (no scattering), which is what a v5 file
/// drew. Nothing a v5 file says changes meaning.
pub fn migrate_material_v5_to_v6(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v5 file cannot hold the v6 block: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing it would lose data silently.
    if mat.subsurface.is_some() {
        return Err(
            "a v5 material has a `subsurface` block, which format version 6 added; \
             fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// v6 → v7: [`MaterialAssetRon::transmission_roughness`] is absent (clear glass), which is what a
/// v6 file drew. Nothing a v6 file says changes meaning.
pub fn migrate_material_v6_to_v7(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v6 file cannot hold the v7 block: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing it would lose data silently.
    if mat.transmission_roughness.is_some() {
        return Err(
            "a v6 material has a `transmission_roughness` block, which format version 7 added; \
             fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// v7 → v8: [`MaterialAssetRon::specular`] and [`MaterialAssetRon::sheen`] are absent (the default
/// dielectric reflectance, no sheen), which is what a v7 file drew. Nothing a v7 file says changes
/// meaning.
pub fn migrate_material_v7_to_v8(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v7 file cannot hold the v8 blocks: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing it would lose data silently.
    if mat.specular.is_some() || mat.sheen.is_some() {
        return Err(
            "a v7 material has a `specular` or `sheen` block, which format version 8 added; \
             fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// v8 → v9: [`MaterialAssetRon::real_size_mm`], [`MaterialAssetRon::card_maps`],
/// [`MaterialAssetRon::mesh_blend_px`], [`MaterialAssetRon::silhouette_pom`],
/// [`MaterialAssetRon::weathering`] and [`MaterialAssetRon::bent_normal_map`] are absent, which is
/// what a v8 file authored. Nothing a v8 file says changes meaning (ADR-15797, ADR-16524, ADR-16683,
/// ADR-16670).
pub fn migrate_material_v8_to_v9(mat: &mut MaterialAssetRon) -> Result<(), String> {
    // A v8 file cannot hold the v9 fields: one that does is mislabelled (a hand edit or
    // a downgrade tool), and clearing them would lose data silently.
    if mat.real_size_mm.is_some()
        || mat.card_maps.is_some()
        || mat.mesh_blend_px.is_some()
        || mat.silhouette_pom.is_some()
    {
        return Err(
            "a v8 material has a `real_size_mm`, `card_maps`, `mesh_blend_px`, or `silhouette_pom` \
             field, which format version 9 added; fix its `format_version`"
                .to_owned(),
        );
    }
    if mat.weathering.is_some() || mat.bent_normal_map.is_some() {
        return Err(
            "a v8 material has a `weathering` or `bent_normal_map` block, which format version 9 \
             added; fix its `format_version`"
                .to_owned(),
        );
    }
    Ok(())
}

/// Load `.material.ron` bytes and write them back at [`MATERIAL_FORMAT_VERSION`].
///
/// # Errors
///
/// Returns the loader error when the bytes are not a material this engine can migrate.
pub fn migrate_material_ron_bytes(bytes: &[u8]) -> Result<Vec<u8>, MaterialError> {
    let mat = MaterialAssetRon::from_ron(bytes)?;
    Ok(mat.to_ron_string()?.into_bytes())
}

/// The built-in migration chain for `.material.ron`.
fn builtin_migrations() -> &'static [VersionStep<MaterialAssetRon>] {
    &[
        VersionStep {
            from: 1,
            to: 2,
            migrate: migrate_material_v1_to_v2,
        },
        VersionStep {
            from: 2,
            to: 3,
            migrate: migrate_material_v2_to_v3,
        },
        VersionStep {
            from: 3,
            to: 4,
            migrate: migrate_material_v3_to_v4,
        },
        VersionStep {
            from: 4,
            to: 5,
            migrate: migrate_material_v4_to_v5,
        },
        VersionStep {
            from: 5,
            to: 6,
            migrate: migrate_material_v5_to_v6,
        },
        VersionStep {
            from: 6,
            to: 7,
            migrate: migrate_material_v6_to_v7,
        },
        VersionStep {
            from: 7,
            to: 8,
            migrate: migrate_material_v7_to_v8,
        },
        VersionStep {
            from: 8,
            to: 9,
            migrate: migrate_material_v8_to_v9,
        },
    ]
}

/// The versions a built-in migration step leaves (`from` side), for `cargo xtask check-formats`
/// to verify a version bump ships with a migrator from the previous version.
pub fn material_migration_sources() -> Vec<u32> {
    builtin_migrations().iter().map(|s| s.from).collect()
}

/// The serde field-list fingerprint of the `.material.ron` format (hashed by
/// `cargo xtask check-formats`).
///
/// The root struct *and* every nested struct are listed, so a shape change anywhere in the tree —
/// e.g. adding a field to [`StandardMaterialParams`] — changes the hash. Every serde enum's
/// variant names are listed too (canonical + alias spellings), so a `rename`/`rename_all`/`alias`
/// edit changes the hash without a field moving ([`TextureSlot`] has a hand-written string form
/// and no variants on the wire).
pub fn material_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<MaterialAssetRon>(),
        regia_core::schema::serde_field_names::<StandardMaterialParams>(),
        regia_core::schema::serde_field_names::<MaterialLayer>(),
        regia_core::schema::serde_field_names::<ClearcoatParams>(),
        regia_core::schema::serde_field_names::<AnisotropyParams>(),
        regia_core::schema::serde_field_names::<MaterialRenderState>(),
        regia_core::schema::serde_field_names::<HardSurfaceParams>(),
        regia_core::schema::serde_field_names::<DetailMapParams>(),
        regia_core::schema::serde_field_names::<ParallaxParams>(),
        regia_core::schema::serde_field_names::<EdgeWearParams>(),
        regia_core::schema::serde_field_names::<TransmissionParams>(),
        regia_core::schema::serde_field_names::<ThinFilmParams>(),
        regia_core::schema::serde_field_names::<MaterialWeatherParams>(),
        regia_core::schema::serde_field_names::<SubsurfaceParams>(),
        regia_core::schema::serde_field_names::<SpecularParams>(),
        regia_core::schema::serde_field_names::<SheenParams>(),
        regia_core::schema::serde_field_names::<CardMapSlots>(),
        regia_core::schema::serde_field_names::<SilhouettePomParams>(),
        regia_core::schema::serde_field_names::<WeatheringParams>(),
        regia_core::schema::serde_field_names::<WornSurfaceParams>(),
        regia_core::schema::serde_variant_names::<MaterialShaderRef>(),
        regia_core::schema::serde_variant_names::<AlphaMode>(),
        regia_core::schema::serde_variant_names::<CullMode>(),
        regia_core::schema::serde_variant_names::<EdgeWearSource>(),
        regia_core::schema::serde_variant_names::<SubsurfaceProfileKind>(),
    ])
}

/// Errors parsing material assets.
#[derive(Debug, Error)]
pub enum MaterialError {
    /// RON failure.
    #[error("material ron error: {0}")]
    Ron(String),

    /// Bad format version.
    #[error("unsupported material format version {found} (supported: {supported})")]
    UnsupportedVersion {
        /// Found version.
        found: u32,
        /// Supported version.
        supported: u32,
    },

    /// A weather response value outside `0..=1` or not finite.
    #[error("material weather response out of range (porosity, wet and snow are 0..=1): {0:?}")]
    InvalidWeather(MaterialWeatherParams),

    /// Too many overlay layers.
    #[error("material has {count} layers (max {max})")]
    TooManyLayers {
        /// Layer count.
        count: usize,
        /// Maximum allowed.
        max: usize,
    },

    /// [`MaterialAssetRon::transmission_roughness`] is not a number in `0..=1`.
    #[error("material transmission_roughness {0} is outside 0..=1")]
    TransmissionRoughness(f32),

    /// A base scalar is out of range or not finite (roughness and metallic `0..=1`, IOR
    /// finite and at least 1, emissive strength finite and non-negative).
    #[error("material parameter `{name}` is invalid: {value}")]
    InvalidParam {
        /// The field name.
        name: &'static str,
        /// The rejected value.
        value: f32,
    },
    /// A migration step failed or is missing.
    #[error("material migration failed: {0}")]
    Migration(String),
}

/// Errors loading a cooked standard material.
#[derive(Debug, Error)]
pub enum MaterialLoadError {
    /// The leading version integer is not [`COOKED_MATERIAL_VERSION`].
    ///
    /// The cooker treats this as a stale cache and rebuilds from source.
    #[error("cooked material version {found} is not supported (supported: {supported}); recook the asset")]
    UnsupportedVersion {
        /// Version in the blob.
        found: u32,
        /// Version this runtime writes and reads.
        supported: u32,
    },

    /// Postcard rejected the blob.
    #[error("material postcard error: {0}")]
    Postcard(#[from] postcard::Error),

    /// The authored body failed [`MaterialAssetRon::validate`].
    #[error(transparent)]
    Invalid(#[from] MaterialError),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cooked_header::{
        COOKED_FORMAT_VERSION, CookedHeader, encode_cooked_file, pack_importer_version,
    };
    use crate::loader::{AssetTypeTag, load_material_bytes};
    use std::str::FromStr;

    const ASSET_GUID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

    fn asset_id() -> AssetId {
        AssetId::from_str(ASSET_GUID).expect("guid")
    }

    fn slotted_material() -> MaterialAssetRon {
        let mut mat = MaterialAssetRon::default_standard();
        mat.name = Some("Slotted".to_string());
        mat.base.base_color_map = Some(TextureSlot::Path("textures/albedo.png".to_string()));
        mat.base.normal_map = Some(TextureSlot::Asset(asset_id()));
        mat.base.orm_map = Some(TextureSlot::Path("textures/orm.png".to_string()));
        mat.base.emissive_map = Some(TextureSlot::Asset(asset_id()));
        mat.clearcoat = Some(ClearcoatParams {
            factor: 0.2,
            roughness: 0.1,
            normal_map: Some(TextureSlot::Path("textures/clearcoat_n.png".to_string())),
        });
        mat.layers.push(MaterialLayer {
            name: "dust".to_string(),
            mask: TextureSlot::Path("textures/dust.png".to_string()),
            base_color: [0.5, 0.5, 0.5, 1.0],
            roughness: 1.0,
            metallic: 0.0,
            triplanar: false,
            normal_map: Some(TextureSlot::Asset(asset_id())),
        });
        mat
    }

    #[test]
    fn texture_slot_path_round_trips_ron_as_a_bare_string() {
        let slot = TextureSlot::Path("textures/concrete_albedo.png".to_string());
        let text = ron::to_string(&slot).expect("ron");
        assert_eq!(text, "\"textures/concrete_albedo.png\"");
        assert!(!text.contains("Path"));
        let back: TextureSlot = ron::from_str(&text).expect("parse");
        assert_eq!(back, slot);
    }

    #[test]
    fn texture_slot_asset_round_trips_ron_as_a_guid_string() {
        let slot = TextureSlot::Asset(asset_id());
        let text = ron::to_string(&slot).expect("ron");
        assert_eq!(text, format!("\"{ASSET_GUID}\""));
        assert!(!text.contains("Asset"));
        let back: TextureSlot = ron::from_str(&text).expect("parse");
        assert_eq!(back, slot);

        let upper = format!("\"{}\"", ASSET_GUID.to_ascii_uppercase());
        let from_upper: TextureSlot = ron::from_str(&upper).expect("upper guid");
        assert_eq!(from_upper, slot);
    }

    #[test]
    fn texture_slot_variants_round_trip_postcard() {
        for slot in [
            TextureSlot::Path("textures/albedo.png".to_string()),
            TextureSlot::Asset(asset_id()),
        ] {
            let bytes = postcard::to_allocvec(&slot).expect("encode");
            let back: TextureSlot = postcard::from_bytes(&bytes).expect("decode");
            assert_eq!(back, slot);
        }
    }

    #[test]
    fn material_with_every_slot_round_trips_ron_and_postcard() {
        let mat = slotted_material();
        let text = mat.to_ron_string().expect("ron");
        // Editor output keeps `Some(...)` around the frozen bare-string slot.
        assert!(text.contains("Some(\"textures/albedo.png\")"), "{text}");
        assert!(text.contains(&format!("Some(\"{ASSET_GUID}\")")), "{text}");
        assert!(!text.contains("Path(") && !text.contains("Asset("), "{text}");
        let from_text = MaterialAssetRon::from_ron(text.as_bytes()).expect("parse ron");
        assert_eq!(from_text, mat);

        let cooked = CookedStandardMaterial::new(mat);
        let bytes = cooked.to_postcard().expect("postcard");
        let (version, _rest): (u32, &[u8]) = postcard::take_from_bytes(&bytes).expect("version");
        assert_eq!(version, COOKED_MATERIAL_VERSION);
        let back = CookedStandardMaterial::from_postcard(&bytes).expect("decode");
        assert_eq!(back, cooked);
    }

    #[test]
    fn a_cooked_v4_body_that_does_not_decode_asks_for_a_recook() {
        let mut cooked = CookedStandardMaterial::new(MaterialAssetRon::default_standard());
        cooked.version = COOKED_MATERIAL_VERSION_NO_FILM;
        let mut bytes = postcard::to_allocvec(&cooked).expect("encode");
        // Drop the twelve trailing `None` bytes of the fields added after version 4 (film, weather,
        // subsurface, roughness, specular, sheen, physical size, card maps, mesh blend, silhouette,
        // weathering, bent normal): a body as a version 4 cook wrote it, which loads.
        bytes.truncate(bytes.len() - 12);
        assert!(CookedStandardMaterial::from_postcard(&bytes).is_ok());
        bytes.truncate(bytes.len() / 2);
        let err = CookedStandardMaterial::from_postcard(&bytes).expect_err("truncated");
        assert!(
            matches!(err, MaterialLoadError::UnsupportedVersion { found: 4, .. }),
            "{err}"
        );
        assert!(err.to_string().contains("recook"), "{err}");
    }

    #[test]
    fn real_size_mm_to_uv_scale_tiles_world_aligned_planes_accurately() {
        let scale = real_size_mm_to_uv_scale([500.0, 500.0]).expect("valid 500 mm tile");
        assert_eq!(scale, [2.0, 2.0]);
        // On a 1.0 m world-aligned plane, u and v span 0..2 (two full tiles).
        let plane_m = [1.0f32, 1.0f32];
        assert_eq!([plane_m[0] * scale[0], plane_m[1] * scale[1]], [2.0, 2.0]);

        let rect = real_size_mm_to_uv_scale([250.0, 1000.0]).expect("valid rectangular tile");
        assert_eq!(rect, [4.0, 1.0]);

        let mut mat = MaterialAssetRon::default_standard();
        assert_eq!(mat.world_uv_scale(), None);
        mat.real_size_mm = Some([500.0, 500.0]);
        assert_eq!(mat.world_uv_scale(), Some([2.0, 2.0]));

        for bad in [
            [0.0, 500.0],
            [500.0, 0.0],
            [-100.0, 500.0],
            [f32::NAN, 500.0],
            [f32::INFINITY, 500.0],
            [f32::MIN_POSITIVE * 1.0e-5, 500.0],
        ] {
            assert_eq!(real_size_mm_to_uv_scale(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_cooked_v6_body_loads_with_no_subsurface_and_keeps_its_film() {
        let mut authored = MaterialAssetRon::default_standard();
        authored.thin_film = Some(ThinFilmParams {
            factor: 0.5,
            ..ThinFilmParams::default()
        });
        let mut cooked = CookedStandardMaterial::new(authored.clone());
        cooked.version = COOKED_MATERIAL_VERSION_NO_SUBSURFACE;
        let mut bytes = postcard::to_allocvec(&cooked).expect("encode");
        // Drop the ten trailing `None` bytes of the fields added after version 6 (subsurface,
        // roughness, specular, sheen, physical size, card maps, mesh blend, silhouette, weathering,
        // bent normal): a body as a version 6 cook wrote it.
        bytes.truncate(bytes.len() - 10);
        let loaded = CookedStandardMaterial::from_postcard(&bytes).expect("version 6");
        assert_eq!(loaded.version, COOKED_MATERIAL_VERSION);
        assert_eq!(loaded.authored, authored);
    }

    #[test]
    fn a_cooked_body_keeps_its_subsurface_block() {
        let mut authored = MaterialAssetRon::default_standard();
        authored.subsurface = Some(SubsurfaceParams {
            profile: SubsurfaceProfileKind::Foliage,
            radius: 3.5,
            tint: [0.2, 0.9, 0.3],
        });
        let cooked = CookedStandardMaterial::new(authored);
        let bytes = cooked.to_postcard().expect("postcard");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes).expect("decode"),
            cooked
        );
    }

    /// A material with every versioned block set away from its default (`slotted_material`'s
    /// slots, clearcoat and layer, plus each block a later version added).
    fn every_factor_material() -> MaterialAssetRon {
        let mut mat = slotted_material();
        mat.base.base_color = [0.6, 0.5, 0.4, 1.0];
        mat.base.metallic = 0.3;
        mat.base.roughness = 0.6;
        mat.base.emissive = [0.1, 0.2, 0.3];
        mat.anisotropy = Some(AnisotropyParams {
            strength: 0.4,
            direction: [0.0, 1.0],
        });
        mat.hard_surface = Some(HardSurfaceParams {
            multi_scatter: false,
            specular_occlusion: false,
            ..HardSurfaceParams::default()
        });
        mat.transmission = Some(TransmissionParams {
            factor: 0.5,
            thickness: 0.01,
            attenuation_color: [0.8, 0.9, 1.0],
            attenuation_distance: 2.0,
        });
        mat.thin_film = Some(ThinFilmParams {
            factor: 0.4,
            ior: 1.4,
            thickness_min: 150.0,
            thickness_max: 350.0,
            ..ThinFilmParams::default()
        });
        mat.weather = Some(MaterialWeatherParams {
            porosity: Some(0.3),
            wet: 0.5,
            snow: 0.25,
            puddles: true,
        });
        mat.subsurface = Some(SubsurfaceParams {
            profile: SubsurfaceProfileKind::Foliage,
            radius: 4.0,
            tint: [0.2, 0.9, 0.3],
        });
        mat.transmission_roughness = Some(0.35);
        mat.specular = Some(SpecularParams {
            factor: 0.4,
            factor_map: Some(TextureSlot::Path("textures/specular.png".to_string())),
            color: [1.0, 0.8, 0.6],
            color_map: Some(TextureSlot::Path("textures/specular_color.png".to_string())),
        });
        mat.sheen = Some(SheenParams {
            color: [0.9, 0.2, 0.3],
            color_map: Some(TextureSlot::Path("textures/sheen_color.png".to_string())),
            roughness: 0.6,
            roughness_map: Some(TextureSlot::Path("textures/sheen_roughness.png".to_string())),
        });
        mat.real_size_mm = Some([180.0, 240.0]);
        mat.card_maps = Some(CardMapSlots {
            strand_map: Some(TextureSlot::Path("textures/card_strand.png".to_string())),
            flow_map: Some(TextureSlot::Asset(asset_id())),
        });
        mat.mesh_blend_px = Some(8);
        mat.silhouette_pom = Some(SilhouettePomParams {
            fade_start: 8.0,
            fade_end: 20.0,
            opt_in: true,
            clip_mask: true,
            compute_curvature: true,
        });
        mat.weathering = Some(WeatheringParams {
            wear: 0.7,
            age: 0.2,
            dirt: 0.4,
            mask: Some(TextureSlot::Path("textures/wear.png".to_string())),
            worn: WornSurfaceParams {
                metal_color: [0.9, 0.6, 0.4],
                grime_color: [0.05, 0.04, 0.03],
                dust_color: [0.5, 0.4, 0.3],
                worn_roughness: 0.25,
                grime_roughness: 0.8,
                dust_roughness: 0.9,
            },
        });
        mat.bent_normal_map = Some(TextureSlot::Path("textures/bent.png".to_string()));
        mat
    }

    /// `full` as a document of `version` holds it: the blocks later versions added are absent,
    /// and before v3 the base's v3 fields take the defaults serde fills.
    fn at_version(full: &MaterialAssetRon, version: u32) -> MaterialAssetRon {
        let mut mat = full.clone();
        mat.format_version = version;
        if version < 9 {
            mat.weathering = None;
            mat.bent_normal_map = None;
            mat.real_size_mm = None;
            mat.card_maps = None;
            mat.mesh_blend_px = None;
            mat.silhouette_pom = None;
        }
        if version < 8 {
            mat.specular = None;
            mat.sheen = None;
        }
        if version < 7 {
            mat.transmission_roughness = None;
        }
        if version < 6 {
            mat.subsurface = None;
        }
        if version < 5 {
            mat.weather = None;
        }
        if version < 4 {
            mat.thin_film = None;
        }
        if version < 3 {
            let defaults = MaterialAssetRon::default_standard();
            mat.transmission = None;
            mat.base.emissive_strength = defaults.base.emissive_strength;
            mat.base.orm_packed = defaults.base.orm_packed;
            mat.base.ior = defaults.base.ior;
            mat.render_state.alpha_cutoff = defaults.render_state.alpha_cutoff;
        } else {
            mat.base.emissive_strength = 2.0;
            mat.base.ior = 1.6;
            mat.render_state.alpha_cutoff = 0.4;
        }
        if version < 2 {
            mat.hard_surface = None;
        }
        mat
    }

    /// What loading `authored` (at its own version) must give: the same factors at the current
    /// version, and a v1 file's hard-surface block from its migrator.
    fn migrated(authored: &MaterialAssetRon) -> MaterialAssetRon {
        let mut expected = authored.clone();
        if authored.format_version < 2 {
            expected.hard_surface = Some(HardSurfaceParams::default());
        }
        expected.format_version = MATERIAL_FORMAT_VERSION;
        expected
    }

    /// Every factor of every `.material.ron` version survives the loader and its migration chain,
    /// the editor's save, and the cook, and so does every body an older cook wrote (ADR-2106 (1):
    /// weather v5, subsurface v6 and transmission roughness v7 joined in a row; a fixture left at an
    /// older number is caught by the same check).
    #[test]
    fn every_material_version_keeps_every_factor_through_load_save_and_cook() {
        let full = every_factor_material();
        let latest = at_version(&full, MATERIAL_FORMAT_VERSION);
        assert!(
            latest.real_size_mm.is_some()
                && latest.card_maps.is_some()
                && latest.specular.is_some()
                && latest.sheen.is_some()
                && latest.subsurface.is_some()
                && latest.mesh_blend_px == Some(8)
                && latest.silhouette_pom.is_some()
                && latest.weathering.is_some()
                && latest.bent_normal_map.is_some()
                && latest.transmission_roughness.is_some()
                && latest.weather.is_some()
                && latest.thin_film.is_some()
                && latest.transmission.is_some()
                && latest.hard_surface.is_some(),
            "the fixture sets every block"
        );
        for version in 1..=MATERIAL_FORMAT_VERSION {
            let authored = at_version(&full, version);
            let text = ron::ser::to_string_pretty(&authored, regia_core::ron_pretty()).expect("ron");
            let loaded = MaterialAssetRon::from_ron(text.as_bytes())
                .unwrap_or_else(|err| panic!("v{version}: {err}\n{text}"));
            assert_eq!(loaded, migrated(&authored), "v{version}: load\n{text}");
            let saved = loaded.to_ron_string().expect("save");
            let reloaded = MaterialAssetRon::from_ron(saved.as_bytes()).expect("reload");
            assert_eq!(reloaded, loaded, "v{version}: save and reload\n{saved}");
            let cooked = CookedStandardMaterial::new(loaded.clone());
            let bytes = cooked.to_postcard().expect("cook");
            let back = CookedStandardMaterial::from_postcard(&bytes).expect("decode");
            assert_eq!(back.authored, loaded, "v{version}: cook");
        }
        // Bodies older cooks wrote: the authored document of their day, short of the trailing
        // fields' `None` bytes.
        for (cooked_version, authored_version, missing) in [
            (COOKED_MATERIAL_VERSION_NO_FILM, 3, 12),
            (COOKED_MATERIAL_VERSION_NO_WEATHER, 4, 11),
            (COOKED_MATERIAL_VERSION_NO_SUBSURFACE, 5, 10),
            (COOKED_MATERIAL_VERSION_NO_ROUGHNESS, 6, 9),
            (COOKED_MATERIAL_VERSION_NO_SPECULAR, 7, 8),
            (COOKED_MATERIAL_VERSION_NO_V9_EXTRAS, 8, 6),
            (COOKED_MATERIAL_VERSION_NO_SILHOUETTE, 9, 3),
            (COOKED_MATERIAL_VERSION_NO_WEATHERING, 9, 2),
        ] {
            let mut authored = at_version(&full, authored_version);
            // Authored v9 holds blocks that these cooks did not write.
            authored.weathering = None;
            authored.bent_normal_map = None;
            if cooked_version <= COOKED_MATERIAL_VERSION_NO_SILHOUETTE {
                authored.silhouette_pom = None;
            }
            let mut cooked = CookedStandardMaterial::new(authored.clone());
            cooked.version = cooked_version;
            let mut bytes = postcard::to_allocvec(&cooked).expect("encode");
            bytes.truncate(bytes.len() - missing);
            let loaded = CookedStandardMaterial::from_postcard(&bytes)
                .unwrap_or_else(|err| panic!("cooked v{cooked_version}: {err}"));
            assert_eq!(loaded.version, COOKED_MATERIAL_VERSION);
            assert_eq!(loaded.authored, migrated(&authored), "cooked v{cooked_version}");
        }
    }

    #[test]
    fn version_one_payload_is_rejected_before_untagged_decode() {
        let err = CookedStandardMaterial::from_postcard(&[1, 0xff, 0xff]).expect_err("stale");
        assert!(
            matches!(
                err,
                MaterialLoadError::UnsupportedVersion {
                    found: 1,
                    supported: COOKED_MATERIAL_VERSION
                }
            ),
            "{err}"
        );
        let message = err.to_string();
        assert!(message.contains("recook"), "{message}");
        assert!(
            !message.to_ascii_lowercase().contains("wontimplement"),
            "{message}"
        );

        let legacy = postcard::to_allocvec(&MaterialAssetRon::default_standard()).expect("legacy");
        let err = CookedStandardMaterial::from_postcard(&legacy).expect_err("legacy blob");
        assert!(
            matches!(
                err,
                MaterialLoadError::UnsupportedVersion { found, .. } if found == MATERIAL_FORMAT_VERSION
            ),
            "{err}"
        );
    }

    #[test]
    fn v1_document_gains_hard_surface_defaults() {
        let v1 = br#"(
            format_version: 1,
            shader: standard,
            base: (),
        )"#;
        let mat = MaterialAssetRon::from_ron(v1).expect("v1");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        let hs = mat.hard_surface.expect("migrated");
        assert!(hs.multi_scatter);
        assert!(hs.specular_occlusion);
        assert!(hs.detail.is_none());
        assert!(hs.parallax.is_none());
        assert!(hs.edge_wear.is_none());
    }

    #[test]
    fn partial_hard_surface_bools_default_on() {
        let v2 = br#"(
            format_version: 2,
            shader: standard,
            base: (),
            hard_surface: (),
        )"#;
        let mat = MaterialAssetRon::from_ron(v2).expect("v2");
        let hs = mat.hard_surface.expect("block");
        assert!(hs.multi_scatter);
        assert!(hs.specular_occlusion);
        assert!(hs.detail.is_none());
    }

    #[test]
    fn a_v3_document_migrates_to_no_film_and_keeps_every_other_field() {
        let v3 = br#"(
            format_version: 3,
            shader: standard,
            base: (roughness: 0.25, ior: 1.6),
            transmission: (factor: 0.5),
        )"#;
        let mat = MaterialAssetRon::from_ron(v3).expect("v3");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.thin_film, None);
        assert_eq!(mat.base.roughness, 0.25);
        assert_eq!(mat.base.ior, 1.6);
        assert_eq!(mat.transmission.expect("kept").factor, 0.5);
        // `regia upgrade-project` rewrites through the same chain, and omits the empty blocks.
        let text = String::from_utf8(migrate_material_ron_bytes(v3).expect("rewrite")).expect("utf8");
        assert!(
            text.contains(&format!("format_version: {MATERIAL_FORMAT_VERSION}")),
            "{text}"
        );
        assert!(!text.contains("thin_film"), "{text}");
        assert!(!text.contains("weather"), "{text}");
        assert!(!text.contains("transmission_roughness"), "{text}");
        assert!(!text.contains("real_size_mm"), "{text}");
        assert!(!text.contains("card_maps"), "{text}");
    }

    #[test]
    fn material_migration_chain_starts_at_every_older_version() {
        assert_eq!(material_migration_sources(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn a_v5_document_migrates_to_no_subsurface_and_keeps_its_film() {
        let v5 = br#"(
            format_version: 5,
            shader: standard,
            base: (roughness: 0.25),
            thin_film: (factor: 0.5),
        )"#;
        let mat = MaterialAssetRon::from_ron(v5).expect("v5");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.subsurface, None);
        assert_eq!(mat.thin_film.expect("kept").factor, 0.5);
        let text = String::from_utf8(migrate_material_ron_bytes(v5).expect("rewrite")).expect("utf8");
        assert!(
            text.contains(&format!("format_version: {MATERIAL_FORMAT_VERSION}")),
            "{text}"
        );
        assert!(!text.contains("subsurface"), "{text}");
    }

    #[test]
    fn a_bare_subsurface_block_takes_the_skin_defaults_and_round_trips() {
        let v6 = br#"(
            format_version: 6,
            shader: standard,
            base: (),
            subsurface: (),
        )"#;
        let block = MaterialAssetRon::from_ron(v6)
            .expect("v6")
            .subsurface
            .expect("block");
        assert_eq!(block, SubsurfaceParams::default());
        assert_eq!(block.profile, SubsurfaceProfileKind::Skin);
        assert_eq!(block.tint, [1.0; 3]);
        let v6 = br#"(
            format_version: 6,
            shader: standard,
            base: (),
            subsurface: (profile: foliage, radius: 4.0, tint: (0.2, 0.9, 0.3)),
        )"#;
        let mat = MaterialAssetRon::from_ron(v6).expect("v6");
        let text = mat.to_ron_string().expect("ron");
        assert!(text.contains("foliage"), "{text}");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("reload"), mat);
    }

    #[test]
    fn a_v7_file_loads_with_the_dielectric_default_and_no_sheen() {
        let v7 = br#"(
            format_version: 7,
            shader: standard,
            base: (roughness: 0.3),
            transmission_roughness: 0.2,
        )"#;
        let mat = MaterialAssetRon::from_ron(v7).expect("v7");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.specular, None);
        assert_eq!(mat.sheen, None);
        assert_eq!(mat.transmission_roughness, Some(0.2));
        let text = mat.to_ron_string().expect("ron");
        assert!(!text.contains("specular") && !text.contains("sheen"), "{text}");
    }

    #[test]
    fn a_v8_file_with_a_v9_field_is_refused_as_mislabelled() {
        for field in ["mesh_blend_px: 4", "silhouette_pom: ()"] {
            let text = format!("(format_version: 8, shader: standard, base: (), {field})");
            let err = MaterialAssetRon::from_ron(text.as_bytes()).expect_err("mislabelled");
            assert!(err.to_string().contains("format version 9"), "{err}");
        }
    }

    #[test]
    fn a_v7_file_with_a_specular_or_sheen_block_is_refused_as_mislabelled() {
        for block in ["specular: (factor: 0.5)", "sheen: (color: (0.5, 0.5, 0.5))"] {
            let text = format!("(format_version: 7, shader: standard, base: (), {block})");
            let err = MaterialAssetRon::from_ron(text.as_bytes()).expect_err("mislabelled");
            assert!(err.to_string().contains("format version 8"), "{err}");
        }
    }

    #[test]
    fn specular_and_sheen_blocks_take_the_extension_defaults_and_round_trip() {
        let v8 = br#"(
            format_version: 8,
            shader: standard,
            base: (),
            specular: (),
            sheen: (color: (0.5, 0.25, 0.125)),
        )"#;
        let mat = MaterialAssetRon::from_ron(v8).expect("v8");
        let specular = mat.specular.clone().expect("block");
        assert_eq!(specular.factor, 1.0);
        assert_eq!(specular.color, [1.0, 1.0, 1.0]);
        assert!(specular.is_default());
        let sheen = mat.sheen.clone().expect("block");
        assert_eq!(sheen.color, [0.5, 0.25, 0.125]);
        assert_eq!(sheen.roughness, 0.0);
        let text = mat.to_ron_string().expect("ron");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("reload"), mat);
    }

    #[test]
    fn out_of_range_specular_and_sheen_values_are_rejected() {
        for bad in [-0.1, f32::NAN, f32::INFINITY] {
            let mut m = MaterialAssetRon::default_standard();
            m.specular = Some(SpecularParams {
                factor: bad,
                ..SpecularParams::default()
            });
            assert!(
                matches!(
                    m.validate(),
                    Err(MaterialError::InvalidParam {
                        name: "specular_factor",
                        ..
                    })
                ),
                "{bad}"
            );
            m.specular = Some(SpecularParams {
                color: [1.0, bad, 1.0],
                ..SpecularParams::default()
            });
            assert!(
                matches!(
                    m.validate(),
                    Err(MaterialError::InvalidParam {
                        name: "specular_color",
                        ..
                    })
                ),
                "{bad}"
            );
        }
        for bad in [-0.1, 1.5, f32::NAN] {
            let mut m = MaterialAssetRon::default_standard();
            m.sheen = Some(SheenParams {
                color: [0.2, 0.2, bad],
                ..SheenParams::default()
            });
            assert!(
                matches!(
                    m.validate(),
                    Err(MaterialError::InvalidParam {
                        name: "sheen_color",
                        ..
                    })
                ),
                "{bad}"
            );
            m.sheen = Some(SheenParams {
                roughness: bad,
                ..SheenParams::default()
            });
            assert!(
                matches!(
                    m.validate(),
                    Err(MaterialError::InvalidParam {
                        name: "sheen_roughness",
                        ..
                    })
                ),
                "{bad}"
            );
        }
        // The extension allows a specular factor and colour above 1.
        let mut m = MaterialAssetRon::default_standard();
        m.specular = Some(SpecularParams {
            factor: 2.0,
            color: [3.0, 1.0, 0.5],
            ..SpecularParams::default()
        });
        m.validate().expect("above 1 is authored");
    }

    #[test]
    fn a_v4_file_loads_as_clear_glass() {
        let v4 = br#"(
            format_version: 4,
            shader: standard,
            base: (roughness: 0.3),
            transmission: (factor: 0.9),
            thin_film: (factor: 0.5),
        )"#;
        let mat = MaterialAssetRon::from_ron(v4).expect("v4");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.transmission_roughness, None);
        assert_eq!(mat.transmission.expect("kept").factor, 0.9);
        assert_eq!(mat.thin_film.expect("kept").factor, 0.5);
        assert_eq!(mat.base.roughness, 0.3);
    }

    #[test]
    fn transmission_roughness_round_trips_and_out_of_range_is_rejected() {
        let v7 = br#"(
            format_version: 7,
            shader: standard,
            base: (),
            transmission: (factor: 1.0),
            transmission_roughness: 0.4,
        )"#;
        let mat = MaterialAssetRon::from_ron(v7).expect("v7");
        assert_eq!(mat.transmission_roughness, Some(0.4));
        let text = mat.to_ron_string().expect("ron");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("reload"), mat);
        let cooked = CookedStandardMaterial::new(mat.clone());
        let bytes = cooked.to_postcard().expect("postcard");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes)
                .expect("decode")
                .authored,
            mat
        );
        for bad in [1.5, -0.1, f32::NAN, f32::INFINITY] {
            let mut m = MaterialAssetRon::default_standard();
            m.transmission_roughness = Some(bad);
            assert!(matches!(
                m.validate(),
                Err(MaterialError::TransmissionRoughness(_))
            ));
        }
    }

    /// A cooked body of version 4 to 11 keeps loading: a current body without its trailing
    /// fields decodes to its older meaning, and a broken one gets the recook advice.
    /// Each count is the trailing `None` bytes that version lacks, matching `from_postcard`.
    #[test]
    fn older_cooked_bodies_load_without_the_trailing_fields() {
        let mut mat = MaterialAssetRon::default_standard();
        mat.base.roughness = 0.6;
        let cooked = CookedStandardMaterial::new(mat.clone());
        let current = cooked.to_postcard().expect("postcard");
        for (version, trailing) in [
            (11u8, 2usize),
            (10u8, 3usize),
            (9u8, 6usize),
            (8u8, 8usize),
            (7u8, 9usize),
            (6u8, 10usize),
            (5u8, 11usize),
            (4u8, 12usize),
        ] {
            // The `None` bytes are at the very end of a body without either block.
            let mut old = current[..current.len() - trailing].to_vec();
            old[0] = version;
            let loaded = CookedStandardMaterial::from_postcard(&old).expect("older body");
            assert_eq!(loaded.version, COOKED_MATERIAL_VERSION);
            assert_eq!(loaded.authored, mat);
            old.truncate(old.len() - 1);
            assert!(matches!(
                CookedStandardMaterial::from_postcard(&old),
                Err(MaterialLoadError::UnsupportedVersion { found, .. }) if found == u32::from(version)
            ));
        }
    }

    #[test]
    fn an_unweathered_file_loads_without_weathering_and_a_mislabelled_one_is_refused() {
        for version in [8, 9] {
            let text = format!(
                "(format_version: {version}, shader: standard, base: (), sheen: (color: (0.5, 0.5, 0.5)))"
            );
            let mat = MaterialAssetRon::from_ron(text.as_bytes()).expect("unweathered");
            assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
            assert_eq!(
                (mat.weathering.as_ref(), mat.bent_normal_map.as_ref()),
                (None, None)
            );
            let text = mat.to_ron_string().expect("ron");
            assert!(
                !text.contains("weathering") && !text.contains("bent_normal"),
                "{text}"
            );
        }
        for block in ["weathering: (wear: 0.5)", "bent_normal_map: \"textures/b.png\""] {
            let text = format!("(format_version: 8, shader: standard, base: (), {block})");
            let err = MaterialAssetRon::from_ron(text.as_bytes()).expect_err("mislabelled");
            assert!(err.to_string().contains("format version 9"), "{err}");
        }
    }

    #[test]
    fn a_partial_weathering_block_takes_the_layer_defaults_and_round_trips() {
        let v9 = br#"(
            format_version: 9,
            shader: standard,
            base: (),
            weathering: (wear: 0.5, mask: "textures/wear.png", worn: (worn_roughness: 0.2)),
        )"#;
        let mat = MaterialAssetRon::from_ron(v9).expect("v9");
        let block = mat.weathering.clone().expect("block");
        assert_eq!((block.wear, block.age, block.dirt), (0.5, 0.0, 0.0));
        assert_eq!(block.worn.worn_roughness, 0.2);
        assert_eq!(block.worn.metal_color, WornSurfaceParams::default().metal_color);
        let text = mat.to_ron_string().expect("ron");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("reload"), mat);
    }

    #[test]
    fn out_of_range_weathering_values_are_rejected() {
        type Edit = fn(&mut WeatheringParams, f32);
        for bad in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
            let edits: [(&str, Edit); 4] = [
                ("weathering_wear", |w, v| w.wear = v),
                ("weathering_age", |w, v| w.age = v),
                ("weathering_dirt", |w, v| w.dirt = v),
                ("weathering_dust_color", |w, v| w.worn.dust_color[1] = v),
            ];
            for (expected, edit) in edits {
                let mut block = WeatheringParams::default();
                edit(&mut block, bad);
                let mut m = MaterialAssetRon::default_standard();
                m.weathering = Some(block);
                assert!(
                    matches!(m.validate(), Err(MaterialError::InvalidParam { name, .. }) if name == expected),
                    "{expected} = {bad}"
                );
            }
        }
    }

    #[test]
    fn a_bare_film_block_takes_the_extension_defaults() {
        let v4 = br#"(
            format_version: 4,
            shader: standard,
            base: (),
            thin_film: (),
        )"#;
        let film = MaterialAssetRon::from_ron(v4)
            .expect("v4")
            .thin_film
            .expect("block");
        assert_eq!(film, ThinFilmParams::default());
        assert_eq!(film.factor, 0.0);
        assert_eq!(film.ior, 1.3);
        assert_eq!((film.thickness_min, film.thickness_max), (100.0, 400.0));
        assert!(film.factor_map.is_none() && film.thickness_map.is_none());
    }

    #[test]
    fn a_film_with_maps_round_trips_ron_and_postcard() {
        let mut mat = MaterialAssetRon::default_standard();
        mat.thin_film = Some(ThinFilmParams {
            factor: 0.75,
            factor_map: Some(TextureSlot::Path("textures/film_mask.png".to_string())),
            ior: 1.45,
            thickness_min: 150.0,
            thickness_max: 620.0,
            thickness_map: Some(TextureSlot::Asset(asset_id())),
        });
        let text = mat.to_ron_string().expect("ron");
        assert!(text.contains("thickness_max: 620.0"), "{text}");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("parse"), mat);
        let cooked = CookedStandardMaterial::new(mat);
        let bytes = cooked.to_postcard().expect("postcard");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes).expect("decode"),
            cooked
        );
    }

    /// Every pak shipped before the film holds version 4 materials: they load, as no film, with
    /// every other field intact.
    #[test]
    fn a_version_4_payload_loads_with_no_film() {
        let mut older = slotted_material();
        older.format_version = 3;
        let mut bytes = CookedStandardMaterial {
            version: 4,
            authored: older,
        }
        .to_postcard()
        .expect("postcard");
        // A version 4 body ends where the film's `None` byte starts: eleven fields came after it.
        for _ in 0..11 {
            assert_eq!(bytes.pop(), Some(0));
        }
        let loaded = CookedStandardMaterial::from_postcard(&bytes).expect("version 4 loads");
        assert_eq!(loaded, CookedStandardMaterial::new(slotted_material()));
    }

    /// Every pak cooked with the film and before the weather holds version 5 materials: they load
    /// with the default weather response and their film intact (spec 99 § 7.3).
    #[test]
    fn a_version_5_payload_loads_with_the_default_weather() {
        let mut current = slotted_material();
        current.thin_film = Some(ThinFilmParams {
            factor: 0.5,
            ..ThinFilmParams::default()
        });
        let mut older = current.clone();
        older.format_version = 4;
        let mut bytes = CookedStandardMaterial {
            version: 5,
            authored: older,
        }
        .to_postcard()
        .expect("postcard");
        // A version 5 body ends where the weather's `None` byte starts: ten fields came after it.
        for _ in 0..10 {
            assert_eq!(bytes.pop(), Some(0));
        }
        let loaded = CookedStandardMaterial::from_postcard(&bytes).expect("version 5 loads");
        assert_eq!(loaded, CookedStandardMaterial::new(current));
        assert_eq!(loaded.authored.weather, None);
        bytes.truncate(bytes.len() / 2);
        let err = CookedStandardMaterial::from_postcard(&bytes).expect_err("truncated");
        assert!(
            matches!(err, MaterialLoadError::UnsupportedVersion { found: 5, .. }),
            "{err}"
        );
    }

    #[test]
    fn a_v4_document_migrates_to_the_default_weather() {
        let v4 = br#"(
            format_version: 4,
            shader: standard,
            base: (roughness: 0.7),
            thin_film: (factor: 0.25),
        )"#;
        let mat = MaterialAssetRon::from_ron(v4).expect("v4");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.weather, None);
        assert_eq!(mat.thin_film.expect("kept").factor, 0.25);
        let text = String::from_utf8(migrate_material_ron_bytes(v4).expect("rewrite")).expect("utf8");
        assert!(
            text.contains(&format!("format_version: {MATERIAL_FORMAT_VERSION}")),
            "{text}"
        );
        assert!(!text.contains("weather"), "{text}");
    }

    #[test]
    fn a_v7_document_migrates_to_v8_without_size_or_card_maps() {
        let v7 = br#"(
            format_version: 7,
            shader: standard,
            base: (roughness: 0.2),
            transmission: (factor: 0.9),
            transmission_roughness: 0.35,
        )"#;
        let mat = MaterialAssetRon::from_ron(v7).expect("v7");
        assert_eq!(mat.format_version, MATERIAL_FORMAT_VERSION);
        assert_eq!(mat.transmission_roughness, Some(0.35));
        assert_eq!(mat.real_size_mm, None);
        assert_eq!(mat.card_maps, None);
        let text = String::from_utf8(migrate_material_ron_bytes(v7).expect("rewrite")).expect("utf8");
        assert!(
            text.contains(&format!("format_version: {MATERIAL_FORMAT_VERSION}")),
            "{text}"
        );
        assert!(!text.contains("real_size_mm"), "{text}");
        assert!(!text.contains("card_maps"), "{text}");
    }

    #[test]
    fn v8_real_size_and_card_maps_round_trip_and_invalid_size_is_rejected() {
        let v9 = br#"(
            format_version: 9,
            shader: standard,
            base: (
                base_color_map: "textures/grass_t0.png",
                normal_map: "textures/grass_t1.png",
            ),
            real_size_mm: (180.0, 240.0),
            card_maps: (
                strand_map: "textures/grass_t2.png",
                flow_map: "textures/grass_t3.png",
            ),
        )"#;
        let mat = MaterialAssetRon::from_ron(v9).expect("v9");
        assert_eq!(mat.real_size_mm, Some([180.0, 240.0]));
        assert_eq!(
            mat.base.base_color_map,
            Some(TextureSlot::Path("textures/grass_t0.png".to_string()))
        );
        assert_eq!(
            mat.base.normal_map,
            Some(TextureSlot::Path("textures/grass_t1.png".to_string()))
        );
        let cards = mat.card_maps.as_ref().expect("card maps");
        assert_eq!(
            cards.strand_map,
            Some(TextureSlot::Path("textures/grass_t2.png".to_string()))
        );
        assert_eq!(
            cards.flow_map,
            Some(TextureSlot::Path("textures/grass_t3.png".to_string()))
        );
        let text = mat.to_ron_string().expect("ron");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("reload"), mat);
        let cooked = CookedStandardMaterial::new(mat.clone());
        let bytes = cooked.to_postcard().expect("postcard");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes)
                .expect("decode")
                .authored,
            mat
        );
        // Bare `card_maps: ()` defaults both slots to `None` and omits them on save.
        let bare = br#"(format_version: 9, shader: standard, base: (), card_maps: ())"#;
        let bare_mat = MaterialAssetRon::from_ron(bare).expect("bare card_maps");
        assert_eq!(bare_mat.card_maps, Some(CardMapSlots::default()));
        let bare_text = bare_mat.to_ron_string().expect("ron");
        assert!(!bare_text.contains("strand_map") && !bare_text.contains("flow_map"));
        assert_eq!(
            MaterialAssetRon::from_ron(bare_text.as_bytes()).expect("reload bare"),
            bare_mat
        );
        // Non-positive or non-finite physical tile sizes are refused.
        for bad in [
            [0.0, 100.0],
            [100.0, 0.0],
            [-10.0, 100.0],
            [100.0, -0.5],
            [f32::NAN, 100.0],
            [100.0, f32::INFINITY],
        ] {
            let mut m = MaterialAssetRon::default_standard();
            m.real_size_mm = Some(bad);
            assert!(
                matches!(
                    m.validate(),
                    Err(MaterialError::InvalidParam {
                        name: "real_size_mm",
                        ..
                    })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_weather_block_round_trips_and_a_bare_one_is_the_default() {
        let bare = br#"(
            format_version: 5,
            shader: standard,
            base: (),
            weather: (),
        )"#;
        let weather = MaterialAssetRon::from_ron(bare)
            .expect("v5")
            .weather
            .expect("block");
        assert_eq!(weather, MaterialWeatherParams::default());
        assert_eq!(
            (weather.porosity, weather.wet, weather.snow, weather.puddles),
            (None, 1.0, 1.0, false)
        );
        let mut mat = MaterialAssetRon::default_standard();
        mat.weather = Some(MaterialWeatherParams {
            porosity: Some(0.6),
            wet: 0.8,
            snow: 0.0,
            puddles: true,
        });
        let text = mat.to_ron_string().expect("ron");
        assert!(text.contains("porosity: Some(0.6)"), "{text}");
        assert_eq!(MaterialAssetRon::from_ron(text.as_bytes()).expect("parse"), mat);
        let derived = MaterialAssetRon {
            weather: Some(MaterialWeatherParams::default()),
            ..MaterialAssetRon::default_standard()
        };
        assert!(!derived.to_ron_string().expect("ron").contains("porosity"));
        let cooked = CookedStandardMaterial::new(mat);
        let bytes = cooked.to_postcard().expect("postcard");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes).expect("decode"),
            cooked
        );
    }

    #[test]
    fn a_weather_response_out_of_range_is_refused() {
        for bad in [
            MaterialWeatherParams {
                porosity: Some(1.5),
                ..MaterialWeatherParams::default()
            },
            MaterialWeatherParams {
                wet: -0.1,
                ..MaterialWeatherParams::default()
            },
            MaterialWeatherParams {
                snow: f32::NAN,
                ..MaterialWeatherParams::default()
            },
        ] {
            let mat = MaterialAssetRon {
                weather: Some(bad),
                ..MaterialAssetRon::default_standard()
            };
            assert!(
                matches!(mat.validate(), Err(MaterialError::InvalidWeather(_))),
                "{bad:?}"
            );
        }
        let text = br#"(format_version: 5, shader: standard, base: (), weather: (wet: 2.0))"#;
        assert!(MaterialAssetRon::from_ron(text).is_err());
    }

    #[test]
    fn non_finite_or_out_of_range_base_scalars_fail_validation() {
        let edit: [fn(&mut StandardMaterialParams); 6] = [
            |b| b.ior = -1.0,
            |b| b.ior = 0.5,
            |b| b.roughness = f32::NAN,
            |b| b.metallic = 2.0,
            |b| b.emissive_strength = f32::INFINITY,
            |b| b.emissive_strength = -1.0,
        ];
        for e in edit {
            let mut mat = MaterialAssetRon::default_standard();
            e(&mut mat.base);
            assert!(matches!(mat.validate(), Err(MaterialError::InvalidParam { .. })));
        }
        assert!(MaterialAssetRon::default_standard().validate().is_ok());
    }

    #[test]
    fn a_version_older_than_4_is_rejected_for_a_recook() {
        let mut bytes = CookedStandardMaterial::new(slotted_material())
            .to_postcard()
            .expect("postcard");
        bytes[0] = 3;
        let err = CookedStandardMaterial::from_postcard(&bytes).expect_err("stale");
        assert!(
            matches!(err, MaterialLoadError::UnsupportedVersion { found: 3, .. }),
            "{err}"
        );
    }

    #[test]
    fn cooked_file_round_trip_keeps_texture_slots() {
        let cooked = CookedStandardMaterial::new(slotted_material());
        let payload = cooked.to_postcard().expect("payload");
        let header = CookedHeader {
            format_version: COOKED_FORMAT_VERSION,
            type_tag: AssetTypeTag::standard_material().0,
            asset_id: asset_id(),
            importer_version: pack_importer_version(1, 1, 0),
            dependencies: vec![asset_id()],
            payload_len: payload.len() as u64,
        };
        let file = encode_cooked_file(&header, &payload).expect("file");
        let (header_back, loaded) = load_material_bytes(&file).expect("load");
        assert_eq!(header_back.asset_id, asset_id());
        assert_eq!(loaded, cooked);
        assert!(matches!(
            loaded.authored.base.base_color_map,
            Some(TextureSlot::Path(ref path)) if path == "textures/albedo.png"
        ));
        assert!(matches!(
            loaded.authored.base.normal_map,
            Some(TextureSlot::Asset(id)) if id == asset_id()
        ));
    }
}

#[cfg(test)]
mod shader_spelling_tests {
    use super::{
        CookedStandardMaterial, MaterialAssetRon, MaterialShaderRef, SheenParams, SilhouettePomParams,
        SpecularParams, WeatheringParams, WornSurfaceParams, material_schema_fingerprint,
    };

    #[test]
    fn both_v1_shader_spellings_load() {
        // Documented form and the snake_case form older v1 files were saved with.
        for text in ["Standard", "standard"] {
            let shader: MaterialShaderRef = ron::from_str(text).expect(text);
            assert_eq!(shader, MaterialShaderRef::Standard, "{text}");
        }
        // Saving keeps the pre-existing v1 spelling.
        assert_eq!(
            ron::to_string(&MaterialShaderRef::Standard).expect("ser"),
            "standard"
        );
    }

    /// A regression guard: dropping `rename_all` (or the UpperCamel aliases) from
    /// [`MaterialShaderRef`] changed the wire spelling without tripping `check-formats`, because
    /// the fingerprint did not hash variant names. Both spellings must stay in the fingerprint.
    #[test]
    fn fingerprint_hashes_the_wire_spellings() {
        let fingerprint = material_schema_fingerprint();
        for spelling in [
            "standard", "Standard", "custom", "Custom", "opaque", "mask", "blend",
        ] {
            assert!(
                fingerprint
                    .split(';')
                    .any(|list| list.split(',').any(|n| n == spelling)),
                "{spelling} missing from the fingerprint: {fingerprint}"
            );
        }
    }

    /// A missing silhouette block stays off, and a set block round-trips through RON and postcard.
    #[test]
    fn silhouette_pom_block_round_trips_and_a_missing_block_stays_off() {
        let plain = MaterialAssetRon::default_standard();
        assert!(plain.silhouette_pom.is_none());
        let text = plain.to_ron_string().expect("ron");
        assert!(!text.contains("silhouette_pom"), "{text}");
        assert_eq!(
            MaterialAssetRon::from_ron(text.as_bytes())
                .expect("parse")
                .silhouette_pom,
            None
        );
        let mut mat = plain;
        mat.silhouette_pom = Some(SilhouettePomParams {
            fade_start: 8.0,
            fade_end: -1.0,
            opt_in: true,
            clip_mask: true,
            compute_curvature: true,
        });
        let text = mat.to_ron_string().expect("ron");
        assert!(text.contains("opt_in: true"), "{text}");
        let loaded = MaterialAssetRon::from_ron(text.as_bytes()).expect("parse");
        assert_eq!(loaded.silhouette_pom, mat.silhouette_pom);
        let cooked = CookedStandardMaterial::new(loaded);
        let bytes = cooked.to_postcard().expect("cook");
        assert_eq!(
            CookedStandardMaterial::from_postcard(&bytes)
                .expect("decode")
                .authored
                .silhouette_pom,
            mat.silhouette_pom
        );
    }

    /// The specular, sheen, silhouette and weathering blocks are nested structs, so their field lists
    /// must be hashed for a field change inside a block to trip `check-formats`.
    #[test]
    fn fingerprint_hashes_the_nested_blocks() {
        let fingerprint = material_schema_fingerprint();
        for (name, fields) in [
            (
                "specular",
                regia_core::schema::try_serde_field_names::<SpecularParams>(),
            ),
            (
                "sheen",
                regia_core::schema::try_serde_field_names::<SheenParams>(),
            ),
            (
                "silhouette_pom",
                regia_core::schema::try_serde_field_names::<SilhouettePomParams>(),
            ),
            (
                "weathering",
                regia_core::schema::try_serde_field_names::<WeatheringParams>(),
            ),
            (
                "worn",
                regia_core::schema::try_serde_field_names::<WornSurfaceParams>(),
            ),
        ] {
            let fields = fields.unwrap_or_else(|e| panic!("{name}: {e}")).join(",");
            assert!(
                fingerprint.split(';').any(|list| list == fields),
                "the {name} block ({fields}) is missing from the fingerprint: {fingerprint}"
            );
        }
    }
}
