// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of the soft-soil contact model (ADR-16973): the pressure-sinkage law, the shear
//! law, elastic unloading, side displacement, repeated passes and a wheel at rest.
//!
//! The plate tests move a flat plate by prescribed displacement, so the measured force is the soil
//! law itself with no body dynamics in between. The wheel tests integrate a wheel under gravity with
//! the linearly implicit step the model's stiffness and damping outputs are meant for.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::soft_soil::{
    FlatSurface, Footprint, FootprintResult, SoilGrid, SoilGridConfig, SoilParams, SoilSurface,
};
use regia_phys_core::{PinnedLibm, Vec3};

const CELL: f32 = 0.04;
const GRAVITY: f32 = 9.81;
const DEG: f32 = core::f32::consts::PI / 180.0;

/// A sandy loam with a cohesive modulus large enough that the patch-size term of the pressure law
/// carries about a sixth of the pressure, and no damping, so a slow plate reads the static laws.
fn plate_soil() -> SoilParams {
    SoilParams {
        cohesive_modulus: 52.53e3,
        frictional_modulus: 1127.97e3,
        sinkage_exponent: 0.9,
        cohesion: 4.83e3,
        friction_angle: 20.0 * DEG,
        shear_modulus: 0.01,
        elastic_stiffness: 2.0e8,
        damping: 0.0,
        bulldozing_angle: 35.0 * DEG,
    }
}

/// Plate size: 8 by 24 cells, so a plate whose edges sit half a cell outside its outer cells covers
/// exactly its own area in cells.
const PLATE_X: f32 = 0.32;
const PLATE_Z: f32 = 0.96;
const PLATE_AREA: f32 = PLATE_X * PLATE_Z;
/// The patch length of the pressure law for this plate: twice its area over its perimeter.
const PLATE_B: f32 = 2.0 * PLATE_AREA / (2.0 * (PLATE_X + PLATE_Z));

fn plate(center: Vec3, velocity: Vec3) -> Footprint {
    Footprint::plate(
        1,
        center,
        Vec3::X,
        Vec3::Y,
        &[
            [-0.5 * PLATE_X, -0.5 * PLATE_Z],
            [0.5 * PLATE_X, -0.5 * PLATE_Z],
            [0.5 * PLATE_X, 0.5 * PLATE_Z],
            [-0.5 * PLATE_X, 0.5 * PLATE_Z],
        ],
    )
    .unwrap()
    .with_velocity(velocity, Vec3::ZERO)
}

fn grid_for(params: SoilParams) -> SoilGrid {
    SoilGrid::new(SoilGridConfig {
        cell_size: CELL,
        ..SoilGridConfig::new(params)
    })
    .unwrap()
}

fn bekker_pressure(soil: &SoilParams, b: f32, z: f32) -> f32 {
    (soil.cohesive_modulus / b + soil.frictional_modulus) * libm::powf(z, soil.sinkage_exponent)
}

fn bekker_sinkage(soil: &SoilParams, b: f32, pressure: f32) -> f32 {
    libm::powf(
        pressure / (soil.cohesive_modulus / b + soil.frictional_modulus),
        1.0 / soil.sinkage_exponent,
    )
}

fn step_one(
    grid: &mut SoilGrid,
    dt: f32,
    footprint: Footprint,
    out: &mut Vec<FootprintResult>,
) -> FootprintResult {
    grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[footprint], out)
        .unwrap();
    out[0]
}

#[test]
fn soil_plate_sinkage_matches_bekker() {
    let soil = plate_soil();
    let mut grid = grid_for(soil);
    let mut out = Vec::new();
    let loads = [5.0e3_f32, 10.0e3, 20.0e3, 30.0e3, 40.0e3];
    let dt = 1.0 / 240.0;
    let speed = 0.01_f32;
    let mut next = 0;
    let mut prev = (0.0_f32, 0.0_f32);
    for step in 1..=6000_u32 {
        let z = speed * dt * step as f32;
        let r = step_one(
            &mut grid,
            dt,
            plate(Vec3::new(0.02, -z, 0.02), Vec3::new(0.0, -speed, 0.0)),
            &mut out,
        );
        assert!(
            (r.mean_sinkage - z).abs() < 1.0e-4,
            "mean sinkage {} at plate depth {z}",
            r.mean_sinkage
        );
        let force = r.force.y;
        while next < loads.len() && force >= loads[next] {
            let load = loads[next];
            let t = (load - prev.1) / (force - prev.1);
            let measured = prev.0 + t * (z - prev.0);
            let expected = bekker_sinkage(&soil, PLATE_B, load / PLATE_AREA);
            let error = (measured - expected).abs() / expected;
            assert!(
                error < 0.02,
                "load {load} N: sinkage {measured} m, closed form {expected} m ({:.2} % off)",
                100.0 * error
            );
            next += 1;
        }
        prev = (z, force);
        if next == loads.len() {
            break;
        }
    }
    assert_eq!(next, loads.len(), "the plate never carried every load");
}

