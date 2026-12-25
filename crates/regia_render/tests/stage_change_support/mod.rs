// SPDX-License-Identifier: MPL-2.0
//! The stage the stage-change tests switch to: a ground, a few hundred shadow-casting objects
//! (distinct meshes and materials) and shadowed local lights.

use std::sync::Arc;

use regia_core::glam::{Mat4, Vec3};
use regia_core::profiling::FrameProfiler;
use regia_render::pipeline_warm::boot_warm_frame;
use regia_render::runtime::ExtractedMesh;
use regia_render::{
    CpuMaterial, CpuMesh, ExtractedFrame, FramePathCounters, FrameRenderer, LabLocalLight, LabPointLight,
    LabSpotLight, LabVertex, RenderDevice, RenderSettings, ShadowCast, SharedBuildWaits, frame_path_counters,
    shared_build_waits,
};
use tracing_subscriber::layer::SubscriberExt;

const W: u32 = 320;
const H: u32 = 180;
/// Objects of the stage.
const OBJECTS: usize = 360;
/// Distinct meshes among them.
const MESHES: usize = 48;
/// Distinct materials among them.
const MATERIALS: usize = 40;
/// Shadowed local lights of the stage.
const LIGHTS: usize = 8;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// A box of half-extents `half`, `steps` quads along each face edge (so meshes differ in size).
fn box_mesh(half: Vec3, steps: u32) -> CpuMesh {
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let faces = [
        (Vec3::X, Vec3::Y, Vec3::Z),
        (Vec3::NEG_X, Vec3::Y, Vec3::NEG_Z),
        (Vec3::Y, Vec3::Z, Vec3::X),
        (Vec3::NEG_Y, Vec3::NEG_Z, Vec3::X),
        (Vec3::Z, Vec3::Y, Vec3::NEG_X),
        (Vec3::NEG_Z, Vec3::Y, Vec3::X),
    ];
    for (normal, up, right) in faces {
        let base = vertices.len() as u32;
        for j in 0..=steps {
            for i in 0..=steps {
                let u = i as f32 / steps as f32;
                let v = j as f32 / steps as f32;
                let p = (normal + right * (u * 2.0 - 1.0) + up * (v * 2.0 - 1.0)) * half;
                vertices.push(LabVertex {
                    position: p.to_array(),
                    normal: normal.to_array(),
                    uv: [u, v],
                    tangent: [right.x, right.y, right.z, 1.0],
                    color: [1.0; 4],
                    joints: [0; 4],
                    weights: [0.0; 4],
                });
            }
        }
        let row = steps + 1;
        for j in 0..steps {
            for i in 0..steps {
                let a = base + j * row + i;
                let (b, c, d) = (a + 1, a + row, a + row + 1);
                indices.extend_from_slice(&[a, b, d, a, d, c]);
            }
        }
    }
    CpuMesh { vertices, indices }
}

