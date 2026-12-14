// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// shared/wagon.h and shared/wagon.c, MIT licence.
//! Port of Box3D's four-wheel horse-drawn wagon scene (`shared/wagon.c`) on [`TireJoint`].
//!
//! Chassis frame: `+X` forward, `+Y` up, `+Z` right (axles along `Z`). Each wheel casts a rounded
//! wheel disc via [`VehicleCollisionTester::Cylinder`] and holds a [`TireJoint`] between the
//! ground body and the chassis. A soft [`AxisAlignJoint`] provides optional anti-roll leveling and
//! three [`MotionLockJoint`] constraints connect the horse body to the ground and chassis shafts.

use crate::body::{BodyDef, BodyType, Filter, Material, ShapeDef};
use crate::constants::{FLT_MAX, PI};
use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::joint::{dot_quat, unwind_angle};
use crate::linalg::{Quaternion, Transform, Vec3, mul_add, mul_sub, sqrt};
use crate::narrow::hull::{Capsule, Hull};
use crate::solver::{BodyState, StepContext, SubstepConstraintHook};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::vehicle::collision_tester::{
    VehicleCollisionTester, WheelCastFilter, WheelCastHit, WheelCastQuery, WheelCastSpec, WorldWheelQuery,
};
use crate::vehicle::tire::{AxisAlignJoint, MotionLockJoint, TireDriveModulation, TireJoint, TireJointDef};
use crate::world::{BodyError, BodyId, World};

/// Number of wheels on a [`Wagon`].
pub const WAGON_WHEEL_COUNT: usize = 4;

/// Horse gait levels (Box3D `WagonGait`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum WagonGait {
    /// Walking backward, pushing through the breeching.
    Back = 0,
    /// Halted.
    #[default]
    Halt = 1,
    /// Walking pace.
    Walk = 2,
    /// Trotting pace.
    Trot = 3,
    /// Cantering pace.
    Canter = 4,
    /// Galloping pace.
    Gallop = 5,
}

impl WagonGait {
    /// Index into gait arrays (`0..6`).
    #[inline]
    #[must_use]
    pub const fn index(self) -> usize {
        self as usize
    }

    fn from_u8(v: u8) -> Result<Self, DetStateError> {
        Ok(match v {
            0 => Self::Back,
            1 => Self::Halt,
            2 => Self::Walk,
            3 => Self::Trot,
            4 => Self::Canter,
            5 => Self::Gallop,
            _ => return Err(DetStateError::bad_value(format_args!("wagon gait {v}"))),
        })
    }
}

/// Designer-tuned parameters of a [`Wagon`] (Box3D `WagonTuning`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WagonTuning {
    /// Suspension travel from full compression to full extension (m).
    pub suspension_travel: f32,
    /// Spring rest length (m); values above `suspension_travel` preload the spring.
    pub suspension_rest_length: f32,
    /// Suspension spring natural frequency (Hz).
    pub suspension_hertz: f32,
    /// Rebound damping ratio.
    pub suspension_damping_ratio: f32,
    /// Compression (bump) damping ratio.
    pub bump_damping_ratio: f32,
    /// Per-wheel max suspension force as a multiple of wagon weight.
    pub max_suspension_force: f32,
    /// Bump stop frequency (Hz); zero is a rigid stop.
    pub bump_stop_hertz: f32,
    /// Bump stop damping ratio.
    pub bump_stop_damping_ratio: f32,
    /// Lateral tire friction coefficient.
    pub lateral_friction: f32,
    /// Longitudinal tire friction coefficient.
    pub rolling_friction: f32,
    /// Free-rolling resistance fraction.
    pub rolling_resistance: f32,
    /// Per-braked-wheel brake force as a multiple of wagon weight.
    pub brake_force: f32,
    /// Height above contact where tire friction acts on the chassis (m).
    pub tire_force_height: f32,
    /// Draft servo gain (1/s).
    pub draft_gain: f32,
    /// Forward draft caps per gait as multiples of wagon weight.
    pub draft: [f32; 6],
    /// Holdback and backing force cap as a multiple of wagon weight.
    pub holdback: f32,
    /// Peak strain draft when stalled, as a multiple of wagon weight.
    pub strain_draft: f32,
    /// Speed threshold below which the horse strains (m/s).
    pub strain_speed: f32,
    /// Duration the horse can strain before spent (s).
    pub strain_duration: f32,
    /// Recovery time for strain stamina (s).
    pub strain_recovery: f32,
    /// Target speed per gait (m/s).
    pub gait_speed: [f32; 6],
    /// Front gear cramp limit (rad).
    pub max_steer: f32,
    /// Front gear turn rate (rad/s).
    pub steer_rate: f32,
    /// Maximum lateral acceleration as a multiple of `g`.
    pub max_lateral_acceleration: f32,
    /// Maximum ground slope angle from chassis up (rad).
    pub max_ground_angle: f32,
    /// Soft anti-roll parallel joint frequency (Hz).
    pub roll_hertz: f32,
    /// Soft anti-roll parallel joint damping ratio.
    pub roll_damping_ratio: f32,
    /// Soft anti-roll torque cap as a multiple of `weight * half_track`; zero disables it.
    pub max_roll_torque: f32,
    /// Horse shaft/body pitch spring frequency (Hz).
    pub horse_pitch_hertz: f32,
    /// Horse shaft/body pitch damping ratio.
    pub horse_pitch_damping_ratio: f32,
    /// Minimum shaft pitch (rad).
    pub min_shaft_pitch: f32,
    /// Maximum shaft pitch (rad).
    pub max_shaft_pitch: f32,
    /// Minimum horse body pitch (rad).
    pub min_horse_pitch: f32,
    /// Maximum horse body pitch (rad).
    pub max_horse_pitch: f32,
    /// Friction of the horse capsule and chassis bumper hull.
    pub bumper_friction: f32,
}

impl Default for WagonTuning {
    fn default() -> Self {
        Self {
            suspension_travel: 0.2,
            suspension_rest_length: 0.30,
            suspension_hertz: 2.0,
            suspension_damping_ratio: 1.0,
            bump_damping_ratio: 0.15,
            max_suspension_force: 1.0,
            bump_stop_hertz: 5.0,
            bump_stop_damping_ratio: 1.0,
            lateral_friction: 0.55,
            rolling_friction: 0.55,
            rolling_resistance: 0.02,
            brake_force: 0.5,
            tire_force_height: 0.0,
            draft_gain: 5.0,
            draft: [0.1, 0.0, 0.1, 0.15, 0.2, 0.25],
            holdback: 0.15,
            strain_draft: 0.6,
            strain_speed: 0.5,
            strain_duration: 3.0,
            strain_recovery: 6.0,
            gait_speed: [-1.0, 0.0, 1.6, 4.0, 7.0, 12.0],
            max_steer: 0.25 * PI,
            steer_rate: PI / 6.0,
            max_lateral_acceleration: 0.35,
            max_ground_angle: 85.0 * PI / 180.0,
            roll_hertz: 1.0,
            roll_damping_ratio: 1.0,
            max_roll_torque: 1.0,
            horse_pitch_hertz: 3.0,
            horse_pitch_damping_ratio: 1.0,
            min_shaft_pitch: -25.0 * PI / 180.0,
            max_shaft_pitch: 0.25 * PI,
            min_horse_pitch: -25.0 * PI / 180.0,
            max_horse_pitch: 35.0 * PI / 180.0,
            bumper_friction: 0.1,
        }
    }
}

/// Wagon chassis collision hull dimensions in chassis space (Box3D `WagonHull`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WagonHull {
    /// Rear face X (m).
    pub rear: f32,
    /// Shoulder X where the sides begin narrowing toward the nose (m).
    pub shoulder: f32,
    /// Nose point X (m).
    pub nose: f32,
    /// Half-width along Z (m).
    pub half_width: f32,
    /// Floor height Y (m).
    pub bottom: f32,
    /// Top height Y (m).
    pub top: f32,
    /// Lower height of the nose edge Y (m).
    pub nose_bottom: f32,
}

impl Default for WagonHull {
    fn default() -> Self {
        Self {
            rear: -1.6,
            shoulder: 1.25,
            nose: 3.00,
            half_width: 0.8,
            bottom: 0.57,
            top: 1.75,
            nose_bottom: 1.2,
        }
    }
}

/// Creation definition for a [`Wagon`] (Box3D `WagonDef`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WagonDef {
    /// Initial chassis world origin (m).
    pub position: Vec3,
    /// Initial chassis world rotation.
    pub rotation: Quaternion,
    /// Chassis mass (kg).
    pub mass: f32,
    /// Horse body mass (kg).
    pub horse_mass: f32,
    /// Category bit mask for the wagon's own shapes, skipped by wheel casts.
    pub category_bits: u64,
    /// Collision group index shared by chassis and horse (negative disables self-collision).
    pub group_index: i32,
    /// Chassis collision hull dimensions.
    pub hull: WagonHull,
    /// Suspension, tire, steering, draft, and anti-roll tuning.
    pub tuning: WagonTuning,
}

impl Default for WagonDef {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            rotation: Quaternion::IDENTITY,
            mass: 700.0,
            horse_mass: 100.0,
            category_bits: 0x4000_0000_0000_0000,
            group_index: -1,
            hull: WagonHull::default(),
            tuning: WagonTuning::default(),
        }
    }
}

