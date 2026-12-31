// SPDX-License-Identifier: MPL-2.0
//! The grass trample field (spec 141 § 6.4, § 7.2, ADR-11174): every pusher's footprint bends the
//! blades it passes, they hold for the grass class's hold time and spring back with the class's
//! recovery time.
//!
//! [`TrampleField`] is the CPU mirror and the authority: a camera-centred clipmap of `u32` texels
//! (bits 31..16 the stamp tick relative to the field's epoch, bits 15..8 the strength byte, bits
//! 7..0 the bend direction), written with a max so the newest stamp wins whatever the order. Each
//! tick a pusher stamps the **swept** footprint of each capsule (the hull of its previous and its
//! current position, grown by the radius), so a fast body leaves no gap. The GPU applies the same
//! stamps with an atomic max (`grass_trample.wgsl`); the vertex stage evaluates the bend from the
//! texel's age ([`bend_envelope`]).
//!
//! The window scrolls in whole texels; the texels that enter it are cleared and re-stamped from
//! the trail list (at most [`TRAIL_CAPACITY`] swept segments, oldest dropped), so a trail outside
//! the window comes back when the camera returns. A coarse 1 m grid ([`CoarseTrample`]) keeps the
//! trails for gameplay (what an AI can see), independent of the camera.
//!
//! Everything here is a pure function of the pusher history and the ticks: the same history gives
//! the same texels on every run.

use std::collections::{BTreeMap, VecDeque};

use serde::Serialize;

/// Pushers heavier than this crush the grass (spec 141 § 6.4): the crushed class's hold and
/// recovery whatever the grass.
pub const TRAMPLE_CRUSH_KG: f32 = 500.0;

/// Swept segments the trail list keeps (spec 141 § 6.4); the oldest is dropped first.
pub const TRAIL_CAPACITY: usize = 4096;

/// A capsule stamps only while its lowest point is within this height above the ground, metres.
pub const TRAMPLE_REACH_M: f32 = 1.5;

/// Bend of a blade under a full-strength stamp, radians (80°).
pub const TRAMPLE_BEND_MAX_RAD: f32 = 1.396_263_4;

/// Bend of a crushed blade under a full-strength stamp, radians (86°).
pub const TRAMPLE_CRUSH_BEND_RAD: f32 = 1.500_983_2;

/// Damping ratio of the spring-back (a slight overshoot past upright, then rest).
pub const TRAMPLE_SPRING_ZETA: f32 = 0.7;

/// The spring-back's natural frequency is `TRAMPLE_SETTLE / (ζ · recovery)`: the envelope is under
/// 5 % one recovery time after the hold.
pub const TRAMPLE_SETTLE: f32 = 3.0;

/// A texel older than `hold + TRAMPLE_TOTAL_RECOVERIES · recovery` reads as no trample.
pub const TRAMPLE_TOTAL_RECOVERIES: f32 = 3.0;

/// The epoch moves by this many ticks at a time.
pub const TRAMPLE_REBASE_STEP: u32 = 4096;

/// The epoch moves when a stamp's relative tick would reach this; a texel survives a rebase while
/// its age is under `TRAMPLE_REBASE_AT − TRAMPLE_REBASE_STEP` ticks.
pub const TRAMPLE_REBASE_AT: u32 = 61_440;

/// Longest age a texel keeps, ticks (older texels are cleared at a rebase).
pub const TRAMPLE_MAX_AGE_TICKS: u32 = TRAMPLE_REBASE_AT - TRAMPLE_REBASE_STEP;

/// Coarse gameplay grid cell, metres.
pub const COARSE_CELL_M: f32 = 1.0;

/// Coarse cells kept at most (the oldest are dropped first).
pub const COARSE_CAPACITY: usize = 1 << 16;

/// Ticks a trail segment spans at most (a longer straight run starts a new one).
pub const TRAIL_MAX_SPAN: u32 = 64;

/// A pusher that teleported farther than this between two ticks starts a new path, metres.
const TELEPORT_M: f32 = 50.0;

/// The trample strength of a pusher (spec 141 § 6.4):
/// `clamp((m / 70 kg)^(1/3) · (0.5 + 0.5 · min(|v| / 2 m/s, 1)), 0, 1)`.
#[must_use]
pub fn trample_strength(mass_kg: f32, speed_m_per_s: f32) -> f32 {
    if !(mass_kg.is_finite() && speed_m_per_s.is_finite()) || mass_kg <= 0.0 {
        return 0.0;
    }
    let m = (mass_kg / 70.0).cbrt();
    let v = 0.5 + 0.5 * (speed_m_per_s.abs() / 2.0).min(1.0);
    (m * v).clamp(0.0, 1.0)
}

/// The strength byte: bit 7 the crushed flag, bits 0..6 the strength in 1/127.
#[must_use]
pub fn strength_byte(strength: f32, crushed: bool) -> u8 {
    let s = if strength.is_finite() {
        (strength.clamp(0.0, 1.0) * 127.0).round() as u8
    } else {
        0
    };
    if s == 0 {
        return 0;
    }
    s | if crushed { 0x80 } else { 0 }
}

/// The direction byte of a world XZ direction (its angle in 1/256 turns).
#[must_use]
pub fn direction_byte(d: [f32; 2]) -> u8 {
    let a = d[1].atan2(d[0]);
    let turns = a / std::f32::consts::TAU;
    let t = turns - turns.floor();
    ((t * 256.0).round() as u32 & 0xff) as u8
}

/// The unit XZ direction of a direction byte.
#[must_use]
pub fn byte_direction(b: u8) -> [f32; 2] {
    let a = f32::from(b) / 256.0 * std::f32::consts::TAU;
    [a.cos(), a.sin()]
}

/// One decoded texel.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrampleTexel {
    /// The stamp tick (absolute).
    pub tick: u64,
    /// Strength `0..=1`.
    pub strength: f32,
    /// Stamped by a crushing pusher.
    pub crushed: bool,
    /// Bend direction, world XZ unit vector.
    pub direction: [f32; 2],
}

/// A class's hold and recovery, seconds (spec 141 § 6.4, `config/foliage.ron` `trample_classes`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrampleRecovery {
    /// How long a stamped blade stays bent.
    pub hold_s: f32,
    /// The spring-back time after the hold.
    pub recovery_s: f32,
}

impl TrampleRecovery {
    /// Lawn: 0.5 s / 1.5 s.
    pub const LAWN: Self = Self::new(0.5, 1.5);
    /// Meadow: 2 s / 8 s.
    pub const MEADOW: Self = Self::new(2.0, 8.0);
    /// Tall grass: 5 s / 30 s.
    pub const TALL_GRASS: Self = Self::new(5.0, 30.0);
    /// Crushed (a pusher above [`TRAMPLE_CRUSH_KG`]): 30 s / 120 s.
    pub const CRUSHED: Self = Self::new(30.0, 120.0);

    /// A class from its two times.
    #[must_use]
    pub const fn new(hold_s: f32, recovery_s: f32) -> Self {
        Self { hold_s, recovery_s }
    }