/// The stage: the menu frame's settings, a ground and [`OBJECTS`] shadow-casting objects, and
/// [`LIGHTS`] shadowed local lights.
pub fn stage(menu: &ExtractedFrame) -> ExtractedFrame {
    let mut frame = menu.clone();
    let template = frame.meshes[0].clone();
    frame.meshes.clear();
    let meshes: Vec<Arc<CpuMesh>> = (0..MESHES)
        .map(|i| {
            let s = 0.2 + 0.05 * (i % 7) as f32;
            Arc::new(box_mesh(Vec3::new(s, s * 1.5, s), 2 + (i % 5) as u32))
        })
        .collect();
    let materials: Vec<Arc<CpuMaterial>> = (0..MATERIALS)
        .map(|i| {
            let t = i as f32 / MATERIALS as f32;
            Arc::new(CpuMaterial {
                base_color: [0.2 + 0.7 * t, 0.5, 0.9 - 0.7 * t, 1.0],
                roughness: 0.2 + 0.6 * t,
                metallic: if i % 4 == 0 { 1.0 } else { 0.0 },
                ..CpuMaterial::default()
            })
        })
        .collect();
    frame.meshes.push(ExtractedMesh {
        model: Mat4::from_scale(Vec3::new(30.0, 1.0, 30.0)).to_cols_array_2d(),
        object_key_xor: 1,
        ..template.clone()
    });
    for i in 0..OBJECTS {
        let (x, z) = ((i % 20) as f32 - 9.5, (i / 20) as f32 - 9.0);
        frame.meshes.push(ExtractedMesh {
            mesh: Arc::clone(&meshes[i % MESHES]),
            material: Arc::clone(&materials[(i * 7) % MATERIALS]),
            model: Mat4::from_translation(Vec3::new(x * 1.1, 0.5, z * 1.1)).to_cols_array_2d(),
            object_key_xor: i as u64 + 2,
            shadow: ShadowCast::All,
            ..template.clone()
        });
    }
    for i in 0..LIGHTS {
        let (x, z) = ((i % 4) as f32 * 5.0 - 7.5, (i / 4) as f32 * 8.0 - 4.0);
        frame.local_lights.push(if i % 2 == 0 {
            LabLocalLight::Point(LabPointLight {
                position: [x, 2.5, z],
                color: [1.0, 0.8, 0.6],
                intensity: 4000.0,
                radius: 9.0,
                cast_shadows: true,
                source_radius: None,
            })
        } else {
            LabLocalLight::Spot(LabSpotLight {
                position: [x, 4.0, z],
                direction: [0.0, -1.0, 0.0],
                color: [0.6, 0.8, 1.0],
                intensity: 6000.0,
                range: 12.0,
                inner_angle: 0.4,
                outer_angle: 0.7,
                cast_shadows: true,
                source_radius: None,
            })
        });
    }
    frame.views[0].camera.eye = [0.0, 9.0, 14.0];
    frame
}

/// A renderer that drew three frames of the boot-warmed menu (post on), and that menu frame.
pub fn menu_renderer(device: &RenderDevice) -> (FrameRenderer, ExtractedFrame) {
    let mut menu = boot_warm_frame(&RenderSettings::default(), None);
    menu.views[0].post.enabled = true;
    let mut renderer = FrameRenderer::new();
    renderer
        .warm_extracted_at(device, &menu, FORMAT, true, Some((W, H)))
        .expect("menu warm");
    let (view, _) = menu.window_views()[0];
    for _ in 0..3 {
        renderer
            .render_offscreen(device, &menu.frame_scene(view, W, H))
            .expect("menu frame");
    }
    (renderer, menu)
}

/// What one measured stage frame did on the frame thread.
#[derive(Debug)]
pub struct StageFrame {
    /// Frame-path device calls.
    pub work: FramePathCounters,
    /// Waits for objects another thread was building.
    pub waits: SharedBuildWaits,
}

/// Draws `frames` frames of `stage` with `renderer`, printing each frame's wall time, counters
/// and CPU split (every `tracing` span, of any thread, summed per name by [`FrameProfiler`]).
/// `before_first` runs once, inside the profiled stretch, just before the first frame, with the
/// colour format the frames draw into.
pub fn draw_stage(
    device: &RenderDevice,
    renderer: &mut FrameRenderer,
    stage: &ExtractedFrame,
    frames: usize,
    before_first: impl FnOnce(wgpu::TextureFormat),
) -> Vec<StageFrame> {
    let (view, _) = stage.window_views()[0];
    let profiler = FrameProfiler::new();
    let subscriber = tracing_subscriber::registry().with(profiler.clone());
    let mut out = Vec::new();
    tracing::subscriber::with_default(subscriber, || {
        profiler.end_frame();
        before_first(FORMAT);
        for n in 0..frames {
            let before = frame_path_counters();
            let waited = shared_build_waits();
            let started = std::time::Instant::now();
            renderer
                .render_offscreen(device, &stage.frame_scene(view, W, H))
                .expect("stage frame");
            let wall = started.elapsed().as_secs_f32() * 1000.0;
            let frame = StageFrame {
                work: frame_path_counters().since(before),
                waits: shared_build_waits().since(waited),
            };
            profiler.end_frame();
            let mut spans = profiler.last_frame();
            spans.sort_by_key(|span| std::cmp::Reverse(span.1));
            println!("stage frame {n}: {wall:.1} ms wall, {frame:?}");
            for (name, time) in spans.iter().take(40) {
                println!("  {:>9.2} ms  {name}", time.as_secs_f64() * 1000.0);
            }
            out.push(frame);
        }
    });
    out
}
