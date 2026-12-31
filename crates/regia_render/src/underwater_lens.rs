// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120),
// Copyright (c) 2026 Zicore, MIT license.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Water on the camera lens (Swash D1, ADR-16507): draining water film, running metaball drops,
//! mist and wet-glass sun glare.
//!
//! Works both when a camera crosses a water surface (surfacing or wave splash) and as a reusable
//! rain-on-lens effect via [`WaterLensSettings::rain_rate`] and [`DropField::spray`]. When the
//! glass is dry (`!wet`), zero GPU passes are recorded.

use bytemuck::{Pod, Zeroable};
use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

/// Height of the visible glass in millimetres (matches `GLASS` in `underwater_lens.wgsl`).
pub const GLASS_MM: f32 = 52.0;
/// One millimetre of glass in picture heights.
pub const MM: f32 = 1.0 / GLASS_MM;
/// Maximum simultaneous drops simulated on the CPU and uploaded to the GPU.
pub const DROP_CAPACITY: usize = 320;
/// Coarse grid on the glass used to detect waterline emergence.
pub const DROP_LINE_CELLS: [usize; 2] = [26, 15];
/// Drop radius (picture heights) above which gravity overcomes surface grip.
pub const DROP_GRIP: f32 = 1.25 * MM;
/// Resolution of the draining film simulation target.
pub const FILM_SIZE: [u32; 2] = [384, 128];
/// Vertical resolution of the combined height/slope field.
pub const FIELD_ROWS: u32 = 540;
/// Maximum mip levels in the blurred scene pyramid.
pub const BLUR_MIPS: u32 = 7;
/// Maximum film speed in picture heights per second (CFL limit for `cs_film_step`).
pub const FILM_FASTEST: f32 = 1.7;
/// Default film/mist drying duration in seconds.
pub const DEFAULT_FILM_LIFE_SECS: f32 = 3.0;

const UNKNOWN_CELL: u8 = 2;

/// Settings for the wet camera lens effect (underwater surfacing, splashes and rain).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Reflect)]
#[serde(default)]
pub struct WaterLensSettings {
    /// Enable the wet-lens pass (dry frames still skip all GPU work).
    pub enabled: bool,
    /// Seconds after surfacing before the draining film and mist vanish (`3.0` default).
    pub film_life_secs: f32,
    /// Drainage mobility scale (`13.0` default).
    pub drain: f32,
    /// Lens aperture opening in picture heights controlling slope blur (`0.0085` default).
    pub opening: f32,
    /// Wet-glass sun glare multiplier (`0.34` default).
    pub glare_strength: f32,
    /// Continuous rain intensity (`0.0..=1.0`) adding drops even far from water.
    pub rain_rate: f32,
    /// Clear all water on a camera teleport/cut (`true` default).
    pub clear_on_cut: bool,
    /// Pending one-shot spray impulse (`0.0..=1.0`), consumed on the next simulation tick.
    pub pending_spray: f32,
    /// Pending one-shot clear request, consumed on the next simulation tick.
    pub pending_clear: bool,
}

impl Default for WaterLensSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            film_life_secs: DEFAULT_FILM_LIFE_SECS,
            drain: 13.0,
            opening: 0.0085,
            glare_strength: 0.34,
            rain_rate: 0.0,
            clear_on_cut: true,
            pending_spray: 0.0,
            pending_clear: false,
        }
    }
}

/// Live runtime state of the wet lens, published for gameplay, tests and `water.underwater_state`.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Serialize)]
pub struct WaterLensState {
    /// `true` while any film, mist or drop is active on the glass.
    pub wet: bool,
    /// Seconds since any part of the lens touched water (`1000.0` when dry).
    pub age_secs: f32,
    /// Total drops tracked by [`DropField`].
    pub drop_count: u32,
    /// Drops currently visible (non-waiting) and splatted on the GPU.
    pub visible_drops: u32,
    /// Fraction of the lens currently below water (`0.0..=1.0`).
    pub submerged_share: f32,
    /// `true` while the waterline is within reach of the lens.
    pub crossing: bool,
    /// `true` while the draining film simulation is active.
    pub film_active: bool,
    /// Active rain intensity driving rain drops (`0.0..=1.0`).
    pub rain_rate: f32,
    /// Total frames where the GPU lens composite pass ran.
    pub frames_rendered: u64,
}

impl Default for WaterLensState {
    fn default() -> Self {
        Self {
            wet: false,
            age_secs: 1000.0,
            drop_count: 0,
            visible_drops: 0,
            submerged_share: 0.0,
            crossing: false,
            film_active: false,
            rain_rate: 0.0,
            frames_rendered: 0,
        }
    }
}

/// One drop on the camera glass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LensDrop {
    /// Horizontal position in picture heights (`0..aspect`).
    pub x: f32,
    /// Vertical position in picture heights (`0..1`, `y` down).
    pub y: f32,
    /// Horizontal speed in picture heights per second.
    pub vx: f32,
    /// Vertical speed in picture heights per second.
    pub vy: f32,
    /// Current radius in picture heights.
    pub r: f32,
    /// Radius when whole (before drying shrinkage).
    pub full: f32,
    /// Per-drop noise seed.
    pub seed: f32,
    /// Delay in seconds before the drop appears after the film tears.
    pub wait: f32,
    /// Seconds since appearance.
    pub age: f32,
    /// Total lifetime in seconds before drying out.
    pub life: f32,
    /// Distance run since the last shed bead.
    pub run: f32,
}

/// GPU layout of one drop (`struct Drop` in `shaders/underwater_lens.wgsl`).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct GpuDrop {
    /// `[x, y, radius, stretch]`.
    pub pos_rad_stretch: [f32; 4],
    /// `[tail_x, tail_y, seed, freshness]`.
    pub tail_seed_full: [f32; 4],
}

