// SPDX-License-Identifier: MPL-2.0
//! Formation followers on a crowd (ADR-8358). Fixed steps, no wall clock.

use regia_core::math::Vec3;
use regia_nav::{
    CrowdAgentParams, CrowdGroup, NavAgentParams, NavCrowd, NavCrowdConfig, NavMesh, NavMeshBuildParams,
    NavMeshBuilder, formation_heading, formation_offset_world,
};

fn params(radius: f32, speed: f32, accel: f32) -> CrowdAgentParams {
    let mut params = CrowdAgentParams::new(radius, 1.6, speed, accel);
    params.avoidance = false;
    params.separation = false;
    params.anticipate_turns = false;
    params
}

fn flat_mesh(half: f32) -> NavMesh {
    let tris = vec![
        [
            Vec3::new(-half, 0.0, -half),
            Vec3::new(half, 0.0, -half),
            Vec3::new(half, 0.0, half),
        ],
        [
            Vec3::new(-half, 0.0, -half),
            Vec3::new(half, 0.0, half),
            Vec3::new(-half, 0.0, half),
        ],
    ];
    let build = NavMeshBuildParams {
        cell_size: 0.5,
        cell_height: 0.2,
        border_size: 0.5,
        agent: NavAgentParams {
            radius: 0.05,
            height: 1.6,
            max_climb: 0.4,
            max_slope: 45f32.to_radians(),
        },
    };
    NavMeshBuilder::new(build).build(&tris).expect("flat mesh")
}

fn quad(x0: f32, x1: f32, z0: f32, z1: f32, out: &mut Vec<[Vec3; 3]>) {
    let a = Vec3::new(x0, 0.0, z0);
    let b = Vec3::new(x1, 0.0, z0);
    let c = Vec3::new(x1, 0.0, z1);
    let d = Vec3::new(x0, 0.0, z1);
    out.push([a, b, c]);
    out.push([a, c, d]);
}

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

fn on_mesh(mesh: &NavMesh, point: Vec3) -> bool {
    mesh.polys.iter().any(|poly| {
        (poly.height() - point.y).abs() < 1.5 && poly.distance_sq_xz(point.x, point.z) <= 0.05 * 0.05
    })
}

fn crowd() -> NavCrowd {
    NavCrowd::new(NavCrowdConfig::default()).expect("config")
}

fn xz(a: Vec3, b: Vec3) -> f32 {
    let dx = a.x - b.x;
    let dz = a.z - b.z;
    (dx * dx + dz * dz).sqrt()
}

/// Three followers stay on a 4 m line behind a leader for 600 steps on open ground.
#[test]
fn a_group_keeps_its_shape_on_open_ground() {
    let mesh = flat_mesh(60.0);
    let mut crowd = crowd();
    let leader = crowd
        .add_agent(&mesh, Vec3::ZERO, params(0.25, 3.0, 8.0))
        .expect("leader");
    crowd
        .set_target(&mesh, leader, Vec3::new(50.0, 0.0, 0.0))
        .expect("target");
    let offsets = [
        Vec3::new(-2.0, 0.0, 2.0),
        Vec3::new(0.0, 0.0, 2.0),
        Vec3::new(2.0, 0.0, 2.0),
    ];
    let heading = formation_heading(Vec3::ZERO, Vec3::ZERO, Some(Vec3::new(50.0, 0.0, 0.0)));
    let mut followers = Vec::new();
    for offset in offsets {
        let at = formation_offset_world(Vec3::ZERO, heading, offset);
        let id = crowd
            .add_agent(&mesh, at, params(0.25, 6.0, 20.0))
            .expect("follower");
        crowd
            .set_agent_group(id, CrowdGroup { leader, offset })
            .expect("group");
        followers.push((id, offset));
    }
    crowd
        .set_agent_group(
            leader,
            CrowdGroup {
                leader,
                offset: Vec3::ZERO,
            },
        )
        .expect("leader group");
    let mut worst = 0.0f32;
    for _ in 0..600 {
        crowd.step(&mesh);
        let lead = crowd.agent(leader).expect("leader");
        let face = formation_heading(lead.velocity(), lead.position(), lead.corners().first().copied());
        for (id, offset) in &followers {
            let agent = crowd.agent(*id).expect("follower");
            assert!(
                on_mesh(&mesh, agent.position()),
                "left the mesh at {:?}",
                agent.position()
            );
            assert!(!agent.column(), "open ground forced a column");
            let wanted = formation_offset_world(lead.position(), face, *offset);
            worst = worst.max(xz(agent.position(), wanted));
        }
    }
    assert!(worst < 0.75, "max slot error {worst} m over 600 steps");
}

