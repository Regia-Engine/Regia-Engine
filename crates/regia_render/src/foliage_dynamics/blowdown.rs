// SPDX-License-Identifier: MPL-2.0
//! External force sources, plastic bending / flattening, and large-scale forest blowdown
//! (ADR-15928).
//!
//! Feeds external force sources into the foliage dynamics solver alongside wind:
//!
//! - **Downwash cone** ([`FoliageForceKind::DownwashCone`]): rotor wash derived from a thrust
//!   value using actuator-disk momentum theory (Leishman 2006) with linear turbulent-jet cone
//!   expansion and a ground-effect radial wall jet. Tracks a moving entity or explicit world
//!   position each fixed tick.
//! - **Radial shock front** ([`FoliageForceKind::ShockFront`]): an expanding spherical/radial
//!   ring with front speed, distance-attenuated overpressure, short Friedlander positive-phase
//!   duration, and Rankine-Hugoniot post-shock particle velocity and dynamic pressure (Kinney and
//!   Graham 1985; Glasstone and Dolan 1977).
//!
//! **Yield and permanent deformation:** bending beyond a preset's yield threshold accumulates
//! permanent per-instance root lean, flattening, and per-bone plastic angles via rate-independent
//! return mapping (Simo and Hughes 1998). Standing trees pushed past their critical overturning
//! angle tip under gravity into a felled pose pointing away from the load (Gardiner et al. 2000).
//! Grass and small herbaceous plants flatten radially. Per-instance state lives in the reflected
//! [`FoliageBlowdownState`] component (persisted with scenes and demos) and in [`BlowdownForest`]
//! snapshots for 50k-instance forests.
//!
//! **Fracture:** bending stress past a breakable species' flaw-scaled modulus of rupture snaps
//! branches or the trunk and records a [`FoliageFractureRecord`] carrying position, characteristic
//! size, mass, and species for debris spawning and break audio cues.

use std::collections::BTreeMap;

use regia_core::blast_front::{ARRIVAL_SLACK_S, BlastFront, overpressure_ratio};
use regia_core::math::{Quat, Vec3, det_cbrt, det_exp, det_powf};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};

use super::cooked::PlantDynamics;
use super::presets::{FoliagePreset, foliage_preset};
use super::runtime::{AIR_DENSITY_KG_M3, ModeTransition, zoh_transition};
use super::t0::plant_key;
use super::weather::{GRAVITY_M_S2, flaw_factor};

/// Standard sea-level atmospheric pressure, Pa.
pub const AIR_PRESSURE_PA: f32 = 101_325.0;

/// Sea-level speed of sound used in Rankine-Hugoniot shock jump relations, m/s.
pub const SHOCK_SOUND_SPEED_M_PER_S: f32 = 343.0;

/// Ratio of specific heats for dry air (`γ = 1.4`).
pub const AIR_HEAT_CAPACITY_RATIO: f32 = 1.4;

/// Maximum active external foliage force sources kept in [`FoliageForceSources`].
pub const MAX_FOLIAGE_FORCE_SOURCES: usize = 64;

/// Default rotor cone half-angle, radians (~13.8°, turbulent jet expansion).
pub const DEFAULT_DOWNWASH_HALF_ANGLE_RAD: f32 = 0.24;

/// Empirical rotor radius scale `R = DOWNWASH_RADIUS_COEFF * T^(1/3)` when radius is derived from
/// thrust alone (increasing both radius and disk loading with thrust).
pub const DOWNWASH_RADIUS_COEFF: f32 = 0.14;

/// Minimum auto-derived rotor radius, metres.
pub const DOWNWASH_MIN_RADIUS_M: f32 = 0.15;

/// Maximum auto-derived rotor radius, metres.
pub const DOWNWASH_MAX_RADIUS_M: f32 = 25.0;

/// Minimum standoff distance used in shock overpressure attenuation to avoid a singularity at
/// ground zero, metres.
pub const SHOCK_MIN_DISTANCE_M: f32 = 5.0;

/// Default reference distance where shock peak overpressure is specified, metres.
pub const DEFAULT_SHOCK_REFERENCE_DISTANCE_M: f32 = 100.0;

/// Default distance attenuation exponent for shock overpressure (`1/r^1.25`).
pub const DEFAULT_SHOCK_FALLOFF_EXPONENT: f32 = 1.25;

/// Default positive-phase duration of a radial shock front, seconds.
pub const DEFAULT_SHOCK_DURATION_S: f32 = 0.8;

/// Default Friedlander waveform decay constant `b`.
pub const DEFAULT_SHOCK_DECAY_SHAPE: f32 = 1.0;

/// Effective diffraction load fraction of incident shock overpressure on foliage crowns.
pub const SHOCK_DIFFRACTION_COEFF: f32 = 0.08;

/// Cutoff incident overpressure below which auto-bounded shock fronts are considered spent, Pa.
pub const SHOCK_SPENT_OVERPRESSURE_PA: f32 = 50.0;

/// Maximum auto-computed shock radius cutoff, metres.
pub const SHOCK_MAX_AUTO_RADIUS_M: f32 = 20_000.0;

/// Maximum permanent root lean / flattening angle, radians (~84.8°).
pub const MAX_PERMANENT_LEAN_RAD: f32 = 1.48;

/// Binary magic bytes for [`BlowdownForestSnapshot`].
pub const BLOWDOWN_SNAPSHOT_MAGIC: [u8; 4] = *b"RFBD";

/// Current version of [`BlowdownForestSnapshot`].
pub const BLOWDOWN_SNAPSHOT_VERSION: u32 = 1;

/// Salt mixed into root-plate flaw hashing so stem and root flaws are statistically independent.
const ROOT_FLAW_SALT: u64 = 0xD1B5_4A32_D192_ED03;

/// Salt mixed into limb-vs-trunk fracture selection hashing.
const LIMB_FLAW_SALT: u64 = 0x94D0_49BB_1331_11EB;

/// Kind of external foliage force source feeding the plant solver alongside wind (ADR-15928).
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum FoliageForceKind {
    /// Rotor / thruster downwash cone whose radius and induced wash derive from thrust.
    DownwashCone {
        /// Thrust magnitude, newtons (`> 0`).
        thrust_n: f32,
        /// Explicit rotor disk radius in metres; `<= 0` derives radius from `thrust_n`.
        rotor_radius_m: f32,
        /// Cone half-angle in radians (e.g. `0.24` rad ≈ 13.8°).
        cone_half_angle_rad: f32,
        /// Downwash jet direction in local/world space (normalized on evaluation; default `-Y`).
        axis: [f32; 3],
        /// Maximum axial reach in metres; `<= 0` derives reach from rotor radius.
        max_range_m: f32,
        /// Ground plane height for radial wall-jet turn near the surface, metres.
        ground_y: f32,
    },
    /// Expanding radial shock front with front speed, distance-attenuated overpressure, and short
    /// Friedlander positive-phase duration.
    ShockFront {
        /// Expanding ring front speed, m/s. A positive value is constant; `0` is the decaying
        /// front (ADR-17526) of the blast that makes `peak_overpressure_pa` at
        /// `reference_distance_m` ([`FoliageForceKind::blast_front`]).
        front_speed_m_per_s: f32,
        /// Incident peak overpressure at `reference_distance_m`, Pa (`> 0`).
        peak_overpressure_pa: f32,
        /// Distance where `peak_overpressure_pa` is defined, metres (`> 0`, default 100 m).
        reference_distance_m: f32,
        /// Power-law distance attenuation exponent (`(r_ref / r)^exponent`, default 1.25).
        falloff_exponent: f32,
        /// Positive-phase duration of the shock pulse, seconds (`> 0`).
        duration_s: f32,
        /// Friedlander decay parameter `b` (`>= 0`, default 1.0).
        decay_shape: f32,
        /// Outer cutoff radius in metres; `<= 0` derives cutoff from `SHOCK_SPENT_OVERPRESSURE_PA`.
        max_radius_m: f32,
        /// Fixed simulation tick when the front leaves its origin.
        start_tick: u64,
    },
}

impl Default for FoliageForceKind {
    fn default() -> Self {
        Self::downwash_from_thrust(5_000.0)
    }
}

impl FoliageForceKind {
    /// Constructs a downward rotor wash cone whose radius, induced velocity, and reach are derived
    /// solely from `thrust_n`.
    #[must_use]
    pub fn downwash_from_thrust(thrust_n: f32) -> Self {
        Self::DownwashCone {
            thrust_n,
            rotor_radius_m: 0.0,
            cone_half_angle_rad: DEFAULT_DOWNWASH_HALF_ANGLE_RAD,
            axis: [0.0, -1.0, 0.0],
            max_range_m: 0.0,
            ground_y: 0.0,
        }
    }

    /// Constructs a radial shock front starting at `start_tick` with default reference distance
    /// (100 m), attenuation exponent (1.25), and Friedlander decay shape (1.0).
    #[must_use]
    pub fn shock_front(
        front_speed_m_per_s: f32,
        peak_overpressure_pa: f32,
        duration_s: f32,
        start_tick: u64,
    ) -> Self {
        Self::ShockFront {
            front_speed_m_per_s,
            peak_overpressure_pa,
            reference_distance_m: DEFAULT_SHOCK_REFERENCE_DISTANCE_M,
            falloff_exponent: DEFAULT_SHOCK_FALLOFF_EXPONENT,
            duration_s,
            decay_shape: DEFAULT_SHOCK_DECAY_SHAPE,
            max_radius_m: 0.0,
            start_tick,
        }
    }

    /// Constructs the shock front of `charge_kg` of TNT (the effective free-air charge: a surface
    /// burst counts `regia_core::blast_front::SURFACE_BURST_FACTOR` times) on the blast clock the
    /// crash effects, the wind field and the camera shake read. The reference sits at 5 m/kg^(1/3),
    /// where the Kinney–Graham overpressure falls as the default exponent (1.25) out to about
    /// 40 m/kg^(1/3).
    #[must_use]
    pub fn blast_front(charge_kg: f32, duration_s: f32, start_tick: u64) -> Self {
        let reference = 5.0 * det_cbrt(charge_kg.max(0.0));
        Self::ShockFront {
            front_speed_m_per_s: 0.0,
            peak_overpressure_pa: overpressure_ratio(5.0) as f32 * AIR_PRESSURE_PA,
            reference_distance_m: reference,
            falloff_exponent: DEFAULT_SHOCK_FALLOFF_EXPONENT,
            duration_s,
            decay_shape: DEFAULT_SHOCK_DECAY_SHAPE,
            max_radius_m: 0.0,
            start_tick,
        }
    }

    /// Protocol name: `"downwash_cone"` or `"shock_front"`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::DownwashCone { .. } => "downwash_cone",
            Self::ShockFront { .. } => "shock_front",
        }
    }

    /// Effective rotor radius in metres for a thrust value and optional explicit radius.
    #[must_use]
    pub fn effective_rotor_radius(thrust_n: f32, rotor_radius_m: f32) -> f32 {
        if rotor_radius_m.is_finite() && rotor_radius_m > 0.0 {
            rotor_radius_m.clamp(DOWNWASH_MIN_RADIUS_M, 100.0)
        } else if thrust_n.is_finite() && thrust_n > 0.0 {
            (DOWNWASH_RADIUS_COEFF * thrust_n.cbrt()).clamp(DOWNWASH_MIN_RADIUS_M, DOWNWASH_MAX_RADIUS_M)
        } else {
            DOWNWASH_MIN_RADIUS_M
        }
    }

    /// Momentum-theory hover induced velocity `v_i = sqrt(T / (2 ρ π R²))`, m/s.
    #[must_use]
    pub fn downwash_induced_velocity(thrust_n: f32, rotor_radius_m: f32) -> f32 {
        if !(thrust_n.is_finite() && thrust_n > 0.0) {
            return 0.0;
        }
        let r = Self::effective_rotor_radius(thrust_n, rotor_radius_m);
        let area = std::f32::consts::PI * r * r;
        (thrust_n / (2.0 * AIR_DENSITY_KG_M3 * area)).sqrt()
    }

    /// Effective axial reach in metres for a downwash cone.
    #[must_use]
    pub fn effective_downwash_range(thrust_n: f32, rotor_radius_m: f32, max_range_m: f32) -> f32 {
        if max_range_m.is_finite() && max_range_m > 0.0 {
            max_range_m
        } else {
            let r = Self::effective_rotor_radius(thrust_n, rotor_radius_m);
            (14.0 * r).clamp(18.0, 140.0)
        }
    }

    /// The decaying blast front of a [`Self::ShockFront`]'s parameters, or `None` for a constant
    /// front speed.
    #[must_use]
    pub fn decaying_front(
        front_speed_m_per_s: f32,
        peak_overpressure_pa: f32,
        reference_distance_m: f32,
    ) -> Option<BlastFront> {
        let reference = if reference_distance_m.is_finite() && reference_distance_m > 0.0 {
            reference_distance_m
        } else {
            DEFAULT_SHOCK_REFERENCE_DISTANCE_M
        };
        (front_speed_m_per_s == 0.0).then(|| {
            BlastFront::from_overpressure(f64::from(peak_overpressure_pa / AIR_PRESSURE_PA), reference)
        })
    }

    /// Outer and inner radius of a shock front's positive phase `elapsed_s` seconds after it left
    /// its origin, metres (before the outer cutoff).
    #[must_use]
    pub fn shock_band(
        front: Option<&BlastFront>,
        front_speed_m_per_s: f32,
        elapsed_s: f32,
        duration_s: f32,
    ) -> (f32, f32) {
        match front {
            None => {
                let outer = front_speed_m_per_s * elapsed_s;
                (outer, (outer - front_speed_m_per_s * duration_s).max(0.0))
            }
            Some(front) => (
                front.radius(f64::from(elapsed_s) + ARRIVAL_SLACK_S) as f32,
                front.radius(f64::from(elapsed_s) - f64::from(duration_s)) as f32,
            ),
        }
    }

    /// Effective outer cutoff radius in metres for a shock front.
    #[must_use]
    pub fn effective_shock_max_radius(
        peak_overpressure_pa: f32,
        reference_distance_m: f32,
        falloff_exponent: f32,
        max_radius_m: f32,
    ) -> f32 {
        if max_radius_m.is_finite() && max_radius_m > 0.0 {
            return max_radius_m;
        }
        if !(peak_overpressure_pa.is_finite() && peak_overpressure_pa > SHOCK_SPENT_OVERPRESSURE_PA) {
            return SHOCK_MIN_DISTANCE_M;
        }
        let r_ref = if reference_distance_m.is_finite() && reference_distance_m > 0.0 {
            reference_distance_m
        } else {
            DEFAULT_SHOCK_REFERENCE_DISTANCE_M
        };
        let exp = if falloff_exponent.is_finite() && falloff_exponent > 0.1 {
            falloff_exponent
        } else {
            DEFAULT_SHOCK_FALLOFF_EXPONENT
        };
        let ratio = (peak_overpressure_pa / SHOCK_SPENT_OVERPRESSURE_PA).powf(1.0 / exp);
        (r_ref * ratio).clamp(SHOCK_MIN_DISTANCE_M, SHOCK_MAX_AUTO_RADIUS_M)
    }
}