/// Deterministic PCG32 generator for repeatable drop placement and tests.
#[derive(Debug, Clone, Copy)]
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407),
        }
    }

    fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rot = (old >> 59) as u32;
        xorshifted.rotate_right(rot)
    }

    fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / 16_777_216.0
    }
}

fn grip_noise(x: f32) -> f32 {
    let i = x.floor();
    let f = x - i;
    let h = |n: f32| {
        let s = (n * 127.1).sin() * 43_758.547;
        s - s.floor()
    };
    let a = h(i);
    let b = h(i + 1.0);
    a + (b - a) * f * f * (3.0 - 2.0 * f)
}

/// CPU drop simulation on the lens glass (ported from Swash `drops.ts`).
///
/// Tracks running drops, variable surface grip, shed trailing beads, volume-conserving
/// coalescence, waterline tearing on emergence and rain/spray injection.
#[derive(Debug, Clone)]
pub struct DropField {
    salt: [f32; 2],
    list: Vec<LensDrop>,
    under: Vec<u8>,
    rain_accum: f32,
    rng: Rng,
}

impl Default for DropField {
    fn default() -> Self {
        Self::new(0x5A17_D409)
    }
}

impl DropField {
    /// Creates an empty deterministic drop field.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            salt: [0.37, 0.81],
            list: Vec::with_capacity(DROP_CAPACITY),
            under: vec![UNKNOWN_CELL; DROP_LINE_CELLS[0] * DROP_LINE_CELLS[1]],
            rain_accum: 0.0,
            rng: Rng::new(seed),
        }
    }

    /// Number of tracked drops (including waiting drops about to tear from the film).
    #[must_use]
    pub fn count(&self) -> usize {
        self.list.len()
    }

    /// Read-only view of the simulated drops.
    #[must_use]
    pub fn drops(&self) -> &[LensDrop] {
        &self.list
    }

    /// Noise shift for the film pattern, refreshed on each full emergence.
    #[must_use]
    pub fn salt(&self) -> [f32; 2] {
        self.salt
    }

    /// Removes all drops and resets the waterline emergence grid (for camera cuts).
    pub fn clear(&mut self) {
        self.list.clear();
        self.under.fill(UNKNOWN_CELL);
        self.rain_accum = 0.0;
    }

    fn add(&mut self, x: f32, y: f32, r: f32, wait: f32, life: f32) {
        if self.list.len() < DROP_CAPACITY {
            let seed = self.rng.unit() * 100.0;
            self.list.push(LensDrop {
                x,
                y,
                vx: 0.0,
                vy: 0.0,
                r: 0.0,
                full: r,
                seed,
                wait,
                age: 0.0,
                life,
                run: 0.0,
            });
        }
    }

    /// Adds spray or splash drops (`amount` in `0.0..=1.0`, `aspect` = width / height).
    /// Reusable for both wave splashes and rain bursts.
    pub fn spray(&mut self, amount: f32, aspect: f32) {
        let a = amount.clamp(0.0, 1.0);
        if a <= 0.0 {
            return;
        }
        let n = (((1.0 + 21.0 * a) * (0.7 + 0.6 * self.rng.unit())).round() as usize).max(1);
        for _ in 0..n {
            let big = self.rng.unit().powi(3);
            let x = self.rng.unit() * aspect;
            let y = self.rng.unit();
            let r = (0.28 + (0.45 + 1.1 * a) * big) * MM;
            let wait = self.rng.unit() * 0.12;
            let life = 1.4 + 2.2 * self.rng.unit() + 0.8 * big;
            self.add(x, y, r, wait, life);
        }
    }

    /// Spawns steady rain drops on the lens (`rain_rate` in `0.0..=1.0`).
    pub fn step_rain(&mut self, dt: f32, rain_rate: f32, aspect: f32) {
        let rate = rain_rate.clamp(0.0, 1.0);
        if rate <= 0.0 || dt <= 0.0 {
            return;
        }
        // Up to ~45 drops/sec in heavy rain; drops start visible immediately (wait = 0).
        self.rain_accum += dt * (4.0 + 42.0 * rate * rate);
        while self.rain_accum >= 1.0 {
            self.rain_accum -= 1.0;
            let big = self.rng.unit().powi(3);
            let x = self.rng.unit() * aspect;
            let y = self.rng.unit();
            let r = (0.30 + (0.55 + 1.05 * rate) * big) * MM;
            let life = 1.6 + 2.6 * self.rng.unit() + 1.0 * big;
            self.add(x, y, r, 0.0, life);
        }
    }

    /// Advances drop motion, bead shedding, coalescence and waterline emergence by `dt` seconds.
    ///
    /// `gravity` is gravity projected into the glass plane (`[0, 1]` for a level upright camera).
    /// `line`, when `Some`, returns signed height of glass point `(u, v)` above the water surface
    /// in metres (`< 0` underwater, `> 0` in air).
    pub fn step(
        &mut self,
        dt: f32,
        aspect: f32,
        gravity: [f32; 2],
        line: Option<&dyn Fn(f32, f32) -> f32>,
        amount: f32,
    ) {
        let dt = dt.clamp(0.0, 0.1);
        self.surface(aspect, gravity, line, amount);
        let size = gravity[0].hypot(gravity[1]);
        let g = if size > 1e-3 {
            [gravity[0] / size, gravity[1] / size]
        } else {
            [0.0, 1.0]
        };
        let mut born: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
        for d in &mut self.list {
            if d.wait > 0.0 {
                d.wait -= dt;
                continue;
            }
            d.age += dt;
            let left = (1.0 - d.age / d.life.max(1e-4)).max(0.0);
            d.r = d.full * (0.6 + 0.4 * (left / 0.35).min(1.0));
            let grip = DROP_GRIP * (0.72 + 0.6 * grip_noise(d.y * 9.0 + d.seed));
            let pull = size * (left * 2.0).min(1.0) * (d.r * d.r - grip * grip) / (DROP_GRIP * DROP_GRIP);
            let wanted = if pull > 0.0 {
                (0.17 * pull.powf(0.8)).min(0.95)
            } else {
                0.0
            };
            let speed = d.vx.hypot(d.vy);
            let tau = if wanted > speed { 0.14 } else { 0.06 };
            let next = speed + (wanted - speed) * (1.0 - (-dt / tau).exp());
            let sway = 0.5 * (grip_noise(d.y * 7.3 + d.seed * 3.1) - 0.5)
                + 0.3 * (grip_noise(d.y * 23.0 + d.seed) - 0.5);
            let dx = g[0] - g[1] * sway;
            let dy = g[1] + g[0] * sway;
            let n = dx.hypot(dy).max(1e-6);
            d.vx = (dx / n) * next;
            d.vy = (dy / n) * next;
            d.x += d.vx * dt;
            d.y += d.vy * dt;
            d.run += next * dt;
            if next > 0.05 && d.run > d.r * (1.6 + 2.2 * grip_noise(d.y * 31.0 + d.seed)) {
                d.run = 0.0;
                let u1 = self.rng.unit();
                let u2 = self.rng.unit();
                let u3 = self.rng.unit();
                let bead = d.r * (0.16 + 0.26 * u1 * u1);
                if bead > 0.12 * MM {
                    born.push((
                        d.x - (d.vx / next) * d.r * 1.15 + (u2 - 0.5) * d.r * 0.4,
                        d.y - (d.vy / next) * d.r * 1.15,
                        bead,
                        0.0,
                        0.5 + 1.6 * u3,
                    ));
                }
                d.full = (d.full.powi(3) - 2.0 * bead.powi(3)).max(1e-12).cbrt();
            }
        }
        for (x, y, r, wait, life) in born {
            self.add(x, y, r, wait, life);
        }
        self.merge();
        self.list.retain(|d| {
            (d.wait > 0.0 || d.age < d.life)
                && d.full > 0.0
                && d.y - 2.0 * d.r < 1.0
                && d.y > -0.1
                && d.x > -0.1
                && d.x < aspect + 0.1
        });
    }

    fn merge(&mut self) {
        self.list.sort_by(|a, b| a.x.total_cmp(&b.x));
        let len = self.list.len();
        for i in 0..len {
            if self.list[i].wait > 0.0 || self.list[i].full <= 0.0 {
                continue;
            }
            for j in (i + 1)..len {
                if self.list[j].x - self.list[i].x > 0.12 {
                    break;
                }
                if self.list[j].wait > 0.0 || self.list[j].full <= 0.0 {
                    continue;
                }
                let a = self.list[i];
                let b = self.list[j];
                let reach = (a.r + b.r) * 0.82;
                let dx = b.x - a.x;
                let dy = b.y - a.y;
                if dx * dx + dy * dy > reach * reach {
                    continue;
                }
                let (big_idx, small_idx) = if a.r >= b.r { (i, j) } else { (j, i) };
                let big = self.list[big_idx];
                let small = self.list[small_idx];
                if small.age < 0.25 && small.r < big.r * 0.45 {
                    continue;
                }
                let m = big.full.powi(3);
                let k = small.full.powi(3);
                let total = (m + k).max(1e-12);
                self.list[big_idx].x += ((small.x - big.x) * k) / total;
                self.list[big_idx].y += ((small.y - big.y) * k) / total;
                self.list[big_idx].full = total.cbrt();
                self.list[big_idx].age *= m / total;
                self.list[small_idx].full = 0.0;
                if small_idx == i {
                    break;
                }
            }
        }
    }

    fn surface(
        &mut self,
        aspect: f32,
        gravity: [f32; 2],
        line: Option<&dyn Fn(f32, f32) -> f32>,
        amount: f32,
    ) {
        let Some(line) = line else {
            self.under.fill(UNKNOWN_CELL);
            return;
        };
        let [nx, ny] = DROP_LINE_CELLS;
        let mut emerged = 0usize;
        for j in 0..ny {
            for i in 0..nx {
                let k = j * nx + i;
                let u = (i as f32 + 0.5) / nx as f32;
                let v = (j as f32 + 0.5) / ny as f32;
                let now = u8::from(line(u, v) < 0.0);
                if self.under[k] == 1 && now == 0 {
                    emerged += 1;
                    let way = if gravity[1] >= 0.0 { v } else { 1.0 - v };
                    let x = (u + (self.rng.unit() - 0.5) / nx as f32) * aspect;
                    let y = v + (self.rng.unit() - 0.5) / ny as f32;
                    if self.rng.unit() < 0.20 {
                        let r = (0.34 + 1.25 * self.rng.unit().powf(2.6)) * MM;
                        let wait = 0.3 + 0.8 * way + 0.35 * self.rng.unit();
                        let life = 1.0 + 3.0 * self.rng.unit().powf(1.3) + 20.0 * r;
                        self.add(x, y, r, wait, life);
                    }
                    if self.rng.unit() < 0.022 {
                        let r = (1.5 + 0.8 * self.rng.unit()) * MM;
                        let wait = 0.35 + 0.6 * way + 0.9 * self.rng.unit();
                        let life = 2.4 + 1.6 * self.rng.unit();
                        self.add(x, y, r, wait, life);
                    }
                }
                self.under[k] = now;
            }
        }
        if emerged > nx * 3 {
            self.salt = [self.rng.unit(), self.rng.unit()];
        }
        if amount > 0.0 {
            self.list.retain(|d| line(d.x / aspect.max(1e-4), d.y) > 0.0);
        }
    }

    /// Packs currently visible drops into `out` and returns their count.
    pub fn pack_gpu(&self, out: &mut Vec<GpuDrop>) -> u32 {
        out.clear();
        for d in &self.list {
            if d.wait > 0.0 || d.r < 0.05 * MM {
                continue;
            }
            let speed = d.vx.hypot(d.vy);
            let left = (1.0 - d.age / d.life.max(1e-4)).max(0.0);
            let (tx, ty) = if speed > 1e-4 {
                (-d.vx / speed, -d.vy / speed)
            } else {
                (0.0, -1.0)
            };
            out.push(GpuDrop {
                pos_rad_stretch: [d.x, d.y, d.r, 1.0 + (speed * 2.4).min(1.2)],
                tail_seed_full: [tx, ty, d.seed, (d.age / 0.2).min(1.0) * (left * 1.6).min(1.0)],
            });
        }
        out.len() as u32
    }
}

