// SPDX-License-Identifier: MPL-2.0
//! The seeded 3D wind field and its CPU mirror (spec 141 § 5, ADR-11450).
//!
//! The field is a pure function of the world seed, the weather state (the mean wind, the
//! gustiness and the replicated list of [`GustFront`]s), the [`WindSource`] list and the
//! simulation tick. [`WindField::sample`] evaluates it on the CPU in `f32` with a fixed
//! evaluation order and no fused multiply-add; `regia_render::foliage_dynamics` fills the
//! camera wind volumes on the GPU from the same per-tick constants ([`WindFrame::pack`]), so the
//! two agree to rounding.
//!
//! Layers (spec 141 § 5.1), summed in this order at a point `p` and tick `t`:
//!
//! 1. **Mean**: [`WindField::mean_m_per_s`], the 10 m reference wind (copied from
//!    [`SceneWind::mean_m_per_s`] every tick by [`advance_wind_field`]).
//! 2. **Boundary-layer profile**: the log law `ln(z/z₀) / ln(10/z₀)` above the canopy with the
//!    roughness length `z₀` from a coarse [`RoughnessMap`] (a constant default where it has no
//!    cell), and the exponential canopy profile `e^(a (z/h − 1))` below a canopy of height `h`.
//! 3. **Sheltering** ([`WindShelter`], ADR-11116): the terrain, world-geometry and canopy
//!    obstruction table per coarse cell and wind sector (windbreak lee, wake turbulence, hill
//!    speed-up), and the canopy height and density map the canopy profile reads.
//! 4. **Turbulence**: three octaves of divergence-free noise, the curl of a hashed value-noise
//!    vector potential, with octave weights from the Kaimal spectrum at the reference height,
//!    advected with the mean wind (frozen turbulence) and evolving slowly (a time axis at one
//!    tenth of the advection rate, blended between two lattices).
//! 5. **Gust fronts**: discrete traveling events ([`GustFront`]).
//! 6. **Local sources**: [`WindSource`] components and the sources offered through
//!    [`WindAutoSources`] (the automatic wakes of moving bodies), at most
//!    [`WindField::max_sources`] of them per tick by priority; the rest are dropped and counted.
//!
//! [`SceneWindMode::Off`] makes the field zero everywhere, sources included. A calm mean with
//! sources still blows where the sources are.
//!
//! Provenance: the log law and canopy profile (Raupach and Thom 1981), the Kaimal spectrum
//! (Kaimal et al. 1972), frozen turbulence (Taylor 1938), curl noise (Bridson et al. 2007), the
//! Friedlander blast pulse and Kinney–Graham scaled distance (Kinney and Graham 1985), rotor
//! momentum theory (Leishman 2006), the Rankine vortex (textbook), and the integer hash
//! `lowbias32` (C. Wellons, public domain). The formulation and the code are original
//! (`docs/provenance.md`).

use regia_app::prelude::*;
use regia_core::blast_front::{ARRIVAL_SLACK_S, BlastFront};
use regia_core::math::{Affine3A, Vec3, det_cbrt, det_exp};

use crate::transform::{GlobalTransform, Transform};
use crate::weather::{SceneWind, SceneWindMode};

/// The height of the reference (mean) wind above the ground, meters.
pub const WIND_REFERENCE_HEIGHT_M: f32 = 10.0;
/// Gust fronts in flight at most (spec 141 § 5.4).
pub const WIND_GUSTS_MAX: usize = 8;
/// Sources a tick evaluates by default (the desktop tier); lower tiers set less.
pub const WIND_SOURCES_DEFAULT_LIMIT: u32 = 16;
/// Sources a tick can evaluate at most (the GPU parameter block's capacity).
pub const WIND_SOURCES_HARD_LIMIT: u32 = 64;
/// Air density the rotor downwash uses, kg/m³ (International Standard Atmosphere, sea level).
pub const WIND_AIR_DENSITY: f32 = 1.225;
/// The roughness length where the [`RoughnessMap`] has no cell, meters (grass).
pub const WIND_DEFAULT_ROUGHNESS_M: f32 = 0.03;
/// The seed a field starts with when nobody sets one.
pub const WIND_DEFAULT_SEED: u64 = 0x5eed_f0a1_7df1_e1d0;
/// Wavelengths of the three turbulence octaves, meters.
pub const WIND_OCTAVE_WAVELENGTH_M: [f32; 3] = [48.0, 12.0, 3.0];
/// Default blast front speed, m/s (a visual compromise: the true shock is too fast to see).
pub const WIND_BLAST_FRONT_SPEED_M_PER_S: f32 = 60.0;
/// The front speed of a blast whose front decays (ADR-17526): with it a [`WindSourceKind::Blast`]
/// runs on the clock of its charge (`regia_core::blast_front`), fast at first and slowing to
/// sound, the clock the crash effects and the camera shake read.
pub const WIND_BLAST_DECAYING_FRONT: f32 = 0.0;
/// Shortest positive phase of a decaying blast's pulse, seconds: one step at 30 Hz. The real one
/// lasts a few milliseconds near a small charge and would fall between two steps, so a body there
/// would be pushed or not by chance; with the floor the step the front arrives on always blows
/// outward. The arrival is not touched.
const BLAST_MIN_POSITIVE_PHASE_S: f32 = 1.0 / 30.0;
/// The speed of sound the blast's real positive phase is measured against, m/s.
const SOUND_SPEED_M_PER_S: f32 = 343.0;
/// The noise lattice repeats every this many cells, so advection offsets reduce exactly.
const NOISE_PERIOD: u32 = 1024;
const NOISE_MASK: u32 = NOISE_PERIOD - 1;
/// Scales the curl of the value-noise potential to about unit RMS per component (the curl of
/// this noise already has an RMS near 1; `turbulence_has_about_unit_rms` checks it).
const TURBULENCE_NORM: f32 = 1.0;
/// Blast pulses end after this many (stretched) positive phases.
const BLAST_TAIL_PHASES: f32 = 4.0;
/// Scaled distance past which a blast is spent (peak wind about 0.5 m/s), m/kg^(1/3).
const BLAST_SPENT_SCALED_DISTANCE: f32 = 400.0;

/// One point of the field.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindSample {
    /// Air velocity, m/s, world X, Y and Z.
    pub velocity: [f32; 3],
    /// Turbulence intensity here: the standard deviation of the turbulent velocity, m/s.
    pub turbulence: f32,
    /// How much gust front is passing here, `0..` (1 at the peak of one front's center line).
    pub gusting: f32,
}

impl WindSample {
    /// The zero sample.
    pub const ZERO: Self = Self {
        velocity: [0.0; 3],
        turbulence: 0.0,
        gusting: 0.0,
    };

    /// The velocity as a [`Vec3`].
    #[must_use]
    pub fn velocity_vec3(&self) -> Vec3 {
        Vec3::new(self.velocity[0], self.velocity[1], self.velocity[2])
    }
}

/// A discrete traveling gust (spec 141 § 5.4). Every value is fixed at spawn, so a front in
/// flight does not change when the mean wind does, and the list replicates as plain data.
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub struct GustFront {
    /// The tick the front leaves its spawn line.
    pub spawn_tick: u64,
    /// A point on the spawn line, world `[x, z]`, meters.
    pub origin_m: [f32; 2],
    /// The unit direction the front travels, world `[x, z]`.
    pub direction: [f32; 2],
    /// Travel speed, m/s.
    pub speed_m_per_s: f32,
    /// Extra wind at the peak on the front's center line, m/s (the mean speed at spawn times
    /// the gust factor minus one).
    pub strength_m_per_s: f32,
    /// Standard deviation of the Gaussian across the front, meters.
    pub lateral_extent_m: f32,
    /// Distance from the leading edge to the peak, meters.
    pub rise_m: f32,
    /// Exponential decay length behind the peak, meters.
    pub decay_m: f32,
}

impl GustFront {
    /// How far the front has run `ticks_since_spawn` ticks after its spawn at `hz`, meters.
    #[must_use]
    pub fn distance_at(&self, tick: u64, hz: f32) -> Option<f32> {
        if tick < self.spawn_tick || !positive(hz) {
            return None;
        }
        let seconds = (tick - self.spawn_tick) as f64 / f64::from(hz);
        Some((seconds * f64::from(self.speed_m_per_s)) as f32)
    }

    /// The tick its peak reaches `point` (`[x, z]`) on the center line's normal, if ever.
    #[must_use]
    pub fn peak_tick_at(&self, point: [f32; 2], hz: f32) -> Option<u64> {
        if !(self.speed_m_per_s > 0.0 && hz > 0.0) {
            return None;
        }
        let along = (point[0] - self.origin_m[0]) * self.direction[0]
            + (point[1] - self.origin_m[1]) * self.direction[1]
            + self.rise_m;
        let seconds = f64::from(along.max(0.0)) / f64::from(self.speed_m_per_s);
        Some(
            self.spawn_tick
                .saturating_add((seconds * f64::from(hz)).ceil() as u64),
        )
    }

    /// The tick after which the front is past `point` by `margin_m` behind its peak.
    #[must_use]
    pub fn spent_tick_at(&self, point: [f32; 2], margin_m: f32, hz: f32) -> u64 {
        let along = (point[0] - self.origin_m[0]) * self.direction[0]
            + (point[1] - self.origin_m[1]) * self.direction[1];
        let run = along.max(0.0) + self.rise_m + margin_m.max(0.0);
        let seconds = f64::from(run) / f64::from(self.speed_m_per_s.max(1.0e-3));
        self.spawn_tick
            .saturating_add((seconds * f64::from(hz.max(1.0e-3))).ceil() as u64)
    }
}

