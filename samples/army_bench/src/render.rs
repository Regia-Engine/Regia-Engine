// SPDX-License-Identifier: MIT-0
//! The drawn half of the benchmark: shared meshes, camera and light, the windowed run and the
//! offscreen run.

use std::sync::Arc;
use std::time::Instant;

use regia_app::prelude::*;
use regia_audio::AudioSettings;
use regia_core::math::{Quat, Vec3};
use regia_platform::{PresentMode, Window, WindowSettings};
use regia_render::primitives::models::cylinder_mesh;
use regia_render::{
    Camera, CpuMaterial, CpuMesh, DirectionalLight, Environment, ExtractedFrame, FrameTarget, LabVertex,
    MeshRenderer, RenderDevice, RenderProfilePreset, RenderSettings, RuntimeRenderer, box_mesh,
    translate_mesh,
};
use regia_scene::Transform;
use regia_scene::components::Name;

use crate::config::{ArmyConfig, Style};
use crate::measure::Recorder;
use crate::scene::{Battlefield, TERRAIN_SAMPLES, TERRAIN_SIZE, UNIT_TYPES, chassis_half};
use crate::{ArmyPlugin, Outcome, add_engine_plugins};

/// Terrain mesh chunks along one side.
const CHUNKS: u32 = 8;

/// Every mesh and material of the scene. Units of a type share one mesh by `Arc` identity, which
/// is what the renderer instances by.
#[derive(Resource, Clone)]
pub struct ArmyMeshes {
    /// Ground chunks.
    pub terrain: Vec<MeshRenderer>,
    /// A cube with half extents 1.
    pub prop: MeshRenderer,
    /// Chassis by type and team.
    pub chassis: Vec<[MeshRenderer; 2]>,
    /// Turret by team.
    pub turret: [MeshRenderer; 2],
    /// Barrel.
    pub barrel: MeshRenderer,
    /// Wheel.
    pub wheel: MeshRenderer,
}

impl ArmyMeshes {
    /// Builds the meshes; the ground follows `field`. [`Style::Classic`] paints every surface
    /// unlit in flat colors.
    #[must_use]
    pub fn new(field: &Battlefield, style: Style) -> Self {
        let paint = |color: [f32; 3]| {
            Arc::new(CpuMaterial {
                base_color: [color[0], color[1], color[2], 1.0],
                metallic: 0.05,
                roughness: 0.8,
                unlit: style == Style::Classic,
                ..CpuMaterial::default()
            })
        };
        let mesh = |(vertices, indices)| Arc::new(CpuMesh { vertices, indices });
        let team = [paint([0.55, 0.18, 0.12]), paint([0.12, 0.25, 0.55])];
        let both =
            |mesh: &Arc<CpuMesh>| [0, 1].map(|t| MeshRenderer::new(Arc::clone(mesh), Arc::clone(&team[t])));
        let steel = paint([0.2, 0.2, 0.22]);
        let earth = paint([0.32, 0.36, 0.2]);
        // A barrel points along +Z; the cylinder's axis is Y.
        let lay = |(mut vertices, indices): (Vec<LabVertex>, Vec<u32>), turn: Quat| {
            for vertex in &mut vertices {
                *vertex = LabVertex::from_pos_normal_uv(
                    (turn * Vec3::from_array(vertex.position)).to_array(),
                    (turn * Vec3::from_array(vertex.normal)).to_array(),
                    vertex.uv,
                );
            }
            (vertices, indices)
        };
        let quarter = std::f32::consts::FRAC_PI_2;
        Self {
            terrain: (0..CHUNKS * CHUNKS)
                .map(|i| {
                    let chunk = mesh(terrain_chunk(field, i % CHUNKS, i / CHUNKS));
                    MeshRenderer::new(chunk, Arc::clone(&earth))
                })
                .collect(),
            prop: MeshRenderer::new(mesh(box_mesh([1.0; 3])), paint([0.4, 0.38, 0.35])),
            chassis: (0..UNIT_TYPES)
                .map(|kind| {
                    let half = chassis_half(kind);
                    let (mut vertices, mut indices) = box_mesh(half.to_array());
                    let (cabin, cabin_indices) = box_mesh([half.x * 0.7, half.y * 0.5, half.z * 0.5]);
                    let base = vertices.len() as u32;
                    vertices.extend(translate_mesh(&cabin, [0.0, half.y * 1.5, 0.0]));
                    indices.extend(cabin_indices.into_iter().map(|i| i + base));
                    both(&mesh((vertices, indices)))
                })
                .collect(),
            turret: both(&mesh(cylinder_mesh(0.6, 0.8, 0.5, 16))),
            barrel: MeshRenderer::new(
                mesh(lay(
                    cylinder_mesh(0.1, 0.12, 2.2, 12),
                    Quat::from_rotation_x(quarter),
                )),
                Arc::clone(&steel),
            ),
            wheel: MeshRenderer::new(
                mesh(lay(
                    cylinder_mesh(0.5, 0.5, 0.35, 16),
                    Quat::from_rotation_z(quarter),
                )),
                steel,
            ),
        }
    }
}