/// ECS component attaching an external foliage force source to a moving entity (e.g. a rotorcraft,
/// drone, or detonation marker). Saved with scenes via reflection.
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct FoliageForceSource {
    /// Downwash cone or shock front parameters.
    pub kind: FoliageForceKind,
    /// Whether this source is active.
    pub enabled: bool,
    /// When true and `kind` is `DownwashCone`, rotate `axis` by the entity's world orientation.
    pub orient_with_entity: bool,
}

impl Default for FoliageForceSource {
    fn default() -> Self {
        Self {
            kind: FoliageForceKind::default(),
            enabled: true,
            orient_with_entity: true,
        }
    }
}

/// One resolved external force source evaluated by the plant solver on the current tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FoliageForceSourceEntry {
    /// Stable source identifier (agent-assigned id or entity bits).
    pub id: u64,
    /// Current world-space origin, metres.
    pub position: [f32; 3],
    /// Optional entity whose transform updates `position` (and cone axis when enabled) each tick.
    pub follow_entity: Option<Entity>,
    /// When `follow_entity` is set on a downwash cone, rotate `axis` by the followed entity's
    /// orientation.
    pub orient_with_entity: bool,
    /// Local axis stored before entity rotation so following an entity never accumulates drift.
    pub local_axis: [f32; 3],
    /// Active force parameters.
    pub kind: FoliageForceKind,
    /// Whether this source contributes to sampling.
    pub enabled: bool,
    /// True when mirrored automatically from an entity's [`FoliageForceSource`] component.
    pub from_component: bool,
}

/// Combined external force sample at one world point on a tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ForceSample {
    /// External airflow velocity (downwash + shock particle velocity), m/s.
    pub velocity: [f32; 3],
    /// Instantaneous incident shock overpressure, Pa (`0` outside shock fronts).
    pub overpressure_pa: f32,
    /// Shock blast excess pressure vector (un-streamlined dynamic pressure excess + diffraction
    /// overpressure), Pa, pointing radially outward from each active shock front.
    pub blast_pressure_pa: [f32; 3],
}

/// Precomputed parameters for a single downwash cone on the current tick.
#[derive(Clone, Copy, Debug)]
struct DownwashPrepared {
    origin: [f32; 3],
    max_r2: f32,
    axis: [f32; 3],
    r0: f32,
    tan_half: f32,
    sin_half: f32,
    v0: f32,
    max_range: f32,
    ground_y: f32,
}

impl DownwashPrepared {
    #[inline]
    fn eval(&self, rel: [f32; 3], point_y: f32) -> [f32; 3] {
        let axis = self.axis;
        let z = rel[0] * axis[0] + rel[1] * axis[1] + rel[2] * axis[2];
        if !(z > 0.0 && z < self.max_range) {
            return [0.0; 3];
        }
        let rx = rel[0] - axis[0] * z;
        let ry = rel[1] - axis[1] * z;
        let rz = rel[2] - axis[2] * z;
        let rho = (rx * rx + ry * ry + rz * rz).sqrt();
        let r_cone = self.r0 + z * self.tan_half;
        let w_z = smooth_inside(z, self.max_range, 0.25 * self.max_range);
        let vc = self.v0 * (self.r0 / r_cone);

        // Core downwash cone: Gaussian profile with smooth cutoff at 2 * R(z).
        let w_cone = if rho < 2.0 * r_cone {
            let rn = rho / r_cone;
            (-rn * rn).exp() * smooth_inside(rho, 2.0 * r_cone, 0.4 * r_cone)
        } else {
            0.0
        };

        // Ground-effect radial wall jet when cone points downward near the ground plane.
        let h = point_y - self.ground_y;
        let g = if axis[1] < -0.1 && h >= 0.0 {
            let h_wall = (1.5 * r_cone).max(1.5);
            (1.0 - h / h_wall).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let w_jet = if rho > 1.0e-3 && g > 0.0 && rho < 4.5 * r_cone {
            let core = if rho < r_cone {
                rho / r_cone
            } else {
                (r_cone / rho) * (-(rho - r_cone) / (2.5 * r_cone)).exp()
            };
            core * smooth_inside(rho, 4.5 * r_cone, 0.5 * r_cone)
        } else {
            0.0
        };

        let v_axial = vc * w_cone * (1.0 - 0.65 * g) * w_z;
        let v_radial = vc * (0.28 * w_cone * self.sin_half + 0.85 * w_jet * g) * w_z;
        let radial_scale = if rho > 1.0e-4 { v_radial / rho } else { 0.0 };

        [
            axis[0] * v_axial + rx * radial_scale,
            axis[1] * v_axial + ry * radial_scale,
            axis[2] * v_axial + rz * radial_scale,
        ]
    }
}

/// Active radial shock front slice on the current tick, for terrain grass flattening.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShockStamp {
    /// World-space shock origin, metres.
    pub origin: [f32; 3],
    /// Trailing edge radius of the positive-phase ring, metres.
    pub r_inner_m: f32,
    /// Leading shock front radius, metres.
    pub r_outer_m: f32,
    /// Incident overpressure at the leading front edge, Pa.
    pub front_overpressure_pa: f32,
}

/// Active downwash ground footprint on the current tick, for terrain grass flattening.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DownwashFootprint {
    /// Ground-intersection horizontal center `[x, z]`, metres.
    pub center_xz: [f32; 2],
    /// Characteristic ground wash radius, metres.
    pub radius_m: f32,
    /// Ground-level jet speed at the footprint ring, m/s.
    pub speed_m_per_s: f32,
}

/// Broad-phase bounds of an active source for fast O(1) rejection on 50k-instance forests.
#[derive(Clone, Copy, Debug)]
enum SourceBroadphase {
    Downwash(DownwashPrepared),
    Shock {
        origin: [f32; 3],
        r_inner: f32,
        r_outer: f32,
        r_inner2: f32,
        r_outer2: f32,
        front_speed: f32,
        front: Option<BlastFront>,
        peak_overpressure: f32,
        r_ref: f32,
        falloff: f32,
        duration_s: f32,
        decay_shape: f32,
        elapsed_s: f32,
    },
}

/// Pre-resolved tick snapshot of [`FoliageForceSources`] for zero-allocation batch evaluation.
#[derive(Clone, Debug, Default)]
pub struct PreparedForceFrame {
    sources: Vec<SourceBroadphase>,
}

