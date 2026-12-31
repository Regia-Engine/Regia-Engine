// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// wiScene.cpp `PutWaterRipple` and wiRenderer.cpp `DrawWaterRipples`.
// Copyright (c) 2026 Turánszki János, MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute,
// sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Short-lived contact ripples on the water (ADR-16548).
//!
//! A body, a pair of feet, a dropped prop or [`put_water_ripple`] leaves an additive normal
//! sprite. The sprite grows and fades, with a spin taken from its position and serial. Sprites
//! live in [`ContactRippleField`] and are drawn into a camera-centred slope map. Nothing here is
//! read by buoyancy or by the wake field.
//!
//! The lifetime and the growth rate follow the source sprite step (`fade += 0.01`, `scale += 0.1`,
//! each scaled by `dt * 60`): fade reaches 1 at [`RIPPLE_LIFETIME_SECS`] and the diameter grows by
//! [`RIPPLE_GROWTH_PER_SEC`] times the authored size per second. The ring itself is procedural.
//! The source's baked ripple image is not used.

use std::collections::VecDeque;

use regia_app::prelude::*;

use super::clock::WaterClock;

/// Sprites kept at once. A new sprite past this drops the oldest.
pub const CONTACT_RIPPLE_CAPACITY: usize = 64;

/// Width and height of the slope map the renderer uploads.
pub const CONTACT_MAP_SIZE: u32 = 128;

/// Half-extent of that map about the camera, in meters.
pub const CONTACT_HALF_M: f32 = 24.0;

/// Seconds from birth until the sprite is removed.
///
/// `0.6 * (5/3) = 1`, so a fade of `0.6` per second lands on 1 with no rounding gap in real
/// arithmetic. [`ContactRippleField::tick`] removes a sprite when its age reaches this value.
pub const RIPPLE_LIFETIME_SECS: f32 = 5.0 / 3.0;

/// Authored size gained per second, as a fraction of the size passed to [`put_water_ripple`].
///
/// `size(t) = size0 * (1 + RIPPLE_GROWTH_PER_SEC * t)`. The source adds `0.1` to a unit scale
/// sixty times a second, which is 6 per second.
pub const RIPPLE_GROWTH_PER_SEC: f32 = 6.0;

/// Horizontal speed (m/s) below which a hull on a steady waterline adds no sprite.
pub const HULL_SPEED_MIN: f32 = 0.05;

/// Meters a hull travels between contact sprites while its submerged share stays steady.
pub const HULL_CONTACT_SPACING: f32 = 0.35;

/// Meters a wading body travels between foot sprites.
pub const WADING_SPACING: f32 = 0.3;

/// Downward speed (m/s) a splash needs.
pub const SPLASH_SPEED_MIN: f32 = 0.4;

const TRAIL_CAP: usize = 512;

/// Why [`put_water_ripple`] refused a sprite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RippleParamError {
    /// A component of the position, the size or the strength was not finite.
    NonFinite,
    /// Size was not greater than zero.
    Size,
    /// Strength was not greater than zero.
    Strength,
}

/// One live sprite's footprint on the slope map.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ContactStamp {
    /// World X of the sprite center (m).
    pub x: f32,
    /// World Z of the sprite center (m).
    pub z: f32,
    /// Current radius (m).
    pub radius: f32,
    /// Current slope scale.
    pub amplitude: f32,
    /// Radians, fixed for the sprite's life.
    pub spin: f32,
}

#[derive(Clone, Copy)]
struct Sprite {
    serial: u64,
    pos: [f32; 3],
    size0: f32,
    strength0: f32,
    spin: f32,
    age: f32,
}

#[derive(Clone, Copy, Default)]
struct Trail {
    last_xz: Option<[f32; 2]>,
    splashed: bool,
    prev_feet_y: Option<f32>,
}

