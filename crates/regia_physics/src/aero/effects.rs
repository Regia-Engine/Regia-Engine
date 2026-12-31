// SPDX-License-Identifier: MPL-2.0
// Source: textbook closed forms, derived in ADR-16843 and listed in docs/provenance.md: far-field
// lifting-line downwash 2·CL/(pi·AR) with a transport lag, the exponential fit of the image-vortex
// ground-effect factor, actuator-disc momentum theory for the slipstream, rigid-rotor torque and
// gyroscopic moment, the Prandtl-Glauert rule on a lifting-line slope and a fourth-power drag rise.
// The immersed-span split, the bounds and the two-angle stall switch are this crate's own design; no
// third-party code.

//! Opt-in aerodynamic effects on top of the strip-theory model (ADR-16843).
//!
//! Every effect is off in [`AeroEffects::default`] and [`EngineConfig::propeller`] is `None`, and an
//! aircraft without effects runs the plain model's code, bit for bit. Each effect is independent:
//!
//! - **Downwash** ([`Downwash`]): the wings turn the air behind them down by `ε = 2·CL/(π·AR)`; a
//!   tailplane aft of the wings meets the value they shed `l/V` ago, in whole fixed steps.
//! - **Ground effect** ([`AeroEffects::ground_effect`]): near the ground the induced angle and the
//!   induced drag of wings and tailplanes fall by [`ground_factor`]`(h/b)`. The height comes from one
//!   ray straight down from the center of mass, with the gear rays' layers.
//! - **Propeller** ([`PropellerEffects`]): the slipstream raises the airspeed over the part of each
//!   surface inside its tube, the shaft torque reacts on the airframe, and the spinning mass gives a
//!   gyroscopic moment. There is no P-factor and no slipstream swirl.
//! - **Compressibility** ([`Compressibility`]): the lift slope grows by the Prandtl-Glauert rule up to
//!   the drag-rise Mach number and holds its value there after it; wave drag grows with the fourth
//!   power of the Mach number and stops at a peak. Neither has a singularity at Mach 1.
//! - **Stall hysteresis** ([`StallHysteresis`]): a surface separates at its stall angle and
//!   reattaches at a smaller one.
//!
//! [`evaluate_effects`] is the stateful step an [`Aircraft`](super::Aircraft) runs;
//! [`evaluate_loads`](super::evaluate_loads) gives the settled loads in free air.

use regia_core::math::Vec3;
use regia_core::math::det::quat_rotate;
use regia_detsim::math as det_math;
use serde::{Deserialize, Serialize};

use super::{
    AeroEnvironment, AeroError, AeroSurface, AircraftConfig, AircraftInput, EngineConfig, ISA_GAS_CONSTANT,
    ISA_SEA_LEVEL_DENSITY, Kinematics, Loads, MAX_ENGINES, MAX_SURFACES, STALL_MIN_SPEED, STILL_AIR,
    SurfaceCoefficients, SurfaceKind, SurfaceState, ThrustModel, UP, air_data, isa_pressure_temperature,
    summed_coefficients, wrap_angle,
};

/// Longest downwash delay kept, fixed steps. A longer delay (a very slow aircraft) uses the oldest value.
pub const MAX_DOWNWASH_DELAY: usize = 128;
/// Heights over this many spans count as free air (the factor is under 0.1 % there).
pub const GROUND_EFFECT_SPANS: f32 = 2.0;
/// The lowest height over span the ground-effect factor is evaluated at; the source fit's lower limit.
pub const GROUND_EFFECT_MIN_HEIGHT: f32 = 1.0 / 15.0;
/// Ratio of specific heats of air.
const GAMMA: f32 = 1.4;
/// `(0.1/80)^(1/3)`: how far the critical Mach number lies under the drag-rise Mach number, where
/// `d(20·(M − Mcr)⁴)/dM = 0.1`.
const CRITICAL_MACH_GAP: f32 = 0.107_721_73;

/// Which optional effects an aircraft has. The default is none.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AeroEffects {
    /// Wing downwash on tailplanes behind the wings.
    pub downwash: Option<Downwash>,
    /// Less induced angle and induced drag close to the ground.
    pub ground_effect: bool,
    /// Mach-number corrections.
    pub compressibility: Option<Compressibility>,
    /// A reattachment angle below the stall angle.
    pub stall_hysteresis: Option<StallHysteresis>,
}