impl PreparedForceFrame {
    /// True when no active external source has nonzero support on this tick.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// Conservative broadphase test: true when any prepared source's active support overlaps
    /// the sphere `(center, radius)`.
    #[inline]
    #[must_use]
    pub fn affects_sphere(&self, center: [f32; 3], radius: f32) -> bool {
        let pad = radius.max(0.0);
        for src in &self.sources {
            match *src {
                SourceBroadphase::Downwash(d) => {
                    let dx = center[0] - d.origin[0];
                    let dy = center[1] - d.origin[1];
                    let dz = center[2] - d.origin[2];
                    let hi = d.max_r2.sqrt() + pad;
                    if dx * dx + dy * dy + dz * dz <= hi * hi {
                        return true;
                    }
                }
                SourceBroadphase::Shock {
                    origin,
                    r_inner,
                    r_outer,
                    ..
                } => {
                    let dx = center[0] - origin[0];
                    let dy = center[1] - origin[1];
                    let dz = center[2] - origin[2];
                    let d2 = dx * dx + dy * dy + dz * dz;
                    let hi = r_outer + pad;
                    if d2 > hi * hi {
                        continue;
                    }
                    let lo = (r_inner - pad).max(0.0);
                    if lo <= 0.0 || d2 >= lo * lo {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Active shock front rings `(origin, r_inner, r_outer)` on this tick.
    pub fn shock_rings(&self) -> impl Iterator<Item = ([f32; 3], f32, f32)> + '_ {
        self.sources.iter().filter_map(|s| match *s {
            SourceBroadphase::Shock {
                origin,
                r_inner,
                r_outer,
                ..
            } => Some((origin, r_inner, r_outer)),
            SourceBroadphase::Downwash(_) => None,
        })
    }

    /// Active shock front rings with their leading-edge overpressure, for terrain grass flattening.
    pub fn shock_stamps(&self) -> impl Iterator<Item = ShockStamp> + '_ {
        self.sources.iter().filter_map(|s| match *s {
            SourceBroadphase::Shock {
                origin,
                r_inner,
                r_outer,
                peak_overpressure,
                r_ref,
                falloff,
                ..
            } => {
                let atten = (r_ref / r_outer.max(SHOCK_MIN_DISTANCE_M)).powf(falloff);
                Some(ShockStamp {
                    origin,
                    r_inner_m: r_inner,
                    r_outer_m: r_outer,
                    front_overpressure_pa: peak_overpressure * atten,
                })
            }
            SourceBroadphase::Downwash(_) => None,
        })
    }

    /// Active ground-intersecting downwash footprints on this tick, for terrain grass bending.
    pub fn downwash_footprints(&self) -> impl Iterator<Item = DownwashFootprint> + '_ {
        self.sources.iter().filter_map(|s| match *s {
            SourceBroadphase::Downwash(d) => {
                if d.axis[1] >= -0.1 {
                    return None;
                }
                let h = d.origin[1] - d.ground_y;
                if !h.is_finite() || h <= 0.0 {
                    return None;
                }
                let z = h / (-d.axis[1]);
                if z >= d.max_range {
                    return None;
                }
                let cx = d.origin[0] + d.axis[0] * z;
                let cz = d.origin[2] + d.axis[2] * z;
                let r_cone = d.r0 + z * d.tan_half;
                let w_z = smooth_inside(z, d.max_range, 0.25 * d.max_range);
                let speed = d.v0 * (d.r0 / r_cone) * w_z;
                if !(speed.is_finite() && speed > 0.5) {
                    return None;
                }
                Some(DownwashFootprint {
                    center_xz: [cx, cz],
                    radius_m: 2.2 * r_cone,
                    speed_m_per_s: speed,
                })
            }
            SourceBroadphase::Shock { .. } => None,
        })
    }

    /// Evaluates all prepared external sources at world point `pos`.
    #[inline]
    #[must_use]
    pub fn sample(&self, pos: [f32; 3]) -> ForceSample {
        let mut out = ForceSample::default();
        for src in &self.sources {
            match *src {
                SourceBroadphase::Downwash(d) => {
                    let dx = pos[0] - d.origin[0];
                    let dy = pos[1] - d.origin[1];
                    let dz = pos[2] - d.origin[2];
                    if dx * dx + dy * dy + dz * dz > d.max_r2 {
                        continue;
                    }
                    let v = d.eval([dx, dy, dz], pos[1]);
                    out.velocity[0] += v[0];
                    out.velocity[1] += v[1];
                    out.velocity[2] += v[2];
                }
                SourceBroadphase::Shock {
                    origin,
                    r_inner,
                    r_outer,
                    r_inner2,
                    r_outer2,
                    front_speed,
                    front,
                    peak_overpressure,
                    r_ref,
                    falloff,
                    duration_s,
                    decay_shape,
                    elapsed_s,
                } => {
                    let dx = pos[0] - origin[0];
                    let dy = pos[1] - origin[1];
                    let dz = pos[2] - origin[2];
                    let d2 = dx * dx + dy * dy + dz * dz;
                    if d2 > r_outer2 || (r_inner > 0.0 && d2 < r_inner2) || d2 < 1.0e-6 {
                        continue;
                    }
                    let dist = d2.sqrt();
                    if dist > r_outer || dist < r_inner {
                        continue;
                    }
                    let tau = match &front {
                        None => elapsed_s - dist / front_speed,
                        Some(front) => {
                            (f64::from(elapsed_s) - front.arrival_seconds(f64::from(dist)) + ARRIVAL_SLACK_S)
                                as f32
                        }
                    };
                    if !(0.0..=duration_s).contains(&tau) {
                        continue;
                    }
                    let u = tau / duration_s;
                    let ratio = r_ref / dist.max(SHOCK_MIN_DISTANCE_M);
                    // The decaying front is the same bits on every machine: it fells trees.
                    let (decay, atten) = if front.is_some() {
                        (det_exp(-decay_shape * u), det_powf(ratio, falloff))
                    } else {
                        ((-decay_shape * u).exp(), ratio.powf(falloff))
                    };
                    let pulse = (1.0 - u) * decay;
                    let dp = peak_overpressure * atten * pulse;
                    if !(dp.is_finite() && dp > 0.0) {
                        continue;
                    }
                    let (u_eff, q_dyn) = rankine_hugoniot_wind_and_q(dp);
                    let inv_d = 1.0 / dist;
                    let dir = [dx * inv_d, dy * inv_d, dz * inv_d];
                    out.velocity[0] += dir[0] * u_eff;
                    out.velocity[1] += dir[1] * u_eff;
                    out.velocity[2] += dir[2] * u_eff;
                    out.overpressure_pa += dp;
                    // Combined dynamic + diffraction pressure load in Pa along outward radial axis.
                    let p_blast = q_dyn + SHOCK_DIFFRACTION_COEFF * dp;
                    out.blast_pressure_pa[0] += dir[0] * p_blast;
                    out.blast_pressure_pa[1] += dir[1] * p_blast;
                    out.blast_pressure_pa[2] += dir[2] * p_blast;
                }
            }
        }
        out
    }
}

/// Rankine-Hugoniot effective post-shock particle velocity `u_eff = u_s * sqrt(ρ_s / ρ_0)` (m/s)
/// and exact dynamic pressure `q_s = (5/2) Δp² / (7 P_0 + Δp)` (Pa) for incident overpressure
/// `overpressure_pa` in standard air (`γ = 1.4`).
#[inline]
#[must_use]
pub fn rankine_hugoniot_wind_and_q(overpressure_pa: f32) -> (f32, f32) {
    if !(overpressure_pa.is_finite() && overpressure_pa > 0.0) {
        return (0.0, 0.0);
    }
    let pr = overpressure_pa / AIR_PRESSURE_PA;
    let u_s = (SHOCK_SOUND_SPEED_M_PER_S * pr / AIR_HEAT_CAPACITY_RATIO) / (1.0 + (6.0 / 7.0) * pr).sqrt();
    let rho_ratio = (1.0 + (6.0 / 7.0) * pr) / (1.0 + (1.0 / 7.0) * pr);
    let u_eff = u_s * rho_ratio.sqrt();
    let q_dyn = 2.5 * overpressure_pa * overpressure_pa / (7.0 * AIR_PRESSURE_PA + overpressure_pa);
    (u_eff, q_dyn)
}

#[inline]
fn smooth_inside(d: f32, edge: f32, soft: f32) -> f32 {
    if d <= edge - soft {
        return 1.0;
    }
    if d >= edge || soft <= 0.0 {
        return 0.0;
    }
    let s = (edge - d) / soft;
    s * s * (3.0 - 2.0 * s)
}

#[inline]
fn normalize_axis(axis: [f32; 3]) -> [f32; 3] {
    let l2 = axis[0] * axis[0] + axis[1] * axis[1] + axis[2] * axis[2];
    if l2.is_finite() && l2 > 1.0e-12 {
        let inv = 1.0 / l2.sqrt();
        [axis[0] * inv, axis[1] * inv, axis[2] * inv]
    } else {
        [0.0, -1.0, 0.0]
    }
}

/// ECS resource holding all active external foliage force sources (explicitly added sources plus
/// sources mirrored from [`FoliageForceSource`] components).
#[derive(Resource, Clone, Debug, Default)]
pub struct FoliageForceSources {
    next_id: u64,
    entries: BTreeMap<u64, FoliageForceSourceEntry>,
}

impl FoliageForceSources {
    /// Adds a manual (or entity-following) external force source and returns its stable id.
    ///
    /// Returns `None` if [`MAX_FOLIAGE_FORCE_SOURCES`] sources are already registered.
    pub fn add(
        &mut self,
        position: [f32; 3],
        kind: FoliageForceKind,
        follow_entity: Option<Entity>,
    ) -> Option<u64> {
        if self.entries.len() >= MAX_FOLIAGE_FORCE_SOURCES {
            return None;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        while self.entries.contains_key(&self.next_id) {
            self.next_id = self.next_id.wrapping_add(1).max(1);
        }
        let id = self.next_id;
        let local_axis = match kind {
            FoliageForceKind::DownwashCone { axis, .. } => normalize_axis(axis),
            FoliageForceKind::ShockFront { .. } => [0.0, -1.0, 0.0],
        };
        self.entries.insert(
            id,
            FoliageForceSourceEntry {
                id,
                position,
                follow_entity,
                orient_with_entity: follow_entity.is_some(),
                local_axis,
                kind,
                enabled: true,
                from_component: false,
            },
        );
        Some(id)
    }

    /// Removes the source with `id`; returns `true` when it existed.
    pub fn remove(&mut self, id: u64) -> bool {
        self.entries.remove(&id).is_some()
    }

    /// Updates a manual source's world position in place. Returns `true` when found.
    pub fn set_position(&mut self, id: u64, position: [f32; 3]) -> bool {
        let Some(entry) = self.entries.get_mut(&id) else {
            return false;
        };
        entry.position = position;
        true
    }

    /// Returns the source with `id`, if registered.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<&FoliageForceSourceEntry> {
        self.entries.get(&id)
    }

    /// Returns a mutable reference to the source with `id`, if registered.
    pub fn get_mut(&mut self, id: u64) -> Option<&mut FoliageForceSourceEntry> {
        self.entries.get_mut(&id)
    }

    /// Iterates over all sources in deterministic id order.
    pub fn iter(&self) -> impl Iterator<Item = &FoliageForceSourceEntry> {
        self.entries.values()
    }

    /// Number of registered sources.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no external force source is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Clears all sources (manual and mirrored).
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Synchronizes component-backed [`FoliageForceSource`] entities and updates `follow_entity`
    /// transforms from a lookup closure returning `(world_position, world_rotation)` for an entity.
    pub fn sync_entities(
        &mut self,
        component_sources: impl IntoIterator<Item = (Entity, [f32; 3], Quat, FoliageForceSource)>,
        lookup_pose: impl Fn(Entity) -> Option<([f32; 3], Quat)>,
    ) {
        // Remove stale component-mirrored entries before re-inserting live ones.
        self.entries.retain(|_, e| !e.from_component);

        // Update manual entries that follow a moving entity.
        for entry in self.entries.values_mut() {
            if let Some(target) = entry.follow_entity
                && let Some((pos, rot)) = lookup_pose(target)
            {
                entry.position = pos;
                if entry.orient_with_entity
                    && let FoliageForceKind::DownwashCone { axis, .. } = &mut entry.kind
                {
                    let rotated = rot * Vec3::from_array(entry.local_axis);
                    *axis = normalize_axis(rotated.to_array());
                }
            }
        }

        // Insert component-backed sources using entity bits with high bit set to avoid manual id
        // collisions.
        for (entity, pos, rot, comp) in component_sources {
            if self.entries.len() >= MAX_FOLIAGE_FORCE_SOURCES {
                break;
            }
            let id = entity.to_bits() | (1u64 << 63);
            let mut kind = comp.kind;
            let local_axis = match &mut kind {
                FoliageForceKind::DownwashCone { axis, .. } => {
                    let base = normalize_axis(*axis);
                    if comp.orient_with_entity {
                        *axis = normalize_axis((rot * Vec3::from_array(base)).to_array());
                    } else {
                        *axis = base;
                    }
                    base
                }
                FoliageForceKind::ShockFront { .. } => [0.0, -1.0, 0.0],
            };
            self.entries.insert(
                id,
                FoliageForceSourceEntry {
                    id,
                    position: pos,
                    follow_entity: Some(entity),
                    orient_with_entity: comp.orient_with_entity,
                    local_axis,
                    kind,
                    enabled: comp.enabled,
                    from_component: true,
                },
            );
        }
    }

    /// Precomputes broad-phase bounds and tick constants for zero-allocation evaluation across
    /// many plants on `tick` at rate `hz`.
    #[must_use]
    pub fn prepare(&self, tick: u64, hz: f32) -> PreparedForceFrame {
        let hz = if hz.is_finite() && hz > 0.0 { hz } else { 60.0 };
        let mut sources = Vec::with_capacity(self.entries.len());
        for entry in self.entries.values() {
            if !entry.enabled || !entry.position.iter().all(|v| v.is_finite()) {
                continue;
            }
            match entry.kind {
                FoliageForceKind::DownwashCone {
                    thrust_n,
                    rotor_radius_m,
                    cone_half_angle_rad,
                    axis,
                    max_range_m,
                    ground_y,
                } => {
                    let vi = FoliageForceKind::downwash_induced_velocity(thrust_n, rotor_radius_m);
                    if !(vi > 0.0 && vi.is_finite()) {
                        continue;
                    }
                    let r0 = FoliageForceKind::effective_rotor_radius(thrust_n, rotor_radius_m);
                    let half = if cone_half_angle_rad.is_finite() {
                        cone_half_angle_rad.clamp(0.01, 1.2)
                    } else {
                        DEFAULT_DOWNWASH_HALF_ANGLE_RAD
                    };
                    let max_range =
                        FoliageForceKind::effective_downwash_range(thrust_n, rotor_radius_m, max_range_m);
                    let tan_half = half.tan();
                    let r_far = r0 + max_range * tan_half;
                    let bound_r = max_range.hypot(4.5 * r_far);
                    sources.push(SourceBroadphase::Downwash(DownwashPrepared {
                        origin: entry.position,
                        max_r2: bound_r * bound_r,
                        axis: normalize_axis(axis),
                        r0,
                        tan_half,
                        sin_half: half.sin(),
                        v0: 2.0 * vi,
                        max_range,
                        ground_y: if ground_y.is_finite() { ground_y } else { 0.0 },
                    }));
                }
                FoliageForceKind::ShockFront {
                    front_speed_m_per_s,
                    peak_overpressure_pa,
                    reference_distance_m,
                    falloff_exponent,
                    duration_s,
                    decay_shape,
                    max_radius_m,
                    start_tick,
                } => {
                    if tick < start_tick
                        || !(front_speed_m_per_s.is_finite() && front_speed_m_per_s >= 0.0)
                        || !(peak_overpressure_pa.is_finite() && peak_overpressure_pa > 0.0)
                        || !(duration_s.is_finite() && duration_s > 0.0)
                    {
                        continue;
                    }
                    let elapsed_s = ((tick - start_tick) as f64 / f64::from(hz)) as f32;
                    let r_max = FoliageForceKind::effective_shock_max_radius(
                        peak_overpressure_pa,
                        reference_distance_m,
                        falloff_exponent,
                        max_radius_m,
                    );
                    let front = FoliageForceKind::decaying_front(
                        front_speed_m_per_s,
                        peak_overpressure_pa,
                        reference_distance_m,
                    );
                    let (r_outer_raw, r_inner) = FoliageForceKind::shock_band(
                        front.as_ref(),
                        front_speed_m_per_s,
                        elapsed_s,
                        duration_s,
                    );
                    if r_inner > r_max || r_outer_raw <= 0.0 {
                        continue;
                    }
                    let r_outer = r_outer_raw.min(r_max);
                    let r_ref = if reference_distance_m.is_finite() && reference_distance_m > 0.0 {
                        reference_distance_m
                    } else {
                        DEFAULT_SHOCK_REFERENCE_DISTANCE_M
                    };
                    let falloff = if falloff_exponent.is_finite() && falloff_exponent > 0.0 {
                        falloff_exponent
                    } else {
                        DEFAULT_SHOCK_FALLOFF_EXPONENT
                    };
                    let decay = if decay_shape.is_finite() && decay_shape >= 0.0 {
                        decay_shape
                    } else {
                        DEFAULT_SHOCK_DECAY_SHAPE
                    };
                    sources.push(SourceBroadphase::Shock {
                        origin: entry.position,
                        r_inner,
                        r_outer,
                        r_inner2: r_inner * r_inner,
                        r_outer2: r_outer * r_outer,
                        front_speed: front_speed_m_per_s,
                        front,
                        peak_overpressure: peak_overpressure_pa,
                        r_ref,
                        falloff,
                        duration_s,
                        decay_shape: decay,
                        elapsed_s,
                    });
                }
            }
        }
        PreparedForceFrame { sources }
    }

    /// Evaluates all active external sources at `position` on fixed tick `tick` at rate `hz`.
    #[must_use]
    pub fn sample(&self, position: [f32; 3], tick: u64, hz: f32) -> ForceSample {
        self.prepare(tick, hz).sample(position)
    }
}

/// Yield, permanent-lean, overturning, and fracture thresholds for one preset (ADR-15928).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlowdownParams {
    /// Stress ratio (`σ / MOR`) past which permanent plastic yielding begins (green wood ~0.55).
    pub yield_stress_ratio: f32,
    /// Elastic bend angle (radians) past which herbaceous/small stems or limbs accumulate
    /// permanent bend.
    pub yield_angle_rad: f32,
    /// Critical root-plate lean angle (radians) past which a tall tree overturns under gravity
    /// into a felled pose (`0` disables gravity felling for grass/shrubs).
    pub overturn_angle_rad: f32,
    /// Maximum permanent lean / flattening angle, radians (e.g. `1.48` rad ≈ 85°).
    pub max_lean_rad: f32,
    /// Return-mapping plastic retention fraction (`0..=1`) applied to excess bend past yield.
    pub plastic_fraction: f32,
    /// Root anchorage moment relative to trunk rupture moment (`M_root / M_rupture`): values near
    /// `0.9` cause a forest under a blowdown shock front to split naturally between snapped trunks
    /// and radially felled trees based on each instance's seeded flaws.
    pub root_strength_ratio: f32,
    /// Per-limb elastic angle threshold (radians) past which individual branches keep a permanent
    /// bend.
    pub limb_yield_angle_rad: f32,
    /// True for grass and low herbaceous plants that flatten rather than snap or fell like timber.
    pub herbaceous: bool,
}

impl Default for BlowdownParams {
    fn default() -> Self {
        Self {
            yield_stress_ratio: 0.58,
            yield_angle_rad: 0.28,
            overturn_angle_rad: 0.34,
            max_lean_rad: MAX_PERMANENT_LEAN_RAD,
            plastic_fraction: 0.72,
            root_strength_ratio: 0.92,
            limb_yield_angle_rad: 0.30,
            herbaceous: false,
        }
    }
}

/// Blowdown yield and overturning constants for foliage preset `name`.
#[must_use]
pub fn blowdown_params(name: &str) -> BlowdownParams {
    let d = BlowdownParams::default();
    match name {
        "grass_clump" | "fern" | "crop" => BlowdownParams {
            yield_stress_ratio: 0.35,
            yield_angle_rad: 0.32,
            overturn_angle_rad: 0.0,
            max_lean_rad: 1.48,
            plastic_fraction: 0.88,
            root_strength_ratio: 0.35,
            limb_yield_angle_rad: 0.32,
            herbaceous: true,
        },
        "reed" => BlowdownParams {
            yield_stress_ratio: 0.40,
            yield_angle_rad: 0.38,
            overturn_angle_rad: 0.0,
            max_lean_rad: 1.45,
            plastic_fraction: 0.85,
            root_strength_ratio: 0.45,
            limb_yield_angle_rad: 0.38,
            herbaceous: true,
        },
        "shrub" | "dense_shrub" => BlowdownParams {
            yield_stress_ratio: 0.48,
            yield_angle_rad: 0.36,
            overturn_angle_rad: 0.0,
            max_lean_rad: 1.38,
            plastic_fraction: 0.78,
            root_strength_ratio: 0.65,
            limb_yield_angle_rad: 0.34,
            herbaceous: true,
        },
        "conifer" => BlowdownParams {
            yield_stress_ratio: 0.56,
            yield_angle_rad: 0.14,
            overturn_angle_rad: 0.30,
            max_lean_rad: 1.46,
            plastic_fraction: 0.70,
            root_strength_ratio: 0.90,
            limb_yield_angle_rad: 0.26,
            herbaceous: false,
        },
        "broadleaf_tree" | "broadleaf_sapling" | "palm" => BlowdownParams {
            yield_stress_ratio: 0.60,
            yield_angle_rad: 0.16,
            overturn_angle_rad: 0.32,
            max_lean_rad: 1.45,
            plastic_fraction: 0.68,
            root_strength_ratio: 0.94,
            limb_yield_angle_rad: 0.28,
            herbaceous: false,
        },
        "dead_tree" => BlowdownParams {
            yield_stress_ratio: 0.70,
            yield_angle_rad: 0.12,
            overturn_angle_rad: 0.28,
            max_lean_rad: 1.46,
            plastic_fraction: 0.60,
            root_strength_ratio: 1.15,
            limb_yield_angle_rad: 0.20,
            herbaceous: false,
        },
        _ => d,
    }
}

/// Optional per-entity override for [`BlowdownParams`] (saved with scenes via reflection).
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct FoliageBlowdownOverride {
    /// Multiplier on stem rupture strength (`1.0` default; `< 1.0` snaps earlier).
    pub stem_strength_scale: f32,
    /// Multiplier on root-plate anchorage (`1.0` default; `< 1.0` fells earlier).
    pub root_strength_scale: f32,
    /// Multiplier on plastic yield threshold (`1.0` default).
    pub yield_scale: f32,
}

impl Default for FoliageBlowdownOverride {
    fn default() -> Self {
        Self {
            stem_strength_scale: 1.0,
            root_strength_scale: 1.0,
            yield_scale: 1.0,
        }
    }
}

/// Deterministic root-plate flaw factor in [`super::weather::FLAW_RANGE`], independent of the stem flaw factor.
#[must_use]
pub fn root_flaw_factor(seed: u64, instance_key: u64) -> f32 {
    flaw_factor(seed ^ ROOT_FLAW_SALT, instance_key)
}

/// Deterministic unit `[0, 1)` draw for secondary fracture branching decisions.
#[must_use]
pub fn fracture_unit(seed: u64, instance_key: u64) -> f32 {
    let mut x = (seed ^ LIMB_FLAW_SALT) ^ instance_key.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 40) as f32 / (1u64 << 24) as f32
}

