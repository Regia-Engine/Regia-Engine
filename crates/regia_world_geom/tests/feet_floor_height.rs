// SPDX-License-Identifier: MPL-2.0
//! `resolve_feet_on_floor` asks its [`FloorQuery`] at the feet height, the same height
//! `resolve_feet` uses for its step and drop limits, so routing through the generic helper keeps
//! every reachable support a direct `resolve_feet` call finds.

use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use regia_phys_core::geom::tris::{LayeredGroundParams, StaticTriSet};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};
use regia_phys_core::query::layered::LayeredGround;
use regia_world_geom::compat::onfoot::{
    Blocker, OnFootFloorQuery, OnFootParams, OnFootSolids, PilotGrid, PilotSolids, resolve_feet,
    resolve_feet_on_floor,
};

const PARAMS: OnFootParams = OnFootParams {
    capsule_radius_m: 0.35,
    height_m: 1.8,
    door_width_m: 1.2,
    building_radius_m: 6.0,
};

/// Two fixed boxes over the origin with tops at 0.5 m (one step up) and 1.0 m (out of reach).
struct TwoSupports(PilotSolids);

impl OnFootSolids for TwoSupports {
    fn pilot_solids(&self) -> &PilotSolids {
        &self.0
    }
    fn for_each_building(&self, _f: &mut dyn FnMut(&str, [f32; 3], f32)) {}
    fn for_each_loose_blocker(&self, _f: &mut dyn FnMut(Blocker)) {}
    fn for_each_fixed_blocker(&self, f: &mut dyn FnMut(Blocker)) {
        for top in [0.5, 1.0] {
            f(Blocker {
                min: [-1.0, -1.0, -1.0],
                max: [1.0, top, 1.0],
                force_block: false,
            });
        }
    }
    fn rock_push_out(&self, x: f32, z: f32, _feet_y: f32, _radius: f32) -> [f32; 2] {
        [x, z]
    }
}

fn bits(p: [f32; 3]) -> [u32; 3] {
    p.map(f32::to_bits)
}

#[test]
fn onfoot_query_keeps_the_reachable_step_when_routed() {
    let solids = TwoSupports(PilotSolids::default());
    let floor = OnFootFloorQuery::with_base(&solids, None, &PARAMS, 0.0);
    let grid = PilotGrid::default();
    let feet = [0.0, 0.0, 0.0];
    let direct = resolve_feet(
        &PARAMS,
        feet,
        [0.0, 0.0],
        |x, z| floor.floor_under([x, z], feet[1]).map_or(feet[1], |s| s.y),
        &grid,
        &[],
        true,
    );
    let routed = resolve_feet_on_floor(
        &PARAMS,
        feet,
        [0.0, 0.0],
        (&floor, GroundRule::Layered),
        &grid,
        &[],
        true,
    );
    assert_eq!(bits(direct), bits([0.0, 0.5, 0.0]));
    assert_eq!(bits(routed), bits(direct));
}

fn quad(y: f32, x0: f32, x1: f32, z0: f32, z1: f32) -> [[[f32; 3]; 3]; 2] {
    [
        [[x0, y, z0], [x1, y, z1], [x1, y, z0]],
        [[x0, y, z0], [x0, y, z1], [x1, y, z1]],
    ]
}

#[test]
fn layered_column_transition_under_a_bridge_matches_direct_resolution() {
    let frame = GridFrame {
        origin: [0.0, 0.0],
        spacing: 1.0,
        height_scale: Scale::IDENTITY,
        ..GridFrame::default()
    };
    let terrain = HeightGrid::new(frame, HeightInterp::Bilinear, 16, 16, vec![0.0; 256]).expect("flat grid");
    // A low deck one step above the terrain, and a bridge deck over it that is out of step reach
    // from the terrain but within the reach band a waist-height query would open.
    let mut tris = Vec::new();
    tris.extend(quad(0.3, 2.5, 6.0, 3.0, 7.0));
    tris.extend(quad(1.2, 2.5, 6.0, 3.0, 7.0));
    let params = LayeredGroundParams::default();
    let surfaces = StaticTriSet::build(&tris, &[], &[], params).expect("decks");
    let ground = LayeredGround::new(&terrain, Some(&surfaces), params);
    let grid = PilotGrid::default();

    let mut feet = [1.5, 0.0, 5.0];
    let mut path = Vec::new();
    for _ in 0..8 {
        let prev = feet;
        let direct = resolve_feet(
            &PARAMS,
            prev,
            [0.5, 0.0],
            |x, z| ground.floor_under([x, z], prev[1]).map_or(prev[1], |s| s.y),
            &grid,
            &[],
            true,
        );
        let routed = resolve_feet_on_floor(
            &PARAMS,
            prev,
            [0.5, 0.0],
            (&ground, GroundRule::Layered),
            &grid,
            &[],
            true,
        );
        assert_eq!(bits(routed), bits(direct), "step from {prev:?}");
        feet = routed;
        path.push(feet[1]);
    }
    // Terrain, then onto the low deck under the bridge, then off its far edge.
    assert_eq!(path[0].to_bits(), 0.0f32.to_bits());
    assert!(
        path.iter().any(|y| y.to_bits() == 0.3f32.to_bits()),
        "never reached the low deck: {path:?}"
    );
    assert!(
        path.iter().all(|y| y.to_bits() != 1.2f32.to_bits()),
        "snapped onto the bridge: {path:?}"
    );
}