/// A shape wider than a doorway columns through it, stays on the mesh, and re-forms after.
#[test]
fn a_group_columns_through_a_door_and_reforms() {
    let mesh = door_mesh();
    assert!(
        on_mesh(&mesh, Vec3::new(3.0, 0.0, 0.0)),
        "the doorway should be walkable"
    );
    assert!(
        !on_mesh(&mesh, Vec3::new(3.0, 0.0, 3.0)),
        "beside the doorway should be off the mesh"
    );
    let mut crowd = crowd();
    let leader = crowd
        .add_agent(&mesh, Vec3::new(-8.0, 0.0, 0.0), params(0.2, 2.5, 12.0))
        .expect("leader");
    crowd
        .set_target(&mesh, leader, Vec3::new(70.0, 0.0, 0.0))
        .expect("target");
    let offsets = [Vec3::new(-2.0, 0.0, 2.0), Vec3::new(2.0, 0.0, 2.0)];
    let heading = formation_heading(
        Vec3::ZERO,
        Vec3::new(-8.0, 0.0, 0.0),
        Some(Vec3::new(70.0, 0.0, 0.0)),
    );
    let mut followers = Vec::new();
    for offset in offsets {
        let at = formation_offset_world(Vec3::new(-8.0, 0.0, 0.0), heading, offset);
        assert!(on_mesh(&mesh, at), "start slot off the pad: {at:?}");
        let id = crowd
            .add_agent(&mesh, at, params(0.2, 6.0, 24.0))
            .expect("follower");
        crowd
            .set_agent_group(id, CrowdGroup { leader, offset })
            .expect("group");
        followers.push((id, offset));
    }
    let mut saw_column = false;
    let mut exit_step = None;
    for step in 0..900 {
        crowd.step(&mesh);
        let lead = crowd.agent(leader).expect("leader");
        assert!(on_mesh(&mesh, lead.position()), "leader left the mesh");
        for (id, _) in &followers {
            let agent = crowd.agent(*id).expect("follower");
            assert!(
                on_mesh(&mesh, agent.position()),
                "follower left the mesh at {:?}",
                agent.position()
            );
        }
        let x = lead.position().x;
        if (0.5..5.5).contains(&x)
            && followers
                .iter()
                .any(|(id, _)| crowd.agent_column(*id).expect("column"))
        {
            saw_column = true;
        }
        if exit_step.is_none() && x > 8.0 {
            exit_step = Some(step);
            break;
        }
    }
    assert!(saw_column, "the doorway never put a follower in a column");
    let exit_step = exit_step.expect("the leader did not clear the doorway");
    let mut worst = f32::MAX;
    let mut best = f32::MAX;
    let mut best_step = 0usize;
    for step in 0..480 {
        crowd.step(&mesh);
        let lead = crowd.agent(leader).expect("leader");
        let face = formation_heading(lead.velocity(), lead.position(), lead.corners().first().copied());
        let mut step_worst = 0.0f32;
        for (id, offset) in &followers {
            let agent = crowd.agent(*id).expect("follower");
            assert!(
                on_mesh(&mesh, agent.position()),
                "follower left the mesh after the door"
            );
            let wanted = formation_offset_world(lead.position(), face, *offset);
            step_worst = step_worst.max(xz(agent.position(), wanted));
        }
        if step_worst < best {
            best = step_worst;
            best_step = step;
        }
        worst = step_worst;
    }
    let lead = crowd.agent(leader).expect("leader");
    let columns: Vec<bool> = followers
        .iter()
        .map(|(id, _)| crowd.agent_column(*id).expect("column"))
        .collect();
    assert!(
        worst < 1.0,
        "shape error {worst} m (best {best} at +{best_step}), exit step {exit_step}, lead {:?} state {:?} vel {:?} columns {columns:?}",
        lead.position(),
        lead.state(),
        lead.velocity(),
    );
}

/// Runs a leader and one follower of the same top speed, the follower 6 m behind its slot, for
/// 900 fixed steps with the given leader slack. Answers the follower's final distance to its slot
/// and the leader's highest horizontal speed.
fn equal_speed_gap(slack: Option<f32>) -> (f32, f32) {
    let mesh = flat_mesh(60.0);
    let mut crowd = crowd();
    let leader = crowd
        .add_agent(&mesh, Vec3::ZERO, params(0.25, 3.0, 8.0))
        .expect("leader");
    crowd
        .set_target(&mesh, leader, Vec3::new(50.0, 0.0, 0.0))
        .expect("target");
    let offset = Vec3::new(0.0, 0.0, 2.0);
    let heading = formation_heading(Vec3::ZERO, Vec3::ZERO, Some(Vec3::new(50.0, 0.0, 0.0)));
    let slot = formation_offset_world(Vec3::ZERO, heading, offset);
    let follower = crowd
        .add_agent(&mesh, slot - heading * 6.0, params(0.25, 3.0, 8.0))
        .expect("follower");
    crowd
        .set_agent_group(follower, CrowdGroup { leader, offset })
        .expect("group");
    crowd.set_formation_leader_slack(leader, slack).expect("slack");
    let mut top = 0.0f32;
    for _ in 0..900 {
        crowd.step(&mesh);
        let v = crowd.agent(leader).expect("leader").velocity();
        top = top.max(Vec3::new(v.x, 0.0, v.z).length());
    }
    let lead = crowd.agent(leader).expect("leader");
    let face = formation_heading(lead.velocity(), lead.position(), lead.corners().first().copied());
    let slot = formation_offset_world(lead.position(), face, offset);
    let gap = xz(crowd.agent(follower).expect("follower").position(), slot);
    (gap, top)
}

