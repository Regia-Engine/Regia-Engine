// SPDX-License-Identifier: MPL-2.0
//! Effects on the CPU, for a device the GPU path declines ([`crate::coverage`]).
//!
//! The scene schedules spawns exactly as it does for the GPU; here the jobs become particles that
//! follow the update kernel's force model on the CPU ([`crate::probe`]'s integrator: gravity,
//! drag, wind, curl noise, vortex, attractor, kill planes and volumes, event children). They are drawn as
//! depth-tested round sprites from one vertex buffer, so the path needs no compute stage, no
//! storage buffer and no bind group.
//!
//! What it leaves out, next to the GPU path:
//! - at most [`MAX_CPU_PARTICLES`] live particles; the rest are skipped and counted;
//! - every particle is a soft round sprite: no atlas sprites, flipbooks or meshes, and no
//!   heat-haze particles;
//! - no depth collision or soft fade against the scene;
//! - no projected decals, trails and ribbons, GPU rain and snow, or ambient life.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;
use regia_core::glam::Vec4;
use regia_core::math::Vec3;
use regia_render::{ExtractedFrame, LayerCamera, RenderDevice, TranslucentLayer, WindowSurfaces};

use crate::coverage::VfxShortfall;
use crate::format::{BlendMode, RenderMode, VfxSystemDef};
use crate::gpu::{VfxCamera, VfxProfile};
use crate::plugin::VfxView;
use crate::probe::LiveRun;
use crate::quality::EXPOSURE_FLOOR;
use crate::runtime::VfxTrails;
use crate::scene::VfxScene;

/// Most particles the CPU path keeps alive at once (fewer when the profile's pool is smaller).
pub const MAX_CPU_PARTICLES: u32 = 4096;

/// Bytes of one sprite in the vertex buffer: centre, two half axes and a colour, four floats each.
const SPRITE_BYTES: u64 = 64;

/// Ambient share of the light on a lit particle: the display pass has no sky to read, and a
/// frame without a sun still shows its smoke.
const AMBIENT: f32 = 0.5;

/// The CPU path of this app's effects. Present while the device does not cover what the GPU path
/// needs; [`crate::runtime::VfxGpuHandle`] is absent then.
#[derive(Resource)]
pub struct VfxCpuFallback {
    device: u64,
    profile: VfxProfile,
    missing: Vec<VfxShortfall>,
    runs: BTreeMap<u64, InstanceRun>,
    skipped: u64,
    shared: Arc<Shared>,
}

/// The live particles at one moment ([`VfxCpuFallback::capture_runs`]).
pub(crate) struct CpuRunsCapture(BTreeMap<u64, InstanceRun>);

/// The particles of one scene instance, and the system they belong to.
#[derive(Clone)]
struct InstanceRun {
    def: u32,
    run: LiveRun,
}

/// What the layer reads from the resource and hands back.
#[derive(Default)]
struct Shared {
    sprites: Mutex<Vec<CpuSprite>>,
    /// The camera of the last render, for a host that draws without an extracted view.
    rendered: Mutex<Option<VfxCamera>>,
}

/// One particle as the layer draws it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CpuSprite {
    position: Vec3,
    velocity: Vec3,
    size: f32,
    rgb: [f32; 3],
    alpha: f32,
    lit: bool,
    additive: bool,
    floor_px: f32,
    /// `(velocity scale, minimum length)` of a stretched sprite.
    stretch: Option<(f32, f32)>,
}

impl VfxCpuFallback {
    pub(crate) fn new(device: &RenderDevice, profile: VfxProfile, missing: Vec<VfxShortfall>) -> Self {
        Self {
            device: device.device_id(),
            profile,
            missing,
            runs: BTreeMap::new(),
            skipped: 0,
            shared: Arc::default(),
        }
    }

    /// Whether this path was chosen for `device` and `profile`.
    pub(crate) fn serves(&self, device: &RenderDevice, profile: &VfxProfile) -> bool {
        self.device == device.device_id() && self.profile == *profile
    }

    /// The layer that draws this path's particles.
    pub(crate) fn layer(&self, device: &RenderDevice) -> CpuEffectsLayer {
        CpuEffectsLayer::new(device.clone(), Arc::clone(&self.shared))
    }