/// The live contact sprites and the per-entity spacing memory.
///
/// Render only. `hull_water_forces` does not read it.
#[derive(Resource, Default)]
pub struct ContactRippleField {
    sprites: VecDeque<Sprite>,
    trails: Vec<(u64, Trail)>,
    next_serial: u64,
    dropped: u64,
    /// Water-clock tick this field has already aged. A second tick in the same step does nothing.
    aged_tick: Option<u64>,
}

impl std::fmt::Debug for ContactRippleField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContactRippleField")
            .field("live", &self.sprites.len())
            .field("newest", &self.sprites.back().map(|sprite| sprite.serial))
            .field("dropped", &self.dropped)
            .finish()
    }
}

/// A character whose feet can stir the surface (ADR-16548).
///
/// `feet_drop` is the distance from the rigid-body origin down to the feet. The physics bridge
/// emits a sprite when the feet are under the surface and the body is moving sideways.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct Wading {
    /// Meters from the body origin down to the feet.
    pub feet_drop: f32,
}

/// A body that splashes once when it crosses down through the surface (ADR-16548).
///
/// `mass` of `0` or less uses the rigid body's mass. The impulse is downward speed times mass.
/// The sprite is render-only.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct WaterSplash {
    /// Mass (kg) of the dropped body. Not positive: the bridge uses the rigid-body mass.
    pub mass: f32,
}

impl ContactRippleField {
    /// Live sprites.
    #[must_use]
    pub fn len(&self) -> usize {
        self.sprites.len()
    }

