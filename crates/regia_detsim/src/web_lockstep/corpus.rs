// SPDX-License-Identifier: MPL-2.0
//! The lockstep arithmetic corpus (ADR-11354): a fixed scenario whose components each exercise one
//! part of the [`super::ArithmeticProfile`], hashed separately every tick.
//!
//! Components, in hash and report order ([`COMPONENT_NAMES`]):
//!
//! | Component | What it steps |
//! |---|---|
//! | `bodies` | 12 bodies: thrust from validated inputs, gravity, damping, wall bounces, ordered pair push-apart with [`crate::math::sqrt`] |
//! | `trig` | a wrapped phase through `sin`, `cos`, `atan2`, `exp`, `hypot`, `cbrt`, `tanh`, `powf`, `ln` |
//! | `subnormal` | a halving chain from the smallest normal down through the subnormal range, subnormal products, quotients and gradual-underflow sums |
//! | `signed_zero` | underflow to `-0`, `1 / -0`, [`crate::float::canonical`], `det_max(-0, +0)`, `atan2` of canonical zeros |
//! | `nan_boundary` | `0 / 0`, `inf - inf`, `sqrt(-x)` and NaN/infinity edge inputs, canonical at the hash and rejected at the validation boundary |
//! | `fused` | `a * b + c` with two roundings beside an explicit fused multiply-add, in `f64`, on inputs where they differ |
//! | `fixed` | wrapping integer arithmetic fed by the float bits |
//! | `rng` | the [`DetRng`] state words |
//! | `resync` | every 2,500 ticks the whole state goes through its byte codec and back (a resync), and the bytes' hash is kept |
//!
//! Inputs come from [`CORPUS_SEED`] through [`DetRng`] (integer arithmetic) and from the checked-in
//! [`EDGE_BITS`] table, so the corpus needs no file and runs the same way in a browser as natively.

use crate::float::{canonical, det_clamp, det_max, det_min};
use crate::golden::{DetRun, DetScenario, StateHasher, TickRate};
use crate::math;
use crate::rng::DetRng;

/// Ticks in one corpus run (spec 141 § 9: at least 10,000).
pub const CORPUS_TICKS: u32 = 10_000;

/// The checked-in corpus seed (`"REGIAWEB"` in ASCII).
pub const CORPUS_SEED: u64 = 0x5245_4749_4157_4542;

/// The scenario name ([`DetScenario::name`]).
pub const CORPUS_NAME: &str = "web_lockstep_corpus";

/// Pinned [`super::CorpusTrace::digest`] of [`record_corpus`] for [`CORPUS_TICKS`] ticks under
/// [`super::ArithmeticProfile::current`] (ADR-11879).
///
/// [`super::LockstepProof::verify`] rejects any proof whose `reference_digest` differs from this
/// constant, and the reproducibility test asserts that a live run reproduces it. Any corpus edit
/// must bump [`super::CORPUS_VERSION`], update this pin, and re-record every proof row. The digest
/// also folds in the arithmetic profile's hash, so a [`crate::MATH_BITS_VERSION`] bump moves this pin
/// without a corpus edit; the value here is for `MATH_BITS_VERSION` 2.
pub const CORPUS_DIGEST: u64 = 0x3eaf_431f_b0bc_8f26;

/// Number of hashed components.
pub const COMPONENT_COUNT: usize = 9;

/// Component names, in hash and report order.
pub const COMPONENT_NAMES: [&str; COMPONENT_COUNT] = [
    "bodies",
    "trig",
    "subnormal",
    "signed_zero",
    "nan_boundary",
    "fused",
    "fixed",
    "rng",
    "resync",
];