/// Wing downwash at the tail.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Downwash {
    /// Scale on the far-field value `2·CL/(π·AR)`, 0..=2 (1 = the value itself; a tail out of the
    /// wake's plane or close behind the wing sees less).
    pub factor: f32,
}

impl Default for Downwash {
    fn default() -> Self {
        Self { factor: 1.0 }
    }
}

/// Mach-number corrections.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compressibility {
    /// The drag-rise Mach number, 0.3..=0.95: the lift correction stops growing here and the wave drag
    /// climbs with a slope of 0.1 per unit Mach.
    pub drag_rise_mach: f32,
    /// The largest wave-drag coefficient per surface, 0..=0.5.
    pub drag_rise_peak: f32,
}

impl Default for Compressibility {
    fn default() -> Self {
        Self {
            drag_rise_mach: 0.75,
            drag_rise_peak: 0.05,
        }
    }
}

/// Stall hysteresis.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StallHysteresis {
    /// How far below the stall angle a separated surface reattaches, degrees: over 0 and under every
    /// surface's stall angle.
    pub margin_deg: f32,
}

impl Default for StallHysteresis {
    fn default() -> Self {
        Self { margin_deg: 4.0 }
    }
}

/// What a propeller does besides its thrust. Only valid with [`ThrustModel::Propeller`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PropellerEffects {
    /// Disc radius, meters, 0.05..=10.
    pub radius: f32,
    /// Shaft speed, revolutions per minute, 100..=30 000 (constant: a governed propeller).
    pub rpm: f32,
    /// Moment of inertia of the spinning parts about the shaft, kg·m², 0..=10 000.
    pub spin_inertia: f32,
    /// Turns clockwise seen from behind (along the thrust).
    pub clockwise: bool,
    /// The slipstream speeds the air over the surfaces inside its tube.
    pub slipstream: bool,
    /// The shaft torque reacts on the airframe.
    pub torque: bool,
    /// Turning the airframe precesses the propeller.
    pub gyroscopic: bool,
}

impl Default for PropellerEffects {
    fn default() -> Self {
        Self {
            radius: 0.95,
            rpm: 2400.0,
            spin_inertia: 1.5,
            clockwise: true,
            slipstream: true,
            torque: true,
            gyroscopic: true,
        }
    }
}

impl AeroEffects {
    pub(super) fn validate(&self, surfaces: &[AeroSurface]) -> Result<(), AeroError> {
        let field = |name: &str| AeroError::InvalidConfig {
            field: format!("effects.{name}"),
        };
        if self.downwash.is_some_and(|d| !(0.0..=2.0).contains(&d.factor)) {
            return Err(field("downwash.factor"));
        }
        if let Some(c) = self.compressibility {
            if !(0.3..=0.95).contains(&c.drag_rise_mach) {
                return Err(field("compressibility.drag_rise_mach"));
            }
            if !(0.0..=0.5).contains(&c.drag_rise_peak) {
                return Err(field("compressibility.drag_rise_peak"));
            }
        }
        if let Some(h) = self.stall_hysteresis {
            let fits = surfaces.iter().all(|s| h.margin_deg < s.stall_angle_deg);
            if !(h.margin_deg > 0.0 && fits) {
                return Err(field("stall_hysteresis.margin_deg"));
            }
        }
        Ok(())
    }
}

impl PropellerEffects {
    /// The first invalid field, if any.
    pub(super) fn bad_field(&self) -> Option<&'static str> {
        [
            ((0.05..=10.0).contains(&self.radius), "radius"),
            ((100.0..=30_000.0).contains(&self.rpm), "rpm"),
            ((0.0..=10_000.0).contains(&self.spin_inertia), "spin_inertia"),
        ]
        .into_iter()
        .find_map(|(ok, name)| (!ok).then_some(name))
    }

    /// Shaft speed, rad/s.
    #[must_use]
    pub fn shaft_speed(&self) -> f32 {
        self.rpm * std::f32::consts::TAU / 60.0
    }

    /// The spin axis direction along the thrust axis: +1 clockwise from behind, −1 the other way.
    fn spin(&self) -> f32 {
        if self.clockwise { 1.0 } else { -1.0 }
    }
}

