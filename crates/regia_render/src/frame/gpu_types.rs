// SPDX-License-Identifier: MPL-2.0
//! GPU-side layouts of the frame uniform, lights, objects, materials and shadow tiles, and
//! their packing (moved out of `frame.rs` unchanged, ADR-1552).

use super::*;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct LabFrame {
    pub(super) view_proj: [[f32; 4]; 4],
    pub(super) view: [[f32; 4]; 4],
    /// `xyz` eye. `w` is 1 when the frame is an interior: neutral ambient floor,
    /// and probe bounce is added instead of replacing the sky.
    pub(super) camera_pos: [f32; 4],
    pub(super) params: [f32; 4],
    pub(super) screen: [f32; 4],
    pub(super) extra: [f32; 4],
    /// `x` = post enabled, `y` = EV100 exposure multiplier (`1 / (1.2 · 2^EV100)`),
    /// `z` = procedural-sky radiance scale, `w` = flat ambient lux.
    pub(super) post_exposure: [f32; 4],
    /// Fog params: density, height_falloff, base_height, enabled.
    pub(super) fog_params: [f32; 4],
    /// Fog colour rgb (a unused).
    pub(super) fog_color: [f32; 4],
    /// `x` = shadow filter mode, `y` = GI (2 when probes are bound), `z` =
    /// reflection-probe budget, `w` = temporal noise index (0 without temporal AA).
    pub(super) quality: [f32; 4],
    /// Previous frame's un-jittered view-projection (motion vectors).
    pub(super) prev_view_proj: [[f32; 4]; 4],
    /// This frame's view-projection without the TAAU jitter.
    pub(super) unjittered_view_proj: [[f32; 4]; 4],
    /// `x` = PCSS blocker-search taps, `y` = PCSS filter taps (`0` keeps 12/16).
    /// `z` = 1 when the profile allows parallax occlusion. `w` = local-shadow
    /// debug (0 off, 1 shadow factor, 2 atlas tile). `quality.w` stays the
    /// temporal noise index.
    pub(super) pcss: [f32; 4],
    /// Interior volume that contains the eye: centre (`w` = 1 when set). While set, pixels
    /// inside any box of [`Self::interior_boxes`] take the interior shade; the rest of the view
    /// keeps the sky.
    pub(super) interior_center: [f32; 4],
    /// Half extents of [`Self::interior_center`]'s box; `w` = 1 when masked materials use
    /// the hashed alpha test (TSR frames).
    pub(super) interior_half: [f32; 4],
    /// Planet-shine fill: `xyz` toward the sky body, `w` = 1 when on.
    pub(super) fill_dir: [f32; 4],
    /// Planet-shine colour · lux; `w` = material texture mip bias (negative under TSR
    /// upscaling, 0 otherwise).
    pub(super) fill_color: [f32; 4],
    /// Specular AA: `x` = screen-space variance (0 off), `y` = kernel threshold, `z` = Toksvig
    /// quantisation floor ([`FrameQuality::specular_aa`]). `w` = 1 when the IBL is a reference
    /// studio's environment ([`FrameRenderer::set_studio_sky`]), which the sky draw then shows
    /// as the background.
    pub(super) specular_aa: [f32; 4],
    /// Cloud transmittance map (ADR-320): extent, layer base and top, `w` = 1 when it shadows
    /// the sun term. Zero leaves the forward pass as before.
    pub(super) cloud_sun: [f32; 4],
    /// The image light's ground plane ([`crate::EnvGroundPlane`]): height, radius (0 = unbounded),
    /// centre x, z.
    pub(super) env_ground: [f32; 4],
    /// Its radiance (cd/m²); `w` = 1 when the plane is on.
    pub(super) env_ground_light: [f32; 4],
    /// `x` = image-light debug view (0 lit, 1 image light only, 2 occlusion terms), `y` = sky
    /// draw's background (0 the environment, 1 solid, 2 gradient, 3 image), `z` = local captures,
    /// `w` = their highest mip.
    pub(super) env_view: [f32; 4],
    /// Background parameters (`lab_forward.wgsl`).
    pub(super) background: [[f32; 4]; 3],
    /// Local captures: box centre, `w` = blend weight.
    pub(super) capture_center: [[f32; 4]; 4],
    /// Local captures: half extents, `w` = fade distance.
    pub(super) capture_half: [[f32; 4]; 4],
    /// Surface weather (spec 99): wetness, puddles, snow cover, ripple. All zero skips it.
    pub(super) weather: [f32; 4],
    /// The weather clock, the occlusion tile's index (-1 none), the occlusion extent, and the
    /// precipitation's extinction (1/m).
    pub(super) weather2: [f32; 4],
    /// Graph clock when bit 7 of [`Self::interior_half`] `.w` is set: time, previous time,
    /// wind x, wind z. Time-reading graphs read this instead of parameter slot 0 (ADR-5160).
    pub(super) clock: [f32; 4],
    /// Lights-and-views block (ADR-7211, [`crate::LightsViewsUniform`]): `x` = the forward
    /// shader's debug view, `y` = extra directional lights, `z` = ambient volumes.
    pub(super) view_mode: [f32; 4],
    /// Extra directional lights: travel direction (`w` = 1), color × lux.
    pub(super) extra_dir: [[f32; 4]; 2 * crate::MAX_EXTRA_DIRECTIONAL],
    /// Ambient volumes: centre (`w` = blend distance), half extents, irradiance.
    pub(super) ambient_box: [[f32; 4]; 3 * crate::MAX_AMBIENT_VOLUMES],
    /// Ambient volumes: rotation from the world into each box's frame (quaternion `xyzw`).
    pub(super) ambient_rot: [[f32; 4]; crate::MAX_AMBIENT_VOLUMES],
    /// Capsule occlusion (ADR-11270, [`crate::capsule_occlusion`]): `x` = capsules, `y` =
    /// characters (0 = off: the forward passes skip the term), `z` = strength, `w` = 1 for the
    /// debug view.
    pub(super) capsule_head: [f32; 4],
    /// Per character: bounding centre (`w` = reach), then first capsule and capsule count.
    pub(super) capsule_chars: [[f32; 4]; 2 * crate::MAX_OCCLUSION_CHARACTERS],
    /// Per capsule: one end (`w` = radius), the other end.
    pub(super) capsules: [[f32; 4]; 2 * crate::MAX_OCCLUSION_CAPSULES],
    /// Linear RGB multiplier on the flat ambient (`post_exposure[3]`) and its interior floor
    /// (`FrameRenderer::set_ambient_tint` times `FrameRenderer::set_ambient_color`); `w` is 1 when the
    /// procedural sky's colors shade the flat ambient, 0 when the ambient color replaces them.
    pub(super) ambient_tint: [f32; 4],
    /// Interior volumes the forward passes classify each fragment against (ADR-14801): `x` = rows
    /// in use in [`Self::interior_boxes`]. 0 unless the eye is in a volume
    /// ([`Self::interior_center`] set).
    pub(super) interior_list_head: [f32; 4],
    /// Per volume: centre (`w` = 1), then half extents grown by the 2 cm face margin. Row 0 is
    /// the eye's box, the rest the volumes nearest the eye ([`crate::interior_shade_slots`]).
    pub(super) interior_boxes: [[f32; 4]; 2 * crate::MAX_INTERIOR_SHADE_VOLUMES],
    /// The studio image light's lookup yaw (`crate::frame::studio_state::StudioState::env_yaw_uniform`):
    /// `x` = cos, `y` = sin of the effective azimuth rotation around world +Y, `z` = 1 when the
    /// yaw is camera-relative. `[1, 0, 0, 0]` (yaw 0) leaves every frame unchanged.
    pub(super) env_yaw: [f32; 4],
}

