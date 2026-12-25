// SPDX-License-Identifier: MPL-2.0
//! The froxel fog's history filter (ADR-16236): how long a moving light trails through the fog,
//! how much the fog shimmers while the camera pans, and that a held view stays put.
//!
//! Each case renders the same frames twice: once with the fog history (the renderer as a game
//! runs it) and once with a camera cut before every frame (no history, the frame's own fog). The
//! cut frames are the target: with the camera and lights held, the history converges on them.
//!
//! - Trail: a point lamp crosses the fog at 0.4 m per frame, then stops. After it stops, the
//!   residual `sum|out - target| / sum(target)` measures the in-scatter the history still holds
//!   where the lamp was.
//! - Shimmer: the camera yaws about 1.5 px per frame past two still lamps. The flicker is the
//!   motion part of the error, `mean|(out_k - out_k-1) - (target_k - target_k-1)| / mean(target_k)`
//!   (the change between frames that the target does not also make).
//! - Still: a held view and held lamps; the history must not add noise of its own.
//!
//! The scene is an interior fog box at night (no sun, no sky), so only the lamps light the air.

use regia_render::{
    DirectionalLightUniform, FogIntegrateStep, FogLight, FogVolume, FrameQuality, FrameRenderer, FroxelGrid,
    InteriorVolume, LabMaterial, LabMesh, LabScene, LabVertex, OutdoorParams, PostSettings, RenderDevice,
    RenderProfile, RenderProfilePreset, VolumetricFogSettings, filter_fog_history, render_fog_integrate_step,
    sample_froxel_history, soften_froxel,
};

const W: u32 = 128;
const H: u32 = 72;
/// Exposure for a few tens of cd/m² of lit haze.
const EV: f32 = 8.0;
/// Candela of each test lamp.
const LAMP_CD: f32 = 40_000.0;
/// Lamp radius (m).
const LAMP_RADIUS: f32 = 10.0;
const EYE: [f32; 3] = [0.0, 2.0, 8.0];

fn quad(corners: [[f32; 3]; 4], normal: [f32; 3]) -> LabMesh {
    LabMesh {
        vertices: corners
            .iter()
            .zip([[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]])
            .map(|(p, uv)| LabVertex::from_pos_normal_uv(*p, normal, uv))
            .collect(),
        indices: vec![0, 1, 2, 0, 2, 3],
        material: 0,
        ..LabMesh::unskinned()
    }
}

/// Night: no sun, no sky, a dark wall 30 m ahead. `yaw` turns the view left of −Z (radians).
fn scene(yaw: f32) -> LabScene {
    LabScene {
        width: W,
        height: H,
        eye: EYE,
        target: [EYE[0] - 8.0 * yaw.sin(), EYE[1], EYE[2] - 8.0 * yaw.cos()],
        fov_y: 0.9,
        near: 0.1,
        far: 200.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: EV,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.05, 0.05, 0.05, 1.0],
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        meshes: vec![quad(
            [
                [-80.0, -20.0, -30.0],
                [80.0, -20.0, -30.0],
                [80.0, 40.0, -30.0],
                [-80.0, 40.0, -30.0],
            ],
            [0.0, 0.0, 1.0],
        )],
    }
}

fn quality() -> FrameQuality {
    let mut quality =
        FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    assert!(quality.volumetric_fog, "Desktop High marches the froxel fog");
    quality.taau = false;
    quality.physical_atmosphere = false;
    quality
}

fn outdoor(lamps: &[[f32; 3]]) -> OutdoorParams {
    OutdoorParams {
        fog: VolumetricFogSettings {
            density: 0.0,
            anisotropy: 0.0,
            planet_medium: false,
            ..VolumetricFogSettings::default()
        },
        volumes: vec![FogVolume::Box {
            center: [0.0, 2.0, 0.0],
            extents: [14.0, 6.0, 14.0],
            density: 0.05,
        }],
        lights: lamps
            .iter()
            .map(|&p| FogLight::point(p, [1.0; 3], LAMP_CD, LAMP_RADIUS))
            .collect(),
        interiors: vec![InteriorVolume::with_floor([0.0, 2.0, 0.0], [15.0, 7.0, 15.0])],
        ..OutdoorParams::default()
    }
}

fn post() -> PostSettings {
    PostSettings {
        auto_exposure: false,
        exposure_ev: EV,
        bloom: false,
        ..PostSettings::golden_deterministic()
    }
}

