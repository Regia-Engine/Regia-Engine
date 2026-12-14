// SPDX-License-Identifier: MPL-2.0
//! Geometry-derived room acoustics (ADR-11235 § 3): the space around the listener estimated
//! from the world with a budgeted ray probe, driving the reverb (RT60, density, damping) and a
//! few early reflections.
//!
//! **Probe**: [`RoomProbe`] casts rays along a Fibonacci sphere of directions, a batch per frame
//! (interleaved so every batch covers the whole sphere coarsely). The full set refreshes every
//! `directions / rays_per_frame` frames.
//!
//! **Estimate** ([`RoomEstimate`], from the latest answer of every direction): each direction
//! owns the solid angle `4π / n`. Volume `V = Σ dΩ d³ / 3` and surface `S = Σ dΩ d² / cos θ` over
//! the directions that hit, extrapolated to the whole sphere. The share of directions that miss is
//! the escape probability `f_open` (sound leaving into the open never returns): it acts as extra
//! absorption on every reflection, `α_eff = 1 − (1 − ᾱ)(1 − f_open)` with `ᾱ` the surfaces'
//! area-weighted mean, so a cave mouth decays fast and the deep end slowly. RT60 per band from
//! Eyring's formula `T = 0.161 V / (−S ln(1 − ᾱ) + 4 m V)` with the air term `m` (Kuttruff,
//! *Room Acoustics*, ch. 5; Sabine's `0.161 V / (S ᾱ)` is reported beside it). Enclosure is the
//! share of upper-hemisphere directions that hit something (the ground does not make a room);
//! echo density after 50 ms is `4π c³ t² / V` reflections per second (Kuttruff, ch. 4).
//!
//! **Early reflections**: hits are clustered into planes (normal within ~18°, offset within
//! 0.75 m); the [`RoomProbeSettings::early_reflections`] largest planes feed a first-order
//! image-source model (Allen & Berkley 1979, *Image method for efficiently simulating small-room
//! acoustics*, JASA 65): the source mirrored in each plane gives a path whose reflection point
//! must lie on the probed patch and see both ends ([`early_reflections`]).
//!
//! **Smoothing** ([`RoomProbe::step`]): enclosure, log volume, log RT60 and absorption move toward
//! the new estimate with a time constant, so walking from a cave mouth to its deep end morphs the
//! reverb continuously.

use regia_core::math::Vec3;

use super::geometry::{AcousticGeometry, AcousticMaterial, Bands, Crossing};

/// Air attenuation coefficient `m` per band (1/m, energy) at about 20 °C and 50 % humidity
/// (Kuttruff, *Room Acoustics*, air absorption table, rounded).
pub const AIR_ATTENUATION_PER_M: Bands = [0.0003, 0.001, 0.006];

/// Shortest and longest RT60 the estimate reports, seconds.
pub const RT60_RANGE: (f32, f32) = (0.05, 12.0);

/// Most directions a probe keeps.
pub const MAX_PROBE_DIRECTIONS: usize = 512;

/// Most early reflections an estimate keeps.
pub const MAX_EARLY_REFLECTIONS: usize = 8;

/// Fastest change of the smoothed enclosure and absorption, per second.
pub const MAX_LINEAR_RATE_PER_SEC: f32 = 1.0;

/// Fastest change of the smoothed log volume, log RT60 and log echo density, per second (a factor
/// of e).
pub const MAX_LOG_RATE_PER_SEC: f32 = 1.0;

const SPEED: f32 = crate::spatial::SPEED_OF_SOUND;

/// How the room probe samples and smooths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomProbeSettings {
    /// Directions on the sphere, 8..=[`MAX_PROBE_DIRECTIONS`].
    pub directions: usize,
    /// Rays cast per frame (the full sphere refreshes every `directions / rays_per_frame` frames).
    pub rays_per_frame: usize,
    /// Probe range, metres: a ray that hits nothing within it escapes into the open.
    pub max_range_m: f32,
    /// Planes kept for early reflections, 0..=[`MAX_EARLY_REFLECTIONS`].
    pub early_reflections: usize,
    /// Time constant of the estimate smoothing, seconds.
    pub smoothing_secs: f32,
}

