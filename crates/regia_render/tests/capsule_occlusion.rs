// SPDX-License-Identifier: MPL-2.0
//! Capsule occlusion by characters (ADR-11270, `regia_render::capsule_occlusion`), on lavapipe.
//!
//! A T-posed character's 13 body capsules stand on a grey floor lit by the sky's ambient light
//! only (no sun, so nothing but the indirect term can change). The body itself is not drawn: the
//! frame measures the capsule term alone. With capsule occlusion on, the floor in a disc under the
//! feet darkens; a control disc 3 m away does not change. With the switch off, or with no
//! character, the frame is byte-identical to a renderer that never heard of capsules. Both forward
//! paths: the lab shader and the Mobile lite shader. No golden image: every check compares frames
//! rendered here.

use std::sync::Arc;

use regia_asset::baked_gi::{
    BakeInfo, BakeLights, BakedGiVolume, GI_COMPONENTS, ProbeData, ProbeFlags, ProbeMeta, TerrainLayer,
    VolumeLayout,
};
use regia_asset::lightmap::{
    Coverage, Lightmap, LightmapBakeInfo, LightmapContents, LightmapEntry, LightmapLayout, MeshUnwrap,
};
use regia_core::glam::camera::rh::proj::directx::perspective;
use regia_core::glam::camera::rh::view::look_at_mat4;
use regia_core::glam::{Vec3, Vec4};
use regia_render::capsule_occlusion::capsule_visibility;
use regia_render::forward_lite::ForwardLite;
use regia_render::hard_surface::indirect_specular_occlusion;
use regia_render::lightmap::{LightmapSettings, receiver_mesh};
use regia_render::{
    BakedGiSettings, CapsuleOcclusionSettings, DdgiSettings, DirectionalLightUniform, FabricSheen, FrameMesh,
    FrameQuality, FrameRenderer, FrameScene, GiMode, LabMaterial, LabMesh, LabScene, LabVertex,
    MaterialShading, PostSettings, ProbeSpecular, RenderDevice, SsaoMode, box_mesh, translate_mesh,
};
use regia_scene::character_capsules::{BodyCapsule, CharacterCapsules};

const W: u32 = 320;
const H: u32 = 240;
const EYE: [f32; 3] = [0.0, 3.2, 2.6];
const TARGET: [f32; 3] = [1.4, 0.0, -0.1];
const FOV_Y: f32 = 0.9;
/// The foot disc: centre (between and under the feet) and radius, metres, on the floor.
const FOOT: ([f32; 3], f32) = ([0.0, 0.0, -0.05], 0.2);
/// The control disc, 3 m away.
const CONTROL: ([f32; 3], f32) = ([3.0, 0.0, -0.05], 0.2);

/// A T-posed humanoid's body capsules (the layout `regia_animation::capsule_rig::CapsuleRig::humanoid`
/// fits), feet on the floor at the origin, facing −Z.
fn t_pose() -> CharacterCapsules {
    let v = |x: f32, y: f32, z: f32| Vec3::new(x, y, z);
    let mut body = CharacterCapsules::default();
    for s in [1.0f32, -1.0] {
        let x = 0.1 * s;
        body.push(BodyCapsule::new(v(x, 0.05, 0.0), v(x, 0.05, -0.15), 0.045));
        body.push(BodyCapsule::new(v(x, 0.08, 0.0), v(x, 0.5, 0.0), 0.055));
        body.push(BodyCapsule::new(v(x, 0.5, 0.0), v(x, 0.95, 0.0), 0.08));
        body.push(BodyCapsule::new(
            v(0.2 * s, 1.45, 0.0),
            v(0.5 * s, 1.45, 0.0),
            0.05,
        ));
        body.push(BodyCapsule::new(
            v(0.5 * s, 1.45, 0.0),
            v(0.77 * s, 1.45, 0.0),
            0.04,
        ));
    }
    body.push(BodyCapsule::new(v(-0.1, 0.95, 0.0), v(0.1, 0.95, 0.0), 0.11));
    body.push(BodyCapsule::new(v(0.0, 1.05, 0.0), v(0.0, 1.5, 0.0), 0.15));
    body.push(BodyCapsule::new(v(0.0, 1.6, 0.0), v(0.0, 1.72, 0.0), 0.10));
    assert_eq!(body.capsules.len(), 13);
    body
}

fn scene(ibl: bool) -> LabScene {
    let (gv, gi) = box_mesh([12.0, 0.05, 12.0]);
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: TARGET,
        fov_y: FOV_Y,
        near: 0.1,
        far: 100.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl,
        exposure_ev: 12.0,
        ambient_lux: 10_000.0,
        double_sided: false,
        post: None,
        // No sun: only the indirect light reaches the floor.
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.5, 0.5, 0.5, 1.0],
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: translate_mesh(&gv, [0.0, -0.05, 0.0]),
            indices: gi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    }
}