/// Per-step driver input for a [`Wagon`] (Box3D `WagonInput`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WagonInput {
    /// Desired horse gait.
    pub gait: WagonGait,
    /// Target front-gear steer angle in radians (positive turns left).
    pub steer: f32,
    /// Whether the rear wheel brakes are applied.
    pub brake: bool,
}

/// Runtime state of one wheel on a [`Wagon`] (Box3D `WagonWheel`).
#[derive(Clone, Debug, PartialEq)]
pub struct WagonWheel {
    /// Wheel radius (m).
    pub radius: f32,
    /// Wheel half-width (m).
    pub half_width: f32,
    /// Whether this wheel turns on the front turntable.
    pub steered: bool,
    /// Whether this wheel receives braking force.
    pub braked: bool,
    /// Wheel mount in chassis frame with front gear straight.
    pub base_mount: Vec3,
    /// Active tire joint when grounded.
    pub tire_joint: Option<TireJoint>,
    /// Ground body currently beneath this wheel.
    pub ground_id: Option<BodyId>,
    /// Last steer angle sent to the tire joint.
    pub joint_steer: f32,
    /// Last brake force sent to the tire joint.
    pub joint_brake: f32,
    /// Whether the wheel currently has ground contact.
    pub grounded: bool,
    /// World-space contact point.
    pub contact_point: Vec3,
    /// World-space contact normal.
    pub contact_normal: Vec3,
    /// Current suspension length clamped to `[0, suspension_travel]`.
    pub suspension_length: f32,
    /// Normal reaction force (N).
    pub normal_force: f32,
    /// Lateral friction force (N).
    pub lateral_force: f32,
    /// Longitudinal friction force (N).
    pub rolling_force: f32,
    /// Whether the tire friction ellipse saturated.
    pub saturated: bool,
    /// Visual spin angle (rad).
    pub spin_angle: f32,
    /// Visual spin speed (rad/s).
    pub spin_speed: f32,
}

impl WagonWheel {
    fn save(&self, w: &mut DetWriter) {
        w.f32(self.radius);
        w.f32(self.half_width);
        w.bool(self.steered);
        w.bool(self.braked);
        self.base_mount.save(w);
        match &self.tire_joint {
            Some(j) => {
                w.bool(true);
                j.save(w);
            }
            None => w.bool(false),
        }
        match self.ground_id {
            Some(id) => {
                w.bool(true);
                w.i32(id.raw());
            }
            None => w.bool(false),
        }
        w.f32(self.joint_steer);
        w.f32(self.joint_brake);
        w.bool(self.grounded);
        self.contact_point.save(w);
        self.contact_normal.save(w);
        w.f32(self.suspension_length);
        w.f32(self.normal_force);
        w.f32(self.lateral_force);
        w.f32(self.rolling_force);
        w.bool(self.saturated);
        w.f32(self.spin_angle);
        w.f32(self.spin_speed);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let radius = r.f32()?;
        let half_width = r.f32()?;
        let steered = r.bool()?;
        let braked = r.bool()?;
        let base_mount = Vec3::load(r)?;
        let tire_joint = if r.bool()? {
            Some(TireJoint::load(r)?)
        } else {
            None
        };
        let ground_id = if r.bool()? {
            Some(BodyId::from_raw(r.i32()?))
        } else {
            None
        };
        Ok(Self {
            radius,
            half_width,
            steered,
            braked,
            base_mount,
            tire_joint,
            ground_id,
            joint_steer: r.f32()?,
            joint_brake: r.f32()?,
            grounded: r.bool()?,
            contact_point: Vec3::load(r)?,
            contact_normal: Vec3::load(r)?,
            suspension_length: r.f32()?,
            normal_force: r.f32()?,
            lateral_force: r.f32()?,
            rolling_force: r.f32()?,
            saturated: r.bool()?,
            spin_angle: r.f32()?,
            spin_speed: r.f32()?,
        })
    }
}

impl StateHash for WagonWheel {
    fn hash_into(&self, m: &mut Mix) {
        m.f32(self.radius);
        m.f32(self.half_width);
        m.u64(u64::from(self.steered));
        m.u64(u64::from(self.braked));
        self.base_mount.hash_into(m);
        match &self.tire_joint {
            Some(j) => {
                m.u64(1);
                j.hash_into(m);
            }
            None => m.u64(0),
        }
        match self.ground_id {
            Some(id) => {
                m.u64(1);
                m.u64(i64::from(id.raw()) as u64);
            }
            None => m.u64(0),
        }
        m.f32(self.joint_steer);
        m.f32(self.joint_brake);
        m.u64(u64::from(self.grounded));
        self.contact_point.hash_into(m);
        self.contact_normal.hash_into(m);
        m.f32(self.suspension_length);
        m.f32(self.normal_force);
        m.f32(self.lateral_force);
        m.f32(self.rolling_force);
        m.u64(u64::from(self.saturated));
        m.f32(self.spin_angle);
        m.f32(self.spin_speed);
    }
}

/// Complete runtime state of Box3D's four-wheel wagon (`shared/wagon.c`).
#[derive(Clone, Debug, PartialEq)]
pub struct Wagon {
    /// Chassis rigid body in the solver world.
    pub chassis_id: BodyId,
    /// Horse collision capsule rigid body.
    pub horse_id: BodyId,
    /// Static anchor body for the horse leg planar lock.
    pub horse_anchor_id: BodyId,
    /// Optional static anchor body for the anti-roll parallel joint.
    pub roll_anchor_id: Option<BodyId>,
    /// Wagon category bits skipped by wheel and hoof casts.
    pub category_bits: u64,
    /// Active tuning parameters.
    pub tuning: WagonTuning,
    /// Whether tuning changed since the last update.
    pub tuning_changed: bool,
    /// Chassis mass (kg).
    pub mass: f32,
    /// Chassis weight `mass * |g|` (N).
    pub weight: f32,
    /// Kingbolt position in chassis frame (m).
    pub kingbolt: Vec3,
    /// Half track width (m).
    pub half_track: f32,
    /// Distance between front kingbolt and rear axle (m).
    pub wheelbase: f32,
    /// Shaft length (m).
    pub shaft_length: f32,
    /// Distance from kingbolt to saddle tugs (m).
    pub tug_distance: f32,
    /// Height of tugs above ground under hooves (m).
    pub tug_height: f32,
    /// Half stride between fore and hind hooves (m).
    pub half_stride: f32,
    /// Four wheels `[front_left, front_right, rear_left, rear_right]`.
    pub wheels: [WagonWheel; WAGON_WHEEL_COUNT],
    /// Soft anti-roll parallel joint.
    pub roll_joint: Option<AxisAlignJoint>,
    /// Last roll target up vector.
    pub roll_up: Vec3,
    /// Last anti-roll torque magnitude (N*m).
    pub roll_torque: f32,
    /// Horse leg planar motion lock.
    pub leg_joint: MotionLockJoint,
    /// Shaft kingbolt point-to-line motion lock.
    pub shaft_joint: MotionLockJoint,
    /// Tug point-on-plane yaw motion lock.
    pub tug_joint: MotionLockJoint,
    /// Horse capsule geometry in horse local frame.
    pub horse_capsule: Capsule,
    /// Current gait.
    pub gait: WagonGait,
    /// Whether brakes are applied.
    pub brake: bool,
    /// Current front gear steer angle (rad).
    pub steer: f32,
    /// Speed-dependent steering limit (rad).
    pub steer_limit: f32,
    /// Current kingbolt speed along shafts (m/s).
    pub speed: f32,
    /// Applied draft force (N).
    pub draft_force: f32,
    /// Current strain blend in `[0, 1]`.
    pub strain: f32,
    /// Accumulated strain duration (s).
    pub strain_time: f32,
    /// Whether strain stamina is spent.
    pub strain_spent: bool,
    /// Count of wheel casts that started overlapped and used the ray fallback.
    pub overlap_cast_count: i32,
    /// Current shaft pitch (rad).
    pub shaft_pitch: f32,
    /// Current shaft pitch rate (rad/s).
    pub shaft_pitch_rate: f32,
    /// Target shaft pitch from hoof casts (rad).
    pub target_shaft_pitch: f32,
    /// World-space shaft direction unit vector.
    pub shaft_direction: Vec3,
    /// Current horse body pitch (rad).
    pub horse_pitch: f32,
    /// Current horse body pitch rate (rad/s).
    pub horse_pitch_rate: f32,
    /// Target horse world transform from hoof casts.
    pub horse_transform: Transform,
    /// Fore and hind hoof world points.
    pub hooves: [Vec3; 2],
    /// Whether fore and hind hooves found ground.
    pub hoof_grounded: [bool; 2],
    /// Last frame A set on leg joint.
    pub leg_frame_a: Transform,
    /// Last frame B set on leg joint.
    pub leg_frame_b: Transform,
    /// Last frame B set on shaft joint.
    pub shaft_frame_b: Transform,
    /// Last frame A set on tug joint.
    pub tug_frame_a: Transform,
    /// Last frame B set on tug joint.
    pub tug_frame_b: Transform,
    /// Lateral shaft offset at kingbolt (m).
    pub horse_offset: f32,
    /// Heading angle difference between horse and front gear (rad).
    pub horse_offset_angle: f32,
}

