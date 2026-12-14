// SPDX-License-Identifier: MPL-2.0
//! The geometry acoustics reads (ADR-11235): materials with per-band absorption and transmission,
//! the [`AcousticGeometry`] query trait, and [`AcousticPrimitives`], a small analytic scene (boxes,
//! spheres, a ground half-space) for tests, the listening demo and games that author their
//! occluders by hand.
//!
//! Bands: every per-frequency quantity is a [`Bands`] value at [`BAND_HZ`] (250 Hz, 1 kHz,
//! 4 kHz), the three octave bands that carry most of what a listener hears as "dull" versus
//! "bright".
//!
//! Transmission through a solid uses the field-incidence mass law (Beranek & Vér, *Noise and
//! Vibration Control Engineering*, ch. 9): `TL = 20 log10(m f) − 47` dB with the surface density
//! `m = ρ t` (kg/m²), clamped to `0..=MAX_TRANSMISSION_LOSS_DB`. Foliage is not a solid: it
//! attenuates by an excess dB per metre (ISO 9613-2:1996, Annex A, Table A.1).

use regia_core::math::Vec3;
use serde::{Deserialize, Serialize};

/// The band centres every [`Bands`] value is sampled at, Hz.
pub const BAND_HZ: [f32; 3] = [250.0, 1000.0, 4000.0];

/// One value per band of [`BAND_HZ`] (low, mid, high).
pub type Bands = [f32; 3];

/// A transmission loss never exceeds this (dB): flanking paths and the mixer's noise floor make
/// more meaningless.
pub const MAX_TRANSMISSION_LOSS_DB: f32 = 80.0;

/// What a surface or a solid is made of, as far as sound cares.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcousticMaterial {
    /// Dry rough stone (cliffs, boulders, cave walls).
    #[default]
    Rock,
    /// Wet, smooth stone (a cave with water, a creek bed): reflects more than dry rock.
    WetRock,
    /// Dry sand.
    Sand,
    /// Ice.
    Ice,
    /// Wood (planks, trunks, cabins).
    Wood,
    /// Leaves and branches (tree crowns, bushes): scatters and absorbs, transmits by excess
    /// attenuation per metre.
    Foliage,
    /// Concrete.
    Concrete,
    /// Steel sheet and plate.
    Metal,
    /// Window glass.
    Glass,
    /// Open water surface.
    Water,
    /// Fresh snow.
    Snow,
    /// Soil with grass.
    Earth,
}

impl AcousticMaterial {
    /// Every material, in declaration order.
    pub const ALL: [Self; 12] = [
        Self::Rock,
        Self::WetRock,
        Self::Sand,
        Self::Ice,
        Self::Wood,
        Self::Foliage,
        Self::Concrete,
        Self::Metal,
        Self::Glass,
        Self::Water,
        Self::Snow,
        Self::Earth,
    ];

