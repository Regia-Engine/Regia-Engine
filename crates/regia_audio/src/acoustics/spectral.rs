// SPDX-License-Identifier: MPL-2.0
//! Partial, frequency-dependent occlusion with edge diffraction (ADR-11235 § 2).
//!
//! Each occluding emitter owns a fan of rays from the listener to points spread over a disk of
//! [`OcclusionSettings::source_radius_m`] at the source (the centre ray first). Per ray:
//!
//! - **Open**: full energy in every band.
//! - **Blocked**: the energy transmitted through the solids it crosses (mass law per material,
//!   [`AcousticMaterial::transmission_loss_db`]) plus the energy diffracted around the obstacle
//!   along each edge path found by the detour search, incoherently summed.
//!
//! The band energies are averaged over the fan, so a boulder that hides half a wide source costs
//! about 3 dB, and one that hides all of it costs the diffraction loss: low bands bend around,
//! high bands drop first, and a bigger obstacle (a longer detour) costs more.
//!
//! **Diffraction** per edge path: the path-length difference `δ` (detour minus direct) gives the
//! Fresnel number `N = 2 δ f / c` per band and the barrier attenuation from the Kurze–Anderson
//! closed form of Maekawa's chart ([`barrier_attenuation_db`]; Maekawa 1968, *Noise reduction by
//! screens*, Applied Acoustics 1; Kurze & Anderson 1971, *Sound attenuation by barriers*, Applied
//! Acoustics 4). The edge is found by stepping a point out from the obstacle, perpendicular to the
//! direct path (over the top and to both sides), until both legs are clear, then bisecting.
//!
//! **Budget and amortisation**: [`SpectralOcclusion::step`] casts as many rays as the frame's
//! query budget allows, continuing round-robin through the fan; the detour search is cached and
//! redone only every [`OcclusionSettings::edge_refresh_frames`] frames or after the ends moved.
//! The target is smoothed per band in dB with a time constant and a rate limit, so the mixer
//! never sees a step (no zipper noise).

use regia_core::math::Vec3;

use super::geometry::{AcousticGeometry, BAND_HZ, Bands, Crossing};

/// Largest single-edge barrier attenuation, dB (thin screens measure 20–25 dB at most).
pub const MAX_BARRIER_DB: f32 = 25.0;

/// Largest fan an emitter keeps.
pub const MAX_FAN_RAYS: usize = 16;

/// Deepest band loss the occlusion reports, dB.
pub const MAX_OCCLUSION_DB: f32 = 80.0;

const SPEED_OF_SOUND: f32 = crate::spatial::SPEED_OF_SOUND;
const DETOUR_START_OFFSET_M: f32 = 0.25;
const DETOUR_BISECTIONS: usize = 3;
/// How far an end (listener or ray target) may move before cached answers about it are stale.
/// A reach check whose edge point or target lies farther than this from the points it was cast
/// between adds nothing until it is checked again.
const ENDS_MOVED_M: f32 = 0.5;
/// How far a reach check's edge point or target may move from the points it was cast between
/// before the check is cast again.
const REACH_RECHECK_M: f32 = 0.1;
/// Most edge points the search keeps (one per direction, see [`edge_dirs`]).
const MAX_EDGES: usize = 3;

fn normalized_max_detour(max_detour_m: f32) -> f32 {
    if max_detour_m.is_finite() {
        max_detour_m.max(DETOUR_START_OFFSET_M)
    } else {
        24.0
    }
}

/// Worst-case segment casts for one detour direction: doubling probes from 0.25 m up to `max`
/// (plus one probe at `max` when `max` is not hit by doubling) and 3 bisections, 2 casts each.
fn max_queries_per_direction(max_detour_m: f32) -> usize {
    let max = normalized_max_detour(max_detour_m);
    let mut steps = 0usize;
    let mut lo = 0.0f32;
    let mut offset = DETOUR_START_OFFSET_M;
    while offset <= max {
        steps += 1;
        lo = offset;
        offset *= 2.0;
    }
    if lo < max {
        steps += 1;
    }
    2 * (steps + DETOUR_BISECTIONS)
}

fn edge_dirs(dir: Vec3, count: usize) -> ([Vec3; 3], usize) {
    let (up, side) = basis(dir);
    match count {
        0 => ([Vec3::ZERO; 3], 0),
        1 => ([up, Vec3::ZERO, Vec3::ZERO], 1),
        2 => ([side, -side, Vec3::ZERO], 2),
        _ => ([up, side, -side], 3),
    }
}

/// The barrier attenuation (dB, ≥ 0) for Fresnel number `n`: Kurze–Anderson's closed form of
/// Maekawa's chart, `5 + 20 log10(√(2πN) / tanh √(2πN))` in the shadow, the `tan` branch in the
/// bright zone down to `N = −0.3` (where it reaches 0), capped at [`MAX_BARRIER_DB`].
pub fn barrier_attenuation_db(n: f32) -> f32 {
    if !n.is_finite() {
        return 0.0;
    }
    let tau = std::f32::consts::TAU;
    let db = if n >= 0.0 {
        let x = (tau * n).sqrt();
        if x < 1e-4 {
            5.0
        } else {
            5.0 + 20.0 * (x / x.tanh()).log10()
        }
    } else if n > -0.3 {
        let x = (tau * -n).sqrt();
        if x < 1e-4 {
            5.0
        } else {
            5.0 + 20.0 * (x / x.tan()).log10()
        }
    } else {
        0.0
    };
    db.clamp(0.0, MAX_BARRIER_DB)
}

/// The per-band diffraction loss (dB, ≥ 0) of an edge path `delta_m` longer than the direct one.
pub fn diffraction_loss_db(delta_m: f32) -> Bands {
    BAND_HZ.map(|f| barrier_attenuation_db(2.0 * delta_m.max(0.0) * f / SPEED_OF_SOUND))
}

/// How occlusion is sampled and smoothed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OcclusionSettings {
    /// Rays in an emitter's fan, 1..=[`MAX_FAN_RAYS`].
    pub rays_per_emitter: usize,
    /// Radius of the disk the fan spreads over at the source, metres.
    pub source_radius_m: f32,
    /// Edge directions the detour search tries: 3 = over the top and both sides, 2 = both sides,
    /// 1 = over the top, 0 = no diffraction (transmission only).
    pub edge_directions: usize,
    /// Longest detour searched, metres.
    pub max_detour_m: f32,
    /// Frames between detour searches of one emitter while nothing moves.
    pub edge_refresh_frames: u32,
    /// Time constant of the per-band smoothing, seconds.
    pub smoothing_secs: f32,
    /// Fastest per-band change, dB per second.
    pub max_db_per_sec: f32,
}

impl Default for OcclusionSettings {
    fn default() -> Self {
        Self {
            rays_per_emitter: 8,
            source_radius_m: 0.5,
            edge_directions: 3,
            max_detour_m: 24.0,
            edge_refresh_frames: 6,
            smoothing_secs: 0.15,
            max_db_per_sec: 60.0,
        }
    }
}

/// One fan ray's answer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RayResult {
    /// Whether any solid crosses the ray.
    pub blocked: bool,
    /// Transmission loss through everything it crosses, dB per band (0 when open).
    pub transmission_db: Bands,
    /// Distance from the listener to the middle of the first solid, metres.
    pub obstacle_m: f32,
}

/// What occlusion does to an emitter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpectralLoss {
    /// Level change per band, dB (≤ 0).
    pub band_db: Bands,
    /// Share of the fan's rays that are blocked, 0..=1.
    pub fraction_blocked: f32,
    /// The shortest edge detour found, metres (`None`: no edge, or nothing blocked).
    pub detour_m: Option<f32>,
    /// Edge paths found.
    pub edges: usize,
}