fn luma(pixels: &[u8]) -> Vec<f32> {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| 0.2126 * f32::from(p[0]) + 0.7152 * f32::from(p[1]) + 0.0722 * f32::from(p[2]))
        .collect()
}

/// The renderer with history (`cut` false) or with a camera cut before every frame (the target).
struct Run {
    renderer: FrameRenderer,
    cut: bool,
}

impl Run {
    fn new(cut: bool) -> Self {
        let mut renderer = FrameRenderer::new();
        renderer.set_ddgi_enabled(Some(false));
        renderer.set_camera_cut_detection(None);
        Self { renderer, cut }
    }

    fn frame(&mut self, device: &RenderDevice, yaw: f32, lamps: &[[f32; 3]]) -> Vec<f32> {
        let lab = scene(yaw);
        let post = post();
        let mut frame = lab.as_frame_scene_with_quality(quality());
        frame.post = Some(&post);
        self.renderer.set_outdoor(outdoor(lamps));
        if self.cut {
            self.renderer.camera_cut();
        }
        let image = self
            .renderer
            .render_offscreen(device, &frame)
            .unwrap_or_else(|err| panic!("fog frame: {err}"));
        luma(&image.pixels)
    }
}

/// Renders `poses` (yaw, lamps) with and without history: (out, target) luma per frame.
fn render_both(device: &RenderDevice, poses: &[(f32, Vec<[f32; 3]>)]) -> (Vec<Vec<f32>>, Vec<Vec<f32>>) {
    let mut out = Run::new(false);
    let mut target = Run::new(true);
    let mut outs = Vec::with_capacity(poses.len());
    let mut targets = Vec::with_capacity(poses.len());
    for (yaw, lamps) in poses {
        outs.push(out.frame(device, *yaw, lamps));
        targets.push(target.frame(device, *yaw, lamps));
    }
    (outs, targets)
}

/// `sum|out - target| / sum(target)`.
fn residual(out: &[f32], target: &[f32]) -> f32 {
    let diff: f32 = out.iter().zip(target).map(|(o, t)| (o - t).abs()).sum();
    let total: f32 = target.iter().sum();
    diff / total.max(1e-6)
}

/// The motion part of the error between consecutive frames (see the module docs).
fn flicker(out: &[Vec<f32>], target: &[Vec<f32>]) -> f32 {
    let mut scores = Vec::new();
    for k in 1..out.len() {
        let mut change = 0.0;
        for i in 0..out[k].len() {
            change += ((out[k][i] - out[k - 1][i]) - (target[k][i] - target[k - 1][i])).abs();
        }
        let mean_target: f32 = target[k].iter().sum::<f32>() / target[k].len() as f32;
        scores.push(change / out[k].len() as f32 / mean_target.max(1e-6));
    }
    scores.iter().sum::<f32>() / scores.len().max(1) as f32
}

/// Serialises device creation and teardown across this binary's test threads: concurrent
/// Vulkan device churn can live-lock the NVIDIA driver (ADR-1438).
static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> RenderDevice {
    match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU: {err}"),
    }
}

/// Frames the lamp moves before it stops.
const MOVE_FRAMES: usize = 30;
/// Frames held after the lamp stops.
const HOLD_FRAMES: usize = 20;
/// A residual under this counts as settled.
const SETTLED: f32 = 0.02;

/// Trail: (mean residual while the lamp moves, residual N = 1..=HOLD_FRAMES frames after it stops,
/// frames until settled).
fn measure_trail(device: &RenderDevice) -> (f32, Vec<f32>, usize) {
    let mut poses = Vec::new();
    // Warm-up with the lamp still at the start, so the history begins converged.
    for _ in 0..8 {
        poses.push((0.0, vec![[-6.0, 2.0, 0.0]]));
    }
    for k in 1..=MOVE_FRAMES {
        poses.push((0.0, vec![[-6.0 + 0.4 * k as f32, 2.0, 0.0]]));
    }
    let stop = poses.last().map(|p| p.1.clone()).unwrap_or_default();
    for _ in 0..HOLD_FRAMES {
        poses.push((0.0, stop.clone()));
    }
    let (out, target) = render_both(device, &poses);
    let moving: Vec<f32> = (8..8 + MOVE_FRAMES)
        .map(|k| residual(&out[k], &target[k]))
        .collect();
    let lag = moving.iter().sum::<f32>() / moving.len() as f32;
    let after: Vec<f32> = (8 + MOVE_FRAMES..poses.len())
        .map(|k| residual(&out[k], &target[k]))
        .collect();
    let settle = after
        .iter()
        .position(|&r| r < SETTLED)
        .map_or(HOLD_FRAMES + 1, |n| n + 1);
    (lag, after, settle)
}

