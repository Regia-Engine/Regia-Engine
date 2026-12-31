// SPDX-License-Identifier: MPL-2.0
//! Which face of a steep ribbon the camera sees (ADR-17421), through the real `FrameRenderer`.
//!
//! On a slope the elevations of the eye and of a surface point do not say which side of the
//! surface the eye is on: an eye beneath the slope is higher than the ribbon's lower reach, and an
//! eye in front of its foot is lower than its upper reach. The checks put a camera in each place
//! and compare frames of the same run. `REGIA_WATER_FRAME_DUMP=<dir>` writes the frames as PNGs
//! (evidence; not compared).

mod water_scene;

use std::sync::{Arc, Mutex, OnceLock};

use regia_core::glam::Mat4;
use regia_render::{
    DirectionalLightUniform, FrameRenderer, LabMaterial, LabVertex, LayerCamera, LayerWaterSurface,
    PostSettings, RenderDevice, TranslucentLayer,
};
use regia_terrain::{LavaLook, RibbonPoint, WaterBody, WaterClock, WaterLook, WaterRenderer, WaterTier};
use water_scene::{Camera, Object, STUDIO_SKY, StreamScene, frame, post, project};

const W: u32 = 256;
const H: u32 = 144;
/// Fall of the ribbon along +z (m per m).
const FALL: f32 = 2.0 / 3.0;
/// Display luma at or under this is black (8-bit noise floor of the tonemapped frame).
const BLACK: f32 = 0.02;
const SUN: [f32; 3] = [0.3, -0.7, -0.5];

/// One meter beneath the ribbon at z = -4, looking down its underside: every surface point past
/// z = -2.5 lies lower than the eye.
const BENEATH: Camera = Camera {
    eye: [0.0, 13.0 / 3.0, -4.0],
    target: [0.0, 8.0 / 3.0, 0.0],
    fov_y: 0.9,
};
/// In front of the ribbon's foot, on its top side, looking up the slope: every surface point
/// before z = 2.5 lies higher than the eye.
const FOOT: Camera = Camera {
    eye: [0.0, 1.0, 6.0],
    target: [0.0, 4.5, -2.5],
    fov_y: 0.9,
};
/// Over the ribbon's head, looking down the slope: above the surface by either measure.
const HEAD: Camera = Camera {
    eye: [0.0, 11.0, -10.0],
    target: [0.0, 4.0, -2.0],
    fov_y: 0.9,
};

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

/// Surface height of the ribbon at `z`.
fn level(z: f32) -> f32 {
    8.0 - (z + 8.0) * FALL
}

/// An 8 m wide ribbon falling 8 m over 12 m along +z.
fn ribbon(look: WaterLook) -> WaterBody {
    let points = (0..7)
        .map(|i| {
            let z = -8.0 + 2.0 * i as f32;
            RibbonPoint {
                position: [0.0, level(z), z],
                width: 8.0,
                depth: 0.4,
                speed: Some(1.0),
            }
        })
        .collect();
    let body = WaterBody::ribbon(points, look);
    body.validate().expect("valid ribbon");
    body
}

fn lava() -> WaterBody {
    ribbon(WaterLook::lava(LavaLook::default()))
}

fn water() -> WaterBody {
    ribbon(WaterLook::clear_stream())
}

/// A quad in x and z with corner heights from `height`, facing up.
fn quad(half_x: f32, z: [f32; 2], height: impl Fn(f32) -> f32, color: [f32; 3], key: u64) -> Object {
    let slope = (height(z[1]) - height(z[0])) / (z[1] - z[0]);
    let len = (1.0 + slope * slope).sqrt();
    let normal = [0.0, 1.0 / len, -slope / len];
    let vertices = [(-half_x, z[0]), (half_x, z[0]), (-half_x, z[1]), (half_x, z[1])]
        .map(|(x, z)| LabVertex::from_pos_normal_uv([x, height(z), z], normal, [x, z]))
        .to_vec();
    Object {
        vertices,
        indices: vec![0, 2, 1, 1, 2, 3],
        material: LabMaterial {
            base_color: [color[0], color[1], color[2], 1.0],
            roughness: 0.9,
            ..LabMaterial::EMPTY
        },
        mesh_key: key,
        material_key: key,
        model: Mat4::IDENTITY.to_cols_array_2d(),
    }
}

/// Level ground at y = 0.
fn ground(color: [f32; 3]) -> Object {
    quad(40.0, [-40.0, 40.0], |_| 0.0, color, 1)
}

/// A bed 0.4 m under the ribbon.
fn bed() -> Object {
    quad(6.0, [-8.0, 4.0], |z| level(z) - 0.4, [0.5, 0.35, 0.2], 2)
}