/// The checked-in edge inputs, as `f32` bit patterns: both zeros, the smallest and largest subnormals
/// of both signs, the smallest normal, ones, the largest finite value, both infinities, quiet NaNs of
/// both signs, a signalling NaN, a NaN with a payload, and a few ordinary values.
pub const EDGE_BITS: [u32; 20] = [
    0x0000_0000, // +0
    0x8000_0000, // -0
    0x0000_0001, // smallest subnormal
    0x8000_0001, // -smallest subnormal
    0x007f_ffff, // largest subnormal
    0x807f_ffff, // -largest subnormal
    0x0080_0000, // smallest normal
    0x0040_0000, // a mid subnormal
    0x3f80_0000, // 1
    0xbf80_0000, // -1
    0x7f7f_ffff, // largest finite
    0xff7f_ffff, // -largest finite
    0x7f80_0000, // +inf
    0xff80_0000, // -inf
    0x7fc0_0000, // quiet NaN
    0xffc0_0000, // -quiet NaN
    0x7f80_0001, // signalling NaN
    0x7fc1_2345, // NaN with a payload
    0x3dcc_cccd, // 0.1
    0x4049_0fdb, // pi
];

const BODIES: usize = 12;
const RESYNC_EVERY: u32 = 2_500;
const WALL: f32 = 40.0;
const RADIUS: f32 = 3.0;
const ACCEL: f32 = 18.0;
const GRAVITY: f32 = 9.81;
const DAMPING: f32 = 0.995;
const RESTITUTION: f32 = 0.8;
const TWO_PI: f32 = 2.0 * core::f32::consts::PI;
/// Bytes in the resync codec: 12 bodies x 4 f32, 4 x 4 f32 arrays, 1 u32 zero_inv_bits, 3 f64, 2 i64, 4 + 1 u64 rng, 1 u64.
const STATE_BYTES: usize = BODIES * 16 + 4 * 16 + 4 + 3 * 8 + 2 * 8 + 5 * 8 + 8;

/// How often each edge class happened in a run. Every count comes from the deterministic state, so
/// two targets that agree on every tick hash agree here too.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CorpusCoverage {
    /// Results that were subnormal.
    pub subnormal_results: u32,
    /// Subnormals that survived a multiply by one through an optimization barrier (no flush).
    pub subnormal_survivals: u32,
    /// Results that were `-0` before canonicalization.
    pub negative_zero_results: u32,
    /// Results that were NaN before canonicalization.
    pub nan_results: u32,
    /// Results that were infinite.
    pub infinity_results: u32,
    /// Inputs the validation boundary rejected (not finite).
    pub boundary_rejections: u32,
    /// Ticks where the fused multiply-add and the two-rounding form gave different bits.
    pub fused_differs: u32,
    /// Resyncs through the byte codec.
    pub resyncs: u32,
}

impl CorpusCoverage {
    /// The counts in declaration order (the trace's `coverage=` line).
    pub const fn to_array(&self) -> [u32; 8] {
        [
            self.subnormal_results,
            self.subnormal_survivals,
            self.negative_zero_results,
            self.nan_results,
            self.infinity_results,
            self.boundary_rejections,
            self.fused_differs,
            self.resyncs,
        ]
    }

    /// The counts from [`CorpusCoverage::to_array`] order.
    pub const fn from_array(a: [u32; 8]) -> Self {
        CorpusCoverage {
            subnormal_results: a[0],
            subnormal_survivals: a[1],
            negative_zero_results: a[2],
            nan_results: a[3],
            infinity_results: a[4],
            boundary_rejections: a[5],
            fused_differs: a[6],
            resyncs: a[7],
        }
    }
}

/// A planted fault for the divergence report's tests and negative controls: after tick `tick` steps,
/// flip bit `bit` (taken mod 32 or 64) of component `component`'s first hashed word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plant {
    /// The tick after whose step the bit flips.
    pub tick: u32,
    /// Index into [`COMPONENT_NAMES`].
    pub component: usize,
    /// Bit to flip.
    pub bit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Body {
    px: f32,
    py: f32,
    vx: f32,
    vy: f32,
}