    /// What the device lacks for the GPU path.
    #[must_use]
    pub fn missing(&self) -> &[VfxShortfall] {
        &self.missing
    }

    /// Live particles.
    #[must_use]
    pub fn live_particles(&self) -> usize {
        self.runs.values().map(|r| r.run.len()).sum()
    }

    /// The most particles this path keeps alive.
    #[must_use]
    pub fn particle_capacity(&self) -> u32 {
        self.profile.particle_capacity.min(MAX_CPU_PARTICLES)
    }

    /// Particles that found no room since the path was chosen.
    #[must_use]
    pub fn skipped_particles(&self) -> u64 {
        self.skipped
    }

    /// Copies every live particle, for [`Self::restore_runs`].
    pub(crate) fn capture_runs(&self) -> CpuRunsCapture {
        CpuRunsCapture(self.runs.clone())
    }

    /// Puts back what [`Self::capture_runs`] took; `None` clears the particles.
    pub(crate) fn restore_runs(&mut self, capture: Option<CpuRunsCapture>) {
        self.runs = capture.map(|c| c.0).unwrap_or_default();
    }

    /// Moves the particles by `-shift` with a floating-origin rebase.
    pub(crate) fn shift_origin(&mut self, shift: Vec3) {
        for run in self.runs.values_mut() {
            run.run.shift_origin(shift);
        }
    }

    /// Drops the particles of systems `scene` does not have: another scene, with a library and ids
    /// of its own, may have taken the place of the one they came from.
    fn drop_foreign_runs(&mut self, scene: &mut VfxScene) {
        let known = scene.library().defs().len();
        self.runs.retain(|_, run| (run.def as usize) < known);
        let runs = &mut self.runs;
        scene.for_each_with_def(|_, instance| {
            if runs
                .get(&instance.id())
                .is_some_and(|run| run.def != instance.def_index())
            {
                runs.remove(&instance.id());
            }
        });
    }

    /// Takes the scene's pending spawns and advances every particle by `dt` seconds.
    fn step(&mut self, scene: &mut VfxScene, dt: f32) {
        let capacity = self.particle_capacity() as usize;
        let children = self.profile.child_capacity.clamp(1, MAX_CPU_PARTICLES);
        let events = self.profile.event_capacity.clamp(1, MAX_CPU_PARTICLES);
        let mut live = self.live_particles();
        let mut seen = std::collections::HashSet::new();
        let (runs, skipped) = (&mut self.runs, &mut self.skipped);
        scene.for_each_with_def(|def, instance| {
            seen.insert(instance.id());
            let entry = runs.entry(instance.id()).or_insert_with(|| InstanceRun {
                def: instance.def_index(),
                run: LiveRun::new(events, children),
            });
            let others = live - entry.run.len();
            let lost = entry.run.absorb(def, instance, capacity.saturating_sub(others));
            *skipped = skipped.saturating_add(lost as u64);
            live = others + entry.run.len();
        });
        let wind = scene.wind();
        let library = scene.library();
        for (id, entry) in runs.iter_mut() {
            entry.run.advance(library.def(entry.def), dt, wind);
            // A retired instance's particles play out; nothing is left to spawn their children.
            if !seen.contains(id) {
                entry.run.drop_events();
            }
        }
        runs.retain(|id, entry| seen.contains(id) || entry.run.len() > 0);
    }

    /// Hands the layer this frame's sprites.
    fn publish(&self, scene: &VfxScene) {
        let Ok(mut out) = self.shared.sprites.lock() else {
            return;
        };
        out.clear();
        for entry in self.runs.values() {
            push_sprites(
                scene.library().def(entry.def),
                &entry.run,
                self.profile.screen_floor_px,
                &mut out,
            );
        }
    }
}

/// Appends `run`'s visible particles to `out`.
fn push_sprites(def: &VfxSystemDef, run: &LiveRun, floor_px: f32, out: &mut Vec<CpuSprite>) {
    for (p, velocity) in run.drawn(def) {
        let Some(render) = def.emitters.get(p.emitter).map(|e| &e.render) else {
            continue;
        };
        // Heat haze bends a copy of the scene, which this path does not have.
        if render.heat_haze > 0.0 || p.alpha <= 0.0 || p.size <= 0.0 || !p.position.is_finite() {
            continue;
        }
        let gain = render.emissive.max(0.0);
        out.push(CpuSprite {
            position: p.position,
            velocity,
            size: p.size,
            rgb: p.rgb.map(|c| c * gain),
            alpha: p.alpha.min(1.0),
            lit: render.lit,
            additive: render.blend == BlendMode::Additive,
            floor_px: if render.screen_floor_px > 0.0 {
                render.screen_floor_px
            } else {
                floor_px
            },
            stretch: (render.mode == RenderMode::Stretched)
                .then_some((render.stretch.velocity_scale, render.stretch.min_length)),
        });
    }
}

