// SPDX-License-Identifier: MPL-2.0

//! The height grid's bilinear surface against a reference copy of the implementation it was moved from:
//! random mirrored grids in 0.1 m raw units, random query points on and off the map (negative ones too),
//! with and without a field, compared bit for bit (heights, slopes, the B-spline footprint slope and the
//! normal).

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::det_math::{DetMath, PortableTrig};
use regia_phys_core::field::{DisplacementField, DisplacementWave};
use regia_phys_core::geom::height::{GridConvention, GridFrame, HeightGrid, HeightInterp};
use rng::Rng;

/// The field's tick rate.
const TICK_HZ: u32 = 30;

/// The reference copy (`#[expect]`: it keeps std `min`, `max`, `clamp` and `sqrt`, whose bits the
/// engine's portable forms must match).
#[expect(
    clippy::disallowed_methods,
    reason = "the reference keeps its std float calls as written"
)]
mod source {
    use regia_phys_core::field::DisplacementField;

    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    pub struct TerrainFrame {
        pub min_x: f32,
        pub min_z: f32,
    }

    /// The stand-in for the reference's grid: what its height functions read.
    pub struct Ground<'a> {
        pub raw: Vec<u16>,
        pub width: usize,
        pub spacing: f32,
        pub max_x: usize,
        pub max_z: usize,
        pub frame: TerrainFrame,
        pub field: Option<&'a DisplacementField>,
    }

    impl Ground<'_> {
        fn sample(&self, x: usize, z: usize) -> f32 {
            f32::from(self.raw.get(z * self.width + x).copied().unwrap_or(0)) / 10.0
        }

        pub fn height(&self, x: f32, z: f32) -> f32 {
            let base = self.base_height(x, z);
            match &self.field {
                None => base,
                Some(q) => base + q.displacement(x, z),
            }
        }

        pub fn base_height(&self, x: f32, z: f32) -> f32 {
            let fx =
                (self.max_x as f32 - (x - self.frame.min_x) / self.spacing).clamp(0.0, self.max_x as f32);
            let fz = ((z - self.frame.min_z) / self.spacing).clamp(0.0, self.max_z as f32);
            let (ix, iz) = (fx as usize, fz as usize);
            let (tx, tz) = (fx - ix as f32, fz - iz as f32);
            let (ix1, iz1) = ((ix + 1).min(self.max_x), (iz + 1).min(self.max_z));
            let a = self.sample(ix, iz) * (1.0 - tx) + self.sample(ix1, iz) * tx;
            let b = self.sample(ix, iz1) * (1.0 - tx) + self.sample(ix1, iz1) * tx;
            a * (1.0 - tz) + b * tz
        }

        pub fn gradient(&self, x: f32, z: f32) -> (f32, f32) {
            let s = self.spacing;
            let gx = (self.height(x + s, z) - self.height(x - s, z)) / (2.0 * s);
            let gz = (self.height(x, z + s) - self.height(x, z - s)) / (2.0 * s);
            (gx, gz)
        }

        pub fn base_gradient(&self, x: f32, z: f32) -> (f32, f32) {
            let s = self.spacing;
            let gx = (self.base_height(x + s, z) - self.base_height(x - s, z)) / (2.0 * s);
            let gz = (self.base_height(x, z + s) - self.base_height(x, z - s)) / (2.0 * s);
            (gx, gz)
        }

        pub fn footprint_gradient(&self, x: f32, z: f32) -> (f32, f32) {
            let fx =
                (self.max_x as f32 - (x - self.frame.min_x) / self.spacing).clamp(0.0, self.max_x as f32);
            let fz = ((z - self.frame.min_z) / self.spacing).clamp(0.0, self.max_z as f32);
            let (ix, iz) = (fx as usize, fz as usize);
            let (tx, tz) = (fx - ix as f32, fz - iz as f32);
            let (weight_x, slope_x) = (bspline(tx), bspline_slope(tx));
            let (weight_z, slope_z) = (bspline(tz), bspline_slope(tz));
            let (mut dfx, mut dfz) = (0.0, 0.0);
            for j in 0..4 {
                let sz = (iz + j).saturating_sub(1).min(self.max_z);
                for i in 0..4 {
                    let sx = (ix + i).saturating_sub(1).min(self.max_x);
                    let h = self.sample(sx, sz);
                    dfx += slope_x[i] * weight_z[j] * h;
                    dfz += weight_x[i] * slope_z[j] * h;
                }
            }
            let (gx, gz) = (-dfx / self.spacing, dfz / self.spacing);
            match &self.field {
                None => (gx, gz),
                Some(q) => {
                    let [wx, wz] = q.gradient(x, z, self.spacing);
                    (gx + wx, gz + wz)
                }
            }
        }

        pub fn normal(gradient: (f32, f32)) -> [f32; 3] {
            let inv = 1.0 / (1.0 + gradient.0 * gradient.0 + gradient.1 * gradient.1).sqrt();
            [-gradient.0 * inv, inv, -gradient.1 * inv]
        }
    }

    fn bspline(t: f32) -> [f32; 4] {
        let u = 1.0 - t;
        let (t2, t3) = (t * t, t * t * t);
        [
            u * u * u / 6.0,
            (3.0 * t3 - 6.0 * t2 + 4.0) / 6.0,
            (-3.0 * t3 + 3.0 * t2 + 3.0 * t + 1.0) / 6.0,
            t3 / 6.0,
        ]
    }

    fn bspline_slope(t: f32) -> [f32; 4] {
        let u = 1.0 - t;
        [
            -0.5 * u * u,
            0.5 * (3.0 * t * t - 4.0 * t),
            0.5 * (-3.0 * t * t + 2.0 * t + 1.0),
            0.5 * t * t,
        ]
    }
}