/// The corpus scenario. Implements [`DetScenario`] for the golden harness; [`record_corpus`] records
/// its per-component trace.
#[derive(Debug, Clone)]
pub struct LockstepCorpus {
    rng: DetRng,
    bodies: [Body; BODIES],
    /// phase, a, b, c.
    trig: [f32; 4],
    /// halving chain, subnormal product, quotient, gradual-underflow sum.
    sub: [f32; 4],
    /// atan2 of canonical zeros, raw underflow, canonical underflow, det_max of zeros.
    zero: [f32; 4],
    /// Raw bits of `1.0 / -0.0` (must be `-inf`, `0xff80_0000`, not `+inf`).
    zero_inv_bits: u32,
    /// validated accumulator, canonical 0/0, canonical inf-inf, canonical sqrt(-x).
    nan: [f32; 4],
    /// fused accumulator, two-rounding accumulator, last difference.
    fused: [f64; 3],
    fixed: [i64; 2],
    resync: u64,
    coverage: CorpusCoverage,
    plant: Option<Plant>,
    seed: u64,
}

impl Default for LockstepCorpus {
    fn default() -> Self {
        LockstepCorpus::new()
    }
}

/// `true` when `x` is a nonzero subnormal (an integer test on the bits).
const fn is_subnormal_bits(x: f32) -> bool {
    let m = x.to_bits() & 0x7fff_ffff;
    m != 0 && m < 0x0080_0000
}

const fn is_negative_zero(x: f32) -> bool {
    x.to_bits() == 0x8000_0000
}

impl LockstepCorpus {
    /// The corpus at its start state for [`CORPUS_SEED`].
    pub fn new() -> Self {
        let mut c = LockstepCorpus {
            rng: DetRng::seed_from(CORPUS_SEED),
            bodies: [Body {
                px: 0.0,
                py: 0.0,
                vx: 0.0,
                vy: 0.0,
            }; BODIES],
            trig: [0.0; 4],
            sub: [0.0; 4],
            zero: [0.0; 4],
            zero_inv_bits: 0,
            nan: [0.0; 4],
            fused: [0.0; 3],
            fixed: [0; 2],
            resync: 0,
            coverage: CorpusCoverage::default(),
            plant: None,
            seed: CORPUS_SEED,
        };
        c.reset_to(CORPUS_SEED);
        c
    }

    /// The same corpus with a planted fault ([`Plant`]).
    #[must_use]
    pub fn with_plant(mut self, plant: Plant) -> Self {
        self.plant = Some(plant);
        self
    }

    /// The edge classes seen so far in this run.
    pub const fn coverage(&self) -> CorpusCoverage {
        self.coverage
    }

    /// The whole simulation state as bytes: the resync codec (raw bits, little-endian, fixed order).
    /// Coverage counters and a plant are not part of it.
    pub fn snapshot(&self) -> Vec<u8> {
        self.encode().to_vec()
    }