fn render(device: &RenderDevice, renderer: &mut FrameRenderer, ibl: bool) -> Vec<u8> {
    match renderer.render_offscreen(device, &scene(ibl).as_frame_scene_with_quality(FrameQuality::LAB)) {
        Ok(frame) => frame.pixels,
        Err(err) => panic!("frame: {err}"),
    }
}

fn srgb_to_linear(c: u8) -> f32 {
    let c = f32::from(c) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(px: &[u8]) -> f32 {
    0.2126 * srgb_to_linear(px[0]) + 0.7152 * srgb_to_linear(px[1]) + 0.0722 * srgb_to_linear(px[2])
}

/// The pixels whose floor point lies in the disc: floor samples projected with the frame's camera.
fn disc_pixels((centre, radius): ([f32; 3], f32)) -> Vec<usize> {
    let view = look_at_mat4(Vec3::from_array(EYE), Vec3::from_array(TARGET), Vec3::Y);
    // The frame's projection (`FrameQuality::LAB` keeps the authored vertical FOV: no
    // horizontal-plus).
    let proj = perspective(FOV_Y, W as f32 / H as f32, 0.1, 100.0);
    let vp = proj * view;
    let mut out = Vec::new();
    let steps = 40;
    for i in 0..steps {
        for j in 0..steps {
            let x = -radius + 2.0 * radius * (i as f32 + 0.5) / steps as f32;
            let z = -radius + 2.0 * radius * (j as f32 + 0.5) / steps as f32;
            if x * x + z * z > radius * radius {
                continue;
            }
            let clip = vp * Vec4::new(centre[0] + x, centre[1], centre[2] + z, 1.0);
            let ndc = clip.truncate() / clip.w;
            let px = ((ndc.x * 0.5 + 0.5) * W as f32) as u32;
            let py = ((0.5 - ndc.y * 0.5) * H as f32) as u32;
            if px < W && py < H {
                out.push(((py * W + px) * 4) as usize);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    assert!(
        out.len() > 30,
        "the disc at {centre:?} covers {} pixels",
        out.len()
    );
    out
}

fn mean(frame: &[u8], pixels: &[usize]) -> f32 {
    pixels.iter().map(|&i| luminance(&frame[i..i + 4])).sum::<f32>() / pixels.len() as f32
}

fn on() -> CapsuleOcclusionSettings {
    CapsuleOcclusionSettings {
        enabled: true,
        ..CapsuleOcclusionSettings::default()
    }
}

fn darkens(lite: Option<ForwardLite>, ibl: bool) -> (f32, f32) {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_forward_lite(lite);
    let base = render(&device, &mut renderer, ibl);
    renderer.set_occlusion_characters(&[t_pose()]);
    renderer.set_capsule_occlusion(on());
    let lit = render(&device, &mut renderer, ibl);
    let report = renderer.capsule_occlusion_report();
    assert!(
        report.enabled && report.characters == 1 && report.capsules == 13,
        "{report:?}"
    );
    let (foot, control) = (disc_pixels(FOOT), disc_pixels(CONTROL));
    let (foot_off, foot_on) = (mean(&base, &foot), mean(&lit, &foot));
    let (control_off, control_on) = (mean(&base, &control), mean(&lit, &control));
    let drop = 1.0 - foot_on / foot_off;
    let control_change = (control_on / control_off - 1.0).abs();
    eprintln!(
        "lite {lite:?} ibl {ibl}: foot disc {foot_off:.5} -> {foot_on:.5} (drop {:.1} %), control {control_off:.5} -> {control_on:.5} ({:.3} %)",
        100.0 * drop,
        100.0 * control_change
    );
    assert!(foot_off > 0.02, "the floor is lit: {foot_off}");
    assert!(
        drop >= 0.15,
        "lite {lite:?} ibl {ibl}: the foot disc darkened by only {:.1} %",
        100.0 * drop
    );
    assert!(
        control_change <= 0.005,
        "lite {lite:?} ibl {ibl}: the control disc changed by {:.3} %",
        100.0 * control_change
    );
    (foot_off, foot_on)
}

/// Acceptance (ADR-11270): the floor under a T-posed character's feet darkens by at least 15 % with
/// capsule occlusion on; a control disc 3 m away changes by at most 0.5 %. Sky ambient, lab shader.
#[test]
fn capsule_occlusion_darkens_under_character() {
    darkens(None, false);
}

/// The acceptance scene with an active GPU probe field. Independent renderers take the same
/// fixed steps so probe updates cannot introduce temporal drift between the A/B images.
#[test]
fn capsule_occlusion_darkens_under_character_with_live_probes() {
    let device = RenderDevice::shared_headless().unwrap_or_else(|err| panic!("headless GPU: {err}"));
    let mut lab = scene(true);
    // DDGI runs on the linear HDR path; the legacy no-post lab path has no probe update.
    let mut post = PostSettings::golden_deterministic();
    post.exposure_ev = lab.exposure_ev;
    lab.post = Some(post);
    let quality = FrameQuality {
        gi: GiMode::Probes,
        gi_probes: true,
        gpu_driven: true,
        ..FrameQuality::LAB
    };
    let frame = lab.as_frame_scene_with_quality(quality);
    let mut images = Vec::new();
    for enabled in [false, true] {
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_settings(DdgiSettings {
            cascades: 2,
            dims: [8, 8, 8],
            spacing: 1.0,
            update_divisor: 1,
            bake_on_caller: true,
            min_proxy_radius: 0.2,
            ..DdgiSettings::default()
        });
        renderer.set_ddgi_enabled(Some(true));
        renderer.set_occlusion_characters(&[t_pose()]);
        renderer.set_capsule_occlusion(CapsuleOcclusionSettings { enabled, ..on() });
        let mut pixels = Vec::new();
        for _ in 0..40 {
            pixels = renderer
                .render_offscreen(&device, &frame)
                .unwrap_or_else(|err| panic!("probe-lit frame: {err}"))
                .pixels;
        }
        assert!(renderer.ddgi_active(), "the GPU probes must actually run");
        images.push(pixels);
    }
    let (foot, control) = (disc_pixels(FOOT), disc_pixels(CONTROL));
    let (foot_off, foot_on) = (mean(&images[0], &foot), mean(&images[1], &foot));
    let (control_off, control_on) = (mean(&images[0], &control), mean(&images[1], &control));
    let drop = 1.0 - foot_on / foot_off;
    let control_change = (control_on / control_off - 1.0).abs();
    eprintln!(
        "live probes: foot {foot_off:.5} -> {foot_on:.5} (drop {:.1} %), \
         control {control_off:.5} -> {control_on:.5} ({:.3} %)",
        100.0 * drop,
        100.0 * control_change
    );
    assert!(foot_off > 0.02, "the probe-lit floor is lit: {foot_off}");
    assert!(drop >= 0.15, "probe-lit foot darkening: {drop}");
    assert!(
        control_change <= 0.005,
        "probe-lit control change: {control_change}"
    );
}

/// Capsule visibility attenuates indirect light; it must leave direct sunlight untouched.
#[test]
fn capsule_occlusion_preserves_direct_sunlight() {
    let device = RenderDevice::shared_headless().unwrap_or_else(|err| panic!("headless GPU: {err}"));
    let mut lab = scene(false);
    lab.ambient_lux = 0.0;
    lab.directional = DirectionalLightUniform::new([-0.2, -1.0, -0.1], [1.0; 3], 50_000.0);
    let frame = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    let mut renderer = FrameRenderer::new();
    renderer.set_occlusion_characters(&[t_pose()]);
    let base = renderer
        .render_offscreen(&device, &frame)
        .unwrap_or_else(|err| panic!("sun-only baseline: {err}"))
        .pixels;
    assert!(mean(&base, &disc_pixels(FOOT)) > 0.02, "the sun lights the floor");
    renderer.set_capsule_occlusion(on());
    let lit = renderer
        .render_offscreen(&device, &frame)
        .unwrap_or_else(|err| panic!("sun-only capsule frame: {err}"))
        .pixels;
    assert_eq!(base.len(), lit.len(), "sun-only image extent changed");
    let different_bytes = base.iter().zip(&lit).filter(|(a, b)| a != b).count();
    assert_eq!(different_bytes, 0, "capsules changed direct sunlight");
}

/// Bent-normal cone occlusion must retain the capsule estimate on reflected image light.
#[test]
fn capsule_occlusion_darkens_bent_normal_reflections() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU: {err}"),
    };
    let mut lab = scene(true);
    lab.materials[0].metallic = 1.0;
    lab.materials[0].roughness = 1.0;
    let quality = FrameQuality {
        ssao: regia_render::SsaoMode::GtaoHalfRes,
        bent_normals: true,
        ..FrameQuality::LAB
    };
    let frame_scene = lab.as_frame_scene_with_quality(quality);
    let mut renderer = FrameRenderer::new();
    let draw = |renderer: &mut FrameRenderer| match renderer.render_offscreen(&device, &frame_scene) {
        Ok(frame) => frame.pixels,
        Err(err) => panic!("frame: {err}"),
    };
    let off = draw(&mut renderer);
    renderer.set_occlusion_characters(&[t_pose()]);
    renderer.set_capsule_occlusion(on());
    let on = draw(&mut renderer);
    let (foot, control) = (disc_pixels(FOOT), disc_pixels(CONTROL));
    let drop = 1.0 - mean(&on, &foot) / mean(&off, &foot);
    let control_change = (mean(&on, &control) / mean(&off, &control) - 1.0).abs();
    eprintln!("bent-normal reflected image light: foot drop={drop:.4}, control change={control_change:.4}");
    assert!(
        drop >= 0.15,
        "capsules must darken bent-normal reflections: {drop}"
    );
    assert!(
        control_change <= 0.005,
        "distant reflected light changed: {control_change}"
    );
}

/// The same with the image light (the sky's irradiance map) as the indirect source.
#[test]
fn capsule_occlusion_darkens_under_character_with_the_image_light() {
    darkens(None, true);
}

/// Acceptance (ADR-11270, Mobile tier): the pass compiles and runs in the Mobile lite forward path
/// and darkens the same disc.
#[test]
fn capsule_occlusion_darkens_under_character_on_the_mobile_path() {
    darkens(Some(ForwardLite::High), false);
    darkens(Some(ForwardLite::Low), false);
}

/// Acceptance (ADR-11270): with the switch off the frame is byte-identical to a renderer that never
/// heard of capsules, and so is a frame with the switch on and no character.
#[test]
fn capsule_occlusion_off_is_bit_identical() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    for lite in [None, Some(ForwardLite::High)] {
        let mut base_renderer = FrameRenderer::new();
        base_renderer.set_forward_lite(lite);
        let base = render(&device, &mut base_renderer, false);

        let mut off = FrameRenderer::new();
        off.set_forward_lite(lite);
        off.set_occlusion_characters(&[t_pose()]);
        off.set_capsule_occlusion(CapsuleOcclusionSettings::default());
        let off_frame = render(&device, &mut off, false);
        assert_eq!(off.capsule_occlusion_report().capsules, 0);
        assert!(
            off_frame == base,
            "lite {lite:?}: the switch off changed the frame"
        );

        let mut empty = FrameRenderer::new();
        empty.set_forward_lite(lite);
        empty.set_capsule_occlusion(on());
        let empty_frame = render(&device, &mut empty, false);
        assert!(
            empty_frame == base,
            "lite {lite:?}: the switch on without characters changed the frame"
        );

        // Strength 0 uploads nothing either.
        let mut zero = FrameRenderer::new();
        zero.set_forward_lite(lite);
        zero.set_occlusion_characters(&[t_pose()]);
        zero.set_capsule_occlusion(CapsuleOcclusionSettings {
            strength: 0.0,
            ..on()
        });
        assert!(
            render(&device, &mut zero, false) == base,
            "lite {lite:?}: strength 0 changed the frame"
        );
    }
}

/// The debug view draws the capsule visibility: dark under the feet, white far away.
#[test]
fn capsule_occlusion_debug_view_draws_the_visibility() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_occlusion_characters(&[t_pose()]);
    renderer.set_capsule_occlusion(CapsuleOcclusionSettings {
        debug_view: true,
        ..on()
    });
    let frame = render(&device, &mut renderer, false);
    let (foot, control) = (
        mean(&frame, &disc_pixels(FOOT)),
        mean(&frame, &disc_pixels(CONTROL)),
    );
    eprintln!("debug view: foot {foot:.3}, control {control:.3}");
    assert!(control > 0.99, "open floor reads {control}");
    assert!(foot < 0.85, "the foot disc reads {foot}");
}

