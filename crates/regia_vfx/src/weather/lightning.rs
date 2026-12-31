// SPDX-License-Identifier: MPL-2.0
//! Lightning strikes: [`Weather::strike`] flashes the sky, the clouds, the fog's in-scatter and the
//! image light on the frame it is called, and draws a lit bolt.
//!
//! A [`Strike`] is a pure value: its flash envelope ([`Strike::envelope`]) and its bolt geometry
//! ([`bolt_channels`], [`bolt_mesh`]) are functions of its fields alone, with the seed driving a
//! SplitMix64 stream (Steele, Lea & Flood 2014). Two clients handed the same strike draw the same
//! bolt bit for bit: the geometry uses only IEEE-754 add, subtract, multiply, divide and square
//! root, which every platform rounds the same way.
//!
//! - **Channel.** Midpoint displacement (Fournier, Fussell & Carpenter 1982) from the cloud base
//!   down to [`Strike::position`]: each level splits every segment and moves the midpoint across
//!   it by a seeded fraction of its length ([`Strike::jaggedness`]). Branches leave the upper part
//!   of the channel downward and outward and are displaced the same way, two levels coarser
//!   (the branched channel of Reed & Wyvill 1994).
//! - **Flash.** Up to [`MAX_STROKES`] return strokes, the first at age 0 at full brightness, the
//!   rest at seeded times and strengths; each decays as `1 / (1 + (Δt / τ)²)`. A window fades the
//!   sum over the last quarter of [`Strike::duration_s`] and is exactly zero from it on.
//! - **Frame.** [`drive_lightning`] runs in `PostUpdate`, so a strike made anywhere in `Update`
//!   lights that frame. It writes [`SkyFlash`] (sky, cloud and fog ambient, fill light), and keeps
//!   one emissive bolt mesh and one point light per live strike, tagged [`LightningBolt`].
//!
//! The flash is not limited by the photosensitivity gate (`regia_core::flash`): a host that strikes
//! often should space its strikes or lower [`Strike::intensity`].

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_render::{CpuMaterial, CpuMesh, LabVertex, MeshRenderer, NotShadowCaster, PointLight};
use regia_scene::weather::SkyFlash;
use regia_scene::{GlobalTransform, Transform};

use super::Weather;

/// Most return strokes one strike flashes.
pub const MAX_STROKES: u32 = 8;

/// Most branches one bolt grows.
pub const MAX_BRANCHES: u32 = 12;

/// Most midpoint-displacement levels of the main channel (`2^8` = 256 segments).
pub const MAX_BOLT_DETAIL: u32 = 8;

/// Most strikes live at once; [`Weather::strike`] drops the oldest past this.
pub const MAX_LIVE_STRIKES: usize = 8;

/// Ages within this much of [`Strike::duration_s`] count as over, so a strike stepped in whole
/// frames ends on the frame its duration names despite the rounding of the summed frame times.
pub const STRIKE_END_EPSILON_S: f64 = 1.0e-6;

/// Fraction of the duration the window fades the flash over at the end.
const FADE_FRACTION: f64 = 0.25;

/// A stroke's decay time as a fraction of the duration.
const STROKE_TAU_FRACTION: f64 = 0.08;

/// Seed salt of the flash stream, so it does not repeat the geometry stream.
const FLASH_SALT: u64 = 0xA076_1D64_78BD_642F;