#[test]
fn soil_shear_matches_janosi_curve() {
    let soil = plate_soil();
    let dt = 1.0 / 240.0;
    let speed = 0.02_f32;
    for depth in [0.01_f32, 0.025, 0.05] {
        let mut grid = SoilGrid::new(SoilGridConfig {
            cell_size: CELL,
            displacement: false,
            ..SoilGridConfig::new(soil)
        })
        .unwrap();
        let mut out = Vec::new();
        // The plate starts with each edge 2 mm past a cell, so it can slide 3.6 cm without covering
        // or uncovering one: every cell under it has sheared by the full slide.
        let x0 = 0.002_f32;
        let pressed = step_one(
            &mut grid,
            dt,
            plate(Vec3::new(x0, -depth, 0.02), Vec3::ZERO),
            &mut out,
        );
        let sigma = pressed.force.y / PLATE_AREA;
        let closed = bekker_pressure(&soil, PLATE_B, depth);
        assert!(
            (sigma - closed).abs() / closed < 0.02,
            "depth {depth}: pressure {sigma} Pa, closed form {closed} Pa"
        );
        assert!(
            pressed.force.x.abs() < 1.0e-3 * pressed.force.y,
            "a plate pressed straight down shears nothing"
        );
        let tau_max = soil.cohesion + sigma * libm::tanf(soil.friction_angle);
        let steps = (0.036 / (speed * dt)) as u32;
        for step in 1..=steps {
            let j = speed * dt * step as f32;
            let r = step_one(
                &mut grid,
                dt,
                plate(Vec3::new(x0 + j, -depth, 0.02), Vec3::new(speed, 0.0, 0.0)),
                &mut out,
            );
            assert!(
                (r.contact_area - PLATE_AREA).abs() < 1.0e-4,
                "the plate covers {} m^2 after {j} m",
                r.contact_area
            );
            let expected = tau_max * PLATE_AREA * (1.0 - libm::expf(-j / soil.shear_modulus));
            let measured = -r.force.x;
            assert!(
                (measured - expected).abs() <= 0.02 * expected + 1.0e-3 * tau_max * PLATE_AREA,
                "depth {depth}, slide {j} m: shear force {measured} N, curve {expected} N"
            );
            assert!(
                measured <= tau_max * PLATE_AREA * 1.0001,
                "shear {measured} N passes the Mohr-Coulomb cap {} N",
                tau_max * PLATE_AREA
            );
        }
    }
}

