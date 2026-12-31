// SPDX-License-Identifier: MPL-2.0
//! A fluid load and step evaluation of the aerodynamic shell allocates nothing (ADR-17126).

mod aero_shell_support;

use aero_shell_support::{aircraft_parts, box_shell};
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::fluid::{
    BodyMassProps, FlatWaterSampler, FluidBodyState, FluidSample, sample_shell_points,
};
use regia_physics::aero::shell::{
    shell_fluid_loads, shell_loads_with_sampler, step_fluid_body, step_fluid_body_with_sampler,
};
use regia_physics::aero::{AeroEnvironment, Kinematics};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

#[test]
fn fluid_step_does_not_allocate() {
    let _exclusive = alloc_counter::exclusive();
    let shell = box_shell(&aircraft_parts());
    let motion = Kinematics {
        center_of_mass: Vec3::new(0.0, -0.25, 0.0),
        rotation: Quat::IDENTITY,
        linear_velocity: Vec3::new(0.5, -3.5, -12.0),
        angular_velocity: Vec3::new(0.1, -0.2, 0.15),
    };
    let env = AeroEnvironment::default();
    let gravity = Vec3::new(0.0, -9.81, 0.0);
    let water = FlatWaterSampler::fresh_water(0.0);
    let props = BodyMassProps::from_box(500.0, Vec3::ZERO, Vec3::new(1.0, 0.5, 3.0));
    let mut samples = [FluidSample::AIR; 256];
    let n = sample_shell_points(&shell, &motion, Vec3::ZERO, &water, &mut samples);

    let (loads_slice, c1) = alloc_counter::measure(|| {
        shell_fluid_loads(&shell, &motion, &env, Vec3::ZERO, gravity, &samples[..n])
    });
    assert!(loads_slice.force.length() > 0.0);
    assert_eq!(c1.allocs, 0, "shell_fluid_loads allocated {} bytes", c1.bytes);

    let (loads_sampler, c2) = alloc_counter::measure(|| {
        shell_loads_with_sampler(&shell, &motion, &env, Vec3::ZERO, gravity, &water)
    });
    assert_eq!(loads_slice, loads_sampler);
    assert_eq!(
        c2.allocs, 0,
        "shell_loads_with_sampler allocated {} bytes",
        c2.bytes
    );

    let mut state = FluidBodyState::in_air();
    let (step_out, c3) = alloc_counter::measure(|| {
        step_fluid_body(
            &shell,
            &motion,
            &props,
            &env,
            gravity,
            1.0 / 60.0,
            &samples[..n],
            (Vec3::ZERO, Vec3::ZERO),
            &mut state,
        )
    });
    assert!(step_out.loads.force.length() > 0.0);
    assert_eq!(c3.allocs, 0, "step_fluid_body allocated {} bytes", c3.bytes);

    let mut state2 = FluidBodyState::in_air();
    let (step_sampler, c4) = alloc_counter::measure(|| {
        step_fluid_body_with_sampler(
            &shell,
            &motion,
            &props,
            &env,
            gravity,
            1.0 / 60.0,
            &water,
            (Vec3::ZERO, Vec3::ZERO),
            &mut state2,
        )
    });
    assert_eq!(step_out, step_sampler);
    assert_eq!(
        c4.allocs, 0,
        "step_fluid_body_with_sampler allocated {} bytes",
        c4.bytes
    );
}