/// One lightning strike. Every field is a parameter: the defaults are a generic cloud-to-ground
/// bolt a kilometer and a half tall.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Strike {
    /// Where the bolt meets the ground (world meters).
    pub position: [f32; 3],
    /// Peak illuminance the flash adds to the scene from the sky (lux). The sky, the clouds and
    /// the fog take `intensity / π` as radiance (cd/m²). Negative or non-finite reads as 0.
    pub intensity: f32,
    /// Seed of the bolt's shape and of the stroke times: the same seed draws the same bolt.
    pub seed: u64,
    /// Seconds from the strike until the flash, the bolt and its light are gone. Non-finite or
    /// non-positive reads as no strike.
    pub duration_s: f32,
    /// Linear RGB tint of the flash, the bolt and its light (normalized to unit luminance).
    pub color: [f32; 3],
    /// Height of the cloud base the bolt starts from, above [`Self::position`] (meters).
    pub cloud_base_m: f32,
    /// Radius of the main channel (meters); branches are half as thick.
    pub bolt_radius_m: f32,
    /// Radiance of the bolt's surface at the flash's peak (cd/m²).
    pub bolt_radiance: f32,
    /// Midpoint-displacement levels of the main channel (clamped to `1..=`[`MAX_BOLT_DETAIL`]).
    pub detail: u32,
    /// How far each midpoint moves across its segment, as a fraction of the segment's length
    /// (clamped to `0..=1`).
    pub jaggedness: f32,
    /// Branches off the main channel (clamped to [`MAX_BRANCHES`]).
    pub branches: u32,
    /// Return strokes in the flash (clamped to `1..=`[`MAX_STROKES`]).
    pub strokes: u32,
    /// Luminous power of the bolt's point light at the peak (lumens). 0 draws no light.
    pub light_lumens: f32,
    /// Influence radius of the bolt's point light (meters).
    pub light_radius_m: f32,
}

impl Default for Strike {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            intensity: 40.0,
            seed: 0,
            duration_s: 0.4,
            color: [0.82, 0.88, 1.0],
            cloud_base_m: 1500.0,
            bolt_radius_m: 0.8,
            bolt_radiance: 1.0e6,
            detail: 6,
            jaggedness: 0.3,
            branches: 4,
            strokes: 3,
            light_lumens: 2.0e9,
            light_radius_m: 3000.0,
        }
    }
}

/// A strike in progress inside a [`Weather`].
#[derive(Debug, Clone, PartialEq)]
pub(super) struct LiveStrike {
    /// Identity of the strike's bolt entities ([`LightningBolt::strike`]).
    pub(super) id: u64,
    pub(super) strike: Strike,
    /// Seconds since the strike's first frame.
    pub(super) age_s: f64,
}

/// Marks the bolt mesh and the point light of one live strike; [`drive_lightning`] owns them and
/// despawns them when the strike ends.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LightningBolt {
    /// Which strike of the [`Weather`] the entity belongs to.
    pub strike: u64,
    /// `true` on the point light, `false` on the bolt mesh.
    pub light: bool,
}

/// The bolt meshes [`drive_lightning`] built, by strike id, so a mesh is built once per strike.
#[derive(Resource, Default)]
pub struct LightningMeshes {
    meshes: Vec<(u64, Arc<CpuMesh>)>,
}

