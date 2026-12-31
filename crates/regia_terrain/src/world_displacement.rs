// SPDX-License-Identifier: MPL-2.0
//! The world displacement field: one shared, tick-driven height field that the terrain, water
//! bodies, lava and grass all read from the same function (ADR-16462).
//!
//! The field is a sum of radial waves, in list order. Each wave is a ring that leaves `center`
//! at game tick `start_tick`, its crest at radius
//!
//! ```text
//! r(t) = front_start + speed · t,   t = (tick − start_tick + fraction) / tick_hz   (seconds)
//! ```
//!
//! with a bell across the crest line, `h = A(t) · (1 − u²)²`, `u = (|p − center| − r(t)) /
//! half_width`, zero for `|u| ≥ 1`. The height `A(t)` ramps linearly from 0 to `max_height` over
//! `ramp_up` seconds and back to 0 over the next `ramp_down` seconds; after that the wave is over
//! and the field is back at rest. The gradient is analytic: `∂h/∂dist = −4 A u (1 − u²) /
//! half_width` along the ring's outward direction.
//!
//! The field reads the game tick ([`WorldDisplacement::set_tick`]), never a render clock, so every
//! peer that steps the same ticks draws the same field. [`WorldField::sample`] is the CPU mirror of
//! the shader's `world_wave_term` (`gpu/world_displacement.wgsl`), operation for operation, in
//! plain `f32` with only `+ − * /`, `sqrt` and comparisons. Those are correctly rounded IEEE 754
//! operations and Rust does not fuse them, so the CPU mirror gives the same bits on x86-64 and
//! aarch64. The GPU evaluates the same expression in `f32` with the shading language's looser
//! `sqrt` and division bounds; [`WorldField::gpu_tolerance_m`] bounds the difference.
//!
//! At most [`MAX_WORLD_WAVES`] waves are kept ([`MAX_WORLD_WAVES_LOW_TIER`] on the low tier,
//! [`WorldDisplacement::set_wave_cap`]); a longer list drops its oldest (front) waves first.
//!
//! The field is display only, like the terrain display displacement (ADR-16086): the exact
//! heightfield, the collider and every simulation query never see it. A water body's rest level
//! never changes; its surface is drawn at rest level plus the field.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use regia_app::prelude::*;

/// Most waves the field holds on the full tier (two GPU rows each).
pub const MAX_WORLD_WAVES: usize = 32;
/// Most waves the field holds on the low tier (handhelds, ADR-16462).
pub const MAX_WORLD_WAVES_LOW_TIER: usize = 16;
/// Largest `|max_height|` one wave may have, meters.
pub const MAX_WORLD_WAVE_HEIGHT_M: f32 = 64.0;
/// GPU rows of the field: two `vec4` per wave.
pub const WORLD_WAVE_ROWS: usize = 2 * MAX_WORLD_WAVES;

/// The shape of a wave across its crest line.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RadialProfile {
    /// `(1 − u²)²` with `u` the distance from the crest line over `half_width` (meters, > 0):
    /// smooth to first order at both edges and zero past `half_width` on either side.
    Bell {
        /// Distance from the crest line to the bell's edge, meters.
        half_width: f32,
    },
}

impl Default for RadialProfile {
    fn default() -> Self {
        Self::Bell { half_width: 10.0 }
    }
}

impl RadialProfile {
    /// The bell's half width, meters.
    #[must_use]
    pub fn half_width(&self) -> f32 {
        match *self {
            Self::Bell { half_width } => half_width,
        }
    }
}

/// One radial wave of the [`WorldDisplacement`] field. The height envelope is linear: up over
/// `ramp_up` seconds, down over `ramp_down` seconds.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DisplacementWave {
    /// World `[x, z]` the ring leaves from, meters (`centre` is accepted as an alias).
    #[serde(alias = "centre")]
    pub center: [f32; 2],
    /// Game tick the wave starts at.
    pub start_tick: u64,
    /// Ticks per second of the game clock (> 0).
    pub tick_hz: f32,
    /// Speed the crest line travels outward, meters per second (negative closes in).
    pub speed: f32,
    /// Crest radius at the start tick, meters.
    pub front_start: f32,
    /// Shape across the crest line.
    pub profile: RadialProfile,
    /// Peak height at the end of the up ramp, meters (negative digs a trough).
    pub max_height: f32,
    /// Seconds the height ramps up from 0 to `max_height` (≥ 0; 0 starts at full height).
    pub ramp_up: f32,
    /// Seconds the height then ramps back to 0 (≥ 0); the wave is over after it.
    pub ramp_down: f32,
}

impl Default for DisplacementWave {
    fn default() -> Self {
        Self {
            center: [0.0, 0.0],
            start_tick: 0,
            tick_hz: 60.0,
            speed: 10.0,
            front_start: 0.0,
            profile: RadialProfile::default(),
            max_height: 0.0,
            ramp_up: 1.0,
            ramp_down: 1.0,
        }
    }
}

/// Why [`WorldDisplacement::set_waves`] refused a list.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum WorldDisplacementError {
    /// A field is NaN or infinite.
    #[error("world displacement wave {index}: {field} is not finite")]
    NotFinite {
        /// Index of the wave in the list given.
        index: usize,
        /// The field's name.
        field: &'static str,
    },
    /// A field is outside its range.
    #[error("world displacement wave {index}: {field} = {value} is out of range ({range})")]
    OutOfRange {
        /// Index of the wave in the list given.
        index: usize,
        /// The field's name.
        field: &'static str,
        /// The value given.
        value: f32,
        /// The allowed range.
        range: &'static str,
    },
}