/// What a [`WindSource`] does (spec 141 § 5.5). Directions are world space; the position is
/// the entity's.
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub enum WindSourceKind {
    /// A radial front from the point at `front_speed_m_per_s`, the wind behind it a Friedlander
    /// pulse whose peak follows the Kinney–Graham overpressure at the scaled distance
    /// `R / W^(1/3)`; the positive phase is stretched by `343 / front_speed` so the pulse keeps
    /// its length in meters. A front speed of 0 ([`WIND_BLAST_DECAYING_FRONT`]) is the real,
    /// decaying front of the charge with the real positive phase (at least one 30 Hz step).
    Blast {
        /// TNT-equivalent charge, kg (a surface burst's reflection factor included).
        charge_kg: f32,
        /// Front speed, m/s: a positive value is constant, 0 follows the charge's own front.
        front_speed_m_per_s: f32,
        /// The detonation tick.
        start_tick: u64,
    },
    /// Momentum-theory downwash `v_i = sqrt(T / (2 ρ A))` in the column below the rotor,
    /// turning into a radial wall jet within one radius of the ground.
    Rotor {
        /// Thrust, N (weight when hovering).
        thrust_n: f32,
        /// Rotor radius, meters.
        radius_m: f32,
    },
    /// A moving body's wake: a pushed bow ahead and a following wake behind.
    Vehicle {
        /// The body's velocity, m/s.
        velocity_m_per_s: Vec3,
        /// Frontal area, m².
        frontal_area_m2: f32,
    },
    /// A cylinder of constant velocity from the source along the velocity, soft at its edges
    /// (a fan, a vent, an effect's push).
    Directional {
        /// The air velocity inside, m/s.
        velocity_m_per_s: Vec3,
        /// Length along the velocity, meters.
        length_m: f32,
        /// Radius, meters.
        radius_m: f32,
        /// Width of the soft edge, meters.
        soft_edge_m: f32,
    },
    /// A Rankine vortex about `axis` through the source.
    Swirl {
        /// The vortex axis (normalized when evaluated); the air turns counter-clockwise about it.
        axis: Vec3,
        /// Core radius, meters: solid-body rotation inside.
        core_radius_m: f32,
        /// Tangential speed at the core radius, m/s.
        max_speed_m_per_s: f32,
        /// Outer radius where the vortex fades out, meters.
        radius_m: f32,
        /// Half the vortex's extent along its axis, meters.
        half_height_m: f32,
    },
    /// A radial push (positive) or pull (negative) with a quadratic falloff to `radius_m`.
    Radial {
        /// Speed at the center, m/s, outward.
        strength_m_per_s: f32,
        /// Radius, meters.
        radius_m: f32,
    },
}

impl Default for WindSourceKind {
    fn default() -> Self {
        Self::Radial {
            strength_m_per_s: 5.0,
            radius_m: 5.0,
        }
    }
}

impl WindSourceKind {
    /// The protocol name: `blast`, `rotor`, `vehicle`, `directional`, `swirl` or `radial`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Blast { .. } => "blast",
            Self::Rotor { .. } => "rotor",
            Self::Vehicle { .. } => "vehicle",
            Self::Directional { .. } => "directional",
            Self::Swirl { .. } => "swirl",
            Self::Radial { .. } => "radial",
        }
    }

    /// Momentum-theory induced velocity of a hovering rotor, m/s: `sqrt(T / (2 ρ π R²))`.
    #[must_use]
    pub fn rotor_induced_velocity(thrust_n: f32, radius_m: f32) -> f32 {
        let area = std::f32::consts::PI * radius_m * radius_m;
        if !(thrust_n > 0.0 && area > 0.0) {
            return 0.0;
        }
        (thrust_n / (2.0 * WIND_AIR_DENSITY * area)).sqrt()
    }

    /// A strength for the priority order, m/s: the source's peak speed.
    #[must_use]
    pub fn strength(&self) -> f32 {
        let s = match *self {
            Self::Blast { charge_kg, .. } => blast_peak_wind(10.0 / charge_kg.max(1.0e-6).cbrt()),
            Self::Rotor { thrust_n, radius_m } => Self::rotor_induced_velocity(thrust_n, radius_m),
            Self::Vehicle { velocity_m_per_s, .. } => velocity_m_per_s.length(),
            Self::Directional { velocity_m_per_s, .. } => velocity_m_per_s.length(),
            Self::Swirl {
                max_speed_m_per_s, ..
            } => max_speed_m_per_s.abs(),
            Self::Radial { strength_m_per_s, .. } => strength_m_per_s.abs(),
        };
        if s.is_finite() { s } else { 0.0 }
    }
}

/// A local wind source (spec 141 § 5.5): an ECS component, saved with the scene through
/// reflection. The position is the entity's current world translation (composed from local
/// `Transform` components up its `ChildOf` chain, falling back to `GlobalTransform`).
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct WindSource {
    /// What it does.
    pub kind: WindSourceKind,
    /// Gameplay-relevant sources are kept first when the tier's limit drops sources.
    pub gameplay: bool,
}

/// A source as the field evaluates it this tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindSourceInstance {
    /// The entity's bits (the `wind.remove_source` id).
    pub id: u64,
    /// World position, meters.
    pub position: [f32; 3],
    /// What it does.
    pub source: WindSource,
}

/// The roughness length `z₀` on a coarse grid of world X and Z (spec 141 § 5.1 layer 2):
/// water 0.0002 m, grass 0.03 m, crops 0.1 m, forest 1 m. Outside the grid, or without cells,
/// [`Self::default_m`].
#[derive(Reflect, Clone, Debug, PartialEq)]
pub struct RoughnessMap {
    /// World `[x, z]` of cell (0, 0)'s corner, meters.
    pub origin_m: [f32; 2],
    /// Cell size, meters.
    pub cell_m: f32,
    /// Cells along X.
    pub width: u32,
    /// Cells along Z.
    pub depth: u32,
    /// `width × depth` roughness lengths, row-major along X, meters.
    pub z0_m: Vec<f32>,
    /// The roughness outside the grid, meters.
    pub default_m: f32,
}

impl Default for RoughnessMap {
    fn default() -> Self {
        Self {
            origin_m: [0.0, 0.0],
            cell_m: 64.0,
            width: 0,
            depth: 0,
            z0_m: Vec::new(),
            default_m: WIND_DEFAULT_ROUGHNESS_M,
        }
    }
}

impl RoughnessMap {
    /// The roughness length at world `x`, `z` (nearest cell), clamped to `1e-5..=2` m.
    #[must_use]
    pub fn z0_at(&self, x: f32, z: f32) -> f32 {
        let raw = self.cell_index(x, z).map_or(self.default_m, |i| self.z0_m[i]);
        clamp_z0(raw)
    }

    fn cell_index(&self, x: f32, z: f32) -> Option<usize> {
        let (w, d) = (self.width as usize, self.depth as usize);
        if w == 0 || d == 0 || self.z0_m.len() != w * d || !positive(self.cell_m) {
            return None;
        }
        let cx = ((x - self.origin_m[0]) / self.cell_m).floor();
        let cz = ((z - self.origin_m[1]) / self.cell_m).floor();
        if !(cx >= 0.0 && cz >= 0.0 && cx < w as f32 && cz < d as f32) {
            return None;
        }
        Some(cz as usize * w + cx as usize)
    }
}

/// `true` for a number above zero (`false` for NaN).
fn positive(x: f32) -> bool {
    x > 0.0
}

/// A roughness length as the field uses it: clamped to `1e-5..=2` m, non-finite to the default.
#[must_use]
pub fn clamp_z0(z0: f32) -> f32 {
    if z0.is_finite() {
        z0.clamp(1.0e-5, 2.0)
    } else {
        WIND_DEFAULT_ROUGHNESS_M
    }
}

/// The wind field: its seed, the weather inputs, the gusts in flight and this tick's sources
/// (spec 141 § 5). Insert it (or call agent `wind.set_field`) and add [`WindFieldPlugin`];
/// consumers that need a point value (`WindDrag`, cloth) read [`Self::sample`] when it exists.
#[derive(Resource, Reflect, Clone, Debug, PartialEq)]
#[reflect(Resource, Default)]
pub struct WindField {
    /// The world seed of the turbulence (and of the gust draws).
    pub seed: u64,
    /// Simulation ticks per second (copied from `FixedTime`).
    pub tick_hz: f32,
    /// The simulation tick the field last advanced to.
    pub tick: u64,
    /// The 10 m reference wind on world X and Z, m/s, gusts excluded.
    pub mean_m_per_s: [f32; 2],
    /// `true` while the scene wind is `Off`: the field is zero everywhere.
    pub off: bool,
    /// The weather's gustiness, `0..1` (the weather driver writes it): the gust rate and the
    /// turbulence intensity.
    pub gustiness: f32,
    /// Turbulence intensity `I_u` (σ over the mean speed) the host or agent pinned; `None`
    /// derives it from the gustiness (`0.1 + 0.4 g`, 0.16 open land, about 0.3 in storms).
    pub turbulence_override: Option<f32>,
    /// Gustiness the host or agent pinned over the weather's.
    pub gustiness_override: Option<f32>,
    /// The ground height the profile measures from, meters (flat until the shelter lane adds a
    /// height map).
    pub ground_height_m: f32,
    /// Canopy height, meters (0: no canopy).
    pub canopy_height_m: f32,
    /// Canopy attenuation `a` of the exponential profile.
    pub canopy_attenuation: f32,
    /// The coarse roughness map.
    pub roughness: RoughnessMap,
    /// The gust fronts in flight (replicated weather state), oldest first.
    pub gusts: Vec<GustFront>,
    /// Gust fronts not spawned because [`WIND_GUSTS_MAX`] were in flight.
    pub dropped_gusts: u64,
    /// The play-area center gusts spawn around and source priority measures from, meters.
    pub focus_m: [f32; 3],
    /// Sources a tick evaluates at most (the tier's limit, up to [`WIND_SOURCES_HARD_LIMIT`]).
    pub max_sources: u32,
    /// This tick's sources, in evaluation order.
    #[reflect(ignore)]
    pub sources: Vec<WindSourceInstance>,
    /// Sources dropped by the limit, summed over every tick.
    pub dropped_sources: u64,
    /// Sources dropped by the limit on the last tick.
    pub dropped_sources_last_tick: u32,
    /// Sheltering (spec 141 § 5.3): the obstruction table and the canopy map, built in the
    /// background from [`ShelterInputs`]. Empty: no shelter, the scalar ground and canopy.
    #[reflect(ignore)]
    pub shelter: WindShelter,
}