/// SplitMix64 (Steele, Lea & Flood 2014): one 64-bit state, one add and two multiply-xorshift
/// rounds per draw.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, 1)` from the top 24 bits (exact in `f32`).
    fn unit(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 * (1.0 / 16_777_216.0)
    }

    /// Uniform in `[-1, 1)`.
    fn signed(&mut self) -> f32 {
        self.unit() * 2.0 - 1.0
    }
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn length(a: [f32; 3]) -> f32 {
    (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt()
}

fn normalize_or(a: [f32; 3], fallback: [f32; 3]) -> [f32; 3] {
    let len = length(a);
    if len.is_finite() && len > 1.0e-6 {
        scale(a, 1.0 / len)
    } else {
        fallback
    }
}

/// Two unit vectors across `dir` (unit): `(u, v)` with `u × v = dir`.
fn across(dir: [f32; 3]) -> ([f32; 3], [f32; 3]) {
    let helper = if dir[1].abs() < 0.9 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let u = normalize_or(cross(dir, helper), [1.0, 0.0, 0.0]);
    let v = cross(dir, u);
    (u, v)
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

/// Splits every segment of `points` `levels` times, moving each midpoint across its segment by
/// up to `jag` of the segment's length.
fn displace(points: Vec<[f32; 3]>, levels: u32, jag: f32, rng: &mut SplitMix64) -> Vec<[f32; 3]> {
    let mut points = points;
    for _ in 0..levels {
        let mut next = Vec::with_capacity(points.len() * 2);
        for pair in points.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let seg = sub(b, a);
            let len = length(seg);
            let (u, v) = across(normalize_or(seg, [0.0, -1.0, 0.0]));
            let offset = add(
                scale(u, rng.signed() * jag * len),
                scale(v, rng.signed() * jag * len),
            );
            next.push(a);
            next.push(add(scale(add(a, b), 0.5), offset));
        }
        if let Some(last) = points.last() {
            next.push(*last);
        }
        points = next;
    }
    points
}

impl Strike {
    /// [`Self::duration_s`] as seconds, `0` when it is not a positive finite number.
    #[must_use]
    pub fn duration(&self) -> f64 {
        let d = f64::from(self.duration_s);
        if d.is_finite() && d > 0.0 { d } else { 0.0 }
    }

    /// `true` once a strike `age_s` seconds old is over (within [`STRIKE_END_EPSILON_S`]). A NaN
    /// age is over.
    #[must_use]
    pub fn is_over(&self, age_s: f64) -> bool {
        age_s.is_nan() || age_s + STRIKE_END_EPSILON_S >= self.duration()
    }

    /// The flash's brightness `age_s` seconds after the strike, `0..=1`: `1` at age 0, exactly
    /// `0` once [`Self::is_over`]. A pure function of the strike and the age.
    #[must_use]
    pub fn envelope(&self, age_s: f64) -> f32 {
        if !age_s.is_finite() || age_s < 0.0 || self.is_over(age_s) {
            return 0.0;
        }
        let duration = self.duration();
        let strokes = self.strokes.clamp(1, MAX_STROKES);
        let mut rng = SplitMix64(self.seed ^ FLASH_SALT);
        let tau = duration * STROKE_TAU_FRACTION;
        // Later strokes spread over the first 70 % of the duration.
        let spacing = duration * 0.7 / f64::from(strokes);
        let mut at = 0.0_f64;
        let mut peak = 0.0_f64;
        for k in 0..strokes {
            let amplitude = if k == 0 {
                1.0
            } else {
                at += spacing * (0.5 + f64::from(rng.unit()));
                0.45 + 0.5 * f64::from(rng.unit())
            };
            if age_s >= at {
                let x = (age_s - at) / tau;
                peak = peak.max(amplitude / (1.0 + x * x));
            }
        }
        let fade_start = duration * (1.0 - FADE_FRACTION);
        let window = if age_s <= fade_start {
            1.0
        } else {
            let t = ((age_s - fade_start) / (duration * FADE_FRACTION)).clamp(0.0, 1.0);
            1.0 - t * t * (3.0 - 2.0 * t)
        };
        (peak * window).clamp(0.0, 1.0) as f32
    }

    /// [`Self::color`] scaled to unit luminance (white when it has none).
    #[must_use]
    pub fn tint(&self) -> [f32; 3] {
        let c = self.color.map(|c| finite_or(c, 0.0).max(0.0));
        let luma = 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
        if luma > 1.0e-6 {
            scale(c, 1.0 / luma)
        } else {
            [1.0; 3]
        }
    }

    /// The radiance the flash adds to the sky `age_s` seconds after the strike (cd/m², rgb):
    /// `tint × intensity / π × envelope`.
    #[must_use]
    pub fn sky_radiance(&self, age_s: f64) -> [f32; 3] {
        let lux = finite_or(self.intensity, 0.0).max(0.0);
        scale(self.tint(), lux / std::f32::consts::PI * self.envelope(age_s))
    }

    /// Where the channel leaves the cloud base (world meters): above [`Self::position`] by
    /// [`Self::cloud_base_m`], moved sideways by a seeded quarter of that height.
    #[must_use]
    pub fn channel_top(&self) -> [f32; 3] {
        let mut rng = SplitMix64(self.seed);
        let h = finite_or(self.cloud_base_m, 0.0).max(1.0);
        let dx = rng.signed() * 0.25 * h;
        let dz = rng.signed() * 0.25 * h;
        add(self.position, [dx, h, dz])
    }

    /// Where the bolt's point light sits: a tenth of the way up the channel's straight line.
    #[must_use]
    pub fn light_position(&self) -> [f32; 3] {
        add(self.position, scale(sub(self.channel_top(), self.position), 0.1))
    }

    /// The bolt's emissive material at `envelope` (`0..=1`) of its peak: black base, the tint as
    /// emission at [`Self::bolt_radiance`] × `envelope`.
    #[must_use]
    pub fn bolt_material(&self, envelope: f32) -> CpuMaterial {
        CpuMaterial {
            base_color: [0.0, 0.0, 0.0, 1.0],
            emissive: self.tint(),
            emissive_intensity: finite_or(self.bolt_radiance, 0.0).max(0.0) * envelope,
            roughness: 1.0,
            ..CpuMaterial::EMPTY
        }
    }

    /// The bolt's point light at `envelope` (`0..=1`) of its peak, at [`Self::light_position`].
    #[must_use]
    pub fn bolt_light(&self, envelope: f32) -> PointLight {
        PointLight {
            position: self.light_position(),
            color: self.tint(),
            intensity: finite_or(self.light_lumens, 0.0).max(0.0) * envelope,
            radius: finite_or(self.light_radius_m, 0.0).max(0.0),
            cast_shadows: false,
        }
    }
}

/// The bolt's channels as polylines (world meters): the main channel first, from the cloud base
/// down to [`Strike::position`], then each branch from where it leaves the channel. A pure
/// function of the strike.
#[must_use]
pub fn bolt_channels(strike: &Strike) -> Vec<Vec<[f32; 3]>> {
    let top = strike.channel_top();
    // The same stream continues after the two draws `channel_top` takes.
    let mut rng = SplitMix64(strike.seed);
    rng.next_u64();
    rng.next_u64();
    let detail = strike.detail.clamp(1, MAX_BOLT_DETAIL);
    let jag = finite_or(strike.jaggedness, 0.0).clamp(0.0, 1.0);
    let main = displace(vec![top, strike.position], detail, jag, &mut rng);
    let mut channels = vec![main];
    let branch_levels = detail.saturating_sub(2).max(1);
    let height = sub(top, strike.position)[1].max(1.0);
    for _ in 0..strike.branches.min(MAX_BRANCHES) {
        let main = &channels[0];
        // Branches leave the upper 70 % of the channel.
        let last = main.len() - 1;
        let pick = (rng.unit() * 0.7 * last as f32) as usize;
        let start = main[pick.min(last - 1)];
        let lateral = normalize_or([rng.signed(), 0.0, rng.signed()], [1.0, 0.0, 0.0]);
        let dir = normalize_or(
            add(lateral, [0.0, -0.8 - 0.6 * rng.unit(), 0.0]),
            [0.0, -1.0, 0.0],
        );
        let above = (start[1] - strike.position[1]).max(0.0);
        let len = (0.2 + 0.3 * rng.unit()) * above.max(0.05 * height);
        let end = add(start, scale(dir, len));
        let branch = displace(vec![start, end], branch_levels, jag, &mut rng);
        channels.push(branch);
    }
    channels
}

/// The bolt as a mesh in world space: every segment of [`bolt_channels`] a four-sided prism with
/// radial normals, the main channel [`Strike::bolt_radius_m`] thick and the branches half that.
/// A pure function of the strike: the same strike gives bit-equal vertices and indices.
#[must_use]
pub fn bolt_mesh(strike: &Strike) -> CpuMesh {
    let radius = finite_or(strike.bolt_radius_m, 0.0).max(0.0);
    let channels = bolt_channels(strike);
    let segments: usize = channels.iter().map(|c| c.len().saturating_sub(1)).sum();
    let mut vertices = Vec::with_capacity(segments * 8);
    let mut indices = Vec::with_capacity(segments * 24);
    for (n, channel) in channels.iter().enumerate() {
        let r = if n == 0 { radius } else { 0.5 * radius };
        for pair in channel.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            let (u, v) = across(normalize_or(sub(b, a), [0.0, -1.0, 0.0]));
            let sides = [u, v, scale(u, -1.0), scale(v, -1.0)];
            let base = vertices.len() as u32;
            for (end, t) in [(a, 0.0), (b, 1.0)] {
                for (k, side) in sides.iter().enumerate() {
                    vertices.push(LabVertex::from_pos_normal_uv(
                        add(end, scale(*side, r)),
                        *side,
                        [k as f32 * 0.25, t],
                    ));
                }
            }
            for k in 0..4_u32 {
                let k1 = (k + 1) % 4;
                let (a0, a1, b0, b1) = (base + k, base + k1, base + 4 + k, base + 4 + k1);
                indices.extend_from_slice(&[a0, b0, a1, a1, b0, b1]);
            }
        }
    }
    CpuMesh { vertices, indices }
}