    /// A corpus resumed from [`LockstepCorpus::snapshot`] bytes, with zeroed coverage counters, or
    /// `None` when the length or the rng words are wrong. Stepping it from the snapshot's next tick
    /// gives the same component hashes as the uninterrupted run (a replay or late join).
    pub fn restore(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; STATE_BYTES] = bytes.try_into().ok()?;
        let mut corpus = LockstepCorpus::new();
        corpus.decode(bytes)?;
        corpus.coverage = CorpusCoverage::default();
        Some(corpus)
    }

    fn reset_to(&mut self, seed: u64) {
        self.seed = seed;
        self.rng = DetRng::seed_from(seed);
        let mut setup = self.rng.stream(1);
        for (i, b) in self.bodies.iter_mut().enumerate() {
            let fi = i as f32;
            b.px = (setup.unit_f32() * 2.0 - 1.0) * (WALL - RADIUS);
            b.py = (setup.unit_f32() * 2.0 - 1.0) * (WALL - RADIUS);
            b.vx = setup.unit_f32() * 4.0 - 2.0 + fi * 0.125;
            b.vy = setup.unit_f32() * 4.0 - 2.0;
        }
        self.trig = [0.25, 0.0, 0.0, 0.0];
        self.sub = [f32::MIN_POSITIVE, 0.0, 0.0, 0.0];
        self.zero = [0.0; 4];
        self.zero_inv_bits = 0;
        self.nan = [0.0; 4];
        self.fused = [0.0; 3];
        self.fixed = [0x1234_5678, -0x0765_4321];
        self.resync = 0;
        self.coverage = CorpusCoverage::default();
    }

    fn edge(&mut self) -> f32 {
        f32::from_bits(EDGE_BITS[self.rng.range_u32(EDGE_BITS.len() as u32) as usize])
    }

    /// The validation boundary: a non-finite input is rejected (counted, replaced by `0`); a finite one
    /// is clamped to `[-1, 1]` with one zero sign.
    fn validate(&mut self, v: f32) -> f32 {
        self.observe(v);
        if !v.is_finite() {
            self.coverage.boundary_rejections += 1;
            return 0.0;
        }
        det_clamp(v, -1.0, 1.0)
    }

    /// Count the edge class of a raw result.
    fn observe(&mut self, v: f32) {
        if v.is_nan() {
            self.coverage.nan_results += 1;
        } else if v.is_infinite() {
            self.coverage.infinity_results += 1;
        } else if is_negative_zero(v) {
            self.coverage.negative_zero_results += 1;
        } else if is_subnormal_bits(v) {
            self.coverage.subnormal_results += 1;
            if is_subnormal_bits(core::hint::black_box(v) * core::hint::black_box(1.0_f32)) {
                self.coverage.subnormal_survivals += 1;
            }
        }
    }

    fn step_bodies(&mut self, tick: u32) {
        let dt = TickRate::DEFAULT.dt();
        // One edge input in eight ticks replaces a thrust value before validation.
        let edge_slot = if tick.is_multiple_of(8) {
            self.rng.range_u32(BODIES as u32 * 2)
        } else {
            u32::MAX
        };
        // Inputs first, in body order, through the validation boundary.
        let mut thrust = [[0.0f32; 2]; BODIES];
        for (slot, t) in (0u32..).step_by(2).zip(thrust.iter_mut()) {
            let mut tx = self.rng.unit_f32() * 2.0 - 1.0;
            let mut ty = self.rng.unit_f32() * 2.0 - 1.0;
            if edge_slot == slot {
                tx = self.edge();
            } else if edge_slot == slot + 1 {
                ty = self.edge();
            }
            *t = [self.validate(tx), self.validate(ty)];
        }
        let lim = WALL - RADIUS;
        for (b, [tx, ty]) in self.bodies.iter_mut().zip(thrust) {
            b.vx = (b.vx + tx * ACCEL * dt) * DAMPING;
            b.vy = (b.vy + (ty * ACCEL - GRAVITY) * dt) * DAMPING;
            b.px += b.vx * dt;
            b.py += b.vy * dt;
            if b.px < -lim {
                b.px = -lim - (b.px + lim);
                b.vx = -b.vx * RESTITUTION;
            } else if b.px > lim {
                b.px = lim - (b.px - lim);
                b.vx = -b.vx * RESTITUTION;
            }
            if b.py < -lim {
                b.py = -lim - (b.py + lim);
                b.vy = -b.vy * RESTITUTION;
            } else if b.py > lim {
                b.py = lim - (b.py - lim);
                b.vy = -b.vy * RESTITUTION;
            }
        }
        // Ordered pair push-apart: i < j, in index order.
        let r2 = (2.0 * RADIUS) * (2.0 * RADIUS);
        for split in 1..BODIES {
            let (head, tail) = self.bodies.split_at_mut(split);
            let Some((a, _)) = head.split_last_mut() else {
                continue;
            };
            for b in tail.iter_mut() {
                let dx = b.px - a.px;
                let dy = b.py - a.py;
                let d2 = dx * dx + dy * dy;
                if d2 < r2 && d2 > 0.0 {
                    let d = math::sqrt(d2);
                    let push = (2.0 * RADIUS - d) * 0.5 / d;
                    a.px -= dx * push;
                    a.py -= dy * push;
                    b.px += dx * push;
                    b.py += dy * push;
                }
            }
        }
    }

    fn step_trig(&mut self) {
        let jitter = self.rng.unit_f32() * 0.01;
        let mut phase = self.trig[0] + 0.0137 + jitter;
        if phase > core::f32::consts::PI {
            phase -= TWO_PI;
        }
        let a = math::sin(phase) * math::cos(phase * 1.7);
        let b = math::atan2(a, math::cos(phase));
        let c = math::exp(-math::hypot(a, b))
            + math::cbrt(a)
            + math::tanh(b)
            + math::powf(a.abs() + 0.5, 1.3)
            + math::ln(1.0 + b.abs());
        self.trig = [phase, a, b, c];
    }

    fn step_subnormal(&mut self) {
        let mut chain = self.sub[0] * 0.5;
        if chain == 0.0 {
            chain = f32::MIN_POSITIVE * (1.0 + self.rng.unit_f32());
        }
        self.observe(chain);
        // A subnormal edge times a small factor (stays subnormal or underflows to a signed zero).
        let edge = f32::from_bits(EDGE_BITS[2 + self.rng.range_u32(6) as usize]);
        let product = edge * 0.75;
        self.observe(product);
        let quotient = chain / 3.0;
        self.observe(quotient);
        // Gradual underflow: the difference of two nearby normals is exact and may be subnormal.
        let sum = (chain + 1.0e-38) - 1.0e-38;
        self.observe(sum);
        self.sub = [chain, canonical(product), quotient, sum];
    }

    fn step_signed_zero(&mut self) {
        let tiny = 1.0e-30 * (1.0 + self.rng.unit_f32());
        let raw = core::hint::black_box(-tiny) * tiny; // underflows to -0
        self.observe(raw);
        let inv = 1.0 / core::hint::black_box(raw); // -inf
        self.observe(inv);
        let zmax = det_max(raw, 0.0);
        let angle = math::atan2(canonical(raw), -1.0);
        let raw_angle = math::atan2(det_min(raw, -0.0), -1.0);
        // The input-dependent last word keeps the component moving every tick.
        self.zero = [angle + raw_angle, raw, canonical(raw), zmax + tiny * 1.0e30];
        self.zero_inv_bits = inv.to_bits();
    }

    fn step_nan_boundary(&mut self) {
        let x = self.rng.unit_f32() + 0.5;
        let zero = core::hint::black_box(0.0_f32);
        let inf = core::hint::black_box(f32::INFINITY);
        let n0 = zero / core::hint::black_box(0.0_f32);
        let n1 = inf - core::hint::black_box(f32::INFINITY);
        let n2 = math::sqrt(-x);
        let edge = self.edge();
        let mut acc = self.nan[0] * 0.5;
        for v in [n0, n1, n2, edge, x] {
            acc += self.validate(v);
        }
        let m = det_max(n0, x); // NaN operand ignored
        self.nan = [acc + m, canonical(n0), canonical(n1), canonical(n2)];
    }

    fn step_fused(&mut self) {
        // a * b = 1 - e^2 rounds to 1 in two roundings; the fused form keeps -e^2.
        let e = (1.0 + self.rng.unit_f64()) * (1.0 / 1_073_741_824.0); // (1..2) * 2^-30
        let a = 1.0 + e;
        let b = 1.0 - e;
        let c = -1.0;
        let unfused = a * b + c;
        let fused = math::fma_f64(a, b, c);
        if fused.to_bits() != unfused.to_bits() {
            self.coverage.fused_differs += 1;
        }
        let mut acc_f = self.fused[0] * 0.5 + fused * 1.0e18;
        let mut acc_u = self.fused[1] * 0.5 + unfused * 1.0e18;
        if !(-1.0e6..=1.0e6).contains(&acc_f) {
            acc_f = 0.0;
        }
        if !(-1.0e6..=1.0e6).contains(&acc_u) {
            acc_u = 0.0;
        }
        self.fused = [acc_f, acc_u, fused - unfused];
    }

    fn step_fixed(&mut self) {
        let feed = i64::from(self.bodies[0].px.to_bits()) ^ i64::from(self.trig[2].to_bits());
        self.fixed[0] = self.fixed[0]
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(feed);
        self.fixed[1] = self.fixed[1].wrapping_add((self.fixed[0] >> 40).rem_euclid(1_000));
    }

    /// The whole state as bytes (the resync codec): raw bits, little-endian, fixed order.
    fn encode(&self) -> [u8; STATE_BYTES] {
        let mut out = [0u8; STATE_BYTES];
        let mut at = 0;
        let mut put = |bytes: &[u8]| {
            out[at..at + bytes.len()].copy_from_slice(bytes);
            at += bytes.len();
        };
        for b in &self.bodies {
            for v in [b.px, b.py, b.vx, b.vy] {
                put(&v.to_bits().to_le_bytes());
            }
        }
        for arr in [&self.trig, &self.sub, &self.zero, &self.nan] {
            for v in arr {
                put(&v.to_bits().to_le_bytes());
            }
        }
        put(&self.zero_inv_bits.to_le_bytes());
        for v in &self.fused {
            put(&v.to_bits().to_le_bytes());
        }
        for v in &self.fixed {
            put(&v.to_le_bytes());
        }
        put(&self.rng.key().to_le_bytes());
        for w in self.rng.state() {
            put(&w.to_le_bytes());
        }
        put(&self.resync.to_le_bytes());
        out
    }

    /// Restore the state from [`LockstepCorpus::encode`]'s bytes. `None` when the rng words are invalid.
    fn decode(&mut self, bytes: &[u8; STATE_BYTES]) -> Option<()> {
        let mut r = Reader { bytes, at: 0 };
        let mut bodies = self.bodies;
        for b in &mut bodies {
            b.px = r.f32()?;
            b.py = r.f32()?;
            b.vx = r.f32()?;
            b.vy = r.f32()?;
        }
        let mut arrays = [[0.0f32; 4]; 4];
        for arr in &mut arrays {
            for v in arr.iter_mut() {
                *v = r.f32()?;
            }
        }
        let zero_inv_bits = r.u32()?;
        let fused = [
            f64::from_bits(r.u64()?),
            f64::from_bits(r.u64()?),
            f64::from_bits(r.u64()?),
        ];
        let fixed = [r.u64()? as i64, r.u64()? as i64];
        let key = r.u64()?;
        let s = [r.u64()?, r.u64()?, r.u64()?, r.u64()?];
        let resync = r.u64()?;
        let rng = DetRng::from_state(key, s)?;
        self.bodies = bodies;
        [self.trig, self.sub, self.zero, self.nan] = arrays;
        self.zero_inv_bits = zero_inv_bits;
        self.fused = fused;
        self.fixed = fixed;
        self.rng = rng;
        self.resync = resync;
        Some(())
    }

    fn resync_now(&mut self) {
        let bytes = self.encode();
        let mut restored = self.clone();
        // A decode failure leaves the state as it was; the hash below still records the bytes, and a
        // target whose codec differs diverges here.
        if restored.decode(&bytes).is_some() && restored.encode() == bytes {
            *self = restored;
        }
        self.resync = super::fnv1a(super::FNV_OFFSET, &bytes);
        self.coverage.resyncs += 1;
    }

    fn apply_plant(&mut self, component: usize, bit: u32) {
        let flip32 = |v: f32| f32::from_bits(v.to_bits() ^ (1 << (bit % 32)));
        let flip64 = 1u64 << (bit % 64);
        match component {
            0 => self.bodies[0].px = flip32(self.bodies[0].px),
            1 => self.trig[0] = flip32(self.trig[0]),
            2 => self.sub[0] = flip32(self.sub[0]),
            3 => self.zero[0] = flip32(self.zero[0]),
            4 => self.nan[0] = flip32(self.nan[0]),
            5 => self.fused[0] = f64::from_bits(self.fused[0].to_bits() ^ flip64),
            6 => self.fixed[0] ^= flip64 as i64,
            7 => {
                let mut s = self.rng.state();
                s[0] ^= flip64;
                if let Some(rng) = DetRng::from_state(self.rng.key(), s) {
                    self.rng = rng;
                }
            }
            _ => self.resync ^= flip64,
        }
    }

    /// The hash of each component after the last step, in [`COMPONENT_NAMES`] order.
    pub fn component_hashes(&self) -> [u64; COMPONENT_COUNT] {
        let mut out = [0u64; COMPONENT_COUNT];
        for (c, slot) in out.iter_mut().enumerate() {
            let mut h = StateHasher::new();
            self.hash_component(c, &mut h);
            *slot = h.finish();
        }
        out
    }

    fn hash_component(&self, c: usize, h: &mut StateHasher) {
        match c {
            0 => {
                for (i, b) in self.bodies.iter().enumerate() {
                    h.item("body", i as u32);
                    h.f32("px", b.px);
                    h.f32("py", b.py);
                    h.f32("vx", b.vx);
                    h.f32("vy", b.vy);
                }
            }
            1 => hash4(h, &self.trig, ["phase", "a", "b", "c"]),
            2 => hash4(h, &self.sub, ["chain", "product", "quotient", "sum"]),
            3 => {
                // Raw bits on purpose: the sign of an IEEE zero product and its reciprocal are
                // specified, so both must agree.
                h.f32("angle", self.zero[0]);
                h.u32("raw_bits", self.zero[1].to_bits());
                h.f32("canonical", self.zero[2]);
                h.f32("max", self.zero[3]);
                h.u32("inv_bits", self.zero_inv_bits);
            }
            4 => hash4(h, &self.nan, ["acc", "zero_div", "inf_sub", "sqrt_neg"]),
            5 => {
                h.u64("fused", self.fused[0].to_bits());
                h.u64("unfused", self.fused[1].to_bits());
                h.u64("diff", self.fused[2].to_bits());
            }
            6 => {
                h.u64("a", self.fixed[0] as u64);
                h.u64("b", self.fixed[1] as u64);
            }
            7 => {
                for w in self.rng.state() {
                    h.u64("s", w);
                }
            }
            _ => h.u64("resync", self.resync),
        }
    }
}

