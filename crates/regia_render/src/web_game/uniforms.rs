// SPDX-License-Identifier: MPL-2.0
//! Host layouts of the browser Low tier's uniform blocks (spec 141 § 3, ADR-11410).
//!
//! Each type is the byte layout the host writes for one uniform binding of
//! `shaders/web_low_forward.wgsl` or `shaders/web_low_post.wgsl`. The shader-contract ratchet
//! (ADR-3002) checks every size and member offset against naga's layout of the composed shader
//! through `contract_rows`, so a WGSL edit that moves a member fails a test instead of a
//! browser reading shifted fields. All blocks stay far inside WebGL2's 16 KiB binding limit.

use bytemuck::{Pod, Zeroable};

use super::{MAX_LOW_JOINTS, MAX_LOW_LIGHTS};

/// One punctual light of [`LowFrameUniform::lights`] (WGSL `Light`, 48 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct LowLight {
    /// xyz world position, w range.
    pub position_range: [f32; 4],
    /// rgb linear color times intensity, w unused.
    pub color: [f32; 4],
    /// xyz spot direction, w cosine of the outer cone (-1 for a point light).
    pub direction_cone: [f32; 4],
}

/// The per-frame block, `@group(0) @binding(0)` of the forward shader (WGSL `Frame`, 1200 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct LowFrameUniform {
    /// Column-major view-projection matrix.
    pub view_proj: [[f32; 4]; 4],
    /// xyz camera position, w time in seconds (wrapped by the host).
    pub camera_time: [f32; 4],
    /// xyz unit direction toward the sun, w punctual light count (at most [`MAX_LOW_LIGHTS`]).
    pub sun_dir_count: [f32; 4],
    /// rgb sun color times illuminance, w exposure multiplier.
    pub sun_color_exposure: [f32; 4],
    /// L2 SH irradiance, rgb per coefficient.
    pub sh: [[f32; 4]; 9],
    /// View-projection of each shadow cascade (column-major).
    pub cascade_view_proj: [[[f32; 4]; 4]; 2],
    /// x split distance of cascade 0, y far distance of cascade 1, z depth bias, w normal bias.
    pub cascade_params: [f32; 4],
    /// rgb fog color, w density per metre.
    pub fog: [f32; 4],
    /// x fog base height, y height falloff, z tone-map white point, w 1 = encode sRGB in-shader.
    pub fog_height_output: [f32; 4],
    /// Punctual lights; the first `sun_dir_count.w` are evaluated.
    pub lights: [LowLight; MAX_LOW_LIGHTS as usize],
}

/// The per-material block, `@group(1) @binding(0)` (WGSL `Material`, 80 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct LowMaterialUniform {
    /// Linear base color and alpha.
    pub base_color: [f32; 4],
    /// rgb emissive, w alpha cutoff (`fs_masked`).
    pub emissive_cutoff: [f32; 4],
    /// x metallic, y roughness, z normal scale, w occlusion strength.
    pub params: [f32; 4],
    /// x 1 = lightmapped, y water scroll speed, z water normal tiling, w water Fresnel floor.
    pub flags: [f32; 4],
    /// rgb deep-water color, w water opacity at normal incidence.
    pub water_deep: [f32; 4],
}

/// The skin palette, `@group(2) @binding(0)` of `vs_skinned` (WGSL `Skin`, 3072 bytes): three
/// rows of a 3×4 affine matrix per joint, [`MAX_LOW_JOINTS`] joints (the order
/// [`super::cpu_skin_positions`] takes them in).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Pod, Zeroable)]
pub struct LowSkinUniform {
    /// Joint matrices as rows (WGSL `rows: array<vec4<f32>, 192>`).
    pub joints: [[[f32; 4]; 3]; MAX_LOW_JOINTS as usize],
}

/// The shadow pass block, `@group(3) @binding(0)` of `vs_shadow` (WGSL `ShadowPass`, 64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct LowShadowPassUniform {
    /// The cascade's view-projection matrix (column-major).
    pub view_proj: [[f32; 4]; 4],
}

/// The post block, `@group(0) @binding(0)` of the post shader (WGSL `Post`, 32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct LowPostUniform {
    /// xy 1 / target size in pixels, z contrast threshold, w blend strength.
    pub texel_threshold: [f32; 4],
    /// Reserved.
    pub output: [f32; 4],
}

/// Rust/WGSL agreement rows for the Low tier's uniform blocks (ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "web_low_forward.wgsl",
            "Frame",
            LowFrameUniform {
                view_proj,
                camera_time,
                sun_dir_count,
                sun_color_exposure,
                sh,
                cascade_view_proj,
                cascade_params,
                fog,
                fog_height_output,
                lights,
            }
        ),
        crate::contract_row!(
            "web_low_forward.wgsl",
            "Material",
            LowMaterialUniform {
                base_color,
                emissive_cutoff,
                params,
                flags,
                water_deep,
            }
        ),
        crate::contract_row!(
            "web_low_forward.wgsl",
            "Skin",
            LowSkinUniform { rows => joints }
        ),
        crate::contract_row!(
            "web_low_forward.wgsl",
            "ShadowPass",
            LowShadowPassUniform { view_proj }
        ),
        crate::contract_row!(
            "web_low_post.wgsl",
            "Post",
            LowPostUniform {
                texel_threshold,
                output,
            }
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes the shader header documents and the GL test's bind group layouts declare, and
    /// that each block fits WebGL2's uniform binding limit.
    #[test]
    fn low_uniform_blocks_have_the_documented_sizes() {
        let limit = wgpu::Limits::downlevel_webgl2_defaults().max_uniform_buffer_binding_size;
        for (name, size, want) in [
            ("Frame", size_of::<LowFrameUniform>(), 1200),
            ("Material", size_of::<LowMaterialUniform>(), 80),
            ("Skin", size_of::<LowSkinUniform>(), 3072),
            ("ShadowPass", size_of::<LowShadowPassUniform>(), 64),
            ("Post", size_of::<LowPostUniform>(), 32),
        ] {
            assert_eq!(size, want, "{name}");
            assert!(size as u64 <= limit, "{name} exceeds the WebGL2 binding limit");
        }
        assert_eq!(contract_rows().len(), 5);
    }
}