/// FNV-1a (64-bit) over the bytes of [`bolt_mesh`]'s vertices then indices: two clients that
/// report the same value drew the same bolt bit for bit.
#[must_use]
pub fn bolt_geometry_hash(strike: &Strike) -> u64 {
    let mesh = bolt_mesh(strike);
    let vertices: &[u8] = bytemuck::cast_slice(&mesh.vertices);
    let indices: &[u8] = bytemuck::cast_slice(&mesh.indices);
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    for byte in vertices.iter().chain(indices) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// The flash of every live strike in `weather` as one [`SkyFlash`]: radiances add, the source is
/// the brightest strike's channel top.
#[must_use]
pub fn sky_flash(weather: &Weather) -> SkyFlash {
    let mut flash = SkyFlash::NONE;
    let mut brightest = 0.0_f32;
    for live in &weather.strikes {
        let r = live.strike.sky_radiance(live.age_s);
        flash.radiance = add(flash.radiance, r);
        let luma = 0.2126 * r[0] + 0.7152 * r[1] + 0.0722 * r[2];
        if luma > brightest {
            brightest = luma;
            flash.source = live.strike.channel_top();
        }
    }
    flash
}

/// The bolt entities [`drive_lightning`] owns: a mesh or a light each.
type BoltQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static LightningBolt,
        Option<&'static mut MeshRenderer>,
        Option<&'static mut PointLight>,
    ),
