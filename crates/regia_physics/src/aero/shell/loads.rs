// SPDX-License-Identifier: MPL-2.0
//! The load evaluator: force and torque of an [`AeroShell`] moving through air and water
//! (ADR-16960, ADR-17097, ADR-17126).

use std::f32::consts::PI;

use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};

use super::{AeroPatch, AeroSection, AeroShell, MAX_PATCHES};
use crate::aero::entry::{measure_waterplane, water_entry_impulse};
use crate::aero::fluid::{
    BodyMassProps, FluidBodyState, FluidSample, FluidSampler, FluidStepOutput, PatchFluidInfo, SymMat3,
    sample_shell_points,
};
use crate::aero::{AeroEnvironment, Kinematics, isa_density};

/// Squared air speed below which a patch has no load, (m/s)².
const STILL: f32 = 1e-8;
/// Pressure coefficient of a face square to the flow, on the side that meets it.
const WINDWARD_PRESSURE: f32 = 0.66;
/// Suction coefficient of a face square to the flow, on the side that trails.
const LEEWARD_PRESSURE: f32 = 0.34;
/// Skin friction coefficient on the wetted area: a turbulent layer at a Reynolds number near 10⁶.
const SKIN_FRICTION: f32 = 0.004;
/// Span efficiency of the induced drag.
const SPAN_EFFICIENCY: f32 = 0.9;
/// Sine of the angle where the flow starts to separate on a wing of high aspect ratio (12°).
const STALL_START: f32 = 0.21;
/// How much later a short wing separates, at aspect ratio zero.
const STALL_DELAY: f32 = 0.4;
/// Sine range over which the loads change from attached flow to a flat plate.
const STALL_WIDTH: f32 = 0.17;
/// Normal force coefficient of a broadside plate: at aspect ratio zero, and its rise per unit.
const PLATE: [f32; 2] = [1.11, 0.018];
/// The plate's normal force rises with the aspect ratio up to here.
const PLATE_ASPECT_MAX: f32 = 50.0;
/// Aspect ratios below this are read as this.
const ASPECT_MIN: f32 = 1e-3;
/// Free-surface wave-radiation damping ratio on heave/pitch/roll while straddling the waterline.
const WAVE_RADIATION_ZETA: f32 = 0.25;
/// Submerged-share band factor `4 f (1 - f)` below which wave-radiation damping is skipped.
const RADIATION_BAND_MIN: f32 = 1.0e-3;

/// Force and torque of the air or liquid on a body, world space.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ShellLoads {
    /// Force, newtons.
    pub force: Vec3,
    /// Torque about the center of mass, newton meters.
    pub torque: Vec3,
}

/// The fluid at one point.
#[derive(Clone, Copy)]
struct Air {
    density: f32,
    /// Velocity of the fluid, body axes.
    velocity: Vec3,
}

/// The air around the body. Every patch asks [`AirField::at`], so a field that varies from place
/// to place only has to change that function.
struct AirField {
    everywhere: Air,
}

impl AirField {
    /// The air at a point of the body, body frame.
    fn at(&self, _point: Vec3) -> Air {
        self.everywhere
    }
}

/// How a patch's condition changes its loads: factors on lift, on drag and on the stall angle.
#[derive(Clone, Copy)]
struct ConditionFactors {
    lift: f32,
    drag: f32,
    stall: f32,
}

/// The factors for a condition. Every condition flies as whole for now.
fn condition_factors(_condition: f32) -> ConditionFactors {
    ConditionFactors {
        lift: 1.0,
        drag: 1.0,
        stall: 1.0,
    }
}