impl Wagon {
    /// Create a wagon in `world` using `def` (Box3D's `CreateWagon`).
    ///
    /// # Errors
    /// Propagates [`BodyError`] if any body definition is rejected by the world.
    pub fn create(world: &mut World, def: &WagonDef, math: &dyn DetMath) -> Result<Self, BodyError> {
        let half_track = 0.725f32;
        let shaft_length = 2.75f32;
        let tug_distance = 1.65f32;
        let tug_height = 1.1f32;
        let half_stride = 0.7f32;
        let rear_radius = 0.55f32;
        let front_radius = 0.45f32;
        let half_width = 0.04f32;
        let travel = def.tuning.suspension_travel;

        let hull_geom = build_wagon_hull(&def.hull, front_radius + travel - 0.05);
        let wagon_filter = Filter {
            category_bits: def.category_bits,
            mask_bits: u64::MAX,
            group_index: def.group_index,
        };
        let mut chassis_shape = ShapeDef::new(Shape::Hull(hull_geom));
        chassis_shape.density = 1.0;
        chassis_shape.filter = wagon_filter;
        chassis_shape.material = Material {
            friction: def.tuning.bumper_friction,
            ..Material::default()
        };
        let mut chassis_def = BodyDef::new(BodyType::Dynamic, def.position, chassis_shape);
        chassis_def.rotation = def.rotation.normalize();
        let chassis_id = world.create_body(&chassis_def)?;

        // Mass and inertia of the bed with lowered COM (independent of outer collision hull).
        let bed_half_length = 1.6f32;
        let bed_half_height = 0.2f32;
        let bed_half_width = 0.6f32;
        let bed = Shape::cuboid(bed_half_length, bed_half_height, bed_half_width);
        let volume = 8.0 * bed_half_length * bed_half_height * bed_half_width;
        let mut mass_data = bed.mass_data(def.mass / volume);
        mass_data.center = Vec3::new(-0.1, 0.8, 0.0);
        world.set_mass_data(chassis_id, mass_data);

        let mass = world.mass(chassis_id);
        let gravity = world.def().gravity;
        let weight = mass * gravity.length();
        let kingbolt = Vec3::new(1.0, front_radius + travel, 0.0);
        let rear_axle = -1.0f32;
        let wheelbase = kingbolt.x - rear_axle;

        let wheels: [WagonWheel; WAGON_WHEEL_COUNT] = core::array::from_fn(|i| {
            let front = i == 0 || i == 1;
            let side = if i == 0 || i == 2 { -1.0f32 } else { 1.0f32 };
            let radius = if front { front_radius } else { rear_radius };
            let x = if front { kingbolt.x } else { rear_axle };
            WagonWheel {
                radius,
                half_width,
                steered: front,
                braked: !front,
                base_mount: Vec3::new(x, radius + travel, side * half_track),
                tire_joint: None,
                ground_id: None,
                joint_steer: 0.0,
                joint_brake: 0.0,
                grounded: false,
                contact_point: Vec3::ZERO,
                contact_normal: Vec3::Y,
                suspension_length: travel,
                normal_force: 0.0,
                lateral_force: 0.0,
                rolling_force: 0.0,
                saturated: false,
                spin_angle: 0.0,
                spin_speed: 0.0,
            }
        });

        let horse_capsule = Capsule {
            center1: Vec3::new(0.4 - 1.1, 1.55, 0.0),
            center2: Vec3::new(1.1 - 0.4, 1.55, 0.0),
            radius: 0.4,
        };
        let horse_vol = Shape::Capsule(horse_capsule).mass_data(1.0).mass;

        let mut dummy_anchor_def = BodyDef::new(
            BodyType::Static,
            def.position,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.05)),
        );
        dummy_anchor_def.shape.is_sensor = true;
        let horse_anchor_id = world.create_body(&dummy_anchor_def)?;

        let mut horse_shape = ShapeDef::new(Shape::Capsule(horse_capsule));
        horse_shape.density = def.horse_mass / horse_vol;
        horse_shape.filter = wagon_filter;
        horse_shape.material = Material {
            friction: def.tuning.bumper_friction,
            ..Material::default()
        };
        let mut horse_body_def = BodyDef::new(BodyType::Dynamic, def.position, horse_shape);
        horse_body_def.gravity_scale = 0.0;
        let horse_id = world.create_body(&horse_body_def)?;

        let mut wagon = Self {
            chassis_id,
            horse_id,
            horse_anchor_id,
            roll_anchor_id: None,
            category_bits: def.category_bits,
            tuning: def.tuning,
            tuning_changed: false,
            mass,
            weight,
            kingbolt,
            half_track,
            wheelbase,
            shaft_length,
            tug_distance,
            tug_height,
            half_stride,
            wheels,
            roll_joint: None,
            roll_up: Vec3::Y,
            roll_torque: 0.0,
            leg_joint: MotionLockJoint::new(
                horse_anchor_id,
                horse_id,
                Transform::IDENTITY,
                Transform::IDENTITY,
                [false, false, true],
                true,
            ),
            shaft_joint: MotionLockJoint::new(
                chassis_id,
                horse_id,
                Transform::new(kingbolt, Quaternion::IDENTITY),
                Transform::IDENTITY,
                [true, false, true],
                false,
            ),
            tug_joint: MotionLockJoint::new(
                chassis_id,
                horse_id,
                Transform::IDENTITY,
                Transform::IDENTITY,
                [false, false, true],
                false,
            ),
            horse_capsule,
            gait: WagonGait::Halt,
            brake: true,
            steer: 0.0,
            steer_limit: def.tuning.max_steer,
            speed: 0.0,
            draft_force: 0.0,
            strain: 0.0,
            strain_time: 0.0,
            strain_spent: false,
            overlap_cast_count: 0,
            shaft_pitch: 0.0,
            shaft_pitch_rate: 0.0,
            target_shaft_pitch: 0.0,
            shaft_direction: Vec3::X,
            horse_pitch: 0.0,
            horse_pitch_rate: 0.0,
            horse_transform: Transform::IDENTITY,
            hooves: [Vec3::ZERO; 2],
            hoof_grounded: [false; 2],
            leg_frame_a: Transform::IDENTITY,
            leg_frame_b: Transform::IDENTITY,
            shaft_frame_b: Transform::IDENTITY,
            tug_frame_a: Transform::IDENTITY,
            tug_frame_b: Transform::IDENTITY,
            horse_offset: 0.0,
            horse_offset_angle: 0.0,
        };

        wagon.update_horse(world, 0.0, math);
        world.set_transform(wagon.horse_id, wagon.horse_transform);
        world.set_transform(
            wagon.horse_anchor_id,
            Transform::new(wagon.horse_transform.p, Quaternion::IDENTITY),
        );
        let frames = wagon.compute_horse_frames(world, math);
        wagon.leg_frame_a = frames.leg_a;
        wagon.leg_frame_b = frames.leg_b;
        wagon.shaft_frame_b = frames.shaft_b;
        wagon.tug_frame_a = frames.tug_a;
        wagon.tug_frame_b = frames.tug_b;
        wagon.leg_joint.local_frame_a = frames.leg_a;
        wagon.leg_joint.local_frame_b = frames.leg_b;
        wagon.shaft_joint.local_frame_b = frames.shaft_b;
        wagon.tug_joint.local_frame_a = frames.tug_a;
        wagon.tug_joint.local_frame_b = frames.tug_b;

        Ok(wagon)
    }

    /// World-space kingbolt position.
    #[must_use]
    pub fn kingbolt_world(&self, world: &World) -> Vec3 {
        world.world_point(self.chassis_id, self.kingbolt)
    }

    /// Horizontal heading of the front gear.
    #[must_use]
    pub fn heading(&self, world: &World, math: &dyn DetMath) -> Vec3 {
        let q = world.rotation(self.chassis_id);
        let mut h = q
            .mul_quat(quat_from_axis_angle(Vec3::Y, self.steer, math))
            .rotate(Vec3::X);
        h.y = 0.0;
        let n = h.normalize();
        if n.length_squared() > 0.0 { n } else { Vec3::X }
    }

    /// Update tuning parameters (takes effect on the next `step`).
    pub fn set_tuning(&mut self, tuning: WagonTuning) {
        self.tuning = tuning;
        self.tuning_changed = true;
    }

    /// Run one complete wagon step: pre-step wheel casts, draft force, Soft Step world solve with
    /// tire/roll/horse constraints inside the substeps, and post-step telemetry.
    pub fn step(&mut self, world: &mut World, input: WagonInput, dt: f32, math: &dyn DetMath) {
        let _span = tracing::trace_span!("phys_core.step_wagon").entered();
        self.pre_step(world, input, dt, math);
        world.step_with_hook(dt, self);
        self.post_step(world, dt, math);
    }

    /// Pre-step: steering rate limit, wheel casts in index order, tire joint updates, roll joint,
    /// horse pose & shaft locks, and draft force (Box3D's `UpdateWagon`).
    pub fn pre_step(&mut self, world: &mut World, input: WagonInput, dt: f32, math: &dyn DetMath) {
        let tuning = self.tuning;
        let forward = world.rotation(self.chassis_id).rotate(Vec3::X);
        let forward_speed = world.linear_velocity(self.chassis_id).dot(forward);
        let lateral_limit = tuning.max_lateral_acceleration * world.def().gravity.length();
        let mut max_steer = tuning.max_steer;
        let speed_sq = forward_speed * forward_speed;
        let tan_max = det_tan(max_steer, math);
        if speed_sq * tan_max > self.wheelbase * lateral_limit && speed_sq > 0.0 {
            max_steer = DetMath::atan2(math, self.wheelbase * lateral_limit, speed_sq);
        }
        self.steer_limit = max_steer;

        let target_steer = det_clamp(input.steer, -max_steer, max_steer);
        let max_turn = tuning.steer_rate * dt;
        let steer = self.steer + det_clamp(target_steer - self.steer, -max_turn, max_turn);

        let moving = input.gait != WagonGait::Halt;
        let steering = steer != self.steer;
        let braking = input.brake;

        if !world.is_awake(self.chassis_id) {
            if !moving && !steering && braking == self.brake && !self.tuning_changed {
                self.gait = input.gait;
                return;
            }
            world.wake_body(self.chassis_id);
            world.wake_body(self.horse_id);
        }

        self.gait = input.gait;
        self.brake = braking;
        self.steer = steer;

        let transform = world.transform(self.chassis_id);
        let up = transform.q.rotate(Vec3::Y);
        let tester = VehicleCollisionTester::cylinder(1.0, up, tuning.max_ground_angle, math);
        let cast_filter = Filter {
            category_bits: self.category_bits,
            mask_bits: !self.category_bits,
            group_index: 0,
        };

        // Cast wheels in ascending wheel index order.
        let mut hits: [Option<WheelCastHit>; WAGON_WHEEL_COUNT] = [None, None, None, None];
        {
            let query = WorldWheelQuery::new(world);
            for (i, wheel) in self.wheels.iter().enumerate() {
                let wheel_steer = if wheel.steered { steer } else { 0.0 };
                let mount_local = self.wheel_mount(wheel, wheel_steer, math);
                let wheel_q = transform
                    .q
                    .mul_quat(quat_from_axis_angle(Vec3::Y, wheel_steer, math));
                let wheel_fwd = wheel_q.rotate(Vec3::X);
                let wheel_axle = wheel_fwd.cross(up).normalize();
                let spec = WheelCastSpec {
                    origin: transform.apply(mount_local),
                    direction: -up,
                    forward: wheel_fwd,
                    axle: wheel_axle,
                    radius: wheel.radius,
                    half_width: wheel.half_width,
                    max_suspension_length: tuning.suspension_travel,
                    filter: cast_filter,
                    ignore_body: self.chassis_id,
                };
                hits[i] = tester.collide(&query, &spec, math);
            }
        }

        for (i, hit) in hits.into_iter().enumerate() {
            let wheel_steered = self.wheels[i].steered;
            let wheel_braked = self.wheels[i].braked;
            let wheel_steer = if wheel_steered { steer } else { 0.0 };
            let brake_force = if braking && wheel_braked {
                tuning.brake_force * self.weight
            } else {
                0.0
            };

            let Some(contact) = hit else {
                self.wheels[i].grounded = false;
                self.wheels[i].tire_joint = None;
                self.wheels[i].ground_id = None;
                continue;
            };
            if contact.overlapped {
                self.overlap_cast_count += 1;
            }
            if world.body_type(contact.body_id) == BodyType::Dynamic {
                world.wake_body(contact.body_id);
            }
            self.wheels[i].grounded = true;
            self.wheels[i].contact_point = contact.point;
            self.wheels[i].contact_normal = contact.normal;
            self.update_wheel_joint(world, i, contact, wheel_steer, brake_force, math);
        }

        self.update_roll_joint(world, transform, math);
        self.update_horse(world, dt, math);
        self.update_horse_joints(world, math);
        self.tuning_changed = false;

        // Draft force along the shafts at the kingbolt.
        let heading = self.shaft_direction;
        let kingbolt = self.kingbolt_world(world);
        self.speed = world.world_point_velocity(self.chassis_id, kingbolt).dot(heading);
        self.draft_force = 0.0;

        let target = tuning.gait_speed[input.gait.index()];
        let stalled = moving && target > 0.0 && self.speed < tuning.strain_speed;
        let straining = stalled && !self.strain_spent && tuning.strain_duration > 0.0;
        if straining {
            self.strain_time += dt;
            self.strain_spent = self.strain_time >= tuning.strain_duration;
        } else {
            let recovery_rate = if tuning.strain_recovery > 0.0 {
                tuning.strain_duration / tuning.strain_recovery
            } else {
                FLT_MAX
            };
            self.strain_time = det_max(self.strain_time - recovery_rate * dt, 0.0);
            self.strain_spent = self.strain_spent && self.strain_time > 0.0;
        }

        let strain_rate = 2.0 * dt;
        let strain_target = if straining { 1.0 } else { 0.0 };
        self.strain += det_clamp(strain_target - self.strain, -strain_rate, strain_rate);

        if moving {
            let mut draft = tuning.draft[input.gait.index()];
            draft += self.strain * det_max(tuning.strain_draft - draft, 0.0);
            let force = det_clamp(
                self.mass * tuning.draft_gain * (target - self.speed),
                -tuning.holdback * self.weight,
                draft * self.weight,
            );
            self.draft_force = force;
            world.apply_force(self.chassis_id, heading.scale(force), kingbolt, true);
        }
    }

    /// Post-step: read forces, suspension lengths, horse offset, and spin angles (Box3D's
    /// `UpdateWagonResults`).
    pub fn post_step(&mut self, world: &World, dt: f32, math: &dyn DetMath) {
        let awake = world.is_awake(self.chassis_id);
        let transform = world.transform(self.chassis_id);

        self.roll_torque = self
            .roll_joint
            .as_ref()
            .map_or(0.0, |j| j.constraint_torque().length());

        // Horse offset from the kingbolt across the ground plane.
        let horse = world.transform(self.horse_id);
        let up = transform.q.rotate(Vec3::Y);
        let stray = horse.apply(self.shaft_frame_b.p) - self.kingbolt_world(world);
        self.horse_offset = mul_sub(stray, stray.dot(up), up).length();
        let mut horse_fwd = horse.q.rotate(Vec3::X);
        horse_fwd.y = 0.0;
        let cosine = horse_fwd.normalize().dot(self.heading(world, math));
        self.horse_offset_angle = DetMath::acos(math, det_clamp(cosine, -1.0, 1.0));

        let steer = self.steer;
        let brake = self.brake;
        let travel = self.tuning.suspension_travel;
        let kingbolt = self.kingbolt;
        let chassis_id = self.chassis_id;

        for wheel in &mut self.wheels {
            let Some(joint) = &wheel.tire_joint else {
                wheel.grounded = false;
                wheel.normal_force = 0.0;
                wheel.lateral_force = 0.0;
                wheel.rolling_force = 0.0;
                wheel.saturated = false;
                wheel.suspension_length = travel;
                wheel.spin_angle = unwind_angle(wheel.spin_angle + wheel.spin_speed * dt);
                continue;
            };
            let len = joint.suspension_length(world);
            wheel.suspension_length = det_clamp(len, 0.0, travel);
            wheel.normal_force = joint.normal_force();
            wheel.lateral_force = joint.lateral_force();
            wheel.rolling_force = joint.rolling_force();
            wheel.saturated = joint.saturated;

            if !awake {
                wheel.spin_speed = 0.0;
                continue;
            }
            let wheel_steer = if wheel.steered { steer } else { 0.0 };
            let mount = compute_wheel_mount(kingbolt, wheel, wheel_steer, math);
            let hub = transform.apply(mul_sub(mount, wheel.suspension_length, Vec3::Y));
            let wheel_q = transform
                .q
                .mul_quat(quat_from_axis_angle(Vec3::Y, wheel_steer, math));
            let fwd = wheel_q.rotate(Vec3::X);
            let ground_speed = world.world_point_velocity(chassis_id, hub).dot(fwd);
            let locked = wheel.saturated && brake && wheel.braked;
            wheel.spin_speed = if locked { 0.0 } else { -ground_speed / wheel.radius };
            wheel.spin_angle = unwind_angle(wheel.spin_angle + wheel.spin_speed * dt);
        }
    }

    fn wheel_mount(&self, wheel: &WagonWheel, steer: f32, math: &dyn DetMath) -> Vec3 {
        compute_wheel_mount(self.kingbolt, wheel, steer, math)
    }

    fn update_wheel_joint(
        &mut self,
        world: &World,
        idx: usize,
        contact: WheelCastHit,
        steer: f32,
        brake_force: f32,
        math: &dyn DetMath,
    ) {
        let local_point = world.local_point(contact.body_id, contact.point);
        let rot_a = world.rotation(contact.body_id);
        let mount = compute_wheel_mount(self.kingbolt, &self.wheels[idx], steer, math);
        let frame_b = Transform::new(mount, make_wheel_frame(steer, math));

        if !self.tuning_changed
            && self.wheels[idx].ground_id == Some(contact.body_id)
            && let Some(joint) = self.wheels[idx].tire_joint.as_mut()
        {
            joint.set_contact(local_point, contact.normal, rot_a);
            if self.wheels[idx].steered && self.wheels[idx].joint_steer != steer {
                joint.set_local_frame_b(frame_b);
                self.wheels[idx].joint_steer = steer;
            }
            if self.wheels[idx].joint_brake != brake_force {
                joint.set_brake_force(brake_force);
                self.wheels[idx].joint_brake = brake_force;
            }
            return;
        }

        let mut def = TireJointDef::new(contact.body_id, self.chassis_id);
        if let Some(prev) = &self.wheels[idx].tire_joint {
            def.suspension_impulse = prev.suspension_impulse;
            def.stop_impulse = prev.stop_impulse;
            def.lateral_impulse = prev.lateral_impulse;
            def.rolling_impulse = prev.rolling_impulse;
        }
        def.local_frame_a = Transform::new(local_point, Quaternion::IDENTITY);
        def.local_frame_b = frame_b;
        def.normal = contact.normal;
        def.radius = self.wheels[idx].radius;
        def.half_width = self.wheels[idx].half_width;
        def.max_suspension_length = self.tuning.suspension_travel;
        def.rest_length = self.tuning.suspension_rest_length;
        def.suspension_hertz = self.tuning.suspension_hertz;
        def.suspension_damping_ratio = self.tuning.suspension_damping_ratio;
        def.bump_damping_ratio = self.tuning.bump_damping_ratio;
        def.max_suspension_force = self.tuning.max_suspension_force * self.weight;
        def.bump_stop_hertz = self.tuning.bump_stop_hertz;
        def.bump_stop_damping_ratio = self.tuning.bump_stop_damping_ratio;
        def.lateral_friction = self.tuning.lateral_friction;
        def.rolling_friction = self.tuning.rolling_friction;
        def.rolling_resistance = self.tuning.rolling_resistance;
        def.brake_force = brake_force;
        def.tire_force_height = self.tuning.tire_force_height;

        self.wheels[idx].tire_joint = Some(TireJoint::from_def(&def, rot_a));
        self.wheels[idx].ground_id = Some(contact.body_id);
        self.wheels[idx].joint_steer = steer;
        self.wheels[idx].joint_brake = brake_force;
    }

    fn update_roll_joint(&mut self, world: &mut World, transform: Transform, math: &dyn DetMath) {
        let tuning = self.tuning;
        if tuning.max_roll_torque <= 0.0 || tuning.roll_hertz <= 0.0 {
            self.roll_joint = None;
            self.roll_torque = 0.0;
            return;
        }

        let mut ground_up = Vec3::ZERO;
        for w in &self.wheels {
            if w.grounded {
                ground_up += w.contact_normal;
            }
        }
        if ground_up.length_squared() == 0.0 {
            ground_up = -world.def().gravity;
        }
        let forward = transform.q.rotate(Vec3::X);
        let (len, mut up) = mul_sub(ground_up, ground_up.dot(forward), forward).length_and_normalize();
        if len < 0.1 {
            up = self.roll_up;
        }
        let max_torque = tuning.max_roll_torque * self.weight * self.half_track;

        if self.roll_joint.is_none() {
            let anchor_id = match self.roll_anchor_id {
                Some(id) => id,
                None => {
                    let mut adef = BodyDef::new(
                        BodyType::Static,
                        transform.p,
                        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.05)),
                    );
                    adef.shape.is_sensor = true;
                    let Ok(id) = world.create_body(&adef) else {
                        return;
                    };
                    self.roll_anchor_id = Some(id);
                    id
                }
            };
            let frame_a = Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, up));
            let frame_b = Transform::new(
                world.local_center(self.chassis_id),
                quat_from_axis_angle(Vec3::X, -0.5 * PI, math),
            );
            self.roll_joint = Some(AxisAlignJoint::new(
                anchor_id,
                self.chassis_id,
                frame_a,
                frame_b,
                tuning.roll_hertz,
                tuning.roll_damping_ratio,
                max_torque,
            ));
            self.roll_up = up;
            return;
        }

        if let Some(j) = self.roll_joint.as_mut() {
            if self.tuning_changed {
                j.hertz = tuning.roll_hertz;
                j.damping_ratio = tuning.roll_damping_ratio;
                j.max_torque = max_torque;
            }
            if up.dot(self.roll_up) < 0.99999 {
                j.local_frame_a = Transform::new(Vec3::ZERO, quat_between_unit_vectors(Vec3::Z, up));
                self.roll_up = up;
            }
        }
    }

    fn update_horse(&mut self, world: &World, dt: f32, math: &dyn DetMath) {
        let up = (-world.def().gravity).normalize();
        let kingbolt = self.kingbolt_world(world);
        let heading = self.heading(world, math);
        let tuning = self.tuning;
        let min_sine = DetMath::sin(math, tuning.min_shaft_pitch);
        let max_sine = DetMath::sin(math, tuning.max_shaft_pitch);
        let stride = 2.0 * self.half_stride;
        let min_rise = stride * det_tan(tuning.min_horse_pitch, math);
        let max_rise = stride * det_tan(tuning.max_horse_pitch, math);

        let mut pitch = self.target_shaft_pitch;
        let mut ground_height = -self.tug_height;
        let mut fore = ground_height;
        let mut hind = ground_height;
        let mut hooves = [Vec3::ZERO; 2];
        let mut grounded = [false; 2];

        let query = WorldWheelQuery::new(world);
        let hoof_filter = Filter {
            category_bits: self.category_bits,
            mask_bits: !self.category_bits,
            group_index: 0,
        };
        let above = 2.0 * self.tug_height;
        let below = 2.0 * self.tug_height + self.tug_distance;

        for _ in 0..3 {
            let reach = self.tug_distance * DetMath::cos(math, pitch);
            let under = mul_add(kingbolt, reach, heading);
            let feet = [
                mul_add(under, self.half_stride, heading),
                mul_add(under, -self.half_stride, heading),
            ];
            let mut heights = [0.0f32; 2];
            for i in 0..2 {
                let ray_origin = mul_add(feet[i], above, up);
                let ray_trans = up.scale(-(above + below));
                if let Some(hit) = query.cast_ray_closest(
                    ray_origin,
                    ray_trans,
                    WheelCastFilter {
                        filter: hoof_filter,
                        ignore_body: self.chassis_id,
                        up,
                        min_up_dot: -1.0,
                    },
                ) && hit.fraction > 0.0
                    && hit.body_id != self.horse_id
                {
                    grounded[i] = true;
                    hooves[i] = hit.point;
                    heights[i] = (hit.point - kingbolt).dot(up);
                } else {
                    grounded[i] = false;
                }
            }
            if !grounded[0] && !grounded[1] {
                break;
            }
            fore = if grounded[0] { heights[0] } else { heights[1] };
            hind = if grounded[1] { heights[1] } else { heights[0] };
            let rise = fore - hind;
            if rise < min_rise {
                fore = hind + min_rise;
            } else if rise > max_rise {
                hind = fore - max_rise;
            }
            ground_height = 0.5 * (fore + hind);
            let sine = det_clamp(
                (ground_height + self.tug_height) / self.tug_distance,
                min_sine,
                max_sine,
            );
            pitch = det_asin(sine, math);
        }

        self.target_shaft_pitch = pitch;
        spring_toward(
            &mut self.shaft_pitch,
            &mut self.shaft_pitch_rate,
            pitch,
            tuning.horse_pitch_hertz,
            tuning.horse_pitch_damping_ratio,
            dt,
        );
        pitch = det_clamp(self.shaft_pitch, tuning.min_shaft_pitch, tuning.max_shaft_pitch);
        let (sp, cp) = DetMath::sin_cos(math, pitch);
        self.shaft_direction = Vec3::blend2(cp, heading, sp, up);

        let reach = self.tug_distance * cp;
        let root_height = self.tug_distance * sp - self.tug_height;
        let root = kingbolt + mul_add(heading.scale(reach), root_height, up);

        let yaw = DetMath::atan2(math, -heading.z, heading.x);
        let body_pitch = DetMath::atan2(math, fore - hind, stride);
        spring_toward(
            &mut self.horse_pitch,
            &mut self.horse_pitch_rate,
            body_pitch,
            tuning.horse_pitch_hertz,
            tuning.horse_pitch_damping_ratio,
            dt,
        );
        let q = quat_from_axis_angle(Vec3::Y, yaw, math).mul_quat(quat_from_axis_angle(
            Vec3::Z,
            self.horse_pitch,
            math,
        ));
        self.horse_transform = Transform::new(root, q);

        for (i, &is_grounded) in grounded.iter().enumerate() {
            let side = if i == 0 { 1.0 } else { -1.0 };
            let height = if i == 0 { fore } else { hind };
            self.hooves[i] = kingbolt + mul_add(heading.scale(reach + side * self.half_stride), height, up);
            self.hoof_grounded[i] = is_grounded;
        }
    }

    fn compute_horse_frames(&self, world: &World, math: &dyn DetMath) -> HorseFrames {
        let horse = self.horse_transform;
        let chassis = world.transform(self.chassis_id);
        let anchor = world.transform(self.horse_anchor_id);

        let steer = quat_from_axis_angle(Vec3::Y, self.steer, math);
        let upright = quat_from_axis_angle(Vec3::X, -0.5 * PI, math);
        let leg_q = chassis.q.mul_quat(steer).mul_quat(upright);
        let leg_a = inv_mul_transform(anchor, Transform::new(horse.p, leg_q));
        let leg_b = Transform::new(Vec3::ZERO, horse.q.conjugate().mul_quat(leg_q));
        let shaft_b = Transform::new(
            horse.q.inv_rotate(self.kingbolt_world(world) - horse.p),
            Quaternion::IDENTITY,
        );
        let tug = mul_add(self.kingbolt, self.tug_distance, steer.rotate(Vec3::X));
        let tug_a = Transform::new(tug, steer);
        let tug_b = Transform::new(
            horse.q.inv_rotate(chassis.apply(tug) - horse.p),
            Quaternion::IDENTITY,
        );
        HorseFrames {
            leg_a,
            leg_b,
            shaft_b,
            tug_a,
            tug_b,
        }
    }

    fn update_horse_joints(&mut self, world: &mut World, math: &dyn DetMath) {
        if self.tuning_changed {
            let mut m = world.body_material(self.horse_id);
            m.friction = self.tuning.bumper_friction;
            world.set_body_material(self.horse_id, m);
            let mut cm = world.body_material(self.chassis_id);
            cm.friction = self.tuning.bumper_friction;
            world.set_body_material(self.chassis_id, cm);
        }
        let anchor = world.position(self.horse_anchor_id);
        if (self.horse_transform.p - anchor).length() > 10.0 {
            world.set_transform(
                self.horse_anchor_id,
                Transform::new(self.horse_transform.p, Quaternion::IDENTITY),
            );
        }
        let frames = self.compute_horse_frames(world, math);
        if frame_changed(frames.leg_a, self.leg_frame_a) {
            self.leg_joint.local_frame_a = frames.leg_a;
            self.leg_frame_a = frames.leg_a;
        }
        if frame_changed(frames.leg_b, self.leg_frame_b) {
            self.leg_joint.local_frame_b = frames.leg_b;
            self.leg_frame_b = frames.leg_b;
        }
        if frame_changed(frames.shaft_b, self.shaft_frame_b) {
            self.shaft_joint.local_frame_b = frames.shaft_b;
            self.shaft_frame_b = frames.shaft_b;
        }
        if frame_changed(frames.tug_a, self.tug_frame_a) {
            self.tug_joint.local_frame_a = frames.tug_a;
            self.tug_frame_a = frames.tug_a;
        }
        if frame_changed(frames.tug_b, self.tug_frame_b) {
            self.tug_joint.local_frame_b = frames.tug_b;
            self.tug_frame_b = frames.tug_b;
        }
    }

    /// Leg constraint force along chassis forward and lateral axes, as a multiple of wagon weight.
    #[must_use]
    pub fn leg_drag(&self, world: &World) -> f32 {
        let force = self.leg_joint.constraint_force(world);
        let q = world.rotation(self.chassis_id);
        let forward = force.dot(q.rotate(Vec3::X));
        let lateral = force.dot(q.rotate(Vec3::Z));
        sqrt(forward * forward + lateral * lateral) / self.weight
    }
}