    /// The age after which the texel reads as no trample, seconds.
    #[must_use]
    pub fn total_s(&self) -> f32 {
        self.hold_s.max(0.0) + TRAMPLE_TOTAL_RECOVERIES * self.recovery_s.max(1.0e-3)
    }
}

/// The bend left `age_s` seconds after a stamp, as a share of the stamped bend: 1 through the hold,
/// then the closed-form release of a damped spring held at 1 (`e^(−ζωτ)(cos ω_d τ + ζω/ω_d sin ω_d
/// τ)`, `τ` the time since the hold, `ω = TRAMPLE_SETTLE / (ζ · recovery)`), 0 past
/// [`TrampleRecovery::total_s`]. Negative values are the overshoot past upright.
#[must_use]
pub fn bend_envelope(age_s: f32, class: TrampleRecovery) -> f32 {
    if !age_s.is_finite() || age_s < 0.0 {
        return 0.0;
    }
    let hold = class.hold_s.max(0.0);
    if age_s <= hold {
        return 1.0;
    }
    if age_s >= class.total_s() {
        return 0.0;
    }
    let zeta = TRAMPLE_SPRING_ZETA;
    let omega = TRAMPLE_SETTLE / (zeta * class.recovery_s.max(1.0e-3));
    let wd = omega * (1.0 - zeta * zeta).sqrt();
    let tau = age_s - hold;
    (-zeta * omega * tau).exp() * ((wd * tau).cos() + zeta * omega / wd * (wd * tau).sin())
}

/// A blade's trample bend at `age_s` (radians, toward the texel's direction): the stamped
/// strength times the full bend times [`bend_envelope`] of the blade's class (`crushed` for a
/// crushed texel).
#[must_use]
pub fn blade_bend_rad(
    texel: &TrampleTexel,
    age_s: f32,
    class: TrampleRecovery,
    crushed: TrampleRecovery,
) -> f32 {
    if texel.strength <= 0.0 {
        return 0.0;
    }
    let (full, c) = if texel.crushed {
        (TRAMPLE_CRUSH_BEND_RAD, crushed)
    } else {
        (TRAMPLE_BEND_MAX_RAD, class)
    };
    texel.strength * full * bend_envelope(age_s, c)
}

/// One capsule of a pusher, world space.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrampleCapsule {
    /// Segment start.
    pub a: [f32; 3],
    /// Segment end.
    pub b: [f32; 3],
    /// Radius, metres.
    pub radius: f32,
}

/// A pusher as the trample field reads it (from `regia_render::foliage_dynamics::contact`'s
/// `FoliagePusher`, or built by hand).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TramplePusher {
    /// Stable key (the entity bits, or a synthetic id).
    pub key: u64,
    /// Proxy capsules, world space, this tick.
    pub capsules: Vec<TrampleCapsule>,
    /// Linear velocity, m/s.
    pub velocity: [f32; 3],
    /// Mass, kg.
    pub mass_kg: f32,
    /// Strength scale (`FoliageContact::Strength`; 1 by default).
    pub strength: f32,
    /// Ground height under the pusher, metres (the capsule stamps only within
    /// [`TRAMPLE_REACH_M`] above it).
    pub ground_y: f32,
}

/// One capsule's swept footprint over one tick, in the plane: the hull of the segment
/// `prev_a..prev_b` and the same segment moved by `motion`, grown by `radius`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrampleStamp {
    /// Segment start at the previous tick, world XZ.
    pub prev_a: [f32; 2],
    /// Segment end at the previous tick, world XZ.
    pub prev_b: [f32; 2],
    /// Motion over the tick, world XZ.
    pub motion: [f32; 2],
    /// Radius, metres.
    pub radius: f32,
    /// The pusher's horizontal velocity direction (unit, or zero) times its blend weight
    /// (`min(|v| / 2 m/s, 1)`).
    pub velocity: [f32; 2],
    /// The stamp tick (absolute).
    pub tick: u64,
    /// The strength byte ([`strength_byte`]).
    pub strength: u8,
}

fn sub(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] - b[0], a[1] - b[1]]
}

fn add(a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    [a[0] + b[0], a[1] + b[1]]
}

fn dot(a: [f32; 2], b: [f32; 2]) -> f32 {
    a[0] * b[0] + a[1] * b[1]
}

