// SPDX-License-Identifier: MIT-0
//! Render CPU cost of many moving units that share a few meshes (`unit_stress`).
//!
//! Every unit is one hull and two or three child parts. Hulls and parts come from six shared
//! meshes and four shared materials, every part moves every frame, and the frame is the default
//! Desktop High one: GPU-driven draws on, sun shadows on. The renderer sees a steady stream of
//! changed transforms over unchanged geometry, which is the case a large battle produces.
//!
//! [`KeyMode`] picks how the host names its meshes. [`KeyMode::Stable`] is the intended use: one
//! key per mesh. The other two are host mistakes that make the renderer upload geometry on every
//! frame, kept here so their cost can be measured beside the intended path.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use regia_core::glam::{Mat4, Quat, Vec3};
use regia_render::{
    DirectionalLightUniform, FrameMesh, FrameRenderer, FrameScene, FrameTarget, LabMaterial, LabVertex,
    RenderDevice, RenderSettings, ShadowCast,
};

use crate::LookdevError;
use crate::chase::percentile;
use crate::spans::SystemSpans;

/// Shared hull meshes.
const HULLS: usize = 4;
/// Shared child-part meshes.
const PARTS: usize = 2;
/// Shared materials.
const MATERIALS: usize = 4;
/// Distance between units on the parade grid, metres.
const SPACING_M: f32 = 9.0;

/// How the host names the meshes it submits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyMode {
    /// One stable key per mesh: geometry uploads once.
    #[default]
    Stable,
    /// Key 0 on every mesh: the renderer treats each as a one-shot and uploads it every frame.
    Zero,
    /// One key for all the hulls, which differ in size: each evicts the one before it.
    Shared,
}

impl KeyMode {
    /// The mode named `name` on the command line.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "stable" => Some(Self::Stable),
            "zero" => Some(Self::Zero),
            "shared" => Some(Self::Shared),
            _ => None,
        }
    }
}

/// One run of the bench.
#[derive(Clone, Debug)]
pub struct UnitStressOptions {
    /// Moving units.
    pub units: u32,
    /// Frame size in pixels.
    pub size: (u32, u32),
    /// Frames before measuring.
    pub warmup: u32,
    /// Measured frames.
    pub frames: u32,
    /// How the meshes are keyed.
    pub keys: KeyMode,
    /// Writes the frame after the last measured one here.
    pub png: Option<PathBuf>,
}

impl Default for UnitStressOptions {
    fn default() -> Self {
        Self {
            units: 400,
            size: (1920, 1080),
            warmup: 90,
            frames: 240,
            keys: KeyMode::Stable,
            png: None,
        }
    }
}

/// What one run measured. Times are medians in milliseconds.
#[derive(Clone, Debug, Default)]
pub struct UnitStressReport {
    /// Moving units.
    pub units: u32,
    /// Meshes submitted per frame (units, their parts and the ground).
    pub meshes: u32,
    /// `render_into` CPU.
    pub total_ms: f32,
    /// `render_into` CPU, 95th percentile.
    pub total_p95_ms: f32,
    /// Recording part of `render_into`.
    pub encode_ms: f32,
    /// Finishing the command buffers and submitting them.
    pub submit_ms: f32,
    /// GPU frame time.
    pub gpu_ms: f32,
    /// Mesh uploads per measured frame (0 when keys are stable).
    pub uploads_per_frame: f32,
    /// The last frame's draw counts.
    pub draws: regia_render::DrawStats,
    /// Colour, depth and shadow draws of the last frame.
    pub counts: String,
    /// Median time per span chain (`render_into>encode>draw_list`), when a span layer was given.
    pub spans: BTreeMap<String, f32>,
    /// FNV-1a hash of the frame after the last measured one.
    pub image_hash: u64,
}

impl UnitStressReport {
    /// The median of every chain ending in `span`, summed: one number per span name, wherever
    /// it nests.
    #[must_use]
    pub fn span_ms(&self, span: &str) -> f32 {
        self.spans
            .iter()
            .filter(|(chain, _)| chain.rsplit('>').next() == Some(span))
            .map(|(_, ms)| *ms)
            .sum()
    }
}

struct Mesh {
    vertices: Vec<LabVertex>,
    indices: Vec<u32>,
}

/// The shared meshes and materials and the per-frame transforms.
struct Scene {
    meshes: Vec<Mesh>,
    ground: Mesh,
    materials: Vec<LabMaterial>,
    units: u32,
    keys: KeyMode,
}

/// Child parts of unit `unit`: two or three.
fn part_count(unit: u32) -> u32 {
    2 + unit % 2
}