/// `(time, previous time, wind x, wind z)` for [`LabFrame::clock`] and the shadow and velocity
/// uniforms.
pub(super) fn graph_clock_row(time: (f32, f32), wind: [f32; 2]) -> [f32; 4] {
    [time.0, time.1, wind[0], wind[1]]
}

/// Bytes of [`LabFrame`] the shared draw's light code reads (`shared_local_lights.wgsl`'s
/// `EllFrame`: every field before `interior_center`).
pub(crate) const LAB_FRAME_LIGHTS_PREFIX: usize = std::mem::offset_of!(LabFrame, interior_center);

/// `(field, offset)` of [`LabFrame`]'s first [`LAB_FRAME_LIGHTS_PREFIX`] bytes, for the test that
/// keeps `shared_local_lights.wgsl`'s `EllFrame` equal to it.
#[cfg(test)]
pub(crate) fn lab_frame_prefix_offsets() -> Vec<(String, u32)> {
    use std::mem::offset_of;
    [
        ("view_proj", offset_of!(LabFrame, view_proj)),
        ("view", offset_of!(LabFrame, view)),
        ("camera_pos", offset_of!(LabFrame, camera_pos)),
        ("params", offset_of!(LabFrame, params)),
        ("screen", offset_of!(LabFrame, screen)),
        ("extra", offset_of!(LabFrame, extra)),
        ("post_exposure", offset_of!(LabFrame, post_exposure)),
        ("fog_params", offset_of!(LabFrame, fog_params)),
        ("fog_color", offset_of!(LabFrame, fog_color)),
        ("quality", offset_of!(LabFrame, quality)),
        ("prev_view_proj", offset_of!(LabFrame, prev_view_proj)),
        ("unjittered_view_proj", offset_of!(LabFrame, unjittered_view_proj)),
        ("pcss", offset_of!(LabFrame, pcss)),
    ]
    .into_iter()
    .map(|(name, offset)| (name.to_owned(), offset as u32))
    .collect()
}