/// Manual GPU timestamp measurement, not a performance budget: ten 13-capsule characters at
/// 1440p, four warm-up frames and eight measured frames in each mode. Run explicitly with
/// `--ignored --nocapture`; the regular acceptance tests keep their small images.
#[test]
#[ignore = "manual 1440p forward-pass A/B measurement"]
fn capsule_occlusion_forward_timing() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU: {err}"),
    };
    let mut lab = scene(false);
    lab.width = 2560;
    lab.height = 1440;
    lab.eye = [0.0, 5.0, 6.0];
    lab.target = [0.0, 0.0, 0.0];
    let characters: Vec<_> = (0..10)
        .map(|i| {
            let offset = Vec3::new((i % 5) as f32 * 1.5 - 3.0, 0.0, (i / 5) as f32 * 2.0 - 1.0);
            let mut body = t_pose();
            for cap in &mut body.capsules {
                cap.a += offset;
                cap.b += offset;
            }
            body
        })
        .collect();
    let mut renderer = FrameRenderer::new();
    renderer.set_occlusion_characters(&characters);
    renderer.set_gpu_timing(&device, true);
    assert!(
        renderer.gpu_timing_enabled(),
        "adapter must support GPU timestamps"
    );
    let frame_scene = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    let mut averages = Vec::new();
    for enabled in [false, true] {
        renderer.set_capsule_occlusion(CapsuleOcclusionSettings { enabled, ..on() });
        let mut times = Vec::new();
        for frame in 0..12 {
            if let Err(err) = renderer.render_offscreen(&device, &frame_scene) {
                panic!("frame: {err}");
            }
            if frame >= 4 {
                let t = renderer.gpu_timings();
                assert!(t.frame_id.is_some(), "timestamp sample must be published");
                times.push(t.forward_ms);
            }
        }
        let average = times.iter().sum::<f32>() / times.len() as f32;
        eprintln!(
            "capsule forward: enabled={enabled}, 2560x1440, 10 characters, 130 capsules, forward_ms={average:.4}, samples={times:?}"
        );
        averages.push(average);
    }
    eprintln!("capsule forward delta_ms={:.4}", averages[1] - averages[0]);
    assert_eq!(renderer.capsule_occlusion_report().characters, 10);
    assert_eq!(renderer.capsule_occlusion_report().capsules, 130);
}