impl SubstepConstraintHook for Wagon {
    fn prepare(&mut self, world: &World, ctx: &StepContext) {
        for wheel in &mut self.wheels {
            if let Some(j) = wheel.tire_joint.as_mut() {
                j.prepare(world, ctx);
            }
        }
        if let Some(j) = self.roll_joint.as_mut() {
            j.prepare(world, ctx);
        }
        self.leg_joint.prepare(world, ctx);
        self.shaft_joint.prepare(world, ctx);
        self.tug_joint.prepare(world, ctx);
    }

    fn warm_start(&mut self, _world: &World, states: &mut [BodyState]) {
        for wheel in &self.wheels {
            if let Some(j) = wheel.tire_joint.as_ref() {
                j.warm_start(states);
            }
        }
        if let Some(j) = self.roll_joint.as_ref() {
            j.warm_start(states);
        }
        self.leg_joint.warm_start(states);
        self.shaft_joint.warm_start(states);
        self.tug_joint.warm_start(states);
    }

    fn pre_solve_substep(&mut self, _world: &World, _states: &mut [BodyState], _ctx: &StepContext) {}

    fn solve(&mut self, _world: &World, states: &mut [BodyState], ctx: &StepContext, use_bias: bool) {
        let no_mod = TireDriveModulation::default();
        for wheel in &mut self.wheels {
            if let Some(j) = wheel.tire_joint.as_mut() {
                let _ = j.solve(states, ctx, use_bias, no_mod);
            }
        }
        if let Some(j) = self.roll_joint.as_mut() {
            j.solve(states, ctx, use_bias);
        }
        self.leg_joint.solve(states, use_bias);
        self.shaft_joint.solve(states, use_bias);
        self.tug_joint.solve(states, use_bias);
    }
}