/// A copy of `shared` with its own mesh and material: the renderer instances by `Arc` identity, so
/// the copy never joins another draw.
#[must_use]
pub fn unshared(shared: &MeshRenderer) -> MeshRenderer {
    MeshRenderer {
        mesh: copy_mesh(&shared.mesh),
        material: Arc::new(CpuMaterial::clone(&shared.material)),
        ..shared.clone()
    }
}

fn copy_mesh(mesh: &CpuMesh) -> Arc<CpuMesh> {
    Arc::new(CpuMesh {
        vertices: mesh.vertices.clone(),
        indices: mesh.indices.clone(),
    })
}

/// Gives the first [`ArmyConfig::rebuild_meshes`] units a new chassis mesh of the same shape, as a
/// game does that edits or regenerates meshes while it runs. Every new mesh is a GPU upload.
pub fn rebuild_meshes(
    config: Res<crate::scene::ArmyConfigRes>,
    mut units: Query<&mut MeshRenderer, With<crate::scene::Unit>>,
) {
    let _span = tracing::debug_span!("army_rebuild_meshes").entered();
    for mut renderer in units.iter_mut().take(config.0.rebuild_meshes) {
        renderer.mesh = copy_mesh(&renderer.mesh);
    }
}

fn terrain_chunk(field: &Battlefield, cx: u32, cz: u32) -> (Vec<LabVertex>, Vec<u32>) {
    let cells = (TERRAIN_SAMPLES - 1) / CHUNKS;
    let step = TERRAIN_SIZE / (TERRAIN_SAMPLES - 1) as f32;
    let side = cells + 1;
    let vertices = (0..side * side)
        .map(|i| {
            let x = (cx * cells + i % side) as f32 * step - TERRAIN_SIZE / 2.0;
            let z = (cz * cells + i / side) as f32 * step - TERRAIN_SIZE / 2.0;
            let y = field.0.sample_bilinear(x, z);
            LabVertex::from_pos_normal_uv([x, y, z], field.0.normal_at(x, z), [x * 0.1, z * 0.1])
        })
        .collect();
    let indices = (0..cells * cells)
        .flat_map(|i| {
            let a = i / cells * side + i % cells;
            let (b, c, d) = (a + 1, a + side, a + side + 1);
            [a, c, b, b, c, d]
        })
        .collect();
    (vertices, indices)
}

/// Spawns the camera over the battle and the sun, which casts shadows in [`Style::Detailed`].
fn spawn_view(config: Res<crate::scene::ArmyConfigRes>, mut commands: Commands) {
    let eye = Vec3::new(0.0, 130.0, 290.0);
    let forward = (Vec3::new(0.0, 0.0, 20.0) - eye).normalize();
    commands.spawn((
        Name::new("camera"),
        Transform {
            translation: eye,
            rotation: regia_render::view_math::level_look_rotation(forward),
            ..Transform::default()
        },
        Camera {
            fov_y: 60.0_f32.to_radians(),
            near: 0.1,
            far: 2500.0,
            exposure_ev: Some(15.0),
            ..Camera::default()
        },
    ));
    commands.spawn((
        Name::new("sun"),
        Transform::default(),
        DirectionalLight {
            direction: [-0.45, -0.62, -0.42],
            color: [1.0, 0.96, 0.88],
            illuminance: 90_000.0,
            cast_shadows: config.0.style == Style::Detailed,
            static_shadow: false,
        },
    ));
}