/// Converts a horizontal permanent lean vector `lean_xz` (direction = azimuth toward which the
/// stem top leans, magnitude = tilt angle in radians) into a root tilt quaternion `[x, y, z, w]`
/// rotating `+Y` toward `[dx, 0, dz]` about `Y × d = [dz, 0, -dx]`.
#[must_use]
pub fn lean_xz_to_quat(lean_xz: [f32; 2]) -> [f32; 4] {
    let angle = lean_xz[0].hypot(lean_xz[1]);
    if !(angle.is_finite() && angle > 1.0e-6) {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let dx = lean_xz[0] / angle;
    let dz = lean_xz[1] / angle;
    let half = 0.5 * angle;
    let s = half.sin();
    // Axis = Y × (dx, 0, dz) = (dz, 0, -dx).
    [dz * s, 0.0, -dx * s, half.cos()]
}

/// Per-instance permanent bend, flattening, and fracture state (ADR-15928).
///
/// Reflected and serialized so scene and demo saves preserve aftermath blowdown without rerunning
/// the forces that caused it.
#[derive(Component, Reflect, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[reflect(Component, Default)]
pub struct FoliageBlowdownState {
    /// Permanent root-plate lean vector `[lx, lz]` in horizontal object space, radians:
    /// magnitude is tilt angle from vertical, unit vector is the lean azimuth.
    pub root_lean_xz: [f32; 2],
    /// Normalized flattening ratio in `0.0..=1.0` (`|root_lean_xz| / max_lean_rad`).
    pub flatten: f32,
    /// True once a tree overturned past critical root stability and felled.
    pub felled: bool,
    /// Current gravity-driven felling angular speed, rad/s (0 once at rest on the ground).
    pub fall_rate_rad_s: f32,
    /// Per-bone permanent plastic bend angles `(a0, a1)` in radians (empty until a limb yields).
    pub bone_plastic: Vec<[f32; 2]>,
    /// Sorted indices of bones hidden by fracture.
    pub fractured_bones: Vec<u16>,
    /// Bone indices where fracture cuts occurred (roots of detached subtrees).
    pub fracture_joints: Vec<u16>,
    /// True when the trunk itself fractured.
    pub trunk_fractured: bool,
    /// Peak bending stress ratio (`σ / MOR`) observed so far.
    pub peak_stress_ratio: f32,
    /// Latest total bend angle magnitude (elastic + plastic), radians.
    pub current_bend_rad: f32,
}

impl FoliageBlowdownState {
    /// Magnitude of the permanent root lean, radians.
    #[must_use]
    pub fn lean_angle_rad(&self) -> f32 {
        self.root_lean_xz[0].hypot(self.root_lean_xz[1])
    }

    /// Unit horizontal direction `[dx, dz]` the plant leans toward (`[0, 0]` when upright).
    #[must_use]
    pub fn lean_direction_xz(&self) -> [f32; 2] {
        let len = self.lean_angle_rad();
        if len > 1.0e-6 {
            [self.root_lean_xz[0] / len, self.root_lean_xz[1] / len]
        } else {
            [0.0, 0.0]
        }
    }

    /// Root tilt quaternion `[x, y, z, w]` representing `root_lean_xz`.
    #[must_use]
    pub fn root_tilt_quat(&self) -> [f32; 4] {
        lean_xz_to_quat(self.root_lean_xz)
    }

    /// True if any plastic lean, limb bend, flattening, felling, or fracture has occurred.
    #[must_use]
    pub fn is_damaged(&self) -> bool {
        self.lean_angle_rad() > 1.0e-5
            || self.flatten > 1.0e-5
            || self.felled
            || !self.fractured_bones.is_empty()
            || self
                .bone_plastic
                .iter()
                .any(|a| a[0].abs() > 1.0e-5 || a[1].abs() > 1.0e-5)
    }

    /// Advances gravity-driven felling for a tree already past its critical overturning angle.
    pub fn advance_felling(&mut self, height_m: f32, max_lean_rad: f32, dt: f32) {
        if !self.felled {
            return;
        }
        let max_lean = max_lean_rad.clamp(0.2, MAX_PERMANENT_LEAN_RAD);
        let cur = self.lean_angle_rad();
        if cur >= max_lean - 1.0e-4 {
            let dir = self.lean_direction_xz();
            self.root_lean_xz = [dir[0] * max_lean, dir[1] * max_lean];
            self.flatten = 1.0;
            self.fall_rate_rad_s = 0.0;
            return;
        }
        let dir = if cur > 1.0e-5 {
            [self.root_lean_xz[0] / cur, self.root_lean_xz[1] / cur]
        } else {
            [1.0, 0.0]
        };
        // Rigid rod pivoting at its base: θ'' = (3 g / (2 H)) sin θ.
        let h = height_m.max(1.0);
        let alpha = (1.5 * GRAVITY_M_S2 as f32 / h) * cur.max(0.08).sin();
        self.fall_rate_rad_s = (self.fall_rate_rad_s + alpha * dt).min(6.0);
        let next = (cur + self.fall_rate_rad_s * dt).min(max_lean);
        self.root_lean_xz = [dir[0] * next, dir[1] * next];
        self.flatten = (next / max_lean).clamp(0.0, 1.0);
        if next >= max_lean - 1.0e-4 {
            self.fall_rate_rad_s = 0.0;
        }
    }
}

/// Rich fracture record emitted by [`super::system::FoliageDynamicsRuntime`] or [`BlowdownForest`]
/// when a branch or trunk snaps (ADR-15928).
///
/// Consumed by `regia_framework::foliage_breaks` to enforce the destruction debris budget, spawn
/// physics debris bodies, and dispatch break audio cues carrying position, size, and species.
#[derive(Clone, Debug, PartialEq)]
pub struct FoliageFractureRecord {
    /// ECS entity of the fractured plant, or `None` for a [`BlowdownForest`] instance.
    pub entity: Option<Entity>,
    /// Instance index in [`BlowdownForest`] when `entity` is `None`.
    pub forest_instance: Option<u32>,
    /// Deterministic instance key (`plant_key`).
    pub instance_key: u64,
    /// Broken bone index (`0` for trunk root or whole-stem snap).
    pub bone: u16,
    /// True when the main trunk snapped; false when a branch/limb broke off.
    pub is_trunk: bool,
    /// World-space fracture origin, metres.
    pub position: [f32; 3],
    /// Characteristic size (diameter or length scale) of the fractured member, metres.
    pub size_m: f32,
    /// Mass of the broken part, kg.
    pub mass_kg: f32,
    /// Species / preset name (e.g. `"conifer"`, `"broadleaf_tree"`).
    pub species: String,
    /// Outward world direction the fractured part was driven toward.
    pub direction: [f32; 3],
    /// Initial world velocity of the broken part, m/s.
    pub velocity: [f32; 3],
    /// Stress overload ratio at fracture (`>= 1.0`, or `0.0` for forced breaks).
    pub overload: f32,
    /// Simulation tick of the fracture.
    pub tick: u64,
    /// Deterministic variation seed.
    pub seed: u64,
}

/// Compact per-species physics parameters for the 50k-instance [`BlowdownForest`] solver.
#[derive(Clone, Debug, PartialEq)]
pub struct BlowdownSpecies {
    /// Preset / species name (`"conifer"`, `"broadleaf_tree"`, `"grass_clump"`, ...).
    pub name: String,
    /// Characteristic stem/tree height, metres.
    pub height_m: f32,
    /// Trunk or basal stem radius, metres.
    pub trunk_radius_m: f32,
    /// Effective crown/foliage drag area, m².
    pub drag_area_m2: f32,
    /// Aerodynamic drag coefficient `C_d`.
    pub drag_coefficient: f32,
    /// Vogel reconfiguration exponent `β ∈ [-1, 0]`.
    pub reconfiguration: f32,
    /// Effective lever arm height of wind/blast center of pressure, metres.
    pub cop_height_m: f32,
    /// Basal bending stiffness `k`, N·m/rad.
    pub stiffness_nm_per_rad: f32,
    /// Basal section modulus `S = π r³ / 4`, m³.
    pub section_modulus_m3: f32,
    /// Modulus of rupture, Pa.
    pub modulus_of_rupture_pa: f32,
    /// Fundamental modal angular frequency `ω_1`, rad/s.
    pub omega: f32,
    /// Fundamental damping ratio `ζ_1`.
    pub zeta: f32,
    /// Generalized modal inertia `I_eff` (kg·m²) relating external moment `M` to angular
    /// acceleration `θ'' = M / I_eff`.
    pub modal_inertia: f32,
    /// Total above-ground mass, kg.
    pub total_mass_kg: f32,
    /// Whether stem/branch fracture applies to this species.
    pub breakable: bool,
    /// Yield, overturning, and flattening parameters.
    pub blowdown: BlowdownParams,
    /// Cached ZOH transition for `cached_dt`.
    cached_dt: f32,
    cached_transition: ModeTransition,
}

impl BlowdownSpecies {
    /// Builds a [`BlowdownSpecies`] from a cooked [`PlantDynamics`] model.
    #[must_use]
    pub fn from_model(model: &PlantDynamics) -> Self {
        let root = model.bones.first();
        let height_m = model.cylinder.height.max(0.1);
        let trunk_radius_m = root.map_or(0.05, |b| b.radius_m.max(0.002));
        let drag_area_m2: f32 = model
            .bones
            .iter()
            .map(|b| b.drag_area_m2.max(0.0))
            .sum::<f32>()
            .max(0.01);
        let cop_height_m = {
            let mut num = 0.0f32;
            let mut den = 0.0f32;
            for b in &model.bones {
                let a = b.drag_area_m2.max(0.0);
                num += a * (b.center_of_pressure[1] - model.cylinder.base[1]).max(0.05);
                den += a;
            }
            if den > 0.0 {
                (num / den).clamp(0.05, height_m)
            } else {
                0.6 * height_m
            }
        };
        let stiffness = root.map_or(500.0, |b| b.stiffness.max(0.05));
        let section_modulus = root.map_or(std::f32::consts::FRAC_PI_4 * trunk_radius_m.powi(3), |b| {
            b.section_modulus_m3.max(1.0e-10)
        });
        let omega = model.modes.first().map_or(3.0, |m| m.omega.max(0.3));
        let zeta = model.modes.first().map_or(0.08, |m| m.zeta.clamp(0.02, 0.9));
        let modal_inertia = (stiffness / (omega * omega)).max(1.0e-4);
        let dt = 1.0 / 60.0;
        Self {
            name: model.preset.clone(),
            height_m,
            trunk_radius_m,
            drag_area_m2,
            drag_coefficient: model.params.drag_coefficient.max(0.05),
            reconfiguration: model.params.reconfiguration_exponent.clamp(-1.0, 0.0),
            cop_height_m,
            stiffness_nm_per_rad: stiffness,
            section_modulus_m3: section_modulus,
            modulus_of_rupture_pa: model.params.modulus_of_rupture_pa.max(1.0e5),
            omega,
            zeta,
            modal_inertia,
            total_mass_kg: model.total_mass_kg.max(0.05),
            breakable: model.params.breakable,
            blowdown: blowdown_params(&model.preset),
            cached_dt: dt,
            cached_transition: zoh_transition(f64::from(omega), f64::from(zeta), f64::from(dt)),
        }
    }

    /// Builds a [`BlowdownSpecies`] directly from a named foliage preset and physical dimensions
    /// (height and basal trunk/stem radius in metres).
    #[must_use]
    pub fn from_preset(preset_name: &str, height_m: f32, trunk_radius_m: f32) -> Self {
        let preset = foliage_preset(preset_name).unwrap_or_else(|| {
            foliage_preset("broadleaf_tree").unwrap_or(&super::presets::FOLIAGE_PRESETS[0])
        });
        Self::from_preset_ref(preset, height_m, trunk_radius_m)
    }

    /// Builds a [`BlowdownSpecies`] from a [`FoliagePreset`] reference and physical dimensions.
    #[must_use]
    pub fn from_preset_ref(preset: &FoliagePreset, height_m: f32, trunk_radius_m: f32) -> Self {
        let h = height_m.clamp(0.05, 80.0);
        let r = trunk_radius_m.clamp(0.002, 2.5);
        let pi = std::f64::consts::PI;
        let inertia_sec = pi * f64::from(r).powi(4) / 4.0;
        let section_modulus = (pi * f64::from(r).powi(3) / 4.0) as f32;
        // Effective cantilever stiffness for basal rotation over the lower stem third.
        let l_eff = (0.35 * f64::from(h)).max(0.05);
        let stiffness = (preset.bending_modulus_pa * inertia_sec / l_eff) as f32;
        let (_, f1_hz, _) = preset.first_mode_band_hz(f64::from(h), 2.0 * f64::from(r));
        let omega = (std::f64::consts::TAU * f1_hz.clamp(0.15, 8.0)) as f32;
        let zeta = (preset.damping_ratio as f32).clamp(0.03, 0.4);
        let modal_inertia = (stiffness / (omega * omega)).max(1.0e-4);
        let bd = blowdown_params(preset.name);
        // Projected drag area scales with crown footprint for trees and blade envelope for grass.
        let drag_area_m2 = if bd.herbaceous {
            (0.28 * h * h).clamp(0.02, 4.0)
        } else {
            (0.055 * h * h).clamp(0.5, 65.0)
        };
        let wood_mass =
            (preset.wood_density_kg_m3 * pi * f64::from(r) * f64::from(r) * f64::from(h) * 0.45) as f32;
        let leaf_mass = (preset.leaf_areal_density_kg_m2 as f32) * drag_area_m2 * 2.0;
        let dt = 1.0 / 60.0;
        Self {
            name: preset.name.to_owned(),
            height_m: h,
            trunk_radius_m: r,
            drag_area_m2,
            drag_coefficient: preset.drag_coefficient as f32,
            reconfiguration: preset.reconfiguration_exponent as f32,
            cop_height_m: if bd.herbaceous { 0.55 * h } else { 0.62 * h },
            stiffness_nm_per_rad: stiffness.max(0.05),
            section_modulus_m3: section_modulus.max(1.0e-10),
            modulus_of_rupture_pa: preset.modulus_of_rupture_pa as f32,
            omega,
            zeta,
            modal_inertia,
            total_mass_kg: (wood_mass + leaf_mass).max(0.05),
            breakable: preset.breakable,
            blowdown: bd,
            cached_dt: dt,
            cached_transition: zoh_transition(f64::from(omega), f64::from(zeta), f64::from(dt)),
        }
    }

    fn transition_for(&mut self, dt: f32) -> ModeTransition {
        if (self.cached_dt - dt).abs() > 1.0e-7 {
            self.cached_dt = dt;
            self.cached_transition =
                zoh_transition(f64::from(self.omega), f64::from(self.zeta), f64::from(dt));
        }
        self.cached_transition
    }
}

/// Fracture classification of one [`BlowdownForest`] instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ForestFractureKind {
    /// Intact stem and limbs.
    #[default]
    Intact = 0,
    /// One or more major limbs broke off while the trunk remained standing.
    Limb = 1,
    /// The main trunk snapped.
    Trunk = 2,
}