    /// The snake_case name (agent protocol, editor).
    pub fn name(self) -> &'static str {
        match self {
            Self::Rock => "rock",
            Self::WetRock => "wet_rock",
            Self::Sand => "sand",
            Self::Ice => "ice",
            Self::Wood => "wood",
            Self::Foliage => "foliage",
            Self::Concrete => "concrete",
            Self::Metal => "metal",
            Self::Glass => "glass",
            Self::Water => "water",
            Self::Snow => "snow",
            Self::Earth => "earth",
        }
    }

    /// The material named `name` ([`AcousticMaterial::name`]).
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == name)
    }

    /// Random-incidence absorption coefficient per band (energy fraction a reflection loses).
    /// Typical published values for each surface class (Kuttruff, *Room Acoustics*, 5th ed.,
    /// table of absorption coefficients; Everest, *Master Handbook of Acoustics*, appendix).
    pub fn absorption(self) -> Bands {
        match self {
            Self::Rock => [0.02, 0.03, 0.05],
            Self::WetRock => [0.01, 0.02, 0.02],
            Self::Sand => [0.30, 0.50, 0.60],
            Self::Ice => [0.01, 0.01, 0.02],
            Self::Wood => [0.15, 0.10, 0.07],
            Self::Foliage => [0.20, 0.40, 0.60],
            Self::Concrete => [0.01, 0.02, 0.02],
            Self::Metal => [0.03, 0.04, 0.05],
            Self::Glass => [0.25, 0.12, 0.04],
            Self::Water => [0.01, 0.01, 0.02],
            Self::Snow => [0.40, 0.60, 0.80],
            Self::Earth => [0.15, 0.30, 0.50],
        }
    }

    /// Density in kg/m³ for the mass law; `None` for foliage (not a solid).
    pub fn density(self) -> Option<f32> {
        match self {
            Self::Rock | Self::WetRock => Some(2600.0),
            Self::Sand => Some(1600.0),
            Self::Ice => Some(917.0),
            Self::Wood => Some(600.0),
            Self::Foliage => None,
            Self::Concrete => Some(2400.0),
            Self::Metal => Some(7800.0),
            Self::Glass => Some(2500.0),
            Self::Water => Some(1000.0),
            Self::Snow => Some(300.0),
            Self::Earth => Some(1500.0),
        }
    }

    /// Transmission loss through `thickness_m` of this material per band, dB (positive = loss).
    /// Solids follow the mass law, foliage the ISO 9613-2 excess attenuation. Non-finite or
    /// non-positive thickness transmits fully (0 dB).
    pub fn transmission_loss_db(self, thickness_m: f32) -> Bands {
        if !thickness_m.is_finite() || thickness_m <= 0.0 {
            return [0.0; 3];
        }
        match self.density() {
            Some(rho) => {
                let m = rho * thickness_m;
                BAND_HZ.map(|f| (20.0 * (m * f).log10() - 47.0).clamp(0.0, MAX_TRANSMISSION_LOSS_DB))
            }
            None => {
                // ISO 9613-2 Table A.1 per-metre foliage attenuation at 250 Hz, 1 kHz, 4 kHz.
                const PER_M: Bands = [0.04, 0.06, 0.09];
                PER_M.map(|db| (db * thickness_m).min(MAX_TRANSMISSION_LOSS_DB))
            }
        }
    }
}

/// The first surface a ray meets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AcousticHit {
    /// Distance from the ray origin, metres.
    pub distance: f32,
    /// Unit surface normal facing the ray origin.
    pub normal: Vec3,
    /// The surface material.
    pub material: AcousticMaterial,
}

/// One solid a segment passes through.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crossing {
    /// The solid's material.
    pub material: AcousticMaterial,
    /// Length of the segment inside the solid, metres.
    pub thickness_m: f32,
    /// Distance along the segment where it enters the solid, metres.
    pub entry_m: f32,
}

/// The geometry acoustics queries. Implementations must be pure functions of their state: the
/// same query answers the same, so offline renders and tests are reproducible.
pub trait AcousticGeometry: Send + Sync {
    /// The first surface along the ray from `origin` in the unit direction `dir`, within `max_m`.
    fn raycast(&self, origin: Vec3, dir: Vec3, max_m: f32) -> Option<AcousticHit>;

    /// Appends every solid the segment `from`..`to` crosses to `out` (sorted by entry). The
    /// default marches with [`AcousticGeometry::raycast`] in and out of solids, which assumes
    /// closed solids; analytic scenes answer exactly.
    fn segment(&self, from: Vec3, to: Vec3, out: &mut Vec<Crossing>) {
        let delta = to - from;
        let length = delta.length();
        if !(length.is_finite() && length > 1e-4) {
            return;
        }
        let dir = delta / length;
        let mut t = 0.0;
        // At most 16 solids: a segment through a whole forest still terminates.
        for _ in 0..16 {
            let Some(enter) = self.raycast(from + dir * t, dir, length - t) else {
                return;
            };
            let entry = t + enter.distance;
            // Leave: cast back from the far end toward the entry point.
            let back = self.raycast(to, -dir, length - entry);
            let exit = back.map_or(length, |b| length - b.distance).max(entry);
            out.push(Crossing {
                material: enter.material,
                thickness_m: exit - entry,
                entry_m: entry,
            });
            t = exit + 1e-3;
            if t >= length {
                return;
            }
        }
    }
}

/// The shape of one [`AcousticPrimitive`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PrimitiveShape {
    /// An axis-aligned box.
    Box {
        /// Centre, world space.
        center: [f32; 3],
        /// Half size along x, y, z, metres.
        half_extents: [f32; 3],
    },
    /// A sphere (a boulder).
    Sphere {
        /// Centre, world space.
        center: [f32; 3],
        /// Radius, metres.
        radius: f32,
    },
    /// The ground: solid below the level `height`, infinitely thick for transmission purposes
    /// (a segment under it is capped at [`MAX_TRANSMISSION_LOSS_DB`] by the material anyway).
    Ground {
        /// The ground level (world y), metres.
        height: f32,
    },
}