/// Adds what both drawn modes share.
fn add_view(app: &mut App) {
    app.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh))
        .insert_resource(Environment::new(true, 12_000.0))
        .add_plugins(regia_vfx::VfxRuntimePlugin)
        .add_systems(Startup, spawn_view);
}

/// Takes each GPU timing sample once.
#[derive(Resource, Default)]
struct GpuSample(u64);

impl GpuSample {
    fn take(&mut self, runtime: &RuntimeRenderer) -> Option<f32> {
        let timings = runtime.0.gpu_timings();
        (timings.sample_id != self.0).then(|| {
            self.0 = timings.sample_id;
            timings.frame_ms
        })
    }
}

/// Runs the full frame into an offscreen texture. A frame's time is the wall time of
/// `App::update`: simulation tick, render CPU and any wait for the GPU.
///
/// # Errors
/// No usable GPU, or a scene that failed to build.
pub fn run_offscreen(config: &ArmyConfig) -> Result<Outcome, String> {
    let device = RenderDevice::headless().map_err(|e| format!("no GPU for --offscreen: {e}"))?;
    let adapter = device.capabilities.adapter_name.clone();
    crate::init_workers(config);
    let mut app = App::new();
    crate::set_executor(&mut app, config);
    app.insert_resource(AudioSettings {
        headless: true,
        ..AudioSettings::default()
    });
    app.insert_resource(device);
    app.add_plugins((
        MinimalPlugins,
        regia_app::ResidencyPlugin::default(),
        regia_render::RenderPlugin { headless: true },
    ));
    crate::add_input_messages(&mut app);
    add_engine_plugins(&mut app, config)?;
    add_view(&mut app);
    app.add_plugins(ArmyPlugin {
        config: config.clone(),
        draw: true,
    });
    app.add_systems(Render, draw_offscreen.after(regia_render::render_texture_views));
    enable_fixed_step(&mut app, 60.0);
    app.finish_plugins();

    let mut recorder = Recorder::default();
    let mut gpu = GpuSample::default();
    let mut uploads = UploadCounter::default();
    // Contract windows: in a drawn run a window's `tick_ms` holds whole-frame times.
    let mut windows = config.contract.then(crate::contract::ContractRecorder::default);
    let window = crate::contract::ContractRecorder::window_len(config.ticks);
    // In a drawn run a churn row's `time_ms` is the whole frame.
    let mut churn = crate::ChurnRun::new(&app, config);
    for frame in 0..config.warmup + config.ticks {
        if frame == config.warmup {
            recorder.discard_pending();
        }
        let started = Instant::now();
        app.update();
        let time = started.elapsed();
        if let Some(churn) = &mut churn {
            churn.after_tick(app.world_mut(), time, frame >= config.warmup);
        }
        regia::frame_profiler().end_frame();
        crate::drain_audio(app.world_mut());
        let sample = app
            .world_mut()
            .get_resource::<RuntimeRenderer>()
            .and_then(|runtime| gpu.take(runtime));
        let counted = uploads.take(app.world());
        if frame >= config.warmup {
            recorder.record_frame(time, true);
            if let Some(ms) = sample {
                recorder.record_gpu(ms);
            }
            uploads.steady += counted;
            if let Some(windows) = &mut windows {
                crate::record_tick(app.world_mut(), windows, time.as_secs_f32() * 1000.0);
                let measured = frame + 1 - config.warmup;
                if measured.is_multiple_of(window) || measured == config.ticks {
                    crate::end_window(app.world_mut(), windows, frame + 1);
                }
            }
        }
    }
    if let Some(path) = &config.png {
        write_last_frame(&mut app, config.size, path)?;
    }
    let mut outcome = Outcome::collect(&mut app, recorder, Some(adapter));
    outcome.steady_mesh_uploads = Some(uploads.steady);
    outcome.contract = windows;
    outcome.churn = churn.map(|c| c.recorder);
    Ok(outcome)
}