impl Default for WindField {
    fn default() -> Self {
        Self {
            seed: WIND_DEFAULT_SEED,
            tick_hz: 60.0,
            tick: 0,
            mean_m_per_s: [0.0, 0.0],
            off: false,
            gustiness: 0.15,
            turbulence_override: None,
            gustiness_override: None,
            ground_height_m: 0.0,
            canopy_height_m: 0.0,
            canopy_attenuation: 2.5,
            roughness: RoughnessMap::default(),
            gusts: Vec::new(),
            dropped_gusts: 0,
            focus_m: [0.0; 3],
            max_sources: WIND_SOURCES_DEFAULT_LIMIT,
            sources: Vec::new(),
            dropped_sources: 0,
            dropped_sources_last_tick: 0,
            shelter: WindShelter::default(),
        }
    }
}

impl WindField {
    /// A field with a held mean wind and the default seed.
    #[must_use]
    pub fn with_mean(mean_m_per_s: [f32; 2]) -> Self {
        Self {
            mean_m_per_s,
            ..Self::default()
        }
    }

    /// A steady trade: 6 m/s along world +X and a low gustiness.
    ///
    /// The scene lines +X up with the trade. Gustiness is 0.08, below the default 0.15, so
    /// fronts arrive more slowly. [`Self::default`] is unchanged.
    #[must_use]
    pub fn trade() -> Self {
        Self {
            mean_m_per_s: [6.0, 0.0],
            gustiness: 0.08,
            ..Self::default()
        }
    }

    /// The gustiness in effect (`0..1`).
    #[must_use]
    pub fn effective_gustiness(&self) -> f32 {
        let g = self.gustiness_override.unwrap_or(self.gustiness);
        if g.is_finite() { g.clamp(0.0, 1.0) } else { 0.0 }
    }

    /// The turbulence intensity `I_u` in effect.
    #[must_use]
    pub fn turbulence_intensity(&self) -> f32 {
        let i = self
            .turbulence_override
            .unwrap_or(0.1 + 0.4 * self.effective_gustiness());
        if i.is_finite() { i.clamp(0.0, 1.0) } else { 0.0 }
    }

    /// The mean speed at the reference height, m/s.
    #[must_use]
    pub fn mean_speed(&self) -> f32 {
        let s = self.mean_m_per_s[0].hypot(self.mean_m_per_s[1]);
        if s.is_finite() { s } else { 0.0 }
    }

    /// The field at `position` (world, meters) on simulation tick `tick`: the CPU mirror.
    #[must_use]
    pub fn sample(&self, position: [f32; 3], tick: u64) -> WindSample {
        self.frame(tick).sample(position)
    }

    /// The per-tick constants of the field at `tick`. Evaluate many points of one tick through
    /// one frame; the GPU volumes read the same constants ([`WindFrame::pack`]).
    #[must_use]
    pub fn frame(&self, tick: u64) -> WindFrame<'_> {
        WindFrame::new(self, tick)
    }

    /// Shelter at a point (spec 141 § 5.3) for the current mean wind: the speed factor
    /// (`0.1..1` in a lee, up to 1.6 on a hilltop) and the wake's turbulence factor (`1..1.5`).
    /// `(1, 1)` without a shelter table or outside it.
    #[must_use]
    pub fn shelter_at(&self, position: [f32; 3]) -> (f32, f32) {
        let mean = if self.off { [0.0, 0.0] } else { self.mean_m_per_s };
        self.shelter.factors(
            position,
            sector_blend(mean),
            self.ground_at(position[0], position[2]),
        )
    }

    /// The ground height the boundary-layer profile measures from at world `x`, `z`: the shelter
    /// table's ground where it has cells, [`Self::ground_height_m`] elsewhere.
    #[must_use]
    pub fn ground_at(&self, x: f32, z: f32) -> f32 {
        self.shelter
            .table
            .as_deref()
            .and_then(|t| t.ground_at(x, z))
            .unwrap_or(self.ground_height_m)
    }

    /// The canopy `(height, attenuation)` at world `x`, `z`: the canopy map's cell where it has
    /// one, [`Self::canopy_height_m`] and [`Self::canopy_attenuation`] elsewhere.
    #[must_use]
    pub fn canopy_at(&self, x: f32, z: f32) -> (f32, f32) {
        self.shelter
            .canopy_at(x, z)
            .unwrap_or((self.canopy_height_m, self.canopy_attenuation))
    }

    /// Installs a shelter built by [`ShelterInputs::build`] (the background job's result).
    pub fn set_shelter(&mut self, shelter: WindShelter) {
        self.shelter = shelter;
    }

    /// The map words the GPU volume pass reads beside the parameter block, in the layout
    /// [`WindFrame::pack`] records in its maps header: the roughness cells, then the shelter
    /// table's ground heights and entries, then the canopy heights and attenuations.
    #[must_use]
    pub fn pack_maps(&self) -> Vec<f32> {
        let layout = MapsLayout::of(self);
        let mut out = Vec::with_capacity(layout.total);
        if layout.rough_cells > 0 {
            out.extend(
                self.roughness
                    .z0_m
                    .iter()
                    .take(layout.rough_cells)
                    .map(|z| clamp_z0(*z)),
            );
        }
        if let Some(t) = self.shelter.table.as_deref().filter(|t| t.is_valid()) {
            out.extend_from_slice(&t.ground_m);
            out.extend_from_slice(&t.entries);
        }
        if let Some(c) = self.shelter.canopy.as_deref().filter(|c| c.is_valid()) {
            out.extend_from_slice(&c.height_m);
            out.extend(c.density.iter().map(|d| canopy_attenuation(*d)));
        }
        out
    }

    /// Drops the gusts that are past the focus by more than eight decay lengths.
    pub fn retire_spent_gusts(&mut self) {
        let (tick, hz) = (self.tick, self.tick_hz);
        let focus = [self.focus_m[0], self.focus_m[2]];
        self.gusts.retain(|g| {
            let spent = g.spent_tick_at(focus, 8.0 * g.decay_m + 2_000.0, hz);
            tick <= spent
        });
    }

    /// Adds a gust front; at [`WIND_GUSTS_MAX`] in flight it is dropped and counted. Returns
    /// whether it was added.
    pub fn push_gust(&mut self, gust: GustFront) -> bool {
        if self.gusts.len() >= WIND_GUSTS_MAX {
            self.dropped_gusts += 1;
            return false;
        }
        self.gusts.push(gust);
        true
    }

    /// Sets this tick's sources from `all` (any order): gameplay sources first, then by
    /// strength over distance to the focus, with replay-stable tie-breaks (quantized position,
    /// kind and parameters, exact position, then id only for identical duplicates); at most
    /// [`Self::max_sources`] are kept and the rest are counted in [`Self::dropped_sources`].
    pub fn set_sources(&mut self, mut all: Vec<WindSourceInstance>) {
        let focus = self.focus_m;
        let score = |s: &WindSourceInstance| {
            let d = [
                s.position[0] - focus[0],
                s.position[1] - focus[1],
                s.position[2] - focus[2],
            ];
            let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt().max(1.0);
            let v = s.source.kind.strength() / dist;
            if v.is_finite() { v } else { 0.0 }
        };
        all.sort_by(|a, b| {
            b.source
                .gameplay
                .cmp(&a.source.gameplay)
                .then_with(|| score(b).total_cmp(&score(a)))
                .then_with(|| quantized_position(a.position).cmp(&quantized_position(b.position)))
                .then_with(|| cmp_source_kind(&a.source.kind, &b.source.kind))
                .then_with(|| cmp_f32_slice(&a.position, &b.position))
                .then_with(|| a.id.cmp(&b.id))
        });
        let limit = self.max_sources.min(WIND_SOURCES_HARD_LIMIT) as usize;
        let dropped = all.len().saturating_sub(limit);
        all.truncate(limit);
        self.dropped_sources_last_tick = dropped as u32;
        self.dropped_sources += dropped as u64;
        self.sources = all;
    }
}

/// One turbulence octave's per-tick constants.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindOctave {
    /// `1 / wavelength`, 1/m.
    pub inv_wavelength: f32,
    /// Kaimal weight.
    pub weight: f32,
    /// Blend from lattice slice A to slice B (the slow evolution), `0..1`.
    pub blend: f32,
    /// Fractional part of the advection offset in lattice units, `0..1` (ADR-11142).
    pub offset: [f32; 3],
    /// Whole-lattice part of the advection offset (reduced modulo the noise period), added to
    /// the lattice indices exactly, so the lattice coordinate `p / λ + offset` stays small and
    /// a GPU that fuses its multiply-add rounds it like the mirror does (ADR-11142).
    pub lattice_shift: [i32; 3],
    /// Hash keys of slice A's three potential components.
    pub keys_a: [u32; 3],
    /// Hash keys of slice B's three potential components.
    pub keys_b: [u32; 3],
}