/// Smooth step from 0 at `x ≤ 0` to 1 at `x ≥ 1`, level at both ends.
fn smooth(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Lift and drag coefficients of a thin section's element. The lift is per sine of the angle.
struct ThinCoefficients {
    lift: f32,
    drag: f32,
}

/// Coefficients at the sine `s` and cosine `c` (≥ 0) of the angle between the flow and the plane,
/// for a flow along `in_plane`, the part of the unit flow vector in the plane.
fn thin_coefficients(
    section: &AeroSection,
    s: f32,
    c: f32,
    in_plane: Vec3,
    whole: ConditionFactors,
) -> ThinCoefficients {
    let [long, short] = section.extents;
    let plate_aspect = (long / short.max(f32::MIN_POSITIVE)).min(PLATE_ASPECT_MAX);
    let plate = PLATE[0] + PLATE[1] * plate_aspect;
    let aspect = section
        .aspect_ratio(in_plane)
        .unwrap_or(plate_aspect)
        .max(ASPECT_MIN);
    let slope = 2.0 * PI * aspect / (2.0 + (aspect * aspect + 4.0).sqrt());
    let attached = slope * s * c;
    let induced = attached * attached / (PI * SPAN_EFFICIENCY * aspect);
    let start = (STALL_START + STALL_DELAY / (1.0 + 0.5 * aspect * aspect)) * whole.stall;
    let separated = smooth((s.abs() - start) / STALL_WIDTH);
    ThinCoefficients {
        lift: (slope + (plate - slope) * separated) * whole.lift,
        drag: (induced + (plate * s * s - induced) * separated) * whole.drag,
    }
}

/// The air's force and torque on a moving shell.
///
/// `center_of_mass` is in the shell's frame; `kinematics` gives its pose and motion in the world.
/// The density is the standard atmosphere's at the center of mass. Allocates nothing. Values that
/// are not finite give zero loads.
#[must_use]
pub fn shell_loads(
    shell: &AeroShell,
    kinematics: &Kinematics,
    environment: &AeroEnvironment,
    center_of_mass: Vec3,
) -> ShellLoads {
    let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
    visit_loads(
        shell,
        kinematics,
        environment,
        center_of_mass,
        &[],
        |_, arm, load| {
            force += load;
            torque += arm.cross(load);
        },
    );
    to_world(kinematics.rotation, force, torque)
}

/// Body-frame sums as world loads; sums that are not finite give zero loads.
pub(in crate::aero) fn to_world(rotation: Quat, force: Vec3, torque: Vec3) -> ShellLoads {
    if !(force.is_finite() && torque.is_finite()) {
        return ShellLoads::default();
    }
    ShellLoads {
        force: quat_rotate(rotation, force),
        torque: quat_rotate(rotation, torque),
    }
}

/// Evaluates bluff pressure, skin friction, and thin-section lift/drag for one patch in a uniform
/// medium `fluid` scaled by `area_scale` (1.0 for pure air or pure water, or dry/wet shares across
/// the surface).
#[expect(
    clippy::too_many_arguments,
    reason = "hot per-patch kernel passing body-space kinematics and fluid state without heap allocation"
)]
fn emit_patch_medium(
    index: usize,
    patch: &AeroPatch,
    section: Option<&AeroSection>,
    thin_weight: f32,
    whole: ConditionFactors,
    arm: Vec3,
    linear: Vec3,
    angular: Vec3,
    fluid: &Air,
    area_scale: f32,
    mut push: impl FnMut(usize, Vec3, Vec3),
) {
    let velocity_at = |at_arm: Vec3| linear + angular.cross(at_arm) - fluid.velocity;
    let velocity = velocity_at(arm);
    let speed_squared = velocity.length_squared();
    if speed_squared > STILL {
        let normal_speed = velocity.dot(patch.normal);
        let along = velocity - patch.normal * normal_speed;
        let half_mass = 0.5 * fluid.density * (patch.area * area_scale) * whole.drag;
        let mut load = along * (-half_mass * SKIN_FRICTION * along.length());
        let bluff_weight = 1.0 - thin_weight;
        if bluff_weight > 0.0 {
            let pressure = if normal_speed > 0.0 {
                WINDWARD_PRESSURE
            } else {
                LEEWARD_PRESSURE
            };
            load -= patch.normal * (half_mass * bluff_weight * pressure * normal_speed * normal_speed.abs());
        }
        push(index, arm, load);
    }
    if let Some(section) = section
        && thin_weight > 0.0
    {
        let normal = patch.plane_normal;
        let middle = arm - patch.normal * (patch.thickness * 0.5);
        // The load acts upwind of the element: a quarter of the chord along the flow at small
        // angles, nothing when the flow is broadside.
        let velocity = velocity_at(middle);
        let speed_squared = velocity.length_squared();
        if speed_squared <= STILL {
            return;
        }
        let flow = velocity / speed_squared.sqrt();
        let in_plane = flow - normal * flow.dot(normal);
        let load_arm = middle + in_plane * (0.25 * section.extent_squared(in_plane).sqrt());
        // The velocity where the load acts, so that lift does no work and drag only takes.
        let velocity = velocity_at(load_arm);
        let speed_squared = velocity.length_squared();
        if speed_squared <= STILL {
            return;
        }
        let flow = velocity / speed_squared.sqrt();
        let s = flow.dot(normal);
        let in_plane = flow - normal * s;
        let coefficients = thin_coefficients(section, s, in_plane.length(), in_plane, whole);
        // Two patches, one on each side, share the element.
        let area = 0.5 * (patch.area * area_scale) * patch.normal.dot(normal).abs() * thin_weight;
        let pressure = 0.5 * fluid.density * speed_squared * area;
        let lift = (normal - flow * s) * (-coefficients.lift * s);
        push(index, load_arm, (lift - flow * coefficients.drag) * pressure);
    }
}