impl Default for RoomProbeSettings {
    fn default() -> Self {
        Self {
            directions: 96,
            rays_per_frame: 24,
            max_range_m: 60.0,
            early_reflections: 6,
            smoothing_secs: 0.6,
        }
    }
}

/// A plane the probe found (a wall, cliff face, floor or roof patch).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReflectorPlane {
    /// A point on it (the centroid of its hits).
    pub point: Vec3,
    /// Unit normal facing the listener.
    pub normal: Vec3,
    /// Radius of the probed patch around `point`, metres.
    pub radius_m: f32,
    /// Area it stands for (sum of its hits' patches), m².
    pub area_m2: f32,
    /// Its dominant material.
    pub material: AcousticMaterial,
}

/// One early reflection: a delayed, filtered copy of the direct sound from a direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EarlyReflection {
    /// Delay after the direct sound, seconds.
    pub delay_s: f32,
    /// Level relative to the direct sound per band, dB (spreading over the longer path and the
    /// surface's absorption).
    pub gain_db: Bands,
    /// Unit direction the reflection arrives from (listener → reflection point).
    pub direction: Vec3,
    /// The reflecting surface's material.
    pub material: AcousticMaterial,
}

/// The estimated space around the listener.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomEstimate {
    /// Share of upper-hemisphere directions that hit something within range, 0 (open sky) ..= 1
    /// (a closed room or cave).
    pub enclosure: f32,
    /// Estimated volume, m³.
    pub volume_m3: f32,
    /// Estimated surface (the hit surfaces extrapolated to the sphere), m².
    pub surface_m2: f32,
    /// Effective absorption per band: the surfaces' area-weighted mean combined with the escape
    /// probability, `1 − (1 − ᾱ)(1 − f_open)`.
    pub absorption: Bands,
    /// Eyring reverberation time per band, seconds.
    pub rt60_s: Bands,
    /// Sabine reverberation time per band, seconds (for comparison).
    pub rt60_sabine_s: Bands,
    /// Mean free path `4V/S`, metres.
    pub mean_free_path_m: f32,
    /// Reflections per second 50 ms after the direct sound.
    pub echo_density_per_s: f32,
    /// The most common material among the hits.
    pub dominant_material: Option<AcousticMaterial>,
    /// Planes for early reflections, largest first.
    pub planes: Vec<ReflectorPlane>,
    /// Directions answered so far (`directions` once the first full sweep is done).
    pub answered: usize,
}

impl Default for RoomEstimate {
    fn default() -> Self {
        Self::OPEN_FIELD
    }
}

impl RoomEstimate {
    /// Free field: nothing around.
    pub const OPEN_FIELD: Self = Self {
        enclosure: 0.0,
        volume_m3: 0.0,
        surface_m2: 0.0,
        absorption: [1.0; 3],
        rt60_s: [RT60_RANGE.0; 3],
        rt60_sabine_s: [RT60_RANGE.0; 3],
        mean_free_path_m: 0.0,
        echo_density_per_s: 0.0,
        dominant_material: None,
        planes: Vec::new(),
        answered: 0,
    };

    /// The mid-band (1 kHz) RT60, seconds.
    pub fn rt60_mid(&self) -> f32 {
        self.rt60_s[1]
    }

    /// High-frequency damping 0..=1 for a reverb: how much faster the 4 kHz band decays than
    /// the 250 Hz band (`1 − T_high / T_low`).
    pub fn damping(&self) -> f32 {
        let lo = self.rt60_s[0].max(RT60_RANGE.0);
        (1.0 - self.rt60_s[2] / lo).clamp(0.0, 1.0)
    }
}