impl Default for SpectralLoss {
    fn default() -> Self {
        Self::OPEN
    }
}

impl SpectralLoss {
    /// No occlusion.
    pub const OPEN: Self = Self {
        band_db: [0.0; 3],
        fraction_blocked: 0.0,
        detour_m: None,
        edges: 0,
    };

    /// The broadband level change: the low band's (dB, ≤ 0).
    pub fn gain_db(&self) -> f32 {
        self.band_db[0]
    }

    /// The low-pass cutoff (Hz) whose 12 dB/octave slope loses the high band's excess over the
    /// low band at 4 kHz (a 2-pole response `10 log10(1 + (f/fc)⁴)`): 20 kHz when there is no
    /// excess, never below 150 Hz.
    pub fn cutoff_hz(&self) -> f32 {
        cutoff_for_excess(self.band_db[0] - self.band_db[2], BAND_HZ[2])
    }
}

/// The 2-pole low-pass cutoff that attenuates `f_hz` by `excess_db` more than the passband.
pub fn cutoff_for_excess(excess_db: f32, f_hz: f32) -> f32 {
    if !excess_db.is_finite() || excess_db < 0.05 {
        return 20_000.0;
    }
    let ratio = (10f32.powf(excess_db / 10.0) - 1.0).max(1e-9).powf(0.25);
    (f_hz / ratio).clamp(150.0, 20_000.0)
}

/// Combines a fan's ray answers and the edge detours into a loss.
pub fn combine(rays: &[RayResult], detours_m: &[f32], direct_m: f32) -> SpectralLoss {
    if rays.is_empty() {
        return SpectralLoss::OPEN;
    }
    let direct_m = direct_m.max(0.1);
    // Diffracted energy per band, summed over the edge paths (each also spreads over its longer
    // path), capped at full energy.
    let mut diffracted = [0.0f32; 3];
    for &delta in detours_m {
        let loss = diffraction_loss_db(delta);
        let spreading = (direct_m / (direct_m + delta.max(0.0))).powi(2);
        for (d, l) in diffracted.iter_mut().zip(loss) {
            *d += 10f32.powf(-l / 10.0) * spreading;
        }
    }
    let mut energy = [0.0f32; 3];
    let mut blocked = 0usize;
    for ray in rays {
        if !ray.blocked {
            for e in &mut energy {
                *e += 1.0;
            }
            continue;
        }
        blocked += 1;
        for ((e, tl), d) in energy.iter_mut().zip(ray.transmission_db).zip(diffracted) {
            *e += (10f32.powf(-tl / 10.0) + d).min(1.0);
        }
    }
    let n = rays.len() as f32;
    SpectralLoss {
        band_db: energy.map(|e| (10.0 * (e / n).max(1e-8).log10()).clamp(-MAX_OCCLUSION_DB, 0.0)),
        fraction_blocked: blocked as f32 / n,
        detour_m: detours_m.iter().copied().reduce(f32::min).filter(|_| blocked > 0),
        edges: if blocked > 0 { detours_m.len() } else { 0 },
    }
}

/// The fan point `index` of `count` on the disk of `radius` at `source`, perpendicular to the
/// listener→source axis (index 0 is the centre; the rest on a golden-angle spiral).
pub fn fan_point(listener: Vec3, source: Vec3, radius: f32, index: usize, count: usize) -> Vec3 {
    if index == 0 || count <= 1 || radius.is_nan() || radius <= 0.0 {
        return source;
    }
    let axis = (source - listener).normalize_or_zero();
    let (up, side) = basis(axis);
    let k = index as f32;
    let r = radius * (k / (count - 1) as f32).sqrt();
    let golden = std::f32::consts::PI * (3.0 - 5.0f32.sqrt());
    let a = k * golden;
    source + (up * a.sin() + side * a.cos()) * r
}

/// Two unit vectors perpendicular to `axis` and each other: "up" (toward world +Y) and "side".
fn basis(axis: Vec3) -> (Vec3, Vec3) {
    let mut up = Vec3::Y - axis * axis.dot(Vec3::Y);
    if up.length_squared() < 1e-6 {
        up = Vec3::X - axis * axis.dot(Vec3::X);
    }
    let up = up.normalize_or_zero();
    let side = axis.cross(up).normalize_or_zero();
    (up, side)
}

/// Casts one segment and sums its transmission loss. `scratch` is reused.
pub fn cast_ray(geom: &dyn AcousticGeometry, from: Vec3, to: Vec3, scratch: &mut Vec<Crossing>) -> RayResult {
    scratch.clear();
    geom.segment(from, to, scratch);
    let Some(first) = scratch.first() else {
        return RayResult::default();
    };
    let mut tl = [0.0f32; 3];
    for c in scratch.iter() {
        let loss = c.material.transmission_loss_db(c.thickness_m);
        for (t, l) in tl.iter_mut().zip(loss) {
            *t = (*t + l).min(MAX_OCCLUSION_DB);
        }
    }
    RayResult {
        blocked: true,
        transmission_db: tl,
        obstacle_m: first.entry_m + first.thickness_m * 0.5,
    }
}

/// Combines a fan's ray answers and the 3D edge points found on the blocked direct ray into a
/// loss. Each blocked ray computes its own path-length difference through each edge point it
/// reaches (`FanRay::reaches`: edge point → that ray's target is clear); an edge it does not reach
/// (a second solid stands between them, or not checked yet) adds nothing to it.
fn combine_with_edge_points(
    rays: &[FanRay],
    edge_points: &[Vec3],
    listener: Vec3,
    edge_target: Vec3,
) -> SpectralLoss {
    if rays.is_empty() {
        return SpectralLoss::OPEN;
    }
    let mut energy = [0.0f32; 3];
    let mut blocked = 0usize;
    for fan_ray in rays {
        let (ray, to) = (fan_ray.result, fan_ray.to);
        if !ray.blocked {
            for e in &mut energy {
                *e += 1.0;
            }
            continue;
        }
        blocked += 1;
        let direct_m = listener.distance(to).max(0.1);
        let mut diffracted = [0.0f32; 3];
        for (k, &p) in edge_points.iter().enumerate() {
            if !fan_ray.reaches_edge(k, p) {
                continue;
            }
            let delta = (listener.distance(p) + p.distance(to) - direct_m).max(0.0);
            let loss = diffraction_loss_db(delta);
            let spreading = (direct_m / (direct_m + delta)).powi(2);
            for (d, l) in diffracted.iter_mut().zip(loss) {
                *d += 10f32.powf(-l / 10.0) * spreading;
            }
        }
        for ((e, tl), d) in energy.iter_mut().zip(ray.transmission_db).zip(diffracted) {
            *e += (10f32.powf(-tl / 10.0) + d).min(1.0);
        }
    }
    let n = rays.len() as f32;
    let direct_ref = listener.distance(edge_target).max(0.1);
    let detour_m = if blocked > 0 {
        edge_points
            .iter()
            .map(|&p| (listener.distance(p) + p.distance(edge_target) - direct_ref).max(0.0))
            .reduce(f32::min)
    } else {
        None
    };
    SpectralLoss {
        band_db: energy.map(|e| (10.0 * (e / n).max(1e-8).log10()).clamp(-MAX_OCCLUSION_DB, 0.0)),
        fraction_blocked: blocked as f32 / n,
        detour_m,
        edges: if blocked > 0 { edge_points.len() } else { 0 },
    }
}

/// The mask bit of edge point `k` (at most [`MAX_EDGES`] edge points, see [`edge_dirs`]).
fn edge_bit(k: usize) -> u8 {
    1u8 << k.min(MAX_EDGES - 1)
}