/// Closest point to `p` on the segment `a..b`.
fn closest_on_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> [f32; 2] {
    let ab = sub(b, a);
    let len2 = dot(ab, ab);
    let t = if len2 > 0.0 {
        (dot(sub(p, a), ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    [a[0] + ab[0] * t, a[1] + ab[1] * t]
}

fn dist2_segment(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let c = closest_on_segment(p, a, b);
    let d = sub(p, c);
    dot(d, d)
}

impl TrampleStamp {
    /// The segment at the current tick.
    #[must_use]
    pub fn current(&self) -> ([f32; 2], [f32; 2]) {
        (add(self.prev_a, self.motion), add(self.prev_b, self.motion))
    }

    /// The bend's "away" vector at `p`: from the capsule's current axis, with its component
    /// along the tick's motion removed, so a moving pusher parts the blades sideways from its
    /// path (the velocity blend then leans them forward) instead of pointing them back at where
    /// it is now; a pusher at rest parts them radially.
    #[must_use]
    pub fn away_at(&self, p: [f32; 2]) -> [f32; 2] {
        let (ca, cb) = self.current();
        let away = sub(p, closest_on_segment(p, ca, cb));
        let m = self.motion;
        let m2 = dot(m, m);
        if m2 > 1.0e-12 {
            let k = dot(away, m) / m2;
            [away[0] - m[0] * k, away[1] - m[1] * k]
        } else {
            away
        }
    }

    /// The squared distance from `p` to the swept segment (0 inside the parallelogram).
    #[must_use]
    pub fn swept_dist2(&self, p: [f32; 2]) -> f32 {
        let a = self.prev_a;
        let u = sub(self.prev_b, a);
        let d = self.motion;
        let det = u[0] * d[1] - u[1] * d[0];
        if det.abs() > 1.0e-12 {
            let r = sub(p, a);
            let s = (r[0] * d[1] - r[1] * d[0]) / det;
            let t = (u[0] * r[1] - u[1] * r[0]) / det;
            if (0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t) {
                return 0.0;
            }
        }
        let (ca, cb) = self.current();
        dist2_segment(p, a, self.prev_b)
            .min(dist2_segment(p, self.prev_b, cb))
            .min(dist2_segment(p, cb, ca))
            .min(dist2_segment(p, ca, a))
    }

    /// The texel value this stamp writes at `p` (`None` outside the footprint), with the field's
    /// `epoch`: the relative tick, the strength byte and the bend direction (away from the
    /// capsule's current axis, blended with its velocity).
    #[must_use]
    pub fn value_at(&self, p: [f32; 2], epoch: u64) -> Option<u32> {
        if self.strength == 0 || self.tick < epoch {
            return None;
        }
        let rel = self.tick - epoch;
        if rel > u64::from(u16::MAX) {
            return None;
        }
        if self.swept_dist2(p) > self.radius * self.radius {
            return None;
        }
        let away = self.away_at(p);
        let len = dot(away, away).sqrt();
        let mut dir = if len > 1.0e-4 {
            [away[0] / len, away[1] / len]
        } else {
            [0.0, 0.0]
        };
        dir = add(dir, self.velocity);
        if dot(dir, dir) < 1.0e-12 {
            dir = [1.0, 0.0];
        }
        Some(((rel as u32) << 16) | (u32::from(self.strength) << 8) | u32::from(direction_byte(dir)))
    }

    /// World XZ bounds `[min, max]`.
    #[must_use]
    pub fn bounds(&self) -> ([f32; 2], [f32; 2]) {
        let (ca, cb) = self.current();
        let r = self.radius;
        let pts = [self.prev_a, self.prev_b, ca, cb];
        let mut lo = [f32::INFINITY; 2];
        let mut hi = [f32::NEG_INFINITY; 2];
        for p in pts {
            for ((l, h), v) in lo.iter_mut().zip(hi.iter_mut()).zip(p) {
                *l = l.min(v - r);
                *h = h.max(v + r);
            }
        }
        (lo, hi)
    }
}

/// A texel after the epoch moved by `shift` ticks: its relative tick lowered by `shift`, or empty
/// when it was older than that.
#[must_use]
pub fn rebase_texel(value: u32, shift: u64) -> u32 {
    if shift >= 1 << 16 {
        return 0;
    }
    value.saturating_sub((shift as u32) << 16)
}

/// Decodes a texel value with the field's `epoch` (`None` for an empty texel).
#[must_use]
pub fn decode_texel(value: u32, epoch: u64) -> Option<TrampleTexel> {
    let s = ((value >> 8) & 0xff) as u8;
    if s == 0 {
        return None;
    }
    Some(TrampleTexel {
        tick: epoch + u64::from(value >> 16),
        strength: f32::from(s & 0x7f) / 127.0,
        crushed: s & 0x80 != 0,
        direction: byte_direction((value & 0xff) as u8),
    })
}

/// A run of same-shaped stamps of one pusher capsule at a constant motion per tick (the trail
/// list's entry): tick `first_tick + k` stamps the segment moved by `k · motion`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct TrailSegment {
    /// The pusher's key.
    pub pusher: u64,
    /// The capsule's index in the pusher.
    pub capsule: u16,
    /// The first tick's stamp.
    pub first: TrampleStamp,
    /// Ticks the segment spans (`>= 1`).
    pub ticks: u32,
}

impl TrailSegment {
    /// The stamp of the segment's `k`-th tick.
    #[must_use]
    pub fn stamp(&self, k: u32) -> TrampleStamp {
        let f = k as f32;
        let m = self.first.motion;
        let o = [m[0] * f, m[1] * f];
        TrampleStamp {
            prev_a: add(self.first.prev_a, o),
            prev_b: add(self.first.prev_b, o),
            tick: self.first.tick + u64::from(k),
            ..self.first
        }
    }

    /// The last tick it stamps.
    #[must_use]
    pub fn last_tick(&self) -> u64 {
        self.first.tick + u64::from(self.ticks.saturating_sub(1))
    }

    /// World XZ bounds of every stamp `[min, max]`.
    #[must_use]
    pub fn bounds(&self) -> ([f32; 2], [f32; 2]) {
        let (a0, a1) = self.first.bounds();
        let (b0, b1) = self.stamp(self.ticks.saturating_sub(1)).bounds();
        (
            [a0[0].min(b0[0]), a0[1].min(b0[1])],
            [a1[0].max(b1[0]), a1[1].max(b1[1])],
        )
    }

    /// Whether `next` continues this run: same pusher capsule, radius, strength and velocity
    /// blend, the next tick, starting where the run ends, with the same motion (1 mm).
    fn continues(&self, pusher: u64, capsule: u16, next: &TrampleStamp) -> bool {
        if self.pusher != pusher || self.capsule != capsule || self.ticks >= TRAIL_MAX_SPAN {
            return false;
        }
        let end = self.stamp(self.ticks);
        let close = |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() <= 1.0e-3 && (a[1] - b[1]).abs() <= 1.0e-3;
        next.tick == self.first.tick + u64::from(self.ticks)
            && next.strength == self.first.strength
            && next.radius == self.first.radius
            && close(next.velocity, self.first.velocity)
            && close(next.motion, self.first.motion)
            && close(next.prev_a, end.prev_a)
            && close(next.prev_b, end.prev_b)
    }
}

/// A coarse gameplay cell (1 m): the strongest stamp of the newest tick that touched it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct CoarseCell {
    /// The newest stamp tick.
    pub tick: u64,
    /// The strength byte of that tick's strongest stamp.
    pub strength: u8,
}

/// The coarse 1 m trample grid for gameplay (spec 141 § 6.4, § 6.7): trails an AI can see,
/// everywhere, independent of the camera window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoarseTrample {
    cells: BTreeMap<(i32, i32), CoarseCell>,
}

impl CoarseTrample {
    fn cell_of(x: f32, z: f32) -> (i32, i32) {
        (
            (x / COARSE_CELL_M).floor() as i32,
            (z / COARSE_CELL_M).floor() as i32,
        )
    }

    fn stamp(&mut self, s: &TrampleStamp) {
        let (lo, hi) = s.bounds();
        let (x0, z0) = Self::cell_of(lo[0], lo[1]);
        let (x1, z1) = Self::cell_of(hi[0], hi[1]);
        let reach = s.radius + COARSE_CELL_M * std::f32::consts::FRAC_1_SQRT_2;
        for cz in z0..=z1 {
            for cx in x0..=x1 {
                let c = [
                    (cx as f32 + 0.5) * COARSE_CELL_M,
                    (cz as f32 + 0.5) * COARSE_CELL_M,
                ];
                if s.swept_dist2(c) > reach * reach {
                    continue;
                }
                let new = CoarseCell {
                    tick: s.tick,
                    strength: s.strength,
                };
                let e = self.cells.entry((cx, cz)).or_insert(new);
                if (new.tick, new.strength) > (e.tick, e.strength) {
                    *e = new;
                }
            }
        }
    }

    fn prune(&mut self, tick: u64, max_age_ticks: u64) {
        self.cells
            .retain(|_, c| tick.saturating_sub(c.tick) <= max_age_ticks);
        if self.cells.len() > COARSE_CAPACITY {
            let mut ticks: Vec<u64> = self.cells.values().map(|c| c.tick).collect();
            ticks.sort_unstable();
            let cut = ticks[self.cells.len() - COARSE_CAPACITY];
            self.cells.retain(|_, c| c.tick >= cut);
        }
    }

    /// The cell under world `x`, `z`.
    #[must_use]
    pub fn cell(&self, x: f32, z: f32) -> Option<CoarseCell> {
        self.cells.get(&Self::cell_of(x, z)).copied()
    }