/// A gust front's per-tick constants.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindGustTick {
    /// Spawn-line point, world `[x, z]`.
    pub origin: [f32; 2],
    /// Unit direction, world `[x, z]`.
    pub direction: [f32; 2],
    /// Distance the leading edge has run from the spawn line, meters.
    pub front_m: f32,
    /// Lateral standard deviation, meters.
    pub lateral_m: f32,
    /// Rise length, meters.
    pub rise_m: f32,
    /// Decay length, meters.
    pub decay_m: f32,
    /// Extra speed at the peak, m/s.
    pub strength: f32,
}

/// A source's per-tick constants: `kind` 0 blast, 1 rotor, 2 vehicle, 3 directional, 4 swirl,
/// 5 radial, and twelve parameters whose meaning depends on it (see [`WindFrame::pack`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindSourceTick {
    /// Kind code.
    pub kind: u32,
    /// World position, meters.
    pub position: [f32; 3],
    /// Kind parameters.
    pub params: [f32; 12],
}

/// Words of the GPU parameter block's header.
pub const WIND_PACK_HEADER_WORDS: usize = 16;
/// Words per turbulence octave.
pub const WIND_PACK_OCTAVE_WORDS: usize = 16;
/// Words per gust front.
pub const WIND_PACK_GUST_WORDS: usize = 12;
/// Words per source.
pub const WIND_PACK_SOURCE_WORDS: usize = 16;
/// First word of the octaves.
pub const WIND_PACK_OCTAVE_BASE: usize = WIND_PACK_HEADER_WORDS;
/// First word of the gust fronts.
pub const WIND_PACK_GUST_BASE: usize = WIND_PACK_OCTAVE_BASE + 3 * WIND_PACK_OCTAVE_WORDS;
/// First word of the sources.
pub const WIND_PACK_SOURCE_BASE: usize = WIND_PACK_GUST_BASE + WIND_GUSTS_MAX * WIND_PACK_GUST_WORDS;
/// First word of the maps header (shelter table and canopy map; ADR-11116).
pub const WIND_PACK_MAPS_BASE: usize =
    WIND_PACK_SOURCE_BASE + WIND_SOURCES_HARD_LIMIT as usize * WIND_PACK_SOURCE_WORDS;
/// Words of the maps header.
pub const WIND_PACK_MAPS_WORDS: usize = 16;
/// Total words of the parameter block.
pub const WIND_PACK_WORDS: usize = WIND_PACK_MAPS_BASE + WIND_PACK_MAPS_WORDS;

/// Where each map starts in [`WindField::pack_maps`], in floats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MapsLayout {
    rough_cells: usize,
    ground_offset: usize,
    entries_offset: usize,
    canopy_offset: usize,
    total: usize,
}

impl MapsLayout {
    fn of(field: &WindField) -> Self {
        let rough = &field.roughness;
        let rough_ok = rough.width > 0
            && rough.depth > 0
            && rough.cell_m > 0.0
            && rough.z0_m.len() == rough.width as usize * rough.depth as usize;
        let rough_cells = if rough_ok { rough.z0_m.len() } else { 0 };
        let (ground, entries) = field
            .shelter
            .table
            .as_deref()
            .filter(|t| t.is_valid())
            .map_or((0, 0), |t| (t.ground_m.len(), t.entries.len()));
        let canopy = field
            .shelter
            .canopy
            .as_deref()
            .filter(|c| c.is_valid())
            .map_or(0, |c| c.height_m.len());
        let ground_offset = rough_cells;
        let entries_offset = ground_offset + ground;
        let canopy_offset = entries_offset + entries;
        Self {
            rough_cells,
            ground_offset,
            entries_offset,
            canopy_offset,
            total: canopy_offset + 2 * canopy,
        }
    }
}

/// The field's constants for one tick: everything that depends on the tick is resolved here
/// once (in `f64` where a clock is involved, then rounded to `f32`), so evaluating a point is a
/// fixed sequence of `f32` operations the GPU repeats.
#[derive(Clone, Debug)]
pub struct WindFrame<'a> {
    field: &'a WindField,
    /// The tick.
    pub tick: u64,
    /// Mean wind at the reference height, world `[x, z]`, m/s (zero when off).
    pub mean: [f32; 2],
    /// Turbulence standard deviation, m/s.
    pub sigma: f32,
    /// The field is zero everywhere.
    pub off: bool,
    /// Turbulence octaves.
    pub octaves: [WindOctave; 3],
    /// Gust fronts that have left their spawn line.
    pub gusts: Vec<WindGustTick>,
    /// Sources.
    pub sources: Vec<WindSourceTick>,
    /// The two shelter sectors around the mean wind direction and the blend toward the second.
    pub shelter_blend: (u32, u32, f32),
}

/// Kaimal-spectrum weights of the octaves at the reference height, normalized to unit sum of
/// squares: the variance of a log-spaced band is `n S(n) / σ² = 105 f / (1 + 33 f)^(5/3)` with
/// `f = z / λ`.
#[must_use]
pub fn kaimal_octave_weights() -> [f32; 3] {
    let mut v = [0.0f32; 3];
    for (o, slot) in v.iter_mut().enumerate() {
        let f = WIND_REFERENCE_HEIGHT_M / WIND_OCTAVE_WAVELENGTH_M[o];
        *slot = 105.0 * f / (1.0 + 33.0 * f).powf(5.0 / 3.0);
    }
    let sum = v[0] + v[1] + v[2];
    [(v[0] / sum).sqrt(), (v[1] / sum).sqrt(), (v[2] / sum).sqrt()]
}

/// The integer hash `lowbias32` (C. Wellons, public domain).
#[must_use]
pub fn lowbias32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

fn octave_key(seed: u64, octave: u32, slice: u32, component: u32) -> u32 {
    let lo = seed as u32;
    let hi = (seed >> 32) as u32;
    lowbias32(
        lo ^ lowbias32(hi ^ lowbias32(octave.wrapping_mul(16) + component) ^ slice.wrapping_mul(0x9e37_79b9)),
    )
}

impl<'a> WindFrame<'a> {
    fn new(field: &'a WindField, tick: u64) -> Self {
        let hz = if field.tick_hz.is_finite() && field.tick_hz > 0.0 {
            field.tick_hz
        } else {
            60.0
        };
        let off = field.off;
        let mean = if off || !field.mean_m_per_s.iter().all(|v| v.is_finite()) {
            [0.0, 0.0]
        } else {
            field.mean_m_per_s
        };
        let speed = (mean[0] * mean[0] + mean[1] * mean[1]).sqrt();
        let sigma = field.turbulence_intensity() * speed;
        let seconds = tick as f64 / f64::from(hz);
        let weights = kaimal_octave_weights();
        let mut octaves = [WindOctave::default(); 3];
        for (o, oct) in octaves.iter_mut().enumerate() {
            let wavelength = f64::from(WIND_OCTAVE_WAVELENGTH_M[o]);
            // Frozen turbulence: the pattern moves downwind with the mean, so the lattice
            // coordinate of a fixed point moves upwind. Reduced modulo the period: exact. Split
            // into whole cells (exact, added to the lattice indices) and a fraction in 0..1, so
            // the f32 lattice coordinate carries no large constant (ADR-11142).
            let period = f64::from(NOISE_PERIOD);
            let split = |v: f32| -> (i32, f32) {
                let total = (-f64::from(v) * seconds / wavelength).rem_euclid(period);
                let whole = total.floor();
                let frac = (total - whole) as f32;
                if frac < 1.0 {
                    (whole as i32, frac)
                } else {
                    (whole as i32 + 1, 0.0)
                }
            };
            let (sx, fx) = split(mean[0]);
            let (sz, fz) = split(mean[1]);
            oct.offset = [fx, 0.0, fz];
            oct.lattice_shift = [sx, 0, sz];
            // Slow evolution: a time axis at a tenth of the advection rate.
            let tau = f64::from(speed) * seconds / wavelength / 10.0;
            let slice = tau.floor();
            let t = (tau - slice) as f32;
            oct.blend = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
            let slice = (slice.rem_euclid(4_294_967_296.0)) as u32;
            for c in 0..3u32 {
                oct.keys_a[c as usize] = octave_key(field.seed, o as u32, slice, c);
                oct.keys_b[c as usize] = octave_key(field.seed, o as u32, slice.wrapping_add(1), c);
            }
            oct.inv_wavelength = 1.0 / WIND_OCTAVE_WAVELENGTH_M[o];
            oct.weight = weights[o];
        }
        let gusts = if off {
            Vec::new()
        } else {
            field
                .gusts
                .iter()
                .filter_map(|g| {
                    let front_m = g.distance_at(tick, hz)?;
                    let ok = g.strength_m_per_s.is_finite()
                        && g.origin_m.iter().chain(g.direction.iter()).all(|v| v.is_finite());
                    ok.then_some(WindGustTick {
                        origin: g.origin_m,
                        direction: g.direction,
                        front_m,
                        lateral_m: g.lateral_extent_m.max(1.0),
                        rise_m: g.rise_m.max(0.1),
                        decay_m: g.decay_m.max(0.1),
                        strength: g.strength_m_per_s,
                    })
                })
                .take(WIND_GUSTS_MAX)
                .collect()
        };
        let sources = if off {
            Vec::new()
        } else {
            field
                .sources
                .iter()
                .take(WIND_SOURCES_HARD_LIMIT as usize)
                .filter_map(|s| source_tick(s, tick, hz))
                .collect()
        };
        Self {
            field,
            tick,
            mean,
            sigma,
            off,
            octaves,
            gusts,
            sources,
            shelter_blend: sector_blend(mean),
        }
    }