/// Calls `push` with every load on the shell: the patch's index, the arm from the center of mass and
/// the force, both in the body's frame. A patch whose entry in `covered` is true carries nothing;
/// patches past the end of `covered` count as uncovered. Allocates nothing.
pub(in crate::aero) fn visit_loads(
    shell: &AeroShell,
    kinematics: &Kinematics,
    environment: &AeroEnvironment,
    center_of_mass: Vec3,
    covered: &[bool],
    mut push: impl FnMut(usize, Vec3, Vec3),
) {
    let rotation = kinematics.rotation;
    let to_body = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);
    let linear = quat_rotate(to_body, kinematics.linear_velocity);
    let angular = quat_rotate(to_body, kinematics.angular_velocity);
    let field = AirField {
        everywhere: Air {
            density: isa_density(kinematics.center_of_mass.y - environment.sea_level_y),
            velocity: quat_rotate(to_body, environment.wind),
        },
    };
    // The body's velocity through the air at an arm from the center of mass.
    let velocity_at = |arm: Vec3, air: &Air| linear + angular.cross(arm) - air.velocity;
    for (index, patch) in shell.patches().iter().enumerate() {
        if covered.get(index).copied().unwrap_or(false) {
            continue;
        }
        let whole = condition_factors(patch.condition);
        let air = field.at(patch.center);
        let arm = patch.center - center_of_mass;
        let velocity = velocity_at(arm, &air);
        let speed_squared = velocity.length_squared();
        let section = patch
            .section
            .and_then(|index| shell.sections().get(usize::from(index)));
        let thin_weight = if section.is_some() {
            patch.thin_weight.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if speed_squared > STILL {
            let normal_speed = velocity.dot(patch.normal);
            let along = velocity - patch.normal * normal_speed;
            let half_mass = 0.5 * air.density * patch.area * whole.drag;
            let mut load = along * (-half_mass * SKIN_FRICTION * along.length());
            let bluff_weight = 1.0 - thin_weight;
            if bluff_weight > 0.0 {
                let pressure = if normal_speed > 0.0 {
                    WINDWARD_PRESSURE
                } else {
                    LEEWARD_PRESSURE
                };
                load -=
                    patch.normal * (half_mass * bluff_weight * pressure * normal_speed * normal_speed.abs());
            }
            push(index, arm, load);
        }
        if let Some(section) = section
            && thin_weight > 0.0
        {
            let normal = patch.plane_normal;
            let middle = arm - patch.normal * (patch.thickness * 0.5);
            // The load acts upwind of the element: a quarter of the chord along the flow at small
            // angles, nothing when the flow is broadside.
            let velocity = velocity_at(middle, &air);
            let speed_squared = velocity.length_squared();
            if speed_squared <= STILL {
                continue;
            }
            let flow = velocity / speed_squared.sqrt();
            let in_plane = flow - normal * flow.dot(normal);
            let arm = middle + in_plane * (0.25 * section.extent_squared(in_plane).sqrt());
            // The velocity where the load acts, so that lift does no work and drag only takes.
            let air = field.at(center_of_mass + arm);
            let velocity = velocity_at(arm, &air);
            let speed_squared = velocity.length_squared();
            if speed_squared <= STILL {
                continue;
            }
            let flow = velocity / speed_squared.sqrt();
            let s = flow.dot(normal);
            let in_plane = flow - normal * s;
            let coefficients = thin_coefficients(section, s, in_plane.length(), in_plane, whole);
            // Two patches, one on each side, share the element.
            let area = 0.5 * patch.area * patch.normal.dot(normal).abs() * thin_weight;
            let pressure = 0.5 * air.density * speed_squared * area;
            let lift = (normal - flow * s) * (-coefficients.lift * s);
            push(index, arm, (lift - flow * coefficients.drag) * pressure);
        }
    }
}

/// Hydrostatic and submersion breakdown of one patch for a given [`FluidSample`].
#[derive(Clone, Copy)]
struct PatchSubmersion {
    /// Hydrodynamic submerged share `0..=1` (smooth even on horizontal faces).
    f_hydro: f32,
    /// Exact geometric submerged share `0..=1` on `[-e_geom, +e_geom]`.
    f_geom: f32,
    /// Effective fluid density at this patch, kg/m³.
    eff_density: f32,
    /// Hydrostatic pressure force on this patch, body space, N.
    hydrostatic_force: Vec3,
    /// Center-of-pressure hydrostatic torque offset about `patch.center`, body space, N·m.
    hydrostatic_extra_torque: Vec3,
    /// Liquid upward surface normal in body space.
    u_body: Vec3,
    /// Liquid flow velocity in body space.
    flow_body: Vec3,
    /// Gravity acceleration along `-u_world` (`> 0` downward into liquid).
    g_along: f32,
}

fn patch_submersion(
    patch: &AeroPatch,
    sample: &FluidSample,
    kinematics: &Kinematics,
    to_body: Quat,
    center_of_mass: Vec3,
    gravity: Vec3,
    air_density: f32,
) -> Option<PatchSubmersion> {
    if !sample.has_liquid() {
        return None;
    }
    let u_world = sample.unit_normal();
    let u_body = quat_rotate(to_body, u_world);
    let world_pos =
        kinematics.center_of_mass + quat_rotate(kinematics.rotation, patch.center - center_of_mass);
    let depth = (sample.surface_height - world_pos.y) * u_world.y;
    let spread = patch.spread_tensor();
    let sigma_sq = spread.quad_form(u_body).max(0.0);
    let e_geom = (3.0 * sigma_sq).sqrt();

    // Hydrodynamic submerged share uses a smooth band on the submerged side for horizontal patches
    // (where e_geom = 0) so forces cross the surface continuously without jumping above water.
    let delta = 0.5 * patch.area.sqrt();
    let lo = -e_geom;
    let hi = e_geom.max(delta);
    let f_hydro = if depth <= lo {
        0.0
    } else if depth >= hi {
        1.0
    } else {
        (depth - lo) / (hi - lo)
    };

    // Exact geometric submersion and mean depth on [-e_geom, +e_geom] for Divergence-Theorem
    // hydrostatics.
    let (f_geom, d_bar) = if e_geom > 1.0e-6 {
        if depth <= -e_geom {
            (0.0, 0.0)
        } else if depth >= e_geom {
            (1.0, depth)
        } else {
            let f = (depth + e_geom) / (2.0 * e_geom);
            (f, e_geom * f * f)
        }
    } else if depth > 0.0 {
        (1.0, depth)
    } else {
        (0.0, 0.0)
    };

    if f_hydro <= 0.0 && f_geom <= 0.0 {
        return None;
    }

    let g_along = -gravity.dot(u_world);
    let (hydrostatic_force, hydrostatic_extra_torque) =
        if f_geom > 0.0 && g_along > 0.0 && g_along.is_finite() {
            let rho_g = sample.density * g_along;
            let a_vec = patch.vector_area_body();
            let s_f = smooth(f_geom);
            let h_u = patch.normal_moment_mul(u_body);
            let force = (a_vec * (-d_bar) + h_u * s_f) * rho_g;
            let extra_torque = (spread.mul_vec(u_body) * (s_f * rho_g)).cross(a_vec);
            (force, extra_torque)
        } else {
            (Vec3::ZERO, Vec3::ZERO)
        };

    let eff_density = air_density + f_hydro * (sample.density - air_density);
    Some(PatchSubmersion {
        f_hydro,
        f_geom,
        eff_density,
        hydrostatic_force,
        hydrostatic_extra_torque,
        u_body,
        flow_body: quat_rotate(to_body, sample.flow_velocity),
        g_along: g_along.max(0.0),
    })
}

