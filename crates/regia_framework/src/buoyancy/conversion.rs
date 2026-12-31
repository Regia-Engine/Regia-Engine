// SPDX-License-Identifier: MPL-2.0
//! Explicit conversion and a calm-water trial of both force laws (spec 87 § 5).

use super::{ExactHullFloater, FloatPose, HullFloater, HullPose, HullWaterPlane, hull_water_forces};
use crate::fluid_water::ShellWaterDensity;
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::fluid::{BodyMassProps, FlatWaterSampler, FluidBodyState};
use regia_physics::aero::shell::{AeroShell, ShellLoads, ShellSource, step_fluid_body_with_sampler};
use regia_physics::aero::shell_body::{AeroShapes, AeroShellBody, ShellShape};
use regia_physics::aero::{AeroEnvironment, Kinematics, attitude};
use regia_physics::{BodyDescriptor, ColliderDescriptor, ColliderShape, Mass, PhysicsWorld};
use regia_terrain::water_body::hull_water::MAX_HULLS;
use regia_terrain::water_body::{WaterBody, WaterClock, WaterLook, WaterSurface, hull_forces};

/// Geometry and water density to copy. A conversion never edits the source body.
#[derive(Clone, Copy, Debug)]
pub enum HullSource<'a> {
    /// One convex solid.
    Exact(&'a ExactHullFloater),
    /// Each closed mesh becomes a part of the shell.
    Multi(&'a HullFloater),
}

/// Why a shell could not be prepared or measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FloaterConversionError {
    /// The name is blank or already refers to a shape.
    #[error("choose a new nonempty shell shape name")]
    Name,
    /// Bad geometry, water density, drag or shell scan.
    #[error("expected closed hulls with positive water density and a usable shell surface")]
    Hull,
    /// The comparison needs finite, positive mass and body-aligned moments.
    #[error("expected positive mass and principal inertia aligned with the body axes")]
    Mass,
    /// The fixed-step solver could not complete a finite trial.
    #[error("the isolated floater trial failed")]
    Trial,
}

/// Final pose and settling time measured in one trial.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct FloaterTrial {
    /// Height of the water above the body origin (m), positive when the origin is underwater.
    pub waterline_m: f32,
    /// Nose-up angle about body X, in degrees.
    pub pitch_deg: f32,
    /// Start of the final quiet interval, or `None` if it lasted less than a second.
    pub settle_s: Option<f32>,
}

/// Paired measurements and absolute tolerances, also returned by `water.floater_compare`.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct FloaterComparison {
    /// Unmodified floater.
    pub hull: FloaterTrial,
    /// Shell built from the same local vertices and triangle indices.
    pub shell: FloaterTrial,
    /// One percent of the unrotated hull height, in meters.
    pub waterline_tolerance_m: f32,
    /// Maximum pitch difference in degrees.
    pub pitch_tolerance_deg: f32,
    /// Maximum difference in settling time in seconds.
    pub settle_tolerance_s: f32,
    /// Both settled and every absolute difference is within its tolerance.
    pub within_bounds: bool,
}

struct PreparedHull {
    source: ShellSource,
    bounds: (Vec3, Vec3),
    density: f32,
}