    /// No live sprites.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sprites.is_empty()
    }

    /// Sprites dropped because the field was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// [`CONTACT_RIPPLE_CAPACITY`].
    #[must_use]
    pub fn capacity(&self) -> usize {
        CONTACT_RIPPLE_CAPACITY
    }

    /// Adds one sprite. The oldest is dropped when the field is already full.
    ///
    /// # Errors
    ///
    /// [`RippleParamError`] when `pos` is not finite, `size` is not greater than zero, or
    /// `strength` is not greater than zero.
    pub fn put(&mut self, pos: [f32; 3], size: f32, strength: f32) -> Result<u64, RippleParamError> {
        if !pos.iter().all(|c| c.is_finite()) || !size.is_finite() || !strength.is_finite() {
            return Err(RippleParamError::NonFinite);
        }
        if size <= 0.0 {
            return Err(RippleParamError::Size);
        }
        if strength <= 0.0 {
            return Err(RippleParamError::Strength);
        }
        if self.sprites.len() >= CONTACT_RIPPLE_CAPACITY {
            self.sprites.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.next_serial = self.next_serial.saturating_add(1);
        let serial = self.next_serial;
        self.sprites.push_back(Sprite {
            serial,
            pos,
            size0: size,
            strength0: strength,
            spin: spin_radians(pos, serial),
            age: 0.0,
        });
        Ok(serial)
    }

    /// Ages every sprite by `dt` seconds and removes those that have reached
    /// [`RIPPLE_LIFETIME_SECS`]. A non-finite or non-positive `dt` leaves the field unchanged.
    pub fn tick(&mut self, dt: f32) {
        if !(dt.is_finite() && dt > 0.0) {
            return;
        }
        self.sprites.retain_mut(|sprite| {
            sprite.age += dt;
            sprite.age < RIPPLE_LIFETIME_SECS
        });
    }

    /// Ages the field once for this water-clock tick. A second call in the same tick does nothing.
    pub fn tick_clock(&mut self, clock: &WaterClock) {
        if !clock.running {
            return;
        }
        if self.aged_tick == Some(clock.tick) {
            return;
        }
        self.aged_tick = Some(clock.tick);
        self.tick(clock.step_seconds as f32);
    }

    /// Current footprints, oldest first.
    pub(crate) fn push_stamps(&self, out: &mut Vec<ContactStamp>) {
        for sprite in &self.sprites {
            let grown = sprite.size0 * (1.0 + RIPPLE_GROWTH_PER_SEC * sprite.age);
            let radius = grown * 0.5;
            let amplitude = sprite.strength0 * (1.0 - sprite.age / RIPPLE_LIFETIME_SECS);
            if radius > 0.0 && amplitude > 0.0 {
                out.push(ContactStamp {
                    x: sprite.pos[0],
                    z: sprite.pos[2],
                    radius,
                    amplitude,
                    spin: sprite.spin,
                });
            }
        }
    }

    /// Slope pairs `(dh/dx, dh/dz)` for a map of `size` texels centred on `center`, covering
    /// `half` meters each way. An empty field, a non-positive `half`, or `size == 0` is all zeros
    /// (or an empty buffer when `size` is 0). Zeros are exact `0.0` bits.
    #[must_use]
    pub fn raster(&self, center: [f32; 2], half: f32, size: u32) -> Vec<f32> {
        let mut stamps = Vec::new();
        self.push_stamps(&mut stamps);
        raster_stamps(&stamps, center, half, size)
    }

    /// A hull crossing the waterline. `fraction` and `prev_fraction` are submerged shares in
    /// `0..=1`. Returns whether a sprite was added.
    ///
    /// Rate follows travel ([`HULL_CONTACT_SPACING`]) unless the submerged share jumps. Size and
    /// strength scale with horizontal speed and with that jump.
    pub fn note_hull(
        &mut self,
        entity: u64,
        pos: [f32; 3],
        speed: f32,
        fraction: f32,
        prev_fraction: f32,
    ) -> bool {
        let Some((size, strength)) = hull_contact_emit(speed, fraction, prev_fraction) else {
            return false;
        };
        let xz = [pos[0], pos[2]];
        let change = (fraction - prev_fraction).abs();
        if let Some(trail) = self.trail(entity)
            && let Some(last) = trail.last_xz
        {
            let dx = xz[0] - last[0];
            let dz = xz[1] - last[1];
            let travel = (dx * dx + dz * dz).sqrt();
            if travel < HULL_CONTACT_SPACING && change < 0.05 {
                return false;
            }
        }
        if self.put(pos, size, strength).is_err() {
            return false;
        }
        self.trail_mut(entity).last_xz = Some(xz);
        true
    }

    /// Feet in the water. `feet_depth` is meters of water over the feet (negative is dry).
    /// `horizontal_speed` is the speed in the XZ plane (m/s).
    pub fn note_wading(
        &mut self,
        entity: u64,
        pos: [f32; 3],
        horizontal_speed: f32,
        feet_depth: f32,
    ) -> bool {
        let Some((size, strength)) = wading_emit(horizontal_speed, feet_depth) else {
            return false;
        };
        let xz = [pos[0], pos[2]];
        if let Some(trail) = self.trail(entity)
            && let Some(last) = trail.last_xz
        {
            let dx = xz[0] - last[0];
            let dz = xz[1] - last[1];
            if dx * dx + dz * dz < WADING_SPACING * WADING_SPACING {
                return false;
            }
        }
        if self.put(pos, size, strength).is_err() {
            return false;
        }
        self.trail_mut(entity).last_xz = Some(xz);
        true
    }

    /// One splash when `feet_y` crosses from above `surface_y` to on or under it.
    ///
    /// `downward_speed` is positive when the body is moving down (m/s). A later frame with the
    /// feet back above the surface arms another splash.
    pub fn note_splash(
        &mut self,
        entity: u64,
        pos: [f32; 3],
        downward_speed: f32,
        mass: f32,
        feet_y: f32,
        surface_y: f32,
    ) -> bool {
        let (prev, already) = {
            let trail = self.trail_mut(entity);
            let prev = trail.prev_feet_y;
            trail.prev_feet_y = Some(feet_y);
            (prev, trail.splashed)
        };
        let was_above = prev.is_some_and(|y| y > surface_y);
        let now_wet = feet_y <= surface_y;
        if !now_wet {
            self.trail_mut(entity).splashed = false;
            return false;
        }
        if !was_above || already {
            return false;
        }
        let Some((size, strength)) = splash_emit(downward_speed, mass) else {
            return false;
        };
        if self.put(pos, size, strength).is_err() {
            return false;
        }
        self.trail_mut(entity).splashed = true;
        true
    }

    fn trail(&self, entity: u64) -> Option<&Trail> {
        self.trails
            .iter()
            .find(|(id, _)| *id == entity)
            .map(|(_, trail)| trail)
    }

    fn trail_mut(&mut self, entity: u64) -> &mut Trail {
        if let Some(index) = self.trails.iter().position(|(id, _)| *id == entity) {
            return &mut self.trails[index].1;
        }
        if self.trails.len() >= TRAIL_CAP {
            self.trails.remove(0);
        }
        self.trails.push((entity, Trail::default()));
        let index = self.trails.len() - 1;
        &mut self.trails[index].1
    }
}