/// Runs the CPU path for the frame: spawns, motion, the layer's sprites and the viewer the scene's
/// detail levels follow. Does nothing while the GPU path is in use.
pub(crate) fn drive_cpu_fallback(
    time: Res<Time>,
    fallback: Option<ResMut<VfxCpuFallback>>,
    mut scene: ResMut<VfxScene>,
    mut trails: ResMut<VfxTrails>,
    extracted: Option<Res<ExtractedFrame>>,
    surfaces: Option<Res<WindowSurfaces>>,
    mut view: ResMut<VfxView>,
) {
    let Some(mut fallback) = fallback else { return };
    let _span = tracing::debug_span!("vfx_cpu_fallback").entered();
    // Trails are drawn by the GPU context only; the frame's vertices must not pile up.
    trails.0.clear();
    fallback.drop_foreign_runs(&mut scene);
    let dt = time.delta_secs();
    if dt.is_finite() && dt > 0.0 {
        fallback.step(&mut scene, dt);
    }
    fallback.publish(&scene);
    let rendered = fallback.shared.rendered.lock().ok().and_then(|r| *r);
    crate::runtime::follow_viewer(
        &mut view,
        extracted.as_deref(),
        crate::runtime::window_size(surfaces.as_deref()),
        rendered,
    );
}

/// Draws [`VfxCpuFallback`]'s particles.
pub(crate) struct CpuEffectsLayer {
    device: RenderDevice,
    shared: Arc<Shared>,
    sprites: wgpu::Buffer,
    /// Sprites in the buffer, and whether they were shaded for the HDR pass.
    count: Mutex<(u32, bool)>,
    /// One pipeline per colour format; `None` for a format that cannot blend, drawn without
    /// effects.
    pipelines: Mutex<HashMap<wgpu::TextureFormat, Option<wgpu::RenderPipeline>>>,
}

impl CpuEffectsLayer {
    fn new(device: RenderDevice, shared: Arc<Shared>) -> Self {
        let sprites = device.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vfx cpu sprites"),
            size: u64::from(MAX_CPU_PARTICLES) * SPRITE_BYTES,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device,
            shared,
            sprites,
            count: Mutex::default(),
            pipelines: Mutex::default(),
        }
    }

    fn record(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat, hdr: bool) {
        let (count, shaded_for_hdr) = self.count.lock().map_or((0, hdr), |c| *c);
        // A frame that drew the sprites into the HDR target has them in the display pass already.
        if count == 0 || shaded_for_hdr != hdr {
            return;
        }
        let Ok(mut pipelines) = self.pipelines.lock() else {
            return;
        };
        let pipeline = pipelines.entry(format).or_insert_with(|| {
            crate::coverage::blends(&self.device.adapter, format)
                .then(|| sprite_pipeline(&self.device, format))
        });
        let Some(pipeline) = pipeline else { return };
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, self.sprites.slice(..u64::from(count) * SPRITE_BYTES));
        pass.draw(0..6, 0..count);
    }
}

impl TranslucentLayer for CpuEffectsLayer {
    fn simulate(
        &self,
        _depth: &wgpu::TextureView,
        camera: &LayerCamera,
        _encoder: &mut wgpu::CommandEncoder,
    ) {
        let vfx_camera = VfxCamera {
            eye: Vec3::from_array(camera.eye),
            target: Vec3::from_array(camera.target),
            up: Vec3::from_array(camera.up),
            fov_y: camera.fov_y,
            near: camera.near,
            far: camera.far,
        };
        if let Ok(mut rendered) = self.shared.rendered.lock() {
            *rendered = Some(vfx_camera);
        }
        let vertices = match self.shared.sprites.lock() {
            Ok(sprites) => sprite_vertices(&sprites, &vfx_camera, camera),
            Err(_) => return,
        };
        if !vertices.is_empty() {
            self.device
                .queue
                .write_buffer(&self.sprites, 0, bytemuck::cast_slice(&vertices));
        }
        if let Ok(mut count) = self.count.lock() {
            *count = (u32::try_from(vertices.len()).unwrap_or(0), camera.hdr);
        }
    }