impl HullSource<'_> {
    fn prepare(self) -> Result<PreparedHull, FloaterConversionError> {
        let mut source = ShellSource::new();
        let mut low = Vec3::splat(f32::INFINITY);
        let mut high = Vec3::splat(f32::NEG_INFINITY);
        let mut add = |vertices: &[[f32; 3]], triangles: &[[u32; 3]]| {
            let points: Vec<_> = vertices.iter().copied().map(Vec3::from_array).collect();
            for &point in &points {
                low = low.min(point);
                high = high.max(point);
            }
            source
                .add_triangles(&points, triangles.as_flattened())
                .map_err(|_| FloaterConversionError::Hull)
        };
        let density = match self {
            Self::Exact(hull) => {
                hull.validate().map_err(|_| FloaterConversionError::Hull)?;
                add(&hull.vertices, &hull.triangles)?;
                hull.fluid_density
            }
            Self::Multi(floater) => {
                if !(1..=MAX_HULLS).contains(&floater.hulls.len()) {
                    return Err(FloaterConversionError::Hull);
                }
                for part in &floater.hulls {
                    add(part.vertices(), part.triangles())?;
                }
                floater.fluid_density
            }
        };
        let extent = high - low;
        if !density.is_finite() || density <= 0.0 || !extent.is_finite() || extent.min_element() <= 0.0 {
            return Err(FloaterConversionError::Hull);
        }
        Ok(PreparedHull {
            source,
            bounds: (low, high),
            density,
        })
    }

    /// Registers a named shape and returns the standalone shell and its water density.
    /// Insert both on the original body and explicitly remove its floaters to switch.
    /// The collider, mass properties and other components stay with the caller.
    ///
    /// # Errors
    /// Rejects a blank or occupied name and invalid geometry before editing the registry.
    pub fn convert(
        self,
        name: &str,
        shapes: &mut AeroShapes,
    ) -> Result<(AeroShellBody, ShellWaterDensity), FloaterConversionError> {
        if name.trim().is_empty() || shapes.get(name).is_some() {
            return Err(FloaterConversionError::Name);
        }
        let hull = self.prepare()?;
        AeroShell::scan(&hull.source).map_err(|_| FloaterConversionError::Hull)?;
        shapes.insert(name, hull.source);
        Ok((
            AeroShellBody {
                shape: ShellShape::Named(name.to_owned()),
                ..AeroShellBody::default()
            },
            ShellWaterDensity(hull.density),
        ))
    }

    /// Compares an unrotated release from rest with the water at 42% of the hull height.
    /// Each trial steps its own isolated body at 60 Hz for 15 seconds. The last second must
    /// stay below 0.02 m/s vertical speed and 0.02 rad/s angular speed for a settle time.
    ///
    /// # Errors
    /// Rejects invalid geometry, mass or inertia and any nonfinite solver result.
    pub fn compare(self, props: BodyMassProps) -> Result<FloaterComparison, FloaterConversionError> {
        let _span = tracing::info_span!("floater_compare").entered();
        if !props.is_valid() || props.principal_frame != Quat::IDENTITY {
            return Err(FloaterConversionError::Mass);
        }
        let prepared = self.prepare()?;
        let model = AeroShell::scan(&prepared.source).map_err(|_| FloaterConversionError::Hull)?;
        let hull = prepared.trial(props, TrialModel::Hull(self))?;
        let shell = prepared.trial(props, TrialModel::Shell(&model))?;
        let waterline_tolerance_m = 0.01 * (prepared.bounds.1.y - prepared.bounds.0.y);
        let pitch_tolerance_deg = 1.0;
        let settle_tolerance_s = 3.0;
        let within_bounds = (hull.waterline_m - shell.waterline_m).abs() <= waterline_tolerance_m
            && (hull.pitch_deg - shell.pitch_deg).abs() <= pitch_tolerance_deg
            && hull
                .settle_s
                .zip(shell.settle_s)
                .is_some_and(|(a, b)| (a - b).abs() <= settle_tolerance_s);
        Ok(FloaterComparison {
            hull,
            shell,
            waterline_tolerance_m,
            pitch_tolerance_deg,
            settle_tolerance_s,
            within_bounds,
        })
    }

    fn loads(self, pose: &FloatPose, props: BodyMassProps, surface: WaterSurface) -> ShellLoads {
        let (force, torque) = match self {
            Self::Exact(hull) => {
                let out = hull_forces(hull, pose, |_, _| Some(surface), G);
                (out.force, out.torque)
            }
            Self::Multi(floater) => {
                let pose = HullPose {
                    position: pose.position.to_array(),
                    rotation: pose.rotation.to_array(),
                    center_of_mass: props.center_of_mass.to_array(),
                    linear_velocity: pose.linear_velocity.to_array(),
                    angular_velocity: pose.angular_velocity.to_array(),
                };
                let out = hull_water_forces(
                    &floater.hulls,
                    &pose,
                    &HullWaterPlane::flat(0.0),
                    floater.fluid_density,
                    props.mass,
                    G,
                );
                (out.force, out.torque)
            }
        };
        ShellLoads {
            force: Vec3::from_array(force),
            torque: Vec3::from_array(torque),
        }
    }
}