/// Shimmer: (flicker while panning, still-scene residual).
fn measure_shimmer(device: &RenderDevice) -> (f32, f32) {
    let lamps = vec![[-1.5, 2.5, 1.0], [2.0, 1.5, -4.0]];
    // About 1.5 px per frame: 128 px across a 1.42 rad horizontal field.
    let step = 1.5 * 1.42 / W as f32;
    let mut poses = Vec::new();
    for _ in 0..12 {
        poses.push((-0.15, lamps.clone()));
    }
    for k in 1..=24 {
        poses.push((-0.15 + step * k as f32, lamps.clone()));
    }
    let (out, target) = render_both(device, &poses);
    let pan = flicker(&out[12..], &target[12..]);
    // The held frames before the pan: the history has converged on the target.
    let still = (6..12).map(|k| residual(&out[k], &target[k])).sum::<f32>() / 6.0;
    (pan, still)
}

/// Measured on lavapipe. Before ADR-16236 (nearest history texel, fixed 0.85 blend, no clamp, no
/// rejection) the moving lamp left a mean residual of 0.257, and one frame after it stopped 0.50 of
/// the target's in-scatter was stale; the residual stayed above 0.02 for all 20 held frames. With
/// the filter: 0.071 while moving, 0.071 one frame after the stop, settled in 9 frames. The bounds
/// sit between the two.
#[test]
fn a_moving_lamp_does_not_trail_through_the_fog() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (lag, after, settle) = measure_trail(&device);
    eprintln!("fog_history_filter trail: lag {lag:.4} settle {settle} frames after-stop {after:?}");
    assert!(
        settle <= 12,
        "the fog holds a stopped lamp's old light {settle} frames (residual after stop {after:?})"
    );
    let first = after.first().copied().unwrap_or(f32::INFINITY);
    assert!(
        first <= 0.15,
        "one frame after the lamp stops the fog still holds {first:.4} of its old light"
    );
    assert!(lag <= 0.10, "the fog lags a moving lamp: mean residual {lag:.4}");
}

/// Front-to-back integral of one froxel column, as `fs_integrate` takes it: the CPU side of the
/// agreement test.
fn integrate_grid(step: &FogIntegrateStep) -> Vec<[f32; 4]> {
    let [gx, gy, gz] = step.size;
    let mut raw = vec![[0.0; 4]; step.scatter.len()];
    for y in 0..gy {
        for x in 0..gx {
            let mut lit = [0.0f32; 3];
            let mut transmit = 1.0f32;
            for s in 0..gz {
                let at = (x + y * gx + s * gx * gy) as usize;
                let texel = step.scatter[at];
                let len = step.slice_lengths[s as usize];
                let optical = texel[3] * len;
                let step_t = (-optical).exp();
                let integ = if optical < 1.0e-4 {
                    len
                } else {
                    (1.0 - step_t) / texel[3].max(1.0e-20)
                };
                for c in 0..3 {
                    lit[c] += texel[c] * integ * transmit;
                }
                transmit *= step_t;
                raw[at] = [lit[0], lit[1], lit[2], transmit];
            }
        }
    }
    raw
}

/// A small deterministic hash in 0..1.
fn hash01(i: u32, salt: u32) -> f32 {
    let mut h = i.wrapping_mul(0x9e37_79b9) ^ salt.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    (h & 0xffff) as f32 / 65535.0
}