    /// Cells kept.
    #[must_use]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// No cell kept.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// The trample bend share under world `x`, `z` at `tick` (`0..=1`, the strength times the
    /// class envelope, negative overshoot clamped to 0) for grass of `class`.
    #[must_use]
    pub fn bend_share(&self, x: f32, z: f32, tick: u64, hz: f32, class: TrampleRecovery) -> f32 {
        let Some(c) = self.cell(x, z) else {
            return 0.0;
        };
        let crushed = c.strength & 0x80 != 0;
        let cls = if crushed { TrampleRecovery::CRUSHED } else { class };
        let age = tick.saturating_sub(c.tick) as f32 / hz.max(1.0e-3);
        (f32::from(c.strength & 0x7f) / 127.0 * bend_envelope(age, cls)).max(0.0)
    }
}

/// The window's placement, texels: `origin` is the texel coordinate of its minimum corner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrampleWindow {
    /// Texel coordinate of the minimum corner, world `[x, z]` over the texel size.
    pub origin: [i32; 2],
    /// Texels per side.
    pub side: u32,
}

impl TrampleWindow {
    /// Whether texel `(ix, iz)` lies in the window.
    #[must_use]
    pub fn contains(&self, ix: i32, iz: i32) -> bool {
        let n = self.side as i32;
        ix >= self.origin[0] && ix < self.origin[0] + n && iz >= self.origin[1] && iz < self.origin[1] + n
    }

    /// The storage index of texel `(ix, iz)` (toroidal: the window scrolls without moving data).
    #[must_use]
    pub fn index(&self, ix: i32, iz: i32) -> usize {
        let n = self.side as i32;
        (ix.rem_euclid(n) + iz.rem_euclid(n) * n) as usize
    }
}

/// What one frame of the field did, for the GPU mirror and the report.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TrampleFrame {
    /// The window before this frame's scroll (`None`: the first frame, or a clear).
    pub old_window: Option<TrampleWindow>,
    /// The window now.
    pub window: TrampleWindow,
    /// The epoch moved by this many ticks this frame (texels older than the new range cleared).
    pub rebase_ticks: u64,
    /// Every texel was cleared (a `foliage.clear_trample`, a jump).
    pub cleared: bool,
    /// The stamps the frame applied, in order: the re-stamps of the entering texels first (they
    /// write only texels outside `old_window`), then the ticks' stamps.
    pub restamps: Vec<TrampleStamp>,
    /// This frame's tick stamps.
    pub stamps: Vec<TrampleStamp>,
}

/// Counters of the field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TrampleCounts {
    /// Stamps applied since the field was made.
    pub stamps: u64,
    /// Stamps re-applied from the trail list.
    pub restamps: u64,
    /// Trail segments dropped because the list was full.
    pub dropped_trails: u64,
    /// Trail segments kept now.
    pub trails: u32,
    /// Ticks stamped.
    pub ticks: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct PusherTrack {
    tick: u64,
    segments: Vec<([f32; 2], [f32; 2])>,
}

/// Maximum persistent radial blowdown zones retained for aftermath grass flattening (ADR-15928).
const MAX_BLOWDOWN_ZONES: usize = 64;

/// A radial blowdown flattening zone recorded by a shock front so scrolled-in grass remains
/// flattened radially away from the blast origin in the aftermath (ADR-15928).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RadialBlowdownZone {
    /// Horizontal shock origin `[x, z]`, metres.
    pub origin_xz: [f32; 2],
    /// Outer radius reached by the flattening front, metres.
    pub radius_m: f32,
    /// Encoded strength byte (with crushed bit when flattened).
    pub strength: u8,
    /// Stamp tick of the latest expansion.
    pub tick: u64,
}

/// The CPU trample field (see the module docs).
#[derive(Clone, Debug, PartialEq)]
pub struct TrampleField {
    texel_m: f32,
    window: TrampleWindow,
    placed: bool,
    epoch: u64,
    texels: Vec<u32>,
    trails: VecDeque<TrailSegment>,
    tracks: BTreeMap<u64, PusherTrack>,
    coarse: CoarseTrample,
    counts: TrampleCounts,
    max_age_ticks: u64,
    frame: TrampleFrame,
    blowdown_zones: Vec<RadialBlowdownZone>,
}

impl TrampleField {
    /// A field of `side`² texels of `texel_m` metres (a tier's `trample_texels`,
    /// `trample_texel_m`), keeping trails for `max_age_s` seconds at `hz` ticks per second (the
    /// longest class's [`TrampleRecovery::total_s`]; capped at [`TRAMPLE_MAX_AGE_TICKS`]).
    #[must_use]
    pub fn new(side: u32, texel_m: f32, max_age_s: f32, hz: f32) -> Self {
        let side = side.clamp(1, 4096);
        let texel_m = if texel_m.is_finite() && texel_m > 0.0 {
            texel_m
        } else {
            0.25
        };
        let age = (max_age_s.max(0.0) * hz.max(1.0e-3)).ceil();
        let max_age_ticks = if age.is_finite() {
            (age as u64).min(u64::from(TRAMPLE_MAX_AGE_TICKS))
        } else {
            u64::from(TRAMPLE_MAX_AGE_TICKS)
        };
        Self {
            texel_m,
            window: TrampleWindow { origin: [0, 0], side },
            placed: false,
            epoch: 0,
            texels: vec![0; (side as usize) * (side as usize)],
            trails: VecDeque::new(),
            tracks: BTreeMap::new(),
            coarse: CoarseTrample::default(),
            counts: TrampleCounts::default(),
            max_age_ticks,
            frame: TrampleFrame::default(),
            blowdown_zones: Vec::new(),
        }
    }

    /// Persistent radial blowdown zones currently flattening grass across the field.
    #[must_use]
    pub fn blowdown_zones(&self) -> &[RadialBlowdownZone] {
        &self.blowdown_zones
    }

    /// Texel size, metres.
    #[must_use]
    pub fn texel_m(&self) -> f32 {
        self.texel_m
    }

    /// The window now.
    #[must_use]
    pub fn window(&self) -> TrampleWindow {
        self.window
    }

    /// The tick texel values are relative to.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The raw texels in storage order ([`TrampleWindow::index`]).
    #[must_use]
    pub fn texels(&self) -> &[u32] {
        &self.texels
    }

    /// The trail list, oldest first.
    pub fn trails(&self) -> impl Iterator<Item = &TrailSegment> {
        self.trails.iter()
    }

    /// The coarse gameplay grid.
    #[must_use]
    pub fn coarse(&self) -> &CoarseTrample {
        &self.coarse
    }

    /// Counters.
    #[must_use]
    pub fn counts(&self) -> TrampleCounts {
        TrampleCounts {
            trails: self.trails.len() as u32,
            ..self.counts
        }
    }

    /// The frame record since the last [`TrampleField::take_frame`].
    #[must_use]
    pub fn frame(&self) -> &TrampleFrame {
        &self.frame
    }

    /// Takes the frame record (the GPU mirror applies it) and starts the next one.
    pub fn take_frame(&mut self) -> TrampleFrame {
        let next = TrampleFrame {
            old_window: Some(self.window),
            window: self.window,
            ..TrampleFrame::default()
        };
        std::mem::replace(&mut self.frame, next)
    }

    /// The texel coordinate of world `x`, `z`.
    #[must_use]
    pub fn texel_of(&self, x: f32, z: f32) -> (i32, i32) {
        (
            (x / self.texel_m).floor() as i32,
            (z / self.texel_m).floor() as i32,
        )
    }