impl DisplacementWave {
    /// Checks every field is finite and in range.
    ///
    /// # Errors
    /// The first field that is not, with `index` as the wave's index.
    pub fn validate(&self, index: usize) -> Result<(), WorldDisplacementError> {
        let finite = [
            ("center[0]", self.center[0]),
            ("center[1]", self.center[1]),
            ("tick_hz", self.tick_hz),
            ("speed", self.speed),
            ("front_start", self.front_start),
            ("half_width", self.profile.half_width()),
            ("max_height", self.max_height),
            ("ramp_up", self.ramp_up),
            ("ramp_down", self.ramp_down),
        ];
        for (field, value) in finite {
            if !value.is_finite() {
                return Err(WorldDisplacementError::NotFinite { index, field });
            }
        }
        let out = |field, value, range| {
            Err(WorldDisplacementError::OutOfRange {
                index,
                field,
                value,
                range,
            })
        };
        if self.tick_hz <= 0.0 {
            return out("tick_hz", self.tick_hz, "> 0");
        }
        if self.profile.half_width() <= 0.0 {
            return out("half_width", self.profile.half_width(), "> 0");
        }
        if self.max_height.abs() > MAX_WORLD_WAVE_HEIGHT_M {
            return out("max_height", self.max_height, "|h| <= 64 m");
        }
        if self.ramp_up < 0.0 {
            return out("ramp_up", self.ramp_up, ">= 0");
        }
        if self.ramp_down < 0.0 {
            return out("ramp_down", self.ramp_down, ">= 0");
        }
        Ok(())
    }

    /// Seconds since the start tick at `(tick, fraction)`, or `None` before the start tick. The
    /// tick difference is an integer, so the age keeps its precision however long the game runs
    /// (it rounds only past 2²⁴ ticks since the start, about 77 hours at 60 Hz).
    #[must_use]
    pub fn age_s(&self, tick: u64, fraction: f32) -> Option<f32> {
        let ticks = tick.checked_sub(self.start_tick)?;
        Some((ticks as f32 + fraction) / self.tick_hz)
    }

    /// The linear envelope at `age` seconds, in `[0, 1]`: `age / ramp_up` while ramping up, then
    /// `1 − (age − ramp_up) / ramp_down`, then 0.
    #[must_use]
    pub fn envelope(&self, age: f32) -> f32 {
        if age < 0.0 {
            return 0.0;
        }
        if age < self.ramp_up {
            return age / self.ramp_up;
        }
        let down = age - self.ramp_up;
        if down < self.ramp_down {
            return 1.0 - down / self.ramp_down;
        }
        0.0
    }

    /// How fast [`Self::envelope`] changes at `age` seconds, per second: `1 / ramp_up` while
    /// ramping up, `−1 / ramp_down` while ramping down, 0 before the start and after the end.
    #[must_use]
    pub fn envelope_rate(&self, age: f32) -> f32 {
        if age < 0.0 {
            return 0.0;
        }
        if age < self.ramp_up {
            return 1.0 / self.ramp_up;
        }
        if age - self.ramp_up < self.ramp_down {
            return -1.0 / self.ramp_down;
        }
        0.0
    }

    /// The crest radius and height at `(tick, fraction)`; height 0 before the start and after
    /// the down ramp.
    #[must_use]
    pub fn state_at(&self, tick: u64, fraction: f32) -> (f32, f32) {
        match self.age_s(tick, fraction) {
            Some(age) => (
                self.front_start + self.speed * age,
                self.max_height * self.envelope(age),
            ),
            None => (self.front_start, 0.0),
        }
    }

    /// Whether the wave is over at `tick` (past the end of its down ramp, for every fraction).
    #[must_use]
    pub fn finished(&self, tick: u64) -> bool {
        self.age_s(tick, 0.0)
            .is_some_and(|age| age >= self.ramp_up + self.ramp_down)
    }
}

/// One wave of the bell profile at offset `(dx, dz)` from its center, crest `radius`, height
/// `amp`: `[h, ∂h/∂x, ∂h/∂z]`. The CPU mirror of `world_wave_term` in
/// `gpu/world_displacement.wgsl`, same operations in the same order.
#[must_use]
pub fn bell_term(dx: f32, dz: f32, radius: f32, amp: f32, half_width: f32) -> [f32; 3] {
    if amp == 0.0 || half_width <= 0.0 {
        return [0.0; 3];
    }
    let dist = (dx * dx + dz * dz).sqrt();
    let u = (dist - radius) / half_width;
    if u.abs() >= 1.0 {
        return [0.0; 3];
    }
    let s = 1.0 - u * u;
    let h = amp * s * s;
    let dh = -4.0 * amp * u * s / half_width;
    let k = if dist > 0.000_001 { dh / dist } else { 0.0 };
    [h, dx * k, dz * k]
}