    /// The field at `position` this tick.
    #[must_use]
    pub fn sample(&self, position: [f32; 3]) -> WindSample {
        if self.off || !position.iter().all(|v| v.is_finite()) {
            return WindSample::ZERO;
        }
        let field = self.field;
        let ground = field.ground_at(position[0], position[2]);
        let z = position[1] - ground;
        if !positive(z) {
            return WindSample::ZERO;
        }
        let z0 = field.roughness.z0_at(position[0], position[2]);
        let (canopy_h, canopy_a) = field.canopy_at(position[0], position[2]);
        let profile = mean_profile_factor(z, z0, canopy_h, canopy_a);
        let (shelter, wake) = field.shelter.factors(position, self.shelter_blend, ground);
        // Layers 1-3: the mean.
        let k = profile * shelter;
        let mut v = [self.mean[0] * k, 0.0, self.mean[1] * k];
        // Layer 4: turbulence.
        let sigma = self.sigma * wake;
        if sigma > 0.0 {
            let t = self.turbulence_unit(position);
            v[0] += t[0] * sigma;
            v[1] += t[1] * sigma;
            v[2] += t[2] * sigma;
        }
        // Layer 5: gust fronts.
        let mut gusting = 0.0f32;
        for g in &self.gusts {
            let e = gust_envelope(g, position[0], position[2]);
            gusting += e;
            let s = g.strength * e * k;
            v[0] += g.direction[0] * s;
            v[2] += g.direction[1] * s;
        }
        // Layer 6: sources.
        for s in &self.sources {
            let w = source_velocity(s, position, ground);
            v[0] += w[0];
            v[1] += w[1];
            v[2] += w[2];
        }
        WindSample {
            velocity: v,
            turbulence: sigma,
            gusting,
        }
    }

    /// The turbulence layer at `position` for unit σ: the weighted sum of each octave's curl of
    /// a value-noise vector potential, divergence-free by construction.
    #[must_use]
    pub fn turbulence_unit(&self, position: [f32; 3]) -> [f32; 3] {
        let mut sum = [0.0f32; 3];
        for oct in &self.octaves {
            let q = [
                position[0] * oct.inv_wavelength + oct.offset[0],
                position[1] * oct.inv_wavelength + oct.offset[1],
                position[2] * oct.inv_wavelength + oct.offset[2],
            ];
            let mut g = [[0.0f32; 3]; 3];
            for (c, gc) in g.iter_mut().enumerate() {
                let a = value_noise_gradient_shifted(q, oct.lattice_shift, oct.keys_a[c]);
                let b = value_noise_gradient_shifted(q, oct.lattice_shift, oct.keys_b[c]);
                let wa = 1.0 - oct.blend;
                for axis in 0..3 {
                    gc[axis] = a[axis] * wa + b[axis] * oct.blend;
                }
            }
            // curl ψ = (∂ψz/∂y − ∂ψy/∂z, ∂ψx/∂z − ∂ψz/∂x, ∂ψy/∂x − ∂ψx/∂y), in lattice units
            // (the 1/λ of the derivative cancels the λ that keeps each octave's amplitude).
            let curl = [g[2][1] - g[1][2], g[0][2] - g[2][0], g[1][0] - g[0][1]];
            let w = oct.weight * TURBULENCE_NORM;
            sum[0] += curl[0] * w;
            sum[1] += curl[1] * w;
            sum[2] += curl[2] * w;
        }
        sum
    }

    /// The parameter block the GPU volume pass reads, [`WIND_PACK_WORDS`] little-endian words:
    ///
    /// - header: `mean.x, mean.z, sigma, off` | `ground, canopy_h, canopy_a, z0_default` |
    ///   `rough_origin.x, rough_origin.z, rough_cell, 0` | `rough_w, rough_d, gusts, sources`;
    /// - per octave: `inv_λ, weight, blend, shift.x` | `offset.xyz, shift.y` |
    ///   `keys_a[0..3], keys_b[0]` | `keys_b[1..3], shift.z, 0` (`shift` = the octave's
    ///   `lattice_shift`, i32 bits);
    /// - per gust: `origin.xz, dir.xz` | `front, lateral, rise, decay` | `strength, 0, 0, 0`;
    /// - per source: `kind, position.xyz` | `params[0..12]`;
    /// - maps header at [`WIND_PACK_MAPS_BASE`] (offsets into [`WindField::pack_maps`]):
    ///   `shelter_w, shelter_d, sector0, sector1` | `shelter_origin.xz, shelter_cell, blend` |
    ///   `ground_offset, entries_offset, canopy_w, canopy_d` |
    ///   `canopy_origin.xz, canopy_cell, canopy_offset`.
    #[must_use]
    pub fn pack(&self) -> Vec<u32> {
        let f = |v: f32| v.to_bits();
        let field = self.field;
        let rough = &field.roughness;
        let rough_ok = rough.width > 0
            && rough.depth > 0
            && rough.cell_m > 0.0
            && rough.z0_m.len() == rough.width as usize * rough.depth as usize;
        let mut w = vec![0u32; WIND_PACK_WORDS];
        w[0..16].copy_from_slice(&[
            f(self.mean[0]),
            f(self.mean[1]),
            f(self.sigma),
            u32::from(self.off),
            f(field.ground_height_m),
            f(field.canopy_height_m),
            f(sanitized_attenuation(field.canopy_attenuation)),
            f(clamp_z0(rough.default_m)),
            f(rough.origin_m[0]),
            f(rough.origin_m[1]),
            f(rough.cell_m),
            0,
            if rough_ok { rough.width } else { 0 },
            if rough_ok { rough.depth } else { 0 },
            self.gusts.len() as u32,
            self.sources.len() as u32,
        ]);
        for (o, oct) in self.octaves.iter().enumerate() {
            let b = WIND_PACK_OCTAVE_BASE + o * WIND_PACK_OCTAVE_WORDS;
            w[b..b + 16].copy_from_slice(&[
                f(oct.inv_wavelength),
                f(oct.weight * TURBULENCE_NORM),
                f(oct.blend),
                oct.lattice_shift[0] as u32,
                f(oct.offset[0]),
                f(oct.offset[1]),
                f(oct.offset[2]),
                oct.lattice_shift[1] as u32,
                oct.keys_a[0],
                oct.keys_a[1],
                oct.keys_a[2],
                oct.keys_b[0],
                oct.keys_b[1],
                oct.keys_b[2],
                oct.lattice_shift[2] as u32,
                0,
            ]);
        }
        for (i, g) in self.gusts.iter().enumerate() {
            let b = WIND_PACK_GUST_BASE + i * WIND_PACK_GUST_WORDS;
            w[b..b + 12].copy_from_slice(&[
                f(g.origin[0]),
                f(g.origin[1]),
                f(g.direction[0]),
                f(g.direction[1]),
                f(g.front_m),
                f(g.lateral_m),
                f(g.rise_m),
                f(g.decay_m),
                f(g.strength),
                0,
                0,
                0,
            ]);
        }
        for (i, s) in self.sources.iter().enumerate() {
            let b = WIND_PACK_SOURCE_BASE + i * WIND_PACK_SOURCE_WORDS;
            w[b] = s.kind;
            w[b + 1] = f(s.position[0]);
            w[b + 2] = f(s.position[1]);
            w[b + 3] = f(s.position[2]);
            for (j, p) in s.params.iter().enumerate() {
                w[b + 4 + j] = f(*p);
            }
        }
        let layout = MapsLayout::of(field);
        let m = WIND_PACK_MAPS_BASE;
        let (s0, s1, blend) = self.shelter_blend;
        let table = field.shelter.table.as_deref().filter(|t| t.is_valid());
        let canopy = field.shelter.canopy.as_deref().filter(|c| c.is_valid());
        w[m..m + 16].copy_from_slice(&[
            table.map_or(0, |t| t.width),
            table.map_or(0, |t| t.depth),
            s0,
            s1,
            f(table.map_or(0.0, |t| t.origin_m[0])),
            f(table.map_or(0.0, |t| t.origin_m[1])),
            f(table.map_or(1.0, |t| t.cell_m)),
            f(blend),
            layout.ground_offset as u32,
            layout.entries_offset as u32,
            canopy.map_or(0, |c| c.width),
            canopy.map_or(0, |c| c.depth),
            f(canopy.map_or(0.0, |c| c.origin_m[0])),
            f(canopy.map_or(0.0, |c| c.origin_m[1])),
            f(canopy.map_or(1.0, |c| c.cell_m)),
            layout.canopy_offset as u32,
        ]);
        w
    }
}

/// The boundary-layer profile factor at height `z` above the ground: `ln(z/z₀) / ln(10/z₀)`
/// above a canopy of height `h` (0 at or below `z₀`), `u(h) e^(a (z/h − 1))` inside it.
#[must_use]
pub fn mean_profile_factor(z: f32, z0: f32, canopy_h: f32, attenuation: f32) -> f32 {
    let z0 = clamp_z0(z0);
    let denom = (WIND_REFERENCE_HEIGHT_M / z0).ln();
    let log_law = |height: f32| {
        if height > z0 {
            (height / z0).ln() / denom
        } else {
            0.0
        }
    };
    if canopy_h > z0 && z < canopy_h {
        let a = sanitized_attenuation(attenuation);
        log_law(canopy_h) * (a * (z / canopy_h - 1.0)).exp()
    } else {
        log_law(z)
    }
}