/// `n` unit directions on a Fibonacci sphere, ordered so any contiguous stride covers the sphere
/// (direction `i` of the probe is `fib[(i * stride) % n]` with a stride coprime to `n`).
pub fn fibonacci_sphere(n: usize) -> Vec<Vec3> {
    let n = n.max(1);
    let golden = std::f32::consts::PI * (3.0 - 5.0f32.sqrt());
    (0..n)
        .map(|i| {
            let y = 1.0 - 2.0 * (i as f32 + 0.5) / n as f32;
            let r = (1.0 - y * y).max(0.0).sqrt();
            let a = golden * i as f32;
            Vec3::new(r * a.cos(), y, r * a.sin())
        })
        .collect()
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// A stride near `n / batches` that is coprime with `n`, so batches interleave.
fn interleave_stride(n: usize, batches: usize) -> usize {
    let mut s = (n / batches.max(1)).max(1);
    while gcd(s, n) != 1 {
        s += 1;
    }
    s
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ProbeHit {
    distance: f32,
    normal: Vec3,
    material: AcousticMaterial,
}

/// The listener's room probe: per-direction answers, the raw estimate and the smoothed one.
#[derive(Clone, Debug)]
pub struct RoomProbe {
    settings: RoomProbeSettings,
    dirs: Vec<Vec3>,
    hits: Vec<Option<Option<ProbeHit>>>,
    cursor: usize,
    stride: usize,
    origin: Vec3,
    raw: RoomEstimate,
    smoothed: RoomEstimate,
    started: bool,
    rays_cast: u64,
}

impl RoomProbe {
    /// A probe with `settings` (directions and planes clamped to their ranges).
    pub fn new(settings: RoomProbeSettings) -> Self {
        let mut settings = settings;
        settings.directions = settings.directions.clamp(8, MAX_PROBE_DIRECTIONS);
        settings.early_reflections = settings.early_reflections.min(MAX_EARLY_REFLECTIONS);
        let n = settings.directions;
        let batches = n.div_ceil(settings.rays_per_frame.max(1));
        Self {
            settings,
            dirs: fibonacci_sphere(n),
            hits: vec![None; n],
            cursor: 0,
            stride: interleave_stride(n, batches),
            origin: Vec3::ZERO,
            raw: RoomEstimate::OPEN_FIELD,
            smoothed: RoomEstimate::OPEN_FIELD,
            started: false,
            rays_cast: 0,
        }
    }

    /// The settings in effect.
    pub fn settings(&self) -> &RoomProbeSettings {
        &self.settings
    }

    /// Rays cast since creation.
    pub fn rays_cast(&self) -> u64 {
        self.rays_cast
    }

    /// The unsmoothed estimate from the latest answers.
    pub fn raw(&self) -> &RoomEstimate {
        &self.raw
    }

    /// The smoothed estimate.
    pub fn estimate(&self) -> &RoomEstimate {
        &self.smoothed
    }

    /// Casts up to `min(rays_per_frame, budget)` probe rays from `listener` (decrementing
    /// `budget`), re-estimates and smooths over `dt`. A listener that jumped more than 10 m
    /// restarts the sweep and lands the smoothing on the next full estimate.
    pub fn step(
        &mut self,
        geom: &dyn AcousticGeometry,
        listener: Vec3,
        dt: f32,
        budget: &mut usize,
    ) -> &RoomEstimate {
        let _span = tracing::trace_span!("acoustics_room_probe").entered();
        if !listener.is_finite() {
            return &self.smoothed;
        }
        if self.started && self.origin.distance(listener) > 10.0 {
            self.hits.iter_mut().for_each(|h| *h = None);
            self.started = false;
        }
        self.origin = listener;
        let n = self.dirs.len();
        let count = self.settings.rays_per_frame.min(*budget).min(n);
        let range = if self.settings.max_range_m.is_finite() && self.settings.max_range_m > 1.0 {
            self.settings.max_range_m
        } else {
            60.0
        };
        for _ in 0..count {
            let i = (self.cursor * self.stride) % n;
            self.cursor = (self.cursor + 1) % n;
            let hit = geom.raycast(listener, self.dirs[i], range).map(|h| ProbeHit {
                distance: h.distance,
                normal: h.normal,
                material: h.material,
            });
            self.hits[i] = Some(hit);
        }
        *budget -= count;
        self.rays_cast += count as u64;
        self.raw = self.estimate_now(listener);
        let answered = self.raw.answered;
        if !self.started {
            // Until a full sweep is in, show the partial estimate as it is.
            self.smoothed = self.raw.clone();
            self.started = answered >= n;
            return &self.smoothed;
        }
        self.smooth_toward(dt);
        &self.smoothed
    }

    fn smooth_toward(&mut self, dt: f32) {
        if !(dt.is_finite() && dt > 0.0) {
            return;
        }
        let k = if self.settings.smoothing_secs > 1e-4 {
            1.0 - (-dt / self.settings.smoothing_secs).exp()
        } else {
            1.0
        };
        // Rate limits: linear quantities (0..1) at most 1 per second, log quantities at most a
        // factor e per second, so even a teleport across a cave mouth morphs instead of jumping.
        let max_lin = MAX_LINEAR_RATE_PER_SEC * dt;
        let max_log = MAX_LOG_RATE_PER_SEC * dt;
        let lin = |a: f32, b: f32| a + ((b - a) * k).clamp(-max_lin, max_lin);
        let log = |a: f32, b: f32| {
            if a > 0.0 && b > 0.0 {
                (a.ln() + ((b.ln() - a.ln()) * k).clamp(-max_log, max_log)).exp()
            } else {
                b
            }
        };
        let s = &mut self.smoothed;
        let r = &self.raw;
        s.enclosure = lin(s.enclosure, r.enclosure);
        s.volume_m3 = log(s.volume_m3, r.volume_m3);
        s.surface_m2 = log(s.surface_m2, r.surface_m2);
        s.mean_free_path_m = lin(s.mean_free_path_m, r.mean_free_path_m);
        s.echo_density_per_s = log(s.echo_density_per_s, r.echo_density_per_s);
        s.absorption = std::array::from_fn(|b| lin(s.absorption[b], r.absorption[b]));
        s.rt60_s = std::array::from_fn(|b| log(s.rt60_s[b], r.rt60_s[b]));
        s.rt60_sabine_s = std::array::from_fn(|b| log(s.rt60_sabine_s[b], r.rt60_sabine_s[b]));
        s.dominant_material = r.dominant_material;
        s.planes.clone_from(&r.planes);
        s.answered = r.answered;
    }

    fn estimate_now(&self, listener: Vec3) -> RoomEstimate {
        let n = self.dirs.len();
        let d_omega = 4.0 * std::f32::consts::PI / n as f32;
        let mut volume = 0.0f32;
        let mut surface = 0.0f32;
        let mut absorbed = [0.0f32; 3];
        let mut upper = 0usize;
        let mut upper_hit = 0usize;
        let mut answered = 0usize;
        let mut counts = [0usize; AcousticMaterial::ALL.len()];
        let mut planes: Vec<PlaneAcc> = Vec::new();
        // A missed ray leaves the space: its share of directions is the escape probability, which
        // acts as extra absorption on every reflection (below). Volume and surface come from the
        // directions that hit, extrapolated over the whole sphere.
        let mut hits = 0usize;
        for (dir, hit) in self.dirs.iter().zip(&self.hits) {
            let Some(hit) = hit else { continue };
            answered += 1;
            if dir.y > 0.05 {
                upper += 1;
            }
            if let Some(h) = hit {
                let d = h.distance.max(0.05);
                // The patch a direction sees is d² dΩ / cos θ (clamped at grazing incidence).
                let cos = dir.dot(h.normal).abs().max(0.2);
                let patch = d_omega * d * d / cos;
                volume += d_omega * d * d * d / 3.0;
                surface += patch;
                for (a, alpha) in absorbed.iter_mut().zip(h.material.absorption()) {
                    *a += patch * alpha;
                }
                hits += 1;
                if dir.y > 0.05 {
                    upper_hit += 1;
                }
                if let Some(k) = AcousticMaterial::ALL.iter().position(|m| *m == h.material) {
                    counts[k] += 1;
                }
                accumulate_plane(&mut planes, listener + *dir * d, h.normal, patch, h.material);
            }
        }
        if answered == 0 || hits == 0 || surface <= 0.0 {
            return RoomEstimate::OPEN_FIELD;
        }
        // Escape probability per reflection: the share of directions that leave. Combined with the
        // surfaces' own absorption as α_eff = 1 − (1 − ᾱ)(1 − f_open).
        let open = 1.0 - hits as f32 / answered as f32;
        let scale = answered as f32 / hits as f32;
        volume *= scale;
        surface *= scale;
        let absorption = absorbed.map(|a| 1.0 - (1.0 - (a * scale / surface).clamp(0.0, 1.0)) * (1.0 - open));
        let rt = |sabine: bool| -> Bands {
            std::array::from_fn(|b| {
                let alpha = absorption[b].clamp(1e-4, 0.999);
                let area_term = if sabine {
                    surface * alpha
                } else {
                    -surface * (1.0 - alpha).ln()
                };
                let t = 0.161 * volume / (area_term + 4.0 * AIR_ATTENUATION_PER_M[b] * volume);
                if t.is_finite() {
                    t.clamp(RT60_RANGE.0, RT60_RANGE.1)
                } else {
                    RT60_RANGE.0
                }
            })
        };
        let enclosure = if upper > 0 {
            upper_hit as f32 / upper as f32
        } else {
            0.0
        };
        let dominant_material = counts
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .max_by_key(|(_, c)| **c)
            .map(|(k, _)| AcousticMaterial::ALL[k]);
        let mut planes: Vec<ReflectorPlane> = planes.into_iter().map(PlaneAcc::finish).collect();
        planes.sort_by(|a, b| b.area_m2.total_cmp(&a.area_m2));
        planes.truncate(self.settings.early_reflections);
        RoomEstimate {
            enclosure,
            volume_m3: volume,
            surface_m2: surface,
            absorption,
            rt60_s: rt(false),
            rt60_sabine_s: rt(true),
            mean_free_path_m: 4.0 * volume / surface,
            echo_density_per_s: 4.0 * std::f32::consts::PI * SPEED.powi(3) * 0.05f32.powi(2)
                / volume.max(1.0),
            dominant_material,
            planes,
            answered,
        }
    }
}

struct PlaneAcc {
    normal_sum: Vec3,
    point_sum: Vec3,
    weight: f32,
    area: f32,
    hits: Vec<Vec3>,
    materials: [f32; AcousticMaterial::ALL.len()],
}

impl PlaneAcc {
    fn normal(&self) -> Vec3 {
        self.normal_sum.normalize_or_zero()
    }
    fn point(&self) -> Vec3 {
        self.point_sum / self.weight.max(1e-6)
    }
    fn finish(self) -> ReflectorPlane {
        let point = self.point();
        let radius = self
            .hits
            .iter()
            .map(|p| p.distance(point))
            .fold(0.0f32, f32::max)
            .max((self.area / std::f32::consts::PI).sqrt());
        let k = self
            .materials
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or(0, |(k, _)| k);
        ReflectorPlane {
            point,
            normal: self.normal(),
            radius_m: radius,
            area_m2: self.area,
            material: AcousticMaterial::ALL[k],
        }
    }
}

fn accumulate_plane(
    planes: &mut Vec<PlaneAcc>,
    point: Vec3,
    normal: Vec3,
    patch: f32,
    material: AcousticMaterial,
) {
    let k = AcousticMaterial::ALL
        .iter()
        .position(|m| *m == material)
        .unwrap_or(0);
    for p in planes.iter_mut() {
        let n = p.normal();
        if n.dot(normal) > 0.95 && (point - p.point()).dot(n).abs() < 0.75 {
            p.normal_sum += normal * patch;
            p.point_sum += point * patch;
            p.weight += patch;
            p.area += patch;
            p.hits.push(point);
            p.materials[k] += patch;
            return;
        }
    }
    let mut materials = [0.0; AcousticMaterial::ALL.len()];
    materials[k] = patch;
    planes.push(PlaneAcc {
        normal_sum: normal * patch,
        point_sum: point * patch,
        weight: patch,
        area: patch,
        hits: vec![point],
        materials,
    });
}

/// First-order image-source reflections of `source` heard at `listener` off `planes`. A
/// reflection counts only when its reflection point lies within 1.5 patch radii of the probed
/// patch, both ends are on the plane's front side, and (with `geom`) both legs are clear.
/// Sorted by delay.
pub fn early_reflections(
    listener: Vec3,
    source: Vec3,
    planes: &[ReflectorPlane],
    geom: Option<&dyn AcousticGeometry>,
) -> Vec<EarlyReflection> {
    let direct = listener.distance(source).max(0.1);
    let mut out = Vec::new();
    let mut scratch: Vec<Crossing> = Vec::new();
    for plane in planes {
        let n = plane.normal;
        let ds = (source - plane.point).dot(n);
        let dl = (listener - plane.point).dot(n);
        if ds <= 0.05 || dl <= 0.05 {
            continue;
        }
        let image = source - n * (2.0 * ds);
        let path = listener.distance(image);
        // Reflection point: where listener → image crosses the plane.
        let t = dl / (dl + ds);
        let hit = listener + (image - listener) * t;
        if hit.distance(plane.point) > plane.radius_m * 1.5 + 0.5 {
            continue;
        }
        if let Some(geom) = geom {
            let lift = hit + n * 0.02;
            scratch.clear();
            geom.segment(listener, lift, &mut scratch);
            if !scratch.is_empty() {
                continue;
            }
            geom.segment(lift, source, &mut scratch);
            if !scratch.is_empty() {
                continue;
            }
        }
        let alpha = plane.material.absorption();
        let spreading = 20.0 * (direct / path).log10();
        let gain_db = [0, 1, 2].map(|b| spreading + 10.0 * (1.0 - alpha[b]).max(1e-6).log10());
        out.push(EarlyReflection {
            delay_s: (path - direct).max(0.0) / SPEED,
            gain_db,
            direction: (hit - listener).normalize_or_zero(),
            material: plane.material,
        });
    }
    out.sort_by(|a, b| a.delay_s.total_cmp(&b.delay_s));
    out
}

#[cfg(test)]
mod tests {
    use super::super::geometry::{AcousticPrimitives, OpenFace};
    use super::*;

    fn sweep(probe: &mut RoomProbe, geom: &dyn AcousticGeometry, at: Vec3) -> RoomEstimate {
        for _ in 0..64 {
            let mut budget = usize::MAX;
            probe.step(geom, at, 1.0 / 60.0, &mut budget);
        }
        probe.raw().clone()
    }

    fn cave() -> AcousticPrimitives {
        AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_cave(
                Vec3::new(0.0, 2.0, -10.0),
                Vec3::new(3.0, 2.0, 10.0),
                2.0,
                AcousticMaterial::WetRock,
                OpenFace::PosZ,
            )
    }

    #[test]
    fn a_closed_box_matches_eyring_for_its_size() {
        // A 10 × 4 × 8 m concrete room, probed from inside: V = 320 m³, S = 304 m².
        let room = AcousticPrimitives::new().with_cave(
            Vec3::new(0.0, 2.0, 0.0),
            Vec3::new(5.0, 2.0, 4.0),
            0.5,
            AcousticMaterial::Concrete,
            OpenFace::PosZ,
        );
        let closed = room.with_box(
            Vec3::new(0.0, 2.0, 4.25),
            Vec3::new(5.5, 2.5, 0.25),
            AcousticMaterial::Concrete,
        );
        let mut probe = RoomProbe::new(RoomProbeSettings {
            directions: 512,
            rays_per_frame: 512,
            ..Default::default()
        });
        let est = sweep(&mut probe, &closed, Vec3::new(0.3, 1.7, 0.2));
        assert_eq!(est.enclosure, 1.0);
        assert!(
            (est.volume_m3 - 320.0).abs() / 320.0 < 0.15,
            "volume {}",
            est.volume_m3
        );
        assert!((est.absorption[1] - 0.02).abs() < 1e-3);
        // Eyring with the true V and S, for comparison: within 30 % (the probe's S is biased by
        // oblique patches).
        let truth = 0.161 * 320.0 / (-304.0 * (1.0f32 - 0.02).ln() + 4.0 * 0.001 * 320.0);
        assert!(
            (est.rt60_mid() - truth).abs() / truth < 0.3,
            "rt60 {} vs {truth}",
            est.rt60_mid()
        );
        // Concrete reverberates long; Sabine and Eyring agree when ᾱ is small.
        assert!(est.rt60_mid() > 2.0);
        assert!((est.rt60_sabine_s[1] - est.rt60_s[1]).abs() / est.rt60_s[1] < 0.05);
    }

    #[test]
    fn open_ground_has_no_room() {
        let open = AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth);
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let est = sweep(&mut probe, &open, Vec3::new(0.0, 1.7, 0.0));
        // No room: nothing overhead (the reverb weight is the enclosure, ADR-11235), and the open
        // sky absorbs more than the ground alone.
        assert_eq!(est.enclosure, 0.0);
        assert!(
            est.absorption[1] > AcousticMaterial::Earth.absorption()[1],
            "{:?}",
            est.absorption
        );
    }

    #[test]
    fn deep_in_a_cave_rings_longer_than_at_its_mouth() {
        let geom = cave();
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let outside = sweep(&mut probe, &geom, Vec3::new(0.0, 1.7, 15.0)).clone();
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let mouth = sweep(&mut probe, &geom, Vec3::new(0.0, 1.7, -1.0)).clone();
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let deep = sweep(&mut probe, &geom, Vec3::new(0.0, 1.7, -17.0)).clone();
        assert!(outside.enclosure < 0.2, "outside {}", outside.enclosure);
        assert!(mouth.enclosure > outside.enclosure && deep.enclosure >= mouth.enclosure);
        assert!(
            deep.rt60_mid() > mouth.rt60_mid() * 1.5,
            "outside {} mouth {} deep {}",
            outside.rt60_mid(),
            mouth.rt60_mid(),
            deep.rt60_mid()
        );
        assert_eq!(deep.dominant_material, Some(AcousticMaterial::WetRock));
        assert!(deep.echo_density_per_s > mouth.echo_density_per_s);
    }

    #[test]
    fn walking_in_morphs_without_jumps() {
        let geom = cave();
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let mut prev: Option<f32> = None;
        let mut max_step = 0.0f32;
        // Walk from 10 m outside to 18 m deep at 1.5 m/s, 60 Hz.
        let frames = ((28.0 / 1.5) * 60.0) as usize;
        for f in 0..frames {
            let z = 10.0 - 28.0 * f as f32 / frames as f32;
            let mut budget = usize::MAX;
            let est = probe.step(&geom, Vec3::new(0.0, 1.7, z), 1.0 / 60.0, &mut budget);
            let rt = est.rt60_mid().ln();
            if let Some(p) = prev
                && f > 60
            {
                max_step = max_step.max((rt - p).abs());
            }
            prev = Some(rt);
        }
        // Under 3 % per frame in log RT60 once the first sweep is in.
        assert!(max_step < 0.03, "largest per-frame log-RT60 step {max_step}");
    }

    #[test]
    fn walls_give_image_source_reflections() {
        let geom = cave();
        let mut probe = RoomProbe::new(RoomProbeSettings {
            directions: 256,
            rays_per_frame: 256,
            ..Default::default()
        });
        let listener = Vec3::new(0.5, 1.7, -8.0);
        let est = sweep(&mut probe, &geom, listener).clone();
        assert!(!est.planes.is_empty() && est.planes.len() <= 6);
        let source = Vec3::new(-0.5, 1.0, -12.0);
        let refl = early_reflections(listener, source, &est.planes, Some(&geom));
        assert!(refl.len() >= 3, "{} reflections", refl.len());
        for r in &refl {
            assert!(r.delay_s > 0.0 && r.delay_s < 0.05, "{r:?}");
            assert!(r.gain_db.iter().all(|g| *g < 0.0 && *g > -30.0), "{r:?}");
        }
        // The nearest side wall (x = −3 for a source at x = −0.5): image at x = −5.5.
        let image = Vec3::new(-5.5, 1.0, -12.0);
        let expect = (listener.distance(image) - listener.distance(source)) / SPEED;
        assert!(
            refl.iter().any(|r| (r.delay_s - expect).abs() < 0.0015),
            "no side-wall reflection near {expect}: {refl:?}"
        );
        // Sorted by delay.
        assert!(refl.windows(2).all(|w| w[0].delay_s <= w[1].delay_s));
    }

    #[test]
    fn the_budget_caps_rays_per_frame() {
        let geom = cave();
        let mut probe = RoomProbe::new(RoomProbeSettings::default());
        let mut budget = 10;
        probe.step(&geom, Vec3::new(0.0, 1.7, -5.0), 1.0 / 60.0, &mut budget);
        assert_eq!(budget, 0);
        assert_eq!(probe.rays_cast(), 10);
        let mut budget = 1000;
        probe.step(&geom, Vec3::new(0.0, 1.7, -5.0), 1.0 / 60.0, &mut budget);
        assert_eq!(probe.rays_cast(), 34, "at most rays_per_frame (24) a frame");
        // A non-finite listener casts nothing.
        let mut budget = 1000;
        probe.step(&geom, Vec3::splat(f32::NAN), 1.0 / 60.0, &mut budget);
        assert_eq!(probe.rays_cast(), 34);
    }
}