/// KI-GP-015b: a follower as fast as its leader never closes a gap; with a leader slack of 0.2 the
/// leader walks at most 80 % of the follower's top speed and the follower reaches its slot.
#[test]
fn a_leader_slack_lets_an_equal_speed_follower_close_its_gap() {
    let (gap_off, top_off) = equal_speed_gap(None);
    assert!(
        gap_off > 4.0,
        "without slack the gap must stay open, got {gap_off} m"
    );
    assert!(
        top_off > 2.9,
        "without slack the leader walks at its top speed, got {top_off}"
    );
    let (gap_on, top_on) = equal_speed_gap(Some(0.2));
    assert!(
        top_on <= 2.4 + 1e-3,
        "the leader must stay at or under 2.4 m/s, got {top_on}"
    );
    assert!(
        gap_on < 0.5,
        "with slack the follower must reach its slot, got {gap_on} m"
    );
}

/// The slack setter refuses values outside 0..1, non-finite values and unknown agents, and reads back.
#[test]
fn leader_slack_rejects_bad_values_and_reads_back() {
    let mesh = flat_mesh(10.0);
    let mut crowd = crowd();
    let leader = crowd
        .add_agent(&mesh, Vec3::ZERO, params(0.25, 3.0, 8.0))
        .expect("leader");
    assert_eq!(crowd.formation_leader_slack(leader).expect("read"), None);
    for bad in [-0.1, 1.0, f32::NAN, f32::INFINITY] {
        assert!(
            crowd.set_formation_leader_slack(leader, Some(bad)).is_err(),
            "{bad} must be refused"
        );
    }
    crowd.set_formation_leader_slack(leader, Some(0.25)).expect("set");
    assert_eq!(crowd.formation_leader_slack(leader).expect("read"), Some(0.25));
    crowd.remove_agent(leader).expect("remove");
    assert!(
        crowd.set_formation_leader_slack(leader, None).is_err(),
        "unknown agent"
    );
    assert!(crowd.formation_leader_slack(leader).is_err(), "unknown agent");
}

#[test]
fn leader_slack_tracks_the_slowest_current_follower_and_can_be_disabled() {
    let mesh = flat_mesh(100.0);
    let mut crowd = crowd();
    let leader = crowd
        .add_agent(&mesh, Vec3::ZERO, params(0.25, 3.0, 100.0))
        .expect("leader");
    crowd
        .set_target(&mesh, leader, Vec3::new(90.0, 0.0, 0.0))
        .expect("target");
    crowd
        .set_formation_leader_slack(leader, Some(0.2))
        .expect("slack");
    let speed_after_steps = |crowd: &mut NavCrowd| {
        for _ in 0..30 {
            crowd.step(&mesh);
        }
        let v = crowd.agent(leader).expect("leader").velocity();
        Vec3::new(v.x, 0.0, v.z).length()
    };
    let assert_speed = |actual: f32, expected: f32| {
        assert!(
            (actual - expected).abs() < 1e-3,
            "expected {expected}, got {actual}"
        );
    };
    assert_speed(speed_after_steps(&mut crowd), 3.0);
    let fast = crowd
        .add_agent(&mesh, Vec3::new(-10.0, 0.0, 0.0), params(0.25, 5.0, 100.0))
        .expect("fast follower");
    crowd
        .set_agent_group(
            fast,
            CrowdGroup {
                leader,
                offset: Vec3::new(0.0, 0.0, 2.0),
            },
        )
        .expect("fast group");
    assert_speed(speed_after_steps(&mut crowd), 3.0);
    let slow = crowd
        .add_agent(&mesh, Vec3::new(-20.0, 0.0, 0.0), params(0.25, 2.0, 100.0))
        .expect("slow follower");
    crowd
        .set_agent_group(
            slow,
            CrowdGroup {
                leader,
                offset: Vec3::new(0.0, 0.0, 4.0),
            },
        )
        .expect("slow group");
    assert_speed(speed_after_steps(&mut crowd), 1.6);
    crowd.set_formation_leader_slack(leader, None).expect("disable");
    assert_speed(speed_after_steps(&mut crowd), 3.0);
    crowd
        .set_formation_leader_slack(leader, Some(0.2))
        .expect("enable");
    assert_speed(speed_after_steps(&mut crowd), 1.6);
    crowd.remove_agent(slow).expect("remove slow follower");
    assert_speed(speed_after_steps(&mut crowd), 3.0);
}