/// One wave's GPU rows: `(center x, center z, radius, height)` at the drawn tick, then
/// `(half width, radius, height, 0)` at the previous tick.
fn wave_rows(wave: &DisplacementWave, now: (f32, f32), prev: (f32, f32)) -> [[f32; 4]; 2] {
    [
        [wave.center[0], wave.center[1], now.0, now.1],
        [wave.profile.half_width(), prev.0, prev.1, 0.0],
    ]
}

/// The field's frame rows for a shader: the wave count and two rows per wave
/// (`world_head` / `world_waves` in the terrain frame uniform and the water body uniform).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldRows {
    /// `x` = waves drawn (≤ [`MAX_WORLD_WAVES`]); `y`, `z`, `w` = 0.
    pub head: [u32; 4],
    /// Per wave: `(center x, center z, radius, height)` now, then `(half width, radius, height,
    /// 0)` at the previous tick.
    pub waves: [[f32; 4]; WORLD_WAVE_ROWS],
}

impl Default for WorldRows {
    fn default() -> Self {
        Self {
            head: [0; 4],
            waves: [[0.0; 4]; WORLD_WAVE_ROWS],
        }
    }
}

impl WorldRows {
    /// Whether any wave is drawn.
    #[must_use]
    pub fn active(&self) -> bool {
        self.head[0] > 0
    }

    /// The narrowest half width among the drawn waves, `None` when no wave is drawn: plane water
    /// bodies size their grid cells from it so the vertex lift follows the ring.
    #[must_use]
    pub fn narrowest_half_width(&self) -> Option<f32> {
        let n = (self.head[0] as usize).min(WORLD_WAVE_ROWS / 2);
        self.waves
            .iter()
            .skip(1)
            .step_by(2)
            .take(n)
            .map(|row| row[0])
            .filter(|hw| hw.is_finite() && *hw > 0.0)
            .reduce(f32::min)
    }

    /// A hash of the rows (0 when no wave is drawn): shadow caches mix it into their keys, so a
    /// running wave redraws the cascades every tick and a field at rest keeps them.
    #[must_use]
    pub fn key(&self) -> u64 {
        if !self.active() {
            return 0;
        }
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        let mut mix = |bits: u32| {
            h ^= u64::from(bits);
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        mix(self.head[0]);
        for row in &self.waves[..2 * self.head[0] as usize] {
            for v in row {
                mix(v.to_bits());
            }
        }
        h | 1
    }
}

/// A snapshot of the field at one tick: what every consumer draws and what the CPU mirror
/// samples.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorldField {
    /// The waves, in list order (oldest first).
    pub waves: Vec<DisplacementWave>,
    /// The drawn tick.
    pub tick: u64,
    /// Fraction of the way to the next tick, `[0, 1)`.
    pub fraction: f32,
    /// The previous drawn tick and fraction (the motion vectors' previous frame).
    pub prev: (u64, f32),
}

impl WorldField {
    /// The field at world `(x, z)` at the drawn tick: `[h, ∂h/∂x, ∂h/∂z]`, the waves summed in
    /// list order. Same bits on every target.
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> [f32; 3] {
        self.sample_at(x, z, self.tick, self.fraction)
    }

    /// [`Self::sample`] at the previous drawn tick.
    #[must_use]
    pub fn sample_prev(&self, x: f32, z: f32) -> [f32; 3] {
        self.sample_at(x, z, self.prev.0, self.prev.1)
    }

    /// The field at world `(x, z)` at `(tick, fraction)`.
    #[must_use]
    pub fn sample_at(&self, x: f32, z: f32, tick: u64, fraction: f32) -> [f32; 3] {
        let mut sum = [0.0_f32; 3];
        for wave in &self.waves {
            let (radius, amp) = wave.state_at(tick, fraction);
            let t = bell_term(
                x - wave.center[0],
                z - wave.center[1],
                radius,
                amp,
                wave.profile.half_width(),
            );
            sum[0] += t[0];
            sum[1] += t[1];
            sum[2] += t[2];
        }
        sum
    }

    /// How fast the field's height rises at world `(x, z)` at the drawn tick, meters per second
    /// (negative while it falls): the analytic time derivative of the summed bells. For one wave,
    /// `h = A·s²` with `s = 1 − u²` and `u = (dist − r)/half_width`, so
    /// `∂h/∂t = A′·s² + 4·A·u·s·r′ / half_width`, with `A′ = max_height · envelope_rate` and
    /// `r′ = speed`. 0 outside every bell and with no wave running.
    #[must_use]
    pub fn vertical_velocity(&self, x: f32, z: f32) -> f32 {
        let mut sum = 0.0_f32;
        for wave in &self.waves {
            let Some(age) = wave.age_s(self.tick, self.fraction) else {
                continue;
            };
            let half_width = wave.profile.half_width();
            if half_width <= 0.0 {
                continue;
            }
            let (dx, dz) = (x - wave.center[0], z - wave.center[1]);
            let radius = wave.front_start + wave.speed * age;
            let u = ((dx * dx + dz * dz).sqrt() - radius) / half_width;
            if u.abs() >= 1.0 {
                continue;
            }
            let s = 1.0 - u * u;
            let amp = wave.max_height * wave.envelope(age);
            let amp_rate = wave.max_height * wave.envelope_rate(age);
            sum += amp_rate * s * s + 4.0 * amp * u * s * wave.speed / half_width;
        }
        sum
    }