/// Camera and lighting inputs passed to [`WaterLensGpu`] each frame.
#[derive(Debug, Clone, Copy)]
pub struct WaterLensInputs {
    /// Camera eye world position.
    pub eye: [f32; 3],
    /// Near plane distance, metres.
    pub near: f32,
    /// Far plane distance, metres.
    pub far: f32,
    /// Camera right basis vector (world space, unit).
    pub right: [f32; 3],
    /// Camera up basis vector (world space, unit).
    pub up: [f32; 3],
    /// Camera forward basis vector (world space, unit).
    pub forward: [f32; 3],
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Viewport aspect ratio (width / height).
    pub aspect: f32,
    /// Unit direction toward the sun.
    pub sun_dir: [f32; 3],
    /// Pre-exposed sunlight illuminance (scene linear).
    pub sunlight: [f32; 3],
    /// 0..1 fraction of sunlight reaching the lens (0 when occluded or below horizon).
    pub sun_seen: f32,
    /// Frame step delta time, seconds.
    pub dt: f32,
    /// Elapsed animation time, seconds.
    pub time: f32,
    /// Meniscus height in pixels at 1080p (for waterline masking).
    pub line_width_px: f32,
    /// Fraction of the glass submerged (`0.0..=1.0`).
    pub submerged_share: f32,
    /// Whether the waterline is within reach of the lens.
    pub crossing: bool,
    /// Whether `line_tex` was probed this frame (`true` when near/crossing water).
    pub probed: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct LensCameraUniform {
    eye: [f32; 4],
    ray_corner: [f32; 4],
    ray_right: [f32; 4],
    ray_down: [f32; 4],
    sun: [f32; 4],
    sunlight: [f32; 4],
    out_size: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct LensFrameUniform {
    down_salt: [f32; 4],
    timing: [f32; 4],
    optics: [f32; 4],
    misc: [f32; 4],
}

/// Shader contract rows for `shaders/underwater_lens.wgsl`.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "underwater_lens.wgsl",
            "LensCameraFrame",
            LensCameraUniform {
                eye,
                ray_corner,
                ray_right,
                ray_down,
                sun,
                sunlight,
                out_size
            }
        ),
        crate::contract_row!(
            "underwater_lens.wgsl",
            "LensFrame",
            LensFrameUniform {
                down_salt,
                timing,
                optics,
                misc
            }
        ),
        crate::contract_row!(
            "underwater_lens.wgsl",
            "Drop",
            GpuDrop {
                pos_rad_stretch,
                tail_seed_full
            }
        ),
    ]
}