/// The GPU pass and the CPU mirror (`soften_froxel`, `sample_froxel_history`,
/// `filter_fog_history`) agree froxel by froxel, still and moving, on a noisy scatter grid and a
/// history that is close to this frame in one half and far from it (stale light) in the other.
#[test]
fn the_gpu_history_filter_matches_the_cpu_mirror() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    // The froxel grid is 40 x 24 x 16.
    let (gx, gy, gz) = (40u32, 24u32, 16u32);
    let cells = (gx * gy * gz) as usize;
    let scatter: Vec<[f32; 4]> = (0..cells as u32)
        .map(|i| {
            let lit = 0.2 + 0.8 * hash01(i, 1);
            [lit, lit * 0.9, lit * 0.8, 0.002 + 0.05 * hash01(i, 2)]
        })
        .collect();
    // First pass without history: the softened current, which the history then perturbs.
    let probe = render_fog_integrate_step(&device, &scatter, &vec![[0.0; 4]; cells], 0.0, false)
        .unwrap_or_else(|err| panic!("integrate step: {err}"));
    let raw = integrate_grid(&probe);
    let grid = FroxelGrid {
        size: probe.size,
        cells: &raw,
    };
    let history: Vec<[f32; 4]> = (0..cells)
        .map(|i| {
            let x = i as u32 % gx;
            let s = i as u32 / (gx * gy);
            let y = (i as u32 / gx) % gy;
            let v = soften_froxel(&grid, x as i32, y as i32, s as i32).value;
            // Left half: within a few percent. Right half: twice as bright (a light that left).
            let scale = if x < gx / 2 {
                1.0 + 0.04 * (hash01(i as u32, 3) - 0.5)
            } else {
                2.0
            };
            [v[0] * scale, v[1] * scale, v[2] * scale, v[3]]
        })
        .collect();
    for (weight, moving) in [(0.85, false), (0.85, true), (0.6, true)] {
        let step = render_fog_integrate_step(&device, &scatter, &history, weight, moving)
            .unwrap_or_else(|err| panic!("integrate step: {err}"));
        let in_view = step.history_in_view.iter().filter(|&&v| v).count();
        assert!(
            in_view > cells * 9 / 10,
            "only {in_view} of {cells} froxels read their history"
        );
        let raw = integrate_grid(&step);
        let grid = FroxelGrid {
            size: step.size,
            cells: &raw,
        };
        let past = FroxelGrid {
            size: step.size,
            cells: &step.history,
        };
        let mut worst = 0.0f32;
        let mut worst_at = (0, 0, 0);
        let mut rejected = 0usize;
        for s in 0..gz {
            for y in 0..gy {
                for x in 0..gx {
                    let at = (x + y * gx + s * gx * gy) as usize;
                    let current = soften_froxel(&grid, x as i32, y as i32, s as i32);
                    let uvw = [
                        (x as f32 + 0.5) / gx as f32,
                        (y as f32 + 0.5) / gy as f32,
                        (s as f32 + 0.5) / gz as f32,
                    ];
                    let old = sample_froxel_history(&past, uvw);
                    let valid = step.history_in_view[at];
                    let want = filter_fog_history(&current, old, weight, valid, moving);
                    let plain = filter_fog_history(&current, old, weight, valid, false);
                    if (want[0] - plain[0]).abs() > 1.0e-3 * plain[0].abs().max(1.0) {
                        rejected += 1;
                    }
                    for (got, want) in step.output[at].iter().zip(want) {
                        let err = (got - want).abs() / want.abs().max(1.0);
                        if err > worst {
                            worst = err;
                            worst_at = (x, y, s);
                        }
                    }
                }
            }
        }
        eprintln!(
            "fog_history_filter agreement: weight {weight} moving {moving}: worst relative error \
             {worst:.5} at {worst_at:?}, {rejected} froxels rejected"
        );
        // Half-float output (11-bit mantissa) plus GPU exp/pow rounding.
        assert!(
            worst <= 4.0e-3,
            "GPU and CPU history filters differ by {worst:.5} at {worst_at:?} (weight {weight}, moving {moving})"
        );
        if moving {
            assert!(
                rejected > cells / 4,
                "the z-score rejected only {rejected} of {cells} froxels where half the history is stale"
            );
        }
    }
}

/// Measured on lavapipe. Before ADR-16236 the pan flickered 0.0034; with the filter 0.0011. A held
/// view's residual was 0.00000 before and 0.00001 with the filter (the tent softens the cut frames
/// the same way). The pan bound sits between the two.
#[test]
fn a_panning_camera_does_not_make_the_fog_shimmer() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let (pan, still) = measure_shimmer(&device);
    eprintln!("fog_history_filter shimmer: pan flicker {pan:.5} still residual {still:.5}");
    assert!(
        pan <= 0.002,
        "the fog shimmers while the camera pans: flicker {pan:.5}"
    );
    assert!(
        still <= 0.001,
        "a held view adds noise of its own: residual {still:.5}"
    );
}