const G: f32 = 9.81;
const DT: f32 = 1.0 / 60.0;
const STEPS: u32 = 15 * 60;

enum TrialModel<'a> {
    Hull(HullSource<'a>),
    Shell(&'a AeroShell),
}

impl PreparedHull {
    fn trial(
        &self,
        props: BodyMassProps,
        model: TrialModel<'_>,
    ) -> Result<FloaterTrial, FloaterConversionError> {
        let (low, high) = self.bounds;
        let extent = high - low;
        let mut physics = PhysicsWorld::default();
        let handle = physics.spawn_body(&BodyDescriptor {
            translation: Vec3::Y * (-low.y - 0.42 * extent.y),
            can_sleep: false,
            mass: Mass::Explicit {
                mass: props.mass,
                center_of_mass: props.center_of_mass,
                principal_inertia: props.principal_inertia,
            },
            ..BodyDescriptor::dynamic()
        });
        // The isolated body has no contacts. This zero-density shape leaves its mass unchanged.
        let mut collider = ColliderDescriptor::new(ColliderShape::Box {
            half_extents: extent * 0.5,
        });
        collider.density = 0.0;
        physics
            .spawn_collider(&collider, Some(handle))
            .ok_or(FloaterConversionError::Trial)?;
        let water = FlatWaterSampler {
            density: self.density,
            ..FlatWaterSampler::fresh_water(0.0)
        };
        let surface = WaterBody::plane([0.0; 3], [100.0; 2], WaterLook::lake())
            .surface(0.0, 0.0, &WaterClock::default())
            .ok_or(FloaterConversionError::Trial)?;
        let env = AeroEnvironment::default();
        let gravity = Vec3::new(0.0, -G, 0.0);
        let mut fluid = FluidBodyState::new();
        let mut applied = ShellLoads::default();
        let mut quiet_since = 0;
        let mut body = physics
            .body_snapshot(handle)
            .ok_or(FloaterConversionError::Trial)?;
        for step in 1..=STEPS {
            let loads = match model {
                TrialModel::Hull(hull) => hull.loads(
                    &FloatPose {
                        position: body.translation,
                        rotation: body.rotation,
                        center_of_mass: body.center_of_mass,
                        linear_velocity: body.linear_velocity,
                        angular_velocity: body.angular_velocity,
                    },
                    props,
                    surface,
                ),
                TrialModel::Shell(shell) => {
                    let kin = Kinematics {
                        center_of_mass: body.center_of_mass,
                        rotation: body.rotation,
                        linear_velocity: body.linear_velocity,
                        angular_velocity: body.angular_velocity,
                    };
                    let out = step_fluid_body_with_sampler(
                        shell,
                        &kin,
                        &props,
                        &env,
                        gravity,
                        DT,
                        &water,
                        (Vec3::ZERO, Vec3::ZERO),
                        &mut fluid,
                    );
                    if out.entry_impulse != Vec3::ZERO {
                        physics.apply_linear_impulse(handle, out.entry_impulse, true);
                    }
                    if out.entry_torque_impulse != Vec3::ZERO {
                        physics.apply_torque_impulse(handle, out.entry_torque_impulse, true);
                    }
                    out.loads
                }
            };
            // The solver persists a force until it is replaced. Apply just the difference.
            physics.add_body_force(handle, loads.force - applied.force, true);
            physics.add_body_torque(handle, loads.torque - applied.torque, true);
            applied = loads;
            physics.step_simulation(gravity, DT);
            body = physics
                .body_snapshot(handle)
                .ok_or(FloaterConversionError::Trial)?;
            if !body.translation.is_finite()
                || !body.rotation.is_finite()
                || !body.linear_velocity.is_finite()
                || !body.angular_velocity.is_finite()
            {
                return Err(FloaterConversionError::Trial);
            }
            if body.linear_velocity.y.abs() >= 0.02 || body.angular_velocity.length_squared() >= 0.02 * 0.02 {
                quiet_since = step;
            }
        }
        Ok(FloaterTrial {
            waterline_m: -body.translation.y,
            pitch_deg: attitude(body.rotation).1.to_degrees(),
            settle_s: (STEPS - quiet_since >= 60).then_some(quiet_since as f32 * DT),
        })
    }
}