>;

/// Lights this frame's strikes, then ages them by the frame's time.
///
/// Writes [`SkyFlash`] ([`sky_flash`]; [`SkyFlash::NONE`] with no live strike), keeps one bolt mesh
/// and one point light per live strike at the strike's [`Strike::envelope`], despawns those of
/// ended strikes, then steps every strike by [`Time`] and drops the ones that are over. Runs in
/// `PostUpdate` before transform propagation (added by [`crate::weather::WeatherPlugin`]).
pub fn drive_lightning(
    time: Option<Res<Time>>,
    weather: Option<ResMut<Weather>>,
    flash: Option<ResMut<SkyFlash>>,
    meshes: Option<ResMut<LightningMeshes>>,
    mut bolts: BoltQuery<'_, '_>,
    mut commands: Commands,
) {
    let _span = tracing::debug_span!("drive_lightning").entered();
    let Some(mut meshes) = meshes else {
        commands.init_resource::<LightningMeshes>();
        return;
    };
    let Some(mut weather) = weather else {
        if let Some(mut flash) = flash
            && *flash != SkyFlash::NONE
        {
            *flash = SkyFlash::NONE;
        }
        for (entity, _, _, _) in &bolts {
            commands.entity(entity).despawn();
        }
        meshes.meshes.clear();
        return;
    };
    let next = sky_flash(&weather);
    match flash {
        Some(mut flash) => {
            if *flash != next {
                *flash = next;
            }
        }
        None if weather.strikes.is_empty() => {}
        None => commands.insert_resource(next),
    }
    // Existing entities: update or despawn.
    let mut have_mesh = Vec::new();
    let mut have_light = Vec::new();
    for (entity, bolt, renderer, light) in &mut bolts {
        let Some(live) = weather.strikes.iter().find(|s| s.id == bolt.strike) else {
            commands.entity(entity).despawn();
            continue;
        };
        let envelope = live.strike.envelope(live.age_s);
        if let Some(mut renderer) = renderer {
            renderer.material = Arc::new(live.strike.bolt_material(envelope));
            have_mesh.push(bolt.strike);
        }
        if let Some(mut light) = light {
            *light = live.strike.bolt_light(envelope);
            have_light.push(bolt.strike);
        }
    }
    meshes
        .meshes
        .retain(|(id, _)| weather.strikes.iter().any(|s| s.id == *id));
    for live in &weather.strikes {
        let envelope = live.strike.envelope(live.age_s);
        if !have_mesh.contains(&live.id) {
            let mesh = match meshes.meshes.iter().find(|(id, _)| *id == live.id) {
                Some((_, mesh)) => mesh.clone(),
                None => {
                    let mesh = Arc::new(bolt_mesh(&live.strike));
                    meshes.meshes.push((live.id, mesh.clone()));
                    mesh
                }
            };
            let mut renderer = MeshRenderer::new(mesh, Arc::new(live.strike.bolt_material(envelope)));
            renderer.gi_proxy = false;
            commands.spawn((
                LightningBolt {
                    strike: live.id,
                    light: false,
                },
                renderer,
                NotShadowCaster,
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ));
        }
        if !have_light.contains(&live.id) && live.strike.light_lumens > 0.0 {
            let at = live.strike.light_position();
            let place = Transform::from_translation(Vec3::from_array(at));
            commands.spawn((
                LightningBolt {
                    strike: live.id,
                    light: true,
                },
                live.strike.bolt_light(envelope),
                place,
                GlobalTransform::IDENTITY.mul_transform(&place),
            ));
        }
    }
    let dt = time.map_or(0.0, |t| f64::from(t.delta_secs()));
    weather.step_strikes(dt);
}

