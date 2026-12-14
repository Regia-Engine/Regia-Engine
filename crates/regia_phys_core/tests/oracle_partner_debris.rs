// SPDX-License-Identifier: MPL-2.0
//! Differential oracle for `regia_phys_core::debris::replay`.
//!
//! Compares the parameterized tick-replayed debris functions (`debris_draws`, `tick_replay_at`) against a
//! verbatim test-only reference copy of the moved routines on seeded inputs (`tests/support/rng.rs`),
//! asserting bit-for-bit equality (`to_bits`) on every output field.
//!
//! No game-tuned literals appear here: restitution, rest speed, launch vectors, tumble rate and tick
//! rate are passed as parameters to both sides with neutral values chosen by this test suite.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::arena::EntityId;
use regia_phys_core::debris::replay::{
    BounceRule, DebrisParams, DebrisPiece, RestRule, debris_draws, tick_replay_at,
};
use regia_phys_core::linalg::Vec3;
use rng::Rng;

/// Verbatim test-only reference copy of the moved draw and trajectory routines, taking all tuned
/// constants as explicit parameters so both implementations run on identical chosen inputs.
#[expect(
    clippy::disallowed_methods,
    reason = "the reference copy keeps its std float max calls as written"
)]
mod reference {
    use regia_phys_core::arena::EntityId;
    use regia_phys_core::linalg::Vec3;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct RefPiece {
        pub position: Vec3,
        pub velocity: Vec3,
        pub tumble: f32,
        pub landed: Option<u32>,
    }

    impl RefPiece {
        pub fn is_present(&self, age: u32) -> bool {
            self.landed.is_none_or(|at| age <= at)
        }
    }

    #[derive(Clone, Copy, Debug)]
    pub struct RefConfig {
        pub throw: Vec3,
        pub spread: Vec3,
        pub tumble_rate: f32,
        pub restitution: f32,
        pub rest_speed: f32,
        pub tick_hz: u32,
    }

    pub fn ref_draws(id: EntityId, index: u32) -> [f32; 4] {
        let mut state = ((u64::from(id.index) << 32) | u64::from(id.generation))
            ^ u64::from(index)
                .wrapping_add(1)
                .wrapping_mul(0xD1B5_4A32_D192_ED03);
        core::array::from_fn(|_| {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            (z >> 40) as f32 / (1u32 << 24) as f32
        })
    }

    pub fn ref_at(
        id: EntityId,
        index: u32,
        from: Vec3,
        gravity: Vec3,
        age: u32,
        cfg: &RefConfig,
        floor: &dyn Fn(Vec3) -> Option<(f32, Vec3)>,
    ) -> RefPiece {
        let [a, b, c, start] = ref_draws(id, index);
        let draw = [a * 2.0 - 1.0, b * 2.0 - 1.0, c * 2.0 - 1.0];
        let mut velocity = Vec3::new(
            cfg.throw.x + cfg.spread.x * draw[0],
            cfg.throw.y + cfg.spread.y * draw[1],
            cfg.throw.z + cfg.spread.z * draw[2],
        );
        let dt = 1.0 / cfg.tick_hz as f32;
        let mut position = from;
        let mut landed = None;
        let step = |p: Vec3, v: Vec3, t: f32| Vec3::new(p.x + v.x * t, p.y + v.y * t, p.z + v.z * t);
        for tick in 0..age {
            velocity.x += gravity.x * dt;
            velocity.y += gravity.y * dt;
            velocity.z += gravity.z * dt;
            let end = step(position, velocity, dt);
            let crossing = match (floor(position), floor(end)) {
                (Some((h0, _)), Some((h1, n))) if velocity.y <= 0.0 && end.y <= h1 => {
                    let (above, under) = ((position.y - h0).max(0.0), h1 - end.y);
                    Some((above / (above + under).max(f32::MIN_POSITIVE), n))
                }
                _ => None,
            };
            let Some((share, n)) = crossing else {
                position = end;
                continue;
            };
            position = step(position, velocity, dt * share);
            let into = velocity.x * n.x + velocity.y * n.y + velocity.z * n.z;
            let k = cfg.restitution;
            velocity = Vec3::new(
                k * velocity.x - 2.0 * k * into * n.x,
                k * velocity.y - 2.0 * k * into * n.y,
                k * velocity.z - 2.0 * k * into * n.z,
            );
            position = step(position, velocity, dt * (1.0 - share));
            if velocity.y.abs() < cfg.rest_speed {
                landed = Some(tick + 1);
                break;
            }
        }
        let flown = landed.unwrap_or(age);
        let tumble = start * core::f32::consts::TAU + cfg.tumble_rate * flown as f32 * dt;
        RefPiece {
            position,
            velocity,
            tumble,
            landed,
        }
    }
}