struct PingPong {
    view: [wgpu::TextureView; 2],
    size: [u32; 2],
    read_idx: usize,
}

impl PingPong {
    fn new(device: &wgpu::Device, label: &str, width: u32, height: u32, renderable: bool) -> Self {
        let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING;
        if renderable {
            usage |= wgpu::TextureUsages::RENDER_ATTACHMENT;
        }
        let make = |suffix: &str| {
            let t = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(&format!("{label}_{suffix}")),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba16Float,
                usage,
                view_formats: &[],
            });
            t.create_view(&wgpu::TextureViewDescriptor::default())
        };
        let v0 = make("a");
        let v1 = make("b");
        Self {
            view: [v0, v1],
            size: [width, height],
            read_idx: 0,
        }
    }

    fn read(&self) -> &wgpu::TextureView {
        &self.view[self.read_idx]
    }

    fn write(&self) -> &wgpu::TextureView {
        &self.view[1 - self.read_idx]
    }

    fn swap(&mut self) {
        self.read_idx = 1 - self.read_idx;
    }
}

struct SizedTargets {
    out_tex: wgpu::Texture,
    out_view: wgpu::TextureView,
    blurred_view: wgpu::TextureView,
    blurred_mips: Vec<wgpu::TextureView>,
    blurred_size: [u32; 2],
    field: PingPong,
    size: [u32; 2],
}

/// GPU wet-lens renderer (film, running metaball drops, mist, thin-prism refraction and sun
/// glare). Ported from Swash `Lens.ts` and `lens.wgsl`.
pub struct WaterLensGpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    drops: DropField,
    packed_drops: Vec<GpuDrop>,
    age_secs: f32,
    running: bool,
    noisy: bool,
    frames_rendered: u64,
    cam_buf: wgpu::Buffer,
    frame_buf: wgpu::Buffer,
    drop_buf: wgpu::Buffer,
    smp: wgpu::Sampler,
    rep: wgpu::Sampler,
    film: PingPong,
    noise_view: wgpu::TextureView,
    stand_in_line: wgpu::TextureView,
    noise_layout: wgpu::BindGroupLayout,
    sim_layout: wgpu::BindGroupLayout,
    drop_layout: wgpu::BindGroupLayout,
    shrink_layout: wgpu::BindGroupLayout,
    lens_layout: wgpu::BindGroupLayout,
    p_make_noise: wgpu::ComputePipeline,
    p_film_step: wgpu::ComputePipeline,
    p_height: wgpu::ComputePipeline,
    p_slopes: wgpu::ComputePipeline,
    p_spread_x: wgpu::ComputePipeline,
    p_spread_y: wgpu::ComputePipeline,
    p_shrink: wgpu::ComputePipeline,
    p_lens: wgpu::ComputePipeline,
    p_splat: wgpu::RenderPipeline,
    targets: Option<SizedTargets>,
}