/// [`ContactRippleField::put`].
///
/// # Errors
///
/// [`RippleParamError`] from [`ContactRippleField::put`].
pub fn put_water_ripple(
    field: &mut ContactRippleField,
    pos: [f32; 3],
    size: f32,
    strength: f32,
) -> Result<u64, RippleParamError> {
    field.put(pos, size, strength)
}

/// One water-clock step of aging.
///
/// Does nothing when the world has no [`WaterClock`] (a buoyancy-only app). A second run in the
/// same tick does not age twice.
pub fn tick_contact_ripples(mut field: ResMut<ContactRippleField>, clock: Option<Res<WaterClock>>) {
    let Some(clock) = clock else {
        return;
    };
    let _span = tracing::debug_span!("water_contact_tick").entered();
    field.tick_clock(&clock);
}

/// Size and strength for a hull at the waterline, or `None` when it is not crossing.
///
/// A steady partial submersion needs [`HULL_SPEED_MIN`]. A jump in the submerged share emits
/// even when the hull is slow. Fully dry, and fully submerged with no change, emit nothing.
#[must_use]
pub fn hull_contact_emit(speed: f32, fraction: f32, prev_fraction: f32) -> Option<(f32, f32)> {
    if !speed.is_finite() || !fraction.is_finite() || !prev_fraction.is_finite() {
        return None;
    }
    let fraction = fraction.clamp(0.0, 1.0);
    let prev = prev_fraction.clamp(0.0, 1.0);
    let change = (fraction - prev).abs();
    let at_line = fraction > 0.0 && fraction < 1.0;
    let entered = prev <= 0.0 && fraction > 0.0;
    let left = prev > 0.0 && fraction <= 0.0;
    if !(at_line || entered || left) {
        return None;
    }
    if fraction <= 0.0 && prev <= 0.0 {
        return None;
    }
    if speed < HULL_SPEED_MIN && change < 1.0e-3 {
        return None;
    }
    let speed_scale = speed.max(0.0).clamp(0.25, 4.0);
    let change_s = change.clamp(0.05, 1.0);
    let size = 0.6 * speed_scale * (0.5 + change_s);
    let strength = 0.35 * speed_scale * change_s.max(0.15);
    Some((size, strength))
}

/// Size and strength for wading feet, or `None` when the feet are dry or almost still.
///
/// The still threshold is a horizontal speed of `0.01` m/s, matching the source character path.
#[must_use]
pub fn wading_emit(horizontal_speed: f32, feet_depth: f32) -> Option<(f32, f32)> {
    if !horizontal_speed.is_finite() || !feet_depth.is_finite() {
        return None;
    }
    if horizontal_speed <= 0.01 || feet_depth <= 0.0 {
        return None;
    }
    let size = 0.35 * (1.0 + horizontal_speed.min(3.0));
    let strength = (0.2 * horizontal_speed.min(2.0) * feet_depth.min(1.0)).max(0.15);
    Some((size, strength))
}