const DARK: [f32; 3] = [0.05, 0.05, 0.05];

/// How a frame is lit and which water switches it has.
#[derive(Clone, Copy)]
struct Shot {
    camera: Camera,
    tier: WaterTier,
    underwater: bool,
    day: bool,
}

/// Renders `objects` and `body` (or no water at all).
fn render(objects: Vec<Object>, body: Option<&WaterBody>, shot: Shot, probe: bool, label: &str) -> Vec<u8> {
    let device = device();
    let scene = StreamScene {
        objects,
        stream: water(),
        pebbles: Vec::new(),
    };
    let mut renderer = FrameRenderer::new();
    let sky = if shot.day {
        STUDIO_SKY
    } else {
        ([0.0; 3], [0.0; 3])
    };
    renderer.set_studio_sky(device, Some(sky));
    let layer = WaterRenderer::new(device);
    layer.set_tier(shot.tier);
    layer.set_clock(WaterClock {
        tick: 60,
        ..WaterClock::default()
    });
    layer.set_bodies(body.as_slice());
    layer.set_ambient_lux(if shot.day { 18_000.0 } else { 0.0 });
    layer.set_underwater(shot.underwater);
    let mut layers: Vec<Arc<dyn TranslucentLayer>> = vec![layer.layer()];
    if probe {
        layers.push(Arc::new(SurfaceProbe::new(device)));
    }
    renderer.set_translucent_layers(layers);
    let post = if shot.day {
        post()
    } else {
        PostSettings {
            exposure_ev: 11.0,
            ..post()
        }
    };
    let mut desc = frame(&scene, shot.camera, W, H, &post, SUN);
    if !shot.day {
        desc.exposure_ev = post.exposure_ev;
        desc.ambient_lux = 0.0;
        desc.ibl = false;
        desc.directional = DirectionalLightUniform::new(SUN, [1.0, 1.0, 1.0], 0.0);
    }
    let pixels = renderer.render_offscreen(device, &desc).expect("frame").pixels;
    dump(label, &pixels);
    pixels
}

fn dump(label: &str, pixels: &[u8]) {
    let Ok(dir) = regia_core::brand::env_var("REGIA_WATER_FRAME_DUMP") else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    let path = std::path::Path::new(&dir).join(format!("steep_{label}.png"));
    let Ok(file) = std::fs::File::create(&path) else {
        return;
    };
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), W, H);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    if let Ok(mut writer) = encoder.write_header() {
        let _ = writer.write_image_data(pixels);
    }
}

/// The pixel of the surface point `(x, z)`.
fn rgb(pixels: &[u8], camera: Camera, x: f32, z: f32) -> [f32; 3] {
    let (px, py) = project(camera, W, H, [x, level(z), z]).expect("sample point on screen");
    let i = ((py * W + px) * 4) as usize;
    [pixels[i], pixels[i + 1], pixels[i + 2]].map(|c| f32::from(c) / 255.0)
}

fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// Largest channel difference.
fn gap(a: [f32; 3], b: [f32; 3]) -> f32 {
    (0..3).map(|c| (a[c] - b[c]).abs()).fold(0.0, f32::max)
}

fn differing(a: &[u8], b: &[u8]) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0)
        .filter(|(a, b)| a != b)
        .count()
}

/// Surface points lower than the [`BENEATH`] eye.
fn lower_reach() -> Vec<(f32, f32)> {
    grid(&[-1.0, 0.0, 1.0])
}

/// Surface points higher than the [`FOOT`] eye.
fn upper_reach() -> Vec<(f32, f32)> {
    grid(&[-5.0, -4.0, -3.0, -2.0, -1.0])
}

fn grid(rows: &[f32]) -> Vec<(f32, f32)> {
    rows.iter()
        .flat_map(|&z| [-1.5f32, -0.75, 0.0, 0.75, 1.5].map(|x| (x, z)))
        .collect()
}

/// Every point is lit, and together they have the brightness and the color of melt.
fn assert_reads_as_lava(pixels: &[u8], camera: Camera, points: &[(f32, f32)], tag: &str) {
    let mut mean = [0.0f32; 3];
    for &(x, z) in points {
        let c = rgb(pixels, camera, x, z);
        assert!(luma(c) > BLACK, "{tag}: black at {x} {z}");
        for (m, c) in mean.iter_mut().zip(c) {
            *m += c / points.len() as f32;
        }
    }
    assert!(luma(mean) > 5.0 * BLACK, "{tag}: lava reads {mean:?}");
    assert!(mean[0] > mean[1] && mean[1] > mean[2], "{tag}: color {mean:?}");
}