/// Counts the renderer's mesh uploads per frame.
#[derive(Debug, Default)]
struct UploadCounter {
    last: Option<u64>,
    /// Mesh uploads in the measured frames.
    steady: u64,
}

impl UploadCounter {
    /// Mesh uploads since the last call.
    fn take(&mut self, world: &World) -> u64 {
        let Some(now) = world
            .get_resource::<RuntimeRenderer>()
            .map(|runtime| runtime.0.cache_stats().mesh_uploads)
        else {
            return 0;
        };
        let since = self.last.map_or(0, |last| now.saturating_sub(last));
        self.last = Some(now);
        since
    }
}

/// Writes the offscreen target, which still holds the last frame, to a PNG file.
fn write_last_frame(
    app: &mut App,
    (width, height): (u32, u32),
    path: &std::path::Path,
) -> Result<(), String> {
    let device = app.world().resource::<RenderDevice>().clone();
    let mut runtime = app.world_mut().resource_mut::<RuntimeRenderer>();
    let target = runtime.0.offscreen_target(&device, width, height, true);
    let pixels = regia_render::read_rgba8(&device.device, &device.queue, &target.texture, width, height)
        .map_err(|e| format!("frame readback: {e}"))?;
    let failed = |e: String| format!("{}: {e}", path.display());
    let file = std::fs::File::create(path).map_err(|e| failed(e.to_string()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| failed(e.to_string()))?;
    writer
        .write_image_data(&pixels)
        .map_err(|e| failed(e.to_string()))?;
    writer.finish().map_err(|e| failed(e.to_string()))
}

fn draw_offscreen(
    config: Res<crate::scene::ArmyConfigRes>,
    device: Res<RenderDevice>,
    extracted: Res<ExtractedFrame>,
    mut runtime: ResMut<RuntimeRenderer>,
    warm: Option<Res<regia_render::GameFrameWarm>>,
) {
    if !extracted.is_renderable()
        || warm
            .as_deref()
            .is_some_and(regia_render::GameFrameWarm::holds_scene)
    {
        return;
    }
    runtime.0.set_gpu_timing(&device, true);
    let (width, height) = config.0.size;
    let target = runtime.0.offscreen_target(&device, width, height, true);
    let target = FrameTarget::full(&target.view, wgpu::TextureFormat::Rgba8UnormSrgb, width, height);
    if let Err(error) = regia_render::render_extracted_into(&mut runtime.0, &device, &extracted, target) {
        tracing::error!("offscreen frame: {error}");
    }
}

/// The windowed run's clock: when the last frame ended.
#[derive(Resource, Default)]
struct WindowedClock {
    frame: usize,
    last: Option<Instant>,
    gpu: GpuSample,
    /// Time the last frame spent mixing sound on the offline backend, taken out of the next
    /// frame's interval.
    mix: std::time::Duration,
    /// The contract windows, in a contract run. A window's `tick_ms` holds whole-frame times.
    windows: Option<crate::contract::ContractRecorder>,
}

/// Runs the full frame in a window, without vsync unless the config asks for it. A frame's time is the interval between the ends
/// of two frames. The summary goes to `report` on the last frame; the app then exits.
///
/// # Errors
/// A scene that failed to build, or an app that ended with an error.
pub fn run_windowed(
    config: &ArmyConfig,
    report: fn(&ArmyConfig, &Outcome) -> Result<(), String>,
) -> Result<(), String> {
    let mut failed = None;
    crate::init_workers(config);
    let exit = regia::run_with(
        ArmyPlugin {
            config: config.clone(),
            draw: true,
        },
        |app| {
            crate::set_executor(app, config);
            app.insert_resource(WindowSettings {
                window: Window {
                    title: "army_bench".into(),
                    logical_size: (f64::from(config.size.0), f64::from(config.size.1)),
                    present_mode: present_mode(config),
                    // A tiling window manager resizes a resizable window, which changes the
                    // pixel count under measurement.
                    resizable: false,
                    ..Window::default()
                },
            });
            if let Err(error) = add_engine_plugins(app, config) {
                failed = Some(error);
            }
            add_view(app);
            app.insert_resource(WindowedClock {
                windows: config.contract.then(crate::contract::ContractRecorder::default),
                ..WindowedClock::default()
            })
            .insert_resource(Recorder::default())
            .add_systems(Last, move |world: &mut World| windowed_frame(world, report));
            enable_fixed_step(app, 60.0);
        },
    );
    if let Some(error) = failed {
        return Err(error);
    }
    match exit {
        AppExit::Success => Ok(()),
        AppExit::Error(code) => Err(format!("the app ended with code {code}")),
    }
}

/// The window's present mode for this run.
fn present_mode(config: &ArmyConfig) -> PresentMode {
    if config.vsync {
        PresentMode::Vsync
    } else {
        PresentMode::Immediate
    }
}

fn windowed_frame(world: &mut World, report: fn(&ArmyConfig, &Outcome) -> Result<(), String>) {
    let config = world.resource::<crate::scene::ArmyConfigRes>().0.clone();
    if let (Some(device), true) = (world.get_resource::<RenderDevice>().cloned(), config.ticks > 0)
        && let Some(mut runtime) = world.get_resource_mut::<RuntimeRenderer>()
    {
        runtime.0.set_gpu_timing(&device, true);
    }
    let now = Instant::now();
    let mut clock = world.resource_mut::<WindowedClock>();
    let mix = std::mem::take(&mut clock.mix);
    let time = clock
        .last
        .replace(now)
        .map(|last| (now - last).saturating_sub(mix));
    let frame = clock.frame;
    clock.frame += 1;
    // Without an output device the audio plugin falls back to the offline backend, which mixes
    // only when asked; unmixed voices never end and later sounds hit the voice limit.
    if world
        .get_resource::<regia_audio::Audio>()
        .is_some_and(regia_audio::Audio::is_headless)
    {
        let started = Instant::now();
        crate::drain_audio(world);
        world.resource_mut::<WindowedClock>().mix = started.elapsed();
    }
    let sample = world.resource_scope(|world, mut clock: Mut<WindowedClock>| {
        world
            .get_resource::<RuntimeRenderer>()
            .and_then(|runtime| clock.gpu.take(runtime))
    });
    // The system times have one reader per process: the telemetry plugin, or this recorder when
    // `REGIA_TELEMETRY=off` leaves the plugin out.
    let systems = !world.contains_resource::<regia::telemetry::Telemetry>();
    if frame < config.warmup {
        // What the warm-up's systems ran up stays out of the first measured frame.
        if systems && frame + 1 == config.warmup {
            world.resource_mut::<Recorder>().discard_pending();
        }
        return;
    }
    if let Some(time) = time {
        let mut recorder = world.resource_mut::<Recorder>();
        recorder.record_frame(time, systems);
        if let Some(ms) = sample {
            recorder.record_gpu(ms);
        }
        let measured = recorder.frames();
        let mut windows = world.resource_mut::<WindowedClock>().windows.take();
        if let Some(windows) = &mut windows {
            crate::record_tick(world, windows, time.as_secs_f32() * 1000.0);
            let window = crate::contract::ContractRecorder::window_len(config.ticks);
            if measured.is_multiple_of(window) || measured == config.ticks {
                crate::end_window(world, windows, frame + 1);
            }
        }
        world.resource_mut::<WindowedClock>().windows = windows;
    }
    if world.resource::<Recorder>().frames() == config.ticks {
        let recorder = std::mem::take(&mut *world.resource_mut::<Recorder>());
        let adapter = world
            .get_resource::<RenderDevice>()
            .map(|device| device.capabilities.adapter_name.clone());
        let mut outcome = Outcome::from_world(world, recorder, adapter);
        outcome.contract = world.resource_mut::<WindowedClock>().windows.take();
        let exit = match report(&config, &outcome) {
            Ok(()) => AppExit::Success,
            Err(error) => {
                tracing::error!("{error}");
                AppExit::Error(std::num::NonZeroU8::MIN)
            }
        };
        world.write_message(exit);
    }
}