impl ForestFractureKind {
    /// Lowercase protocol name (`"intact"`, `"limb"`, `"trunk"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Intact => "intact",
            Self::Limb => "limb",
            Self::Trunk => "trunk",
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Intact),
            1 => Some(Self::Limb),
            2 => Some(Self::Trunk),
            _ => None,
        }
    }
}

/// Read-only inspection view of one instance in [`BlowdownForest`].
#[derive(Clone, Debug, PartialEq)]
pub struct ForestInstanceState {
    /// Instance index.
    pub index: u32,
    /// Stable deterministic key.
    pub key: u64,
    /// Species name.
    pub species: String,
    /// World position, metres.
    pub position: [f32; 3],
    /// Height scale multiplier.
    pub scale: f32,
    /// Permanent lean vector `[lx, lz]`, radians.
    pub lean_xz: [f32; 2],
    /// Normalized flattening `0..=1`.
    pub flatten: f32,
    /// True when felled past critical root overturning.
    pub felled: bool,
    /// Fracture kind (`Intact`, `Limb`, `Trunk`).
    pub fracture: ForestFractureKind,
    /// Tick when fracture occurred (0 if intact).
    pub fracture_tick: u64,
    /// Latest total bend angle (elastic + permanent), radians.
    pub current_bend_rad: f32,
    /// Peak stress ratio (`σ / MOR`) experienced.
    pub peak_stress_ratio: f32,
}

impl ForestInstanceState {
    /// Magnitude of the permanent root lean angle, radians.
    #[must_use]
    pub fn lean_angle_rad(&self) -> f32 {
        self.lean_xz[0].hypot(self.lean_xz[1])
    }

    /// Unit horizontal direction `[dx, dz]` of the permanent lean, or `[0.0, 0.0]` when upright.
    #[must_use]
    pub fn lean_direction_xz(&self) -> [f32; 2] {
        let mag = self.lean_angle_rad();
        if mag > 1.0e-6 {
            [self.lean_xz[0] / mag, self.lean_xz[1] / mag]
        } else {
            [0.0, 0.0]
        }
    }
}

/// Summary counters across a [`BlowdownForest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlowdownForestSummary {
    /// Total instances in the forest.
    pub total: u32,
    /// Instances with nonzero permanent lean (`> 0.05` rad).
    pub leaned: u32,
    /// Instances substantially flattened (`flatten >= 0.65`).
    pub flattened: u32,
    /// Trees overturned and felled (`felled == true`).
    pub felled: u32,
    /// Instances with limb fractures.
    pub limb_fractured: u32,
    /// Instances with trunk fractures.
    pub trunk_fractured: u32,
}

/// One damaged instance saved in a [`BlowdownForestSnapshot`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlowdownInstanceSnapshot {
    /// Instance index in the forest.
    pub index: u32,
    /// Stable instance key.
    pub key: u64,
    /// Permanent lean vector `[lx, lz]`, radians.
    pub lean_xz: [f32; 2],
    /// Normalized flattening `0..=1`.
    pub flatten: f32,
    /// True when overturned/felled.
    pub felled: bool,
    /// Gravity felling angular speed, rad/s.
    pub fall_rate_rad_s: f32,
    /// Fracture classification.
    pub fracture: ForestFractureKind,
    /// Tick of fracture (0 if intact).
    pub fracture_tick: u64,
    /// Peak stress ratio observed.
    pub peak_stress_ratio: f32,
}

/// Serializable aftermath snapshot of a [`BlowdownForest`] for demo save/load (ADR-15928).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlowdownForestSnapshot {
    /// Snapshot format version ([`BLOWDOWN_SNAPSHOT_VERSION`]).
    pub format_version: u32,
    /// World seed of the forest.
    pub seed: u64,
    /// Total instance count when saved.
    pub instance_count: u32,
    /// Sparse list of all damaged (leaned, flattened, felled, or fractured) instances.
    pub damaged: Vec<BlowdownInstanceSnapshot>,
}

impl BlowdownForestSnapshot {
    /// Encodes the snapshot to deterministic little-endian binary bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.damaged.len() * 42);
        out.extend_from_slice(&BLOWDOWN_SNAPSHOT_MAGIC);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&self.instance_count.to_le_bytes());
        out.extend_from_slice(&(self.damaged.len() as u32).to_le_bytes());
        for d in &self.damaged {
            out.extend_from_slice(&d.index.to_le_bytes());
            out.extend_from_slice(&d.key.to_le_bytes());
            out.extend_from_slice(&d.lean_xz[0].to_le_bytes());
            out.extend_from_slice(&d.lean_xz[1].to_le_bytes());
            out.extend_from_slice(&d.flatten.to_le_bytes());
            out.push(u8::from(d.felled));
            out.push(d.fracture as u8);
            out.extend_from_slice(&d.fall_rate_rad_s.to_le_bytes());
            out.extend_from_slice(&d.fracture_tick.to_le_bytes());
            out.extend_from_slice(&d.peak_stress_ratio.to_le_bytes());
        }
        out
    }

    /// Decodes a binary snapshot written by [`Self::to_bytes`].
    ///
    /// # Errors
    /// Returns a reason string when magic, version, length, or float finiteness checks fail.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 24 {
            return Err("blowdown snapshot truncated header".into());
        }
        if bytes[..4] != BLOWDOWN_SNAPSHOT_MAGIC {
            return Err("invalid blowdown snapshot magic".into());
        }
        let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if version != BLOWDOWN_SNAPSHOT_VERSION {
            return Err(format!(
                "unsupported blowdown snapshot version {version}, expected {BLOWDOWN_SNAPSHOT_VERSION}"
            ));
        }
        let seed = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let instance_count = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let count = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as usize;
        const RECORD_BYTES: usize = 4 + 8 + 4 + 4 + 4 + 1 + 1 + 4 + 8 + 4;
        let expected = 24usize
            .checked_add(count.checked_mul(RECORD_BYTES).ok_or("snapshot count overflow")?)
            .ok_or("snapshot length overflow")?;
        if bytes.len() != expected {
            return Err(format!(
                "blowdown snapshot size {} does not match expected {expected}",
                bytes.len()
            ));
        }
        let mut damaged = Vec::with_capacity(count);
        let mut at = 24;
        let read_f32 = |buf: &[u8], off: &mut usize| -> Result<f32, String> {
            let v = f32::from_le_bytes([buf[*off], buf[*off + 1], buf[*off + 2], buf[*off + 3]]);
            *off += 4;
            if v.is_finite() {
                Ok(v)
            } else {
                Err("non-finite float in blowdown snapshot".into())
            }
        };
        for _ in 0..count {
            let index = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
            at += 4;
            let key = u64::from_le_bytes([
                bytes[at],
                bytes[at + 1],
                bytes[at + 2],
                bytes[at + 3],
                bytes[at + 4],
                bytes[at + 5],
                bytes[at + 6],
                bytes[at + 7],
            ]);
            at += 8;
            let lx = read_f32(bytes, &mut at)?;
            let lz = read_f32(bytes, &mut at)?;
            let flatten = read_f32(bytes, &mut at)?;
            let felled = bytes[at] != 0;
            at += 1;
            let fracture =
                ForestFractureKind::from_u8(bytes[at]).ok_or("invalid fracture kind in snapshot")?;
            at += 1;
            let fall_rate_rad_s = read_f32(bytes, &mut at)?;
            let fracture_tick = u64::from_le_bytes([
                bytes[at],
                bytes[at + 1],
                bytes[at + 2],
                bytes[at + 3],
                bytes[at + 4],
                bytes[at + 5],
                bytes[at + 6],
                bytes[at + 7],
            ]);
            at += 8;
            let peak_stress_ratio = read_f32(bytes, &mut at)?;
            damaged.push(BlowdownInstanceSnapshot {
                index,
                key,
                lean_xz: [lx, lz],
                flatten,
                felled,
                fall_rate_rad_s,
                fracture,
                fracture_tick,
                peak_stress_ratio,
            });
        }
        Ok(Self {
            format_version: version,
            seed,
            instance_count,
            damaged,
        })
    }

    /// Serializes the snapshot to pretty RON text.
    ///
    /// # Errors
    /// Returns a formatting error string when RON serialization fails.
    pub fn to_ron_string(&self) -> Result<String, String> {
        ron::ser::to_string_pretty(self, regia_core::ron_pretty()).map_err(|e| e.to_string())
    }

    /// Parses a RON snapshot written by [`Self::to_ron_string`].
    ///
    /// # Errors
    /// Returns an error string on parse or version mismatch.
    pub fn from_ron_str(text: &str) -> Result<Self, String> {
        let snap: Self = ron::from_str(text).map_err(|e| e.to_string())?;
        if snap.format_version != BLOWDOWN_SNAPSHOT_VERSION {
            return Err(format!(
                "unsupported blowdown snapshot version {}, expected {BLOWDOWN_SNAPSHOT_VERSION}",
                snap.format_version
            ));
        }
        Ok(snap)
    }
}

/// High-throughput Structure-of-Arrays forest blowdown solver supporting 50,000+ instances per
/// fixed step (ADR-15928).
///
/// Shares the exact force source models ([`FoliageForceSources`]), preset yield/overturning rules
/// ([`BlowdownParams`]), and seeded flaw factors as the skeletal ECS runtime, while keeping hot
/// per-instance state contiguous with zero per-step heap allocations.
#[derive(Resource, Clone, Debug)]
pub struct BlowdownForest {
    seed: u64,
    species: Vec<BlowdownSpecies>,
    pos_x: Vec<f32>,
    pos_y: Vec<f32>,
    pos_z: Vec<f32>,
    scale: Vec<f32>,
    species_id: Vec<u16>,
    key: Vec<u64>,
    stem_flaw: Vec<f32>,
    root_flaw: Vec<f32>,
    limb_draw: Vec<f32>,
    // Elastic 2-axis fundamental tilt coordinates (rad) and velocities (rad/s).
    qx: Vec<f32>,
    qz: Vec<f32>,
    qdx: Vec<f32>,
    qdz: Vec<f32>,
    // Permanent plastic lean vector [lx, lz] (rad), normalized flatten [0..=1], felling state.
    lean_x: Vec<f32>,
    lean_z: Vec<f32>,
    flatten: Vec<f32>,
    felled: Vec<u8>,
    fall_rate: Vec<f32>,
    // Fracture state: 0 intact, 1 limb, 2 trunk.
    fracture_kind: Vec<u8>,
    fracture_tick: Vec<u64>,
    peak_stress: Vec<f32>,
    current_bend: Vec<f32>,
    // Reused scratch buffer of fracture records emitted during the most recent step(s).
    fractures: Vec<FoliageFractureRecord>,
    total_fractures: u64,
    ticks: u64,
}