    fn draw(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        self.record(pass, format, false);
    }

    fn participates_in_hdr(&self) -> bool {
        true
    }

    fn is_active(&self) -> bool {
        self.shared.sprites.lock().is_ok_and(|s| !s.is_empty())
    }

    fn draw_hdr(&self, pass: &mut wgpu::RenderPass<'_>, format: wgpu::TextureFormat) {
        self.record(pass, format, true);
    }
}

/// Clip-space centre, half right axis, half up axis and premultiplied colour of one sprite.
type SpriteVertex = [[f32; 4]; 4];

/// The light on a lit particle: half ambient, half the sun averaged over a sphere, plus the sky
/// where the frame has one. The sun maps to display units as it does for the GPU path.
fn particle_light(camera: &LayerCamera) -> [f32; 3] {
    let exposure = camera.hdr.then_some(camera.display_exposure);
    let sun = if camera.sun_illuminance > 0.0 {
        match exposure {
            Some(m) if m > 0.0 && m.is_finite() => {
                (camera.sun_illuminance / std::f32::consts::PI * m).clamp(0.0, 4.0)
            }
            _ => (camera.sun_illuminance / 100_000.0).clamp(0.25, 1.5),
        }
    } else {
        0.0
    };
    let mut light = [0.0; 3];
    for (c, out) in light.iter_mut().enumerate() {
        let direct = camera.sun_color[c].max(0.0) * sun * (AMBIENT + (1.0 - AMBIENT) * 0.5);
        let sky = match (camera.sky_ambient, exposure) {
            (Some([up, down]), Some(m)) => ((up[c] + down[c]) * 0.5 * m).clamp(0.0, 4.0),
            // Nothing to read the ambient from: the dimmest sun of the display mapping.
            _ if sun <= 0.0 && exposure.is_none() => 0.25,
            _ => 0.0,
        };
        *out = if (direct + sky).is_finite() {
            direct + sky
        } else {
            0.0
        };
    }
    light
}

/// The sprites in front of the camera as vertices, farthest first.
fn sprite_vertices(sprites: &[CpuSprite], camera: &VfxCamera, frame: &LayerCamera) -> Vec<SpriteVertex> {
    let (width, height) = (frame.width.max(1) as f32, frame.height.max(1) as f32);
    let (view, _, view_proj) = camera.matrices(width / height);
    let (right, up) = (view.row(0).truncate(), view.row(1).truncate());
    let px_per_m = height * 0.5 / (camera.fov_y * 0.5).tan().max(1e-4);
    let light = particle_light(frame);
    let divide = if frame.hdr {
        frame.exposure.max(EXPOSURE_FLOOR)
    } else {
        1.0
    };
    let mut ordered: Vec<(f32, &CpuSprite)> = sprites
        .iter()
        .map(|s| (-view.transform_point3(s.position).z, s))
        .filter(|&(depth, _)| depth > camera.near.max(1e-3))
        .collect();
    ordered.sort_by(|a, b| b.0.total_cmp(&a.0));
    ordered.truncate(MAX_CPU_PARTICLES as usize);
    ordered
        .into_iter()
        .map(|(depth, s)| {
            let px = s.size * px_per_m / depth;
            let size = if s.floor_px > 0.0 && px > 1e-6 && px < s.floor_px {
                s.size * (s.floor_px / px).min(16.0)
            } else {
                s.size
            };
            let (axis_x, axis_y) = match s.stretch {
                Some((per_speed, min)) => {
                    let speed = s.velocity.length();
                    let along = if speed > 1e-3 { s.velocity / speed } else { Vec3::Y };
                    let to_eye = camera.eye - s.position;
                    let side = along.cross(to_eye).try_normalize().unwrap_or(right);
                    let min = if min < 0.0 { -min * size } else { min };
                    // A streak longer than its distance to the camera would cross the near plane.
                    let length = (per_speed * speed).max(min).min(to_eye.length() * 0.9);
                    (side * size * 0.5, along * length * 0.5)
                }
                None => (right * size * 0.5, up * size * 0.5),
            };
            let mut color = [0.0, 0.0, 0.0, if s.additive { 0.0 } else { s.alpha }];
            for c in 0..3 {
                let shade = if s.lit { light[c] } else { 1.0 };
                color[c] = s.rgb[c].max(0.0) * shade * s.alpha / divide;
            }
            [
                (view_proj * s.position.extend(1.0)).to_array(),
                (view_proj * Vec4::from((axis_x, 0.0))).to_array(),
                (view_proj * Vec4::from((axis_y, 0.0))).to_array(),
                color,
            ]
        })
        .collect()
}