impl StateHash for Wagon {
    fn hash_into(&self, m: &mut Mix) {
        m.u64(i64::from(self.chassis_id.raw()) as u64);
        m.u64(i64::from(self.horse_id.raw()) as u64);
        m.u64(i64::from(self.horse_anchor_id.raw()) as u64);
        match self.roll_anchor_id {
            Some(id) => {
                m.u64(1);
                m.u64(i64::from(id.raw()) as u64);
            }
            None => m.u64(0),
        }
        m.u64(self.category_bits);
        hash_wagon_tuning(&self.tuning, m);
        m.u64(u64::from(self.tuning_changed));
        m.f32(self.mass);
        m.f32(self.weight);
        self.kingbolt.hash_into(m);
        m.f32(self.half_track);
        m.f32(self.wheelbase);
        m.f32(self.shaft_length);
        m.f32(self.tug_distance);
        m.f32(self.tug_height);
        m.f32(self.half_stride);
        for wheel in &self.wheels {
            wheel.hash_into(m);
        }
        match &self.roll_joint {
            Some(joint) => {
                m.u64(1);
                joint.hash_into(m);
            }
            None => m.u64(0),
        }
        self.roll_up.hash_into(m);
        m.f32(self.roll_torque);
        self.leg_joint.hash_into(m);
        self.shaft_joint.hash_into(m);
        self.tug_joint.hash_into(m);
        self.horse_capsule.center1.hash_into(m);
        self.horse_capsule.center2.hash_into(m);
        m.f32(self.horse_capsule.radius);
        m.u64(self.gait as u64);
        m.u64(u64::from(self.brake));
        m.f32(self.steer);
        m.f32(self.steer_limit);
        m.f32(self.speed);
        m.f32(self.draft_force);
        m.f32(self.strain);
        m.f32(self.strain_time);
        m.u64(u64::from(self.strain_spent));
        m.u64(i64::from(self.overlap_cast_count) as u64);
        m.f32(self.shaft_pitch);
        m.f32(self.shaft_pitch_rate);
        m.f32(self.target_shaft_pitch);
        self.shaft_direction.hash_into(m);
        m.f32(self.horse_pitch);
        m.f32(self.horse_pitch_rate);
        self.horse_transform.hash_into(m);
        for hoof in &self.hooves {
            hoof.hash_into(m);
        }
        for &grounded in &self.hoof_grounded {
            m.u64(u64::from(grounded));
        }
        self.leg_frame_a.hash_into(m);
        self.leg_frame_b.hash_into(m);
        self.shaft_frame_b.hash_into(m);
        self.tug_frame_a.hash_into(m);
        self.tug_frame_b.hash_into(m);
        m.f32(self.horse_offset);
        m.f32(self.horse_offset_angle);
    }
}