const LM_W: u32 = 160;
const LM_H: u32 = 96;
const LM_EYE: [f32; 3] = [0.0, 2.4, 2.6];
const LM_FLOOR_MAT: u64 = 0xC590_0001;
const LM_FLOOR_OBJ: u64 = 0xC590_0002;

fn lightmap_floor_quad() -> (Vec<LabVertex>, Vec<u32>) {
    let n = [0.0, 1.0, 0.0];
    (
        vec![
            LabVertex::from_pos_normal_uv([-4.0, 0.0, 4.0], n, [0.0, 1.0]),
            LabVertex::from_pos_normal_uv([4.0, 0.0, 4.0], n, [1.0, 1.0]),
            LabVertex::from_pos_normal_uv([4.0, 0.0, -4.0], n, [1.0, 0.0]),
            LabVertex::from_pos_normal_uv([-4.0, 0.0, -4.0], n, [0.0, 0.0]),
        ],
        vec![0, 1, 2, 0, 2, 3],
    )
}

fn uniform_lightmap(lux: f32) -> Arc<Lightmap> {
    let map = Lightmap::from_irradiance(
        LightmapLayout {
            width: 4,
            height: 4,
            density: 1.0,
            padding: 0,
            entries: vec![LightmapEntry {
                name: "floor".into(),
                source_vertices: 4,
                rect: [0, 0, 4, 4],
                scale_offset: [1.0, 1.0, 0.0, 0.0],
                vertex_count: 0,
                index_count: 0,
                first_vertex: 0,
                first_index: 0,
                charts: 1,
                area_m2: 64.0,
                texels_per_metre: 0.5,
                key: None,
                seams: None,
                page: 0,
            }],
            unwraps: vec![MeshUnwrap {
                xref: vec![0, 1, 2, 3],
                uv: vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
                indices: vec![0, 1, 2, 0, 2, 3],
            }],
        },
        &[[lux; 3]; 16],
        vec![Coverage::BAKED; 16],
        LightmapBakeInfo {
            contents: LightmapContents::SKY,
            ..LightmapBakeInfo::default()
        },
    );
    match map {
        Ok(map) => Arc::new(map),
        Err(err) => panic!("valid lightmap: {err:?}"),
    }
}