#[test]
fn soil_unload_reload_follows_elastic_line() {
    // A softer elastic line than the default gives a 3 mm rebound to sample in 0.1 mm steps.
    let soil = SoilParams {
        elastic_stiffness: 2.0e7,
        ..plate_soil()
    };
    let mut grid = grid_for(soil);
    let mut out = Vec::new();
    let dt = 1.0 / 240.0;
    let unit = 1.0e-4_f32;
    let press = |grid: &mut SoilGrid, out: &mut Vec<FootprintResult>, n: u32| {
        step_one(
            grid,
            dt,
            plate(Vec3::new(0.02, -(unit * n as f32), 0.02), Vec3::ZERO),
            out,
        )
    };
    let plastic_of = |grid: &SoilGrid| grid.cell(1, 1).unwrap().plastic;

    let mut first = FootprintResult::default();
    for n in 1..=400 {
        first = press(&mut grid, &mut out, n);
    }
    let z1 = unit * 400.0;
    let f1 = first.force.y;
    let p1 = plastic_of(&grid);
    assert!(p1 > 0.0 && p1 < z1, "plastic sinkage {p1} m under a {z1} m press");
    let closed = bekker_pressure(&soil, PLATE_B, z1) * PLATE_AREA;
    assert!(
        (f1 - closed).abs() / closed < 0.02,
        "first press {f1} N, closed form {closed} N"
    );

    // Unload: the force falls along the elastic line and the plastic sinkage stays.
    let elastic_force = |n: u32| {
        let stretch = unit * n as f32 - p1;
        if stretch > 0.0 {
            soil.elastic_stiffness * stretch * PLATE_AREA
        } else {
            0.0
        }
    };
    let mut released = false;
    for n in (300..400).rev() {
        let r = press(&mut grid, &mut out, n);
        assert_eq!(
            plastic_of(&grid).to_bits(),
            p1.to_bits(),
            "unloading changed the plastic sinkage"
        );
        assert!(
            (r.force.y - elastic_force(n)).abs() <= 0.01 * f1,
            "unload at {} m: {} N, elastic line {} N",
            unit * n as f32,
            r.force.y,
            elastic_force(n)
        );
        released |= r.force.y == 0.0;
    }
    assert!(released, "the plate never came free of the soil");

    // Reload: no new sinkage until the old pressure is passed.
    for n in 300..400 {
        let r = press(&mut grid, &mut out, n);
        assert_eq!(
            plastic_of(&grid).to_bits(),
            p1.to_bits(),
            "reloading below the old pressure sank the soil"
        );
        assert!(
            r.force.y < f1,
            "reload reached {} N below the old depth",
            r.force.y
        );
        assert!(
            (r.force.y - elastic_force(n)).abs() <= 0.01 * f1,
            "reload at {} m: {} N, elastic line {} N",
            unit * n as f32,
            r.force.y,
            elastic_force(n)
        );
    }
    let back = press(&mut grid, &mut out, 400);
    assert!(
        (back.force.y - f1).abs() <= 0.01 * f1,
        "back at the old depth: {} N, was {f1} N",
        back.force.y
    );
    assert!(
        (plastic_of(&grid) - p1).abs() < 1.0e-6,
        "returning to the old depth moved the plastic sinkage"
    );

    // Past the old pressure the soil yields again, along the first-loading curve.
    let mut last = back;
    for n in 401..=500 {
        last = press(&mut grid, &mut out, n);
    }
    assert!(
        plastic_of(&grid) > p1 + 0.005,
        "pressing past the old depth did not sink the soil"
    );
    let closed = bekker_pressure(&soil, PLATE_B, unit * 500.0) * PLATE_AREA;
    assert!(
        (last.force.y - closed).abs() / closed < 0.02,
        "second loading {} N, closed form {closed} N",
        last.force.y
    );
}

/// A wheel on its axle along +Z that rolls toward +X, with the planar state the tests integrate.
struct Wheel {
    mass: f32,
    radius: f32,
    half_width: f32,
    position: Vec3,
    velocity: Vec3,
    /// Spin about +Z in radians per second; rolling toward +X is negative.
    spin: f32,
    /// Rolled angle about +Z in radians.
    angle: f32,
}

impl Wheel {
    fn new(mass: f32, x: f32, y: f32) -> Self {
        Self {
            mass,
            radius: 0.4,
            half_width: 0.15,
            position: Vec3::new(x, y, 0.02),
            velocity: Vec3::ZERO,
            spin: 0.0,
            angle: 0.0,
        }
    }

    fn inertia(&self) -> f32 {
        0.5 * self.mass * self.radius * self.radius
    }

    fn footprint(&self) -> Footprint {
        Footprint::wheel(7, self.position, Vec3::Z, self.radius, self.half_width)
            .with_velocity(self.velocity, Vec3::new(0.0, 0.0, self.spin))
    }

    /// The vertical step: linearly implicit in the soil's stiffness and damping, so the stiff elastic
    /// line is stable at any step length. The sign of the new velocity is the sign of the explicit
    /// part, whatever the stiffness, so it picks the branch: a wheel that ends the step rising
    /// unloads the soil along its elastic line.
    fn step_vertical(&mut self, dt: f32, r: &FootprintResult) {
        let m = self.mass;
        let v = self.velocity.y;
        let rhs = v + dt * (r.force.y / m - GRAVITY) + dt * r.normal_damping * v / m;
        let stiffness = if rhs > 0.0 {
            r.unloading_stiffness
        } else {
            r.normal_stiffness
        };
        let lhs = 1.0 + dt * r.normal_damping / m + dt * dt * stiffness / m;
        self.velocity.y = rhs / lhs;
        self.position.y += dt * self.velocity.y;
    }