/// Fixture parameter set exercising the moved code's bounce and rest rules with neutral test values.
fn partner_fixture() -> DebrisParams {
    DebrisParams {
        throw: Vec3::new(0.0, 7.0, 0.0),
        spread: Vec3::new(5.0, 2.5, 5.0),
        tumble_rate: 5.2,
        restitution: 0.36,
        rest_speed: 0.32,
        gravity: Vec3::new(0.0, -9.8, 0.0),
        tick_hz: 30,
        bounce_rule: BounceRule::Uniform,
        rest_rule: RestRule::VerticalSpeed,
        ..legacy_params()
    }
}

fn to_ref_config(p: &DebrisParams) -> reference::RefConfig {
    reference::RefConfig {
        throw: p.throw,
        spread: p.spread,
        tumble_rate: p.tumble_rate,
        restitution: p.restitution,
        rest_speed: p.rest_speed,
        tick_hz: p.tick_hz,
    }
}

fn assert_bits_eq(got: DebrisPiece, want: reference::RefPiece, age: u32, case: usize) {
    assert_eq!(
        got.position.x.to_bits(),
        want.position.x.to_bits(),
        "case {case}: position.x differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.position.y.to_bits(),
        want.position.y.to_bits(),
        "case {case}: position.y differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.position.z.to_bits(),
        want.position.z.to_bits(),
        "case {case}: position.z differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.velocity.x.to_bits(),
        want.velocity.x.to_bits(),
        "case {case}: velocity.x differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.velocity.y.to_bits(),
        want.velocity.y.to_bits(),
        "case {case}: velocity.y differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.velocity.z.to_bits(),
        want.velocity.z.to_bits(),
        "case {case}: velocity.z differs ({got:?} vs {want:?})"
    );
    assert_eq!(
        got.tumble.to_bits(),
        want.tumble.to_bits(),
        "case {case}: tumble differs ({got:?} vs {want:?})"
    );
    assert_eq!(got.landed, want.landed, "case {case}: landed differs");
    assert_eq!(
        got.is_present(age),
        want.is_present(age),
        "case {case}: is_present differs"
    );
}

fn range_f32(rng: &mut Rng, lo: f32, hi: f32) -> f32 {
    lo + rng.f32() * (hi - lo)
}

#[test]
fn debris_draws_matches_oracle_12k() {
    let mut rng = Rng::new(0xD3B2_1501_0001);
    for case in 0..12_000usize {
        let id = EntityId {
            index: rng.next_u32(),
            generation: rng.next_u32(),
        };
        let index = rng.next_u32();
        let got = debris_draws(id, index);
        let want = reference::ref_draws(id, index);
        for k in 0..4 {
            assert_eq!(
                got[k].to_bits(),
                want[k].to_bits(),
                "case {case} lane {k}: draw mismatch"
            );
        }
    }
}