fn sanitized_attenuation(a: f32) -> f32 {
    if a.is_finite() { a.max(0.0) } else { 0.0 }
}

fn fade(t: f32) -> (f32, f32) {
    let u = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
    let du = 30.0 * t * t * (t * (t - 2.0) + 1.0);
    (u, du)
}

fn lattice(ix: i32, iy: i32, iz: i32, key: u32) -> f32 {
    let hx = (ix as u32) & NOISE_MASK;
    let hy = (iy as u32) & NOISE_MASK;
    let hz = (iz as u32) & NOISE_MASK;
    let h = lowbias32(hx ^ lowbias32(hy ^ lowbias32(hz ^ key)));
    (h >> 8) as f32 * (2.0 / 16_777_216.0) - 1.0
}

/// The gradient (in lattice units) of the C² value noise at `q` with hash `key`.
#[must_use]
pub fn value_noise_gradient(q: [f32; 3], key: u32) -> [f32; 3] {
    value_noise_gradient_shifted(q, [0; 3], key)
}

/// [`value_noise_gradient`] at `q + shift`, with the whole-lattice `shift` added to the lattice
/// indices exactly (ADR-11142).
#[must_use]
pub fn value_noise_gradient_shifted(q: [f32; 3], shift: [i32; 3], key: u32) -> [f32; 3] {
    let fx = q[0].floor();
    let fy = q[1].floor();
    let fz = q[2].floor();
    let (ix, iy, iz) = (
        (fx as i32).wrapping_add(shift[0]),
        (fy as i32).wrapping_add(shift[1]),
        (fz as i32).wrapping_add(shift[2]),
    );
    let (ux, dux) = fade(q[0] - fx);
    let (uy, duy) = fade(q[1] - fy);
    let (uz, duz) = fade(q[2] - fz);
    let c000 = lattice(ix, iy, iz, key);
    let c100 = lattice(ix + 1, iy, iz, key);
    let c010 = lattice(ix, iy + 1, iz, key);
    let c110 = lattice(ix + 1, iy + 1, iz, key);
    let c001 = lattice(ix, iy, iz + 1, key);
    let c101 = lattice(ix + 1, iy, iz + 1, key);
    let c011 = lattice(ix, iy + 1, iz + 1, key);
    let c111 = lattice(ix + 1, iy + 1, iz + 1, key);
    // Trilinear in the faded coordinates: n = k0 + k1 ux + k2 uy + k3 uz + k4 ux uy + k5 uy uz
    // + k6 uz ux + k7 ux uy uz.
    let k1 = c100 - c000;
    let k2 = c010 - c000;
    let k3 = c001 - c000;
    let k4 = c000 - c100 - c010 + c110;
    let k5 = c000 - c010 - c001 + c011;
    let k6 = c000 - c100 - c001 + c101;
    let k7 = -c000 + c100 + c010 - c110 + c001 - c101 - c011 + c111;
    [
        dux * (k1 + k4 * uy + k6 * uz + k7 * uy * uz),
        duy * (k2 + k5 * uz + k4 * ux + k7 * uz * ux),
        duz * (k3 + k6 * ux + k5 * uy + k7 * ux * uy),
    ]
}

/// A gust front's envelope at world `x`, `z`: a smoothstep rise over `rise` behind the leading
/// edge, then an exponential decay, times a Gaussian across the front.
fn gust_envelope(g: &WindGustTick, x: f32, z: f32) -> f32 {
    let dx = x - g.origin[0];
    let dz = z - g.origin[1];
    let along = dx * g.direction[0] + dz * g.direction[1];
    let across = dx * g.direction[1] - dz * g.direction[0];
    let behind = g.front_m - along;
    if !positive(behind) {
        return 0.0;
    }
    let shape = if behind < g.rise_m {
        let s = behind / g.rise_m;
        s * s * (3.0 - 2.0 * s)
    } else {
        (-(behind - g.rise_m) / g.decay_m).exp()
    };
    let r = across / g.lateral_m;
    shape * (-0.5 * r * r).exp()
}

/// Kinney–Graham peak overpressure ratio `p / P₀` at scaled distance `z`, m/kg^(1/3).
fn blast_overpressure_ratio(z: f32) -> f32 {
    let z = z.clamp(0.05, 1.0e4);
    let a = z / 4.5;
    let b = z / 0.048;
    let c = z / 0.32;
    let d = z / 1.35;
    808.0 * (1.0 + a * a) / ((1.0 + b * b) * (1.0 + c * c) * (1.0 + d * d)).sqrt()
}

/// Peak wind behind a shock of scaled distance `z` (Rankine–Hugoniot, `γ = 1.4`), m/s.
fn blast_peak_wind(z: f32) -> f32 {
    let r = blast_overpressure_ratio(z);
    (SOUND_SPEED_M_PER_S * r / 1.4) / (1.0 + 2.4 * r / 2.8).sqrt()
}

/// Kinney–Graham positive-phase duration per cube root of charge, ms/kg^(1/3).
fn blast_duration_ms(z: f32) -> f32 {
    let z = z.clamp(0.05, 400.0);
    let a = z / 0.54;
    let a2 = a * a;
    let a4 = a2 * a2;
    let a10 = a4 * a4 * a2;
    let b = z / 0.02;
    let c = z / 0.74;
    let c2 = c * c;
    let d = z / 6.9;
    980.0 * (1.0 + a10) / ((1.0 + b * b * b) * (1.0 + c2 * c2 * c2) * (1.0 + d * d).sqrt())
}

/// The tick a blast's front has passed every point it still moves.
#[must_use]
pub fn blast_spent_tick(charge_kg: f32, front_speed_m_per_s: f32, start_tick: u64, hz: f32) -> u64 {
    if front_speed_m_per_s == WIND_BLAST_DECAYING_FRONT {
        let charge_kg = charge_kg.max(1.0e-6);
        let cbrt = det_cbrt(charge_kg);
        let reach = BLAST_SPENT_SCALED_DISTANCE * cbrt;
        let phase = blast_duration_ms(BLAST_SPENT_SCALED_DISTANCE) * cbrt * 1.0e-3;
        let tail = BLAST_TAIL_PHASES * phase.max(BLAST_MIN_POSITIVE_PHASE_S);
        let seconds = BlastFront::new(charge_kg).arrival_seconds(f64::from(reach)) + f64::from(tail);
        return start_tick + (seconds * f64::from(hz.max(1.0))).ceil() as u64;
    }
    let cbrt = charge_kg.max(1.0e-6).cbrt();
    let reach = BLAST_SPENT_SCALED_DISTANCE * cbrt;
    let stretch = SOUND_SPEED_M_PER_S / front_speed_m_per_s.max(1.0);
    let tail = BLAST_TAIL_PHASES * blast_duration_ms(BLAST_SPENT_SCALED_DISTANCE) * cbrt * 1.0e-3 * stretch;
    let seconds = f64::from(reach / front_speed_m_per_s.max(1.0) + tail);
    start_tick.saturating_add((seconds * f64::from(hz.max(1.0))).ceil() as u64)
}

fn source_tick(s: &WindSourceInstance, tick: u64, hz: f32) -> Option<WindSourceTick> {
    let mut params = [0.0f32; 12];
    let kind = match s.source.kind {
        WindSourceKind::Blast {
            charge_kg,
            front_speed_m_per_s,
            start_tick,
        } => {
            if tick < start_tick || !(charge_kg > 0.0 && front_speed_m_per_s >= 0.0) {
                return None;
            }
            let seconds = (tick - start_tick) as f64 / f64::from(hz);
            if front_speed_m_per_s == WIND_BLAST_DECAYING_FRONT {
                // The slack keeps a point the front reaches exactly on a tick on that tick, the
                // rule of `BlastFront::reached`.
                let front = BlastFront::new(charge_kg);
                params[0] = front.radius(seconds + ARRIVAL_SLACK_S) as f32;
                params[1] = SOUND_SPEED_M_PER_S;
                params[2] = det_cbrt(charge_kg);
                params[3] = 1.0;
                params[4] = BLAST_MIN_POSITIVE_PHASE_S;
                return finish_source_tick(0, s.position, params);
            }
            params[0] = (seconds * f64::from(front_speed_m_per_s)) as f32;
            params[1] = front_speed_m_per_s;
            params[2] = charge_kg.cbrt();
            params[3] = SOUND_SPEED_M_PER_S / front_speed_m_per_s;
            0
        }
        WindSourceKind::Rotor { thrust_n, radius_m } => {
            let vi = WindSourceKind::rotor_induced_velocity(thrust_n, radius_m);
            if !positive(vi) {
                return None;
            }
            params[0] = vi;
            params[1] = radius_m;
            1
        }
        WindSourceKind::Vehicle {
            velocity_m_per_s,
            frontal_area_m2,
        } => {
            let speed = velocity_m_per_s.length();
            if !(speed >= 1.0 && frontal_area_m2 > 0.0) {
                return None;
            }
            params[0] = velocity_m_per_s.x;
            params[1] = velocity_m_per_s.y;
            params[2] = velocity_m_per_s.z;
            params[3] = (frontal_area_m2 / std::f32::consts::PI).sqrt();
            params[4] = 1.0 / speed;
            2
        }
        WindSourceKind::Directional {
            velocity_m_per_s,
            length_m,
            radius_m,
            soft_edge_m,
        } => {
            let speed = velocity_m_per_s.length();
            if !(speed > 0.0 && length_m > 0.0 && radius_m > 0.0) {
                return None;
            }
            params[0] = velocity_m_per_s.x;
            params[1] = velocity_m_per_s.y;
            params[2] = velocity_m_per_s.z;
            params[3] = length_m;
            params[4] = radius_m;
            params[5] = soft_edge_m.max(1.0e-3);
            params[6] = 1.0 / speed;
            3
        }
        WindSourceKind::Swirl {
            axis,
            core_radius_m,
            max_speed_m_per_s,
            radius_m,
            half_height_m,
        } => {
            let len = axis.length();
            if !(len > 0.0 && core_radius_m > 0.0 && radius_m > 0.0 && half_height_m > 0.0) {
                return None;
            }
            params[0] = axis.x / len;
            params[1] = axis.y / len;
            params[2] = axis.z / len;
            params[3] = core_radius_m;
            params[4] = max_speed_m_per_s;
            params[5] = radius_m;
            params[6] = half_height_m;
            4
        }
        WindSourceKind::Radial {
            strength_m_per_s,
            radius_m,
        } => {
            if !positive(radius_m) {
                return None;
            }
            params[0] = strength_m_per_s;
            params[1] = radius_m;
            5
        }
    };
    finish_source_tick(kind, s.position, params)
}