/// Grids per run, queries per grid and field setting: 40 x 2 x 400 = 32 000 cases per function.
/// `base_height` and `base_gradient` are compared with the field off only, so they get 16 000.
const GRIDS: usize = 40;
/// Queries per grid and field setting.
const QUERIES: usize = 400;

/// A random mirrored grid: its raw samples, its stand-in and the engine grid.
fn random_grid(rng: &mut Rng) -> (Vec<u16>, usize, usize, f32, source::TerrainFrame) {
    let (w, d) = (rng.range(2usize..48), rng.range(2usize..48));
    let spacing = [5.0, 1.0, 2.5, 0.75, 8.0 + rng.f32() * 3.0][rng.range(0usize..5)];
    let frame = source::TerrainFrame {
        min_x: rng.f32() * 400.0 - 200.0,
        min_z: rng.f32() * 400.0 - 200.0,
    };
    let raw = (0..w * d).map(|_| (rng.next_u32() % 2600) as u16).collect();
    (raw, w, d, spacing, frame)
}

fn engine_grid(raw: &[u16], w: usize, d: usize, spacing: f32, frame: source::TerrainFrame) -> HeightGrid {
    let frame = GridFrame {
        origin: [frame.min_x, frame.min_z],
        spacing,
        mirror_x: true,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        convention: GridConvention::SpanN,
    };
    let interp = HeightInterp::Bilinear;
    let samples = raw.iter().map(|&r| f32::from(r) / 10.0).collect();
    HeightGrid::new(frame, interp, w, d, samples).expect("grid")
}

/// A query point: mostly on the map, some off it, some negative, a few on sample lines exactly.
fn point(rng: &mut Rng, w: usize, d: usize, spacing: f32, frame: source::TerrainFrame) -> (f32, f32) {
    let (wx, wz) = (w as f32 * spacing, d as f32 * spacing);
    match rng.range(0u32..8) {
        0 => (
            rng.f32() * 3.0 * wx - wx + frame.min_x,
            rng.f32() * 3.0 * wz - wz + frame.min_z,
        ),
        1 => (
            frame.min_x + spacing * rng.range(0u32..w as u32) as f32,
            frame.min_z + spacing * rng.range(0u32..d as u32) as f32,
        ),
        2 => (rng.f32() * 20.0 - 10.0, rng.f32() * 20.0 - 10.0),
        _ => (frame.min_x + rng.f32() * wx, frame.min_z + rng.f32() * wz),
    }
}