    /// The shader rows: every wave drawn at this tick or the previous one, in list order (waves
    /// at height 0 on both are left out; they add nothing).
    #[must_use]
    pub fn gpu_rows(&self) -> WorldRows {
        let mut rows = WorldRows::default();
        let mut n = 0usize;
        for wave in self.waves.iter().take(MAX_WORLD_WAVES) {
            let now = wave.state_at(self.tick, self.fraction);
            let prev = wave.state_at(self.prev.0, self.prev.1);
            if now.1 == 0.0 && prev.1 == 0.0 {
                continue;
            }
            let [a, b] = wave_rows(wave, now, prev);
            rows.waves[2 * n] = a;
            rows.waves[2 * n + 1] = b;
            n += 1;
        }
        rows.head[0] = n as u32;
        rows
    }

    /// The most the field can lift or lower any point while a wave is running: the sum of every
    /// running wave's `|max_height|`, meters (0 at rest). Draw bounds grow by it.
    #[must_use]
    pub fn height_bound_m(&self) -> f32 {
        self.waves
            .iter()
            .filter(|w| !w.finished(self.tick.min(self.prev.0)))
            .map(|w| w.max_height.abs())
            .sum()
    }

    /// Waves not yet over at the drawn tick.
    #[must_use]
    pub fn running(&self) -> usize {
        self.waves.iter().filter(|w| !w.finished(self.tick)).count()
    }

    /// Bound on `|GPU − CPU|` of the height, meters, for points within `extent_m` of every
    /// wave's center: the shader's `sqrt` and division may differ from the correctly rounded
    /// CPU result by a few units in the last place of the distance, which the bell's steepest
    /// slope (`1.54 · |A| / half_width`) turns into height.
    #[must_use]
    pub fn gpu_tolerance_m(&self, extent_m: f32) -> f32 {
        let eps = f32::EPSILON;
        self.waves
            .iter()
            .map(|w| {
                let a = w.max_height.abs();
                let hw = w.profile.half_width();
                let r = (w.front_start.abs() + w.speed.abs() * (w.ramp_up + w.ramp_down)).max(extent_m);
                1.54 * a / hw * (16.0 * eps * r + 16.0 * eps * hw) + 16.0 * eps * a
            })
            .sum::<f32>()
            + 1.0e-6
    }
}

/// The world displacement field shared between the host, every draw that reads it (terrain,
/// water bodies, grass), the agent protocol (`world_displacement.*`) and gameplay. Clones share
/// one field; insert it as a resource to expose it to agents.
///
/// The host calls [`Self::set_tick`] once per frame with its game tick and the render
/// interpolation fraction; [`Self::set_waves`] replaces the wave list whenever gameplay spawns
/// or retires a wave.
#[derive(Resource, Clone, Default)]
pub struct WorldDisplacement {
    inner: Arc<Mutex<WorldState>>,
}

struct WorldState {
    waves: Vec<DisplacementWave>,
    cap: usize,
    tick: u64,
    fraction: f32,
    prev: Option<(u64, f32)>,
    dropped: u64,
}

impl Default for WorldState {
    fn default() -> Self {
        Self {
            waves: Vec::new(),
            cap: MAX_WORLD_WAVES,
            tick: 0,
            fraction: 0.0,
            prev: None,
            dropped: 0,
        }
    }
}

impl std::fmt::Debug for WorldDisplacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.lock();
        f.debug_struct("WorldDisplacement")
            .field("waves", &s.waves.len())
            .field("cap", &s.cap)
            .field("tick", &s.tick)
            .field("fraction", &s.fraction)
            .finish()
    }
}

/// What [`WorldDisplacement::status`] reports.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct WorldDisplacementStatus {
    /// Waves in the list.
    pub waves: usize,
    /// Waves not yet over at the drawn tick.
    pub running: usize,
    /// Waves the GPU draws this frame (height not 0 now or at the previous tick).
    pub drawn: usize,
    /// The wave cap ([`MAX_WORLD_WAVES`], or [`MAX_WORLD_WAVES_LOW_TIER`] on the low tier).
    pub cap: usize,
    /// Waves dropped by the cap since the field was made (oldest first).
    pub dropped: u64,
    /// The drawn tick.
    pub tick: u64,
    /// The drawn fraction.
    pub fraction: f32,
    /// [`WorldField::height_bound_m`].
    pub height_bound_m: f32,
}

impl WorldDisplacement {
    fn lock(&self) -> MutexGuard<'_, WorldState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the wave list (validated first). Waves sum in list order; past the cap the
    /// oldest (front) waves are dropped. The draws pick the list up on their next frame.
    ///
    /// # Errors
    /// The first invalid wave ([`DisplacementWave::validate`]); the list in use stays.
    pub fn set_waves(&self, waves: &[DisplacementWave]) -> Result<(), WorldDisplacementError> {
        for (i, wave) in waves.iter().enumerate() {
            wave.validate(i)?;
        }
        let mut s = self.lock();
        let skip = waves.len().saturating_sub(s.cap);
        s.dropped += skip as u64;
        s.waves = waves[skip..].to_vec();
        Ok(())
    }