/// Size and strength of a splash, or `None` when the body is too slow or has no mass.
///
/// Impulse is `downward_speed * mass`. Size is `min(6, 0.4 + 0.15 * sqrt(impulse))`. Strength is
/// `min(2, 0.3 * sqrt(impulse))`.
#[must_use]
pub fn splash_emit(downward_speed: f32, mass: f32) -> Option<(f32, f32)> {
    if !downward_speed.is_finite() || !mass.is_finite() {
        return None;
    }
    if downward_speed < SPLASH_SPEED_MIN || mass <= 0.0 {
        return None;
    }
    let impulse = downward_speed * mass;
    let root = impulse.sqrt();
    let size = (0.4 + 0.15 * root).min(6.0);
    let strength = (0.3 * root).min(2.0);
    Some((size, strength))
}

/// Adds `contact` onto `wave` when `active` is set and `contact` is not the zero slope.
///
/// A false `active`, or a zero `contact`, returns `wave` with the same bits. That is the
/// no-contact frame: the water normal is not touched.
#[must_use]
pub fn apply_contact_slope(wave: [f32; 2], contact: [f32; 2], active: bool) -> [f32; 2] {
    if !active || (contact[0] == 0.0 && contact[1] == 0.0) {
        return wave;
    }
    [wave[0] + contact[0], wave[1] + contact[1]]
}

/// The water normal after an additive slope, or `base` unchanged when `slope` is zero.
///
/// Zero slope returns the same bits. A non-zero slope rebuilds `normalize((-sx, ny, -sz))` from
/// the base components with `ny` left as it was, then normalizes. Render only.
#[must_use]
pub fn blend_normal(base: [f32; 3], slope: [f32; 2]) -> [f32; 3] {
    if slope[0] == 0.0 && slope[1] == 0.0 {
        return base;
    }
    let n = [base[0] - slope[0], base[1], base[2] - slope[1]];
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if len == 0.0 {
        return base;
    }
    [n[0] / len, n[1] / len, n[2] / len]
}

/// Procedural ring slope at a point `radius` meters from the sprite center, in the sprite's
/// local frame (already rotated by the spin). Outside the radius, and at the center, the slope
/// is zero. A non-zero `spin` adds a tangential part so two spins are not the same field.
#[must_use]
pub fn sprite_slope(local_x: f32, local_z: f32, radius: f32, spin: f32) -> [f32; 2] {
    if !(local_x.is_finite() && local_z.is_finite() && radius.is_finite() && spin.is_finite())
        || radius <= 1.0e-4
    {
        return [0.0, 0.0];
    }
    let r2 = local_x * local_x + local_z * local_z;
    if r2 >= radius * radius {
        return [0.0, 0.0];
    }
    let r = r2.sqrt();
    let u = r / radius;
    let pi_u = std::f32::consts::PI * u;
    let dh_du = std::f32::consts::PI * pi_u.cos() * (1.0 - u) - pi_u.sin();
    if r <= 1.0e-5 {
        return [0.0, 0.0];
    }
    let inv_r = 1.0 / r;
    let radial = dh_du / radius;
    let mut sx = local_x * inv_r * radial;
    let mut sz = local_z * inv_r * radial;
    let tang = 0.25 * (spin * 2.0).sin();
    let falloff = (1.0 - u).max(0.0);
    sx += -local_z * inv_r * tang * falloff;
    sz += local_x * inv_r * tang * falloff;
    const LIMIT: f32 = 4.0;
    [sx.clamp(-LIMIT, LIMIT), sz.clamp(-LIMIT, LIMIT)]
}

/// Packs one slope pair as an `Rgba16Float` texel (rg = slope, ba = 0). `0.0` stays the zero bits.
#[must_use]
pub fn slope_texel_f16(slope: [f32; 2]) -> [u16; 4] {
    [f32_to_f16_bits(slope[0]), f32_to_f16_bits(slope[1]), 0, 0]
}