impl Weather {
    /// Starts a lightning strike on this frame: its flash, bolt and light show on the frame this is
    /// called (when called before `PostUpdate`) and are gone `strike.duration_s` later. Returns
    /// the strike's id ([`LightningBolt::strike`]). A strike with no duration is ignored (`None`).
    /// Past [`MAX_LIVE_STRIKES`] the oldest live strike ends early.
    ///
    /// For synced multiplayer lightning the host picks the frame and the strike (seed included)
    /// and every client calls this with the same value on that frame.
    pub fn strike(&mut self, strike: Strike) -> Option<u64> {
        if strike.duration() <= 0.0 {
            return None;
        }
        let id = self.next_strike_id;
        self.next_strike_id = self.next_strike_id.wrapping_add(1);
        if self.strikes.len() >= MAX_LIVE_STRIKES {
            self.strikes.remove(0);
        }
        self.strikes.push(LiveStrike {
            id,
            strike,
            age_s: 0.0,
        });
        Some(id)
    }

    /// The live strikes and their ages in seconds, oldest first.
    pub fn strikes(&self) -> impl Iterator<Item = (u64, &Strike, f64)> + '_ {
        self.strikes.iter().map(|s| (s.id, &s.strike, s.age_s))
    }

    /// Ages every live strike by `dt` seconds and drops the ones that are over. Non-finite or
    /// negative `dt` ages nothing. Not stopped by [`Weather::paused`]: a strike runs its course.
    pub fn step_strikes(&mut self, dt: f64) {
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        for live in &mut self.strikes {
            live.age_s += dt;
        }
        self.strikes.retain(|s| !s.strike.is_over(s.age_s));
    }
}