    /// The raw texel under world `x`, `z` (0 outside the window).
    #[must_use]
    pub fn raw_at(&self, x: f32, z: f32) -> u32 {
        let (ix, iz) = self.texel_of(x, z);
        if !self.window.contains(ix, iz) {
            return 0;
        }
        self.texels[self.window.index(ix, iz)]
    }

    /// The decoded texel under world `x`, `z`.
    #[must_use]
    pub fn texel_at(&self, x: f32, z: f32) -> Option<TrampleTexel> {
        decode_texel(self.raw_at(x, z), self.epoch)
    }

    /// The trample bend under world `x`, `z` at `tick` (radians, with its direction) for grass
    /// of `class`; `None` where nothing is stamped.
    #[must_use]
    pub fn bend_at(
        &self,
        x: f32,
        z: f32,
        tick: f64,
        hz: f32,
        class: TrampleRecovery,
    ) -> Option<(f32, [f32; 2])> {
        let t = self.texel_at(x, z)?;
        let age = ((tick - t.tick as f64) / f64::from(hz.max(1.0e-3))) as f32;
        Some((
            blade_bend_rad(&t, age, class, TrampleRecovery::CRUSHED),
            t.direction,
        ))
    }

    /// Clears every texel, the trail list, the tracks and the coarse grid
    /// (`foliage.clear_trample`).
    pub fn clear(&mut self) {
        self.texels.fill(0);
        self.trails.clear();
        self.tracks.clear();
        self.coarse = CoarseTrample::default();
        self.blowdown_zones.clear();
        self.frame.cleared = true;
        self.frame.restamps.clear();
        self.frame.stamps.clear();
    }

    /// Re-stamps every texel of the window from the trail list (a GPU mirror that lost its
    /// texels): the frame record becomes a full clear plus every re-stamp.
    pub fn resync(&mut self) {
        let _span = tracing::debug_span!("grass_trample::resync").entered();
        self.texels.fill(0);
        let mut restamps = Vec::new();
        for seg in &self.trails {
            let (lo, hi) = seg.bounds();
            if !self.overlaps_entering(lo, hi, None) {
                continue;
            }
            for k in 0..seg.ticks {
                restamps.push(seg.stamp(k));
            }
        }
        for s in &restamps {
            self.apply(s, None);
        }
        let zones = self.blowdown_zones.clone();
        for z in &zones {
            let stamp = TrampleStamp {
                prev_a: z.origin_xz,
                prev_b: z.origin_xz,
                motion: [0.0; 2],
                radius: z.radius_m,
                velocity: [0.0; 2],
                tick: z.tick.max(self.epoch),
                strength: z.strength,
            };
            if self.ring_overlaps_window(z.origin_xz, 0.0, z.radius_m) {
                self.apply(&stamp, None);
                restamps.push(stamp);
            }
        }
        self.counts.restamps += restamps.len() as u64;
        self.frame.cleared = true;
        self.frame.old_window = None;
        self.frame.restamps = restamps;
        self.frame.stamps.clear();
    }

    /// Centres the window on world `eye` (`[x, z]`), scrolling in whole texels: the entering
    /// texels are cleared and re-stamped from the trail list. A jump of a window or more clears
    /// and re-stamps everything.
    pub fn recenter(&mut self, eye: [f32; 2]) {
        let (cx, cz) = self.texel_of(eye[0], eye[1]);
        let half = (self.window.side / 2) as i32;
        let origin = [cx - half, cz - half];
        if self.placed && origin == self.window.origin {
            return;
        }
        let _span = tracing::debug_span!("grass_trample::recenter").entered();
        let old = self.placed.then_some(self.window);
        let new = TrampleWindow {
            origin,
            side: self.window.side,
        };
        let n = new.side as i32;
        for iz in origin[1]..origin[1] + n {
            for ix in origin[0]..origin[0] + n {
                if old.is_some_and(|w| w.contains(ix, iz)) {
                    continue;
                }
                self.texels[new.index(ix, iz)] = 0;
            }
        }
        self.window = new;
        self.placed = true;
        let mut restamps = Vec::new();
        for seg in &self.trails {
            let (lo, hi) = seg.bounds();
            if !self.overlaps_entering(lo, hi, old) {
                continue;
            }
            for k in 0..seg.ticks {
                restamps.push(seg.stamp(k));
            }
        }
        for s in &restamps {
            self.apply(s, old);
        }
        let zones = self.blowdown_zones.clone();
        for z in &zones {
            let stamp = TrampleStamp {
                prev_a: z.origin_xz,
                prev_b: z.origin_xz,
                motion: [0.0; 2],
                radius: z.radius_m,
                velocity: [0.0; 2],
                tick: z.tick.max(self.epoch),
                strength: z.strength,
            };
            let (lo, hi) = stamp.bounds();
            if self.overlaps_entering(lo, hi, old) {
                self.apply(&stamp, old);
                restamps.push(stamp);
            }
        }
        self.counts.restamps += restamps.len() as u64;
        if old.is_none() {
            self.frame.old_window = None;
        }
        self.frame.window = new;
        self.frame.restamps.extend(restamps);
    }

    fn overlaps_entering(&self, lo: [f32; 2], hi: [f32; 2], old: Option<TrampleWindow>) -> bool {
        let (x0, z0) = self.texel_of(lo[0], lo[1]);
        let (x1, z1) = self.texel_of(hi[0], hi[1]);
        let w = self.window;
        let n = w.side as i32;
        let (x0c, x1c) = (x0.max(w.origin[0]), x1.min(w.origin[0] + n - 1));
        let (z0c, z1c) = (z0.max(w.origin[1]), z1.min(w.origin[1] + n - 1));
        if x0c > x1c || z0c > z1c {
            return false;
        }
        match old {
            None => true,
            Some(o) => {
                let on = o.side as i32;
                // Fully inside the old window: nothing entering.
                !(x0c >= o.origin[0]
                    && x1c < o.origin[0] + on
                    && z0c >= o.origin[1]
                    && z1c < o.origin[1] + on)
            }
        }
    }

    /// Writes one stamp into the texels with a max (`skip`: texels inside it are left alone).
    fn apply(&mut self, s: &TrampleStamp, skip: Option<TrampleWindow>) {
        let (lo, hi) = s.bounds();
        let (x0, z0) = self.texel_of(lo[0], lo[1]);
        let (x1, z1) = self.texel_of(hi[0], hi[1]);
        let w = self.window;
        let n = w.side as i32;
        for iz in z0.max(w.origin[1])..=z1.min(w.origin[1] + n - 1) {
            for ix in x0.max(w.origin[0])..=x1.min(w.origin[0] + n - 1) {
                if skip.is_some_and(|o| o.contains(ix, iz)) {
                    continue;
                }
                let p = [(ix as f32 + 0.5) * self.texel_m, (iz as f32 + 0.5) * self.texel_m];
                if let Some(v) = s.value_at(p, self.epoch) {
                    let t = &mut self.texels[w.index(ix, iz)];
                    *t = (*t).max(v);
                }
            }
        }
    }