/// One fan ray's latest answer, and which cached edge points reach its target.
#[derive(Clone, Copy, Debug)]
struct FanRay {
    result: RayResult,
    /// The ray's target point.
    to: Vec3,
    /// Bit `k`: a reach check for edge slot `k` was cast, between `reach_from[k]` and
    /// `reach_to[k]`.
    checked: u8,
    /// Bit `k`: that check found `reach_from[k]` → `reach_to[k]` clear.
    reaches: u8,
    /// The edge point each reach check was cast from.
    reach_from: [Vec3; MAX_EDGES],
    /// The target each reach check was cast to.
    reach_to: [Vec3; MAX_EDGES],
}

impl FanRay {
    /// A ray answer with no reach checks.
    fn new(result: RayResult, to: Vec3) -> Self {
        Self {
            result,
            to,
            checked: 0,
            reaches: 0,
            reach_from: [Vec3::ZERO; MAX_EDGES],
            reach_to: [Vec3::ZERO; MAX_EDGES],
        }
    }

    /// How far edge point `p` and the current target lie from the points slot `k`'s reach check
    /// was cast between (`None`: slot `k` was never checked).
    fn reach_drift(&self, k: usize, p: Vec3) -> Option<f32> {
        if k >= MAX_EDGES || self.checked & edge_bit(k) == 0 {
            return None;
        }
        Some(
            self.reach_from[k]
                .distance(p)
                .max(self.reach_to[k].distance(self.to)),
        )
    }

    /// Whether listener → edge point `p` (slot `k`) → this ray's target counts as a path: the
    /// latest check of slot `k` found it clear and neither end has moved more than
    /// `ENDS_MOVED_M` from where that check was cast.
    fn reaches_edge(&self, k: usize, p: Vec3) -> bool {
        self.reaches & edge_bit(k) != 0 && self.reach_drift(k, p).is_some_and(|d| d <= ENDS_MOVED_M)
    }

    /// Whether slot `k` needs a (new) reach check against edge point `p`: never checked, or an
    /// end moved more than `REACH_RECHECK_M` from where the last check was cast.
    fn reach_due(&self, k: usize, p: Vec3) -> bool {
        self.reach_drift(k, p).is_none_or(|d| d > REACH_RECHECK_M)
    }

    /// Records a reach check of slot `k` cast from `p` to the current target.
    fn record_reach(&mut self, k: usize, p: Vec3, clear: bool) {
        if k >= MAX_EDGES {
            return;
        }
        let bit = edge_bit(k);
        self.checked |= bit;
        self.reach_from[k] = p;
        self.reach_to[k] = self.to;
        if clear {
            self.reaches |= bit;
        } else {
            self.reaches &= !bit;
        }
    }
}

#[derive(Clone, Copy)]
struct DetourRay {
    listener: Vec3,
    source: Vec3,
    mid: Vec3,
    max: f32,
}

/// Probes one perpendicular direction `d` from `ray.mid`, strictly within `*budget`.
/// Returns `(edge_point, exhausted)`: `exhausted` is true only if `*budget` could not cover
/// another two-leg probe before the direction finished.
fn probe_direction(
    geom: &dyn AcousticGeometry,
    ray: DetourRay,
    d: Vec3,
    scratch: &mut Vec<Crossing>,
    budget: &mut usize,
) -> (Option<Vec3>, bool) {
    let mut clear = |p: Vec3, budget: &mut usize| -> Option<bool> {
        if *budget < 2 {
            return None;
        }
        *budget -= 1;
        scratch.clear();
        geom.segment(ray.listener, p, scratch);
        if !scratch.is_empty() {
            return Some(false);
        }
        *budget -= 1;
        geom.segment(p, ray.source, scratch);
        Some(scratch.is_empty())
    };
    let mut lo = 0.0f32;
    let mut offset = DETOUR_START_OFFSET_M;
    let mut found = None;
    while offset <= ray.max {
        match clear(ray.mid + d * offset, budget) {
            None => return (None, true),
            Some(true) => {
                found = Some(offset);
                break;
            }
            Some(false) => {
                lo = offset;
                offset *= 2.0;
            }
        }
    }
    if found.is_none() && lo < ray.max {
        match clear(ray.mid + d * ray.max, budget) {
            None => return (None, true),
            Some(true) => found = Some(ray.max),
            Some(false) => {}
        }
    }
    let Some(mut hi) = found else {
        return (None, false);
    };
    // Bisect toward the edge: three steps take the error under an eighth of the bracket.
    for _ in 0..DETOUR_BISECTIONS {
        let m = 0.5 * (lo + hi);
        match clear(ray.mid + d * m, budget) {
            None => return (Some(ray.mid + d * hi), true),
            Some(true) => hi = m,
            Some(false) => lo = m,
        }
    }
    (Some(ray.mid + d * hi), false)
}

/// Edge paths around the obstacle at `obstacle_m` from the listener on the direct path: up to
/// `settings.edge_directions` path-length differences, metres. Casts at most `*budget` segment
/// queries (decrementing `budget` for every segment cast) and stops when the remaining budget
/// cannot cover another two-leg probe. Returns an empty list if `listener`..`source` is clear.
pub fn find_detours(
    geom: &dyn AcousticGeometry,
    listener: Vec3,
    source: Vec3,
    obstacle_m: f32,
    settings: &OcclusionSettings,
    scratch: &mut Vec<Crossing>,
    budget: &mut usize,
) -> Vec<f32> {
    let axis = source - listener;
    let direct = axis.length();
    if !direct.is_finite() || direct <= 1e-3 || settings.edge_directions == 0 || *budget == 0 {
        return Vec::new();
    }
    // Verify the direct path is actually blocked before searching edges (no phantom detours).
    *budget -= 1;
    scratch.clear();
    geom.segment(listener, source, scratch);
    if scratch.is_empty() {
        return Vec::new();
    }
    let dir = axis / direct;
    let (dirs, dir_count) = edge_dirs(dir, settings.edge_directions);
    let ray = DetourRay {
        listener,
        source,
        mid: listener + dir * obstacle_m.clamp(0.0, direct),
        max: normalized_max_detour(settings.max_detour_m),
    };
    let mut out = Vec::new();
    for &d in &dirs[..dir_count] {
        let (pt, exhausted) = probe_direction(geom, ray, d, scratch, budget);
        if let Some(p) = pt {
            out.push((listener.distance(p) + p.distance(source) - direct).max(0.0));
        }
        if exhausted {
            break;
        }
    }
    out
}

/// The occlusion state of one emitter: the latest answer of each fan ray, the cached edge points
/// and the smoothed per-band loss.
#[derive(Clone, Debug)]
pub struct SpectralOcclusion {
    rays: Vec<Option<FanRay>>,
    next: usize,
    ray0_ends: Option<(Vec3, Vec3)>,
    edge_points: Vec<Vec3>,
    pending_edges: Vec<Vec3>,
    edge_dir_next: usize,
    detour_age: u32,
    detour_ends: Option<(Vec3, Vec3)>,
    target: SpectralLoss,
    smoothed: Bands,
    started: bool,
    scratch: Vec<Crossing>,
}

impl Default for SpectralOcclusion {
    fn default() -> Self {
        Self {
            rays: Vec::new(),
            next: 0,
            ray0_ends: None,
            edge_points: Vec::new(),
            pending_edges: Vec::new(),
            edge_dir_next: 0,
            detour_age: u32::MAX,
            detour_ends: None,
            target: SpectralLoss::OPEN,
            smoothed: [0.0; 3],
            started: false,
            scratch: Vec::new(),
        }
    }
}

impl SpectralOcclusion {
    /// A fresh state (open).
    pub fn new() -> Self {
        Self::default()
    }

    /// Casts up to `budget` segment queries (decremented) for this emitter: the next fan rays
    /// round-robin, then a detour search when one is due and the direct ray is blocked. Returns
    /// the queries spent. The target updates from every ray answered so far.
    pub fn step(
        &mut self,
        geom: &dyn AcousticGeometry,
        listener: Vec3,
        source: Vec3,
        settings: &OcclusionSettings,
        budget: &mut usize,
    ) -> usize {
        self.step_toward(geom, listener, source, &[], settings, budget)
    }

