// SPDX-License-Identifier: MPL-2.0
//! KI-GP-015 (ADR-10140): the squad's `AiFormation::column` follows the crowd. A follower that the
//! crowd puts in its column fallback at a doorway sets the squad flag; the flag clears once every
//! member has re-formed. Fixed crowd steps, no wall clock.

use regia_ai::formation::sync_formation_column;
use regia_ai::{AiFormation, CrowdSteered, FormationSlot};
use regia_core::math::Vec3;
use regia_ecs::ecs::system::RunSystemOnce;
use regia_ecs::ecs::world::World;
use regia_nav::{
    CrowdAgentId, CrowdAgentParams, CrowdGroup, NavAgentParams, NavCrowd, NavCrowdConfig, NavMesh,
    NavMeshBuildParams, NavMeshBuilder, formation_heading, formation_offset_world,
};

fn params(radius: f32, speed: f32, accel: f32) -> CrowdAgentParams {
    let mut params = CrowdAgentParams::new(radius, 1.6, speed, accel);
    params.avoidance = false;
    params.separation = false;
    params.anticipate_turns = false;
    params
}

fn quad(x0: f32, x1: f32, z0: f32, z1: f32, out: &mut Vec<[Vec3; 3]>) {
    let a = Vec3::new(x0, 0.0, z0);
    let b = Vec3::new(x1, 0.0, z0);
    let c = Vec3::new(x1, 0.0, z1);
    let d = Vec3::new(x0, 0.0, z1);
    out.push([a, b, c]);
    out.push([a, c, d]);
}

/// Two rooms joined by a 1 m doorway from x = 0 to x = 6 (the crowd_groups scene).
fn door_mesh() -> NavMesh {
    let mut tris = Vec::new();
    quad(-16.0, 0.0, -12.0, 12.0, &mut tris);
    quad(0.0, 6.0, -0.5, 0.5, &mut tris);
    quad(6.0, 80.0, -12.0, 12.0, &mut tris);
    let build = NavMeshBuildParams {
        cell_size: 0.1,
        cell_height: 0.1,
        border_size: 0.0,
        agent: NavAgentParams {
            radius: 0.05,
            height: 1.6,
            max_climb: 0.4,
            max_slope: 45f32.to_radians(),
        },
    };
    NavMeshBuilder::new(build).build(&tris).expect("door mesh")
}

fn squad_column(world: &mut World, squad: regia_ecs::ecs::entity::Entity) -> bool {
    world.run_system_once(sync_formation_column).expect("runs");
    world.get::<AiFormation>(squad).expect("formation").column
}

#[test]
fn formation_column_flag_follows_crowd() {
    let mesh = door_mesh();
    let mut crowd = NavCrowd::new(NavCrowdConfig::default()).expect("config");
    let start = Vec3::new(-8.0, 0.0, 0.0);
    let goal = Vec3::new(70.0, 0.0, 0.0);
    let leader = crowd
        .add_agent(&mesh, start, params(0.2, 2.5, 12.0))
        .expect("leader");
    crowd.set_target(&mesh, leader, goal).expect("target");
    let heading = formation_heading(Vec3::ZERO, start, Some(goal));
    let mut followers: Vec<CrowdAgentId> = Vec::new();
    for offset in [Vec3::new(-2.0, 0.0, 2.0), Vec3::new(2.0, 0.0, 2.0)] {
        let at = formation_offset_world(start, heading, offset);
        let id = crowd
            .add_agent(&mesh, at, params(0.2, 6.0, 24.0))
            .expect("follower");
        crowd
            .set_agent_group(id, CrowdGroup { leader, offset })
            .expect("group");
        followers.push(id);
    }

    let mut world = World::new();
    let slots = followers
        .iter()
        .enumerate()
        .map(|(index, id)| FormationSlot {
            index: index as u32,
            position: Vec3::ZERO,
            member: world.spawn(CrowdSteered(*id)).id(),
        })
        .collect();
    let squad = world
        .spawn(AiFormation {
            slots,
            ..AiFormation::default()
        })
        .id();
    world.insert_resource(crowd);
    assert!(
        !squad_column(&mut world, squad),
        "nobody is in a column at the start"
    );

    // Walk the crowd until a follower columns through the doorway.
    let mut columned = false;
    for _ in 0..900 {
        world.resource_mut::<NavCrowd>().step(&mesh);
        let crowd = world.resource::<NavCrowd>();
        if followers
            .iter()
            .any(|id| crowd.agent_column(*id).expect("column"))
        {
            columned = true;
            break;
        }
    }
    assert!(columned, "the doorway never put a follower in a column");
    assert!(
        squad_column(&mut world, squad),
        "the squad flag follows a follower in the crowd's column"
    );

    // Keep walking until every follower has re-formed; the squad flag clears with them.
    let mut reformed = false;
    for _ in 0..1200 {
        world.resource_mut::<NavCrowd>().step(&mesh);
        let crowd = world.resource::<NavCrowd>();
        if followers
            .iter()
            .all(|id| !crowd.agent_column(*id).expect("column"))
        {
            reformed = true;
            break;
        }
    }
    assert!(reformed, "the followers never left the column");
    assert!(
        !squad_column(&mut world, squad),
        "the squad flag clears after the door"
    );
}

/// KI-GP-015 (ADR-10140): above 64 rows `assign_slots` is greedy and can miss the minimum total
/// distance; `assign_slots_with_limit` with a higher bound finds it. 33 copies of a greedy trap
/// (members at x = 0 and 3, slots at x = 2 and 5, 100 m apart in z): greedy takes the 1 m pair first
/// and pays 6 m a trap, the minimum is 4 m a trap.
#[test]
fn assign_above_64_is_min_cost_with_a_raised_limit() {
    use regia_ai::{
        AssignMember, AssignSlot, SlotAssignment, assign_slots, assign_slots_with_limit,
        horizontal_distance_um,
    };
    let mut members = Vec::new();
    let mut slots = Vec::new();
    for k in 0..33u32 {
        let z = 100.0 * k as f32;
        for (i, x) in [0.0f32, 3.0].into_iter().enumerate() {
            members.push(AssignMember {
                id: u64::from(k * 2) + i as u64,
                position: Vec3::new(x, 0.0, z),
                role: None,
            });
        }
        for (i, x) in [2.0f32, 5.0].into_iter().enumerate() {
            slots.push(AssignSlot {
                index: k * 2 + i as u32,
                fill: 0,
                position: Vec3::new(x, 0.0, z),
                role: None,
            });
        }
    }
    assert_eq!(members.len(), 66, "above FORMATION_HUNGARIAN_MAX");
    let total = |assigned: &[SlotAssignment]| -> i64 {
        assert_eq!(assigned.len(), 66, "everyone placed");
        assigned
            .iter()
            .map(|a| {
                let m = members.iter().find(|m| m.id == a.member).expect("member");
                let s = slots.iter().find(|s| s.index == a.slot).expect("slot");
                horizontal_distance_um(m.position, s.position)
            })
            .sum()
    };
    let greedy = total(&assign_slots(&members, &slots));
    let best = total(&assign_slots_with_limit(&members, &slots, 128));
    assert_eq!(best, 33 * 4_000_000, "the minimum total distance, in micrometres");
    assert_eq!(
        greedy,
        33 * 6_000_000,
        "the default stays greedy above 64 (unchanged)"
    );
    // Below the default bound the two calls are the same call.
    assert_eq!(
        assign_slots(&members[..8], &slots[..8]),
        assign_slots_with_limit(&members[..8], &slots[..8], regia_ai::FORMATION_HUNGARIAN_MAX)
    );
}