    /// Moves the epoch so `tick` fits in 16 bits; texels too old for the new range are cleared
    /// (the GPU mirror applies the same [`rebase_texel`] with [`TrampleFrame::rebase_ticks`]).
    ///
    /// The frame driver calls it once with the frame's last tick before any stamp, so every
    /// stamp of a frame is relative to one epoch.
    pub fn rebase_for(&mut self, tick: u64) {
        if tick < self.epoch + u64::from(TRAMPLE_REBASE_AT) {
            return;
        }
        let step = u64::from(TRAMPLE_REBASE_STEP);
        let steps = (tick - self.epoch - u64::from(TRAMPLE_REBASE_AT)) / step + 1;
        let shift = steps * step;
        for t in &mut self.texels {
            *t = rebase_texel(*t, shift);
        }
        self.epoch += shift;
        self.frame.rebase_ticks += shift;
    }

    /// Stamps tick `tick` with `pushers` (each pusher's capsules swept from where the field last
    /// saw them; a new pusher sweeps from one tick back along its velocity at `hz`).
    pub fn stamp_tick(&mut self, tick: u64, hz: f32, pushers: &[TramplePusher]) {
        let _span = tracing::debug_span!("grass_trample::stamp_tick", pushers = pushers.len()).entered();
        self.rebase_for(tick);
        let dt = 1.0 / hz.max(1.0e-3);
        let mut keys: Vec<&TramplePusher> = pushers.iter().collect();
        keys.sort_by_key(|p| p.key);
        let mut stamps: Vec<(u64, u16, TrampleStamp)> = Vec::new();
        for p in keys {
            let speed = (p.velocity[0] * p.velocity[0] + p.velocity[2] * p.velocity[2]).sqrt();
            let full = (p.velocity[0] * p.velocity[0]
                + p.velocity[1] * p.velocity[1]
                + p.velocity[2] * p.velocity[2])
                .sqrt();
            let scale = if p.strength.is_finite() {
                p.strength.max(0.0)
            } else {
                1.0
            };
            let strength = strength_byte(
                trample_strength(p.mass_kg, full) * scale,
                p.mass_kg > TRAMPLE_CRUSH_KG,
            );
            let w = (speed / 2.0).min(1.0);
            let vel = if speed > 1.0e-4 {
                [p.velocity[0] / speed * w, p.velocity[2] / speed * w]
            } else {
                [0.0, 0.0]
            };
            let segs: Vec<([f32; 2], [f32; 2])> = p
                .capsules
                .iter()
                .map(|c| ([c.a[0], c.a[2]], [c.b[0], c.b[2]]))
                .collect();
            let track = self.tracks.get(&p.key);
            for (ci, (c, seg)) in p.capsules.iter().zip(&segs).enumerate() {
                let prev = track
                    .filter(|t| t.tick < tick && t.tick + 2 >= tick && t.segments.len() == segs.len())
                    .map(|t| t.segments[ci])
                    .filter(|(a, _)| {
                        let d = sub(seg.0, *a);
                        dot(d, d) <= TELEPORT_M * TELEPORT_M
                    })
                    .unwrap_or_else(|| {
                        let back = [p.velocity[0] * dt, p.velocity[2] * dt];
                        (sub(seg.0, back), sub(seg.1, back))
                    });
                let low = c.a[1].min(c.b[1]) - c.radius;
                if !(c.radius.is_finite() && c.radius > 0.0)
                    || strength == 0
                    || low > p.ground_y + TRAMPLE_REACH_M
                {
                    continue;
                }
                stamps.push((
                    p.key,
                    ci as u16,
                    TrampleStamp {
                        prev_a: prev.0,
                        prev_b: prev.1,
                        motion: sub(seg.0, prev.0),
                        radius: c.radius,
                        velocity: vel,
                        tick,
                        strength,
                    },
                ));
            }
            self.tracks.insert(p.key, PusherTrack { tick, segments: segs });
        }
        // Pushers not seen for a while lose their track.
        self.tracks.retain(|_, t| tick.saturating_sub(t.tick) <= 2);
        for (key, ci, s) in &stamps {
            self.apply(s, None);
            self.coarse.stamp(s);
            self.record_trail(*key, *ci, s);
        }
        self.counts.stamps += stamps.len() as u64;
        self.counts.ticks += 1;
        // Trails past the longest age go.
        let max_age = self.max_age_ticks;
        while self
            .trails
            .front()
            .is_some_and(|t| tick.saturating_sub(t.last_tick()) > max_age)
        {
            self.trails.pop_front();
        }
        if tick.is_multiple_of(64) {
            self.coarse.prune(tick, max_age);
        }
        self.frame.stamps.extend(stamps.into_iter().map(|(_, _, s)| s));
    }

    /// Stamps an external radial force footprint (a downwash ground footprint or an expanding
    /// shock front ring with inner/outer radii `radii_m = [r_inner_m, r_outer_m]`) pushing grass
    /// radially away from `origin_xz` (ADR-15928).
    ///
    /// When `permanent` is true (a shock front exceeding grass yield), the flattened zone is
    /// recorded in [`Self::blowdown_zones`] so entering texels stay flattened radially when the
    /// camera scrolls through the aftermath.
    pub fn stamp_radial_blowdown(
        &mut self,
        origin_xz: [f32; 2],
        radii_m: [f32; 2],
        strength: f32,
        crushed: bool,
        permanent: bool,
        tick: u64,
    ) {
        let [r_inner_m, r_outer_m] = radii_m;
        if !origin_xz[0].is_finite()
            || !origin_xz[1].is_finite()
            || !r_inner_m.is_finite()
            || !r_outer_m.is_finite()
            || r_outer_m <= 0.0
            || r_outer_m <= r_inner_m
        {
            return;
        }
        let sb = strength_byte(strength, crushed);
        if sb == 0 {
            return;
        }
        self.rebase_for(tick);
        let r_inner = r_inner_m.max(0.0);
        if permanent {
            if let Some(existing) = self.blowdown_zones.iter_mut().find(|z| {
                (z.origin_xz[0] - origin_xz[0]).abs() < 1.0e-3
                    && (z.origin_xz[1] - origin_xz[1]).abs() < 1.0e-3
            }) {
                existing.radius_m = existing.radius_m.max(r_outer_m);
                existing.strength = existing.strength.max(sb);
                existing.tick = existing.tick.max(tick);
            } else {
                if self.blowdown_zones.len() >= MAX_BLOWDOWN_ZONES {
                    self.blowdown_zones.remove(0);
                }
                self.blowdown_zones.push(RadialBlowdownZone {
                    origin_xz,
                    radius_m: r_outer_m,
                    strength: sb,
                    tick,
                });
            }
        }
        if !self.ring_overlaps_window(origin_xz, r_inner, r_outer_m) {
            return;
        }
        let stamp = TrampleStamp {
            prev_a: origin_xz,
            prev_b: origin_xz,
            motion: [0.0; 2],
            radius: r_outer_m,
            velocity: [0.0; 2],
            tick,
            strength: sb,
        };
        if r_inner <= 0.0 {
            self.apply(&stamp, None);
        } else {
            self.apply_ring(origin_xz, r_inner, r_outer_m, sb, tick);
        }
        self.counts.stamps += 1;
        self.frame.stamps.push(stamp);
    }