fn finish_source_tick(kind: u32, position: [f32; 3], params: [f32; 12]) -> Option<WindSourceTick> {
    let ok = position.iter().all(|v| v.is_finite()) && params.iter().all(|v| v.is_finite());
    ok.then_some(WindSourceTick {
        kind,
        position,
        params,
    })
}

/// Seconds a decaying front took from `dist` to `radius` (both meters, `radius ≥ dist`) at the
/// charge's cube root: `∫ dr / (c₀ M)` by three-point Gauss–Legendre. Within the pulse's tail this
/// is the shared clock's own difference to 2 % of the positive phase; `wind_field.wgsl` evaluates
/// the same expression, which is why it does not read the clock's table.
fn decaying_front_seconds(dist: f32, radius: f32, cbrt: f32) -> f32 {
    let mid = 0.5 * (dist + radius);
    let half = 0.5 * (radius - dist);
    let offset = 0.774_596_7 * half;
    let slowness = |r: f32| 1.0 / (1.0 + 2.4 * blast_overpressure_ratio(r / cbrt) / 2.8).sqrt();
    let sum = 5.0 * slowness(mid - offset) + 8.0 * slowness(mid) + 5.0 * slowness(mid + offset);
    half * sum / 9.0 / SOUND_SPEED_M_PER_S
}

/// `1` inside `edge − soft`, `0` past `edge`, a smoothstep between.
fn soft_inside(d: f32, edge: f32, soft: f32) -> f32 {
    if d <= edge - soft {
        return 1.0;
    }
    if d >= edge {
        return 0.0;
    }
    let s = (edge - d) / soft;
    s * s * (3.0 - 2.0 * s)
}

/// A source's air velocity at `p`, m/s.
fn source_velocity(s: &WindSourceTick, p: [f32; 3], ground: f32) -> [f32; 3] {
    let r = [p[0] - s.position[0], p[1] - s.position[1], p[2] - s.position[2]];
    let a = &s.params;
    match s.kind {
        0 => {
            // Blast: Friedlander pulse behind a radial front.
            let dist = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
            let behind = a[0] - dist;
            if behind.is_nan() || behind < 0.0 || dist < 1.0e-3 {
                return [0.0; 3];
            }
            let scaled = dist / a[2];
            let peak = blast_peak_wind(scaled);
            // `a[4]` is the shortest positive phase of a decaying front, 0 for a constant speed.
            let t_plus = (blast_duration_ms(scaled) * a[2] * 1.0e-3 * a[3])
                .max(1.0e-4)
                .max(a[4]);
            // Past 32 phases of sound travel the pulse is spent whatever the front's speed was (it
            // would need a mean Mach number over 8), so the travel time is not integrated there.
            let decaying = a[4] > 0.0;
            let x = if decaying && behind / a[1] <= 32.0 * t_plus {
                decaying_front_seconds(dist, a[0], a[2]) / t_plus
            } else {
                behind / a[1] / t_plus
            };
            if x > BLAST_TAIL_PHASES {
                return [0.0; 3];
            }
            // The decaying pulse moves bodies: the same bits on every machine.
            let decay = if decaying { det_exp(-x) } else { (-x).exp() };
            let u = peak * (1.0 - x) * decay / dist;
            [r[0] * u, r[1] * u, r[2] * u]
        }
        1 => {
            // Rotor: momentum-theory column, a radial wall jet within a radius of the ground.
            let (vi, radius) = (a[0], a[1]);
            let below = -r[1];
            if !positive(below) {
                return [0.0; 3];
            }
            let rho = (r[0] * r[0] + r[2] * r[2]).sqrt();
            let height = p[1] - ground;
            let g = (1.0 - height / radius).clamp(0.0, 1.0);
            let column = if rho < radius {
                soft_inside(rho, radius, 0.1 * radius)
            } else {
                0.0
            };
            let down = -vi * column * (1.0 - g);
            let radial = if rho > 1.0e-3 && g > 0.0 {
                let jet = if rho < radius {
                    rho / radius
                } else {
                    (radius / rho) * (-(rho - radius) / (4.0 * radius)).exp()
                };
                vi * jet * g / rho
            } else {
                0.0
            };
            [r[0] * radial, down, r[2] * radial]
        }
        2 => {
            // Vehicle: bow ahead, wake behind.
            let v = [a[0], a[1], a[2]];
            let (rb, inv_speed) = (a[3], a[4]);
            let along = (r[0] * v[0] + r[1] * v[1] + r[2] * v[2]) * inv_speed;
            let d2 = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] - along * along).max(0.0);
            let k = if along >= 0.0 {
                0.5 * (-along / rb).exp() * (-d2 / (rb * rb)).exp()
            } else {
                let spread = rb * (1.0 - along / (5.0 * rb));
                0.6 * (along / (10.0 * rb)).exp() * (-d2 / (spread * spread)).exp()
            };
            [v[0] * k, v[1] * k, v[2] * k]
        }
        3 => {
            // Directional: a soft-edged cylinder of constant velocity.
            let v = [a[0], a[1], a[2]];
            let (length, radius, soft, inv_speed) = (a[3], a[4], a[5], a[6]);
            let along = (r[0] * v[0] + r[1] * v[1] + r[2] * v[2]) * inv_speed;
            let d2 = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2] - along * along).max(0.0);
            let k = soft_inside(-along, 0.0, soft.min(length))
                * soft_inside(along, length, soft.min(length))
                * soft_inside(d2.sqrt(), radius, soft.min(radius));
            [v[0] * k, v[1] * k, v[2] * k]
        }
        4 => {
            // Swirl: a Rankine vortex about the axis.
            let ax = [a[0], a[1], a[2]];
            let (core, vmax, radius, half_h) = (a[3], a[4], a[5], a[6]);
            let along = r[0] * ax[0] + r[1] * ax[1] + r[2] * ax[2];
            let perp = [r[0] - ax[0] * along, r[1] - ax[1] * along, r[2] - ax[2] * along];
            let rho = (perp[0] * perp[0] + perp[1] * perp[1] + perp[2] * perp[2]).sqrt();
            if rho < 1.0e-4 {
                return [0.0; 3];
            }
            let speed = if rho < core {
                vmax * rho / core
            } else {
                vmax * core / rho
            };
            let k = speed
                * soft_inside(rho, radius, 0.2 * radius)
                * soft_inside(along.abs(), half_h, 0.2 * half_h)
                / rho;
            // Tangential direction axis × perp.
            [
                (ax[1] * perp[2] - ax[2] * perp[1]) * k,
                (ax[2] * perp[0] - ax[0] * perp[2]) * k,
                (ax[0] * perp[1] - ax[1] * perp[0]) * k,
            ]
        }
        5 => {
            // Radial push or pull, quadratic falloff.
            let (strength, radius) = (a[0], a[1]);
            let dist = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
            if !(dist > 1.0e-3 && dist < radius) {
                return [0.0; 3];
            }
            let f = 1.0 - dist / radius;
            let k = strength * f * f / dist;
            [r[0] * k, r[1] * k, r[2] * k]
        }
        _ => [0.0; 3],
    }
}