/// Raster of `stamps` into `size` by `size` slope pairs. See [`ContactRippleField::raster`].
pub(crate) fn raster_stamps(stamps: &[ContactStamp], center: [f32; 2], half: f32, size: u32) -> Vec<f32> {
    let texels = size as usize;
    let mut out = vec![0.0f32; texels.saturating_mul(texels).saturating_mul(2)];
    if size == 0 || !(half.is_finite() && half > 0.0) || !center[0].is_finite() || !center[1].is_finite() {
        return out;
    }
    let n = size as f32;
    let span = half * 2.0;
    for stamp in stamps {
        if !(stamp.x.is_finite() && stamp.z.is_finite()) || stamp.radius <= 0.0 || stamp.amplitude == 0.0 {
            continue;
        }
        let x0 = (((stamp.x - stamp.radius - center[0]) / span + 0.5) * n).floor() as i32;
        let x1 = (((stamp.x + stamp.radius - center[0]) / span + 0.5) * n).ceil() as i32;
        let z0 = (((stamp.z - stamp.radius - center[1]) / span + 0.5) * n).floor() as i32;
        let z1 = (((stamp.z + stamp.radius - center[1]) / span + 0.5) * n).ceil() as i32;
        let x0 = x0.clamp(0, size as i32);
        let x1 = x1.clamp(0, size as i32);
        let z0 = z0.clamp(0, size as i32);
        let z1 = z1.clamp(0, size as i32);
        for z in z0..z1 {
            for x in x0..x1 {
                let u = (x as f32 + 0.5) / n;
                let v = (z as f32 + 0.5) / n;
                let wx = center[0] + (u - 0.5) * span;
                let wz = center[1] + (v - 0.5) * span;
                let (lx, lz) = rotate(wx - stamp.x, wz - stamp.z, -stamp.spin);
                let slope = sprite_slope(lx, lz, stamp.radius, stamp.spin);
                if slope[0] == 0.0 && slope[1] == 0.0 {
                    continue;
                }
                let i = ((z as usize) * texels + x as usize) * 2;
                out[i] = (out[i] + slope[0] * stamp.amplitude).clamp(-8.0, 8.0);
                out[i + 1] = (out[i + 1] + slope[1] * stamp.amplitude).clamp(-8.0, 8.0);
            }
        }
    }
    out
}

fn rotate(x: f32, z: f32, radians: f32) -> (f32, f32) {
    let (s, c) = radians.sin_cos();
    (c * x - s * z, s * x + c * z)
}

fn spin_radians(pos: [f32; 3], serial: u64) -> f32 {
    let mut h = serial.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for component in pos {
        h ^= component.to_bits() as u64;
        h = h.wrapping_mul(0x100_0000_01B3);
    }
    let unit = ((h >> 40) as u32 & 0x00ff_ffff) as f32 / 16_777_216.0;
    unit * std::f32::consts::TAU
}

