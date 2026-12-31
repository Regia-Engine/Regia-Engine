// SPDX-License-Identifier: MPL-2.0
//! A load step of the aerodynamic shell allocates nothing.

mod aero_shell_support;

use aero_shell_support::{aircraft_parts, box_shell, moving};
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::AeroEnvironment;
use regia_physics::aero::shell::shell_loads;
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

#[test]
fn load_step_does_not_allocate() {
    let _exclusive = alloc_counter::exclusive();
    let shell = box_shell(&aircraft_parts());
    let motion = moving(
        Quat::IDENTITY,
        Vec3::new(1.0, -3.0, -50.0),
        Vec3::new(0.1, 0.2, 0.3),
    );
    let (loads, count) =
        alloc_counter::measure(|| shell_loads(&shell, &motion, &AeroEnvironment::default(), Vec3::ZERO));
    assert!(loads.force.length() > 0.0);
    assert_eq!(count.allocs, 0, "{} bytes", count.bytes);
}