    /// [`SpectralOcclusion::step`] with explicit fan targets: ray `i` goes to
    /// `targets[i % targets.len()]` instead of the disk around `source` (an extended source passes
    /// [`crate::acoustics::PreparedSource::occlusion_targets`], points along the creek that carry
    /// equal shares of its energy, so a boulder hides only the part of the creek it covers). The
    /// edge search runs on ray 0 (`targets[0]`, or `source` when `targets` is empty) only when
    /// that ray is blocked; if it is clear, no detours are added. An empty `targets` is the disk.
    pub fn step_toward(
        &mut self,
        geom: &dyn AcousticGeometry,
        listener: Vec3,
        source: Vec3,
        targets: &[Vec3],
        settings: &OcclusionSettings,
        budget: &mut usize,
    ) -> usize {
        let fan = settings.rays_per_emitter.clamp(1, MAX_FAN_RAYS);
        if self.rays.len() != fan {
            self.rays = vec![None; fan];
            self.next = 0;
            self.ray0_ends = None;
        }
        let edge_target = targets.first().copied().unwrap_or(source);
        let mut spent = 0usize;
        // Moved endpoints reset ray 0 to the front and cancel any partial edge sweep.
        let endpoints_moved = self.ray0_ends.is_some_and(|(l, s)| {
            l.distance(listener) > ENDS_MOVED_M || s.distance(edge_target) > ENDS_MOVED_M
        });
        if endpoints_moved {
            self.next = 0;
            self.pending_edges.clear();
            self.edge_dir_next = 0;
        }
        for _ in 0..fan {
            if *budget == 0 {
                break;
            }
            let i = self.next;
            let to = if targets.is_empty() {
                fan_point(listener, source, settings.source_radius_m, i, fan)
            } else {
                targets[i % targets.len()]
            };
            let result = cast_ray(geom, listener, to, &mut self.scratch);
            // Reach checks carry the points they were cast between, so they are judged against
            // where they were made, not against last frame's target (see `FanRay::reach_due`).
            self.rays[i] = Some(match self.rays[i] {
                Some(old) => FanRay { result, to, ..old },
                None => FanRay::new(result, to),
            });
            if i == 0 {
                self.ray0_ends = Some((listener, to));
            }
            self.next = (i + 1) % fan;
            *budget -= 1;
            spent += 1;
            if self.next == 0 {
                break;
            }
        }
        let ray0_blocked = self
            .rays
            .first()
            .and_then(|r| *r)
            .filter(|r| r.result.blocked)
            .map(|r| (r.result, r.to));
        self.detour_age = self.detour_age.saturating_add(1);
        let total_dirs = settings.edge_directions.min(3);
        if let Some((r0, ray0_target)) = ray0_blocked.filter(|_| total_dirs > 0) {
            // Ray 0's answer counts as current while its ends are within `ENDS_MOVED_M` of where
            // it was cast (a farther move resets the cursor above, so ray 0 is re-cast first): a
            // visit that resumes mid-fan and stops at the wrap still searches.
            let ray0_fresh = self.ray0_ends.is_some_and(|(l, s)| {
                l.distance(listener) <= ENDS_MOVED_M && s.distance(edge_target) <= ENDS_MOVED_M
            });
            let detour_moved = self.detour_ends.is_none_or(|(l, s)| {
                l.distance(listener) > ENDS_MOVED_M || s.distance(edge_target) > ENDS_MOVED_M
            });
            let in_progress = self.edge_dir_next > 0 && self.edge_dir_next < total_dirs;
            let due = detour_moved || in_progress || self.detour_age >= settings.edge_refresh_frames.max(1);
            let worst_dir = max_queries_per_direction(settings.max_detour_m);
            if due && ray0_fresh && *budget >= worst_dir {
                let axis = ray0_target - listener;
                let direct = axis.length();
                if direct.is_finite() && direct > 1e-3 {
                    if !in_progress {
                        self.pending_edges.clear();
                        self.edge_dir_next = 0;
                    }
                    let dir = axis / direct;
                    let (dirs, dir_count) = edge_dirs(dir, total_dirs);
                    let ray = DetourRay {
                        listener,
                        source: ray0_target,
                        mid: listener + dir * r0.obstacle_m.clamp(0.0, direct),
                        max: normalized_max_detour(settings.max_detour_m),
                    };
                    while self.edge_dir_next < dir_count && *budget >= worst_dir {
                        let before = *budget;
                        let (pt, _exhausted) =
                            probe_direction(geom, ray, dirs[self.edge_dir_next], &mut self.scratch, budget);
                        spent += before - *budget;
                        if let Some(p) = pt {
                            self.pending_edges.push(p);
                        }
                        self.edge_dir_next += 1;
                    }
                    if self.edge_dir_next >= dir_count {
                        // Reach checks of the old edge points stay attached to the points they
                        // were cast from, so a moved or re-ordered edge is checked again.
                        std::mem::swap(&mut self.edge_points, &mut self.pending_edges);
                        self.pending_edges.clear();
                        // The search itself proved each edge → ray 0's target clear.
                        if let Some(Some(first)) = self.rays.first_mut() {
                            for (k, &p) in self.edge_points.iter().enumerate() {
                                first.record_reach(k, p, true);
                            }
                        }
                        self.edge_dir_next = 0;
                        self.detour_age = 0;
                        self.detour_ends = Some((listener, edge_target));
                    }
                }
            }
        } else {
            // Direct path is clear (or not yet cast), or diffraction is disabled: leave detours empty.
            self.edge_points.clear();
            self.pending_edges.clear();
            self.edge_dir_next = 0;
            self.detour_ends = None;
        }
        spent += self.check_edge_reach(geom, budget);
        let answered: Vec<FanRay> = self.rays.iter().flatten().copied().collect();
        self.target = combine_with_edge_points(&answered, &self.edge_points, listener, edge_target);
        spent
    }