const TIERS: [WaterTier; 2] = [WaterTier::Low, WaterTier::High];

/// From beneath, a lava ribbon draws as a level lava body does (ADR-16606): opaque and self-lit,
/// whichever way the underwater view is set.
#[test]
fn lava_is_drawn_from_beneath() {
    for tier in TIERS {
        for underwater in [false, true] {
            let shot = Shot {
                camera: BENEATH,
                tier,
                underwater,
                day: false,
            };
            let tag = format!("beneath_lava_{}_{underwater}", tier.name());
            let pixels = render(vec![ground(DARK)], Some(&lava()), shot, false, &tag);
            assert_reads_as_lava(&pixels, BENEATH, &lower_reach(), &tag);
        }
    }
}

/// From beneath, a water ribbon draws nothing with the underwater view off, as a level body does.
#[test]
fn water_top_is_not_drawn_from_beneath() {
    for tier in TIERS {
        let shot = Shot {
            camera: BENEATH,
            tier,
            underwater: false,
            day: true,
        };
        let tag = format!("beneath_water_{}", tier.name());
        let with = render(vec![ground(DARK)], Some(&water()), shot, false, &tag);
        let without = render(vec![ground(DARK)], None, shot, false, &format!("{tag}_none"));
        let differ = differing(&with, &without);
        assert_eq!(differ, 0, "{tag}: the ribbon shows on {differ} pixels");
    }
}

/// From beneath with the underwater view on, a water ribbon draws its underside. The samples look
/// along the slope, about 78 degrees off its normal and so past the critical angle: the underside
/// mirrors the water column and nothing beyond the surface shows through it. The top would let
/// the ground through.
#[test]
fn water_underside_is_drawn_from_beneath() {
    for tier in TIERS {
        let shot = Shot {
            camera: BENEATH,
            tier,
            underwater: true,
            day: true,
        };
        let tag = format!("underside_{}", tier.name());
        let light = [0.9, 0.9, 0.9];
        let over_dark = render(
            vec![ground(DARK)],
            Some(&water()),
            shot,
            false,
            &format!("{tag}_dark"),
        );
        let over_light = render(
            vec![ground(light)],
            Some(&water()),
            shot,
            false,
            &format!("{tag}_light"),
        );
        let bare_dark = render(vec![ground(DARK)], None, shot, false, &format!("{tag}_bare_dark"));
        let bare_light = render(
            vec![ground(light)],
            None,
            shot,
            false,
            &format!("{tag}_bare_light"),
        );
        for (x, z) in lower_reach() {
            let at = |pixels: &[u8]| rgb(pixels, BENEATH, x, z);
            let bare = gap(at(&bare_dark), at(&bare_light));
            assert!(bare > 0.2, "{tag}: the ground does not show at {x} {z} ({bare})");
            let through = gap(at(&over_dark), at(&over_light));
            assert!(
                through < 0.01,
                "{tag}: the ground shows through the surface at {x} {z} ({through})"
            );
        }
    }
}

/// From in front of its foot, on its top side, a lava ribbon draws although it rises over the eye.
#[test]
fn lava_top_is_drawn_from_the_foot() {
    for tier in TIERS {
        for underwater in [false, true] {
            let shot = Shot {
                camera: FOOT,
                tier,
                underwater,
                day: false,
            };
            let tag = format!("foot_lava_{}_{underwater}", tier.name());
            let pixels = render(vec![ground(DARK)], Some(&lava()), shot, false, &tag);
            assert_reads_as_lava(&pixels, FOOT, &upper_reach(), &tag);
        }
    }
}

/// From in front of its foot a water ribbon draws over its bed. The bed point behind a surface
/// point stands higher than it there, so the water's depth has to be measured to the slope.
#[test]
fn water_top_is_drawn_from_the_foot() {
    for tier in TIERS {
        for underwater in [false, true] {
            let shot = Shot {
                camera: FOOT,
                tier,
                underwater,
                day: true,
            };
            let tag = format!("foot_water_{}_{underwater}", tier.name());
            let with = render(vec![ground(DARK), bed()], Some(&water()), shot, false, &tag);
            let without = render(
                vec![ground(DARK), bed()],
                None,
                shot,
                false,
                &format!("{tag}_none"),
            );
            let points = upper_reach();
            let shown = points
                .iter()
                .filter(|&&(x, z)| gap(rgb(&with, FOOT, x, z), rgb(&without, FOOT, x, z)) > 0.02)
                .count();
            assert!(
                shown * 10 >= points.len() * 9,
                "{tag}: the water shows at {shown} of {} points",
                points.len()
            );
        }
    }
}