/// The part of the free-air induced angle and induced drag that the ground takes away at `height`
/// over `span` (a ratio): `σ = exp(−2.48·(2h/b)^0.768)`. The ratio is clamped to at least
/// [`GROUND_EFFECT_MIN_HEIGHT`]; at or over [`GROUND_EFFECT_SPANS`], and for NaN, the result is 0.
#[must_use]
pub fn ground_factor(height_over_span: f32) -> f32 {
    if height_over_span.is_nan() || height_over_span >= GROUND_EFFECT_SPANS {
        return 0.0;
    }
    let ratio = f64::from(height_over_span.max(GROUND_EFFECT_MIN_HEIGHT));
    det_math::exp_f64(-2.48 * det_math::powf_f64(2.0 * ratio, 0.768)) as f32
}

/// Far-field lifting-line downwash angle behind a wing, radians: `2·CL/(π·AR)`.
#[must_use]
pub fn far_field_downwash(cl: f32, aspect_ratio: f32) -> f32 {
    2.0 * cl / (std::f32::consts::PI * aspect_ratio)
}

/// The speed a propeller disc adds to the air passing through it, m/s (momentum theory):
/// `½·(−V + √(V² + 2T/(ρA)))`. The fully contracted slipstream gains twice this. 0 without thrust.
#[must_use]
pub fn induced_speed(thrust: f32, speed: f32, density: f32, radius: f32) -> f32 {
    let area = std::f32::consts::PI * radius * radius;
    let loading = 2.0 * thrust / (density * area);
    if loading.is_finite() && loading > 0.0 {
        0.5 * ((speed * speed + loading).sqrt() - speed)
    } else {
        0.0
    }
}

impl Compressibility {
    /// The Prandtl-Glauert `β = √(1 − M²)`, with `M` held at the drag-rise Mach number above it, so
    /// `1/β` is bounded.
    #[must_use]
    pub fn beta(&self, mach: f32) -> f32 {
        let mach = mach.clamp(0.0, self.drag_rise_mach);
        (1.0 - mach * mach).sqrt()
    }

    /// The wave-drag coefficient: `20·(M − Mcr)⁴` over the critical Mach number, at most the peak.
    #[must_use]
    pub fn wave_drag(&self, mach: f32) -> f32 {
        let over = (mach - (self.drag_rise_mach - CRITICAL_MACH_GAP)).max(0.0);
        let square = over * over;
        (20.0 * square * square).min(self.drag_rise_peak)
    }
}

/// The effects' memory between steps: the wings' past downwash and one separation flag per surface.
/// Part of an [`AircraftSnapshot`](super::snapshot::AircraftSnapshot).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectState {
    downwash: [f32; MAX_DOWNWASH_DELAY],
    /// Where the next downwash value goes.
    head: usize,
    /// `downwash` holds real values (the first step fills all of it).
    primed: bool,
    separated: [bool; MAX_SURFACES],
}

impl Default for EffectState {
    fn default() -> Self {
        Self {
            downwash: [0.0; MAX_DOWNWASH_DELAY],
            head: 0,
            primed: false,
            separated: [false; MAX_SURFACES],
        }
    }
}

impl EffectState {
    /// Whether surface `index` is separated.
    #[must_use]
    pub fn separated(&self, index: usize) -> bool {
        self.separated.get(index).copied().unwrap_or(false)
    }

    /// The downwash shed `steps` steps before the last one, radians.
    #[must_use]
    pub fn past_downwash(&self, steps: usize) -> f32 {
        let back = steps.min(MAX_DOWNWASH_DELAY - 1) + 1;
        self.downwash[(self.head + MAX_DOWNWASH_DELAY - back) % MAX_DOWNWASH_DELAY]
    }

    fn push_downwash(&mut self, value: f32) {
        if !self.primed {
            self.downwash = [value; MAX_DOWNWASH_DELAY];
            self.primed = true;
        }
        self.downwash[self.head] = value;
        self.head = (self.head + 1) % MAX_DOWNWASH_DELAY;
    }