/// A field of a few waves over the grid.
fn random_field(rng: &mut Rng, frame: source::TerrainFrame) -> DisplacementField {
    let n = rng.range(1usize..4);
    let waves: Vec<DisplacementWave> = (0..n)
        .map(|_| {
            let mut w = DisplacementWave {
                max_height: 2.0 + rng.f32() * 6.0,
                ramp_up: 0.5 + rng.f32() * 3.0,
                ramp_down: 0.5 + rng.f32() * 3.0,
                half_width: 3.0 + rng.f32() * 9.0,
                start_fade: rng.f32() * 8.0,
                ..DisplacementWave::default()
            };
            w.centre = [frame.min_x + rng.f32() * 200.0, frame.min_z + rng.f32() * 200.0];
            w.start_tick = rng.range(0u64..250);
            w.radius = 10.0 + rng.f32() * 60.0;
            if rng.bool() {
                let a = rng.f32() * core::f32::consts::TAU;
                let (s, c) = PortableTrig.sin_cos(a);
                w.dir = Some([c, s]);
                w.speed = rng.f32() * 60.0;
                w.life = 1.0 + rng.f32() * 6.0;
            }
            w
        })
        .collect();
    DisplacementField::new(250, TICK_HZ, waves)
}

fn bits2(v: [f32; 2]) -> [u32; 2] {
    v.map(f32::to_bits)
}

#[test]
fn the_height_functions_match_the_reference_to_the_bit() {
    let mut rng = Rng::new(0x6865_6967_6874_0001);
    let mut cases = 0usize;
    for g in 0..GRIDS {
        let (raw, w, d, spacing, frame) = random_grid(&mut rng);
        let field = random_field(&mut rng, frame);
        {
            let grid = engine_grid(&raw, w, d, spacing, frame);
            for with_field in [false, true] {
                let field_on = with_field.then_some(&field);
                let src = source::Ground {
                    raw: raw.clone(),
                    width: w,
                    spacing,
                    max_x: w - 1,
                    max_z: d - 1,
                    frame,
                    field: field_on,
                };
                for q in 0..QUERIES {
                    let (x, z) = point(&mut rng, w, d, spacing, frame);
                    let at = format!("grid {g} field {with_field} query {q} at ({x}, {z})");
                    if !with_field {
                        assert_eq!(
                            grid.base_height(x, z).to_bits(),
                            src.base_height(x, z).to_bits(),
                            "base height, {at}"
                        );
                        let (gx, gz) = src.base_gradient(x, z);
                        assert_eq!(
                            bits2(grid.base_gradient(x, z)),
                            bits2([gx, gz]),
                            "base gradient, {at}"
                        );
                    }
                    assert_eq!(
                        grid.height_with(x, z, field_on).to_bits(),
                        src.height(x, z).to_bits(),
                        "height, {at}"
                    );
                    let (gx, gz) = src.gradient(x, z);
                    assert_eq!(
                        bits2(grid.gradient_with(x, z, field_on)),
                        bits2([gx, gz]),
                        "gradient, {at}"
                    );
                    let (fx, fz) = src.footprint_gradient(x, z);
                    assert_eq!(
                        bits2(grid.footprint_gradient_with(x, z, field_on)),
                        bits2([fx, fz]),
                        "footprint, {at}"
                    );
                    let n = regia_phys_core::geom::height::normal([gx, gz]);
                    assert_eq!(
                        n.map(f32::to_bits),
                        source::Ground::normal((gx, gz)).map(f32::to_bits),
                        "normal, {at}"
                    );
                    cases += 1;
                }
            }
        }
    }
    assert!(cases >= 10_000, "{cases} cases");
}