    /// Sets the drawn game tick and the fraction toward the next one (clamped to `[0, 1)`; NaN
    /// reads as 0). The previous value becomes the motion vectors' previous frame when it
    /// changes.
    pub fn set_tick(&self, tick: u64, fraction: f32) {
        let fraction = if fraction.is_nan() {
            0.0
        } else {
            fraction.clamp(0.0, 1.0 - f32::EPSILON / 2.0)
        };
        let mut s = self.lock();
        if s.prev.is_none() || (s.tick, s.fraction) != (tick, fraction) {
            s.prev = Some(if s.prev.is_none() {
                (tick, fraction)
            } else {
                (s.tick, s.fraction)
            });
        }
        s.tick = tick;
        s.fraction = fraction;
    }

    /// Sets the wave cap, clamped to `1..=MAX_WORLD_WAVES`; a list already longer drops its
    /// oldest waves. [`MAX_WORLD_WAVES_LOW_TIER`] is the low tier's.
    pub fn set_wave_cap(&self, cap: usize) {
        let mut s = self.lock();
        s.cap = cap.clamp(1, MAX_WORLD_WAVES);
        let skip = s.waves.len().saturating_sub(s.cap);
        if skip > 0 {
            s.dropped += skip as u64;
            s.waves.drain(..skip);
        }
    }

    /// The wave cap.
    #[must_use]
    pub fn wave_cap(&self) -> usize {
        self.lock().cap
    }

    /// The waves in use, oldest first.
    #[must_use]
    pub fn waves(&self) -> Vec<DisplacementWave> {
        self.lock().waves.clone()
    }

    /// A snapshot of the field at the drawn tick.
    #[must_use]
    pub fn field(&self) -> WorldField {
        let s = self.lock();
        WorldField {
            waves: s.waves.clone(),
            tick: s.tick,
            fraction: s.fraction,
            prev: s.prev.unwrap_or((s.tick, s.fraction)),
        }
    }

    /// The field at world `(x, z)` at the drawn tick ([`WorldField::sample`]).
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> [f32; 3] {
        self.field().sample(x, z)
    }

    /// The field's counts, tick and bound.
    #[must_use]
    pub fn status(&self) -> WorldDisplacementStatus {
        let field = self.field();
        let (cap, dropped) = {
            let s = self.lock();
            (s.cap, s.dropped)
        };
        WorldDisplacementStatus {
            waves: field.waves.len(),
            running: field.running(),
            drawn: field.gpu_rows().head[0] as usize,
            cap,
            dropped,
            tick: field.tick,
            fraction: field.fraction,
            height_bound_m: field.height_bound_m(),
        }
    }
}

/// The shader text between the `@world-wave-begin` and `@world-wave-end` markers of
/// `gpu/world_displacement.wgsl`: the one `world_wave_term` every consumer shader carries.
#[must_use]
pub fn world_wave_wgsl() -> &'static str {
    const SRC: &str = include_str!("gpu/world_displacement.wgsl");
    marked(SRC).unwrap_or(SRC)
}