    /// The free planar step: vertical as above, travel and spin by semi-implicit Euler.
    fn step_free(&mut self, dt: f32, r: &FootprintResult) {
        self.step_vertical(dt, r);
        self.velocity.x += dt * r.force.x / self.mass;
        self.position.x += dt * self.velocity.x;
        self.spin += dt * r.torque.z / self.inertia();
        self.angle += dt * self.spin;
    }

    /// Travel at a prescribed speed and slip; only the height is integrated.
    fn step_driven(&mut self, dt: f32, r: &FootprintResult, speed: f32, slip: f32) {
        self.step_vertical(dt, r);
        self.velocity.x = speed;
        self.spin = -speed / (self.radius * (1.0 - slip));
        self.position.x += dt * speed;
    }

    fn energy(&self) -> f32 {
        0.5 * self.mass * self.velocity.dot(self.velocity)
            + 0.5 * self.inertia() * self.spin * self.spin
            + self.mass * GRAVITY * self.position.y
    }
}

#[test]
fn soil_displacement_conserves_volume() {
    let mut grid = grid_for(SoilParams::DRY_SAND);
    let mut out = Vec::new();
    let mut wheel = Wheel::new(600.0, 0.0, 0.4);
    let dt = 1.0 / 120.0;
    wheel.velocity.x = 1.5;
    for step in 1..=1000_u32 {
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel.footprint()], &mut out)
            .unwrap();
        wheel.step_driven(dt, &out[0], 1.5, 0.2);
        if step.is_multiple_of(100) {
            let v = grid.volume();
            assert!(v.sunk > 0.0, "step {step}: nothing sank");
            let moved = v.raised + v.pending;
            assert!(
                (moved - v.sunk).abs() <= 1.0e-3 * v.sunk,
                "step {step}: {} m^3 sank, {} m^3 came back up",
                v.sunk,
                moved
            );
        }
    }
    let v = grid.volume();
    assert!(v.sunk > 0.01, "a 12 m rut holds only {} m^3", v.sunk);
    assert!(
        v.raised > 0.5 * v.sunk,
        "most displaced soil should lie in the berms, {} of {}",
        v.raised,
        v.sunk
    );
}

#[test]
fn soil_berm_relaxes_to_bulldozing_angle() {
    let soil = SoilParams::DRY_SAND;
    let mut grid = grid_for(soil);
    let mut out = Vec::new();
    let mut wheel = Wheel::new(600.0, 0.0, 0.4);
    let dt = 1.0 / 120.0;
    for _ in 0..240 {
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel.footprint()], &mut out)
            .unwrap();
        wheel.step_driven(dt, &out[0], 1.5, 0.2);
    }
    let before = grid.volume();
    // The wheel is gone; the rut walls and berms keep sliding until no slope is steeper than the
    // bulldozing angle.
    for _ in 0..1200 {
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[], &mut out)
            .unwrap();
    }
    let after = grid.volume();
    assert!(
        (after.raised + after.pending - after.sunk).abs() <= 1.0e-3 * after.sunk,
        "relaxing lost soil: {after:?} from {before:?}"
    );
    let limit = CELL * libm::tanf(soil.bulldozing_angle) * 1.02 + 1.0e-4;
    let mut pairs = 0_u32;
    for ix in -40..120_i32 {
        for iz in -20..20_i32 {
            let Some(a) = grid.cell(ix, iz) else { continue };
            for (jx, jz) in [(ix + 1, iz), (ix, iz + 1)] {
                let Some(b) = grid.cell(jx, jz) else { continue };
                pairs += 1;
                let step = (a.height() - b.height()).abs();
                assert!(
                    step <= limit,
                    "cells ({ix},{iz}) and ({jx},{jz}) differ by {step} m, limit {limit} m"
                );
            }
        }
    }
    assert!(pairs > 1000, "the rut touched only {pairs} cell pairs");
}

/// Mean drop of the rut's center line below the undisturbed surface over `x` in 1.5 m to 4 m.
fn rut_depth(grid: &SoilGrid) -> f32 {
    let mut sum = 0.0;
    let mut n = 0.0;
    for ix in 38..=100_i32 {
        for iz in -1..=2_i32 {
            let c = grid.cell(ix, iz).unwrap();
            sum += c.base - c.height();
            n += 1.0;
        }
    }
    sum / n
}