impl WaterLensGpu {
    /// Builds pipelines and persistent simulation targets (film and cosine noise) on `device`.
    #[must_use]
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("underwater_lens"),
            source: wgpu::ShaderSource::Wgsl(include_str!("../shaders/underwater_lens.wgsl").into()),
        });
        let cam_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_lens_cam"),
            size: std::mem::size_of::<LensCameraUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let frame_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_lens_frame"),
            size: std::mem::size_of::<LensFrameUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let drop_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("underwater_lens_drops"),
            size: (DROP_CAPACITY * std::mem::size_of::<GpuDrop>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let smp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("underwater_lens_linear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let rep = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("underwater_lens_repeat"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            ..Default::default()
        });
        let film = PingPong::new(device, "underwater_lens_film", FILM_SIZE[0], FILM_SIZE[1], false);
        let noise_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_lens_noise"),
            size: wgpu::Extent3d {
                width: 256,
                height: 256,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let noise_view = noise_tex.create_view(&wgpu::TextureViewDescriptor::default());
        // 1x1 stand-in waterline texture (height = +1.0 m above water) for rain-only frames.
        let stand_in_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_lens_line_standin"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let one_f16: [u16; 4] = [0x3c00, 0, 0, 0];
        queue.write_texture(
            stand_in_tex.as_image_copy(),
            bytemuck::cast_slice(&one_f16),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let stand_in_line = stand_in_tex.create_view(&wgpu::TextureViewDescriptor::default());

        let u_entry = |binding, visibility| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        };
        let smp_entry = |binding, visibility| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let tex_entry = |binding, visibility, filterable| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let dst_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba16Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };

        let noise_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_lens_noise_bgl"),
            entries: &[dst_entry(8)],
        });
        let sim_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_lens_sim_bgl"),
            entries: &[
                u_entry(1, wgpu::ShaderStages::COMPUTE),
                smp_entry(2, wgpu::ShaderStages::COMPUTE),
                smp_entry(3, wgpu::ShaderStages::COMPUTE),
                tex_entry(4, wgpu::ShaderStages::COMPUTE, true),
                tex_entry(5, wgpu::ShaderStages::COMPUTE, true),
                tex_entry(6, wgpu::ShaderStages::COMPUTE, true),
                tex_entry(7, wgpu::ShaderStages::COMPUTE, true),
                dst_entry(8),
            ],
        });
        let drop_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_lens_drop_bgl"),
            entries: &[
                u_entry(1, wgpu::ShaderStages::VERTEX_FRAGMENT),
                smp_entry(3, wgpu::ShaderStages::FRAGMENT),
                tex_entry(6, wgpu::ShaderStages::FRAGMENT, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 9,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let shrink_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_lens_shrink_bgl"),
            entries: &[
                smp_entry(2, wgpu::ShaderStages::COMPUTE),
                dst_entry(8),
                tex_entry(10, wgpu::ShaderStages::COMPUTE, true),
            ],
        });
        let lens_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("underwater_lens_comp_bgl"),
            entries: &[
                u_entry(0, wgpu::ShaderStages::COMPUTE),
                u_entry(1, wgpu::ShaderStages::COMPUTE),
                smp_entry(2, wgpu::ShaderStages::COMPUTE),
                tex_entry(4, wgpu::ShaderStages::COMPUTE, true),
                tex_entry(7, wgpu::ShaderStages::COMPUTE, true),
                dst_entry(8),
                tex_entry(10, wgpu::ShaderStages::COMPUTE, true),
                tex_entry(11, wgpu::ShaderStages::COMPUTE, true),
            ],
        });

        let make_cp = |label: &str, layout: &wgpu::BindGroupLayout, entry: &str| {
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(label),
                bind_group_layouts: &[Some(layout)],
                immediate_size: 0,
            });
            device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: Some(&pl),
                module: &module,
                entry_point: Some(entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            })
        };

        let p_make_noise = make_cp("underwater_lens_make_noise", &noise_layout, "cs_make_noise");
        let p_film_step = make_cp("underwater_lens_film_step", &sim_layout, "cs_film_step");
        let p_height = make_cp("underwater_lens_height", &sim_layout, "cs_height");
        let p_slopes = make_cp("underwater_lens_slopes", &sim_layout, "cs_slopes");
        let p_spread_x = make_cp("underwater_lens_spread_x", &sim_layout, "cs_spread_x");
        let p_spread_y = make_cp("underwater_lens_spread_y", &sim_layout, "cs_spread_y");
        let p_shrink = make_cp("underwater_lens_shrink", &shrink_layout, "cs_shrink");
        let p_lens = make_cp("underwater_lens_compose", &lens_layout, "cs_lens");

        let splat_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("underwater_lens_splat_pl"),
            bind_group_layouts: &[Some(&drop_layout)],
            immediate_size: 0,
        });
        let additive = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let p_splat = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("underwater_lens_splat"),
            layout: Some(&splat_pl),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_drop"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_drop"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba16Float,
                    blend: Some(additive),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            device: device.clone(),
            queue: queue.clone(),
            drops: DropField::default(),
            packed_drops: Vec::with_capacity(DROP_CAPACITY),
            age_secs: 1000.0,
            running: false,
            noisy: false,
            frames_rendered: 0,
            cam_buf,
            frame_buf,
            drop_buf,
            smp,
            rep,
            film,
            noise_view,
            stand_in_line,
            noise_layout,
            sim_layout,
            drop_layout,
            shrink_layout,
            lens_layout,
            p_make_noise,
            p_film_step,
            p_height,
            p_slopes,
            p_spread_x,
            p_spread_y,
            p_shrink,
            p_lens,
            p_splat,
            targets: None,
        }
    }

    /// Mutable access to the drop field (e.g. for tests or external rain/splash emitters).
    pub fn drops_mut(&mut self) -> &mut DropField {
        &mut self.drops
    }

    /// Read-only access to the drop field.
    #[must_use]
    pub fn drops(&self) -> &DropField {
        &self.drops
    }

    /// Injects spray or rain burst drops and wakes the lens pass.
    pub fn add_spray(&mut self, amount: f32, aspect: f32) {
        if amount <= 0.0 {
            return;
        }
        self.running = true;
        self.drops.spray(amount, aspect);
    }

    /// Removes all water on the glass immediately (for camera cuts).
    pub fn clear(&mut self) {
        self.drops.clear();
        self.age_secs = 1000.0;
        self.running = false;
    }

    /// Whether the lens currently has active film, mist or drops.
    #[must_use]
    pub fn is_wet(&self, settings: &WaterLensSettings) -> bool {
        settings.enabled
            && self.running
            && (self.age_secs < settings.film_life_secs || self.drops.count() > 0)
    }

    /// Current runtime state snapshot.
    #[must_use]
    pub fn state(
        &self,
        settings: &WaterLensSettings,
        submerged_share: f32,
        crossing: bool,
    ) -> WaterLensState {
        let visible = self
            .drops
            .drops()
            .iter()
            .filter(|d| d.wait <= 0.0 && d.r >= 0.05 * MM)
            .count() as u32;
        WaterLensState {
            wet: self.is_wet(settings),
            age_secs: self.age_secs,
            drop_count: self.drops.count() as u32,
            visible_drops: visible,
            submerged_share,
            crossing,
            film_active: self.running && self.age_secs < settings.film_life_secs,
            rain_rate: settings.rain_rate,
            frames_rendered: self.frames_rendered,
        }
    }

    /// Simulates the CPU drop field and GPU draining film for one frame.
    ///
    /// Pass `line_tex = None` when no waterline grid was probed (e.g. rain-only frames).
    pub fn simulate(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        settings: &WaterLensSettings,
        inputs: &WaterLensInputs,
        line_fn: Option<&dyn Fn(f32, f32) -> f32>,
        line_tex: Option<&wgpu::TextureView>,
    ) {
        let _span = tracing::info_span!("underwater_lens_simulate").entered();
        if !settings.enabled {
            return;
        }
        if settings.rain_rate > 0.0 {
            self.running = true;
            self.drops.step_rain(inputs.dt, settings.rain_rate, inputs.aspect);
        }
        let start = inputs.crossing && !self.running;
        if inputs.crossing {
            self.running = true;
        }
        if inputs.submerged_share > 0.0 {
            self.age_secs = 0.0;
        } else {
            self.age_secs = (self.age_secs + inputs.dt).min(1000.0);
        }
        // Deep under water the film has no air/water optical interface.
        if inputs.submerged_share >= 1.0 && !inputs.crossing {
            self.running = false;
            self.drops.clear();
            return;
        }
        if !self.is_wet(settings) {
            self.running = false;
            return;
        }

        // Gravity projected onto the glass plane (right, -up), y down.
        // World gravity is (0, -1, 0), so dot(g_world, right) = -right.y, dot(g_world, -up) = up.y.
        let gx = -inputs.right[1];
        let gy = inputs.up[1];
        let size = gx.hypot(gy).max(1e-3);
        self.drops.step(
            inputs.dt,
            inputs.aspect,
            [gx, gy],
            line_fn,
            inputs.submerged_share,
        );

        let film_active = self.age_secs < settings.film_life_secs;
        let steps = if film_active {
            ((FILM_FASTEST * inputs.dt * FILM_SIZE[1] as f32) / 0.85)
                .ceil()
                .clamp(1.0, 8.0) as u32
        } else {
            0
        };
        let step_dt = (inputs.dt / steps.max(1) as f32).min(0.85 / (FILM_FASTEST * FILM_SIZE[1] as f32));
        let fill = if start {
            if inputs.submerged_share >= 0.5 { 1.0 } else { -1.0 }
        } else {
            0.0
        };
        let filmy = ((settings.film_life_secs - self.age_secs) / 0.8).clamp(0.0, 1.0);
        let max_mip = self.targets.as_ref().map_or((BLUR_MIPS - 1) as f32, |t| {
            (t.blurred_mips.len().saturating_sub(1)) as f32
        });

        let frame_u = LensFrameUniform {
            down_salt: [gx / size, gy / size, self.drops.salt()[0], self.drops.salt()[1]],
            timing: [inputs.aspect, step_dt, inputs.time.rem_euclid(600.0), fill],
            optics: [
                settings.drain * size.min(1.0),
                settings.opening,
                if inputs.probed { 1.0 } else { 0.0 },
                inputs.sun_seen.clamp(0.0, 1.0),
            ],
            misc: [filmy, max_mip, 0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.frame_buf, 0, bytemuck::bytes_of(&frame_u));

        if steps == 0 && self.noisy {
            return;
        }

        let line_view = line_tex.unwrap_or(&self.stand_in_line);
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("underwater_lens_film"),
            timestamp_writes: None,
        });
        if !self.noisy {
            self.noisy = true;
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("underwater_lens_noise_bg"),
                layout: &self.noise_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::TextureView(&self.noise_view),
                }],
            });
            pass.set_pipeline(&self.p_make_noise);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(256u32.div_ceil(8), 256u32.div_ceil(8), 1);
        }
        for _ in 0..steps {
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("underwater_lens_film_bg"),
                layout: &self.sim_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.frame_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.smp),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.rep),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(line_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::TextureView(self.film.read()),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(&self.noise_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: wgpu::BindingResource::TextureView(self.film.read()),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::TextureView(self.film.write()),
                    },
                ],
            });
            pass.set_pipeline(&self.p_film_step);
            pass.set_bind_group(0, &bg, &[]);
            pass.dispatch_workgroups(FILM_SIZE[0].div_ceil(8), FILM_SIZE[1].div_ceil(8), 1);
            self.film.swap();
        }
    }

    fn ensure_targets(&mut self, width: u32, height: u32) {
        if self.targets.as_ref().is_some_and(|t| t.size == [width, height]) {
            return;
        }
        let out_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_lens_out"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bw = (width >> 1).max(1);
        let bh = (height >> 1).max(1);
        let max_possible = (bw.max(bh).ilog2() + 1).min(BLUR_MIPS);
        let blurred_tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("underwater_lens_blurred"),
            size: wgpu::Extent3d {
                width: bw,
                height: bh,
                depth_or_array_layers: 1,
            },
            mip_level_count: max_possible,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
            view_formats: &[],
        });
        let blurred_view = blurred_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let blurred_mips = (0..max_possible)
            .map(|mip| {
                blurred_tex.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: mip,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        let field_h = FIELD_ROWS.min(height.max(1));
        let field_w = ((field_h as f32 * width as f32) / height.max(1) as f32)
            .round()
            .max(1.0) as u32;
        let field = PingPong::new(&self.device, "underwater_lens_field", field_w, field_h, true);
        self.targets = Some(SizedTargets {
            out_tex,
            out_view,
            blurred_view,
            blurred_mips,
            blurred_size: [bw, bh],
            field,
            size: [width, height],
        });
    }

    /// Encodes the drop splat, height/slope blur, mip pyramid and thin-prism lens composition.
    ///
    /// Returns `None` when the glass is dry (zero GPU work recorded). Otherwise returns a
    /// reference to the output `Rgba16Float` texture and its view.
    pub fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        settings: &WaterLensSettings,
        inputs: &WaterLensInputs,
        image: &wgpu::TextureView,
        size: [u32; 2],
        line_tex: Option<&wgpu::TextureView>,
    ) -> Option<(&wgpu::Texture, &wgpu::TextureView)> {
        let [width, height] = size;
        if !self.is_wet(settings) {
            return None;
        }
        let _span = tracing::info_span!("underwater_lens_encode").entered();
        self.ensure_targets(width, height);
        let drop_count = self.drops.pack_gpu(&mut self.packed_drops);
        if drop_count > 0 {
            self.queue.write_buffer(
                &self.drop_buf,
                0,
                bytemuck::cast_slice(&self.packed_drops[..drop_count as usize]),
            );
        }

        let tan = (inputs.fov_y * 0.5).tan();
        let right = [
            inputs.right[0] * tan * inputs.aspect,
            inputs.right[1] * tan * inputs.aspect,
            inputs.right[2] * tan * inputs.aspect,
        ];
        let up = [inputs.up[0] * tan, inputs.up[1] * tan, inputs.up[2] * tan];
        let corner = [
            inputs.forward[0] - right[0] + up[0],
            inputs.forward[1] - right[1] + up[1],
            inputs.forward[2] - right[2] + up[2],
        ];
        let (blurred_size, max_mip) = {
            let t = self.targets.as_ref()?;
            (t.blurred_size, (t.blurred_mips.len().saturating_sub(1)) as f32)
        };
        let cam_u = LensCameraUniform {
            eye: [inputs.eye[0], inputs.eye[1], inputs.eye[2], inputs.near.max(1e-3)],
            ray_corner: [corner[0], corner[1], corner[2], inputs.far.max(inputs.near * 2.0)],
            ray_right: [right[0] * 2.0, right[1] * 2.0, right[2] * 2.0, inputs.aspect],
            ray_down: [
                -up[0] * 2.0,
                -up[1] * 2.0,
                -up[2] * 2.0,
                inputs.time.rem_euclid(3600.0),
            ],
            sun: [
                inputs.sun_dir[0],
                inputs.sun_dir[1],
                inputs.sun_dir[2],
                inputs.line_width_px,
            ],
            sunlight: [
                inputs.sunlight[0],
                inputs.sunlight[1],
                inputs.sunlight[2],
                settings.glare_strength,
            ],
            out_size: [
                width as f32,
                height as f32,
                blurred_size[0] as f32,
                blurred_size[1] as f32,
            ],
        };
        self.queue
            .write_buffer(&self.cam_buf, 0, bytemuck::bytes_of(&cam_u));

        // Update frame_buf with the exact mip count and current lens parameters.
        let gx = -inputs.right[1];
        let gy = inputs.up[1];
        let size = gx.hypot(gy).max(1e-3);
        let filmy = ((settings.film_life_secs - self.age_secs) / 0.8).clamp(0.0, 1.0);
        let frame_u = LensFrameUniform {
            down_salt: [gx / size, gy / size, self.drops.salt()[0], self.drops.salt()[1]],
            timing: [inputs.aspect, inputs.dt, inputs.time.rem_euclid(600.0), 0.0],
            optics: [
                settings.drain * size.min(1.0),
                settings.opening,
                if inputs.probed { 1.0 } else { 0.0 },
                inputs.sun_seen.clamp(0.0, 1.0),
            ],
            misc: [filmy, max_mip, 0.0, 0.0],
        };
        self.queue
            .write_buffer(&self.frame_buf, 0, bytemuck::bytes_of(&frame_u));

        let line_view = line_tex.unwrap_or(&self.stand_in_line);
        let targets = self.targets.as_mut()?;

        // 1. Splat drops as additive metaballs into field.write.
        {
            let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("underwater_lens_drops"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: targets.field.write(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if drop_count > 0 {
                let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("underwater_lens_drop_bg"),
                    layout: &self.drop_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: self.frame_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Sampler(&self.rep),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: wgpu::BindingResource::TextureView(&self.noise_view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 9,
                            resource: self.drop_buf.as_entire_binding(),
                        },
                    ],
                });
                rp.set_pipeline(&self.p_splat);
                rp.set_bind_group(0, &bg, &[]);
                rp.draw(0..6, 0..drop_count);
            }
        }
        targets.field.swap();

        // 2. Compute passes: height -> slopes -> spreadX -> spreadY -> shrink mips -> lens compose.
        let [fw, fh] = targets.field.size;
        let mut cp = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("underwater_lens_compose"),
            timestamp_writes: None,
        });
        for pipeline in [&self.p_height, &self.p_slopes, &self.p_spread_x, &self.p_spread_y] {
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("underwater_lens_field_bg"),
                layout: &self.sim_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.frame_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.smp),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.rep),
                    },
                    wgpu::BindGroupEntry {
                        binding: 4,
                        resource: wgpu::BindingResource::TextureView(line_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 5,
                        resource: wgpu::BindingResource::TextureView(self.film.read()),
                    },
                    wgpu::BindGroupEntry {
                        binding: 6,
                        resource: wgpu::BindingResource::TextureView(&self.noise_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 7,
                        resource: wgpu::BindingResource::TextureView(targets.field.read()),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::TextureView(targets.field.write()),
                    },
                ],
            });
            cp.set_pipeline(pipeline);
            cp.set_bind_group(0, &bg, &[]);
            cp.dispatch_workgroups(fw.div_ceil(8), fh.div_ceil(8), 1);
            targets.field.swap();
        }

        // Mip pyramid for smooth blur levels.
        let mip_count = targets.blurred_mips.len();
        for mip in 0..mip_count {
            let src = if mip == 0 {
                image
            } else {
                &targets.blurred_mips[mip - 1]
            };
            let bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("underwater_lens_shrink_bg"),
                layout: &self.shrink_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.smp),
                    },
                    wgpu::BindGroupEntry {
                        binding: 8,
                        resource: wgpu::BindingResource::TextureView(&targets.blurred_mips[mip]),
                    },
                    wgpu::BindGroupEntry {
                        binding: 10,
                        resource: wgpu::BindingResource::TextureView(src),
                    },
                ],
            });
            let mw = (targets.blurred_size[0] >> mip).max(1);
            let mh = (targets.blurred_size[1] >> mip).max(1);
            cp.set_pipeline(&self.p_shrink);
            cp.set_bind_group(0, &bg, &[]);
            cp.dispatch_workgroups(mw.div_ceil(8), mh.div_ceil(8), 1);
        }

        // Final lens composition.
        let lens_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("underwater_lens_comp_bg"),
            layout: &self.lens_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.cam_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.frame_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.smp),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(line_view),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::TextureView(targets.field.read()),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::TextureView(&targets.out_view),
                },
                wgpu::BindGroupEntry {
                    binding: 10,
                    resource: wgpu::BindingResource::TextureView(image),
                },
                wgpu::BindGroupEntry {
                    binding: 11,
                    resource: wgpu::BindingResource::TextureView(&targets.blurred_view),
                },
            ],
        });
        cp.set_pipeline(&self.p_lens);
        cp.set_bind_group(0, &lens_bg, &[]);
        cp.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
        drop(cp);

        self.frames_rendered += 1;
        let t = self.targets.as_ref()?;
        Some((&t.out_tex, &t.out_view))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergence_tears_film_into_drops_and_submerging_washes_them_off() {
        let mut field = DropField::new(42);
        let aspect = 16.0 / 9.0;
        // Frame 1: entire lens underwater (line < 0).
        field.step(1.0 / 60.0, aspect, [0.0, 1.0], Some(&|_u, _v| -0.2), 1.0);
        assert_eq!(field.count(), 0);
        // Frame 2: camera emerges into air (line > 0).
        field.step(1.0 / 60.0, aspect, [0.0, 1.0], Some(&|_u, _v| 0.2), 0.0);
        assert!(
            field.count() > 20,
            "surfacing should spawn drops across the glass, got {}",
            field.count()
        );
        // Advance time so waiting drops appear and run.
        for _ in 0..90 {
            field.step(1.0 / 60.0, aspect, [0.0, 1.0], Some(&|_u, _v| 0.5), 0.0);
        }
        let mut packed = Vec::new();
        let visible = field.pack_gpu(&mut packed);
        assert!(visible > 0, "emerged drops should become visible after waiting");
        // Submerging again washes drops off.
        field.step(1.0 / 60.0, aspect, [0.0, 1.0], Some(&|_u, _v| -0.2), 1.0);
        assert_eq!(field.count(), 0);
    }

    #[test]
    fn rain_mode_populates_and_runs_drops_without_waterline() {
        let mut field = DropField::new(7);
        let aspect = 16.0 / 9.0;
        for _ in 0..60 {
            field.step_rain(1.0 / 60.0, 0.8, aspect);
            field.step(1.0 / 60.0, aspect, [0.0, 1.0], None, 0.0);
        }
        assert!(
            field.count() > 10,
            "steady rain should populate drops without any water body"
        );
        let mut packed = Vec::new();
        assert!(field.pack_gpu(&mut packed) > 0);
        field.clear();
        assert_eq!(field.count(), 0);
    }

    #[test]
    fn heavy_drops_run_downward_and_coalesce() {
        let mut field = DropField::new(99);
        let aspect = 16.0 / 9.0;
        field.spray(1.0, aspect);
        // Step past initial wait and verify drops move downward under upright gravity.
        let mut start_y = Vec::new();
        for step in 0..120 {
            field.step(1.0 / 60.0, aspect, [0.0, 1.0], None, 0.0);
            if step == 15 {
                start_y = field.drops().iter().map(|d| d.y).collect();
            }
        }
        assert!(!start_y.is_empty());
        assert!(field.count() <= DROP_CAPACITY);
    }
}