/// One solid of an [`AcousticPrimitives`] scene.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcousticPrimitive {
    /// Its shape.
    pub shape: PrimitiveShape,
    /// What it is made of.
    pub material: AcousticMaterial,
}

/// An analytic scene of boxes, spheres and a ground half-space.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AcousticPrimitives {
    /// The solids.
    pub primitives: Vec<AcousticPrimitive>,
}

/// Which face of a box a cave or tunnel leaves open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenFace {
    /// The face toward −x.
    NegX,
    /// The face toward +x.
    PosX,
    /// The face toward −z.
    NegZ,
    /// The face toward +z.
    PosZ,
}

fn v(a: [f32; 3]) -> Vec3 {
    Vec3::from_array(a)
}

/// Entry and exit distances of the ray `o + t d` through an axis-aligned box, if it meets it.
fn ray_box(o: Vec3, d: Vec3, center: Vec3, half: Vec3) -> Option<(f32, f32, Vec3)> {
    let min = center - half;
    let max = center + half;
    let mut t0 = f32::NEG_INFINITY;
    let mut t1 = f32::INFINITY;
    let mut normal = Vec3::ZERO;
    for axis in 0..3 {
        let (oa, da, lo, hi) = (o[axis], d[axis], min[axis], max[axis]);
        if da.abs() < 1e-12 {
            if oa < lo || oa > hi {
                return None;
            }
            continue;
        }
        let inv = 1.0 / da;
        let (mut a, mut b) = ((lo - oa) * inv, (hi - oa) * inv);
        let mut n = Vec3::ZERO;
        n[axis] = -da.signum();
        if a > b {
            std::mem::swap(&mut a, &mut b);
        }
        if a > t0 {
            t0 = a;
            normal = n;
        }
        t1 = t1.min(b);
        if t0 > t1 {
            return None;
        }
    }
    Some((t0, t1, normal))
}

/// Entry and exit distances of the ray through a sphere.
fn ray_sphere(o: Vec3, d: Vec3, center: Vec3, radius: f32) -> Option<(f32, f32)> {
    let oc = o - center;
    let b = oc.dot(d);
    let c = oc.length_squared() - radius * radius;
    let disc = b * b - c;
    if disc < 0.0 || radius <= 0.0 {
        return None;
    }
    let s = disc.sqrt();
    Some((-b - s, -b + s))
}

impl AcousticPrimitives {
    /// An empty scene.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a ground half-space at `height`.
    #[must_use]
    pub fn with_ground(mut self, height: f32, material: AcousticMaterial) -> Self {
        self.primitives.push(AcousticPrimitive {
            shape: PrimitiveShape::Ground { height },
            material,
        });
        self
    }

    /// Adds a sphere (a boulder).
    #[must_use]
    pub fn with_sphere(mut self, center: Vec3, radius: f32, material: AcousticMaterial) -> Self {
        self.primitives.push(AcousticPrimitive {
            shape: PrimitiveShape::Sphere {
                center: center.to_array(),
                radius,
            },
            material,
        });
        self
    }

    /// Adds an axis-aligned box.
    #[must_use]
    pub fn with_box(mut self, center: Vec3, half_extents: Vec3, material: AcousticMaterial) -> Self {
        self.primitives.push(AcousticPrimitive {
            shape: PrimitiveShape::Box {
                center: center.to_array(),
                half_extents: half_extents.to_array(),
            },
            material,
        });
        self
    }

    /// Adds a cave: the hollow box of inner half size `half_extents` around `center` with walls,
    /// floor and roof `wall_m` thick, the face `open` left open (the mouth). A tunnel is two
    /// caves end to end, or one with [`AcousticPrimitives::with_tunnel`].
    #[must_use]
    pub fn with_cave(
        self,
        center: Vec3,
        half_extents: Vec3,
        wall_m: f32,
        material: AcousticMaterial,
        open: OpenFace,
    ) -> Self {
        self.with_hollow(center, half_extents, wall_m, material, &[open])
    }

    /// Adds a tunnel along x (both x faces open) or z (both z faces open).
    #[must_use]
    pub fn with_tunnel(
        self,
        center: Vec3,
        half_extents: Vec3,
        wall_m: f32,
        material: AcousticMaterial,
        along_x: bool,
    ) -> Self {
        let open = if along_x {
            [OpenFace::NegX, OpenFace::PosX]
        } else {
            [OpenFace::NegZ, OpenFace::PosZ]
        };
        self.with_hollow(center, half_extents, wall_m, material, &open)
    }