    /// Checks, within `budget` (one segment query each), whether each cached edge point reaches
    /// the target of each blocked fan ray (edge point → target clear). An edge found around the
    /// solid on ray 0 only adds diffracted energy to a ray whose own path through it is open, so a
    /// second solid in front of a side sample keeps that sample at transmission. A check is cast
    /// again once its edge point or target has moved more than `REACH_RECHECK_M` from the points
    /// it was cast between, so a sample that slides behind (or out from behind) a second solid
    /// while the listener walks follows it. Unchecked pairs add nothing until a later frame checks
    /// them; a stale check is used until rechecked only while both ends stay within
    /// `ENDS_MOVED_M`. Returns the queries spent.
    fn check_edge_reach(&mut self, geom: &dyn AcousticGeometry, budget: &mut usize) -> usize {
        let mut spent = 0usize;
        if self.edge_points.is_empty() {
            return spent;
        }
        'rays: for fan_ray in self.rays.iter_mut().flatten() {
            if !fan_ray.result.blocked {
                continue;
            }
            for (k, &p) in self.edge_points.iter().enumerate() {
                if !fan_ray.reach_due(k, p) {
                    continue;
                }
                if *budget == 0 {
                    break 'rays;
                }
                *budget -= 1;
                spent += 1;
                self.scratch.clear();
                geom.segment(p, fan_ray.to, &mut self.scratch);
                fan_ray.record_reach(k, p, self.scratch.is_empty());
            }
        }
        spent
    }

    /// The loss the latest answers give (before smoothing).
    pub fn target(&self) -> SpectralLoss {
        self.target
    }

    /// Advances the smoothing by `dt` seconds toward the target and returns the smoothed per-band
    /// loss (dB). The first call lands on the target (a new emitter starts where it is). A NaN
    /// step holds.
    pub fn smooth(&mut self, dt: f32, settings: &OcclusionSettings) -> Bands {
        if !self.started {
            self.started = true;
            self.smoothed = self.target.band_db;
            return self.smoothed;
        }
        if !(dt.is_finite() && dt > 0.0) {
            return self.smoothed;
        }
        let k = if settings.smoothing_secs > 1e-4 {
            1.0 - (-dt / settings.smoothing_secs).exp()
        } else {
            1.0
        };
        let max_step = if settings.max_db_per_sec.is_finite() && settings.max_db_per_sec > 0.0 {
            settings.max_db_per_sec * dt
        } else {
            f32::INFINITY
        };
        for (s, goal) in self.smoothed.iter_mut().zip(self.target.band_db) {
            let step = ((goal - *s) * k).clamp(-max_step, max_step);
            *s += step;
            if (goal - *s).abs() < 0.01 {
                *s = goal;
            }
        }
        self.smoothed
    }

    /// The smoothed per-band loss (dB) without advancing.
    pub fn smoothed(&self) -> Bands {
        self.smoothed
    }

    /// The smoothed loss as a [`SpectralLoss`] (fraction and edges from the latest target).
    pub fn smoothed_loss(&self) -> SpectralLoss {
        SpectralLoss {
            band_db: self.smoothed,
            ..self.target
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::super::extended::ExtendedSource;
    use super::super::geometry::{AcousticHit, AcousticMaterial, AcousticPrimitives};
    use super::*;

    struct CountingGeometry {
        inner: AcousticPrimitives,
        segments: Arc<AtomicUsize>,
    }

    impl AcousticGeometry for CountingGeometry {
        fn raycast(&self, origin: Vec3, dir: Vec3, max_m: f32) -> Option<AcousticHit> {
            self.inner.raycast(origin, dir, max_m)
        }

        fn segment(&self, from: Vec3, to: Vec3, out: &mut Vec<Crossing>) {
            self.segments.fetch_add(1, Ordering::Relaxed);
            self.inner.segment(from, to, out);
        }
    }

    #[test]
    fn kurze_anderson_matches_maekawa_points() {
        // Maekawa's chart: 5 dB on the shadow line, about 13 dB at N = 1, 20 dB at N = 10
        // (10 log10(3 + 20N) ≈ 23 there), 0 dB at N = −0.3 and capped at 25 dB.
        assert!((barrier_attenuation_db(0.0) - 5.0).abs() < 1e-4);
        let one = barrier_attenuation_db(1.0);
        assert!((one - 13.0).abs() < 1.0, "{one}");
        let ten = barrier_attenuation_db(10.0);
        assert!((ten - 23.0).abs() < 1.5, "{ten}");
        assert!(barrier_attenuation_db(-0.3) < 0.1);
        assert!(barrier_attenuation_db(1e6) == MAX_BARRIER_DB);
        assert_eq!(barrier_attenuation_db(f32::NAN), 0.0);
        // Monotonic across the shadow line.
        let mut prev = 0.0;
        for i in -30..200 {
            let a = barrier_attenuation_db(i as f32 * 0.01);
            assert!(a + 1e-4 >= prev, "not monotonic at {i}");
            prev = a;
        }
        // Highs lose more than lows for the same detour.
        let loss = diffraction_loss_db(0.5);
        assert!(loss[0] < loss[1] && loss[1] < loss[2], "{loss:?}");
    }

    #[test]
    fn cutoff_inverts_the_two_pole_response() {
        for fc in [500.0f32, 2000.0, 8000.0] {
            let excess = 10.0 * (1.0 + (4000.0f32 / fc).powi(4)).log10();
            assert!((cutoff_for_excess(excess, 4000.0) - fc).abs() / fc < 1e-3);
        }
        assert_eq!(cutoff_for_excess(0.0, 4000.0), 20_000.0);
        assert_eq!(cutoff_for_excess(f32::NAN, 4000.0), 20_000.0);
    }

    fn settle(
        occ: &mut SpectralOcclusion,
        geom: &dyn AcousticGeometry,
        l: Vec3,
        s: Vec3,
        set: &OcclusionSettings,
    ) {
        for _ in 0..8 {
            let mut budget = 1000;
            occ.step(geom, l, s, set, &mut budget);
        }
    }

    #[test]
    fn a_boulder_dulls_and_thins_without_killing_the_creek() {
        let geom = AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_sphere(Vec3::new(0.0, 1.0, 0.0), 1.5, AcousticMaterial::Rock);
        let listener = Vec3::new(0.0, 1.0, 5.0);
        let creek = Vec3::new(0.0, 0.6, -5.0);
        let set = OcclusionSettings::default();
        let mut occ = SpectralOcclusion::new();
        settle(&mut occ, &geom, listener, creek, &set);
        let loss = occ.target();
        assert!(loss.fraction_blocked > 0.9, "{loss:?}");
        assert!(loss.edges >= 2, "found the edges: {loss:?}");
        let [lo, mid, hi] = loss.band_db;
        // Dull: highs drop first and far more; thin: the lows lose a few dB; not killed.
        assert!(hi < mid && mid < lo, "{:?}", loss.band_db);
        assert!(lo > -10.0 && lo < -1.0, "low band {lo}");
        assert!(hi > -30.0 && hi < -10.0, "high band {hi}");
        assert!(
            loss.cutoff_hz() < 6000.0 && loss.cutoff_hz() > 400.0,
            "{}",
            loss.cutoff_hz()
        );
        // Without the boulder: open.
        let open = AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth);
        let mut occ = SpectralOcclusion::new();
        settle(&mut occ, &open, listener, creek, &set);
        assert_eq!(occ.target(), SpectralLoss::OPEN);
    }

    #[test]
    fn a_bigger_obstacle_costs_more_and_a_partial_one_less() {
        let listener = Vec3::new(0.0, 1.0, 6.0);
        let source = Vec3::new(0.0, 1.0, -6.0);
        let set = OcclusionSettings {
            source_radius_m: 1.0,
            ..Default::default()
        };
        let loss_with = |radius: f32, offset: f32| {
            let geom = AcousticPrimitives::new().with_sphere(
                Vec3::new(offset, 1.0, 0.0),
                radius,
                AcousticMaterial::Rock,
            );
            let mut occ = SpectralOcclusion::new();
            settle(&mut occ, &geom, listener, source, &set);
            occ.target()
        };
        let small = loss_with(0.8, 0.0);
        let big = loss_with(3.0, 0.0);
        assert!(big.band_db[2] < small.band_db[2] - 3.0, "{small:?} {big:?}");
        assert!(big.detour_m > small.detour_m);
        // Off to the side the boulder hides only part of the source's disk.
        let partial = loss_with(0.8, 0.9);
        assert!(
            partial.fraction_blocked > 0.0 && partial.fraction_blocked < 1.0,
            "{partial:?}"
        );
        assert!(partial.band_db[2] > small.band_db[2], "{partial:?} vs {small:?}");
    }

    #[test]
    fn wood_leaks_lows_rock_does_not() {
        let listener = Vec3::new(0.0, 1.5, 4.0);
        let source = Vec3::new(0.0, 1.5, -4.0);
        // A wall too wide and tall to go around: transmission only.
        let wall = |material| {
            AcousticPrimitives::new().with_box(
                Vec3::new(0.0, 1.5, 0.0),
                Vec3::new(100.0, 100.0, 0.05),
                material,
            )
        };
        let set = OcclusionSettings::default();
        let mut wood = SpectralOcclusion::new();
        settle(&mut wood, &wall(AcousticMaterial::Wood), listener, source, &set);
        let mut rock = SpectralOcclusion::new();
        settle(&mut rock, &wall(AcousticMaterial::Rock), listener, source, &set);
        let (w, r) = (wood.target(), rock.target());
        assert_eq!(w.edges, 0, "no way around");
        assert!(w.band_db[0] > r.band_db[0] + 10.0, "wood {w:?} rock {r:?}");
        assert!(w.band_db[0] > w.band_db[2]);
    }

    #[test]
    fn the_budget_amortises_the_fan_over_frames() {
        let geom = AcousticPrimitives::new().with_sphere(Vec3::ZERO, 1.0, AcousticMaterial::Rock);
        let set = OcclusionSettings {
            rays_per_emitter: 8,
            edge_directions: 0,
            ..Default::default()
        };
        let mut occ = SpectralOcclusion::new();
        let mut frames = 0;
        // Two rays a frame: the whole fan is answered after four frames.
        loop {
            let mut budget = 2;
            let spent = occ.step(
                &geom,
                Vec3::new(0.0, 0.0, 5.0),
                Vec3::new(0.0, 0.0, -5.0),
                &set,
                &mut budget,
            );
            assert!(spent <= 2 && budget == 0);
            frames += 1;
            if occ.rays.iter().all(Option::is_some) {
                break;
            }
        }
        assert_eq!(frames, 4);
        // A zero budget casts nothing and keeps the answers.
        let mut zero = 0;
        assert_eq!(
            occ.step(
                &geom,
                Vec3::new(0.0, 0.0, 5.0),
                Vec3::new(0.0, 0.0, -5.0),
                &set,
                &mut zero
            ),
            0
        );
        assert!(occ.target().fraction_blocked > 0.0);
    }

    #[test]
    fn smoothing_has_no_steps_and_lands() {
        let set = OcclusionSettings::default();
        let mut occ = SpectralOcclusion::new();
        assert_eq!(occ.smooth(1.0 / 60.0, &set), [0.0; 3]);
        occ.target = SpectralLoss {
            band_db: [-6.0, -12.0, -24.0],
            ..SpectralLoss::OPEN
        };
        let mut prev = occ.smoothed();
        for _ in 0..240 {
            let now = occ.smooth(1.0 / 60.0, &set);
            for (n, p) in now.iter().zip(prev) {
                // Never faster than the rate limit: 1 dB per 60 Hz frame.
                assert!((n - p).abs() <= 1.0 + 1e-4, "step {}", n - p);
                assert!(*n <= p + 1e-6, "monotonic");
            }
            prev = now;
        }
        assert_eq!(occ.smoothed(), [-6.0, -12.0, -24.0]);
        assert_eq!(occ.smooth(f32::NAN, &set), [-6.0, -12.0, -24.0]);
    }

    #[test]
    fn off_axis_boulder_does_not_restore_blocked_creek_samples_with_phantom_detours() {
        // Concrete scene from CreekScenario::demo() at its second waypoint (listener x = 2):
        // the nearest segment to the creek is clear of the boulder at (-2, 1.4, 3.8), while
        // equal-energy samples along the creek within ±60° still cross the rock sphere.
        let creek = ExtendedSource::line((0..=30).map(|i| {
            let x = -30.0 + 2.0 * i as f32;
            Vec3::new(x, 0.2, 0.8 * (x * 0.15).sin())
        }))
        .prepare()
        .expect("creek");
        let geom = AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_sphere(Vec3::new(-2.0, 1.4, 3.8), 2.0, AcousticMaterial::Rock);
        let listener = Vec3::new(2.0, 1.7, 6.2);
        let nearest = creek.hear(listener, 200.0).nearest;
        let set = OcclusionSettings::default();
        let targets = creek.occlusion_targets(listener, set.rays_per_emitter);
        let mut occ = SpectralOcclusion::new();
        for _ in 0..4 {
            let mut budget = 1000;
            occ.step_toward(&geom, listener, nearest, &targets, &set, &mut budget);
        }
        let loss = occ.target();
        assert!(
            loss.fraction_blocked > 0.0 && loss.fraction_blocked < 1.0,
            "some creek samples hit the boulder while nearest is clear: {loss:?}"
        );
        assert_eq!(
            loss.edges, 0,
            "clear listener->source axis must not invent phantom detours: {loss:?}"
        );
        assert!(loss.detour_m.is_none(), "no phantom detour: {loss:?}");
        // Reconstruct the average 4 kHz energy of the blocked share from the fan average.
        let total_hi = 10f32.powf(loss.band_db[2] / 10.0);
        let blocked_hi = (total_hi - (1.0 - loss.fraction_blocked)) / loss.fraction_blocked;
        let blocked_hi_db = 10.0 * blocked_hi.max(1e-8).log10();
        assert!(
            blocked_hi_db < -3.0,
            "blocked share's 4 kHz energy should drop well past a fraction of a dB, got {blocked_hi_db:.2} dB ({loss:?})"
        );
    }

    #[test]
    fn edge_search_never_exceeds_the_remaining_query_budget() {
        let wall = AcousticPrimitives::new().with_box(
            Vec3::new(0.0, 1.5, 0.0),
            Vec3::new(100.0, 100.0, 0.5),
            AcousticMaterial::Rock,
        );
        let listener = Vec3::new(0.0, 1.5, 5.0);
        let source = Vec3::new(0.0, 1.5, -5.0);

        // Desktop: 8 fan rays + 24 remaining (32 total) — the old gate entered find_detours
        // and cast ~60+ segments over the 24 remaining budget.
        for (rays, edge_dirs, total_budget) in [(8usize, 3usize, 32usize), (4, 2, 28)] {
            let segments = Arc::new(AtomicUsize::new(0));
            let geom = CountingGeometry {
                inner: wall.clone(),
                segments: Arc::clone(&segments),
            };
            let set = OcclusionSettings {
                rays_per_emitter: rays,
                edge_directions: edge_dirs,
                ..Default::default()
            };
            let mut occ = SpectralOcclusion::new();
            let mut budget = total_budget;
            let spent = occ.step(&geom, listener, source, &set, &mut budget);
            let actual = segments.load(Ordering::Relaxed);
            assert!(
                actual <= total_budget,
                "actual segment casts ({actual}) exceeded budget ({total_budget}) for rays={rays}, dirs={edge_dirs}"
            );
            assert!(
                spent <= total_budget,
                "reported spent ({spent}) exceeded budget ({total_budget})"
            );
            assert_eq!(
                actual, spent,
                "reported spent ({spent}) must match actual segment casts ({actual})"
            );
            assert_eq!(
                total_budget - budget,
                actual,
                "remaining budget decrement must match actual segment casts"
            );
        }
    }

    #[test]
    fn wide_barrier_rim_between_16m_and_max_detour_still_diffracts() {
        let listener = Vec3::new(0.0, 1.5, 20.0);
        let source = Vec3::new(0.0, 1.5, -20.0);
        // A 0.5 m rock wall spanning x in [-182, +18], y in [-98.5, +101.5]: its only rim
        // within max_detour_m (24 m) sits at +18 m along +X (in the (16, 24] gap).
        let wall_18m = AcousticPrimitives::new().with_box(
            Vec3::new(-82.0, 1.5, 0.0),
            Vec3::new(100.0, 100.0, 0.25),
            AcousticMaterial::Rock,
        );
        let set = OcclusionSettings::default();
        assert_eq!(set.max_detour_m, 24.0);
        let mut occ = SpectralOcclusion::new();
        settle(&mut occ, &wall_18m, listener, source, &set);
        let loss = occ.target();
        assert_eq!(
            loss.edges, 1,
            "rim at 18 m is inside max_detour_m=24 m and must be found: {loss:?}"
        );
        assert!(
            loss.detour_m.is_some(),
            "expected a detour around the 18 m rim: {loss:?}"
        );
        // 0.5 m rock transmission at 250 Hz is ~-63 dB; diffraction around the 18 m rim is ~-28 dB.
        assert!(
            loss.band_db[0] > -40.0,
            "diffraction around the 18 m rim should beat rock transmission: {loss:?}"
        );

        // A rim beyond max_detour_m (26 m) remains transmission-only.
        let wall_26m = AcousticPrimitives::new().with_box(
            Vec3::new(-74.0, 1.5, 0.0),
            Vec3::new(100.0, 100.0, 0.25),
            AcousticMaterial::Rock,
        );
        let mut far = SpectralOcclusion::new();
        settle(&mut far, &wall_26m, listener, source, &set);
        assert_eq!(
            far.target().edges,
            0,
            "rim at 26 m exceeds max_detour_m: {:?}",
            far.target()
        );
    }

    #[test]
    fn find_detours_respects_budget_and_skips_clear_axis() {
        let listener = Vec3::new(0.0, 1.5, 5.0);
        let source = Vec3::new(0.0, 1.5, -5.0);
        let set = OcclusionSettings::default();
        let mut scratch = Vec::new();

        // Clear direct path: returns empty after checking the direct segment once.
        let open = AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth);
        let mut budget = 100;
        let detours = find_detours(&open, listener, source, 5.0, &set, &mut scratch, &mut budget);
        assert!(detours.is_empty());
        assert_eq!(budget, 99);

        // Two-obstacle scene: small post at z=0 (mid) + wide wall at z=-3 so leg 1 clears
        // and leg 2 hits (2 actual segment casts per offset probe). Tight budget = 10.
        let two_walls = AcousticPrimitives::new()
            .with_sphere(Vec3::new(0.0, 1.5, 0.0), 0.2, AcousticMaterial::Rock)
            .with_box(
                Vec3::new(0.0, 1.5, -3.0),
                Vec3::new(100.0, 100.0, 0.25),
                AcousticMaterial::Rock,
            );
        let segments = Arc::new(AtomicUsize::new(0));
        let geom = CountingGeometry {
            inner: two_walls,
            segments: Arc::clone(&segments),
        };
        let mut budget = 10;
        let _ = find_detours(&geom, listener, source, 5.0, &set, &mut scratch, &mut budget);
        let actual = segments.load(Ordering::Relaxed);
        assert!(actual <= 10, "cast {actual} segments with budget 10");
        assert_eq!(10 - budget, actual);
    }

    #[test]
    fn edge_search_spreads_directions_across_frames_under_tight_budget() {
        let geom = AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_sphere(Vec3::new(0.0, 1.0, 0.0), 1.5, AcousticMaterial::Rock);
        let listener = Vec3::new(0.0, 1.0, 5.0);
        let source = Vec3::new(0.0, 0.6, -5.0);
        let set = OcclusionSettings::default();
        let segments = Arc::new(AtomicUsize::new(0));
        let counting = CountingGeometry {
            inner: geom,
            segments: Arc::clone(&segments),
        };
        let mut occ = SpectralOcclusion::new();
        // Budget 30 = 8 fan rays + 22 queries (enough for one direction per frame).
        for _ in 0..4 {
            segments.store(0, Ordering::Relaxed);
            let mut budget = 30;
            let spent = occ.step(&counting, listener, source, &set, &mut budget);
            let actual = segments.load(Ordering::Relaxed);
            assert!(actual <= 30, "actual {actual} exceeded 30");
            assert_eq!(spent, actual);
            assert_eq!(30 - budget, actual);
        }
        assert!(
            occ.target().edges >= 2,
            "spread search should finish all boulder edges: {:?}",
            occ.target()
        );
    }

    /// A visit that starts mid-fan (the previous frame's shared budget ran out after a few
    /// rays) stops at the fan's wrap, so ray 0 is not re-cast on that call.
    /// A 1 cm listener move must not make ray 0's answer "stale" and skip the edge search.
    #[test]
    fn a_mid_fan_visit_after_a_small_move_still_searches_edges() {
        let geom = AcousticPrimitives::new()
            .with_ground(0.0, AcousticMaterial::Earth)
            .with_sphere(Vec3::new(0.0, 1.0, 0.0), 1.5, AcousticMaterial::Rock);
        let set = OcclusionSettings::default();
        let first = Vec3::new(0.0, 1.0, 5.0);
        let a_source = Vec3::new(3.0, 0.6, -5.0);
        let b_source = Vec3::new(0.0, 0.6, -5.0);
        let mut a = SpectralOcclusion::new();
        let mut b = SpectralOcclusion::new();

        // Frame 1: emitter A takes the shared budget down to 3, so B casts rays 0..=2 only.
        let mut budget = 1000;
        a.step(&geom, first, a_source, &set, &mut budget);
        let mut budget = 3;
        assert_eq!(b.step(&geom, first, b_source, &set, &mut budget), 3);
        let partial = b.target();
        assert_eq!(
            partial.fraction_blocked, 1.0,
            "B's first rays hit the boulder: {partial:?}"
        );
        assert_eq!(partial.edges, 0, "no budget for the search yet: {partial:?}");

        // Frame 2: the listener walked 1 cm; both get a full budget. B resumes at ray 3 and
        // stops at the wrap without re-casting ray 0.
        let walked = first + Vec3::new(0.01, 0.0, 0.0);
        let mut budget = 1000;
        a.step(&geom, walked, a_source, &set, &mut budget);
        assert!(budget > 500, "hundreds of queries remain for B: {budget}");
        b.step(&geom, walked, b_source, &set, &mut budget);
        let loss = b.target();
        assert!(loss.fraction_blocked > 0.9, "{loss:?}");
        assert!(
            loss.edges >= 2,
            "a 1 cm move must not suppress the edge search on a mid-fan visit: {loss:?}"
        );
    }

    /// An edge found around the solid on ray 0 must not restore a fan sample that a second
    /// solid still blocks (the path listener → edge → that sample is not
    /// clear).
    #[test]
    fn a_ray0_edge_does_not_restore_a_side_sample_behind_a_second_solid() {
        let listener = Vec3::new(0.0, 1.5, 10.0);
        let t0 = Vec3::new(0.0, 1.5, -10.0);
        // The +side edge of the boulder sits near (2.25, 1.5, 0), on the straight line from the
        // listener to t1, so listener → edge → t1 is no longer than the direct path (δ ≈ 0).
        let t1 = Vec3::new(4.5, 1.5, -10.0);
        let boulder =
            AcousticPrimitives::new().with_sphere(Vec3::new(0.0, 1.5, 0.0), 2.0, AcousticMaterial::Rock);
        // A cliff in front of t1 only: listener → t1 and edge → t1 both cross it.
        let with_cliff = boulder.clone().with_box(
            Vec3::new(4.5, 1.5, -8.0),
            Vec3::new(2.0, 3.0, 0.25),
            AcousticMaterial::Rock,
        );
        let run = |geom: &AcousticPrimitives, targets: &[Vec3]| {
            let set = OcclusionSettings {
                rays_per_emitter: targets.len(),
                ..Default::default()
            };
            let mut occ = SpectralOcclusion::new();
            for _ in 0..8 {
                let mut budget = 1000;
                occ.step_toward(geom, listener, t0, targets, &set, &mut budget);
            }
            occ.target()
        };
        // Ray 0 alone: blocked by the boulder, diffracted around it.
        let alone = run(&with_cliff, &[t0]);
        assert!(alone.edges >= 2, "{alone:?}");
        // Ray 0 plus t1: t1 is blocked by the cliff only.
        let both = run(&with_cliff, &[t0, t1]);
        assert_eq!(both.fraction_blocked, 1.0, "{both:?}");
        // The fan average is (e0 + e1) / 2: recover t1's low-band energy.
        let e0 = 10f32.powf(alone.band_db[0] / 10.0);
        let total = 10f32.powf(both.band_db[0] / 10.0);
        let e1 = (2.0 * total - e0).max(1e-8);
        let e1_db = 10.0 * e1.log10();
        assert!(
            e1_db < -30.0,
            "t1 is behind the cliff: it stays near transmission, not at the edge's ~-5 dB; got {e1_db:.1} dB (alone {alone:?}, both {both:?})"
        );
        // Without the cliff, t1 passes clear of the boulder: open.
        let open = run(&boulder, &[t0, t1]);
        assert_eq!(open.fraction_blocked, 0.5, "{open:?}");
    }

    /// A flat-topped boulder hides both fan targets; its top edge (the only edge searched) sits
    /// near (0, 3.125, 0) for every listener position of the walk below. A ledge above the direct
    /// rays blocks top edge → t1 once t1 has slid past x ≈ 1.5, while listener → t1 stays under it.
    fn walk_scene() -> (AcousticPrimitives, OcclusionSettings) {
        let geom = AcousticPrimitives::new()
            .with_box(
                Vec3::new(0.0, 1.5, 0.0),
                Vec3::new(2.0, 1.5, 0.25),
                AcousticMaterial::Rock,
            )
            .with_box(
                Vec3::new(1.5, 2.3, -5.0),
                Vec3::new(0.75, 0.3, 0.125),
                AcousticMaterial::Rock,
            );
        let set = OcclusionSettings {
            rays_per_emitter: 2,
            edge_directions: 1,
            ..Default::default()
        };
        (geom, set)
    }

    /// Walks the listener 2 m toward the boulder in 2 cm frames while fan target 1 slides from
    /// `x_from` to `x_to` (as a creek sample does when the listener moves), one full-budget step
    /// a frame, and returns the walked state's target and a fresh state's target settled at the
    /// end position.
    fn walk_side_sample(x_from: f32, x_to: f32) -> (SpectralLoss, SpectralLoss) {
        let (geom, set) = walk_scene();
        let t0 = Vec3::new(0.0, 1.5, -10.0);
        let frames = 100;
        let at = |f: usize| {
            let u = f as f32 / frames as f32;
            let listener = Vec3::new(0.0, 1.5, 10.0 - 2.0 * u);
            let t1 = Vec3::new(x_from + (x_to - x_from) * u, 1.5, -10.0);
            (listener, [t0, t1])
        };
        let mut walked = SpectralOcclusion::new();
        for f in 0..=frames {
            let (listener, targets) = at(f);
            let mut budget = 1000;
            walked.step_toward(&geom, listener, t0, &targets, &set, &mut budget);
        }
        let (listener, targets) = at(frames);
        let mut fresh = SpectralOcclusion::new();
        for _ in 0..8 {
            let mut budget = 1000;
            fresh.step_toward(&geom, listener, t0, &targets, &set, &mut budget);
        }
        (walked.target(), fresh.target())
    }

    /// A side sample that starts with a clear path from the edge and slides behind the ledge
    /// while the listener walks must fall to transmission, not keep the edge's first answer.
    #[test]
    fn a_walk_that_slides_a_side_sample_behind_a_ledge_drops_its_edge_path() {
        let (walked, fresh) = walk_side_sample(0.5, 2.5);
        assert_eq!(fresh.fraction_blocked, 1.0, "{fresh:?}");
        assert_eq!(fresh.edges, 1, "{fresh:?}");
        // Fresh at the end: t0 diffracts (about −10 dB), t1 is at rock transmission (about
        // −60 dB), so the fan average sits near −13 dB; t1 still on the edge path gives −10 dB.
        assert!(fresh.band_db[0] < -12.0, "{fresh:?}");
        assert!(
            (walked.band_db[0] - fresh.band_db[0]).abs() < 0.5,
            "the walked state must match a fresh start at the end position: walked {walked:?} fresh {fresh:?}"
        );
    }

    /// The per-slot reach rules of one fan ray: an unchecked slot is due and adds no path; a
    /// clear check stays current until an end moves past `REACH_RECHECK_M`, is due again after
    /// that, and stops counting once an end moves past `ENDS_MOVED_M` (the cap on a stale answer
    /// when the budget starves the recheck). Each slot keeps its own endpoints, and a blocked
    /// recheck clears the slot's path.
    #[test]
    fn a_reach_check_is_due_past_its_recheck_distance_and_expires_past_its_ends_distance() {
        let edge = Vec3::new(0.0, 3.0, 0.0);
        let target = Vec3::new(1.0, 1.5, -10.0);
        let mut ray = FanRay::new(RayResult::default(), target);
        for k in 0..MAX_EDGES {
            assert!(ray.reach_due(k, edge), "unchecked slot {k} must be due");
            assert!(!ray.reaches_edge(k, edge), "unchecked slot {k} must add no path");
        }

        ray.record_reach(0, edge, true);
        assert!(!ray.reach_due(0, edge));
        assert!(ray.reaches_edge(0, edge));
        assert!(ray.reach_due(1, edge), "slot 1 has its own check");
        assert!(!ray.reaches_edge(1, edge));

        // Edge point drift: within the recheck distance nothing changes.
        let x = Vec3::X;
        assert!(!ray.reach_due(0, edge + x * 0.09));
        assert!(ray.reaches_edge(0, edge + x * 0.09));
        // Past the recheck distance the slot is due, and the old answer still counts.
        assert!(ray.reach_due(0, edge + x * 0.11));
        assert!(ray.reaches_edge(0, edge + x * 0.11));
        assert!(ray.reaches_edge(0, edge + x * 0.49));
        // Past the ends distance the stale answer no longer counts.
        assert!(!ray.reaches_edge(0, edge + x * 0.51));

        // Target drift, measured from where the check was cast, not from last frame's target:
        // many small moves add up. Step 5 lands on the 0.1 m boundary itself and is skipped.
        for step in (1..=24).filter(|&s| s != 5) {
            ray.to = target + x * (0.02 * step as f32);
            assert_eq!(
                ray.reach_due(0, edge),
                step > 5,
                "after {step} target steps of 2 cm"
            );
        }
        assert!(ray.reaches_edge(0, edge), "0.48 m of target travel still counts");
        ray.to = target + x * 0.52;
        assert!(
            !ray.reaches_edge(0, edge),
            "0.52 m of target travel expires the answer"
        );

        // A recheck from the new ends restores the path, or clears it when blocked.
        ray.record_reach(0, edge, true);
        assert!(!ray.reach_due(0, edge));
        assert!(ray.reaches_edge(0, edge));
        ray.record_reach(0, edge, false);
        assert!(!ray.reach_due(0, edge), "a blocked answer is current too");
        assert!(!ray.reaches_edge(0, edge));

        // Out-of-range slots are ignored, never panic.
        ray.record_reach(MAX_EDGES, edge, true);
        assert!(ray.reach_due(MAX_EDGES, edge));
        assert!(!ray.reaches_edge(MAX_EDGES, edge));
    }

    /// The reverse walk: a side sample that starts behind the ledge and slides out of it must
    /// regain the edge path.
    #[test]
    fn a_walk_that_slides_a_side_sample_out_from_behind_a_ledge_regains_its_edge_path() {
        let (walked, fresh) = walk_side_sample(2.5, 0.5);
        assert_eq!(fresh.fraction_blocked, 1.0, "{fresh:?}");
        assert_eq!(fresh.edges, 1, "{fresh:?}");
        // Both samples on the edge path: about −10 dB.
        assert!(fresh.band_db[0] > -12.0, "{fresh:?}");
        assert!(
            (walked.band_db[0] - fresh.band_db[0]).abs() < 0.5,
            "the walked state must match a fresh start at the end position: walked {walked:?} fresh {fresh:?}"
        );
    }
}