/// Round-to-nearest-even binary16, for the contact map's upload. Finite values only; a non-finite
/// input becomes the zero bits so a bad stamp cannot poison the texture.
fn f32_to_f16_bits(value: f32) -> u16 {
    if !value.is_finite() {
        return 0;
    }
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let frac = bits & 0x7f_ffff;
    if exp == 0 {
        return sign;
    }
    let mut exp_f = exp - 127 + 15;
    if exp_f >= 31 {
        return sign | 0x7c00;
    }
    if exp_f <= 0 {
        if exp_f < -10 {
            return sign;
        }
        let shift = (1 - exp_f) as u32;
        let wide = (frac | 0x80_0000) >> shift;
        let round = (wide >> 13) as u16;
        let rest = wide & 0x1fff;
        let up = rest > 0x1000 || (rest == 0x1000 && (round & 1) == 1);
        return sign | round.saturating_add(u16::from(up));
    }
    let mut mantissa = (frac >> 13) as u16;
    let rest = frac & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && (mantissa & 1) == 1) {
        mantissa += 1;
        if mantissa == 0x400 {
            mantissa = 0;
            exp_f += 1;
            if exp_f >= 31 {
                return sign | 0x7c00;
            }
        }
    }
    sign | ((exp_f as u16) << 10) | mantissa
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonempty(raster: &[f32]) -> bool {
        raster.iter().any(|v| v.to_bits() != 0.0f32.to_bits())
    }

    #[test]
    fn a_ripple_appears_at_the_contact_and_fades_to_zero() {
        let mut field = ContactRippleField::default();
        let serial = put_water_ripple(&mut field, [1.0, 0.0, 2.0], 1.0, 0.8).expect("put");
        assert_eq!(serial, 1);
        assert_eq!(field.len(), 1);
        let born = field.raster([1.0, 2.0], 4.0, 32);
        assert!(nonempty(&born), "a sprite covers texels around the contact");
        field.tick(RIPPLE_LIFETIME_SECS * 0.5);
        assert_eq!(field.len(), 1);
        field.tick(RIPPLE_LIFETIME_SECS * 0.5);
        assert!(field.is_empty(), "the sprite is gone at its lifetime");
        let gone = field.raster([1.0, 2.0], 4.0, 32);
        assert!(
            gone.iter().all(|v| v.to_bits() == 0.0f32.to_bits()),
            "a finished sprite leaves an all-zero map"
        );
    }

    #[test]
    fn the_capacity_limit_drops_the_oldest() {
        let mut field = ContactRippleField::default();
        for i in 0..CONTACT_RIPPLE_CAPACITY + 3 {
            put_water_ripple(&mut field, [i as f32, 0.0, 0.0], 0.4, 0.2).expect("put");
        }
        assert_eq!(field.len(), CONTACT_RIPPLE_CAPACITY);
        assert_eq!(field.dropped(), 3);
        let mut stamps = Vec::new();
        field.push_stamps(&mut stamps);
        assert_eq!(stamps.len(), CONTACT_RIPPLE_CAPACITY);
        assert!(
            stamps.iter().all(|s| s.x >= 3.0),
            "the first three sprites were dropped"
        );
    }

    #[test]
    fn a_zero_slope_leaves_the_normal_bits_unchanged() {
        let base = [0.1f32, 0.98, -0.15];
        let same = blend_normal(base, [0.0, 0.0]);
        assert_eq!(same[0].to_bits(), base[0].to_bits());
        assert_eq!(same[1].to_bits(), base[1].to_bits());
        assert_eq!(same[2].to_bits(), base[2].to_bits());
        let wave = [0.25f32, -0.5];
        let off = apply_contact_slope(wave, [0.4, -0.2], false);
        assert_eq!(off[0].to_bits(), wave[0].to_bits());
        assert_eq!(off[1].to_bits(), wave[1].to_bits());
        let zero_contact = apply_contact_slope(wave, [0.0, 0.0], true);
        assert_eq!(zero_contact[0].to_bits(), wave[0].to_bits());
        assert_eq!(zero_contact[1].to_bits(), wave[1].to_bits());
        let empty = ContactRippleField::default().raster([0.0, 0.0], CONTACT_HALF_M, 8);
        assert!(empty.iter().all(|v| v.to_bits() == 0));
        assert_eq!(slope_texel_f16([0.0, 0.0]), [0, 0, 0, 0]);
    }

    #[test]
    fn bad_params_are_refused_and_do_not_drop_a_live_sprite() {
        let mut field = ContactRippleField::default();
        put_water_ripple(&mut field, [0.0; 3], 1.0, 1.0).expect("put");
        assert_eq!(
            put_water_ripple(&mut field, [f32::NAN, 0.0, 0.0], 1.0, 1.0),
            Err(RippleParamError::NonFinite)
        );
        assert_eq!(
            put_water_ripple(&mut field, [0.0; 3], 0.0, 1.0),
            Err(RippleParamError::Size)
        );
        assert_eq!(
            put_water_ripple(&mut field, [0.0; 3], 1.0, -0.2),
            Err(RippleParamError::Strength)
        );
        assert_eq!(field.len(), 1);
        assert_eq!(field.dropped(), 0);
        field.tick(0.0);
        field.tick(f32::NAN);
        assert_eq!(field.len(), 1);
    }

    #[test]
    fn hull_wading_and_splash_follow_speed_and_the_waterline() {
        let slow = hull_contact_emit(0.2, 0.4, 0.4).expect("moving waterline");
        let fast = hull_contact_emit(2.0, 0.4, 0.4).expect("faster");
        assert!(fast.0 > slow.0, "size scales with speed: {slow:?} {fast:?}");
        let jump = hull_contact_emit(0.2, 0.9, 0.1).expect("submerged change");
        assert!(
            jump.0 > slow.0 && jump.1 > slow.1,
            "size and strength scale with the change"
        );
        assert!(hull_contact_emit(0.0, 0.0, 0.0).is_none(), "a dry hull");
        assert!(hull_contact_emit(0.0, 0.4, 0.4).is_none(), "resting on the line");
        assert!(
            hull_contact_emit(3.0, 1.0, 1.0).is_none(),
            "fully under, not crossing"
        );

        assert!(wading_emit(0.01, 0.2).is_none());
        assert!(wading_emit(0.5, 0.0).is_none());
        let walk = wading_emit(1.0, 0.3).expect("wading");
        let run = wading_emit(2.5, 0.3).expect("running");
        assert!(run.0 > walk.0);

        assert!(splash_emit(0.39, 2.0).is_none());
        assert!(splash_emit(2.0, 0.0).is_none());
        let light = splash_emit(1.0, 0.5).expect("light");
        let heavy = splash_emit(1.0, 8.0).expect("heavy");
        assert!(heavy.0 >= light.0 && heavy.1 >= light.1);

        let mut field = ContactRippleField::default();
        assert!(field.note_hull(7, [0.0, 0.0, 0.0], 1.0, 0.5, 0.0));
        assert!(
            !field.note_hull(7, [0.05, 0.0, 0.0], 1.0, 0.5, 0.5),
            "inside the spacing"
        );
        assert!(field.note_wading(3, [0.0, 0.0, 0.0], 0.5, 0.2));
        assert!(!field.note_wading(3, [0.1, 0.0, 0.0], 0.5, 0.2));
        assert!(
            !field.note_splash(9, [0.0, 0.0, 0.0], 2.0, 1.0, 1.0, 0.0),
            "first sample"
        );
        assert!(field.note_splash(9, [0.0, 0.0, 0.0], 2.0, 1.0, -0.2, 0.0));
        assert!(
            !field.note_splash(9, [0.0, 0.0, 0.0], 2.0, 1.0, -0.4, 0.0),
            "already splashed"
        );
        assert!(
            !field.note_splash(9, [0.0, 0.0, 0.0], 2.0, 1.0, 0.4, 0.0),
            "back above"
        );
        assert!(
            field.note_splash(9, [0.0, 0.0, 0.0], 2.0, 1.0, -0.1, 0.0),
            "armed again"
        );
    }

    #[test]
    fn the_procedural_ring_is_zero_outside_and_spin_changes_it() {
        assert_eq!(sprite_slope(0.0, 0.0, 1.0, 0.2), [0.0, 0.0]);
        assert_eq!(sprite_slope(2.0, 0.0, 1.0, 0.2), [0.0, 0.0]);
        let a = sprite_slope(0.4, 0.1, 1.0, 0.2);
        let b = sprite_slope(0.4, 0.1, 1.0, 1.7);
        assert!(a[0] != 0.0 || a[1] != 0.0, "{a:?}");
        assert_ne!(a, b, "spin is part of the slope");
    }

    #[test]
    fn the_same_clock_tick_ages_the_field_once() {
        let mut field = ContactRippleField::default();
        put_water_ripple(&mut field, [0.0; 3], 1.0, 1.0).expect("put");
        let clock = WaterClock {
            tick: 4,
            step_seconds: RIPPLE_LIFETIME_SECS as f64,
            running: true,
        };
        field.tick_clock(&clock);
        assert!(field.is_empty());
        put_water_ripple(&mut field, [0.0; 3], 1.0, 1.0).expect("put");
        field.tick_clock(&clock);
        assert_eq!(field.len(), 1, "the same tick does not age again");
        let held = WaterClock {
            running: false,
            ..clock
        };
        field.tick_clock(&held);
        assert_eq!(field.len(), 1);
    }
}