    fn with_hollow(
        mut self,
        c: Vec3,
        h: Vec3,
        w: f32,
        material: AcousticMaterial,
        open: &[OpenFace],
    ) -> Self {
        let w = w.max(0.01);
        let outer = h + Vec3::splat(w);
        // Floor and roof span the full outer footprint.
        for sign in [-1.0f32, 1.0] {
            self = self.with_box(
                c + Vec3::Y * sign * (h.y + w * 0.5),
                Vec3::new(outer.x, w * 0.5, outer.z),
                material,
            );
        }
        let faces = [
            (OpenFace::NegX, Vec3::NEG_X),
            (OpenFace::PosX, Vec3::X),
            (OpenFace::NegZ, Vec3::NEG_Z),
            (OpenFace::PosZ, Vec3::Z),
        ];
        for (face, n) in faces {
            if open.contains(&face) {
                continue;
            }
            let (center, half) = if n.x != 0.0 {
                (c + n * (h.x + w * 0.5), Vec3::new(w * 0.5, h.y, outer.z))
            } else {
                (c + n * (h.z + w * 0.5), Vec3::new(h.x, h.y, w * 0.5))
            };
            self = self.with_box(center, half, material);
        }
        self
    }

    /// Entry/exit of the ray through primitive `p` (entry may be negative when the origin is
    /// inside), with the entry normal.
    fn interval(p: &AcousticPrimitive, o: Vec3, d: Vec3) -> Option<(f32, f32, Vec3)> {
        match p.shape {
            PrimitiveShape::Box { center, half_extents } => ray_box(o, d, v(center), v(half_extents)),
            PrimitiveShape::Sphere { center, radius } => {
                let (a, b) = ray_sphere(o, d, v(center), radius)?;
                let n = (o + d * a - v(center)).normalize_or_zero();
                Some((a, b, n))
            }
            PrimitiveShape::Ground { height } => {
                let below = o.y < height;
                if d.y.abs() < 1e-12 {
                    return below.then_some((f32::NEG_INFINITY, f32::INFINITY, Vec3::Y));
                }
                let t = (height - o.y) / d.y;
                if d.y < 0.0 {
                    // Going down: solid from t on.
                    Some((t, f32::INFINITY, Vec3::Y))
                } else {
                    // Going up: solid until t.
                    Some((f32::NEG_INFINITY, t, Vec3::NEG_Y))
                }
            }
        }
    }
}

impl AcousticGeometry for AcousticPrimitives {
    fn raycast(&self, origin: Vec3, dir: Vec3, max_m: f32) -> Option<AcousticHit> {
        let mut best: Option<AcousticHit> = None;
        for p in &self.primitives {
            let Some((t0, _t1, normal)) = Self::interval(p, origin, dir) else {
                continue;
            };
            // Origin inside a solid: no surface to hit from inside (the probe starts in air).
            if t0 < 1e-4 || t0 > max_m {
                continue;
            }
            if best.is_none_or(|b| t0 < b.distance) {
                best = Some(AcousticHit {
                    distance: t0,
                    normal,
                    material: p.material,
                });
            }
        }
        best
    }