/// Event emitted by [`visit_fluid_loads`] for each patch without multiple mutable closures.
#[derive(Clone, Copy)]
pub(in crate::aero) enum FluidVisitEvent {
    Hydrodynamic {
        index: usize,
        arm: Vec3,
        force: Vec3,
    },
    Hydrostatic {
        index: usize,
        arm: Vec3,
        force: Vec3,
        extra_torque: Vec3,
    },
    Info {
        index: usize,
        info: PatchFluidInfo,
    },
}

/// Visits every fluid load on `shell` (hydrodynamic and hydrostatic) and records per-patch fluid
/// metadata. When `samples` has no valid liquid samples, delegates directly to [`visit_loads`] so
/// air-only loads are bit-identical with zero per-patch fluid work. Allocates nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "internal zero-allocation visitor shared by load queries, stepping, and reporting"
)]
pub(in crate::aero) fn visit_fluid_loads(
    shell: &AeroShell,
    kinematics: &Kinematics,
    environment: &AeroEnvironment,
    center_of_mass: Vec3,
    gravity: Vec3,
    covered: &[bool],
    samples: &[FluidSample],
    mut on_event: impl FnMut(FluidVisitEvent),
) {
    let air_density = isa_density(kinematics.center_of_mass.y - environment.sea_level_y);
    let any_liquid = !samples.is_empty() && samples.iter().any(FluidSample::has_liquid);
    if !any_liquid {
        for index in 0..shell.patches().len() {
            on_event(FluidVisitEvent::Info {
                index,
                info: PatchFluidInfo {
                    submerged_share: 0.0,
                    density: air_density,
                    hydrostatic_force: Vec3::ZERO,
                },
            });
        }
        visit_loads(
            shell,
            kinematics,
            environment,
            center_of_mass,
            covered,
            |index, arm, force| {
                on_event(FluidVisitEvent::Hydrodynamic { index, arm, force });
            },
        );
        return;
    }

    let rotation = kinematics.rotation;
    let to_body = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);
    let linear = quat_rotate(to_body, kinematics.linear_velocity);
    let angular = quat_rotate(to_body, kinematics.angular_velocity);
    let air = Air {
        density: air_density,
        velocity: quat_rotate(to_body, environment.wind),
    };

    for (index, patch) in shell.patches().iter().enumerate() {
        let sample = samples.get(index).copied().unwrap_or(FluidSample::AIR);
        let sub = patch_submersion(
            patch,
            &sample,
            kinematics,
            to_body,
            center_of_mass,
            gravity,
            air_density,
        );
        let info = match sub {
            Some(s) => PatchFluidInfo {
                submerged_share: s.f_hydro,
                density: s.eff_density,
                hydrostatic_force: s.hydrostatic_force,
            },
            None => PatchFluidInfo {
                submerged_share: 0.0,
                density: air_density,
                hydrostatic_force: Vec3::ZERO,
            },
        };
        on_event(FluidVisitEvent::Info { index, info });

        if covered.get(index).copied().unwrap_or(false) {
            continue;
        }
        let whole = condition_factors(patch.condition);
        let arm = patch.center - center_of_mass;
        let section = patch
            .section
            .and_then(|sec| shell.sections().get(usize::from(sec)));
        let thin_weight = if section.is_some() {
            patch.thin_weight.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let Some(s) = sub else {
            // Completely dry patch: exact same arithmetic as the air-only path.
            emit_patch_medium(
                index,
                patch,
                section,
                thin_weight,
                whole,
                arm,
                linear,
                angular,
                &air,
                1.0,
                |idx, a, f| {
                    on_event(FluidVisitEvent::Hydrodynamic {
                        index: idx,
                        arm: a,
                        force: f,
                    })
                },
            );
            continue;
        };

        if s.hydrostatic_force != Vec3::ZERO || s.hydrostatic_extra_torque != Vec3::ZERO {
            on_event(FluidVisitEvent::Hydrostatic {
                index,
                arm,
                force: s.hydrostatic_force,
                extra_torque: s.hydrostatic_extra_torque,
            });
        }

        let dry = 1.0 - s.f_hydro;
        if dry > 0.0 {
            emit_patch_medium(
                index,
                patch,
                section,
                thin_weight,
                whole,
                arm,
                linear,
                angular,
                &air,
                dry,
                |idx, a, f| {
                    on_event(FluidVisitEvent::Hydrodynamic {
                        index: idx,
                        arm: a,
                        force: f,
                    })
                },
            );
        }
        if s.f_hydro > 0.0 {
            let water = Air {
                density: sample.density,
                velocity: s.flow_body,
            };
            emit_patch_medium(
                index,
                patch,
                section,
                thin_weight,
                whole,
                arm,
                linear,
                angular,
                &water,
                s.f_hydro,
                |idx, a, f| {
                    on_event(FluidVisitEvent::Hydrodynamic {
                        index: idx,
                        arm: a,
                        force: f,
                    })
                },
            );
        }
    }
}

