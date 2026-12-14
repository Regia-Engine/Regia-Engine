// SPDX-License-Identifier: MPL-2.0

//! The displacement field against a reference copy of the implementation it was moved from: random
//! rings and bell fronts, random ticks (whole and between ticks) and points, the indexed sum, the rise
//! rate and the gradient, compared bit for bit.

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::field::{DisplacementField, DisplacementWave, FrontCut, WaveProfile};
use rng::Rng;

/// The field's tick rate.
const TICK_HZ: u32 = 30;
/// The rings' crest half width, metres.
const HALF_WIDTH: f32 = 7.0;
/// The fronts' start fade, metres.
const START_FADE: f32 = 6.0;

/// The reference copy (`#[expect]`: it keeps std `min`, `max`, `clamp`, `abs` and `sqrt`, whose bits the
/// engine's portable forms must match).
#[expect(
    clippy::disallowed_methods,
    reason = "the reference keeps its std float calls as written"
)]
mod source {
    use super::{HALF_WIDTH, START_FADE, TICK_HZ};

    const WAVE_HALF_WIDTH: f32 = HALF_WIDTH;
    const FRONT_START_FADE: f32 = START_FADE;
    const DT: f32 = 1.0 / TICK_HZ as f32;

    fn positive(v: f32) -> bool {
        v > 0.0
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct RingKeys {
        pub radius: f32,
        pub height: f32,
        pub start_offset: f32,
        pub ramp_up: f32,
        pub ramp_down: f32,
    }

    impl RingKeys {
        pub fn duration(&self) -> f32 {
            self.ramp_up + self.ramp_down
        }

        pub fn front(&self, age: f32) -> f32 {
            let life = self.duration();
            if !positive(life) {
                return self.radius;
            }
            let k = (age / life).clamp(0.0, 1.0);
            self.start_offset + (self.radius - self.start_offset) * k
        }

        pub fn amplitude(&self, age: f32) -> f32 {
            if !positive(age) || !positive(self.height) {
                return 0.0;
            }
            if age < self.ramp_up {
                return self.height * age / self.ramp_up;
            }
            let down = age - self.ramp_up;
            if down < self.ramp_down {
                self.height * (self.ramp_down - down) / self.ramp_down
            } else {
                0.0
            }
        }

        pub fn reach(&self) -> f32 {
            self.radius + WAVE_HALF_WIDTH
        }

        pub fn displacement(&self, d: f32, age: f32) -> f32 {
            let a = self.amplitude(age);
            if a <= 0.0 {
                return 0.0;
            }
            a * bell((d - self.front(age)) / WAVE_HALF_WIDTH)
        }
    }

    fn bell(u: f32) -> f32 {
        if u.is_nan() || u.abs() >= 1.0 {
            return 0.0;
        }
        let s = 1.0 - u * u;
        s * s
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct WaveFront {
        pub dir_x: f32,
        pub dir_z: f32,
        pub speed: f32,
        pub life: f32,
    }

    impl WaveFront {
        pub fn amplitude(&self, def: &RingKeys, age: f32) -> f32 {
            if !positive(def.height) {
                return 0.0;
            }
            def.height * self.strength(def, age)
        }

        pub fn strength(&self, def: &RingKeys, age: f32) -> f32 {
            if !positive(age) || !positive(self.life - age) {
                return 0.0;
            }
            let rise = |t: f32| {
                if positive(def.ramp_up) {
                    (t / def.ramp_up).min(1.0)
                } else {
                    1.0
                }
            };
            let turn = self.life - def.ramp_down;
            let strength = if age <= turn || turn.is_nan() {
                rise(age)
            } else if positive(def.ramp_down) {
                rise(turn.max(0.0)) - (age - turn.max(0.0)) / def.ramp_down
            } else {
                0.0
            };
            if strength.is_nan() {
                0.0
            } else {
                strength.clamp(0.0, 1.0)
            }
        }

        pub fn displacement(&self, def: &RingKeys, rx: f32, rz: f32, age: f32) -> f32 {
            let a = self.amplitude(def, age);
            if a <= 0.0 || !positive(def.radius) {
                return 0.0;
            }
            let along = rx * self.dir_x + rz * self.dir_z;
            if along.is_nan() || along <= 0.0 {
                return 0.0;
            }
            let across = rz * self.dir_x - rx * self.dir_z;
            let ahead = along - self.speed * age;
            let d2 = ahead * ahead + across * across;
            if d2.is_nan() || d2 >= def.radius * def.radius {
                return 0.0;
            }
            a * bell(d2.sqrt() / def.radius) * start_fade(along)
        }
    }

    fn start_fade(along: f32) -> f32 {
        let t = (along / FRONT_START_FADE).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Wave {
        pub x: f32,
        pub z: f32,
        pub start: u64,
        pub def: RingKeys,
        pub front: Option<WaveFront>,
    }

    impl Wave {
        pub fn age(&self, tick: u64) -> f32 {
            let ticks = tick as i64 - self.start as i64;
            ticks as f32 * DT
        }

        pub fn age_at(&self, t: f64) -> f32 {
            ((t - self.start as f64) as f32) * DT
        }

        pub fn displacement(&self, x: f32, z: f32, tick: u64) -> f32 {
            self.displacement_at_age(x, z, self.age(tick))
        }

        pub fn displacement_at_age(&self, x: f32, z: f32, age: f32) -> f32 {
            let (dx, dz) = (x - self.x, z - self.z);
            if let Some(f) = &self.front {
                return f.displacement(&self.def, dx, dz, age);
            }
            let d2 = dx * dx + dz * dz;
            let reach = self.def.reach();
            if d2.is_nan() || d2 >= reach * reach {
                return 0.0;
            }
            self.def.displacement(d2.sqrt(), age)
        }
    }

    /// The reference's field without its index: the full sum it is defined by.
    pub struct Field<'a> {
        pub tick: u64,
        pub waves: &'a [Wave],
    }

    impl Field<'_> {
        pub fn displacement(&self, x: f32, z: f32) -> f32 {
            self.displacement_of_all(x, z, self.tick)
        }

        fn displacement_of_all(&self, x: f32, z: f32, tick: u64) -> f32 {
            let mut h = 0.0f32;
            for w in self.waves.iter() {
                h += w.displacement(x, z, tick);
            }
            h
        }

        pub fn rise_rate(&self, x: f32, z: f32) -> f32 {
            let before = self.tick.saturating_sub(1);
            (self.displacement_of_all(x, z, self.tick) - self.displacement_of_all(x, z, before)) / DT
        }

        pub fn gradient(&self, x: f32, z: f32, step: f32) -> (f32, f32) {
            let gx = (self.displacement(x + step, z) - self.displacement(x - step, z)) / (2.0 * step);
            let gz = (self.displacement(x, z + step) - self.displacement(x, z - step)) / (2.0 * step);
            (gx, gz)
        }
    }
}

/// Fields per run and queries per field: 60 x 400 = 24 000 cases per function.
const FIELDS: usize = 60;
/// Queries per field.
const QUERIES: usize = 400;

/// A ramp or life key: mostly ordinary, sometimes 0, `-0.0`, or tiny.
fn time_key(rng: &mut Rng, max: f32) -> f32 {
    match rng.range(0u32..12) {
        0 => 0.0,
        1 => -0.0,
        2 => 1.0 / 60.0,
        _ => rng.f32() * max,
    }
}

/// A random reference wave starting near `tick`.
fn random_wave(rng: &mut Rng, tick: u64) -> source::Wave {
    let radius = match rng.range(0u32..10) {
        0 => 0.0,
        _ => 1.0 + rng.f32() * 90.0,
    };
    let def = source::RingKeys {
        radius,
        height: if rng.range(0u32..12) == 0 {
            0.0
        } else {
            rng.f32() * 14.0
        },
        start_offset: if rng.bool() { 0.0 } else { rng.f32() * radius },
        ramp_up: time_key(rng, 6.0),
        ramp_down: time_key(rng, 4.0),
    };
    let front = rng.bool().then(|| {
        let (s, c) = PortableTrig.sin_cos(rng.f32() * core::f32::consts::TAU);
        source::WaveFront {
            dir_x: c,
            dir_z: s,
            speed: rng.f32() * 80.0,
            life: time_key(rng, 9.0),
        }
    });
    source::Wave {
        x: rng.f32() * 600.0 - 300.0,
        z: rng.f32() * 600.0 - 300.0,
        start: tick
            .saturating_sub(rng.range(0u64..600))
            .saturating_add(rng.range(0u64..3)),
        def,
        front,
    }
}

/// The engine's wave for a reference wave: the bell profile, the reference's half width and fade.
fn engine_wave(w: &source::Wave) -> DisplacementWave {
    let f = w.front;
    DisplacementWave {
        centre: [w.x, w.z],
        start_tick: w.start,
        dir: f.map(|f| [f.dir_x, f.dir_z]),
        speed: f.map_or(0.0, |f| f.speed),
        radius: w.def.radius,
        max_height: w.def.height,
        ramp_up: w.def.ramp_up,
        ramp_down: w.def.ramp_down,
        start_offset: w.def.start_offset,
        life: f.map_or(0.0, |f| f.life),
        half_width: HALF_WIDTH,
        start_fade: START_FADE,
        profile: WaveProfile::Bell,
        front_cut: FrontCut::Cut,
    }
}

/// A query point: mostly within 120 m of a wave's centre, some anywhere, some on a centre.
fn point(rng: &mut Rng, waves: &[source::Wave]) -> (f32, f32) {
    let w = waves[rng.range(0usize..waves.len())];
    match rng.range(0u32..10) {
        0 => (rng.f32() * 1000.0 - 500.0, rng.f32() * 1000.0 - 500.0),
        1 => (w.x, w.z),
        _ => (w.x + rng.f32() * 240.0 - 120.0, w.z + rng.f32() * 240.0 - 120.0),
    }
}

#[test]
fn the_field_matches_the_reference_to_the_bit() {
    let mut rng = Rng::new(0x6669_656c_6400_0001);
    let mut cases = 0usize;
    {
        for f in 0..FIELDS {
            let tick = rng.range(0u64..900);
            // A few fields large enough that the index cells hold many waves.
            let n = if f % 5 == 0 {
                rng.range(30usize..60)
            } else {
                rng.range(1usize..12)
            };
            let src_waves: Vec<source::Wave> = (0..n).map(|_| random_wave(&mut rng, tick)).collect();
            let src = source::Field {
                tick,
                waves: &src_waves,
            };
            let engine: Vec<DisplacementWave> = src_waves.iter().map(engine_wave).collect();
            let field = DisplacementField::new(tick, TICK_HZ, engine.clone());
            let dt = field.dt();
            for q in 0..QUERIES {
                let (x, z) = point(&mut rng, &src_waves);
                let at = format!("field {f} ({n} waves, tick {tick}) query {q} at ({x}, {z})");
                assert_eq!(
                    field.displacement(x, z).to_bits(),
                    src.displacement(x, z).to_bits(),
                    "displacement, {at}"
                );
                assert_eq!(
                    field.rise_rate(x, z).to_bits(),
                    src.rise_rate(x, z).to_bits(),
                    "rise rate, {at}"
                );
                let step = [5.0, 1.0, 0.25][q % 3];
                let (gx, gz) = src.gradient(x, z, step);
                assert_eq!(
                    field.gradient(x, z, step).map(f32::to_bits),
                    [gx.to_bits(), gz.to_bits()],
                    "gradient, {at}"
                );
                // One wave at a time, at a whole tick and at a time between ticks.
                let k = q % n;
                let (sw, pw) = (&src_waves[k], &engine[k]);
                assert_eq!(pw.age(tick, dt).to_bits(), sw.age(tick).to_bits(), "age, {at}");
                let t = tick as f64 + f64::from(rng.f32()) - 0.5;
                let (pa, sa) = (pw.age_at(t, dt), sw.age_at(t));
                assert_eq!(pa.to_bits(), sa.to_bits(), "age between ticks, {at}");
                assert_eq!(
                    pw.displacement_at_age(x, z, pa).to_bits(),
                    sw.displacement_at_age(x, z, sa).to_bits(),
                    "wave {k} between ticks, {at}"
                );
                cases += 1;
            }
        }
    }
    assert!(cases >= 10_000, "{cases} cases");
}