/// Canonicalizes `-0.0` to `+0.0` so tie-breaking treats signed zeros identically.
fn canonical_f32(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

/// Quantizes a world coordinate (meters) to millimeters for replay-stable tie-breaking.
fn quantize_mm(v: f32) -> i64 {
    if v.is_finite() {
        (f64::from(v) * 1_000.0).clamp(-1.0e15, 1.0e15).round() as i64
    } else {
        i64::MAX
    }
}

fn quantized_position(p: [f32; 3]) -> [i64; 3] {
    [quantize_mm(p[0]), quantize_mm(p[1]), quantize_mm(p[2])]
}

fn cmp_f32_slice(a: &[f32], b: &[f32]) -> std::cmp::Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = canonical_f32(*x).total_cmp(&canonical_f32(*y));
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn kind_discriminant(kind: &WindSourceKind) -> u8 {
    match kind {
        WindSourceKind::Blast { .. } => 0,
        WindSourceKind::Rotor { .. } => 1,
        WindSourceKind::Vehicle { .. } => 2,
        WindSourceKind::Directional { .. } => 3,
        WindSourceKind::Swirl { .. } => 4,
        WindSourceKind::Radial { .. } => 5,
    }
}

fn cmp_source_kind(a: &WindSourceKind, b: &WindSourceKind) -> std::cmp::Ordering {
    use WindSourceKind::*;
    kind_discriminant(a)
        .cmp(&kind_discriminant(b))
        .then_with(|| match (*a, *b) {
            (
                Blast {
                    charge_kg: ac,
                    front_speed_m_per_s: af,
                    start_tick: at,
                },
                Blast {
                    charge_kg: bc,
                    front_speed_m_per_s: bf,
                    start_tick: bt,
                },
            ) => at.cmp(&bt).then_with(|| cmp_f32_slice(&[ac, af], &[bc, bf])),
            (
                Rotor {
                    thrust_n: at,
                    radius_m: ar,
                },
                Rotor {
                    thrust_n: bt,
                    radius_m: br,
                },
            ) => cmp_f32_slice(&[at, ar], &[bt, br]),
            (
                Vehicle {
                    velocity_m_per_s: av,
                    frontal_area_m2: aa,
                },
                Vehicle {
                    velocity_m_per_s: bv,
                    frontal_area_m2: ba,
                },
            ) => cmp_f32_slice(&[av.x, av.y, av.z, aa], &[bv.x, bv.y, bv.z, ba]),
            (
                Directional {
                    velocity_m_per_s: av,
                    length_m: al,
                    radius_m: ar,
                    soft_edge_m: as_,
                },
                Directional {
                    velocity_m_per_s: bv,
                    length_m: bl,
                    radius_m: br,
                    soft_edge_m: bs,
                },
            ) => cmp_f32_slice(&[av.x, av.y, av.z, al, ar, as_], &[bv.x, bv.y, bv.z, bl, br, bs]),
            (
                Swirl {
                    axis: aa,
                    core_radius_m: ac,
                    max_speed_m_per_s: am,
                    radius_m: ar,
                    half_height_m: ah,
                },
                Swirl {
                    axis: ba,
                    core_radius_m: bc,
                    max_speed_m_per_s: bm,
                    radius_m: br,
                    half_height_m: bh,
                },
            ) => cmp_f32_slice(
                &[aa.x, aa.y, aa.z, ac, am, ar, ah],
                &[ba.x, ba.y, ba.z, bc, bm, br, bh],
            ),
            (
                Radial {
                    strength_m_per_s: as_,
                    radius_m: ar,
                },
                Radial {
                    strength_m_per_s: bs,
                    radius_m: br,
                },
            ) => cmp_f32_slice(&[as_, ar], &[bs, br]),
            _ => std::cmp::Ordering::Equal,
        })
}

/// Pose components read when composing an entity's current world position up its `ChildOf` chain.
pub type PoseNodeQuery<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static GlobalTransform>,
        Option<&'static ChildOf>,
    ),
>;

/// Current local-to-world transform of `entity`, composed from local [`Transform`] components up
/// its `ChildOf` chain so `FixedUpdate` systems observe spawn-frame and same-frame moves before
/// `PostUpdate` propagation runs.
///
/// An intermediate entity without a `Transform` passes its parent's frame through unchanged. If
/// the root ancestor (or a standalone entity) has no `Transform`, its [`GlobalTransform`] is used
/// as the base frame. A `ChildOf` cycle stops the walk and falls back to `entity`'s
/// `GlobalTransform` (or the identity).
#[must_use]
pub fn world_affine(entity: Entity, nodes: &PoseNodeQuery<'_, '_>) -> Affine3A {
    let Ok((entity_local, entity_global, entity_parent)) = nodes.get(entity) else {
        return Affine3A::IDENTITY;
    };
    if entity_parent.is_none() {
        return match (entity_local, entity_global) {
            (Some(t), _) => t.compute_affine(),
            (None, Some(g)) => g.0,
            (None, None) => Affine3A::IDENTITY,
        };
    }
    let mut visited: smallvec::SmallVec<[Entity; 16]> = smallvec::SmallVec::new();
    let mut locals: smallvec::SmallVec<[Transform; 16]> = smallvec::SmallVec::new();
    let mut base: Option<Affine3A> = None;
    let mut cursor = entity;
    loop {
        if visited.contains(&cursor) {
            return entity_global.map_or(Affine3A::IDENTITY, |g| g.0);
        }
        visited.push(cursor);
        let Ok((local, global, child_of)) = nodes.get(cursor) else {
            break;
        };
        if let Some(t) = local {
            locals.push(*t);
        }
        match child_of.map(ChildOf::parent) {
            Some(parent) if nodes.get(parent).is_ok() => {
                cursor = parent;
            }
            _ => {
                if local.is_none()
                    && let Some(g) = global
                {
                    base = Some(g.0);
                }
                break;
            }
        }
    }
    if locals.is_empty() && base.is_none() {
        return entity_global.map_or(Affine3A::IDENTITY, |g| g.0);
    }
    let mut world = base.unwrap_or(Affine3A::IDENTITY);
    for t in locals.iter().rev() {
        world *= t.compute_affine();
    }
    world
}

/// Current world-space translation of `entity`: the translation of [`world_affine`].
#[must_use]
pub fn world_translation(entity: Entity, nodes: &PoseNodeQuery<'_, '_>) -> Vec3 {
    Vec3::from(world_affine(entity, nodes).translation)
}

/// The sources [`advance_wind_field`] gathers: the entity and its [`WindSource`].
pub type SourceQuery<'w, 's> = Query<'w, 's, (Entity, &'static WindSource)>;

/// Sources other systems offer for this tick without a [`WindSource`] entity: the automatic
/// wakes of moving bodies (spec 141 § 5.5 `Vehicle`, ADR-11113; `regia_framework::wind_wakes`).
/// A system fills it in `FixedUpdate` before [`WindFieldAdvance`]; [`advance_wind_field`] drains
/// it and ranks these with the entity sources under the same limit.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct WindAutoSources {
    /// This tick's offered sources; ids must not collide with a [`WindSource`] entity's bits.
    pub sources: Vec<WindSourceInstance>,
}

/// `FixedUpdate`, while a [`WindField`] exists: advances the field one simulation tick, copies
/// the mean and the `Off` state from the [`SceneWind`] (no `SceneWind` is calm), gathers the
/// [`WindSource`]s and the drained [`WindAutoSources`] by priority under the tier limit,
/// despawns spent blasts and retires spent gust fronts.
pub fn advance_wind_field(
    fixed: Option<Res<FixedTime>>,
    scene: Option<Res<SceneWind>>,
    field: Option<ResMut<WindField>>,
    auto: Option<ResMut<WindAutoSources>>,
    sources: SourceQuery,
    nodes: PoseNodeQuery,
    mut commands: Commands,
) {
    let Some(mut field) = field else {
        if let Some(mut auto) = auto {
            auto.sources.clear();
        }
        return;
    };
    let _span = tracing::trace_span!("advance_wind_field").entered();
    if let Some(fixed) = fixed {
        let hz = fixed.hz as f32;
        if hz.is_finite() && hz > 0.0 && field.tick_hz != hz {
            field.tick_hz = hz;
        }
    }
    field.tick += 1;
    match scene.as_deref() {
        Some(wind) if wind.mode == SceneWindMode::Off => {
            field.off = true;
        }
        Some(wind) => {
            field.off = false;
            field.mean_m_per_s = wind.mean_m_per_s;
        }
        None => {
            field.off = false;
            field.mean_m_per_s = [0.0, 0.0];
        }
    }
    let (tick, hz) = (field.tick, field.tick_hz);
    let mut all = Vec::new();
    for (entity, source) in &sources {
        if let WindSourceKind::Blast {
            charge_kg,
            front_speed_m_per_s,
            start_tick,
        } = source.kind
            && tick > blast_spent_tick(charge_kg, front_speed_m_per_s, start_tick, hz)
        {
            commands.entity(entity).despawn();
            continue;
        }
        let position = world_translation(entity, &nodes);
        all.push(WindSourceInstance {
            id: entity.to_bits(),
            position: position.to_array(),
            source: *source,
        });
    }
    if let Some(mut auto) = auto {
        all.append(&mut auto.sources);
    }
    field.set_sources(all);
    field.retire_spent_gusts();
}

/// Registers the field's types and runs [`advance_wind_field`] in `FixedUpdate`. The field
/// itself is opt-in: insert a [`WindField`] (or call agent `wind.set_field`).
#[derive(Default)]
pub struct WindFieldPlugin;

/// The system set [`advance_wind_field`] runs in, so the weather's gust draw can follow it.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindFieldAdvance;

impl Plugin for WindFieldPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<WindSource>()
            .register_type::<WindSourceKind>()
            .register_type::<WindField>()
            .register_type::<GustFront>()
            .register_type::<RoughnessMap>()
            .init_resource::<ShelterJob>()
            .add_systems(FixedUpdate, advance_wind_field.in_set(WindFieldAdvance))
            .add_systems(Update, rebuild_wind_shelter);
    }
}

mod shelter;
pub use shelter::{
    CANOPY_CELL_DEFAULT_M, CANOPY_EDGE_SOLIDITY, CanopyMap, GEOMETRY_CELL_DEFAULT_M, HeightGrid,
    SHELTER_ENTRY_FLOATS, SHELTER_HILL_MAX, SHELTER_MIN_SPEED, SHELTER_QUIET_END_H, SHELTER_QUIET_SPEED,
    SHELTER_RECOVERY_H, SHELTER_SECTORS, SHELTER_WAKE_MAX, ShelterInputs, ShelterJob, ShelterSettings,
    ShelterTable, WindShelter, canopy_attenuation, entry_factors, rebuild_wind_shelter, sector_blend,
    sector_direction, windbreak_speed,
};

#[cfg(test)]
mod tests;