    fn segment(&self, from: Vec3, to: Vec3, out: &mut Vec<Crossing>) {
        let delta = to - from;
        let length = delta.length();
        if !(length.is_finite() && length > 1e-4) {
            return;
        }
        let dir = delta / length;
        let start = out.len();
        for p in &self.primitives {
            let Some((t0, t1, _)) = Self::interval(p, from, dir) else {
                continue;
            };
            let a = t0.max(0.0);
            let b = t1.min(length);
            // Ignore grazing contacts and the endpoints sitting on a surface.
            if b - a > 1e-3 {
                out.push(Crossing {
                    material: p.material,
                    thickness_m: b - a,
                    entry_m: a,
                });
            }
        }
        out[start..].sort_by(|a, b| a.entry_m.total_cmp(&b.entry_m));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mass_law_rises_six_db_per_octave_and_per_doubling() {
        let one = AcousticMaterial::Wood.transmission_loss_db(0.02);
        let two = AcousticMaterial::Wood.transmission_loss_db(0.04);
        // Two octaves between bands: +12 dB each.
        assert!((one[1] - one[0] - 12.04).abs() < 0.05, "{one:?}");
        assert!((two[1] - one[1] - 6.02).abs() < 0.05);
        // A metre of rock is capped; wood leaks the lows far more than rock.
        // A metre of rock: 69 dB at 250 Hz by the mass law, the cap above.
        let rock = AcousticMaterial::Rock.transmission_loss_db(1.0);
        assert!((rock[0] - 69.26).abs() < 0.05, "{rock:?}");
        assert_eq!(rock[1..], [MAX_TRANSMISSION_LOSS_DB; 2]);
        assert!(one[0] < 30.0);
        // Foliage: a few dB through a 20 m tree line, highs first.
        let crown = AcousticMaterial::Foliage.transmission_loss_db(20.0);
        assert!(
            crown[0] < crown[1] && crown[1] < crown[2] && crown[2] < 2.0,
            "{crown:?}"
        );
        assert_eq!(AcousticMaterial::Rock.transmission_loss_db(f32::NAN), [0.0; 3]);
    }

    #[test]
    fn names_round_trip() {
        for m in AcousticMaterial::ALL {
            assert_eq!(AcousticMaterial::from_name(m.name()), Some(m));
        }
        assert_eq!(AcousticMaterial::from_name("lava"), None);
    }

    #[test]
    fn segment_through_a_boulder_measures_its_chord() {
        let scene = AcousticPrimitives::new().with_sphere(Vec3::ZERO, 1.5, AcousticMaterial::Rock);
        let mut out = Vec::new();
        scene.segment(Vec3::new(-5.0, 0.0, 0.0), Vec3::new(5.0, 0.0, 0.0), &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0].thickness_m - 3.0).abs() < 1e-4 && (out[0].entry_m - 3.5).abs() < 1e-4);
        out.clear();
        scene.segment(Vec3::new(-5.0, 2.0, 0.0), Vec3::new(5.0, 2.0, 0.0), &mut out);
        assert!(out.is_empty(), "passes over the top");
        // The marching default agrees with the exact answer on a closed solid.
        struct Marching(AcousticPrimitives);
        impl AcousticGeometry for Marching {
            fn raycast(&self, o: Vec3, d: Vec3, m: f32) -> Option<AcousticHit> {
                self.0.raycast(o, d, m)
            }
        }
        let marching = Marching(scene);
        marching.segment(Vec3::new(-5.0, 0.0, 0.0), Vec3::new(5.0, 0.0, 0.0), &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0].thickness_m - 3.0).abs() < 1e-3);
    }

    #[test]
    fn rays_hit_cave_walls_from_inside_and_escape_by_the_mouth() {
        let scene = AcousticPrimitives::new().with_cave(
            Vec3::new(0.0, 2.0, 0.0),
            Vec3::new(3.0, 2.0, 10.0),
            1.0,
            AcousticMaterial::WetRock,
            OpenFace::PosZ,
        );
        let inside = Vec3::new(0.0, 1.5, 0.0);
        let wall = scene.raycast(inside, Vec3::X, 100.0).expect("side wall");
        assert!((wall.distance - 3.0).abs() < 1e-4 && wall.normal == Vec3::NEG_X);
        assert_eq!(wall.material, AcousticMaterial::WetRock);
        let roof = scene.raycast(inside, Vec3::Y, 100.0).expect("roof");
        assert!((roof.distance - 2.5).abs() < 1e-4);
        assert!(
            scene.raycast(inside, Vec3::Z, 100.0).is_none(),
            "out through the mouth"
        );
        assert!(
            scene.raycast(inside, Vec3::NEG_Z, 100.0).is_some(),
            "the back wall"
        );
    }

    #[test]
    fn ground_blocks_downward_rays_and_buried_segments() {
        let scene = AcousticPrimitives::new().with_ground(0.0, AcousticMaterial::Earth);
        let hit = scene
            .raycast(Vec3::new(0.0, 2.0, 0.0), Vec3::NEG_Y, 10.0)
            .expect("ground");
        assert!((hit.distance - 2.0).abs() < 1e-5 && hit.normal == Vec3::Y);
        assert!(scene.raycast(Vec3::new(0.0, 2.0, 0.0), Vec3::Y, 10.0).is_none());
        let mut out = Vec::new();
        scene.segment(Vec3::new(0.0, 1.0, 0.0), Vec3::new(10.0, 1.0, 0.0), &mut out);
        assert!(out.is_empty());
        scene.segment(Vec3::new(0.0, 1.0, 0.0), Vec3::new(10.0, -1.0, 0.0), &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0].entry_m - 10.0f32.hypot(2.0) * 0.5).abs() < 1e-3);
    }
}