    /// Forgets the memory of effects that `config` does not have, and of surfaces it does not have.
    pub(super) fn fit(&mut self, config: &AircraftConfig) {
        if config.effects.downwash.is_none() {
            let separated = self.separated;
            *self = Self {
                separated,
                ..Self::default()
            };
        }
        let keep = if config.effects.stall_hysteresis.is_some() {
            config.active_surfaces().len()
        } else {
            0
        };
        self.separated.iter_mut().skip(keep).for_each(|s| *s = false);
    }
}

/// What the effects did to one surface in the last evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SurfaceEffects {
    /// Downwash angle met by the surface, radians (+ lowers its angle of attack).
    pub downwash: f32,
    /// The part of the induced angle and induced drag taken away by the ground, 0..1.
    pub ground_factor: f32,
    /// The part of the span inside a slipstream, 0..1.
    pub slipstream_fraction: f32,
    /// The largest speed a slipstream adds over the surface, m/s.
    pub slipstream_speed: f32,
    /// Lift added by the slipstream, newtons.
    pub slipstream_lift: f32,
    /// Mach number of the flow over the surface outside the slipstream (0 without compressibility).
    pub mach: f32,
    /// The Prandtl-Glauert factor `1/β` (1 without compressibility).
    pub compressibility_factor: f32,
    /// Wave-drag coefficient.
    pub wave_drag: f32,
    /// The surface is separated and waits for the reattachment angle (only with stall hysteresis).
    pub separated: bool,
}

/// What a propeller did besides its thrust in the last evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PropellerLoads {
    /// Speed added at the disc, m/s; the far slipstream gains twice this.
    pub induced_speed: f32,
    /// Shaft torque's reaction on the airframe, world N·m.
    pub reaction_torque: Vec3,
    /// Gyroscopic moment on the airframe, world N·m.
    pub gyroscopic_moment: Vec3,
}

/// Every effect's contribution to the last evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EffectReport {
    /// Downwash the wings shed now, radians.
    pub wing_downwash: f32,
    /// How many fixed steps old the downwash at the tail is.
    pub downwash_delay_steps: u32,
    /// Height of the center of mass over the ground, meters (`None` in free air or without ground
    /// effect).
    pub ground_height: Option<f32>,
    /// One entry per surface, in configuration order; the rest are defaults.
    pub surfaces: [SurfaceEffects; MAX_SURFACES],
    /// One entry per engine, in configuration order; the rest are defaults.
    pub engines: [PropellerLoads; MAX_ENGINES],
}

/// What the stateful evaluation needs besides the state of flight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectStep {
    /// The fixed step, seconds (> 0).
    pub dt: f32,
    /// Height of the center of mass over the ground, meters; `None` for free air.
    pub ground_height: Option<f32>,
}

/// The corrections one surface is evaluated with.
struct Corrections {
    ground: f32,
    compressibility: Option<Compressibility>,
    /// Speed of sound, m/s.
    sound: f32,
    /// The effective angle of attack the attached range ends at, radians.
    attached_limit: f32,
}

/// Coefficients with the Mach-number numbers that made them.
struct Corrected {
    coefficients: SurfaceCoefficients,
    mach: f32,
    factor: f32,
    wave_drag: f32,
}