/// The sprite pipeline for one blendable colour format. Reads the depth buffer, never writes it.
fn sprite_pipeline(device: &RenderDevice, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let d = &device.device;
    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("vfx cpu sprites"),
        source: wgpu::ShaderSource::Wgsl(include_str!("cpu_sprites.wgsl").into()),
    });
    let layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("vfx cpu sprites"),
        bind_group_layouts: &[],
        immediate_size: 0,
    });
    let over = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
        operation: wgpu::BlendOperation::Add,
    };
    d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("vfx cpu sprites"),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_sprite"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[Some(VERTEX_LAYOUT)],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_sprite"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState {
                    color: over,
                    alpha: over,
                }),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: regia_render::pipeline_cache::cache_for(d).as_deref(),
    })
}

/// One [`SpriteVertex`] per instance.
const VERTEX_LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: SPRITE_BYTES,
    step_mode: wgpu::VertexStepMode::Instance,
    attributes: &wgpu::vertex_attr_array![
        0 => Float32x4, 1 => Float32x4, 2 => Float32x4, 3 => Float32x4
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(hdr: bool) -> LayerCamera {
        LayerCamera {
            eye: [0.0, 0.0, 10.0],
            target: [0.0; 3],
            up: [0.0, 1.0, 0.0],
            fov_y: 0.9,
            near: 0.1,
            far: 100.0,
            width: 64,
            height: 64,
            exposure: 1.0,
            display_exposure: 1.0,
            hdr,
            sun_direction: [0.0, 1.0, 0.0],
            sun_color: [1.0; 3],
            sun_illuminance: 0.0,
            sky_ambient: None,
        }
    }

    fn view() -> VfxCamera {
        VfxCamera::looking_at(Vec3::new(0.0, 0.0, 10.0), Vec3::ZERO)
    }

    fn sprite(z: f32) -> CpuSprite {
        CpuSprite {
            position: Vec3::new(0.0, 0.0, z),
            velocity: Vec3::ZERO,
            size: 1.0,
            rgb: [1.0, 0.5, 0.25],
            alpha: 0.5,
            lit: false,
            additive: false,
            floor_px: 0.0,
            stretch: None,
        }
    }

    #[test]
    fn sprites_behind_the_camera_are_left_out_and_the_rest_go_far_to_near() {
        let sprites = [sprite(5.0), sprite(20.0), sprite(-5.0)];
        let out = sprite_vertices(&sprites, &view(), &frame(false));
        assert_eq!(out.len(), 2);
        assert!(out[0][0][3] > out[1][0][3], "clip w is the view depth");
        assert_eq!(out[0][3], [0.5, 0.25, 0.125, 0.5], "premultiplied colour");
    }

    #[test]
    fn an_additive_sprite_leaves_the_background_in_place() {
        let mut s = sprite(0.0);
        s.additive = true;
        let out = sprite_vertices(&[s], &view(), &frame(false));
        assert_eq!(out[0][3][3], 0.0);
    }

    #[test]
    fn lit_smoke_shows_without_a_sun() {
        assert!(particle_light(&frame(false)).iter().all(|&c| c > 0.0));
    }

    #[test]
    fn a_stretched_sprite_follows_its_velocity() {
        let mut s = sprite(0.0);
        s.velocity = Vec3::new(4.0, 0.0, 0.0);
        s.stretch = Some((0.5, 0.0));
        let out = sprite_vertices(&[s], &view(), &frame(false));
        let (side, along) = (out[0][1], out[0][2]);
        assert!(along[0].abs() > side[1].abs(), "{along:?} {side:?}");
        assert!(along[1].abs() < 1e-4);
    }
}