impl DetState for Wagon {
    const STATE_TAG: [u8; 8] = *b"phywagon";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        w.i32(self.chassis_id.raw());
        w.i32(self.horse_id.raw());
        w.i32(self.horse_anchor_id.raw());
        match self.roll_anchor_id {
            Some(id) => {
                w.bool(true);
                w.i32(id.raw());
            }
            None => w.bool(false),
        }
        w.u64(self.category_bits);
        save_wagon_tuning(&self.tuning, w);
        w.bool(self.tuning_changed);
        w.f32(self.mass);
        w.f32(self.weight);
        self.kingbolt.save(w);
        w.f32(self.half_track);
        w.f32(self.wheelbase);
        w.f32(self.shaft_length);
        w.f32(self.tug_distance);
        w.f32(self.tug_height);
        w.f32(self.half_stride);
        for wheel in &self.wheels {
            wheel.save(w);
        }
        match &self.roll_joint {
            Some(j) => {
                w.bool(true);
                j.save(w);
            }
            None => w.bool(false),
        }
        self.roll_up.save(w);
        w.f32(self.roll_torque);
        self.leg_joint.save(w);
        self.shaft_joint.save(w);
        self.tug_joint.save(w);
        self.horse_capsule.center1.save(w);
        self.horse_capsule.center2.save(w);
        w.f32(self.horse_capsule.radius);
        w.u8(self.gait as u8);
        w.bool(self.brake);
        w.f32(self.steer);
        w.f32(self.steer_limit);
        w.f32(self.speed);
        w.f32(self.draft_force);
        w.f32(self.strain);
        w.f32(self.strain_time);
        w.bool(self.strain_spent);
        w.i32(self.overlap_cast_count);
        w.f32(self.shaft_pitch);
        w.f32(self.shaft_pitch_rate);
        w.f32(self.target_shaft_pitch);
        self.shaft_direction.save(w);
        w.f32(self.horse_pitch);
        w.f32(self.horse_pitch_rate);
        self.horse_transform.p.save(w);
        self.horse_transform.q.save(w);
        for h in &self.hooves {
            h.save(w);
        }
        for &g in &self.hoof_grounded {
            w.bool(g);
        }
        save_xf(self.leg_frame_a, w);
        save_xf(self.leg_frame_b, w);
        save_xf(self.shaft_frame_b, w);
        save_xf(self.tug_frame_a, w);
        save_xf(self.tug_frame_b, w);
        w.f32(self.horse_offset);
        w.f32(self.horse_offset_angle);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let chassis_id = BodyId::from_raw(r.i32()?);
        let horse_id = BodyId::from_raw(r.i32()?);
        let horse_anchor_id = BodyId::from_raw(r.i32()?);
        let roll_anchor_id = if r.bool()? {
            Some(BodyId::from_raw(r.i32()?))
        } else {
            None
        };
        let category_bits = r.u64()?;
        let tuning = load_wagon_tuning(r)?;
        let tuning_changed = r.bool()?;
        let mass = r.f32()?;
        let weight = r.f32()?;
        let kingbolt = Vec3::load(r)?;
        let half_track = r.f32()?;
        let wheelbase = r.f32()?;
        let shaft_length = r.f32()?;
        let tug_distance = r.f32()?;
        let tug_height = r.f32()?;
        let half_stride = r.f32()?;
        let wheels = [
            WagonWheel::load(r)?,
            WagonWheel::load(r)?,
            WagonWheel::load(r)?,
            WagonWheel::load(r)?,
        ];
        let roll_joint = if r.bool()? {
            Some(AxisAlignJoint::load(r)?)
        } else {
            None
        };
        let roll_up = Vec3::load(r)?;
        let roll_torque = r.f32()?;
        let leg_joint = MotionLockJoint::load(r)?;
        let shaft_joint = MotionLockJoint::load(r)?;
        let tug_joint = MotionLockJoint::load(r)?;
        let horse_capsule = Capsule {
            center1: Vec3::load(r)?,
            center2: Vec3::load(r)?,
            radius: r.f32()?,
        };
        let gait = WagonGait::from_u8(r.u8()?)?;
        let brake = r.bool()?;
        let steer = r.f32()?;
        let steer_limit = r.f32()?;
        let speed = r.f32()?;
        let draft_force = r.f32()?;
        let strain = r.f32()?;
        let strain_time = r.f32()?;
        let strain_spent = r.bool()?;
        let overlap_cast_count = r.i32()?;
        let shaft_pitch = r.f32()?;
        let shaft_pitch_rate = r.f32()?;
        let target_shaft_pitch = r.f32()?;
        let shaft_direction = Vec3::load(r)?;
        let horse_pitch = r.f32()?;
        let horse_pitch_rate = r.f32()?;
        let horse_transform = load_xf(r)?;
        let hooves = [Vec3::load(r)?, Vec3::load(r)?];
        let hoof_grounded = [r.bool()?, r.bool()?];
        let leg_frame_a = load_xf(r)?;
        let leg_frame_b = load_xf(r)?;
        let shaft_frame_b = load_xf(r)?;
        let tug_frame_a = load_xf(r)?;
        let tug_frame_b = load_xf(r)?;
        let horse_offset = r.f32()?;
        let horse_offset_angle = r.f32()?;
        Ok(Self {
            chassis_id,
            horse_id,
            horse_anchor_id,
            roll_anchor_id,
            category_bits,
            tuning,
            tuning_changed,
            mass,
            weight,
            kingbolt,
            half_track,
            wheelbase,
            shaft_length,
            tug_distance,
            tug_height,
            half_stride,
            wheels,
            roll_joint,
            roll_up,
            roll_torque,
            leg_joint,
            shaft_joint,
            tug_joint,
            horse_capsule,
            gait,
            brake,
            steer,
            steer_limit,
            speed,
            draft_force,
            strain,
            strain_time,
            strain_spent,
            overlap_cast_count,
            shaft_pitch,
            shaft_pitch_rate,
            target_shaft_pitch,
            shaft_direction,
            horse_pitch,
            horse_pitch_rate,
            horse_transform,
            hooves,
            hoof_grounded,
            leg_frame_a,
            leg_frame_b,
            shaft_frame_b,
            tug_frame_a,
            tug_frame_b,
            horse_offset,
            horse_offset_angle,
        })
    }
}