/// Instantaneous force and torque (hydrostatic buoyancy + air/water lift and drag) on `shell`
/// for a pre-sampled [`FluidSample`] slice.
///
/// When `samples` is empty or contains no liquid, runs the pure-air path bit-identically to
/// [`shell_loads`]. Allocates nothing.
#[must_use]
pub fn shell_fluid_loads(
    shell: &AeroShell,
    kinematics: &Kinematics,
    environment: &AeroEnvironment,
    center_of_mass: Vec3,
    gravity: Vec3,
    samples: &[FluidSample],
) -> ShellLoads {
    if samples.is_empty() || !samples.iter().any(FluidSample::has_liquid) {
        return shell_loads(shell, kinematics, environment, center_of_mass);
    }
    let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
    visit_fluid_loads(
        shell,
        kinematics,
        environment,
        center_of_mass,
        gravity,
        &[],
        samples,
        |event| match event {
            FluidVisitEvent::Hydrodynamic { arm, force: load, .. } => {
                force += load;
                torque += arm.cross(load);
            }
            FluidVisitEvent::Hydrostatic {
                arm,
                force: h_force,
                extra_torque,
                ..
            } => {
                force += h_force;
                torque += arm.cross(h_force) + extra_torque;
            }
            FluidVisitEvent::Info { .. } => {}
        },
    );
    to_world(kinematics.rotation, force, torque)
}

/// Instantaneous force and torque on `shell` queried through `sampler`.
///
/// When `!sampler.has_fluid()`, takes the pure-air branch directly with no per-patch sampling and
/// bit-identical outputs to [`shell_loads`]. Allocates nothing.
#[must_use]
pub fn shell_loads_with_sampler(
    shell: &AeroShell,
    kinematics: &Kinematics,
    environment: &AeroEnvironment,
    center_of_mass: Vec3,
    gravity: Vec3,
    sampler: &dyn FluidSampler,
) -> ShellLoads {
    if !sampler.has_fluid() {
        return shell_loads(shell, kinematics, environment, center_of_mass);
    }
    let mut samples = [FluidSample::AIR; MAX_PATCHES];
    let count = sample_shell_points(shell, kinematics, center_of_mass, sampler, &mut samples);
    shell_fluid_loads(
        shell,
        kinematics,
        environment,
        center_of_mass,
        gravity,
        &samples[..count],
    )
}

/// Evaluates one fixed step of unified air/water dynamics on `shell`, including hydrostatics,
/// lift/drag at patch density, Wagner water-entry slamming impulse, directional added mass and
/// added inertia, free-surface radiation damping, and implicit hydrostatic stabilization.
///
/// `external_wrench` is any non-fluid external `(force, torque)` in world space applied to the
/// body during the step so added mass scales the total acceleration consistently. Allocates
/// nothing.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "allocation-free step kernel taking plain step inputs explicitly for determinism"
)]
pub fn step_fluid_body(
    shell: &AeroShell,
    kinematics: &Kinematics,
    mass_props: &BodyMassProps,
    environment: &AeroEnvironment,
    gravity: Vec3,
    dt: f32,
    samples: &[FluidSample],
    external_wrench: (Vec3, Vec3),
    state: &mut FluidBodyState,
) -> FluidStepOutput {
    step_fluid_body_covered(
        shell,
        kinematics,
        mass_props,
        environment,
        gravity,
        dt,
        &[],
        samples,
        external_wrench,
        state,
    )
}

/// Same as [`step_fluid_body`] but queries `sampler` into a stack buffer. Allocates nothing.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "convenience wrapper mirroring step_fluid_body with a FluidSampler"
)]
pub fn step_fluid_body_with_sampler(
    shell: &AeroShell,
    kinematics: &Kinematics,
    mass_props: &BodyMassProps,
    environment: &AeroEnvironment,
    gravity: Vec3,
    dt: f32,
    sampler: &dyn FluidSampler,
    external_wrench: (Vec3, Vec3),
    state: &mut FluidBodyState,
) -> FluidStepOutput {
    if !sampler.has_fluid() {
        state.advance_entry_added_mass(0.0);
        let loads = shell_loads(shell, kinematics, environment, mass_props.center_of_mass);
        return FluidStepOutput {
            loads,
            raw_loads: loads,
            ..FluidStepOutput::default()
        };
    }
    let mut samples = [FluidSample::AIR; MAX_PATCHES];
    let count = sample_shell_points(
        shell,
        kinematics,
        mass_props.center_of_mass,
        sampler,
        &mut samples,
    );
    step_fluid_body_covered(
        shell,
        kinematics,
        mass_props,
        environment,
        gravity,
        dt,
        &[],
        &samples[..count],
        external_wrench,
        state,
    )
}