impl AeroSurface {
    /// [`AeroSurface::coefficients`] with the ground, Mach-number and separation corrections. The
    /// aspect ratio becomes `AR/(1 − σ)`, the lift slope `2π·AR/(β·AR + 2)`, `cl0` scales with the
    /// slope (the zero-lift angle does not move) and the moment with `1/β`.
    fn corrected_coefficients(
        &self,
        alpha: f32,
        deflection: f32,
        speed: f32,
        with: &Corrections,
    ) -> Corrected {
        let (mach, beta, wave_drag) = match with.compressibility {
            Some(c) => {
                let mach = speed / with.sound;
                (mach, c.beta(mach), c.wave_drag(mach))
            }
            None => (0.0, 1.0, 0.0),
        };
        let ar = self.effective_aspect_ratio() / (1.0 - with.ground);
        let slope = std::f32::consts::TAU * ar / (beta * ar + 2.0);
        let cl0 = self.cl0 * (slope / self.lift_slope());
        let induced = |cl: f32| cl * cl / (std::f32::consts::PI * self.oswald * ar);
        let cd0 = self.cd0 + wave_drag;
        let cm_attached = (self.cm0 + self.flap_moment_slope() * deflection) / beta;
        let alpha_eff = wrap_angle(alpha + self.flap_effectiveness() * deflection);
        let limit = with.attached_limit;
        let magnitude = alpha_eff.abs();
        let coefficients = if magnitude <= limit {
            let cl = cl0 + slope * alpha_eff;
            SurfaceCoefficients {
                cl,
                cd: cd0 + induced(cl),
                cm: cm_attached,
                alpha_effective: alpha_eff,
                stalled: false,
            }
        } else {
            let held_cl = cl0 + slope * limit * alpha_eff.signum();
            let held_cd = cd0 + induced(held_cl);
            let (sin, cos) = det_math::sin_cos(alpha_eff);
            let cn = self.flat_plate_cn * sin;
            let plate_cl = cn * cos;
            let plate_cd = cd0 + cn * sin;
            let plate_cm = -cn * 0.25 * (1.0 - cos.abs());
            let x = ((magnitude - limit) / self.stall_blend_deg.to_radians()).clamp(0.0, 1.0);
            let t = x * x * (3.0 - 2.0 * x);
            SurfaceCoefficients {
                cl: held_cl + (plate_cl - held_cl) * t,
                cd: held_cd + (plate_cd - held_cd) * t,
                cm: cm_attached + (plate_cm - cm_attached) * t,
                alpha_effective: alpha_eff,
                stalled: true,
            }
        };
        Corrected {
            coefficients,
            mach,
            factor: 1.0 / beta,
            wave_drag,
        }
    }
}

/// One propeller's slipstream, body space.
#[derive(Clone, Copy, Default)]
struct Slipstream {
    hub: Vec3,
    direction: Vec3,
    speed: f32,
    induced: f32,
    radius: f32,
}

impl Slipstream {
    /// The part of `surface` inside the tube: `(share of the span, center of that part along the span
    /// axis in meters, added speed)`. The added speed grows from the disc's value to twice it with the
    /// distance aft, `vi·(1 + s/√(s² + R²))`, and the tube narrows to carry the same flow. A surface
    /// ahead of the disc is outside.
    fn immersed(&self, surface: &AeroSurface, span_axis: Vec3) -> Option<(f32, f32, f32)> {
        let from_hub = surface.position - self.hub;
        let aft = -from_hub.dot(self.direction);
        if self.induced <= 0.0 || aft <= 0.0 {
            return None;
        }
        let disc_sq = self.radius * self.radius;
        let added = self.induced * (1.0 + aft / (aft * aft + disc_sq).sqrt());
        let tube_sq = disc_sq * (self.speed + self.induced) / (self.speed + added);
        // The span line `offset + across · t`, seen along the tube axis, cut by the tube's circle.
        let offset = from_hub + self.direction * aft;
        let across = span_axis - self.direction * span_axis.dot(self.direction);
        let a = across.length_squared();
        let c = offset.length_squared() - tube_sq;
        let half = 0.5 * surface.span;
        if a < 1.0e-6 {
            return (c < 0.0).then_some((1.0, 0.0, added));
        }
        let b = offset.dot(across);
        let discriminant = b * b - a * c;
        if discriminant <= 0.0 {
            return None;
        }
        let root = discriminant.sqrt();
        let from = ((-b - root) / a).max(-half);
        let to = ((-b + root) / a).min(half);
        (to > from).then(|| ((to - from) / surface.span, 0.5 * (from + to), added))
    }
}

/// One surface's axes in world space.
struct Axes {
    chord: Vec3,
    normal: Vec3,
    span: Vec3,
}

/// The loads on a whole surface in one uniform flow.
struct Panel {
    alpha: f32,
    dynamic_pressure: f32,
    lift: f32,
    drag: f32,
    force: Vec3,
    moment: Vec3,
    corrected: Corrected,
}