struct HorseFrames {
    leg_a: Transform,
    leg_b: Transform,
    shaft_b: Transform,
    tug_a: Transform,
    tug_b: Transform,
}

fn save_xf(xf: Transform, w: &mut DetWriter) {
    xf.p.save(w);
    xf.q.save(w);
}

fn load_xf(r: &mut DetReader<'_>) -> Result<Transform, DetStateError> {
    Ok(Transform::new(Vec3::load(r)?, Quaternion::load(r)?))
}

fn save_wagon_tuning(t: &WagonTuning, w: &mut DetWriter) {
    w.f32(t.suspension_travel);
    w.f32(t.suspension_rest_length);
    w.f32(t.suspension_hertz);
    w.f32(t.suspension_damping_ratio);
    w.f32(t.bump_damping_ratio);
    w.f32(t.max_suspension_force);
    w.f32(t.bump_stop_hertz);
    w.f32(t.bump_stop_damping_ratio);
    w.f32(t.lateral_friction);
    w.f32(t.rolling_friction);
    w.f32(t.rolling_resistance);
    w.f32(t.brake_force);
    w.f32(t.tire_force_height);
    w.f32(t.draft_gain);
    for &d in &t.draft {
        w.f32(d);
    }
    w.f32(t.holdback);
    w.f32(t.strain_draft);
    w.f32(t.strain_speed);
    w.f32(t.strain_duration);
    w.f32(t.strain_recovery);
    for &s in &t.gait_speed {
        w.f32(s);
    }
    w.f32(t.max_steer);
    w.f32(t.steer_rate);
    w.f32(t.max_lateral_acceleration);
    w.f32(t.max_ground_angle);
    w.f32(t.roll_hertz);
    w.f32(t.roll_damping_ratio);
    w.f32(t.max_roll_torque);
    w.f32(t.horse_pitch_hertz);
    w.f32(t.horse_pitch_damping_ratio);
    w.f32(t.min_shaft_pitch);
    w.f32(t.max_shaft_pitch);
    w.f32(t.min_horse_pitch);
    w.f32(t.max_horse_pitch);
    w.f32(t.bumper_friction);
}

fn load_wagon_tuning(r: &mut DetReader<'_>) -> Result<WagonTuning, DetStateError> {
    let suspension_travel = r.f32()?;
    let suspension_rest_length = r.f32()?;
    let suspension_hertz = r.f32()?;
    let suspension_damping_ratio = r.f32()?;
    let bump_damping_ratio = r.f32()?;
    let max_suspension_force = r.f32()?;
    let bump_stop_hertz = r.f32()?;
    let bump_stop_damping_ratio = r.f32()?;
    let lateral_friction = r.f32()?;
    let rolling_friction = r.f32()?;
    let rolling_resistance = r.f32()?;
    let brake_force = r.f32()?;
    let tire_force_height = r.f32()?;
    let draft_gain = r.f32()?;
    let mut draft = [0.0f32; 6];
    for slot in &mut draft {
        *slot = r.f32()?;
    }
    let holdback = r.f32()?;
    let strain_draft = r.f32()?;
    let strain_speed = r.f32()?;
    let strain_duration = r.f32()?;
    let strain_recovery = r.f32()?;
    let mut gait_speed = [0.0f32; 6];
    for slot in &mut gait_speed {
        *slot = r.f32()?;
    }
    Ok(WagonTuning {
        suspension_travel,
        suspension_rest_length,
        suspension_hertz,
        suspension_damping_ratio,
        bump_damping_ratio,
        max_suspension_force,
        bump_stop_hertz,
        bump_stop_damping_ratio,
        lateral_friction,
        rolling_friction,
        rolling_resistance,
        brake_force,
        tire_force_height,
        draft_gain,
        draft,
        holdback,
        strain_draft,
        strain_speed,
        strain_duration,
        strain_recovery,
        gait_speed,
        max_steer: r.f32()?,
        steer_rate: r.f32()?,
        max_lateral_acceleration: r.f32()?,
        max_ground_angle: r.f32()?,
        roll_hertz: r.f32()?,
        roll_damping_ratio: r.f32()?,
        max_roll_torque: r.f32()?,
        horse_pitch_hertz: r.f32()?,
        horse_pitch_damping_ratio: r.f32()?,
        min_shaft_pitch: r.f32()?,
        max_shaft_pitch: r.f32()?,
        min_horse_pitch: r.f32()?,
        max_horse_pitch: r.f32()?,
        bumper_friction: r.f32()?,
    })
}

