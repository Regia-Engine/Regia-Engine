// SPDX-License-Identifier: MPL-2.0
//! The lockstep walker on the capsule mover (`walker_mover::GeomMover`).
//! Original tests over the synthetic gallery (a walled box with a lid).
#![cfg(all(feature = "stage_b", feature = "fixtures"))]
// The shared `native_support` fixtures unwrap test data, as in every test file that includes them.
#![allow(clippy::unwrap_used)]

pub mod native_support;

use native_support::native_mesh;
use regia_detsim::site_physics::WorldPhysics;
use regia_detsim::walker::{self, WalkerInput, WalkerParams, WalkerState};
use regia_world_geom::compat::mesh::synthetic_gallery;
use regia_world_geom::walker_mover::GeomMover;

const DT: f32 = 1.0 / 60.0;

/// A walker crosses the gallery floor and stops at its wall, grounded; a jump under the lid stops
/// at the lid and lands again.
#[test]
fn the_walker_walks_jumps_and_stops_on_the_world_geometry() {
    let gallery = synthetic_gallery(10.0, 10.0, 0.0, 3.0, false);
    let geom = native_mesh(&gallery.triangles, 16.0);
    let state = geom.new_state();
    let mover = GeomMover::new(&geom, &state);
    let p = WalkerParams::DEFAULT;
    let rest = p.radius + p.half_height;
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let east = WalkerInput {
        move_x: 1.0,
        ..WalkerInput::default()
    };
    for tick in 0..240 {
        walker::step(&p, &WorldPhysics::EARTH, &mover, &mut s, &east, DT);
        assert!(s.grounded, "tick {tick}: walking on the floor");
        assert_eq!(s.pos[1], rest, "tick {tick}: the feet stay on the floor");
    }
    assert!(
        s.pos[0] > 9.0 && s.pos[0] < 10.0,
        "stopped at the east wall: x {}",
        s.pos[0]
    );
    assert!(s.vel[0] < 1.0, "the wall leaves the achieved speed: {}", s.vel[0]);

    // A jump: the head (2.4 m tall) meets the 3 m lid with the feet at 0.6 m.
    let mut s = WalkerState::standing(&p, [0.0, 0.0]);
    let jump = WalkerInput {
        jump_pressed: true,
        ..WalkerInput::default()
    };
    assert!(walker::step(&p, &WorldPhysics::EARTH, &mover, &mut s, &jump, DT).jumped);
    let mut top = s.pos[1];
    let mut hit = false;
    let mut landed = false;
    for _ in 0..200 {
        let r = walker::step(
            &p,
            &WorldPhysics::EARTH,
            &mover,
            &mut s,
            &WalkerInput::default(),
            DT,
        );
        hit |= r.ceiling_hit;
        if s.pos[1] > top {
            top = s.pos[1];
        }
        if r.landed {
            landed = true;
            break;
        }
    }
    assert!(hit, "the lid stops the jump");
    assert!(
        top <= 3.0 - p.half_height - p.radius + 1.0e-4,
        "the head stays under the lid: {top}"
    );
    assert!(landed && s.grounded && s.pos[1] == rest);
    assert!(
        s.landed_speed > 0.0 && s.landed_speed < 8.0,
        "landing {}",
        s.landed_speed
    );
    // A crouched walker under a lid too low to stand stays crouched.
    let low = synthetic_gallery(10.0, 10.0, 0.0, 2.0, false);
    let low_geom = native_mesh(&low.triangles, 16.0);
    let low_state = low_geom.new_state();
    let low_mover = GeomMover::new(&low_geom, &low_state);
    let crouched = WalkerState {
        crouched: true,
        ..WalkerState::standing(&p, [0.0, 0.0])
    };
    let mut s = crouched;
    walker::step(
        &p,
        &WorldPhysics::EARTH,
        &low_mover,
        &mut s,
        &WalkerInput::default(),
        DT,
    );
    assert!(s.crouched, "no headroom under a 2 m lid");
    let mut s = crouched;
    walker::step(
        &p,
        &WorldPhysics::EARTH,
        &mover,
        &mut s,
        &WalkerInput::default(),
        DT,
    );
    assert!(!s.crouched, "stands up under the 3 m lid");
}