fn panel(
    surface: &AeroSurface,
    axes: &Axes,
    velocity: Vec3,
    density: f32,
    deflection: f32,
    with: &Corrections,
) -> Panel {
    let vc = velocity.dot(axes.chord);
    let vn = velocity.dot(axes.normal);
    let speed_sq = vc * vc + vn * vn;
    if !(speed_sq > STILL_AIR * STILL_AIR && speed_sq.is_finite()) {
        return Panel {
            alpha: 0.0,
            dynamic_pressure: 0.0,
            lift: 0.0,
            drag: 0.0,
            force: Vec3::ZERO,
            moment: Vec3::ZERO,
            corrected: surface.corrected_coefficients(0.0, deflection, 0.0, with),
        };
    }
    let speed = speed_sq.sqrt();
    let alpha = det_math::atan2(-vn, vc);
    let corrected = surface.corrected_coefficients(alpha, deflection, speed, with);
    let coefficients = corrected.coefficients;
    let dynamic_pressure = 0.5 * density * speed_sq;
    let qs = dynamic_pressure * surface.area();
    let lift = coefficients.cl * qs;
    let drag = coefficients.cd * qs;
    let lift_dir = (axes.chord * -vn + axes.normal * vc) / speed;
    let drag_dir = -(axes.chord * vc + axes.normal * vn) / speed;
    Panel {
        alpha,
        dynamic_pressure,
        lift,
        drag,
        force: lift_dir * lift + drag_dir * drag,
        moment: axes.span * (coefficients.cm * qs * surface.chord),
        corrected,
    }
}

/// The wings as one lifting line: total area and area-weighted mean position along the body's Z axis.
/// `None` without a wing.
fn wing_line(config: &AircraftConfig) -> Option<(f32, f32)> {
    let (mut area, mut z) = (0.0, 0.0);
    for wing in config
        .active_surfaces()
        .iter()
        .filter(|s| s.kind == SurfaceKind::Wing)
    {
        area += wing.area();
        z += wing.area() * wing.position.z;
    }
    (area > 0.0).then(|| (area, z / area))
}