/// Build the 10-vertex wedge hull of Box3D's wagon (`shared/wagon.c`), falling back to an offset
/// box if the dimensions are degenerate.
#[must_use]
pub fn build_wagon_hull(hull: &WagonHull, max_bottom: f32) -> Hull {
    let bottom = det_min(hull.bottom, max_bottom);
    let w = hull.half_width;
    let pts = [
        Vec3::new(hull.rear, bottom, -w),            // 0: rear bottom left
        Vec3::new(hull.rear, bottom, w),             // 1: rear bottom right
        Vec3::new(hull.rear, hull.top, -w),          // 2: rear top left
        Vec3::new(hull.rear, hull.top, w),           // 3: rear top right
        Vec3::new(hull.shoulder, bottom, -w),        // 4: shoulder bottom left
        Vec3::new(hull.shoulder, bottom, w),         // 5: shoulder bottom right
        Vec3::new(hull.shoulder, hull.top, -w),      // 6: shoulder top left
        Vec3::new(hull.shoulder, hull.top, w),       // 7: shoulder top right
        Vec3::new(hull.nose, hull.nose_bottom, 0.0), // 8: nose bottom
        Vec3::new(hull.nose, hull.top, 0.0),         // 9: nose top
    ];
    // Outward-facing triangles (CCW from outside) for the closed 10-vertex wedge hull.
    let tris: [[u32; 3]; 16] = [
        // Rear face (-X)
        [0, 3, 2],
        [0, 1, 3],
        // Bottom box face (-Y)
        [0, 5, 1],
        [0, 4, 5],
        // Top box face (+Y)
        [2, 7, 6],
        [2, 3, 7],
        // Left box face (-Z)
        [0, 6, 4],
        [0, 2, 6],
        // Right box face (+Z)
        [1, 7, 3],
        [1, 5, 7],
        // Nose top triangle (+Y)
        [6, 7, 9],
        // Sloped under-nose triangle (+X/-Y)
        [4, 8, 5],
        // Left wedge face (+X/-Z)
        [4, 9, 8],
        [4, 6, 9],
        // Right wedge face (+X/+Z)
        [5, 9, 7],
        [5, 8, 9],
    ];
    if let Ok(h) = Hull::from_triangles(&pts, &tris) {
        return h;
    }
    let box_half_height = 0.3f32;
    let center = Vec3::new(0.0, max_bottom + box_half_height, 0.0);
    Hull::make_transformed_box(
        1.6,
        box_half_height,
        0.6,
        Transform::new(center, Quaternion::IDENTITY),
    )
}

/// Build a closed Y-aligned cylinder [`Hull`] from `y_offset` to `y_offset + height` with `segments`
/// sides (`segments >= 6`), using `DetMath::sin_cos`.
#[must_use]
pub fn make_cylinder_hull(
    height: f32,
    radius: f32,
    y_offset: f32,
    segments: usize,
    math: &dyn DetMath,
) -> Hull {
    let n = segments.max(6);
    let mut pts = Vec::with_capacity(2 * n);
    let y0 = y_offset;
    let y1 = y_offset + height;
    for i in 0..n {
        let angle = 2.0 * PI * (i as f32) / (n as f32);
        let (s, c) = DetMath::sin_cos(math, angle);
        pts.push(Vec3::new(radius * c, y0, radius * s));
    }
    for i in 0..n {
        let angle = 2.0 * PI * (i as f32) / (n as f32);
        let (s, c) = DetMath::sin_cos(math, angle);
        pts.push(Vec3::new(radius * c, y1, radius * s));
    }
    let mut tris = Vec::with_capacity(4 * n - 4);
    // Side quads (outward normals: CCW looking from outside; angle increases from +X toward +Z).
    for i in 0..n {
        let next = (i + 1) % n;
        let b0 = i as u32;
        let b1 = next as u32;
        let t0 = (n + i) as u32;
        let t1 = (n + next) as u32;
        tris.push([b0, t0, t1]);
        tris.push([b0, t1, b1]);
    }
    // Bottom cap (-Y normal) and top cap (+Y normal).
    for i in 1..(n - 1) {
        tris.push([0, i as u32, (i + 1) as u32]);
        tris.push([n as u32, (n + i + 1) as u32, (n + i) as u32]);
    }
    Hull::from_triangles(&pts, &tris).unwrap_or_else(|_| {
        Hull::make_transformed_box(
            radius,
            0.5 * height,
            radius,
            Transform::new(Vec3::new(0.0, y_offset + 0.5 * height, 0.0), Quaternion::IDENTITY),
        )
    })
}

/// Build a unit quaternion from a unit axis and angle in radians through `DetMath::sin_cos`.
#[must_use]
pub fn quat_from_axis_angle(axis: Vec3, radians: f32, math: &dyn DetMath) -> Quaternion {
    let (s, c) = DetMath::sin_cos(math, 0.5 * radians);
    Quaternion::new(axis.scale(s), c)
}

/// Shortest-arc unit quaternion rotating unit vector `from` onto unit vector `to`
/// (Box3D's `b3ComputeQuatBetweenUnitVectors`).
#[must_use]
pub fn quat_between_unit_vectors(from: Vec3, to: Vec3) -> Quaternion {
    let cos_angle = from.dot(to);
    if cos_angle > 1.0 - 1.0e-6 {
        return Quaternion::IDENTITY;
    }
    if cos_angle < -1.0 + 1.0e-6 {
        return Quaternion::new(from.perp(), 0.0);
    }
    let axis = from.cross(to);
    Quaternion::new(axis, 1.0 + cos_angle).normalize()
}

/// Frame B rotation of a Box3D tire joint (`+X` up the suspension, `+Z` along axle, steered by
/// `steer` about `+Y`).
#[must_use]
pub fn make_wheel_frame(steer: f32, math: &dyn DetMath) -> Quaternion {
    let upright = quat_from_axis_angle(Vec3::Z, 0.5 * PI, math);
    quat_from_axis_angle(Vec3::Y, steer, math).mul_quat(upright)
}

fn compute_wheel_mount(kingbolt: Vec3, wheel: &WagonWheel, steer: f32, math: &dyn DetMath) -> Vec3 {
    if !wheel.steered {
        return wheel.base_mount;
    }
    let mut arm = wheel.base_mount - kingbolt;
    arm.y = 0.0;
    let turned = quat_from_axis_angle(Vec3::Y, steer, math).rotate(arm);
    Vec3::new(kingbolt.x + turned.x, wheel.base_mount.y, kingbolt.z + turned.z)
}

fn spring_toward(value: &mut f32, rate: &mut f32, target: f32, hertz: f32, damping_ratio: f32, dt: f32) {
    if dt == 0.0 || hertz <= 0.0 {
        *value = target;
        *rate = 0.0;
        return;
    }
    let omega = 2.0 * PI * hertz;
    *rate = (*rate + dt * omega * omega * (target - *value))
        / (1.0 + 2.0 * damping_ratio * omega * dt + omega * omega * dt * dt);
    *value += dt * *rate;
}

fn inv_mul_transform(a: Transform, b: Transform) -> Transform {
    Transform::new(a.q.inv_rotate(b.p - a.p), a.q.conjugate().mul_quat(b.q))
}

fn frame_changed(a: Transform, b: Transform) -> bool {
    (a.p - b.p).length() > 1.0e-3 || dot_quat(a.q, b.q).abs() < 1.0 - 1.0e-6
}

fn det_tan(x: f32, math: &dyn DetMath) -> f32 {
    let (s, c) = DetMath::sin_cos(math, x);
    s / c
}

fn det_asin(x: f32, math: &dyn DetMath) -> f32 {
    let clamped = det_clamp(x, -1.0, 1.0);
    DetMath::atan2(math, clamped, sqrt(det_max(0.0, 1.0 - clamped * clamped)))
}

fn hash_wagon_tuning(t: &WagonTuning, m: &mut Mix) {
    m.f32(t.suspension_travel);
    m.f32(t.suspension_rest_length);
    m.f32(t.suspension_hertz);
    m.f32(t.suspension_damping_ratio);
    m.f32(t.bump_damping_ratio);
    m.f32(t.max_suspension_force);
    m.f32(t.bump_stop_hertz);
    m.f32(t.bump_stop_damping_ratio);
    m.f32(t.lateral_friction);
    m.f32(t.rolling_friction);
    m.f32(t.rolling_resistance);
    m.f32(t.brake_force);
    m.f32(t.tire_force_height);
    m.f32(t.draft_gain);
    for &value in &t.draft {
        m.f32(value);
    }
    m.f32(t.holdback);
    m.f32(t.strain_draft);
    m.f32(t.strain_speed);
    m.f32(t.strain_duration);
    m.f32(t.strain_recovery);
    for &value in &t.gait_speed {
        m.f32(value);
    }
    m.f32(t.max_steer);
    m.f32(t.steer_rate);
    m.f32(t.max_lateral_acceleration);
    m.f32(t.max_ground_angle);
    m.f32(t.roll_hertz);
    m.f32(t.roll_damping_ratio);
    m.f32(t.max_roll_torque);
    m.f32(t.horse_pitch_hertz);
    m.f32(t.horse_pitch_damping_ratio);
    m.f32(t.min_shaft_pitch);
    m.f32(t.max_shaft_pitch);
    m.f32(t.min_horse_pitch);
    m.f32(t.max_horse_pitch);
    m.f32(t.bumper_friction);
}