/// Internal step kernel supporting panel-covered patches (`LoadSource::Both`). Allocates nothing.
#[expect(
    clippy::too_many_arguments,
    reason = "internal zero-allocation fixed-step fluid solver"
)]
pub(in crate::aero) fn step_fluid_body_covered(
    shell: &AeroShell,
    kinematics: &Kinematics,
    mass_props: &BodyMassProps,
    environment: &AeroEnvironment,
    gravity: Vec3,
    dt: f32,
    covered: &[bool],
    samples: &[FluidSample],
    external_wrench: (Vec3, Vec3),
    state: &mut FluidBodyState,
) -> FluidStepOutput {
    let any_liquid = !samples.is_empty() && samples.iter().any(FluidSample::has_liquid);
    if !any_liquid {
        state.advance_entry_added_mass(0.0);
        let (mut force, mut torque) = (Vec3::ZERO, Vec3::ZERO);
        visit_loads(
            shell,
            kinematics,
            environment,
            mass_props.center_of_mass,
            covered,
            |_, arm, load| {
                force += load;
                torque += arm.cross(load);
            },
        );
        let loads = to_world(kinematics.rotation, force, torque);
        return FluidStepOutput {
            loads,
            raw_loads: loads,
            ..FluidStepOutput::default()
        };
    }
    if !(dt.is_finite() && dt > 0.0) || !mass_props.is_valid() {
        return FluidStepOutput::default();
    }
    if !(kinematics.center_of_mass.is_finite()
        && kinematics.rotation.is_finite()
        && kinematics.linear_velocity.is_finite()
        && kinematics.angular_velocity.is_finite())
    {
        return FluidStepOutput::default();
    }

    let rotation = kinematics.rotation;
    let to_body = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);
    let inertia_body = mass_props.inertia_body();
    let inv_inertia_body = mass_props.inv_inertia_body();

    // 1. Wagner / von Karman water-entry slamming impulse (energy-safe in f64).
    let entry = water_entry_impulse(shell, kinematics, mass_props, dt, samples, state);
    let v_post_world = kinematics.linear_velocity + entry.linear_impulse / mass_props.mass;
    let tau_entry_body = quat_rotate(to_body, entry.angular_impulse);
    let w_post_world =
        kinematics.angular_velocity + quat_rotate(rotation, inv_inertia_body.mul_vec(tau_entry_body));
    let kin_post = Kinematics {
        center_of_mass: kinematics.center_of_mass,
        rotation,
        linear_velocity: v_post_world,
        angular_velocity: w_post_world,
    };

    // 2. Hydrostatic & hydrodynamic loads at post-entry velocity.
    let (mut hd_force, mut hd_torque) = (Vec3::ZERO, Vec3::ZERO);
    let (mut hs_force, mut hs_torque) = (Vec3::ZERO, Vec3::ZERO);
    visit_fluid_loads(
        shell,
        &kin_post,
        environment,
        mass_props.center_of_mass,
        gravity,
        covered,
        samples,
        |event| match event {
            FluidVisitEvent::Hydrodynamic { arm, force: load, .. } => {
                hd_force += load;
                hd_torque += arm.cross(load);
            }
            FluidVisitEvent::Hydrostatic {
                arm,
                force: h_force,
                extra_torque,
                ..
            } => {
                hs_force += h_force;
                hs_torque += arm.cross(h_force) + extra_torque;
            }
            FluidVisitEvent::Info { .. } => {}
        },
    );

    // 3. Submerged share, directional added-mass / added-inertia tensors, and waterline stiffness.
    let air_density = isa_density(kinematics.center_of_mass.y - environment.sea_level_y);
    let mut added_mass = SymMat3::ZERO;
    let mut added_inertia = SymMat3::ZERO;
    let mut total_area = 0.0_f32;
    let mut submerged_area = 0.0_f32;
    let mut flow_sum = Vec3::ZERO;
    let mut up_sum = Vec3::ZERO;
    let mut wet_weight_sum = 0.0_f32;
    let mut k_heave_signed = 0.0_f32;
    let mut k_rot_signed = Vec3::ZERO;

    for (index, patch) in shell.patches().iter().enumerate() {
        total_area += patch.area;
        let sample = samples.get(index).copied().unwrap_or(FluidSample::AIR);
        let Some(sub) = patch_submersion(
            patch,
            &sample,
            &kin_post,
            to_body,
            mass_props.center_of_mass,
            gravity,
            air_density,
        ) else {
            continue;
        };
        let wet_a = sub.f_hydro * patch.area;
        submerged_area += wet_a;
        if wet_a > 0.0 {
            flow_sum += sub.flow_body * wet_a;
            up_sum += sub.u_body * wet_a;
            wet_weight_sum += wet_a;

            // Volume-displacement added mass (exact 0.5*rho*V on a sphere) + thin-section broadside
            // added mass (exact 3D plate added mass on wings/foils).
            let h_vol = 0.25 * patch.thickness;
            let h_sec = patch
                .section
                .and_then(|s| shell.sections().get(usize::from(s)))
                .map_or(0.0, |sec| {
                    let [long, short] = sec.extents;
                    let ratio = short / long.max(1.0e-6);
                    patch.thin_weight.clamp(0.0, 1.0) * (PI / 8.0) * short / (1.0 + ratio * ratio).sqrt()
                });
            let h_a = h_vol.max(h_sec);
            let m_ai = wet_a * sample.density * h_a;
            added_mass.add_outer(patch.normal, m_ai);

            let arm = patch.center - mass_props.center_of_mass;
            let r_cross_n = arm.cross(patch.normal);
            added_inertia.add_outer(r_cross_n, m_ai);
            let spread = patch.spread_tensor();
            let in_plane_tr = (spread.trace() - spread.quad_form(patch.normal)).max(0.0);
            if in_plane_tr > 0.0 {
                let local_rot = 0.5 * m_ai * in_plane_tr;
                // Add local_rot * (I - n n^T) so coarse single-patch faces get rotational inertia.
                added_inertia = added_inertia.add(SymMat3::diag_scalar(local_rot));
                added_inertia.add_outer(patch.normal, -local_rot);
            }
        }

        // Exact waterline hydrostatic stiffness: sum over submerged faces of -rho * g * (A_vec · u)
        // equals rho * g * A_waterplane and cancels to zero for a fully submerged closed body.
        if sub.f_geom > 0.0 && sub.g_along > 0.0 {
            let wp_stiff =
                -sub.f_geom * sample.density * sub.g_along * patch.vector_area_body().dot(sub.u_body);
            k_heave_signed += wp_stiff;
            let arm = patch.center - mass_props.center_of_mass;
            let r_cross_u = arm.cross(sub.u_body);
            let spread = patch.spread_tensor();
            // Include each patch's own waterplane moment about its center so coarse patches
            // keep accurate metacentric rotational stiffness.
            let patch_mom = Vec3::new(
                (spread.0[1] + spread.0[2] - spread.quad_form(sub.u_body)).max(0.0) * 0.5,
                (spread.0[0] + spread.0[2] - spread.quad_form(sub.u_body)).max(0.0) * 0.5,
                (spread.0[0] + spread.0[1] - spread.quad_form(sub.u_body)).max(0.0) * 0.5,
            );
            k_rot_signed += Vec3::new(
                wp_stiff * (r_cross_u.x * r_cross_u.x + patch_mom.x),
                wp_stiff * (r_cross_u.y * r_cross_u.y + patch_mom.y),
                wp_stiff * (r_cross_u.z * r_cross_u.z + patch_mom.z),
            );
        }
    }

    let submerged_share = if total_area > 0.0 {
        (submerged_area / total_area).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let raw_loads = to_world(rotation, hd_force + hs_force, hd_torque + hs_torque);
    let hydrostatic = to_world(rotation, hs_force, hs_torque);

    // Completely dry above water: return exact air loads untouched.
    if wet_weight_sum <= 0.0 && hs_force == Vec3::ZERO && hs_torque == Vec3::ZERO {
        return FluidStepOutput {
            loads: raw_loads,
            raw_loads,
            hydrostatic,
            entry_impulse: entry.linear_impulse,
            entry_torque_impulse: entry.angular_impulse,
            submerged_share: 0.0,
            added_mass_vertical: 0.0,
        };
    }

    let mean_up_body = if wet_weight_sum > 0.0 {
        up_sum.normalize_or(quat_rotate(to_body, Vec3::Y))
    } else {
        quat_rotate(to_body, Vec3::Y)
    };
    let mean_flow_body = if wet_weight_sum > 0.0 {
        flow_sum / wet_weight_sum
    } else {
        Vec3::ZERO
    };

    // Ensure vertical added mass is at least the geometric waterplane added mass (handles thin
    // floating rafts / boards where thickness << beam).
    let wp_geom = measure_waterplane(shell, &kin_post, mass_props.center_of_mass, samples, false);
    let ma_up_now = added_mass.quad_form(mean_up_body).max(0.0);
    if wp_geom.added_mass > ma_up_now {
        added_mass.add_outer(mean_up_body, wp_geom.added_mass - ma_up_now);
    }
    let added_mass_vertical = added_mass.quad_form(mean_up_body).max(0.0);

    let m_eff = SymMat3::diag_scalar(mass_props.mass).add(added_mass);
    let i_eff = inertia_body.add(added_inertia);
    let v_post_body = quat_rotate(to_body, v_post_world);
    let w_post_body = quat_rotate(to_body, w_post_world);
    let v_rel_body = v_post_body - mean_flow_body;

    // 4. Energy-safe hydrodynamic overshoot cap: 1.0 (exact) for normal hydrofoils/fins/boats;
    //    attenuates only when explicit drag would overshoot/reverse velocity in one fixed step.
    if let (Some(m_eff_inv), Some(i_eff_inv)) = (m_eff.invert_spd(), i_eff.invert_spd()) {
        let j_d = (hd_force * dt).as_dvec3();
        let tau_d = (hd_torque * dt).as_dvec3();
        let p = j_d.dot(v_rel_body.as_dvec3()) + tau_d.dot(w_post_body.as_dvec3());
        let q = 0.5 * (j_d.dot(m_eff_inv.mul_dvec3(j_d)) + tau_d.dot(i_eff_inv.mul_dvec3(tau_d)));
        if p < 0.0 && q > 0.0 && 2.0 * q > -p {
            let scale = (-p / (2.0 * q)) as f32;
            hd_force *= scale;
            hd_torque *= scale;
        } else if p > 0.0
            && mean_flow_body.length_squared() < 1.0e-8
            && environment.wind.length_squared() < 1.0e-8
        {
            hd_force = Vec3::ZERO;
            hd_torque = Vec3::ZERO;
        }
    }

    // 5. Free-surface wave-radiation damping while straddling the waterline (zero in air or fully
    //    submerged so submerged hydrofoils and fins have zero extra damping).
    let k_heave = k_heave_signed.max(0.0);
    let k_rot = Vec3::new(
        k_rot_signed.x.max(0.0),
        k_rot_signed.y.max(0.0),
        k_rot_signed.z.max(0.0),
    );
    let band = 4.0 * submerged_share * (1.0 - submerged_share);
    let mut f_rad = Vec3::ZERO;
    let mut t_rad = Vec3::ZERO;
    if band > RADIATION_BAND_MIN {
        if k_heave > 0.0 {
            let m_u = m_eff.quad_form(mean_up_body).max(mass_props.mass);
            let c_heave = 2.0 * WAVE_RADIATION_ZETA * (k_heave * m_u).sqrt() * band;
            f_rad = -mean_up_body * (c_heave * v_rel_body.dot(mean_up_body));
        }
        for axis in 0..3 {
            if k_rot[axis] > 0.0 {
                let i_a = i_eff.0[axis].max(mass_props.principal_inertia.min_element());
                let c_rot = 2.0 * WAVE_RADIATION_ZETA * (k_rot[axis] * i_a).sqrt() * band;
                t_rad[axis] = -c_rot * w_post_body[axis];
            }
        }
    }

    // 6. Implicit added-mass + Backward-Euler hydrostatic stiffness solve in body space.
    let g_body = quat_rotate(to_body, gravity);
    let ext_f_body = quat_rotate(to_body, external_wrench.0);
    let ext_t_body = quat_rotate(to_body, external_wrench.1);
    let f_fluid_body = hs_force + hd_force + f_rad;
    let t_fluid_body = hs_torque + hd_torque + t_rad;

    let mut k_heave_mat = SymMat3::ZERO;
    if k_heave > 0.0 {
        k_heave_mat.add_outer(mean_up_body, k_heave);
    }
    let mut m_sys = m_eff;
    if k_heave > 0.0 {
        m_sys.add_outer(mean_up_body, k_heave * dt * dt);
    }
    let rhs_f = f_fluid_body + ext_f_body + g_body * mass_props.mass - k_heave_mat.mul_vec(v_rel_body) * dt;
    let acc_body = m_sys
        .invert_spd()
        .map_or(rhs_f / mass_props.mass, |inv| inv.mul_vec(rhs_f));
    let mut applied_f_body = acc_body * mass_props.mass - g_body * mass_props.mass - ext_f_body;

    let i_sys = i_eff.add(SymMat3([
        k_rot.x * dt * dt,
        k_rot.y * dt * dt,
        k_rot.z * dt * dt,
        0.0,
        0.0,
        0.0,
    ]));
    let rhs_t = t_fluid_body + ext_t_body
        - Vec3::new(
            k_rot.x * w_post_body.x,
            k_rot.y * w_post_body.y,
            k_rot.z * w_post_body.z,
        ) * dt;
    let alpha_body = i_sys
        .invert_spd()
        .map_or(inv_inertia_body.mul_vec(rhs_t), |inv| inv.mul_vec(rhs_t));
    let mut applied_t_body = inertia_body.mul_vec(alpha_body) - ext_t_body;

    // Isolated still-fluid zero-gravity energy guard so numerical discretization cannot inject energy.
    if gravity == Vec3::ZERO
        && external_wrench.0 == Vec3::ZERO
        && external_wrench.1 == Vec3::ZERO
        && mean_flow_body.length_squared() < 1.0e-8
        && environment.wind.length_squared() < 1.0e-8
    {
        let j_app = (applied_f_body * dt).as_dvec3();
        let t_app = (applied_t_body * dt).as_dvec3();
        let a = j_app.dot(v_post_body.as_dvec3()) + t_app.dot(w_post_body.as_dvec3());
        let b = 0.5
            * (j_app.length_squared() / f64::from(mass_props.mass)
                + t_app.dot(inv_inertia_body.mul_dvec3(t_app)));
        if a >= 0.0 || !a.is_finite() || !b.is_finite() {
            applied_f_body = Vec3::ZERO;
            applied_t_body = Vec3::ZERO;
        } else if a + b > 0.0 && b > 0.0 {
            let scale = (-a / (2.0 * b)) as f32;
            applied_f_body *= scale;
            applied_t_body *= scale;
        }
    }

    let loads = to_world(rotation, applied_f_body, applied_t_body);
    FluidStepOutput {
        loads,
        raw_loads,
        hydrostatic,
        entry_impulse: entry.linear_impulse,
        entry_torque_impulse: entry.angular_impulse,
        submerged_share,
        added_mass_vertical,
    }
}