/// One pass of a towed wheel from `x = 0` to `x = 5`; returns the mean motion resistance over the
/// measured stretch.
fn towed_pass(grid: &mut SoilGrid, out: &mut Vec<FootprintResult>) -> f32 {
    let dt = 1.0 / 120.0;
    let mut wheel = Wheel::new(600.0, 0.0, 0.4);
    let mut sum = 0.0;
    let mut n = 0.0;
    while wheel.position.x < 5.0 {
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel.footprint()], out)
            .unwrap();
        if wheel.position.x >= 1.5 && wheel.position.x <= 4.0 {
            sum += out[0].motion_resistance;
            n += 1.0;
        }
        wheel.step_driven(dt, &out[0], 1.0, 0.0);
    }
    sum / n
}

#[test]
fn soil_repeated_pass_sinks_less() {
    let mut grid = grid_for(SoilParams::DRY_SAND);
    let mut out = Vec::new();
    let first = towed_pass(&mut grid, &mut out);
    let depth_first = rut_depth(&grid);
    let second = towed_pass(&mut grid, &mut out);
    let depth_second = rut_depth(&grid);
    assert!(
        first > 50.0,
        "a 600 kg wheel on dry sand should meet real resistance, got {first} N"
    );
    assert!(depth_first > 0.005, "the first pass left a {depth_first} m rut");
    assert!(
        second < first,
        "second pass resistance {second} N, first {first} N"
    );
    let extra = depth_second - depth_first;
    assert!(
        extra < depth_first,
        "the second pass sank {extra} m more, the first {depth_first} m"
    );
}

#[test]
fn soil_resting_wheel_does_not_creep() {
    let mut grid = grid_for(SoilParams::DRY_SAND);
    let mut out = Vec::new();
    let mut wheel = Wheel::new(600.0, 0.0, 0.4);
    let dt = 1.0 / 60.0;
    let settle = 300;
    let mut rest = (Vec3::ZERO, 0.0_f32, 0.0_f32);
    for step in 0..3600_u32 {
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel.footprint()], &mut out)
            .unwrap();
        wheel.step_free(dt, &out[0]);
        if step == settle {
            rest = (wheel.position, wheel.angle, wheel.energy());
            assert!(
                out[0].force.y > 0.9 * wheel.mass * GRAVITY,
                "the soil does not carry the wheel"
            );
        }
        if step > settle {
            let drift = wheel.position - rest.0;
            assert!(
                drift.x.abs() < 1.0e-3 && drift.y.abs() < 1.0e-3,
                "step {step}: the resting wheel drifted by {drift:?}"
            );
            let rolled = (wheel.angle - rest.1) * wheel.radius;
            assert!(
                rolled.abs() < 1.0e-3,
                "step {step}: the resting wheel rolled {rolled} m at the rim"
            );
            assert!(
                wheel.energy() <= rest.2 + 1.0e-2,
                "step {step}: energy rose from {} J to {} J",
                rest.2,
                wheel.energy()
            );
        }
    }
    assert!(wheel.position.y < 0.4, "the wheel never sank into the sand");
}

/// A plane that falls toward +X.
struct Slope(f32);

impl SoilSurface for Slope {
    fn height(&self, x: f32, _z: f32) -> f32 {
        -self.0 * x
    }
}

#[test]
fn soil_braked_wheel_holds_on_slope() {
    // 5 degrees is well inside what the shear strength of loam can hold for a locked wheel.
    let grade = libm::tanf(5.0 * DEG);
    let surface = Slope(grade);
    let mut grid = grid_for(SoilParams::LOAM);
    let mut out = Vec::new();
    let mut wheel = Wheel::new(600.0, 0.0, 0.4);
    let dt = 1.0 / 60.0;
    let settle = 600;
    let mut rest = Vec3::ZERO;
    for step in 0..3600_u32 {
        grid.step(&PinnedLibm, &surface, dt, &[wheel.footprint()], &mut out)
            .unwrap();
        wheel.step_free(dt, &out[0]);
        // The brake: no spin.
        wheel.spin = 0.0;
        if step == settle {
            rest = wheel.position;
        }
        if step > settle {
            let drift = wheel.position - rest;
            assert!(
                drift.x.abs() < 1.0e-3 && drift.y.abs() < 1.0e-3,
                "step {step}: the braked wheel slid by {drift:?}"
            );
        }
    }
    assert!(
        wheel.position.x.abs() < 0.05,
        "the wheel slid {} m before it held",
        wheel.position.x
    );
}