impl Default for BlowdownForest {
    fn default() -> Self {
        Self::new(0x5eed_b10d_0000_0001)
    }
}

impl BlowdownForest {
    /// Creates an empty forest with deterministic world `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            species: Vec::new(),
            pos_x: Vec::new(),
            pos_y: Vec::new(),
            pos_z: Vec::new(),
            scale: Vec::new(),
            species_id: Vec::new(),
            key: Vec::new(),
            stem_flaw: Vec::new(),
            root_flaw: Vec::new(),
            limb_draw: Vec::new(),
            qx: Vec::new(),
            qz: Vec::new(),
            qdx: Vec::new(),
            qdz: Vec::new(),
            lean_x: Vec::new(),
            lean_z: Vec::new(),
            flatten: Vec::new(),
            felled: Vec::new(),
            fall_rate: Vec::new(),
            fracture_kind: Vec::new(),
            fracture_tick: Vec::new(),
            peak_stress: Vec::new(),
            current_bend: Vec::new(),
            fractures: Vec::new(),
            total_fractures: 0,
            ticks: 0,
        }
    }

    /// World seed used for per-instance flaws.
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Registers a species and returns its species index.
    pub fn add_species(&mut self, species: BlowdownSpecies) -> u16 {
        let id = self.species.len() as u16;
        self.species.push(species);
        id
    }

    /// Registered species table.
    #[must_use]
    pub fn species(&self) -> &[BlowdownSpecies] {
        &self.species
    }

    /// Pre-reserves capacity for `additional` instances.
    pub fn reserve(&mut self, additional: usize) {
        self.pos_x.reserve(additional);
        self.pos_y.reserve(additional);
        self.pos_z.reserve(additional);
        self.scale.reserve(additional);
        self.species_id.reserve(additional);
        self.key.reserve(additional);
        self.stem_flaw.reserve(additional);
        self.root_flaw.reserve(additional);
        self.limb_draw.reserve(additional);
        self.qx.reserve(additional);
        self.qz.reserve(additional);
        self.qdx.reserve(additional);
        self.qdz.reserve(additional);
        self.lean_x.reserve(additional);
        self.lean_z.reserve(additional);
        self.flatten.reserve(additional);
        self.felled.reserve(additional);
        self.fall_rate.reserve(additional);
        self.fracture_kind.reserve(additional);
        self.fracture_tick.reserve(additional);
        self.peak_stress.reserve(additional);
        self.current_bend.reserve(additional);
    }

    /// Adds one plant instance of `species` at world `position` with height/size `scale`
    /// (`1.0` default). Returns its instance index.
    pub fn add_instance(&mut self, species: u16, position: [f32; 3], scale: f32) -> u32 {
        let idx = self.pos_x.len() as u32;
        let s = if scale.is_finite() {
            scale.clamp(0.2, 4.0)
        } else {
            1.0
        };
        let key = plant_key(position) ^ (u64::from(idx).wrapping_mul(0x9e37_79b9));
        self.pos_x.push(position[0]);
        self.pos_y.push(position[1]);
        self.pos_z.push(position[2]);
        self.scale.push(s);
        self.species_id.push(species);
        self.key.push(key);
        self.stem_flaw.push(flaw_factor(self.seed, key));
        self.root_flaw.push(root_flaw_factor(self.seed, key));
        self.limb_draw.push(fracture_unit(self.seed, key));
        self.qx.push(0.0);
        self.qz.push(0.0);
        self.qdx.push(0.0);
        self.qdz.push(0.0);
        self.lean_x.push(0.0);
        self.lean_z.push(0.0);
        self.flatten.push(0.0);
        self.felled.push(0);
        self.fall_rate.push(0.0);
        self.fracture_kind.push(0);
        self.fracture_tick.push(0);
        self.peak_stress.push(0.0);
        self.current_bend.push(0.0);
        idx
    }

    /// Number of instances in the forest.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pos_x.len()
    }

    /// True when the forest has no instances.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pos_x.is_empty()
    }

    /// Fixed ticks stepped so far.
    #[must_use]
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Total fractures recorded across all steps.
    #[must_use]
    pub fn total_fractures(&self) -> u64 {
        self.total_fractures
    }

    /// Drains fracture records accumulated since the last call.
    pub fn take_fractures(&mut self) -> Vec<FoliageFractureRecord> {
        std::mem::take(&mut self.fractures)
    }

    /// Inspects accumulated fractures without draining them.
    #[must_use]
    pub fn pending_fractures(&self) -> &[FoliageFractureRecord] {
        &self.fractures
    }

    /// Advances all instances by one fixed tick at rate `hz` under ambient horizontal wind
    /// `wind_xz` (m/s) plus external force sources `sources`.
    ///
    /// Returns a slice of newly created fracture records appended on this tick.
    pub fn step(
        &mut self,
        tick: u64,
        hz: f32,
        wind_xz: [f32; 2],
        sources: &FoliageForceSources,
    ) -> &[FoliageFractureRecord] {
        let prepared = sources.prepare(tick, hz);
        self.step_prepared(tick, hz, wind_xz, &prepared)
    }

    /// Same as [`Self::step`] using a pre-prepared [`PreparedForceFrame`].
    pub fn step_prepared(
        &mut self,
        tick: u64,
        hz: f32,
        wind_xz: [f32; 2],
        prepared: &PreparedForceFrame,
    ) -> &[FoliageFractureRecord] {
        let n = self.pos_x.len();
        let start_fractures = self.fractures.len();
        if n == 0 || self.species.is_empty() {
            self.ticks += 1;
            return &self.fractures[start_fractures..];
        }
        let _span = tracing::info_span!("foliage_blowdown::forest_step", instances = n).entered();
        let hz = if hz.is_finite() && hz > 0.0 { hz } else { 60.0 };
        let dt = 1.0 / hz;
        let wx = if wind_xz[0].is_finite() { wind_xz[0] } else { 0.0 };
        let wz = if wind_xz[1].is_finite() { wind_xz[1] } else { 0.0 };
        let calm_wind = wx == 0.0 && wz == 0.0;
        let has_forces = !prepared.is_empty();

        // Update cached transitions once per species.
        for sp in &mut self.species {
            let _ = sp.transition_for(dt);
        }

        let sp_count = self.species.len();
        for i in 0..n {
            let sid = usize::from(self.species_id[i]).min(sp_count - 1);
            let sp = &self.species[sid];
            let s = self.scale[i];
            let cop_y = self.pos_y[i] + sp.cop_height_m * s;
            let sample_pos = [self.pos_x[i], cop_y, self.pos_z[i]];

            let ext = if has_forces {
                prepared.sample(sample_pos)
            } else {
                ForceSample::default()
            };

            let ux = wx + ext.velocity[0];
            let uy = ext.velocity[1];
            let uz = wz + ext.velocity[2];
            let has_ext_load = ux != 0.0
                || uy != 0.0
                || uz != 0.0
                || ext.blast_pressure_pa[0] != 0.0
                || ext.blast_pressure_pa[2] != 0.0;

            let is_felled = self.felled[i] != 0;
            let frac_kind = self.fracture_kind[i];

            // Fast sleep path: calm wind, no active external source, no elastic motion, not felling.
            if !has_ext_load
                && calm_wind
                && !is_felled
                && self.qx[i] == 0.0
                && self.qz[i] == 0.0
                && self.qdx[i] == 0.0
                && self.qdz[i] == 0.0
            {
                let lx = self.lean_x[i];
                let lz = self.lean_z[i];
                self.current_bend[i] = if lx == 0.0 && lz == 0.0 { 0.0 } else { lx.hypot(lz) };
                continue;
            }

            let h = sp.height_m * s;
            let max_lean = sp.blowdown.max_lean_rad;

            // Advance gravity felling for already-overturned trees.
            if is_felled {
                let lx = self.lean_x[i];
                let lz = self.lean_z[i];
                let cur = lx.hypot(lz);
                if cur < max_lean - 1.0e-4 {
                    let (dx, dz) = if cur > 1.0e-5 {
                        (lx / cur, lz / cur)
                    } else {
                        (1.0, 0.0)
                    };
                    let alpha = (1.5 * GRAVITY_M_S2 as f32 / h.max(1.0)) * cur.max(0.08).sin();
                    let rate = (self.fall_rate[i] + alpha * dt).min(6.0);
                    let next = (cur + rate * dt).min(max_lean);
                    self.fall_rate[i] = if next >= max_lean - 1.0e-4 { 0.0 } else { rate };
                    self.lean_x[i] = dx * next;
                    self.lean_z[i] = dz * next;
                    self.flatten[i] = (next / max_lean).clamp(0.0, 1.0);
                }
                // Felled trees rest on the ground with damped elastic coordinates.
                self.qx[i] *= 0.85;
                self.qz[i] *= 0.85;
                self.qdx[i] *= 0.85;
                self.qdz[i] *= 0.85;
                self.current_bend[i] = self.lean_x[i].hypot(self.lean_z[i]);
                continue;
            }

            // Remaining crown drag share drops after limb or trunk fracture.
            let drag_keep = match frac_kind {
                2 => 0.12,
                1 => 0.65,
                _ => 1.0,
            };
            let area = sp.drag_area_m2 * s * s * drag_keep;
            let cop_h = sp.cop_height_m * s;

            // Relative horizontal wind at the crown center of pressure (aerodynamic damping).
            let vx = self.qdx[i] * cop_h;
            let vz = self.qdz[i] * cop_h;
            let rel_x = ux - vx;
            let rel_z = uz - vz;
            let rel_mag = (rel_x * rel_x + uy * uy + rel_z * rel_z).sqrt();
            let drag_coeff = 0.5 * AIR_DENSITY_KG_M3 * sp.drag_coefficient * area;
            let aero_g = if rel_mag > 0.0 {
                drag_coeff * rel_mag.powf(1.0 + sp.reconfiguration)
            } else {
                0.0
            };
            // Downwash vertical push also presses asymmetric crowns outward when horizontal wind
            // is tiny; here horizontal drag + shock blast pressure drive bending directly.
            let mut fx = aero_g * rel_x;
            let mut fz = aero_g * rel_z;

            // Add shock dynamic + diffraction blast loading directly on projected crown area.
            if ext.overpressure_pa > 0.0 {
                // Avoid double-counting the aerodynamic share already carried in `aero_g`:
                // blast_pressure_pa carries `q_dyn + C_diff * dp`.
                let blast_scale = area * sp.drag_coefficient.max(0.5);
                fx += ext.blast_pressure_pa[0] * blast_scale;
                fz += ext.blast_pressure_pa[2] * blast_scale;
            }

            // Generalized angular forcing `M / I_eff` on the fundamental tilt mode.
            // Scale inertia by s^4 and stiffness by s^3 (geometric similarity).
            let inertia = sp.modal_inertia * s * s * s * s;
            let mx = fx * cop_h;
            let mz = fz * cop_h;
            let gen_x = mx / inertia.max(1.0e-5);
            let gen_z = mz / inertia.max(1.0e-5);

            let tr = sp.cached_transition;
            let qx0 = self.qx[i];
            let qdx0 = self.qdx[i];
            let qz0 = self.qz[i];
            let qdz0 = self.qdz[i];
            let mut qx1 = tr.a[0] * qx0 + tr.a[1] * qdx0 + tr.b[0] * gen_x;
            let mut qdx1 = tr.a[2] * qx0 + tr.a[3] * qdx0 + tr.b[1] * gen_x;
            let mut qz1 = tr.a[0] * qz0 + tr.a[1] * qdz0 + tr.b[0] * gen_z;
            let mut qdz1 = tr.a[2] * qz0 + tr.a[3] * qdz0 + tr.b[1] * gen_z;

            if !(qx1.is_finite() && qdx1.is_finite() && qz1.is_finite() && qdz1.is_finite()) {
                qx1 = 0.0;
                qdx1 = 0.0;
                qz1 = 0.0;
                qdz1 = 0.0;
            }

            // Clamp tiny idle vibration to exact zero so calm plants sleep cleanly.
            if !has_ext_load
                && qx1.abs() < 1.0e-5
                && qz1.abs() < 1.0e-5
                && qdx1.abs() < 1.0e-5
                && qdz1.abs() < 1.0e-5
            {
                qx1 = 0.0;
                qz1 = 0.0;
                qdx1 = 0.0;
                qdz1 = 0.0;
            }

            let elastic_mag = qx1.hypot(qz1);
            let stiffness = sp.stiffness_nm_per_rad * s * s * s;
            let sec_mod = sp.section_modulus_m3 * s * s * s;
            let instant_moment = mx.hypot(mz);
            let elastic_moment = stiffness * elastic_mag;
            // Peak bending moment combines modal elastic response and direct shock quasi-static load.
            let moment = elastic_moment.max(instant_moment);
            let rupture_moment = sec_mod * sp.modulus_of_rupture_pa;
            let stress_ratio = moment / rupture_moment.max(1.0e-4);
            if stress_ratio > self.peak_stress[i] {
                self.peak_stress[i] = stress_ratio;
            }

            // Effective bend direction (prefer elastic sway; fall back to instantaneous load).
            let (dir_x, dir_z) = if elastic_mag > 1.0e-5 {
                (qx1 / elastic_mag, qz1 / elastic_mag)
            } else if instant_moment > 1.0e-5 {
                (mx / instant_moment, mz / instant_moment)
            } else {
                (0.0, 0.0)
            };

            let stem_limit = self.stem_flaw[i];
            let root_limit = self.root_flaw[i] * sp.blowdown.root_strength_ratio;

            // 1. Fracture check for breakable timber species (ForestGALES competing failure modes:
            // stem rupture wins when stem strength is below root-plate anchorage; otherwise the
            // root plate yields and overturns first in step 2).
            let mut snapped_this_tick = false;
            if sp.breakable && frac_kind < 2 && stress_ratio >= stem_limit && stem_limit <= root_limit {
                let is_trunk =
                    frac_kind == 1 || self.limb_draw[i] >= 0.42 || stress_ratio >= 1.55 * stem_limit;
                let new_kind = if is_trunk { 2u8 } else { 1u8 };
                if new_kind > frac_kind {
                    self.fracture_kind[i] = new_kind;
                    self.fracture_tick[i] = tick;
                    snapped_this_tick = true;
                    self.total_fractures += 1;

                    let break_h = if is_trunk { 0.25 * h } else { 0.65 * h };
                    let size_m = if is_trunk {
                        2.0 * sp.trunk_radius_m * s
                    } else {
                        0.9 * sp.trunk_radius_m * s
                    };
                    let mass_kg = if is_trunk {
                        0.65 * sp.total_mass_kg * s * s * s
                    } else {
                        0.22 * sp.total_mass_kg * s * s * s
                    };
                    let speed = (ux.hypot(uz) * 0.35).clamp(1.0, 35.0);
                    let seed = self.key[i] ^ (tick.wrapping_mul(0x9e37_79b9)) ^ u64::from(new_kind);
                    self.fractures.push(FoliageFractureRecord {
                        entity: None,
                        forest_instance: Some(i as u32),
                        instance_key: self.key[i],
                        bone: if is_trunk { 0 } else { 1 },
                        is_trunk,
                        position: [self.pos_x[i], self.pos_y[i] + break_h, self.pos_z[i]],
                        size_m,
                        mass_kg,
                        species: sp.name.clone(),
                        direction: [dir_x, 0.0, dir_z],
                        velocity: [dir_x * speed, 0.5, dir_z * speed],
                        overload: stress_ratio / stem_limit.max(1.0e-4),
                        tick,
                        seed,
                    });
                    // Shed elastic energy when the upper stem snaps off.
                    qx1 *= 0.35;
                    qz1 *= 0.35;
                    qdx1 *= 0.35;
                    qdz1 *= 0.35;
                }
            }

            // 2. Plastic yield / permanent lean / flattening / root overturning.
            if !snapped_this_tick && (dir_x != 0.0 || dir_z != 0.0) {
                let yield_stress = sp.blowdown.yield_stress_ratio * root_limit;
                let quasi_angle = moment / stiffness.max(0.05);
                let effective_angle = elastic_mag.max(quasi_angle.min(max_lean * 1.5));
                let yielded = effective_angle > sp.blowdown.yield_angle_rad || stress_ratio > yield_stress;
                if yielded {
                    let excess_angle = (effective_angle - sp.blowdown.yield_angle_rad).max(0.0);
                    let excess_stress = ((stress_ratio - yield_stress).max(0.0)) * 0.65;
                    let delta = (excess_angle.max(excess_stress) * sp.blowdown.plastic_fraction).min(0.45);
                    if delta > 0.0 {
                        let nlx = self.lean_x[i] + dir_x * delta;
                        let nlz = self.lean_z[i] + dir_z * delta;
                        let nmag = nlx.hypot(nlz);
                        if nmag > max_lean {
                            let k = max_lean / nmag;
                            self.lean_x[i] = nlx * k;
                            self.lean_z[i] = nlz * k;
                            self.flatten[i] = 1.0;
                        } else {
                            self.lean_x[i] = nlx;
                            self.lean_z[i] = nlz;
                            self.flatten[i] = (nmag / max_lean).clamp(0.0, 1.0);
                        }
                        // Return mapping removes the yielded portion from elastic deflection.
                        let remain = (elastic_mag - delta).max(0.0);
                        if elastic_mag > 1.0e-5 {
                            let ratio = remain / elastic_mag;
                            qx1 *= ratio;
                            qz1 *= ratio;
                        }
                        // Check root-plate overturning instability for standing trees.
                        let cur_lean = self.lean_x[i].hypot(self.lean_z[i]);
                        let overturn = sp.blowdown.overturn_angle_rad;
                        if !sp.blowdown.herbaceous
                            && frac_kind < 2
                            && overturn > 0.0
                            && (cur_lean >= overturn || stress_ratio >= root_limit)
                        {
                            self.felled[i] = 1;
                            self.fall_rate[i] = self.fall_rate[i].max(0.8);
                        }
                    }
                }
            }

            self.qx[i] = qx1;
            self.qz[i] = qz1;
            self.qdx[i] = qdx1;
            self.qdz[i] = qdz1;
            let total_x = self.lean_x[i] + qx1;
            let total_z = self.lean_z[i] + qz1;
            self.current_bend[i] = total_x.hypot(total_z).min(max_lean);
        }

        self.ticks += 1;
        &self.fractures[start_fractures..]
    }

    /// Reads the full state of instance `index`.
    #[must_use]
    pub fn instance_state(&self, index: usize) -> Option<ForestInstanceState> {
        if index >= self.pos_x.len() {
            return None;
        }
        let sid = usize::from(self.species_id[index]);
        let species = self
            .species
            .get(sid)
            .map_or_else(|| "unknown".to_owned(), |s| s.name.clone());
        Some(ForestInstanceState {
            index: index as u32,
            key: self.key[index],
            species,
            position: [self.pos_x[index], self.pos_y[index], self.pos_z[index]],
            scale: self.scale[index],
            lean_xz: [self.lean_x[index], self.lean_z[index]],
            flatten: self.flatten[index],
            felled: self.felled[index] != 0,
            fracture: ForestFractureKind::from_u8(self.fracture_kind[index])
                .unwrap_or(ForestFractureKind::Intact),
            fracture_tick: self.fracture_tick[index],
            current_bend_rad: self.current_bend[index],
            peak_stress_ratio: self.peak_stress[index],
        })
    }

    /// Aggregates summary counters across all instances.
    #[must_use]
    pub fn summary(&self) -> BlowdownForestSummary {
        let mut s = BlowdownForestSummary {
            total: self.pos_x.len() as u32,
            ..BlowdownForestSummary::default()
        };
        for i in 0..self.pos_x.len() {
            let lean = self.lean_x[i].hypot(self.lean_z[i]);
            if lean > 0.05 {
                s.leaned += 1;
            }
            if self.flatten[i] >= 0.65 {
                s.flattened += 1;
            }
            if self.felled[i] != 0 {
                s.felled += 1;
            }
            match self.fracture_kind[i] {
                1 => s.limb_fractured += 1,
                2 => s.trunk_fractured += 1,
                _ => {}
            }
        }
        s
    }

    /// Builds a sparse aftermath snapshot of all damaged instances for demo persistence.
    #[must_use]
    pub fn snapshot(&self) -> BlowdownForestSnapshot {
        let mut damaged = Vec::new();
        for i in 0..self.pos_x.len() {
            let lx = self.lean_x[i];
            let lz = self.lean_z[i];
            let is_damaged = lx.abs() > 1.0e-5
                || lz.abs() > 1.0e-5
                || self.flatten[i] > 1.0e-5
                || self.felled[i] != 0
                || self.fracture_kind[i] != 0;
            if is_damaged {
                damaged.push(BlowdownInstanceSnapshot {
                    index: i as u32,
                    key: self.key[i],
                    lean_xz: [lx, lz],
                    flatten: self.flatten[i],
                    felled: self.felled[i] != 0,
                    fall_rate_rad_s: self.fall_rate[i],
                    fracture: ForestFractureKind::from_u8(self.fracture_kind[i])
                        .unwrap_or(ForestFractureKind::Intact),
                    fracture_tick: self.fracture_tick[i],
                    peak_stress_ratio: self.peak_stress[i],
                });
            }
        }
        BlowdownForestSnapshot {
            format_version: BLOWDOWN_SNAPSHOT_VERSION,
            seed: self.seed,
            instance_count: self.pos_x.len() as u32,
            damaged,
        }
    }

    /// Restores aftermath blowdown state from `snapshot` (matching by index and key).
    /// Returns the number of instances restored.
    pub fn restore(&mut self, snapshot: &BlowdownForestSnapshot) -> usize {
        // Reset dynamic state first so restored state is exact.
        self.qx.fill(0.0);
        self.qz.fill(0.0);
        self.qdx.fill(0.0);
        self.qdz.fill(0.0);
        self.lean_x.fill(0.0);
        self.lean_z.fill(0.0);
        self.flatten.fill(0.0);
        self.felled.fill(0);
        self.fall_rate.fill(0.0);
        self.fracture_kind.fill(0);
        self.fracture_tick.fill(0);
        self.peak_stress.fill(0.0);
        self.current_bend.fill(0.0);

        let mut restored = 0usize;
        for d in &snapshot.damaged {
            let i = d.index as usize;
            if i < self.pos_x.len() && self.key[i] == d.key {
                self.lean_x[i] = d.lean_xz[0];
                self.lean_z[i] = d.lean_xz[1];
                self.flatten[i] = d.flatten.clamp(0.0, 1.0);
                self.felled[i] = u8::from(d.felled);
                self.fall_rate[i] = d.fall_rate_rad_s;
                self.fracture_kind[i] = d.fracture as u8;
                self.fracture_tick[i] = d.fracture_tick;
                self.peak_stress[i] = d.peak_stress_ratio;
                self.current_bend[i] = d.lean_xz[0].hypot(d.lean_xz[1]);
                restored += 1;
            }
        }
        restored
    }

    /// Deterministic FNV-1a 64-bit digest over every instance's lean, flattening, fracture, and
    /// modal state for fixed-step repeatability checks.
    #[must_use]
    pub fn state_digest(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        mix(&self.seed.to_le_bytes());
        mix(&self.ticks.to_le_bytes());
        mix(&(self.pos_x.len() as u64).to_le_bytes());
        for i in 0..self.pos_x.len() {
            mix(&canonical_f32_bits(self.qx[i]).to_le_bytes());
            mix(&canonical_f32_bits(self.qz[i]).to_le_bytes());
            mix(&canonical_f32_bits(self.lean_x[i]).to_le_bytes());
            mix(&canonical_f32_bits(self.lean_z[i]).to_le_bytes());
            mix(&canonical_f32_bits(self.flatten[i]).to_le_bytes());
            mix(&[self.felled[i], self.fracture_kind[i]]);
            mix(&self.fracture_tick[i].to_le_bytes());
        }
        h
    }
}