/// A little-endian cursor over the resync bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let s = self.bytes.get(self.at..self.at + N)?;
        self.at += N;
        s.try_into().ok()
    }

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_bits(u32::from_le_bytes(self.take::<4>()?)))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take::<4>()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take::<8>()?))
    }
}

fn hash4(h: &mut StateHasher, v: &[f32; 4], names: [&'static str; 4]) {
    for (x, name) in v.iter().zip(names) {
        h.f32(name, *x);
    }
}

impl DetScenario for LockstepCorpus {
    fn name(&self) -> &str {
        CORPUS_NAME
    }

    fn default_run(&self) -> DetRun {
        DetRun::new(CORPUS_SEED, CORPUS_TICKS, TickRate::DEFAULT)
    }

    fn reset(&mut self, run: &DetRun) {
        self.reset_to(run.seed);
    }

    fn step(&mut self, tick: u32) {
        let _span = tracing::trace_span!("web_lockstep_corpus_step").entered();
        self.step_bodies(tick);
        self.step_trig();
        self.step_subnormal();
        self.step_signed_zero();
        self.step_nan_boundary();
        self.step_fused();
        self.step_fixed();
        if (tick + 1).is_multiple_of(RESYNC_EVERY) {
            self.resync_now();
        }
        if let Some(p) = self.plant
            && p.tick == tick
        {
            self.apply_plant(p.component, p.bit);
        }
    }

    fn hash_state(&self, h: &mut StateHasher) {
        for (name, value) in COMPONENT_NAMES.iter().zip(self.component_hashes()) {
            h.u64(name, value);
        }
    }

    fn flip_bit(&mut self, bit: u32) -> bool {
        self.apply_plant(0, bit);
        true
    }
}

/// Record a fresh corpus for `ticks` ticks under the label `target` (see [`record_corpus_with`]).
pub fn record_corpus(target: &str, ticks: u32) -> super::CorpusTrace {
    record_corpus_with(&mut LockstepCorpus::new(), target, ticks)
}

/// Reset `corpus` to [`CORPUS_SEED`], put the thread on the IEEE default float environment (a no-op
/// where there is no such control, as in wasm), step `ticks` ticks and keep every component's hash
/// after each. `target` is the trace's label (`native-x86_64`, `chrome-single`, ...).
pub fn record_corpus_with(corpus: &mut LockstepCorpus, target: &str, ticks: u32) -> super::CorpusTrace {
    crate::fpu::ensure_default_fp_env();
    let run = DetRun::new(CORPUS_SEED, ticks, TickRate::DEFAULT);
    let plant = corpus.plant;
    corpus.reset(&run);
    corpus.plant = plant;
    let mut rows = Vec::with_capacity(ticks as usize);
    for tick in 0..ticks {
        corpus.step(tick);
        rows.push(corpus.component_hashes());
    }
    super::CorpusTrace {
        target: target.to_owned(),
        arithmetic_hash: super::ArithmeticProfile::current().hash(),
        ticks: rows,
        coverage: corpus.coverage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_round_trips_the_whole_state() {
        let mut c = LockstepCorpus::new();
        for t in 0..50 {
            c.step(t);
        }
        let bytes = c.encode();
        let mut d = LockstepCorpus::new();
        assert!(d.decode(&bytes).is_some());
        assert_eq!(d.encode(), bytes);
        assert_eq!(d.component_hashes(), c.component_hashes());
    }

    #[test]
    fn subnormal_tests_use_the_bits() {
        assert!(is_subnormal_bits(f32::from_bits(1)));
        assert!(is_subnormal_bits(f32::from_bits(0x807f_ffff)));
        assert!(!is_subnormal_bits(0.0));
        assert!(!is_subnormal_bits(-0.0));
        assert!(!is_subnormal_bits(f32::MIN_POSITIVE));
        assert!(is_negative_zero(-0.0));
        assert!(!is_negative_zero(0.0));
    }

    #[test]
    fn signed_zero_component_hashes_reciprocal_of_negative_zero() {
        let mut c = LockstepCorpus::new();
        c.step(0);
        let mut h = StateHasher::with_log();
        c.hash_component(3, &mut h);
        let neg_inf_bits = u64::from(f32::NEG_INFINITY.to_bits());
        assert!(
            h.fields().iter().any(|f| f.bits == neg_inf_bits),
            "signed_zero must hash the -inf bits ({neg_inf_bits:#010x}) of 1.0 / -0.0; logged: {:?}",
            h.fields()
        );

        let before = c.component_hashes()[3];
        let mut snap = c.snapshot();
        let neg_inf_le = f32::NEG_INFINITY.to_bits().to_le_bytes();
        let pos_inf_le = f32::INFINITY.to_bits().to_le_bytes();
        let (chunks, _) = snap.as_chunks_mut::<4>();
        let mut flipped = 0usize;
        for chunk in chunks {
            if *chunk == neg_inf_le {
                *chunk = pos_inf_le;
                flipped += 1;
            }
        }
        assert!(
            flipped > 0,
            "snapshot must store the -inf bits of 1.0 / -0.0 so resync and hash see its sign"
        );
        let restored = LockstepCorpus::restore(&snap).expect("mutated snapshot restores");
        assert_ne!(
            restored.component_hashes()[3],
            before,
            "flipping 1.0 / -0.0 from -inf to +inf must change the signed_zero component hash"
        );
    }
}