fn zero_baked_gi_volume() -> Arc<BakedGiVolume> {
    let layout = VolumeLayout {
        terrain: Some(TerrainLayer {
            origin: [-8.0, -8.0],
            spacing: [8.0, 8.0],
            counts: [3, 3],
            levels: vec![0.5],
            ground: vec![0.0; 9],
        }),
        bricks: Vec::new(),
        moment_resolution: 4,
        max_distance: 16.0,
    };
    let probes: Vec<ProbeData> = (0..layout.probe_count())
        .map(|_| ProbeData {
            sh: [[[0.0; 4]; 3]; GI_COMPONENTS],
            moments: vec![[16.0, 256.0]; 16],
            meta: ProbeMeta {
                offset: [0.0; 3],
                flags: ProbeFlags::VALID,
            },
        })
        .collect();
    let lights = BakeLights {
        sky_scale: 1.0,
        ..BakeLights::default()
    };
    match BakedGiVolume::from_probes(&layout, lights, BakeInfo::default(), &probes) {
        Ok(volume) => Arc::new(volume),
        Err(err) => panic!("valid volume: {err:?}"),
    }
}

fn single_sphere_body() -> CharacterCapsules {
    let mut body = CharacterCapsules::default();
    body.push(BodyCapsule::new(
        Vec3::new(0.0, 0.5, 0.0),
        Vec3::new(0.0, 0.5, 0.0),
        0.35,
    ));
    body
}