    fn ring_overlaps_window(&self, origin_xz: [f32; 2], r_inner: f32, r_outer: f32) -> bool {
        let w = self.window;
        let min_x = w.origin[0] as f32 * self.texel_m;
        let min_z = w.origin[1] as f32 * self.texel_m;
        let max_x = (w.origin[0] + w.side as i32) as f32 * self.texel_m;
        let max_z = (w.origin[1] + w.side as i32) as f32 * self.texel_m;
        let cx = origin_xz[0].clamp(min_x, max_x);
        let cz = origin_xz[1].clamp(min_z, max_z);
        let dx_min = origin_xz[0] - cx;
        let dz_min = origin_xz[1] - cz;
        if dx_min * dx_min + dz_min * dz_min > r_outer * r_outer {
            return false;
        }
        if r_inner > 0.0 {
            let fx = (origin_xz[0] - min_x).abs().max((origin_xz[0] - max_x).abs());
            let fz = (origin_xz[1] - min_z).abs().max((origin_xz[1] - max_z).abs());
            if fx * fx + fz * fz < r_inner * r_inner {
                return false;
            }
        }
        true
    }

    fn apply_ring(&mut self, origin_xz: [f32; 2], r_inner: f32, r_outer: f32, sb: u8, tick: u64) {
        if tick < self.epoch {
            return;
        }
        let rel = tick - self.epoch;
        if rel > u64::from(u16::MAX) {
            return;
        }
        let (x0, z0) = self.texel_of(origin_xz[0] - r_outer, origin_xz[1] - r_outer);
        let (x1, z1) = self.texel_of(origin_xz[0] + r_outer, origin_xz[1] + r_outer);
        let w = self.window;
        let n = w.side as i32;
        let r_in2 = r_inner * r_inner;
        let r_out2 = r_outer * r_outer;
        let prefix = ((rel as u32) << 16) | (u32::from(sb) << 8);
        for iz in z0.max(w.origin[1])..=z1.min(w.origin[1] + n - 1) {
            let pz = (iz as f32 + 0.5) * self.texel_m;
            let dz = pz - origin_xz[1];
            for ix in x0.max(w.origin[0])..=x1.min(w.origin[0] + n - 1) {
                let px = (ix as f32 + 0.5) * self.texel_m;
                let dx = px - origin_xz[0];
                let d2 = dx * dx + dz * dz;
                if d2 > r_out2 || d2 < r_in2 {
                    continue;
                }
                let dir = if d2 > 1.0e-8 {
                    let inv = 1.0 / d2.sqrt();
                    [dx * inv, dz * inv]
                } else {
                    [1.0, 0.0]
                };
                let v = prefix | u32::from(direction_byte(dir));
                let slot = &mut self.texels[w.index(ix, iz)];
                *slot = (*slot).max(v);
            }
        }
    }

    fn record_trail(&mut self, pusher: u64, capsule: u16, s: &TrampleStamp) {
        // The newest run of this pusher capsule is near the back.
        for t in self.trails.iter_mut().rev().take(256) {
            if t.pusher == pusher && t.capsule == capsule {
                if t.continues(pusher, capsule, s) {
                    t.ticks += 1;
                    return;
                }
                break;
            }
        }
        if self.trails.len() >= TRAIL_CAPACITY {
            self.trails.pop_front();
            self.counts.dropped_trails += 1;
        }
        self.trails.push_back(TrailSegment {
            pusher,
            capsule,
            first: *s,
            ticks: 1,
        });
    }