impl Scene {
    fn new(units: u32, keys: KeyMode) -> Self {
        // Hulls differ in vertex count, so two of them under one key never look alike.
        let mut meshes: Vec<Mesh> = (0..HULLS as u32)
            .map(|i| {
                let (vertices, indices) = regia_render::uv_sphere(1.6, 64 + 8 * i, 32 + 4 * i);
                Mesh { vertices, indices }
            })
            .collect();
        meshes.extend((0..PARTS as u32).map(|i| {
            let (vertices, indices) = regia_render::uv_sphere(0.6, 32 + 8 * i, 16 + 4 * i);
            Mesh { vertices, indices }
        }));
        let (vertices, indices) = regia_render::box_mesh([400.0, 0.5, 400.0]);
        let materials = (0..=MATERIALS)
            .map(|i| LabMaterial {
                base_color: [0.25 + 0.12 * i as f32, 0.42, 0.55 - 0.08 * i as f32, 1.0],
                roughness: 0.45 + 0.1 * i as f32,
                ..LabMaterial::default()
            })
            .collect();
        Self {
            meshes,
            ground: Mesh { vertices, indices },
            materials,
            units,
            keys,
        }
    }

    fn mesh_key(&self, mesh: usize) -> u64 {
        match self.keys {
            KeyMode::Stable => 100 + mesh as u64,
            KeyMode::Zero => 0,
            KeyMode::Shared if mesh < HULLS => 100,
            KeyMode::Shared => 100 + mesh as u64,
        }
    }

    /// The frame's mesh list at `time_s`: the ground, then each unit's hull and parts.
    fn submit<'a>(&'a self, time_s: f32, out: &mut Vec<FrameMesh<'a>>) {
        out.clear();
        let mesh = |mesh: &'a Mesh, mesh_key, material: usize, object_key, model: Mat4| FrameMesh {
            mesh_key,
            material_key: 1 + material as u64,
            object_key,
            vertices: &mesh.vertices,
            indices: &mesh.indices,
            material: &self.materials[material],
            model: model.to_cols_array_2d(),
            joints: &[],
            receiver_layer: 0,
            shadow: ShadowCast::All,
            uv1: &[],
            lod_dither: 0.0,
            is_static: false,
        };
        out.push(mesh(
            &self.ground,
            99,
            MATERIALS,
            1,
            Mat4::from_translation(Vec3::new(0.0, -0.5, 0.0)),
        ));
        let side = (self.units as f32).sqrt().ceil().max(1.0) as u32;
        for unit in 0..self.units {
            let cell = Vec3::new(
                ((unit % side) as f32 - side as f32 * 0.5) * SPACING_M,
                1.6,
                ((unit / side) as f32 - side as f32 * 0.5) * SPACING_M,
            );
            // Every unit drives its own small circle, so no transform repeats between frames.
            let phase = unit as f32 * 0.37;
            let angle = phase + time_s * 0.8;
            let hull = Mat4::from_rotation_translation(
                Quat::from_rotation_y(-angle),
                cell + Vec3::new(angle.cos(), 0.0, angle.sin()) * 2.5,
            );
            let object = 1_000 + u64::from(unit) * 8;
            let hull_mesh = unit as usize % HULLS;
            out.push(mesh(
                &self.meshes[hull_mesh],
                self.mesh_key(hull_mesh),
                unit as usize % MATERIALS,
                object,
                hull,
            ));
            for part in 0..part_count(unit) {
                let part_mesh = HULLS + part as usize % PARTS;
                let offset = Vec3::new(part as f32 * 1.1 - 1.1, 1.5, 0.0);
                let spin = Quat::from_rotation_y(time_s * (1.0 + part as f32));
                out.push(mesh(
                    &self.meshes[part_mesh],
                    self.mesh_key(part_mesh),
                    (unit as usize + 1) % MATERIALS,
                    object + 1 + u64::from(part),
                    hull * Mat4::from_rotation_translation(spin, offset),
                ));
            }
        }
    }
}