/// From over its head both ribbons draw, as they do on a level body.
#[test]
fn both_tops_are_drawn_from_the_head() {
    let points = grid(&[-4.0, -3.0, -2.0, -1.0, 0.0]);
    for tier in TIERS {
        for (name, body, day) in [("lava", lava(), false), ("water", water(), true)] {
            let shot = Shot {
                camera: HEAD,
                tier,
                underwater: false,
                day,
            };
            let tag = format!("head_{name}_{}", tier.name());
            let with = render(vec![ground(DARK), bed()], Some(&body), shot, false, &tag);
            let without = render(
                vec![ground(DARK), bed()],
                None,
                shot,
                false,
                &format!("{tag}_none"),
            );
            let shown = points
                .iter()
                .filter(|&&(x, z)| gap(rgb(&with, HEAD, x, z), rgb(&without, HEAD, x, z)) > 0.02)
                .count();
            assert!(
                shown * 10 >= points.len() * 9,
                "{tag}: the surface shows at {shown} of {} points",
                points.len()
            );
        }
    }
}

/// The surface depth and optics other layers read (ADR-15783) hold the same face as the frame:
/// from beneath, lava, and the underside of water only with the underwater view on, which passes no
/// light past the critical angle; the top from the foot.
#[test]
fn published_surface_holds_the_face_the_eye_sees() {
    // (name, body, camera, underwater, whether the surface is published)
    let cases = [
        ("beneath_lava", lava(), BENEATH, false, true),
        ("beneath_lava_on", lava(), BENEATH, true, true),
        ("beneath_water", water(), BENEATH, false, false),
        ("beneath_water_on", water(), BENEATH, true, true),
        ("foot_lava", lava(), FOOT, false, true),
        ("foot_water", water(), FOOT, false, true),
        ("foot_water_on", water(), FOOT, true, true),
        ("head_water", water(), HEAD, false, true),
    ];
    for (name, body, camera, underwater, published) in cases {
        let shot = Shot {
            camera,
            tier: WaterTier::High,
            underwater,
            day: false,
        };
        let pixels = render(
            vec![ground(DARK)],
            Some(&body),
            shot,
            true,
            &format!("published_{name}"),
        );
        let points = if camera.eye == BENEATH.eye {
            lower_reach()
        } else {
            upper_reach()
        };
        for (x, z) in points {
            let [covered, transmit, _] = rgb(&pixels, camera, x, z);
            assert_eq!(covered > 0.5, published, "{name}: surface at {x} {z}: {covered}");
            if published {
                let dark = body.look.is_lava() || camera.eye == BENEATH.eye;
                assert_eq!(
                    transmit < 0.01,
                    dark,
                    "{name}: transmission at {x} {z}: {transmit}"
                );
            }
        }
    }
}

const PROBE_WGSL: &str = r"
@group(0) @binding(0) var depth_tex: texture_depth_2d;
@group(0) @binding(1) var optics_tex: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4<f32>(p * 2.0 - vec2<f32>(1.0), 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) at: vec4<f32>) -> @location(0) vec4<f32> {
    let px = vec2<i32>(at.xy);
    let covered = select(0.0, 1.0, textureLoad(depth_tex, px, 0) < 1.0);
    return vec4<f32>(covered, covered * textureLoad(optics_tex, px, 0).a, 0.0, 1.0);
}
";

/// A layer that asks for the published water surface and paints it over the frame: red where
/// there is a surface, green the light it passes.
struct SurfaceProbe {
    device: wgpu::Device,
    surface: Mutex<Option<LayerWaterSurface>>,
}

impl SurfaceProbe {
    fn new(device: &RenderDevice) -> Self {
        Self {
            device: device.device.clone(),
            surface: Mutex::new(None),
        }
    }
}

impl TranslucentLayer for SurfaceProbe {
    fn simulate(&self, _: &wgpu::TextureView, _: &LayerCamera, _: &mut wgpu::CommandEncoder) {}

    fn wants_water_surface(&self) -> bool {
        true
    }

    fn bind_water_surface(&self, surface: Option<&LayerWaterSurface>) {
        *self.surface.lock().expect("probe lock") = surface.cloned();
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        let surface = self.surface.lock().expect("probe lock");
        let surface = surface.as_ref().expect("the water published its surface");
        let module = self.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("water surface probe"),
            source: wgpu::ShaderSource::Wgsl(PROBE_WGSL.into()),
        });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("water surface probe"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    targets: &[Some(format.into())],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: wgpu::TextureFormat::Depth32Float,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::Always),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("water surface probe"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&surface.depth),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&surface.optics),
                },
            ],
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.draw(0..3, 0..1);
    }
}