/// Evaluates `config` with its effects and advances their memory by one fixed step. Like
/// [`evaluate_loads`](super::evaluate_loads), it writes one entry per surface and engine into
/// `surfaces` and `thrusts`; a surface's angle, pressure and coefficients are those of the flow outside
/// any slipstream, its lift, drag and force are the whole surface's. Allocation-free.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "the plain evaluation's arguments plus the effects' step, memory and report"
)]
pub fn evaluate_effects(
    config: &AircraftConfig,
    kin: &Kinematics,
    input: &AircraftInput,
    env: &AeroEnvironment,
    step: &EffectStep,
    state: &mut EffectState,
    surfaces: &mut [SurfaceState],
    thrusts: &mut [f32],
    report: &mut EffectReport,
) -> Loads {
    let air = air_data(kin, env);
    let effects = &config.effects;
    let rotation = kin.rotation;
    let com_local = config.center_of_mass;
    let (_, temperature) = isa_pressure_temperature(air.altitude);
    let sound = (GAMMA * ISA_GAS_CONSTANT * temperature).sqrt();
    *report = EffectReport {
        ground_height: step.ground_height.filter(|_| effects.ground_effect),
        ..EffectReport::default()
    };
    let mut aero_force = Vec3::ZERO;
    let mut thrust_force = Vec3::ZERO;
    let mut torque = Vec3::ZERO;
    let mut stalled = false;

    let mut slipstreams = [Slipstream::default(); MAX_ENGINES];
    for (index, (engine, out)) in config.engines.iter().zip(thrusts.iter_mut()).enumerate() {
        let direction = engine.direction.normalize_or_zero();
        let axis = quat_rotate(rotation, direction);
        let arm = quat_rotate(rotation, engine.position - com_local);
        let at = kin.linear_velocity + kin.angular_velocity.cross(arm) - env.wind;
        let speed = at.dot(axis);
        let thrust = engine.thrust(input.throttle, speed, air.density);
        *out = thrust;
        let force = axis * thrust;
        thrust_force += force;
        torque += arm.cross(force);
        let (Some(propeller), ThrustModel::Propeller { power, .. }) = (engine.propeller, engine.model) else {
            continue;
        };
        let mut loads = PropellerLoads::default();
        if propeller.slipstream {
            let speed = speed.max(0.0);
            loads.induced_speed = induced_speed(thrust, speed, air.density, propeller.radius);
            slipstreams[index] = Slipstream {
                hub: engine.position,
                direction,
                speed,
                induced: loads.induced_speed,
                radius: propeller.radius,
            };
        }
        let spin = axis * (propeller.spin() * propeller.shaft_speed());
        if propeller.torque {
            let shaft_power = input.throttle.clamp(0.0, 1.0) * power * (air.density / ISA_SEA_LEVEL_DENSITY);
            loads.reaction_torque = axis * (-propeller.spin() * shaft_power / propeller.shaft_speed());
            torque += loads.reaction_torque;
        }
        if propeller.gyroscopic {
            loads.gyroscopic_moment = (spin * propeller.spin_inertia).cross(kin.angular_velocity);
            torque += loads.gyroscopic_moment;
        }
        report.engines[index] = loads;
    }

    // Wings first: the tail needs the downwash they shed in this step when the delay is zero steps.
    let wing_line = effects.downwash.and(wing_line(config));
    let mut shed = 0.0;
    for wings in [true, false] {
        if !wings && let (Some(downwash), Some((area, _))) = (effects.downwash, wing_line) {
            report.wing_downwash = downwash.factor * shed / area;
            state.push_downwash(report.wing_downwash);
        }
        for (index, (surface, out)) in config
            .active_surfaces()
            .iter()
            .zip(surfaces.iter_mut())
            .enumerate()
        {
            if (surface.kind == SurfaceKind::Wing) != wings {
                continue;
            }
            let (chord, normal, span) = surface.axes();
            let axes = Axes {
                chord: quat_rotate(rotation, chord),
                normal: quat_rotate(rotation, normal),
                span: quat_rotate(rotation, span),
            };
            let arm = quat_rotate(rotation, surface.position - com_local);
            let mut velocity = kin.linear_velocity + kin.angular_velocity.cross(arm) - env.wind;
            let deflection = surface.deflection(input);
            let mut seen = SurfaceEffects::default();
            if surface.kind == SurfaceKind::Tailplane
                && let Some((_, wing_z)) = wing_line
            {
                let length = surface.position.z - wing_z;
                if length > 0.0 {
                    let steps = delay_steps(length, air.airspeed, step.dt);
                    seen.downwash = state.past_downwash(steps);
                    report.downwash_delay_steps = steps as u32;
                    // Air moving down past the tail is the tail moving up through it.
                    velocity += quat_rotate(rotation, UP) * (seen.downwash * air.airspeed);
                }
            }
            if surface.kind != SurfaceKind::Fin
                && let Some(height) = report.ground_height
            {
                let wingspan = surface.effective_aspect_ratio() * surface.chord;
                seen.ground_factor = ground_factor((height + arm.y) / wingspan);
            }
            // The immersed parts, never more than the whole span over all propellers.
            let mut parts = [(0.0_f32, 0.0_f32, Vec3::ZERO); MAX_ENGINES];
            let mut mean = velocity;
            for (part, stream) in parts.iter_mut().zip(&slipstreams[..config.engines.len()]) {
                let Some((share, center, added)) = stream.immersed(surface, span) else {
                    continue;
                };
                let share = share.min(1.0 - seen.slipstream_fraction);
                let gain = quat_rotate(rotation, stream.direction) * added;
                *part = (share, center, gain);
                mean += gain * share;
                seen.slipstream_fraction += share;
                seen.slipstream_speed = seen.slipstream_speed.max(added);
            }
            let stall = surface.stall_angle_deg.to_radians();
            let mut attached_limit = stall;
            if let Some(hysteresis) = effects.stall_hysteresis {
                let reattach = (surface.stall_angle_deg - hysteresis.margin_deg).to_radians();
                let alpha = effective_angle(surface, &axes, mean, deflection);
                let limit = if state.separated[index] { reattach } else { stall };
                state.separated[index] = alpha > limit;
                seen.separated = state.separated[index];
                if seen.separated {
                    attached_limit = reattach;
                }
            }
            let with = Corrections {
                ground: seen.ground_factor,
                compressibility: effects.compressibility,
                sound,
                attached_limit,
            };
            let free = panel(surface, &axes, velocity, air.density, deflection, &with);
            seen.mach = free.corrected.mach;
            seen.compressibility_factor = free.corrected.factor;
            seen.wave_drag = free.corrected.wave_drag;
            let coefficients = free.corrected.coefficients;
            let (mut lift, mut drag, mut force) = (free.lift, free.drag, free.force);
            torque += arm.cross(free.force) + free.moment;
            for (share, center, gain) in parts {
                if share <= 0.0 {
                    continue;
                }
                // The immersed part trades its free-stream load for its slipstream load, at its own place.
                let wash = panel(surface, &axes, velocity + gain, air.density, deflection, &with);
                let extra = (wash.force - free.force) * share;
                let extra_lift = (wash.lift - free.lift) * share;
                seen.slipstream_lift += extra_lift;
                lift += extra_lift;
                drag += (wash.drag - free.drag) * share;
                force += extra;
                torque += (arm + axes.span * center).cross(extra) + (wash.moment - free.moment) * share;
            }
            aero_force += force;
            if wings {
                stalled |=
                    coefficients.stalled && velocity.length_squared() > STALL_MIN_SPEED * STALL_MIN_SPEED;
                // `AR/(1 − σ)` is the aspect ratio in ground effect, so its downwash fades with it.
                shed += surface.area()
                    * far_field_downwash(coefficients.cl, surface.effective_aspect_ratio())
                    * (1.0 - seen.ground_factor);
            }
            *out = SurfaceState {
                alpha: free.alpha,
                deflection,
                coefficients,
                dynamic_pressure: free.dynamic_pressure,
                lift,
                drag,
                force,
            };
            report.surfaces[index] = seen;
        }
    }

    let air_velocity = kin.linear_velocity - env.wind;
    if air.airspeed > STILL_AIR && air.airspeed.is_finite() {
        aero_force += -air_velocity / air.airspeed * (air.dynamic_pressure * config.drag_area());
    }
    let (cl, cd) = summed_coefficients(config, rotation, air_velocity, &air, aero_force);
    Loads {
        aero_force,
        thrust_force,
        torque,
        air,
        cl,
        cd,
        stalled,
    }
}