fn center_2x2_luminance(frame: &[u8]) -> f32 {
    let mut sum = 0.0f32;
    for y in (LM_H / 2 - 1)..=(LM_H / 2) {
        for x in (LM_W / 2 - 1)..=(LM_W / 2) {
            let i = ((y * LM_W + x) * 4) as usize;
            sum += luminance(&frame[i..i + 4]);
        }
    }
    sum / 4.0
}

/// A lightmap receiver already multiplies `capsule_vis` into `diffuse_indirect`; its fabric sheen
/// lobe must not apply `capsule_vis` a second time through `ao`.
#[test]
fn capsule_occlusion_lightmap_sheen_applies_once() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let map = uniform_lightmap(10_000.0);
    let (fv, fi) = lightmap_floor_quad();
    let built = match receiver_mesh(&map, 0, &fv, &fi) {
        Ok(built) => built,
        Err(err) => panic!("receiver mesh: {err:?}"),
    };
    let body = single_sphere_body();
    let expected_vis = capsule_visibility(std::slice::from_ref(&body), Vec3::ZERO, Vec3::Y, 1.0);
    assert!(
        (expected_vis - 0.51).abs() < 1e-3,
        "sphere visibility at origin: {expected_vis}"
    );
    let lab = LabScene {
        width: LM_W,
        height: LM_H,
        eye: LM_EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: FOV_Y,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        // Black base albedo isolates the fabric sheen lobe (only sheen contributes to `lit`).
        materials: vec![LabMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            metallic: 0.0,
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: fv,
            indices: fi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    };
    let base = lab.as_frame_scene_with_quality(FrameQuality::LAB);
    let scene = FrameScene {
        meshes: vec![FrameMesh {
            mesh_key: 0xC590_0010 << 3,
            material_key: LM_FLOOR_MAT,
            object_key: LM_FLOOR_OBJ,
            vertices: &built.vertices,
            indices: &built.indices,
            uv1: &built.uv2,
            ..base.meshes[0]
        }],
        ..base.clone()
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_material_shading([(
        LM_FLOOR_MAT,
        MaterialShading::sheen(FabricSheen {
            color: [1.0, 1.0, 1.0],
            roughness: 0.5,
        }),
    )]);
    renderer.set_lightmap_receivers(&[(LM_FLOOR_OBJ, 0)]);

    let mut render_case = |intensity: f32, capsules_on: bool| -> f32 {
        renderer.set_lightmap(
            Some(map.clone()),
            LightmapSettings {
                enabled: true,
                intensity,
                specular: false,
                ..LightmapSettings::default()
            },
        );
        if capsules_on {
            renderer.set_occlusion_characters(std::slice::from_ref(&body));
            renderer.set_capsule_occlusion(on());
        } else {
            renderer.set_occlusion_characters(&[]);
            renderer.set_capsule_occlusion(CapsuleOcclusionSettings::default());
        }
        let pixels = match renderer.render_offscreen(&device, &scene) {
            Ok(frame) => frame.pixels,
            Err(err) => panic!("lightmap sheen frame: {err}"),
        };
        assert_eq!(
            renderer.lightmap_forward_stats().drawn,
            1,
            "the floor must draw as a lightmap receiver"
        );
        center_2x2_luminance(&pixels)
    };

    let full_off = render_case(1.0, false);
    let ref_once = render_case(expected_vis, false);
    let ref_twice = render_case(expected_vis * expected_vis, false);
    let cap_on = render_case(1.0, true);
    eprintln!(
        "lightmap sheen: off={full_off:.5} once_ref={ref_once:.5} twice_ref={ref_twice:.5} cap_on={cap_on:.5}"
    );
    assert!(full_off > 0.05, "sheen lights the receiver: {full_off}");
    assert!(
        ref_once > ref_twice + 0.02,
        "once ({ref_once}) and twice ({ref_twice}) must separate clearly"
    );
    assert!(
        (cap_on - ref_once).abs() <= 0.015,
        "lightmap sheen applied capsule visibility twice: cap_on={cap_on:.5}, once_ref={ref_once:.5}, twice_ref={ref_twice:.5}"
    );
}

/// A lightmap receiver whose lightmap specular is off and whose far-field sky visibility is below
/// contact occlusion computes an enclosure bounce from `diffuse_indirect`; it must not apply
/// `capsule_vis` a second time through `ao`.
#[test]
fn capsule_occlusion_lightmap_enclosure_applies_once() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let map = uniform_lightmap(30_000.0);
    let (fv, fi) = lightmap_floor_quad();
    let built = match receiver_mesh(&map, 0, &fv, &fi) {
        Ok(built) => built,
        Err(err) => panic!("receiver mesh: {err:?}"),
    };
    let body = single_sphere_body();
    let expected_vis = capsule_visibility(std::slice::from_ref(&body), Vec3::ZERO, Vec3::Y, 1.0);
    let perceptual = 0.3f32;
    let no_v = Vec3::from_array(LM_EYE).normalize().y;
    let contact_off = indirect_specular_occlusion(no_v, 1.0, perceptual, false);
    let contact_on = indirect_specular_occlusion(no_v, expected_vis, perceptual, false);
    let contact_ratio = contact_on / contact_off;
    let once_scale = expected_vis * contact_ratio;
    let twice_scale = expected_vis * expected_vis * contact_ratio;

    let lab = LabScene {
        width: LM_W,
        height: LM_H,
        eye: LM_EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: FOV_Y,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        // Full metal (`diffuse_color = 0`) + zero baked GI volume (`sky_visibility = 0`,
        // `occluded_indirect_spec = 0`) isolates the enclosure bounce term completely.
        materials: vec![LabMaterial {
            base_color: [1.0, 1.0, 1.0, 1.0],
            metallic: 1.0,
            roughness: perceptual,
            ..LabMaterial::default()
        }],
        meshes: vec![LabMesh {
            vertices: fv,
            indices: fi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    };
    let quality = FrameQuality {
        baked_gi: true,
        ssao: SsaoMode::Off,
        paged_sun_shadows: false,
        ..FrameQuality::LAB
    };
    let base = lab.as_frame_scene_with_quality(quality);
    let scene = FrameScene {
        meshes: vec![FrameMesh {
            mesh_key: 0xC590_0020 << 3,
            object_key: LM_FLOOR_OBJ,
            vertices: &built.vertices,
            indices: &built.indices,
            uv1: &built.uv2,
            ..base.meshes[0]
        }],
        ..base.clone()
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_baked_gi(Some(zero_baked_gi_volume()));
    renderer.set_baked_gi_settings(BakedGiSettings {
        specular: ProbeSpecular::RoughOnly,
        ..BakedGiSettings::default()
    });
    renderer.set_baked_gi_enabled(Some(true));
    renderer.set_lightmap_receivers(&[(LM_FLOOR_OBJ, 0)]);

    let mut render_case = |intensity: f32, capsules_on: bool| -> f32 {
        renderer.camera_cut();
        renderer.set_lightmap(
            Some(map.clone()),
            LightmapSettings {
                enabled: true,
                intensity,
                specular: false,
                ..LightmapSettings::default()
            },
        );
        if capsules_on {
            renderer.set_occlusion_characters(std::slice::from_ref(&body));
            renderer.set_capsule_occlusion(on());
        } else {
            renderer.set_occlusion_characters(&[]);
            renderer.set_capsule_occlusion(CapsuleOcclusionSettings::default());
        }
        let pixels = match renderer.render_offscreen(&device, &scene) {
            Ok(frame) => frame.pixels,
            Err(err) => panic!("lightmap enclosure frame: {err}"),
        };
        assert!(
            renderer.baked_gi_status().active,
            "zero baked GI volume must be active to zero sky_visibility"
        );
        assert_eq!(
            renderer.lightmap_forward_stats().drawn,
            1,
            "the floor must draw as a lightmap receiver"
        );
        center_2x2_luminance(&pixels)
    };

    let full_off = render_case(1.0, false);
    let ref_once = render_case(once_scale, false);
    let ref_twice = render_case(twice_scale, false);
    let cap_on = render_case(1.0, true);
    eprintln!(
        "lightmap enclosure: off={full_off:.5} once_ref={ref_once:.5} twice_ref={ref_twice:.5} cap_on={cap_on:.5}"
    );
    assert!(
        full_off > 0.05,
        "enclosure bounce lights the receiver: {full_off}"
    );
    assert!(
        ref_once > ref_twice + 0.015,
        "once ({ref_once}) and twice ({ref_twice}) must separate clearly"
    );
    assert!(
        (cap_on - ref_once).abs() <= 0.015,
        "lightmap enclosure applied capsule visibility twice: cap_on={cap_on:.5}, once_ref={ref_once:.5}, twice_ref={ref_twice:.5}"
    );
}

/// A lightmap receiver with lightmap specular off and image lighting on adds the multi-scatter
/// lobe lit by `diffuse_indirect`, which holds `capsule_vis` already. With the sky open (far-field
/// visibility above the contact term) that lobe must take `capsule_vis` once, not again through
/// the capsule-bearing specular occlusion. Linear HDR readback: the image-light specular does not
/// depend on the lightmap, so the difference of two lightmap intensities is the multi-scatter
/// lobe alone.
#[test]
fn capsule_occlusion_lightmap_multi_scatter_applies_once() {
    let device = match RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    };
    let map = uniform_lightmap(30_000.0);
    let (fv, fi) = lightmap_floor_quad();
    let built = match receiver_mesh(&map, 0, &fv, &fi) {
        Ok(built) => built,
        Err(err) => panic!("receiver mesh: {err:?}"),
    };
    let body = single_sphere_body();
    let expected_vis = capsule_visibility(std::slice::from_ref(&body), Vec3::ZERO, Vec3::Y, 1.0);
    let perceptual = 0.9f32;
    let no_v = Vec3::from_array(LM_EYE).normalize().y;
    let contact_off = indirect_specular_occlusion(no_v, 1.0, perceptual, false);
    let contact_on = indirect_specular_occlusion(no_v, expected_vis, perceptual, false);
    let once = expected_vis;
    let twice = expected_vis * contact_on / contact_off;
    assert!(
        once - twice > 0.1,
        "once {once} and twice {twice} must separate clearly"
    );

    // Full rough metal: no diffuse term; multi-scatter on.
    let mut material = LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        metallic: 1.0,
        roughness: perceptual,
        ..LabMaterial::default()
    };
    material.hard_surface.multi_scatter = 1.0;
    let lab = LabScene {
        width: LM_W,
        height: LM_H,
        eye: LM_EYE,
        target: [0.0, 0.0, 0.0],
        fov_y: FOV_Y,
        near: 0.1,
        far: 50.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 12.0,
        ambient_lux: 0.0,
        double_sided: true,
        post: Some(PostSettings {
            exposure_ev: 12.0,
            ..PostSettings::golden_deterministic()
        }),
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![material],
        meshes: vec![LabMesh {
            vertices: fv,
            indices: fi,
            material: 0,
            ..LabMesh::unskinned()
        }],
    };
    let quality = FrameQuality {
        ssao: SsaoMode::Off,
        paged_sun_shadows: false,
        ..FrameQuality::LAB
    };
    let base = lab.as_frame_scene_with_quality(quality);
    let scene = FrameScene {
        meshes: vec![FrameMesh {
            mesh_key: 0xC590_0030 << 3,
            object_key: LM_FLOOR_OBJ,
            vertices: &built.vertices,
            indices: &built.indices,
            uv1: &built.uv2,
            ..base.meshes[0]
        }],
        ..base.clone()
    };
    let mut renderer = FrameRenderer::new();
    renderer.set_lightmap_receivers(&[(LM_FLOOR_OBJ, 0)]);

    let mut render_case = |intensity: f32, capsules_on: bool| -> f32 {
        renderer.camera_cut();
        renderer.set_lightmap(
            Some(map.clone()),
            LightmapSettings {
                enabled: true,
                intensity,
                specular: false,
                ..LightmapSettings::default()
            },
        );
        if capsules_on {
            renderer.set_occlusion_characters(std::slice::from_ref(&body));
            renderer.set_capsule_occlusion(on());
        } else {
            renderer.set_occlusion_characters(&[]);
            renderer.set_capsule_occlusion(CapsuleOcclusionSettings::default());
        }
        renderer.request_hdr_capture();
        if let Err(err) = renderer.render_offscreen(&device, &scene) {
            panic!("lightmap multi-scatter frame: {err}");
        }
        assert_eq!(
            renderer.lightmap_forward_stats().drawn,
            1,
            "the floor must draw as a lightmap receiver"
        );
        let hdr = match renderer.take_hdr_capture(&device) {
            Ok(Some(hdr)) => hdr,
            Ok(None) => panic!("the post stack ran, so the HDR copy exists"),
            Err(err) => panic!("hdr readback: {err}"),
        };
        let (w, h) = (hdr.width, hdr.height);
        let mut sum = 0.0f32;
        for y in (h / 2 - 1)..=(h / 2) {
            for x in (w / 2 - 1)..=(w / 2) {
                let [r, g, b] = hdr.rgb[(y * w + x) as usize];
                sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
            }
        }
        sum / 4.0
    };

    let ms_off = render_case(1.0, false) - render_case(0.25, false);
    let ms_on = render_case(1.0, true) - render_case(0.25, true);
    let ratio = ms_on / ms_off;
    eprintln!(
        "lightmap multi-scatter: off={ms_off:.6} on={ms_on:.6} ratio={ratio:.4} once={once:.4} twice={twice:.4}"
    );
    assert!(
        ms_off > 0.0,
        "the multi-scatter lobe lights the receiver: {ms_off}"
    );
    assert!(
        (ratio - once).abs() <= 0.04,
        "lightmap multi-scatter applied capsule visibility twice: ratio={ratio:.4}, once={once:.4}, twice={twice:.4}"
    );
}