/// Size of one [`GpuLight`] record.
#[cfg(test)]
pub(crate) const GPU_LIGHT_BYTES: usize = size_of::<GpuLight>();

/// Size of one [`ShadowTileGpu`] record.
#[cfg(test)]
pub(crate) const SHADOW_TILE_BYTES: usize = size_of::<ShadowTileGpu>();

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct GpuLight {
    pub(super) position_kind: [f32; 4],
    pub(super) color_intensity: [f32; 4],
    pub(super) direction_radius: [f32; 4],
    pub(super) cone_shadow: [f32; 4],
    pub(super) specular_cone: [f32; 4],
    pub(super) polynomial: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ObjectData {
    pub(super) model: [[f32; 4]; 4],
    /// `x` is the first joint of this mesh in the shared palette.
    /// `y` is [`crate::FrameMesh::lod_dither`] as `f32` bits (`0` = drawn whole).
    /// `z` and `w` are the render-override lanes.
    pub(super) skin: [u32; 4],
}

// `lab_shadow.wgsl` and `velocity.wgsl` declare this block as an opaque `vec4` array before
// a material graph's parameters (`surface_graph::GRAPH_STANDARD_VEC4S`).
const _: () = assert!(size_of::<GpuMaterial>() == crate::surface_graph::GRAPH_STANDARD_VEC4S * 16);

/// Bytes of a standard material's arena record on the texture table path (ADR-863): the
/// constants, then the table indices (`LabMaterial::texture_indices` in the shaders).
pub(crate) const TABLE_RECORD_BYTES: u64 =
    size_of::<GpuMaterial>() as u64 + crate::texture_table::TABLE_INDEX_BYTES;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct GpuMaterial {
    pub(super) base_color: [f32; 4],
    pub(super) factors: [f32; 4],
    pub(super) emissive: [f32; 4],
    pub(super) alpha: [f32; 4],
    /// Detail albedo, normal, and roughness strengths.
    pub(super) detail: [f32; 4],
    /// Detail UV scale, fade start, fade end.
    pub(super) detail_fade: [f32; 4],
    /// Clearcoat, clearcoat roughness, anisotropy, rotation.
    pub(super) coat: [f32; 4],
    /// Specular occlusion, multi-scatter, parallax scale, parallax max steps.
    pub(super) response: [f32; 4],
    /// Wear intensity, roughness bias, metallic bias, source.
    pub(super) wear: [f32; 4],
    /// Wear tint and contrast.
    pub(super) wear_tint: [f32; 4],
    /// Parallax min steps, wear bias, transmission, dielectric F0.
    pub(super) pom: [f32; 4],
    /// Volume transmittance at normal incidence (rgb, `KHR_materials_volume`), w = volume
    /// thickness (the screen-space refraction offset).
    pub(super) transmit: [f32; 4],
    /// Shading model block (`crate::shading_model`): zeros are the standard model.
    pub(super) shading: [[f32; 4]; crate::shading_model::SHADING_VEC4S],
    /// Hair cards (`crate::hair`): shifts and exponents; strengths, transmission and strategy;
    /// tip color and alpha; ramp range, root alpha and shift jitter; root color and streak
    /// density. All zero unless the material enables hair. When hair is off, `[0][1..4]` holds the
    /// silhouette-POM fade start, fade end and opt-in, and `[1][0]` its clip mask (ADR-16683).
    pub(super) hair: [[f32; 4]; 5],
    /// Multi-tile (1001-based UDIM) grid (`[cols, rows, slot_mask, 0.0]`, `crate::uv_tiles`).
    /// All zero when single-tile.
    pub(super) uv_tile: [f32; 4],
}

/// Whether this device links the silhouette-POM pipelines.
///
/// They hold the full forward shader plus the silhouette march, more than an Adreno driver links
/// (`FORWARD_TRIM`). Every draw keeps the offset march there and no pass displaces depth.
#[must_use]
pub(super) fn silhouette_pipelines_link() -> bool {
    !crate::shader_workarounds::sun_shadow_pcf_only()
}

/// The depth prepass should write this material's displaced depth (ADR-16683).
///
/// Hair keeps `hair[1].w` at 1, 2 or 3, and that path owns `hair[0]`, so a hair material never
/// displaces. `profile_on` is the frame's silhouette-POM flag; `hair[0].w` is the per-material
/// opt-in mobile and web read. The scale is `response.z`.
#[must_use]
pub(super) fn material_displaces_depth(params: &GpuMaterial, profile_on: bool) -> bool {
    let hair_off = params.hair[1][3] < 0.5;
    let opt_in = params.hair[0][3] > 0.5;
    silhouette_pipelines_link() && params.response[2] > 1.0e-5 && hair_off && (profile_on || opt_in)
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ShadowTileGpu {
    pub(super) view_proj: [[f32; 4]; 4],
    pub(super) uv: [f32; 4],
    /// Receiver-side bias (see the WGSL `ShadowTile::bias`): `x` = texel size
    /// (for perspective tiles, per unit view depth), `y` = depth-extent term
    /// (`1/near − 1/far` perspective, `1/extent` orthographic), `z` = 1.0 when
    /// the tile is perspective, `w` = source radius in metres (PCSS penumbra).
    pub(super) bias: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ShadowVp {
    pub(super) light_view_proj: [[f32; 4]; 4],
    /// Time, previous time, wind x, wind z. Read when [`Self::clock_live`] `.x` is above 0.5.
    pub(super) clock: [f32; 4],
    /// `x` is 1 when a graph reads [`Self::clock`] instead of its material slot 0.
    pub(super) clock_live: [f32; 4],
}

pub(super) fn pack_light(light: &crate::LabLocalLight, shadow_tile: i32) -> GpuLight {
    // Point lights carry luminous power in lumens; the shader's inverse-square term expects
    // candela. KHR_lights_punctual § 5.3: luminous intensity (cd) = luminous power (lm) / 4π.
    let lumens_to_candela: f32 = 1.0 / (4.0 * std::f32::consts::PI);
    match *light {
        crate::LabLocalLight::Point(p) => GpuLight {
            specular_cone: [p.color[0], p.color[1], p.color[2], 1.0],
            polynomial: [0.0; 4],
            position_kind: [p.position[0], p.position[1], p.position[2], 1.0],
            color_intensity: [
                p.color[0],
                p.color[1],
                p.color[2],
                p.intensity * lumens_to_candela,
            ],
            direction_radius: [0.0, -1.0, 0.0, p.radius],
            // w: the sphere source of the specular (`LightSourceSize`); 0 = punctual.
            cone_shadow: [
                1.0,
                0.0,
                shadow_tile as f32,
                crate::light_source::specular_source_radius(p.source_radius),
            ],
        },
        crate::LabLocalLight::Spot(s) => {
            // A shadowed spot is lit only inside the angle its shadow tile covers; outside the
            // tile the shadow lookup reads "lit", so a wider cone would light through geometry.
            let (inner, outer) = if shadow_tile >= 0 {
                let outer = s.outer_angle.min(super::shadow_plan::SPOT_SHADOW_MAX_HALF_ANGLE);
                (s.inner_angle.min(outer), outer)
            } else {
                (s.inner_angle, s.outer_angle)
            };
            GpuLight {
                specular_cone: [s.color[0], s.color[1], s.color[2], 1.0],
                polynomial: [0.0; 4],
                position_kind: [s.position[0], s.position[1], s.position[2], 2.0],
                color_intensity: [s.color[0], s.color[1], s.color[2], s.intensity],
                direction_radius: [s.direction[0], s.direction[1], s.direction[2], s.range],
                cone_shadow: [
                    inner.cos(),
                    outer.cos(),
                    shadow_tile as f32,
                    crate::light_source::specular_source_radius(s.source_radius),
                ],
            }
        }
    }
}

/// The GPU form of `mat`. A color that is NaN or infinite packs as 0 (ADR-869): bounced light would
/// carry it to every surface around.
pub(super) fn pack_material(mat: &LabMaterial) -> GpuMaterial {
    use crate::forward::finite_or_zero;
    let mut packed = GpuMaterial {
        base_color: mat.base_color.map(finite_or_zero),
        factors: [
            mat.metallic,
            mat.roughness,
            mat.normal_scale,
            mat.occlusion_strength,
        ],
        emissive: [
            finite_or_zero(mat.emissive[0]),
            finite_or_zero(mat.emissive[1]),
            finite_or_zero(mat.emissive[2]),
            finite_or_zero(mat.emissive_intensity),
        ],
        alpha: [
            crate::hair::effective_alpha_mode(mat) as f32,
            mat.alpha_cutoff,
            // Bit 0: unlit. Bit 4: no fog (`MATERIAL_NO_FOG` in the forward shaders, ADR-10908).
            // Bits 1-3 are added by `ensure_material` (the normal map's layout, a cooked map).
            (if mat.unlit { 1.0 } else { 0.0 }) + if mat.fog { 0.0 } else { 16.0 },
            // Bit 0: packed ORM. Bit 1: per-vertex occlusion (`crate::vertex_ao`). Above them the
            // weather response, 0 by default (`WeatherResponse::packed_bits`).
            (if mat.orm_packed
                && (mat.occlusion_map.is_some()
                    || mat.compressed.as_ref().is_some_and(|c| c.occlusion.is_some()))
            {
                1.0
            } else {
                0.0
            }) + crate::vertex_ao::flag_bit(mat)
                + mat.weather.packed_bits() as f32
                + match mat.hard_surface.detail_uv {
                    crate::DetailUv::Uv0Scaled => 0.0,
                    // Hair keeps `hair_c` for its tip color, so the projection falls back to UV0.
                    crate::DetailUv::WorldXz { .. } => {
                        if mat.hair.enabled {
                            0.0
                        } else {
                            crate::DETAIL_WORLD_XZ_FLAG as f32
                        }
                    }
                    crate::DetailUv::MeshUv1 => crate::DETAIL_MESH_UV1_FLAG as f32,
                },
        ],
        detail: [
            mat.hard_surface.detail_albedo_strength,
            mat.hard_surface.detail_normal_strength,
            mat.hard_surface.detail_roughness_strength,
            0.0,
        ],
        // Scale and fade in every mode. The WorldXz origin rides in `hair_c.xy` (ADR-16444).
        detail_fade: [
            mat.hard_surface.detail_uv_scale[0],
            mat.hard_surface.detail_uv_scale[1],
            mat.hard_surface.detail_fade_start,
            mat.hard_surface.detail_fade_end,
        ],
        coat: [
            mat.hard_surface.clearcoat,
            mat.hard_surface.clearcoat_roughness,
            mat.hard_surface.anisotropy,
            mat.hard_surface.anisotropy_rotation,
        ],
        response: [
            mat.hard_surface.specular_occlusion,
            mat.hard_surface.multi_scatter,
            mat.hard_surface.pom_scale,
            mat.hard_surface.pom_max_steps,
        ],
        wear: [
            mat.hard_surface.edge_intensity,
            mat.hard_surface.edge_roughness_bias,
            mat.hard_surface.edge_metallic_bias,
            mat.hard_surface.edge_source,
        ],
        wear_tint: [
            mat.hard_surface.edge_tint[0],
            mat.hard_surface.edge_tint[1],
            mat.hard_surface.edge_tint[2],
            mat.hard_surface.edge_contrast,
        ],
        pom: [
            mat.hard_surface.pom_min_steps,
            mat.hard_surface.edge_bias,
            mat.transmission.clamp(0.0, 1.0),
            dielectric_f0(mat.ior),
        ],
        transmit: [
            mat.transmission_tint[0].clamp(0.0, 1.0),
            mat.transmission_tint[1].clamp(0.0, 1.0),
            mat.transmission_tint[2].clamp(0.0, 1.0),
            mat.transmission_thickness.max(0.0),
        ],
        shading: {
            // Authored dielectric specular and sheen (`crate::dielectric_response`); zeros are the standard
            // model with the extension defaults.
            let mut block = [[0.0; 4]; crate::shading_model::SHADING_VEC4S];
            crate::dielectric_response::overlay_authored(&mut block, &mat.specular, &mat.sheen);
            block
        },
        // Rough transmission (ADR-2075) rides in `hair_a.x` of a material without hair.
        // Silhouette POM (ADR-16683) takes `hair_a.yzw` and `hair_b.x`, which no other non-hair
        // feature reads.
        // WorldXz origin, the second detail set and the triplanar threshold ride in the
        // remaining hair lanes while hair is off (ADR-16444), and an active season map
        // (ADR-16411) takes them when set (stamped in `hair_e.w`).
        hair: crate::season_remap::pack_into_hair(
            mat,
            overlay_detail_on_hair(
                mat,
                overlay_silhouette_on_hair(
                    mat,
                    crate::rough_transmission::pack_into_hair(mat, crate::hair::pack_hair(&mat.hair)),
                ),
            ),
        ),
        uv_tile: mat.uv_tile_grid.to_gpu(),
    };
    if mat.hair.enabled && mat.card_maps.flags() != 0 {
        (packed.wear, packed.wear_tint) = mat.card_maps.pack();
        packed.detail[..3].fill(0.0);
    }
    packed
}

/// Writes the silhouette-POM parameters into the hair block of a material without hair.
///
/// `hair_a.y` and `hair_a.z` are the fade start and end, `hair_a.w` the per-material opt-in and
/// `hair_b.x` the clip mask. `hair_a.x` (transmission roughness), `hair_b.w` (the "not hair"
/// strategy, 0) and the lanes of the detail projection and the season map are left alone.
fn overlay_silhouette_on_hair(
    mat: &LabMaterial,
    mut hair: crate::hair::HairUniform,
) -> crate::hair::HairUniform {
    if mat.hair.enabled {
        return hair;
    }
    let hs = &mat.hard_surface;
    hair[0][1] = hs.pom_fade_start;
    hair[0][2] = hs.pom_fade_end;
    hair[0][3] = f32::from(u8::from(hs.pom_opt_in));
    hair[1][0] = f32::from(u8::from(hs.pom_clip_mask));
    hair
}

/// Writes detail-projection parameters into the hair block of a material without hair.
///
/// `hair_a.x` (transmission roughness) and `hair_b` (the "not hair" strategy, 0) stay as
/// [`pack_into_hair`](crate::rough_transmission::pack_into_hair) left them. `hair_c.xy` is the
/// WorldXz origin, `hair_c.zw` the slope axis, `hair_d.xy` the height axis, `hair_d.zw` the
/// triplanar threshold, `hair_e.xy` the second set's UV scale. A plain material stores nothing
/// but zeros there: the triplanar default is π/2, which the shader reads as "off" from a zero
/// lane, and a zero scale leaves the second set unsampled.
fn overlay_detail_on_hair(mat: &LabMaterial, mut hair: crate::hair::HairUniform) -> crate::hair::HairUniform {
    if mat.hair.enabled {
        return hair;
    }
    let hs = &mat.hard_surface;
    if let crate::DetailUv::WorldXz { origin } = hs.detail_uv {
        hair[2][0] = origin[0];
        hair[2][1] = origin[1];
    }
    hair[2][2] = hs.detail_slope_start;
    hair[2][3] = hs.detail_slope_width;
    hair[3][0] = hs.detail_height_start;
    hair[3][1] = hs.detail_height_width;
    if hs.detail_triplanar_slope != std::f32::consts::FRAC_PI_2 || hs.detail_triplanar_width != 0.0 {
        hair[3][2] = hs.detail_triplanar_slope;
        hair[3][3] = hs.detail_triplanar_width;
    }
    hair[4][0] = hs.detail_uv_scale_b[0];
    hair[4][1] = hs.detail_uv_scale_b[1];
    hair
}

pub(crate) use crate::dielectric_response::ior_f0 as dielectric_f0;

#[cfg(test)]
mod masked_raster_words {
    use super::GpuMaterial;
    use std::mem::offset_of;

    /// The alpha-tested cluster raster reads material arena records by word (ADR-3915): a layout
    /// change here must fail until `visbuffer/vis_raster_masked.wgsl` follows it.
    #[test]
    fn the_masked_raster_reads_the_alpha_words_of_the_record() {
        let shader = include_str!("../visbuffer/vis_raster_masked.wgsl");
        let word = |array_offset: usize, index: usize| (array_offset + index * 4) / 4;
        for (name, at) in [
            ("WORD_BASE_ALPHA", word(offset_of!(GpuMaterial, base_color), 3)),
            ("WORD_ALPHA_CUTOFF", word(offset_of!(GpuMaterial, alpha), 1)),
            ("WORD_ALPHA_FLAGS", word(offset_of!(GpuMaterial, alpha), 3)),
            ("WORD_MIN_LOD", word(offset_of!(GpuMaterial, detail), 3)),
        ] {
            let line = format!("const {name}: u32 = {at}u;");
            assert!(shader.contains(&line), "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_material_never_packs_a_non_finite_color() {
        let mat = LabMaterial {
            base_color: [f32::NAN, 0.5, f32::INFINITY, 1.0],
            emissive: [f32::NEG_INFINITY, 0.25, f32::NAN],
            emissive_intensity: f32::INFINITY,
            ..LabMaterial::default()
        };
        let packed = pack_material(&mat);
        assert_eq!(packed.base_color, [0.0, 0.5, 0.0, 1.0]);
        assert_eq!(packed.emissive, [0.0, 0.25, 0.0, 0.0]);
    }

    fn spot(outer: f32) -> crate::LabLocalLight {
        crate::LabLocalLight::Spot(crate::LabSpotLight {
            position: [0.0; 3],
            direction: [0.0, 0.0, -1.0],
            color: [1.0; 3],
            intensity: 1.0,
            range: 10.0,
            inner_angle: outer * 0.5,
            outer_angle: outer,
            cast_shadows: true,
            source_radius: None,
        })
    }

    #[test]
    fn a_shadowed_wide_spot_is_lit_only_where_its_tile_reaches() {
        let wide = std::f32::consts::FRAC_PI_2;
        let shadowed = pack_light(&spot(wide), 0);
        assert!(
            (shadowed.cone_shadow[1] - super::shadow_plan::SPOT_SHADOW_MAX_HALF_ANGLE.cos()).abs() < 1e-6
        );
        // The unshadowed light keeps the authored cone.
        let free = pack_light(&spot(wide), -1);
        assert!((free.cone_shadow[1] - wide.cos()).abs() < 1e-6);
        // A narrow shadowed spot is untouched.
        let narrow = pack_light(&spot(0.5), 0);
        assert!((narrow.cone_shadow[1] - 0.5f32.cos()).abs() < 1e-6);
    }
}

#[cfg(test)]
mod detail_uv_packing {
    use super::pack_material;
    use crate::{DETAIL_WORLD_XZ_FLAG, DetailUv, LabMaterial};

    /// `DetailUv::WorldXz` sets `alpha.w` bit 19, keeps the fade distances in `detail_fade.zw`
    /// and stores the origin in `hair_c.xy` (ADR-16444). The default leaves the bit clear.
    #[test]
    fn world_xz_detail_packs_its_flag_and_keeps_the_fade() {
        let mut mat = LabMaterial::default();
        mat.hard_surface.detail_normal_strength = 1.0;
        mat.hard_surface.detail_uv_scale = [1.0 / 640.0, 1.0 / 480.0];
        mat.hard_surface.detail_fade_start = 10.0;
        mat.hard_surface.detail_fade_end = 30.0;
        let uv0 = pack_material(&mat);
        assert_eq!(uv0.detail_fade, [1.0 / 640.0, 1.0 / 480.0, 10.0, 30.0]);
        assert_eq!(uv0.alpha[3] as u32 & DETAIL_WORLD_XZ_FLAG, 0);
        assert_eq!(uv0.hair, [[0.0; 4]; 5]);
        mat.hard_surface.detail_uv = DetailUv::WorldXz {
            origin: [-320.0, -240.0],
        };
        let planar = pack_material(&mat);
        assert_eq!(planar.detail_fade, [1.0 / 640.0, 1.0 / 480.0, 10.0, 30.0]);
        assert_eq!(planar.hair[2][0], -320.0);
        assert_eq!(planar.hair[2][1], -240.0);
        assert_eq!(planar.hair[2][2], 0.0);
        assert_eq!(planar.hair[0], [0.0; 4], "transmission roughness stays in hair_a");
        let bits = planar.alpha[3] as u32;
        assert_ne!(bits & DETAIL_WORLD_XZ_FLAG, 0);
        assert_eq!(
            bits & !DETAIL_WORLD_XZ_FLAG,
            uv0.alpha[3] as u32,
            "the other flags are unchanged"
        );
        assert!(planar.alpha[3] < (1 << 24) as f32, "exact in an f32");
    }

    /// Hair owns `hair_c`, so a WorldXz material with hair clears the projection bit and
    /// leaves the tip color in place.
    #[test]
    fn world_xz_on_hair_keeps_the_tip_color_and_clears_the_flag() {
        let mut mat = LabMaterial::default();
        mat.hair.enabled = true;
        mat.hair.tip_color = [0.2, 0.3, 0.4];
        mat.hard_surface.detail_uv = DetailUv::WorldXz { origin: [3.0, 4.0] };
        mat.hard_surface.detail_uv_scale_b = [2.0, 2.0];
        let packed = pack_material(&mat);
        assert_eq!(packed.alpha[3] as u32 & DETAIL_WORLD_XZ_FLAG, 0);
        assert_eq!(packed.hair[2][0], 0.2);
        assert_eq!(packed.hair[2][1], 0.3);
        assert_eq!(packed.hair[2][2], 0.4);
        // `hair_e.xy` is the root color while hair is on. The authored second-set scale is 2,
        // so a 1 here means that scale was not written over the root.
        assert_eq!(
            packed.hair[4][0], 1.0,
            "the second set is not packed over root color"
        );
        assert_eq!(packed.hair[4][1], 1.0);
    }

    /// The second set and the triplanar threshold occupy the hair lanes only when authored.
    #[test]
    fn the_second_set_and_triplanar_pack_beside_hair() {
        let mut mat = LabMaterial::default();
        mat.hard_surface.detail_uv_scale_b = [0.5, 0.25];
        mat.hard_surface.detail_slope_start = 0.4;
        mat.hard_surface.detail_slope_width = 0.15;
        mat.hard_surface.detail_height_start = 12.0;
        mat.hard_surface.detail_height_width = 4.0;
        mat.hard_surface.detail_triplanar_slope = 0.8;
        mat.hard_surface.detail_triplanar_width = 0.2;
        let packed = pack_material(&mat);
        assert_eq!(packed.hair[2][2], 0.4);
        assert_eq!(packed.hair[2][3], 0.15);
        assert_eq!(packed.hair[3][0], 12.0);
        assert_eq!(packed.hair[3][1], 4.0);
        assert_eq!(packed.hair[3][2], 0.8);
        assert_eq!(packed.hair[3][3], 0.2);
        assert_eq!(packed.hair[4][0], 0.5);
        assert_eq!(packed.hair[4][1], 0.25);
        assert_eq!(packed.hair[0], [0.0; 4]);
    }

    /// The silhouette-POM parameters keep their own lanes beside the detail projection and beside an
    /// active season map, and a hair material stores none of them.
    #[test]
    fn silhouette_pom_packs_beside_the_detail_projection_and_the_season_map() {
        let mut mat = LabMaterial::default();
        mat.hard_surface.pom_scale = 0.05;
        mat.hard_surface.pom_fade_start = 6.0;
        mat.hard_surface.pom_fade_end = 18.0;
        mat.hard_surface.pom_opt_in = true;
        mat.hard_surface.pom_clip_mask = true;
        mat.hard_surface.detail_height_start = 12.0;
        mat.hard_surface.detail_height_width = 4.0;
        mat.hard_surface.detail_triplanar_slope = 0.8;
        mat.hard_surface.detail_triplanar_width = 0.2;
        let detail = pack_material(&mat);
        assert_eq!(detail.hair[0], [0.0, 6.0, 18.0, 1.0]);
        assert_eq!(detail.hair[1], [1.0, 0.0, 0.0, 0.0]);
        assert_eq!(detail.hair[3], [12.0, 4.0, 0.8, 0.2]);
        assert!(super::material_displaces_depth(&detail, false));

        let map = crate::SeasonRemap::prepare(crate::BROADLEAF_REFERENCE, crate::BROADLEAF_AUTUMN, 1.0)
            .expect("a color shift");
        mat.season_remap = Some(map);
        let season = pack_material(&mat);
        assert_eq!(season.hair[0], detail.hair[0]);
        assert_eq!(season.hair[1], detail.hair[1]);
        assert_eq!(
            season.hair[3],
            [map.delta[0], map.delta[1], map.delta[2], map.brightness]
        );
        assert_eq!(season.hair[4][3], -16411.0);
        assert!(super::material_displaces_depth(&season, false));

        mat.season_remap = None;
        mat.hard_surface.pom_opt_in = false;
        let plain = pack_material(&mat);
        assert!(!super::material_displaces_depth(&plain, false));
        assert!(super::material_displaces_depth(&plain, true));

        mat.hair.enabled = true;
        assert_eq!(pack_material(&mat).hair[0], crate::hair::pack_hair(&mat.hair)[0]);
        assert!(!super::material_displaces_depth(&pack_material(&mat), true));
    }

    /// `DetailUv::MeshUv1` sets `alpha.w` bit 20 alone and keeps the UV0 scale and fade lanes,
    /// with every weather bit still representable exactly in the f32.
    #[test]
    fn mesh_uv1_detail_packs_its_flag_and_keeps_the_fade() {
        use crate::DETAIL_MESH_UV1_FLAG;
        let mut mat = LabMaterial::default();
        mat.hard_surface.detail_normal_strength = 1.0;
        mat.hard_surface.detail_uv_scale = [4.0, 2.0];
        mat.hard_surface.detail_fade_start = 10.0;
        mat.hard_surface.detail_fade_end = 30.0;
        let uv0 = pack_material(&mat);
        assert_eq!(uv0.alpha[3] as u32 & DETAIL_MESH_UV1_FLAG, 0);
        mat.hard_surface.detail_uv = DetailUv::MeshUv1;
        let second = pack_material(&mat);
        assert_eq!(second.detail_fade, [4.0, 2.0, 10.0, 30.0]);
        let bits = second.alpha[3] as u32;
        assert_ne!(bits & DETAIL_MESH_UV1_FLAG, 0);
        assert_eq!(bits & DETAIL_WORLD_XZ_FLAG, 0, "not the planar projection");
        assert_eq!(bits & !DETAIL_MESH_UV1_FLAG, uv0.alpha[3] as u32);
        mat.weather = crate::WeatherResponse {
            porosity: Some(1.0),
            wet: 0.0,
            snow: 0.0,
            puddles: true,
        };
        let full = pack_material(&mat);
        let bits = full.alpha[3] as u32;
        assert_eq!(bits & DETAIL_MESH_UV1_FLAG, DETAIL_MESH_UV1_FLAG);
        assert_eq!(bits & DETAIL_WORLD_XZ_FLAG, 0, "the weather stays below bit 19");
        assert!(full.alpha[3] < (1 << 24) as f32, "exact in an f32");
    }
}

#[cfg(test)]
mod card_map_packing {
    use crate::hair::cards::{ALL, BLOCK_MARKER, CardMaps};
    use crate::{GraphTexture, LabTexture};

    #[test]
    fn inactive_and_unavailable_maps_leave_the_original_material_block() {
        use super::pack_material;
        let mut material = crate::LabMaterial::EMPTY;
        material.hair = crate::HairFactors::strands();
        let before = pack_material(&material);
        material.card_maps.strand = Some(GraphTexture::default());
        assert_eq!(
            material.card_maps.flags(),
            0,
            "empty texture takes the original fallbacks"
        );
        assert_eq!(pack_material(&material).wear, before.wear);
        assert_eq!(size_of_val(&before), 23 * 16, "GPU material record stays fixed");
        material.card_maps.strand = Some(GraphTexture::rgba(
            LabTexture {
                width: 1,
                height: 1,
                rgba: vec![0; 4],
            },
            false,
        ));
        let mapped = pack_material(&material);
        assert_eq!(mapped.wear[0], f32::from(ALL));
        assert_eq!(mapped.wear_tint[3], BLOCK_MARKER);
        material.hair.enabled = false;
        let off = pack_material(&material);
        material.card_maps = CardMaps::EMPTY;
        assert_eq!(
            off.wear,
            pack_material(&material).wear,
            "hair off ignores card constants"
        );
    }
}