/// The time air takes from the wings to the tail, in whole steps (rounded), at most the memory's length.
fn delay_steps(length: f32, airspeed: f32, dt: f32) -> usize {
    let longest = (MAX_DOWNWASH_DELAY - 1) as f32;
    let steps = length / (airspeed.max(STILL_AIR) * dt);
    // The cast truncates, so the half rounds to the nearest step; a NaN airspeed gives 0.
    (steps + 0.5).clamp(0.0, longest) as usize
}

/// The magnitude of a surface's effective angle of attack in `velocity`, radians.
fn effective_angle(surface: &AeroSurface, axes: &Axes, velocity: Vec3, deflection: f32) -> f32 {
    let (vc, vn) = (velocity.dot(axes.chord), velocity.dot(axes.normal));
    // A NaN velocity compares false and counts as still air.
    let moving = vc * vc + vn * vn > STILL_AIR * STILL_AIR;
    let alpha = if moving { det_math::atan2(-vn, vc) } else { 0.0 };
    wrap_angle(alpha + surface.flap_effectiveness() * deflection).abs()
}

/// The settled loads of a configuration with effects: free air, a delay that has passed and surfaces that
/// separate at their stall angle.
pub(super) fn evaluate_settled(
    config: &AircraftConfig,
    kin: &Kinematics,
    input: &AircraftInput,
    env: &AeroEnvironment,
    surfaces: &mut [SurfaceState],
    thrusts: &mut [f32],
) -> Loads {
    let step = EffectStep {
        dt: 1.0,
        ground_height: None,
    };
    evaluate_effects(
        config,
        kin,
        input,
        env,
        &step,
        &mut EffectState::default(),
        surfaces,
        thrusts,
        &mut EffectReport::default(),
    )
}

impl AircraftConfig {
    /// Whether any optional effect is on. Without one the plain model runs.
    #[must_use]
    pub fn has_effects(&self) -> bool {
        self.effects != AeroEffects::default()
            || self.engines.iter().any(|e: &EngineConfig| e.propeller.is_some())
    }

    /// How far down the ground-effect ray reaches, meters: [`GROUND_EFFECT_SPANS`] of the widest wing
    /// or tailplane, plus the body's own depth.
    pub(super) fn ground_effect_reach(&self) -> f32 {
        self.active_surfaces()
            .iter()
            .filter(|s| s.kind != SurfaceKind::Fin)
            .map(|s| {
                GROUND_EFFECT_SPANS * s.effective_aspect_ratio() * s.chord
                    + (s.position - self.center_of_mass).length()
            })
            .fold(0.0, f32::max)
    }
}