#[inline]
fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() }
}

/// Inputs for one fixed-tick plastic/overturning step of a skeletal T1 plant.
pub(crate) struct SkeletalBlowdownStep<'a> {
    pub model: &'a PlantDynamics,
    pub raw_angles: &'a [[f32; 2]],
    pub sample_forces: &'a [[f32; 3]],
    pub hidden: &'a [bool],
    pub stem_flaw: f32,
    pub root_flaw: f32,
    pub override_cfg: Option<FoliageBlowdownOverride>,
    pub dt: f32,
}

/// Evaluates plastic yielding, root-plate overturning, and per-bone permanent bend for a single
/// skeletal T1 plant on one fixed tick (shared by `system.rs`).
pub(crate) fn apply_skeletal_blowdown_tick(
    blowdown: &mut FoliageBlowdownState,
    step: &SkeletalBlowdownStep<'_>,
) {
    let SkeletalBlowdownStep {
        model,
        raw_angles,
        sample_forces,
        hidden,
        stem_flaw,
        root_flaw,
        override_cfg,
        dt,
    } = *step;
    let params = blowdown_params(&model.preset);
    let ov = override_cfg.unwrap_or_default();
    let root_scale = if ov.root_strength_scale.is_finite() && ov.root_strength_scale > 0.0 {
        ov.root_strength_scale
    } else {
        1.0
    };
    let yield_scale = if ov.yield_scale.is_finite() && ov.yield_scale > 0.0 {
        ov.yield_scale
    } else {
        1.0
    };
    let max_lean = params.max_lean_rad;

    // Advance gravity felling if already overturned.
    if blowdown.felled {
        blowdown.advance_felling(model.cylinder.height, max_lean, dt);
        blowdown.current_bend_rad = blowdown.lean_angle_rad();
        return;
    }

    let nb = model.bones.len().min(raw_angles.len());
    if nb == 0 {
        return;
    }

    // Track peak stress ratio and instantaneous bend across non-hidden bones.
    let mor = model.params.modulus_of_rupture_pa.max(1.0);
    let mut max_angle = 0.0f32;
    let mut max_stress = 0.0f32;
    for (b, angle) in raw_angles.iter().enumerate().take(nb) {
        if hidden.get(b).copied().unwrap_or(false) {
            continue;
        }
        let mag = angle[0].hypot(angle[1]);
        max_angle = max_angle.max(mag);
        let bone = &model.bones[b];
        let sr = bone.stiffness * mag / bone.section_modulus_m3.max(1.0e-12) / mor;
        max_stress = max_stress.max(sr);
    }
    if max_stress > blowdown.peak_stress_ratio {
        blowdown.peak_stress_ratio = max_stress;
    }

    // Compute horizontal push direction from sample forces (object space) or root bend vector.
    let mut fx = 0.0f32;
    let mut fz = 0.0f32;
    let mut total_moment = 0.0f32;
    for (s, f) in sample_forces.iter().enumerate().take(model.sample_points.len()) {
        let h = (model.sample_points[s][1] - model.cylinder.base[1]).max(0.1);
        fx += f[0] * h;
        fz += f[2] * h;
    }
    let f_mag = fx.hypot(fz);
    let (mut dir_x, mut dir_z) = if f_mag > 1.0e-5 {
        total_moment = f_mag;
        (fx / f_mag, fz / f_mag)
    } else {
        (0.0, 0.0)
    };

    // Fallback direction from root bone rotation vector if sample forces are absent.
    let root_bone = &model.bones[0];
    let root_raw = raw_angles[0];
    let root_angle = root_raw[0].hypot(root_raw[1]);
    if dir_x == 0.0 && dir_z == 0.0 && root_angle > 1.0e-5 {
        let ax0 = root_bone.axis0;
        let ax1 = root_bone.axis1().map(|v| v as f32);
        // Rotation vector v = a0*ax0 + a1*ax1; stem tip displacement is v × +Y = (-v.z, 0, v.x).
        let vx = root_raw[0] * ax0[0] + root_raw[1] * ax1[0];
        let vz = root_raw[0] * ax0[2] + root_raw[1] * ax1[2];
        let tip_x = -vz;
        let tip_z = vx;
        let tmag = tip_x.hypot(tip_z);
        if tmag > 1.0e-5 {
            dir_x = tip_x / tmag;
            dir_z = tip_z / tmag;
        }
    }

    // Root-plate / basal yielding and overturning.
    let root_moment = (root_bone.stiffness * root_angle).max(total_moment);
    let rupture_moment = root_bone.section_modulus_m3.max(1.0e-12) * mor;
    let root_stress_ratio = root_moment / rupture_moment;
    let root_limit = root_flaw * params.root_strength_ratio * root_scale;
    let yield_stress = params.yield_stress_ratio * root_limit * yield_scale;
    let yield_angle = params.yield_angle_rad * yield_scale;

    if (dir_x != 0.0 || dir_z != 0.0) && !hidden.first().copied().unwrap_or(false) {
        let quasi_angle = total_moment / root_bone.stiffness.max(0.05);
        let eff_angle = if params.herbaceous {
            root_angle
                .max(max_angle * 0.75)
                .max(quasi_angle.min(max_lean * 1.5))
        } else {
            root_angle.max(quasi_angle.min(max_lean * 1.5))
        };
        if eff_angle > yield_angle || root_stress_ratio > yield_stress {
            let excess_a = (eff_angle - yield_angle).max(0.0);
            let excess_s = ((root_stress_ratio - yield_stress).max(0.0)) * 0.65;
            let delta = (excess_a.max(excess_s) * params.plastic_fraction).min(0.45);
            if delta > 0.0 {
                let nlx = blowdown.root_lean_xz[0] + dir_x * delta;
                let nlz = blowdown.root_lean_xz[1] + dir_z * delta;
                let nmag = nlx.hypot(nlz);
                if nmag > max_lean {
                    let k = max_lean / nmag;
                    blowdown.root_lean_xz = [nlx * k, nlz * k];
                    blowdown.flatten = 1.0;
                } else {
                    blowdown.root_lean_xz = [nlx, nlz];
                    blowdown.flatten = (nmag / max_lean).clamp(0.0, 1.0);
                }
                let cur_lean = blowdown.lean_angle_rad();
                let overturn = params.overturn_angle_rad * yield_scale;
                if !params.herbaceous
                    && !blowdown.trunk_fractured
                    && overturn > 0.0
                    && (cur_lean >= overturn || (root_stress_ratio >= root_limit && root_limit < stem_flaw))
                {
                    blowdown.felled = true;
                    blowdown.fall_rate_rad_s = blowdown.fall_rate_rad_s.max(0.8);
                }
            }
        }
    }

    // Per-limb permanent plastic bend for non-root bones exceeding limb yield angle (and wood
    // fiber yield stress on rigid timber limbs so moderate elastic downwash droop springs back).
    let limb_yield = params.limb_yield_angle_rad * yield_scale;
    let limb_yield_stress = params.yield_stress_ratio * stem_flaw * yield_scale;
    for (b, &a) in raw_angles.iter().enumerate().take(nb).skip(1) {
        if hidden.get(b).copied().unwrap_or(false) {
            continue;
        }
        let mag = a[0].hypot(a[1]);
        let bone = &model.bones[b];
        let limb_stress = bone.stiffness * mag / bone.section_modulus_m3.max(1.0e-12) / mor;
        let yielded = mag > limb_yield && (params.herbaceous || limb_stress > limb_yield_stress);
        if yielded {
            if blowdown.bone_plastic.len() < nb {
                blowdown.bone_plastic.resize(nb, [0.0; 2]);
            }
            let excess = ((mag - limb_yield) * params.plastic_fraction * 0.35).min(0.3);
            let ux = a[0] / mag;
            let uz = a[1] / mag;
            let slot = &mut blowdown.bone_plastic[b];
            let p0 = slot[0] + ux * excess;
            let p1 = slot[1] + uz * excess;
            let pmag = p0.hypot(p1);
            let cap = max_lean.min(model.params.alpha_max_rad.max(1.2));
            if pmag > cap {
                let k = cap / pmag;
                *slot = [p0 * k, p1 * k];
            } else {
                *slot = [p0, p1];
            }
        }
    }

    blowdown.current_bend_rad = (blowdown.lean_angle_rad() + max_angle).min(max_lean);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downwash_radius_and_velocity_grow_with_thrust_and_follow_position() {
        let low = FoliageForceKind::downwash_from_thrust(500.0);
        let high = FoliageForceKind::downwash_from_thrust(10_000.0);
        let r_low = FoliageForceKind::effective_rotor_radius(500.0, 0.0);
        let r_high = FoliageForceKind::effective_rotor_radius(10_000.0, 0.0);
        let v_low = FoliageForceKind::downwash_induced_velocity(500.0, 0.0);
        let v_high = FoliageForceKind::downwash_induced_velocity(10_000.0, 0.0);
        assert!(r_high > r_low, "radius scales with thrust: {r_low} -> {r_high}");
        assert!(
            v_high > v_low,
            "induced speed scales with thrust: {v_low} -> {v_high}"
        );

        let mut sources = FoliageForceSources::default();
        let id = sources.add([0.0, 12.0, 0.0], high, None).expect("add");
        let under = sources.sample([0.0, 4.0, 0.0], 1, 60.0);
        let side = sources.sample([3.0, 1.0, 0.0], 1, 60.0);
        let far = sources.sample([80.0, 4.0, 0.0], 1, 60.0);
        assert!(
            under.velocity[1] < -5.0,
            "strong downward wash under cone: {:?}",
            under.velocity
        );
        assert!(
            side.velocity[0] > 1.0,
            "ground wall jet pushes radially outward: {:?}",
            side.velocity
        );
        assert_eq!(far.velocity, [0.0; 3], "zero outside cone reach");

        // Move source to x = 40 m and verify wash follows.
        assert!(sources.set_position(id, [40.0, 12.0, 0.0]));
        let old_spot = sources.sample([0.0, 4.0, 0.0], 2, 60.0);
        let new_spot = sources.sample([40.0, 4.0, 0.0], 2, 60.0);
        assert_eq!(old_spot.velocity, [0.0; 3]);
        assert!(new_spot.velocity[1] < -5.0);
        let _ = low;
    }

    #[test]
    fn shock_front_expands_as_short_duration_ring_and_attenuates_with_distance() {
        let mut sources = FoliageForceSources::default();
        sources
            .add(
                [0.0, 0.0, 0.0],
                FoliageForceKind::shock_front(343.0, 500_000.0, 0.8, 10),
                None,
            )
            .expect("shock");

        // At 100 m: arrives at t = 100/343 = 0.2915 s -> tick ~10 + 18 = 28.
        let before = sources.sample([100.0, 5.0, 0.0], 20, 60.0);
        let hit_near = sources.sample([100.0, 5.0, 0.0], 30, 60.0);
        let after = sources.sample([100.0, 5.0, 0.0], 120, 60.0);
        assert_eq!(before.overpressure_pa, 0.0, "zero before arrival");
        assert!(
            hit_near.overpressure_pa > 200_000.0,
            "strong overpressure at 100 m"
        );
        assert!(hit_near.velocity[0] > 100.0, "radial outward particle velocity");
        assert_eq!(after.overpressure_pa, 0.0, "zero after short duration passes");

        // At 1500 m: arrives at t = 1500/343 = 4.373 s -> tick ~10 + 263 = 273.
        let hit_far = sources.sample([1500.0, 5.0, 0.0], 275, 60.0);
        assert!(
            hit_far.overpressure_pa > 5_000.0,
            "still strong at 1.5 km: {}",
            hit_far.overpressure_pa
        );
        assert!(
            hit_far.overpressure_pa < hit_near.overpressure_pa * 0.1,
            "falls off sharply with distance"
        );
        assert!(hit_far.velocity[0] > 15.0 && hit_far.velocity[2].abs() < 1.0e-3);
    }

    #[test]
    fn shock_front_at_1500m_creates_radial_blowdown_grass_flatten_snaps_and_fells() {
        let mut forest = BlowdownForest::new(0x1234_5678);
        let conifer = forest.add_species(BlowdownSpecies::from_preset("conifer", 16.0, 0.16));
        let broadleaf = forest.add_species(BlowdownSpecies::from_preset("broadleaf_tree", 14.0, 0.15));
        let grass = forest.add_species(BlowdownSpecies::from_preset("grass_clump", 0.5, 0.005));

        // Place trees and grass all around a 1.5 km ring (every 10 degrees).
        let mut tree_indices = Vec::new();
        let mut grass_indices = Vec::new();
        for k in 0..36u32 {
            let ang = (k as f32) * std::f32::consts::TAU / 36.0;
            let r = 1500.0;
            let (x, z) = (r * ang.cos(), r * ang.sin());
            let sp = if k.is_multiple_of(2) { conifer } else { broadleaf };
            tree_indices.push(forest.add_instance(sp, [x, 0.0, z], 1.0));
            grass_indices.push(forest.add_instance(grass, [x * 0.99, 0.0, z * 0.99], 1.0));
        }

        let mut sources = FoliageForceSources::default();
        sources
            .add(
                [0.0, 0.0, 0.0],
                FoliageForceKind::shock_front(343.0, 750_000.0, 0.9, 0),
                None,
            )
            .expect("shock");

        // Step 8 seconds (480 ticks at 60 Hz) so the front passes 1.5 km (~4.37 s) and felled trees
        // finish tipping under gravity.
        for tick in 0..480u64 {
            forest.step(tick, 60.0, [0.0, 0.0], &sources);
        }

        let mut grass_flattened = 0usize;
        let mut trees_snapped = 0usize;
        let mut trees_felled = 0usize;
        let mut radial_aligned = 0usize;
        let mut leaned_total = 0usize;

        for &gi in &grass_indices {
            let st = forest.instance_state(gi as usize).expect("grass");
            assert_eq!(st.fracture, ForestFractureKind::Intact, "grass does not snap");
            if st.flatten >= 0.7 {
                grass_flattened += 1;
            }
            let r = st.position[0].hypot(st.position[2]);
            let (rx, rz) = (st.position[0] / r, st.position[2] / r);
            let l = st.lean_xz[0].hypot(st.lean_xz[1]);
            assert!(l > 0.5, "grass leaned strongly: {l}");
            let dot = (st.lean_xz[0] / l) * rx + (st.lean_xz[1] / l) * rz;
            assert!(dot > 0.98, "grass flattens radially outward: dot={dot}");
        }

        for &ti in &tree_indices {
            let st = forest.instance_state(ti as usize).expect("tree");
            if st.fracture != ForestFractureKind::Intact {
                trees_snapped += 1;
            }
            if st.felled {
                trees_felled += 1;
            }
            let l = st.lean_xz[0].hypot(st.lean_xz[1]);
            if l > 0.1 {
                leaned_total += 1;
                let r = st.position[0].hypot(st.position[2]);
                let (rx, rz) = (st.position[0] / r, st.position[2] / r);
                let dot = (st.lean_xz[0] / l) * rx + (st.lean_xz[1] / l) * rz;
                if dot > 0.98 {
                    radial_aligned += 1;
                }
            }
        }

        assert_eq!(
            grass_flattened,
            grass_indices.len(),
            "all grass at 1.5 km flattens"
        );
        assert!(trees_snapped > 0, "some trees snap at 1.5 km");
        assert!(trees_felled > 0, "some trees fell at 1.5 km");
        assert_eq!(
            radial_aligned, leaned_total,
            "every leaned/felled tree points radially away from center"
        );

        // Snapshot round-trip (binary and RON) preserves the aftermath exactly.
        let snap = forest.snapshot();
        let bytes = snap.to_bytes();
        let decoded = BlowdownForestSnapshot::from_bytes(&bytes).expect("bin decode");
        assert_eq!(decoded, snap);
        let ron_text = snap.to_ron_string().expect("ron encode");
        let ron_decoded = BlowdownForestSnapshot::from_ron_str(&ron_text).expect("ron decode");
        assert_eq!(ron_decoded, snap);

        let mut fresh = BlowdownForest::new(0x1234_5678);
        let c2 = fresh.add_species(BlowdownSpecies::from_preset("conifer", 16.0, 0.16));
        let b2 = fresh.add_species(BlowdownSpecies::from_preset("broadleaf_tree", 14.0, 0.15));
        let g2 = fresh.add_species(BlowdownSpecies::from_preset("grass_clump", 0.5, 0.005));
        for k in 0..36u32 {
            let ang = (k as f32) * std::f32::consts::TAU / 36.0;
            let r = 1500.0;
            let (x, z) = (r * ang.cos(), r * ang.sin());
            let sp = if k.is_multiple_of(2) { c2 } else { b2 };
            fresh.add_instance(sp, [x, 0.0, z], 1.0);
            fresh.add_instance(g2, [x * 0.99, 0.0, z * 0.99], 1.0);
        }
        let restored = fresh.restore(&decoded);
        assert_eq!(restored, snap.damaged.len());
        assert_eq!(fresh.summary(), forest.summary());
    }

    #[test]
    fn fixed_step_blowdown_is_bit_for_bit_deterministic() {
        let run = || {
            let mut forest = BlowdownForest::new(0xCAFE_BEEF);
            let sp0 = forest.add_species(BlowdownSpecies::from_preset("conifer", 15.0, 0.15));
            let sp1 = forest.add_species(BlowdownSpecies::from_preset("grass_clump", 0.4, 0.005));
            for i in 0..100u32 {
                let x = (i as f32 - 50.0) * 12.0;
                let z = ((i % 7) as f32 - 3.0) * 15.0;
                forest.add_instance(if i.is_multiple_of(3) { sp1 } else { sp0 }, [x, 0.0, z], 1.0);
            }
            let mut sources = FoliageForceSources::default();
            let dw = sources
                .add(
                    [0.0, 10.0, 0.0],
                    FoliageForceKind::downwash_from_thrust(8_000.0),
                    None,
                )
                .expect("dw");
            sources
                .add(
                    [0.0, 0.0, 0.0],
                    FoliageForceKind::shock_front(300.0, 350_000.0, 0.7, 30),
                    None,
                )
                .expect("shock");
            for tick in 0..240u64 {
                sources.set_position(dw, [-20.0 + tick as f32 * 0.25, 10.0, 0.0]);
                forest.step(tick, 60.0, [2.0, -1.0], &sources);
            }
            (forest.state_digest(), forest.summary(), forest.take_fractures())
        };
        let a = run();
        let b = run();
        assert_eq!(a, b);
    }
}