/// The text from the `// @world-wave-begin` line to the end of the `// @world-wave-end` line.
fn marked(src: &str) -> Option<&str> {
    let begin = src.find("// @world-wave-begin")?;
    let end = src[begin..].find("// @world-wave-end")? + begin + "// @world-wave-end".len();
    Some(&src[begin..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thumper() -> DisplacementWave {
        DisplacementWave {
            center: [100.0, -50.0],
            start_tick: 1234,
            tick_hz: 60.0,
            speed: 11.0,
            front_start: 0.0,
            profile: RadialProfile::Bell { half_width: 10.0 },
            max_height: 10.0,
            ramp_up: 3.0,
            ramp_down: 2.0,
        }
    }

    fn field_at(waves: Vec<DisplacementWave>, tick: u64, fraction: f32) -> WorldField {
        WorldField {
            waves,
            tick,
            fraction,
            prev: (tick, fraction),
        }
    }

    #[test]
    fn narrowest_half_width_reads_the_drawn_rings() {
        assert_eq!(WorldField::default().gpu_rows().narrowest_half_width(), None);
        let mut narrow = thumper();
        narrow.profile = RadialProfile::Bell { half_width: 4.0 };
        let f = field_at(vec![thumper(), narrow], 1234 + 90, 0.0);
        assert_eq!(f.gpu_rows().narrowest_half_width(), Some(4.0));
        // A finished wave is compacted out and no longer sizes the grid.
        narrow.start_tick = 0;
        let f = field_at(vec![thumper(), narrow], 1234 + 90, 0.0);
        assert_eq!(f.gpu_rows().narrowest_half_width(), Some(10.0));
    }

    #[test]
    fn crest_is_max_height_times_the_envelope() {
        let w = thumper();
        // 1.5 s in: half way up the ramp, crest at 16.5 m.
        let tick = 1234 + 90;
        let f = field_at(vec![w], tick, 0.0);
        let [h, gx, gz] = f.sample(100.0 + 16.5, -50.0);
        assert_eq!(h, 5.0);
        assert_eq!((gx, gz), (0.0, 0.0));
        // Peak at the end of the up ramp.
        let f = field_at(vec![w], 1234 + 180, 0.0);
        assert_eq!(f.sample(100.0, -50.0 + 33.0)[0], 10.0);
    }

    #[test]
    fn bell_matches_its_closed_form_and_vanishes_past_half_width() {
        let w = thumper();
        let f = field_at(vec![w], 1234 + 180, 0.0);
        for d in [-12.0_f32, -9.0, -5.0, -1.0, 0.5, 3.0, 7.5, 9.99, 10.0, 15.0] {
            let h = f.sample(100.0 + 33.0 + d, -50.0)[0];
            let u = d / 10.0;
            let want = if u.abs() < 1.0 {
                10.0 * (1.0 - u * u).powi(2)
            } else {
                0.0
            };
            assert!((h - want).abs() < 1.0e-4, "d {d}: {h} vs {want}");
        }
    }

    #[test]
    fn gradient_matches_finite_differences() {
        let f = field_at(vec![thumper()], 1234 + 150, 0.25);
        for (x, z) in [
            (120.0_f32, -40.0_f32),
            (95.0, -78.0),
            (130.0, -50.0),
            (75.0, -30.0),
        ] {
            let [h, gx, gz] = f.sample(x, z);
            let e = 0.01;
            let fx = (f.sample(x + e, z)[0] - f.sample(x - e, z)[0]) / (2.0 * e);
            let fz = (f.sample(x, z + e)[0] - f.sample(x, z - e)[0]) / (2.0 * e);
            assert!(h > 0.0, "({x}, {z}) is on the bell");
            assert!(
                (gx - fx).abs() < 0.02 && (gz - fz).abs() < 0.02,
                "({x}, {z}): {gx},{gz} vs {fx},{fz}"
            );
        }
    }

    #[test]
    fn ramps_rise_and_fall_linearly_then_rest() {
        let w = thumper();
        assert_eq!(w.envelope(0.0), 0.0);
        assert_eq!(w.envelope(1.5), 0.5);
        assert_eq!(w.envelope(3.0), 1.0);
        assert_eq!(w.envelope(4.0), 0.5);
        assert_eq!(w.envelope(5.0), 0.0);
        assert_eq!(w.envelope(60.0), 0.0);
        assert_eq!(w.state_at(1000, 0.5).1, 0.0, "before the start tick");
        assert!(!w.finished(1234 + 299));
        assert!(w.finished(1234 + 300));
        // Back at rest everywhere: no rows, no bound, no key.
        let f = field_at(vec![w], 1234 + 300, 0.0);
        assert_eq!(f.gpu_rows().head[0], 0);
        assert_eq!(f.height_bound_m(), 0.0);
        assert_eq!(f.gpu_rows().key(), 0);
        assert_eq!(f.sample(100.0, -50.0 + 55.0), [0.0; 3]);
        // A zero ramp starts or ends at full height.
        let snap = DisplacementWave {
            ramp_up: 0.0,
            ramp_down: 0.0,
            ..w
        };
        assert_eq!(snap.envelope(0.0), 0.0);
        let instant = DisplacementWave { ramp_up: 0.0, ..w };
        assert_eq!(instant.envelope(0.0), 1.0);
    }

    #[test]
    fn waves_sum_in_list_order() {
        let a = thumper();
        let b = DisplacementWave {
            center: [110.0, -50.0],
            max_height: 4.0,
            ..a
        };
        let tick = 1234 + 120;
        let both = field_at(vec![a, b], tick, 0.0);
        let p = (127.0, -44.0);
        let sa = field_at(vec![a], tick, 0.0).sample(p.0, p.1);
        let sb = field_at(vec![b], tick, 0.0).sample(p.0, p.1);
        let s = both.sample(p.0, p.1);
        assert_eq!(s, [0.0 + sa[0] + sb[0], 0.0 + sa[1] + sb[1], 0.0 + sa[2] + sb[2]]);
        assert!(sa[0] > 0.0 && sb[0] > 0.0);
    }

    #[test]
    fn cap_drops_the_oldest_waves() {
        let disp = WorldDisplacement::default();
        let waves: Vec<_> = (0..40)
            .map(|i| DisplacementWave {
                start_tick: i,
                max_height: 1.0,
                ..thumper()
            })
            .collect();
        assert_eq!(disp.set_waves(&waves), Ok(()));
        let kept = disp.waves();
        assert_eq!(kept.len(), MAX_WORLD_WAVES);
        assert_eq!(kept[0].start_tick, 8);
        assert_eq!(disp.status().dropped, 8);
        disp.set_wave_cap(MAX_WORLD_WAVES_LOW_TIER);
        assert_eq!(disp.waves().len(), MAX_WORLD_WAVES_LOW_TIER);
        assert_eq!(disp.waves()[0].start_tick, 24);
        assert_eq!(disp.status().dropped, 24);
        disp.set_wave_cap(0);
        assert_eq!(disp.wave_cap(), 1);
    }

    #[test]
    fn invalid_waves_are_refused_and_the_list_stays() {
        let disp = WorldDisplacement::default();
        assert_eq!(disp.set_waves(&[thumper()]), Ok(()));
        let bad = [
            DisplacementWave {
                tick_hz: 0.0,
                ..thumper()
            },
            DisplacementWave {
                profile: RadialProfile::Bell { half_width: 0.0 },
                ..thumper()
            },
            DisplacementWave {
                max_height: 65.0,
                ..thumper()
            },
            DisplacementWave {
                ramp_down: -1.0,
                ..thumper()
            },
            DisplacementWave {
                speed: f32::NAN,
                ..thumper()
            },
        ];
        for b in bad {
            assert!(disp.set_waves(&[thumper(), b]).is_err(), "{b:?}");
            assert_eq!(disp.waves(), vec![thumper()]);
        }
    }

    #[test]
    fn set_tick_keeps_the_previous_tick_for_motion_vectors() {
        let disp = WorldDisplacement::default();
        assert_eq!(disp.set_waves(&[thumper()]), Ok(()));
        disp.set_tick(1300, 0.0);
        assert_eq!(disp.field().prev, (1300, 0.0), "first tick has no motion");
        disp.set_tick(1301, 0.5);
        assert_eq!(disp.field().prev, (1300, 0.0));
        disp.set_tick(1301, 0.5);
        assert_eq!(
            disp.field().prev,
            (1300, 0.0),
            "a repeated tick keeps its previous frame"
        );
        disp.set_tick(1302, 0.0);
        assert_eq!(disp.field().prev, (1301, 0.5));
        let rows = disp.field().gpu_rows();
        assert_eq!(rows.head[0], 1);
        let w = thumper();
        assert_eq!(
            rows.waves[0][2..],
            [w.state_at(1302, 0.0).0, w.state_at(1302, 0.0).1]
        );
        assert_eq!(
            rows.waves[1][1..3],
            [w.state_at(1301, 0.5).0, w.state_at(1301, 0.5).1]
        );
        assert_eq!(rows.waves[1][0], 10.0);
        disp.set_tick(1, f32::NAN);
        assert_eq!(disp.field().fraction, 0.0);
        disp.set_tick(1, 2.0);
        assert!(disp.field().fraction < 1.0);
    }

    #[test]
    fn rest_field_has_no_rows_bound_or_key() {
        let disp = WorldDisplacement::default();
        let f = disp.field();
        assert_eq!(f.gpu_rows(), WorldRows::default());
        assert_eq!(f.gpu_rows().key(), 0);
        assert_eq!(f.height_bound_m(), 0.0);
        assert_eq!(f.sample(3.0, 4.0), [0.0; 3]);
        // A wave not started yet draws nothing either.
        assert_eq!(disp.set_waves(&[thumper()]), Ok(()));
        disp.set_tick(10, 0.0);
        assert_eq!(disp.field().gpu_rows().head[0], 0);
        assert_eq!(disp.field().height_bound_m(), 10.0);
    }

    #[test]
    fn running_rows_change_key_each_tick() {
        let disp = WorldDisplacement::default();
        assert_eq!(disp.set_waves(&[thumper()]), Ok(()));
        disp.set_tick(1300, 0.0);
        let a = disp.field().gpu_rows().key();
        disp.set_tick(1301, 0.0);
        let b = disp.field().gpu_rows().key();
        assert!(a != 0 && b != 0 && a != b);
    }

    /// Pins the mirror's bits: the same values on every target (x86-64 and aarch64 alike), since
    /// the mirror uses only correctly rounded operations.
    #[test]
    fn mirror_bits_are_pinned() {
        let f = field_at(vec![thumper()], 1234 + 137, 0.375);
        let [h, gx, gz] = f.sample(118.25, -41.5);
        let bits = [h.to_bits(), gx.to_bits(), gz.to_bits()];
        let again = f.sample(118.25, -41.5).map(f32::to_bits);
        assert_eq!(bits, again);
        assert_eq!(bits, PINNED_BITS, "h {h} gx {gx} gz {gz}");
    }

    /// `h` 4.2321405, `∂h/∂x` 1.0413065, `∂h/∂z` 0.48499203, as x86-64 computes them; an
    /// aarch64 run of this test checks the same bits.
    const PINNED_BITS: [u32; 3] = [1_082_617_266, 1_065_699_720, 1_056_461_024];

    #[test]
    fn serde_round_trips_the_spec_shape() {
        let json = r#"{"center":[1.0,2.0],"start_tick":1234,"tick_hz":60.0,"speed":11.0,"front_start":0.0,
            "profile":{"kind":"bell","half_width":10.0},"max_height":10.0,"ramp_up":3.0,"ramp_down":2.0}"#;
        let w: DisplacementWave = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w.start_tick, 1234);
        assert_eq!(w.profile, RadialProfile::Bell { half_width: 10.0 });
        let back = serde_json::to_string(&w).unwrap_or_else(|e| panic!("{e}"));
        let w2: DisplacementWave = serde_json::from_str(&back).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(w, w2);
    }

    /// Every consumer shader carries `world_wave_term` byte for byte.
    #[test]
    fn every_shader_copy_matches_the_canonical_function() {
        let canon = world_wave_wgsl();
        assert!(canon.starts_with("// @world-wave-begin") && canon.contains("fn world_wave_term("));
        for (name, src) in consumer_shaders() {
            assert_eq!(
                marked(src),
                Some(canon),
                "{name}: world_wave_term differs from world_displacement.wgsl"
            );
        }
    }

    fn consumer_shaders() -> Vec<(&'static str, &'static str)> {
        vec![
            ("terrain.wgsl", include_str!("gpu/terrain.wgsl")),
            ("water_body.wgsl", include_str!("water_body/water_body.wgsl")),
        ]
    }

    /// terrain.wgsl's `world_caster_drop`, operation for operation: how far a cascade caster
    /// vertex with cell `spacing` is lowered under the field at `(x, z)`.
    fn caster_drop(field: &WorldField, x: f32, z: f32, spacing: f32) -> f32 {
        let reach = std::f32::consts::SQRT_2 * spacing;
        let mut k = 0.0_f32;
        for wave in &field.waves {
            let (radius, amp) = wave.state_at(field.tick, field.fraction);
            let hw = wave.profile.half_width();
            if amp == 0.0 || hw <= 0.0 {
                continue;
            }
            let (dx, dz) = (x - wave.center[0], z - wave.center[1]);
            let dist = (dx * dx + dz * dz).sqrt();
            let au = (dist - radius).abs() / hw;
            let lo = (au - reach / hw).max(0.0);
            if lo >= 1.0 {
                continue;
            }
            let hi = (au + reach / hw).min(1.0);
            let across = (-amp * (1.0 - 3.0 * lo * lo)).max(-amp * (1.0 - 3.0 * hi * hi));
            let along = 1.54 * amp.abs() / (dist - reach).max(reach);
            k += across.max(0.0) * 4.0 / (hw * hw) + along / hw;
        }
        k * spacing * spacing * 0.25
    }

    /// A cascade draws the field on its own, coarser grid. Lowered by the caster drop at its
    /// vertices, every grid triangle (both diagonals, cells 0.5 to 6 m, two grid phases) lies on
    /// or under the field across bells, troughs and overlapping rings, so it can never shadow the
    /// finer surface the camera draws. The drop is 0 away from every ring and small on a crest
    /// drawn at 2 m, so the crest still casts its shadow.
    #[test]
    fn caster_drop_keeps_every_lowered_triangle_under_the_field() {
        let shader = include_str!("gpu/terrain.wgsl");
        for line in [
            "fn world_caster_drop(xz: vec2<f32>, spacing: f32) -> f32 {",
            "let across = max(-amp * (1.0 - 3.0 * lo * lo), -amp * (1.0 - 3.0 * hi * hi));",
            "let along = 1.54 * abs(amp) / max(dist - reach, reach);",
            "k = k + max(across, 0.0) * 4.0 / (hw * hw) + along / hw;",
            "return k * spacing * spacing * 0.25;",
        ] {
            assert!(shader.contains(line), "terrain.wgsl no longer has `{line}`");
        }
        let center = [3.0_f32, -2.0];
        let bell = |max_height: f32, half_width: f32| DisplacementWave {
            center,
            start_tick: 0,
            tick_hz: 60.0,
            speed: 12.0,
            front_start: 0.0,
            profile: RadialProfile::Bell { half_width },
            max_height,
            ramp_up: 0.25,
            ramp_down: 4.0,
        };
        let cases = [
            field_at(vec![bell(1.5, 5.0)], 80, 0.0),
            field_at(vec![bell(-1.5, 5.0)], 80, 0.0),
            field_at(vec![bell(4.0, 10.0)], 120, 0.5),
            field_at(vec![bell(1.5, 5.0), bell(-2.0, 8.0)], 100, 0.0),
        ];
        const N: i32 = 6;
        let mut checked = 0usize;
        for field in &cases {
            let lowered = |x: f32, z: f32, s: f32| field.sample(x, z)[0] - caster_drop(field, x, z, s);
            for spacing in [0.5_f32, 1.0, 2.0, 3.0, 4.0, 6.0] {
                let cells = (40.0 / spacing) as i32;
                for phase in [0.0_f32, 0.37] {
                    for i in 0..cells {
                        for j in 0..cells {
                            let x0 = center[0] + (i as f32 + phase) * spacing;
                            let z0 = center[1] + (j as f32 + phase) * spacing;
                            let c = [
                                [x0, z0],
                                [x0 + spacing, z0],
                                [x0, z0 + spacing],
                                [x0 + spacing, z0 + spacing],
                            ];
                            let v = c.map(|p| lowered(p[0], p[1], spacing));
                            let tris = [[0, 1, 2], [3, 2, 1], [0, 1, 3], [0, 3, 2]];
                            for t in tris {
                                for a in 0..=N {
                                    for b in 0..=(N - a) {
                                        let (la, lb) = (a as f32 / N as f32, b as f32 / N as f32);
                                        let lc = 1.0 - la - lb;
                                        let px = la * c[t[0]][0] + lb * c[t[1]][0] + lc * c[t[2]][0];
                                        let pz = la * c[t[0]][1] + lb * c[t[1]][1] + lc * c[t[2]][1];
                                        let chord = la * v[t[0]] + lb * v[t[1]] + lc * v[t[2]];
                                        let h = field.sample(px, pz)[0];
                                        assert!(
                                            chord <= h + 1.0e-4,
                                            "spacing {spacing} at ({px}, {pz}): lowered chord {chord} above field {h}"
                                        );
                                        checked += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 1_000_000, "{checked} points checked");
        let ring = &cases[0];
        let (radius, amp) = ring.waves[0].state_at(ring.tick, ring.fraction);
        let crest = caster_drop(ring, center[0] + radius, center[1], 2.0);
        assert!(
            crest > 0.0 && crest < 0.1 * amp,
            "crest drop {crest} m, crest {amp} m"
        );
        assert_eq!(caster_drop(ring, center[0], center[1], 6.0), 0.0);
        assert_eq!(caster_drop(ring, center[0] + radius + 20.0, center[1], 6.0), 0.0);
        assert_eq!(caster_drop(&WorldField::default(), 0.0, 0.0, 6.0), 0.0);
    }
}
