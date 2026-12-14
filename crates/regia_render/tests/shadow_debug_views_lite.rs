// SPDX-License-Identifier: MPL-2.0
//! The shadow debug views 11-15 (ADR-10977) on the Mobile lite forward (`forward_mobile.wgsl`,
//! ADR-12168), on lavapipe.
//!
//! Lavapipe is no tile GPU, so each check forces the lite tier (`FrameRenderer::set_forward_lite`)
//! at its Mobile profile, as `debug_views_lite.rs` does. Each shadow view must draw something other
//! than the base-color view (the lite shader's fallback for a code it does not draw) and other
//! than the lit frame, and switching a view on and back off must leave the lit frame byte-identical
//! to a renderer that never switched, at the same frame index. No golden image.

use regia_render::forward_lite::ForwardLite;
use regia_render::{
    DebugViewMode, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh, LabScene,
    LabVertex, LightsViews, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset,
};

const W: u32 = 128;
const H: u32 = 96;

const TIERS: [(ForwardLite, RenderProfilePreset); 2] = [
    (ForwardLite::Low, RenderProfilePreset::MobileLow),
    (ForwardLite::High, RenderProfilePreset::MobileHigh),
];

/// The shadow views (`shading_view_code` 11-15).
const SHADOW_VIEWS: [DebugViewMode; 5] = [
    DebugViewMode::ShadowTexelDensity,
    DebugViewMode::ShadowCascadeSeams,
    DebugViewMode::ShadowBiasCheck,
    DebugViewMode::ShadowPages,
    DebugViewMode::ShadowDepth,
];

fn device() -> RenderDevice {
    match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    }
}

fn quality(preset: RenderProfilePreset) -> FrameQuality {
    FrameQuality::from_profile(&RenderProfile::from_preset(preset))
}

/// A quad in the XY plane centred on `(cx, cy)` at depth `z`, front face +Z.
fn quad(cx: f32, cy: f32, z: f32, half_w: f32, half_h: f32) -> LabMesh {
    let corners = [
        ([cx - half_w, cy - half_h, z], [0.0, 1.0]),
        ([cx + half_w, cy - half_h, z], [1.0, 1.0]),
        ([cx + half_w, cy + half_h, z], [1.0, 0.0]),
        ([cx - half_w, cy + half_h, z], [0.0, 0.0]),
    ];
    LabMesh {
        vertices: corners
            .iter()
            .map(|&(position, uv)| LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        ..LabMesh::unskinned()
    }
}

/// A wall quad with a small caster in front of it, lit by a shadowed sun; ambient 0, no IBL.
fn scene() -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: [0.0, 0.0, 3.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.9,
        near: 0.05,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: false,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([-0.3, -0.2, -1.0], [1.0, 1.0, 1.0], 30_000.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.7, 0.45, 0.3, 1.0],
            roughness: 0.9,
            metallic: 0.0,
            ..LabMaterial::default()
        }],
        meshes: vec![quad(0.0, 0.0, 0.0, 2.0, 1.5), quad(0.3, 0.2, 0.6, 0.3, 0.3)],
    }
}

fn views(mode: DebugViewMode) -> LightsViews {
    LightsViews {
        shading_view: mode,
        ..LightsViews::default()
    }
}

fn lite_renderer(tier: ForwardLite) -> FrameRenderer {
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_lite(Some(tier));
    renderer
}

/// Mean absolute difference of the colour channels over the centre half of the view.
fn mean_abs_diff(a: &[u8], b: &[u8]) -> f64 {
    let (mut sum, mut n) = (0.0, 0.0);
    for y in H / 4..3 * H / 4 {
        for x in W / 4..3 * W / 4 {
            let i = ((y * W + x) * 4) as usize;
            for c in 0..3 {
                sum += (f64::from(a[i + c]) - f64::from(b[i + c])).abs();
                n += 1.0;
            }
        }
    }
    sum / n
}

#[test]
fn shadow_debug_views_draw_on_the_lite_forward() {
    let device = device();
    let scene = scene();
    for (tier, preset) in TIERS {
        let frame = scene.as_frame_scene_with_quality(quality(preset));
        // Fresh renderers at frame 0 each, so every image sees the same frame index.
        let render = |mode: DebugViewMode| {
            let mut renderer = lite_renderer(tier);
            renderer.set_lights_views(&views(mode));
            renderer.render_offscreen(&device, &frame).expect("frame").pixels
        };
        let lit = render(DebugViewMode::Lit);
        let base = render(DebugViewMode::BaseColor);
        assert!(
            mean_abs_diff(&lit, &base) > 3.0,
            "{tier:?}: the lit and base-color controls must differ"
        );
        for mode in SHADOW_VIEWS {
            let image = render(mode);
            let from_base = mean_abs_diff(&image, &base);
            let from_lit = mean_abs_diff(&image, &lit);
            eprintln!("{tier:?} {mode:?}: mean diff from base color {from_base:.2}, from lit {from_lit:.2}");
            assert!(
                from_base > 3.0,
                "{tier:?} {mode:?} must not fall back to the base color: {from_base:.2}"
            );
            assert!(
                from_lit > 3.0,
                "{tier:?} {mode:?} must draw something other than lit: {from_lit:.2}"
            );
        }
    }
}

#[test]
fn lite_shadow_debug_views_off_identical() {
    let device = device();
    let scene = scene();
    for (tier, preset) in TIERS {
        let frame = scene.as_frame_scene_with_quality(quality(preset));
        // The control never leaves Lit; it renders as many frames as the switched renderer.
        let mut control = lite_renderer(tier);
        control
            .render_offscreen(&device, &frame)
            .expect("control frame 0");
        let lit = control
            .render_offscreen(&device, &frame)
            .expect("control frame 1")
            .pixels;
        for mode in SHADOW_VIEWS {
            let mut switched = lite_renderer(tier);
            switched.set_lights_views(&views(mode));
            switched.render_offscreen(&device, &frame).expect("view frame");
            switched.set_lights_views(&LightsViews::default());
            let back = switched
                .render_offscreen(&device, &frame)
                .expect("lit again")
                .pixels;
            assert!(
                back == lit,
                "{tier:?} {mode:?} switched off must give the never-switched lit frame"
            );
        }
    }
}