#[test]
fn tick_replay_at_flat_ground_matches_oracle_10k() {
    let mut rng = Rng::new(0xD3B2_1502_0002);
    let tick_rates = [20u32, 30, 60, 120];
    for case in 0..10_500usize {
        let id = EntityId {
            index: rng.range(0u32..50_000),
            generation: rng.range(0u32..1000),
        };
        let index = rng.range(0u32..32);
        let floor_y = range_f32(&mut rng, -50.0, 50.0);
        // Include starts at or slightly below the floor to cover immediate-bounce clamping.
        let start_offset = if case.is_multiple_of(17) {
            range_f32(&mut rng, -0.5, 0.0)
        } else {
            range_f32(&mut rng, 0.0, 12.0)
        };
        let from = Vec3::new(
            range_f32(&mut rng, -200.0, 200.0),
            floor_y + start_offset,
            range_f32(&mut rng, -200.0, 200.0),
        );
        let tick_hz = tick_rates[rng.range(0usize..tick_rates.len())];
        let params = DebrisParams {
            throw: Vec3::new(
                range_f32(&mut rng, -4.0, 4.0),
                range_f32(&mut rng, -2.0, 12.0),
                range_f32(&mut rng, -4.0, 4.0),
            ),
            spread: Vec3::new(
                range_f32(&mut rng, 0.0, 10.0),
                range_f32(&mut rng, 0.0, 6.0),
                range_f32(&mut rng, 0.0, 10.0),
            ),
            tumble_rate: range_f32(&mut rng, -10.0, 10.0),
            restitution: range_f32(&mut rng, 0.05, 0.85),
            rest_speed: range_f32(&mut rng, 0.05, 1.5),
            gravity: Vec3::new(
                range_f32(&mut rng, -1.0, 1.0),
                range_f32(&mut rng, -20.0, -2.0),
                range_f32(&mut rng, -1.0, 1.0),
            ),
            tick_hz,
            bounce_rule: BounceRule::Uniform,
            rest_rule: RestRule::VerticalSpeed,
            ..legacy_params()
        };
        let age = rng.range(0u32..180);
        let floor = move |_: Vec3| Some((floor_y, Vec3::Y));
        let got = tick_replay_at(id, index, from, age, &params, &floor).expect("valid fixture");
        let want = reference::ref_at(
            id,
            index,
            from,
            params.gravity,
            age,
            &to_ref_config(&params),
            &floor,
        );
        assert_bits_eq(got, want, age, case);
    }
}

#[test]
fn tick_replay_at_sloped_ground_and_holes_matches_oracle_10k() {
    let mut rng = Rng::new(0xD3B2_1503_0003);
    for case in 0..10_500usize {
        let id = EntityId {
            index: rng.range(0u32..100_000),
            generation: rng.range(0u32..500),
        };
        let index = rng.range(0u32..24);
        let sx = range_f32(&mut rng, -1.2, 1.2);
        let sz = range_f32(&mut rng, -1.2, 1.2);
        let base_h = range_f32(&mut rng, -20.0, 20.0);
        let normal = Vec3::new(-sx, 1.0, -sz).normalize();
        let hole_x = if case.is_multiple_of(9) {
            range_f32(&mut rng, -5.0, 15.0)
        } else {
            f32::INFINITY
        };
        let floor = move |p: Vec3| {
            if p.x > hole_x {
                None
            } else {
                Some((base_h + sx * p.x + sz * p.z, normal))
            }
        };
        let x0 = range_f32(&mut rng, -10.0, 10.0);
        let z0 = range_f32(&mut rng, -10.0, 10.0);
        let y0 = base_h + sx * x0 + sz * z0 + range_f32(&mut rng, 0.1, 8.0);
        let from = Vec3::new(x0, y0, z0);
        let params = if case.is_multiple_of(2) {
            partner_fixture()
        } else {
            DebrisParams {
                restitution: range_f32(&mut rng, 0.1, 0.8),
                rest_speed: range_f32(&mut rng, 0.08, 1.2),
                tick_hz: if case.is_multiple_of(3) { 30 } else { 60 },
                ..legacy_params()
            }
        };
        let age = rng.range(0u32..160);
        let got = tick_replay_at(id, index, from, age, &params, &floor).expect("valid fixture");
        let want = reference::ref_at(
            id,
            index,
            from,
            params.gravity,
            age,
            &to_ref_config(&params),
            &floor,
        );
        assert_bits_eq(got, want, age, case);
    }
}

fn legacy_params() -> DebrisParams {
    DebrisParams {
        collision: regia_phys_core::debris::replay::ReplayCollision::LegacyEndpoints,
        ..DebrisParams::default()
    }
}