    /// Samples on a square grid of `step` metres inside `radius` of `center` (`foliage.trample`),
    /// at most `limit`: `(x, z, texel)` for every stamped texel.
    #[must_use]
    pub fn samples(
        &self,
        center: [f32; 2],
        radius: f32,
        step: f32,
        limit: usize,
    ) -> Vec<([f32; 2], TrampleTexel)> {
        let mut out = Vec::new();
        let step = step.max(self.texel_m);
        let n = (radius / step).ceil() as i32;
        for j in -n..=n {
            for i in -n..=n {
                let p = [center[0] + i as f32 * step, center[1] + j as f32 * step];
                let d = sub(p, center);
                if dot(d, d) > radius * radius {
                    continue;
                }
                if let Some(t) = self.texel_at(p[0], p[1]) {
                    out.push((p, t));
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }
}

/// The trample class of a grass class (spec 141 § 6.4): the `config/foliage.ron` class whose name
/// the grass class's name contains (`lawn`, `meadow`, `tall_grass`, or a project's own), else by
/// the tallest blade: up to 0.15 m `lawn`, up to 0.6 m `meadow`, above `tall_grass`.
#[must_use]
pub fn trample_class_name<'a>(
    grass_name: &str,
    tallest_blade_m: f32,
    classes: &'a [(String, TrampleRecovery)],
) -> Option<&'a str> {
    let lower = grass_name.to_ascii_lowercase();
    if let Some((n, _)) = classes
        .iter()
        .filter(|(n, _)| n != "crushed")
        .find(|(n, _)| lower.contains(n.as_str()))
    {
        return Some(n.as_str());
    }
    let by_height = if tallest_blade_m <= 0.15 {
        "lawn"
    } else if tallest_blade_m <= 0.6 {
        "meadow"
    } else {
        "tall_grass"
    };
    classes
        .iter()
        .find(|(n, _)| n == by_height)
        .map(|(n, _)| n.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walker(x: f32, vx: f32) -> TramplePusher {
        TramplePusher {
            key: 7,
            capsules: vec![TrampleCapsule {
                a: [x, 0.3, 0.0],
                b: [x, 1.5, 0.0],
                radius: 0.3,
            }],
            velocity: [vx, 0.0, 0.0],
            mass_kg: 70.0,
            strength: 1.0,
            ground_y: 0.0,
        }
    }

    #[test]
    fn strength_formula_matches_the_spec() {
        assert!((trample_strength(70.0, 2.0) - 1.0).abs() < 1e-6);
        assert!((trample_strength(70.0, 0.0) - 0.5).abs() < 1e-6);
        assert!((trample_strength(70.0, 1.0) - 0.75).abs() < 1e-6);
        assert_eq!(trample_strength(2000.0, 0.1), 1.0);
        assert!((trample_strength(8.75, 2.0) - 0.5).abs() < 1e-5);
        assert_eq!(trample_strength(-1.0, 1.0), 0.0);
        assert_eq!(trample_strength(f32::NAN, 1.0), 0.0);
    }

    #[test]
    fn texel_packing_round_trips_and_orders_by_tick() {
        let s = strength_byte(0.5, true);
        assert_eq!(s & 0x80, 0x80);
        let v = (300u32 << 16) | (u32::from(s) << 8) | u32::from(direction_byte([0.0, 1.0]));
        let t = decode_texel(v, 1000).expect("a stamped texel");
        assert_eq!(t.tick, 1300);
        assert!(t.crushed);
        assert!((t.strength - 64.0 / 127.0).abs() < 1e-6);
        assert!(t.direction[1] > 0.999);
        // A newer stamp wins under max whatever its strength.
        let older = (299u32 << 16) | (0xffu32 << 8);
        assert!(v > older);
        assert_eq!(decode_texel(0, 5), None);
    }

    #[test]
    fn envelope_holds_then_springs_back_with_an_overshoot() {
        let c = TrampleRecovery::MEADOW;
        assert_eq!(bend_envelope(0.0, c), 1.0);
        assert_eq!(bend_envelope(2.0, c), 1.0);
        assert!(bend_envelope(2.0 + 8.0, c).abs() < 0.05);
        let min = (0..1000)
            .map(|i| bend_envelope(2.0 + i as f32 * 0.01 * 8.0, c))
            .fold(f32::INFINITY, f32::min);
        assert!(min < 0.0, "slight overshoot past upright: {min}");
        assert!(min > -0.1);
        assert_eq!(bend_envelope(c.total_s() + 0.01, c), 0.0);
    }

    #[test]
    fn swept_stamp_covers_the_whole_path() {
        let s = TrampleStamp {
            prev_a: [0.0, 0.0],
            prev_b: [0.0, 0.0],
            motion: [10.0, 0.0],
            radius: 0.5,
            velocity: [1.0, 0.0],
            tick: 1,
            strength: 100,
        };
        for i in 0..=100 {
            assert!(s.swept_dist2([i as f32 * 0.1, 0.0]) < 1e-9);
            assert!(s.value_at([i as f32 * 0.1, 0.4], 0).is_some());
        }
        assert!(s.value_at([5.0, 0.6], 0).is_none());
        // A sideways capsule swept forward is a parallelogram: its inside is covered.
        let p = TrampleStamp {
            prev_a: [0.0, -2.0],
            prev_b: [0.0, 2.0],
            motion: [3.0, 0.5],
            radius: 0.1,
            ..s
        };
        assert_eq!(p.swept_dist2([1.5, 0.2]), 0.0);
        assert!(p.swept_dist2([5.0, 0.0]) > 1.0);
    }

    #[test]
    fn rebase_keeps_young_texels_and_drops_old_ones() {
        let mut f = TrampleField::new(64, 0.125, 1000.0, 60.0);
        f.recenter([0.0, 0.0]);
        f.stamp_tick(10, 60.0, &[walker(-2.0, 1.0)]);
        let far = 10 + u64::from(TRAMPLE_REBASE_AT) + 5;
        f.stamp_tick(far - 100, 60.0, &[walker(2.0, 1.0)]);
        let young = f.texel_at(2.0, 0.0).expect("stamped");
        assert_eq!(young.tick, far - 100);
        f.stamp_tick(far, 60.0, &[]);
        assert!(f.epoch() > 0);
        assert_eq!(
            f.texel_at(2.0, 0.0).expect("kept").tick,
            far - 100,
            "young texel keeps its tick"
        );
        assert_eq!(f.texel_at(-2.0, 0.0), None, "old texel cleared");
    }

    #[test]
    fn trail_runs_merge_and_capacity_drops_the_oldest() {
        let mut f = TrampleField::new(64, 0.125, 1000.0, 60.0);
        f.recenter([0.0, 0.0]);
        for k in 0..10u64 {
            f.stamp_tick(k + 1, 60.0, &[walker(-2.0 + k as f32 * 0.025, 1.5)]);
        }
        assert_eq!(f.counts().trails, 1, "a straight constant-speed walk is one run");
        assert_eq!(f.trails().next().expect("one run").ticks, 10);
        let mut g = TrampleField::new(16, 0.125, 1.0e6, 60.0);
        g.recenter([0.0, 0.0]);
        for k in 0..(TRAIL_CAPACITY as u64 + 10) {
            // Each tick a new pusher: no run merges.
            let mut p = walker(0.0, 0.0);
            p.key = k;
            g.stamp_tick(k + 1, 60.0, &[p]);
        }
        assert_eq!(g.counts().trails as usize, TRAIL_CAPACITY);
        assert_eq!(g.counts().dropped_trails, 10);
    }

    #[test]
    fn flying_pushers_and_zero_strength_do_not_stamp() {
        let mut f = TrampleField::new(64, 0.125, 100.0, 60.0);
        f.recenter([0.0, 0.0]);
        let mut p = walker(0.0, 1.0);
        p.capsules[0].a[1] = 5.0;
        p.capsules[0].b[1] = 6.0;
        f.stamp_tick(1, 60.0, &[p]);
        let mut q = walker(1.0, 1.0);
        q.key = 9;
        q.strength = 0.0;
        f.stamp_tick(2, 60.0, &[q]);
        assert_eq!(f.texels().iter().filter(|t| **t != 0).count(), 0);
    }

    #[test]
    fn class_names_by_name_then_height() {
        let classes: Vec<(String, TrampleRecovery)> = [
            ("lawn", TrampleRecovery::LAWN),
            ("meadow", TrampleRecovery::MEADOW),
            ("tall_grass", TrampleRecovery::TALL_GRASS),
            ("crushed", TrampleRecovery::CRUSHED),
        ]
        .into_iter()
        .map(|(n, c)| (n.to_owned(), c))
        .collect();
        assert_eq!(trample_class_name("Meadow_mix", 0.1, &classes), Some("meadow"));
        assert_eq!(trample_class_name("short", 0.1, &classes), Some("lawn"));
        assert_eq!(trample_class_name("mid", 0.4, &classes), Some("meadow"));
        assert_eq!(trample_class_name("reeds", 1.2, &classes), Some("tall_grass"));
        assert_eq!(
            trample_class_name("crushed_fake", 1.2, &classes),
            Some("tall_grass")
        );
    }

    #[test]
    fn radial_blowdown_flattens_outward_and_persists_across_recenter() {
        let mut f = TrampleField::new(64, 0.5, 400.0, 60.0);
        // Camera starts near +X 400 m; shock front expands past 1.5 km from origin.
        f.recenter([400.0, 0.0]);
        f.stamp_radial_blowdown([0.0, 0.0], [350.0, 450.0], 1.0, true, true, 100);
        let t = f.texel_at(400.0, 0.0).expect("grass stamped at 400 m");
        assert!(t.crushed, "shock front crushes/flattens grass");
        assert!(t.strength > 0.9);
        assert!(
            t.direction[0] > 0.98 && t.direction[1].abs() < 0.1,
            "grass points radially outward along +X: {:?}",
            t.direction
        );

        // Expand shock front out to 1.5 km, then jump camera to -Z 1200 m in the aftermath.
        f.stamp_radial_blowdown([0.0, 0.0], [1100.0, 1500.0], 0.95, true, true, 260);
        assert_eq!(f.blowdown_zones().len(), 1);
        f.recenter([0.0, -1200.0]);
        let south = f
            .texel_at(0.0, -1200.0)
            .expect("aftermath grass at -Z 1200 m restored on recenter");
        assert!(south.crushed);
        assert!(
            south.direction[1] < -0.98 && south.direction[0].abs() < 0.1,
            "aftermath grass points radially outward along -Z: {:?}",
            south.direction
        );
    }
}