/// FNV-1a over `bytes`.
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Renders the stress scene and measures `render_into`. `systems` (a span layer from
/// [`crate::spans::install_systems`]) adds the per-span medians; its bookkeeping costs a few
/// microseconds per span, so a run without it gives the cleaner totals.
///
/// # Errors
///
/// A frame, a device wait or the image write failed.
pub fn run(
    device: &RenderDevice,
    options: &UnitStressOptions,
    systems: Option<&SystemSpans>,
) -> Result<UnitStressReport, LookdevError> {
    let scene = Scene::new(options.units, options.keys);
    let settings = RenderSettings::default();
    let mut post = settings.resolve_post();
    // Fixed exposure: the image then depends on the scene and not on the meter's history.
    post.auto_exposure = false;
    post.exposure_ev = 14.5;
    let quality = settings.quality();
    let (width, height) = options.size;
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let texture = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("unit stress target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let half = (options.units as f32).sqrt() * SPACING_M * 0.5;
    let mut renderer = FrameRenderer::new();
    renderer.set_gpu_timing(device, true);
    let mut frame = FrameScene {
        width,
        height,
        eye: [0.0, 18.0 + half * 0.35, half + 22.0],
        target: [0.0, 0.0, 0.0],
        fov_y: 0.95,
        near: 0.1,
        far: 1_000.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: post.exposure_ev,
        ambient_lux: 8_000.0,
        double_sided: false,
        post: Some(&post),
        fog: settings.fog,
        directional: DirectionalLightUniform::new([0.4, -0.8, 0.3], [1.0, 0.97, 0.92], 90_000.0),
        local_lights: &[],
        quality,
        meshes: Vec::new(),
    };
    let mut in_flight: VecDeque<wgpu::SubmissionIndex> = VecDeque::new();
    let (mut total, mut encode, mut submit, mut gpu) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut spans: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    let mut uploads = 0;
    for i in 0..options.warmup + options.frames {
        scene.submit(i as f32 / 60.0, &mut frame.meshes);
        if let Some(systems) = systems {
            let _ = systems.take_frame();
        }
        if i == options.warmup {
            uploads = renderer.cache_stats().mesh_uploads;
        }
        renderer.render_into(device, &frame, FrameTarget::full(&view, format, width, height))?;
        if i >= options.warmup {
            let cpu = renderer.cpu_timings();
            total.push(cpu.total_ms);
            encode.push(cpu.encode_ms);
            submit.push(cpu.submit_ms);
            gpu.push(renderer.gpu_timings().frame_ms);
            if let Some(systems) = systems {
                for (chain, ms) in systems.take_frame() {
                    spans.entry(chain).or_default().push(ms as f32);
                }
            }
        }
        // Two frames in flight, as a windowed game runs.
        if let Some(submission) = renderer.take_submission() {
            in_flight.push_back(submission);
        }
        if in_flight.len() >= 3
            && let Some(oldest) = in_flight.pop_front()
        {
            device
                .device
                .poll(wgpu::PollType::Wait {
                    submission_index: Some(oldest),
                    timeout: None,
                })
                .map_err(|e| LookdevError::Config(e.to_string()))?;
        }
    }
    let uploads = renderer.cache_stats().mesh_uploads - uploads;
    let frames = options.frames.max(1);
    let draws = renderer.draw_stats();
    let counts = format!("{:?}", renderer.draw_counts());
    // A span missing from some frames counts as zero there.
    let spans = spans
        .into_iter()
        .map(|(chain, mut ms)| {
            ms.resize(frames as usize, 0.0);
            (chain, percentile(&ms, 0.5))
        })
        .collect();
    scene.submit((options.warmup + options.frames) as f32 / 60.0, &mut frame.meshes);
    let started = Instant::now();
    let image = renderer.render_offscreen(device, &frame)?;
    tracing::debug!(ms = started.elapsed().as_secs_f32() * 1000.0, "image read back");
    if let Some(png) = &options.png {
        crate::vis_stress::write_png(png, options.size, &image.pixels)?;
    }
    Ok(UnitStressReport {
        units: options.units,
        meshes: frame.meshes.len() as u32,
        total_ms: percentile(&total, 0.5),
        total_p95_ms: percentile(&total, 0.95),
        encode_ms: percentile(&encode, 0.5),
        submit_ms: percentile(&submit, 0.5),
        gpu_ms: percentile(&gpu, 0.5),
        uploads_per_frame: uploads as f32 / frames as f32,
        draws,
        counts,
        spans,
        image_hash: hash(&image.pixels),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unit_mesh_moves_and_keeps_its_key() {
        let scene = Scene::new(20, KeyMode::Stable);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        scene.submit(0.0, &mut a);
        scene.submit(1.0 / 60.0, &mut b);
        assert_eq!(
            a.len(),
            1 + 20 + 10 * 2 + 10 * 3,
            "ground, hulls and two or three parts"
        );
        assert_eq!(a[0].model, b[0].model, "the ground stands still");
        for (a, b) in a.iter().zip(&b).skip(1) {
            assert_ne!(a.model, b.model);
            assert_eq!((a.mesh_key, a.object_key), (b.mesh_key, b.object_key));
        }
        let mut objects: Vec<u64> = a.iter().map(|m| m.object_key).collect();
        objects.sort_unstable();
        objects.dedup();
        assert_eq!(objects.len(), a.len(), "one object key per mesh");
        let mut meshes: Vec<u64> = a.iter().map(|m| m.mesh_key).collect();
        meshes.sort_unstable();
        meshes.dedup();
        assert_eq!(meshes.len(), 1 + HULLS + PARTS);
    }

    #[test]
    fn shared_keys_name_meshes_of_different_sizes() {
        let scene = Scene::new(8, KeyMode::Shared);
        let mut list = Vec::new();
        scene.submit(0.0, &mut list);
        let sizes: std::collections::BTreeSet<usize> = list
            .iter()
            .filter(|m| m.mesh_key == 100)
            .map(|m| m.vertices.len())
            .collect();
        assert_eq!(sizes.len(), HULLS);
    }
}
