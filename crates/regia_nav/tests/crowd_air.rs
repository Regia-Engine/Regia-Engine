// SPDX-License-Identifier: MPL-2.0
//! Air control and in-flight collisions (ADR-11424, `docs/specs/92-navmesh-offmesh.md` § 3.8): a
//! lateral input changes a flight's horizontal velocity and moves its landing, a wall face or a
//! standing agent stops the body, which then falls, and two runs give the same digests. Fixed
//! steps and deterministic inputs only; nothing reads the clock.

use regia_core::math::Vec3;
use regia_nav::{
    CrowdAgentId, CrowdAgentParams, NavAirControl, NavCrowd, NavCrowdConfig, NavFlight, NavFlightHit,
    NavLinkArcConfig, NavLinkKind, NavLinkPhase, NavMesh, NavMeshBuildParams, NavMeshBuilder, OffMeshLink,
};

fn rect(x0: f32, z0: f32, x1: f32, z1: f32, y: f32) -> [[Vec3; 3]; 2] {
    [
        [Vec3::new(x0, y, z0), Vec3::new(x1, y, z0), Vec3::new(x1, y, z1)],
        [Vec3::new(x0, y, z0), Vec3::new(x1, y, z1), Vec3::new(x0, y, z1)],
    ]
}

/// A floor at `x ∈ [-6, -1]` (height 0), a floor at `x ∈ [1, 6]` (height 0), and, with `walled`,
/// a pit floor 3 m down between them and a 2 m block over `x ∈ [-0.5, 6]`, `z ∈ [1.5, 4]` beside
/// the flight line. No erosion, so the edges are where the triangles end (give or take a cell,
/// which no assertion depends on).
fn mesh(walled: bool, link: OffMeshLink) -> NavMesh {
    let mut tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, -1.0, 4.0, 0.0).into();
    if walled {
        tris.extend(rect(1.0, -4.0, 6.0, 1.5, 0.0));
        tris.extend(rect(-1.0, -4.0, -0.5, 4.0, -3.0));
        tris.extend(rect(-0.5, -4.0, 1.0, 1.5, -3.0));
        tris.extend(rect(-0.5, 1.5, 6.0, 4.0, 2.0));
    } else {
        tris.extend(rect(1.0, -4.0, 6.0, 4.0, 0.0));
    }
    let mut params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    params.agent.radius = 0.0;
    NavMeshBuilder::new(params)
        .build(&tris)
        .expect("the floors build")
        .with_off_mesh_links(vec![link])
}

fn jump() -> OffMeshLink {
    OffMeshLink::new(Vec3::new(-1.5, 0.0, 0.0), Vec3::new(1.5, 0.0, 0.0))
        .with_user_id(4)
        .with_radius(0.5)
}

fn config() -> NavCrowdConfig {
    NavCrowdConfig {
        link_arcs: NavLinkArcConfig::on(),
        ..Default::default()
    }
}

/// One step of the jumper.
#[derive(Debug, Clone, Copy)]
struct Sample {
    position: Vec3,
    flight: Option<NavFlight>,
    digest: u64,
}

struct Run {
    samples: Vec<Sample>,
    phases: Vec<NavLinkPhase>,
    landing: Option<Vec3>,
    crowd: NavCrowd,
}

/// A jumper walks from `(-4, 0, 0)` toward `(4, 0, 0)` with `input` held, optionally with a
/// standing agent at `blocker`.
fn run(mesh: &NavMesh, air: NavAirControl, input: Vec3, blocker: Option<Vec3>) -> (Run, CrowdAgentId) {
    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd.set_air_control(air).expect("air control");
    let params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);
    let id = crowd
        .add_agent(mesh, Vec3::new(-4.0, 0.0, 0.0), params)
        .expect("on the mesh");
    if let Some(at) = blocker {
        crowd.add_agent(mesh, at, params).expect("the blocker stands");
    }
    crowd.set_air_input(id, input).expect("input");
    crowd
        .set_target(mesh, id, Vec3::new(4.0, 0.0, 0.0))
        .expect("target");
    let mut samples = Vec::new();
    let mut phases = Vec::new();
    let mut landing = None;
    for _ in 0..600 {
        crowd.step(mesh);
        for e in crowd.link_events().iter().filter(|e| e.agent == id) {
            phases.push(e.phase);
            if e.phase == NavLinkPhase::Finished {
                landing = Some(e.position);
            }
        }
        let a = crowd.agent(id).expect("agent");
        samples.push(Sample {
            position: a.position(),
            flight: a.flight().copied(),
            digest: crowd.digest(),
        });
    }
    (
        Run {
            samples,
            phases,
            landing,
            crowd,
        },
        id,
    )
}

fn flights(run: &Run) -> Vec<NavFlight> {
    run.samples.iter().filter_map(|s| s.flight).collect()
}

#[test]
fn crowd_flight_has_air_control() {
    // 1. A lateral input changes the horizontal velocity and moves the landing.
    let level = mesh(false, jump());
    let (still, _) = run(&level, NavAirControl::on(), Vec3::ZERO, None);
    let (steered, _) = run(&level, NavAirControl::on(), Vec3::new(0.0, 0.0, 1.0), None);
    let still_flight = flights(&still);
    let steered_flight = flights(&steered);
    assert!(still_flight.len() > 5, "the jumper flew: {:?}", still.phases);
    assert!(
        steered_flight.len() > 5,
        "the steered jumper flew: {:?}",
        steered.phases
    );
    // No input: the horizontal velocity never changes and the body lands at the arc's end.
    let v0 = still_flight[0].velocity;
    for f in &still_flight {
        assert!(
            (f.velocity.x - v0.x).abs() < 1e-5 && f.velocity.z.abs() < 1e-6,
            "{f:?}"
        );
    }
    let still_landing = still.landing.expect("landed");
    assert!(
        (still_landing.x - 1.5).abs() < 0.1 && still_landing.z.abs() < 1e-4 && still_landing.y.abs() < 0.05,
        "at the link's end: {still_landing:?}"
    );
    // Input +Z: the Z velocity grows every flight step and the landing moves along +Z.
    for pair in steered_flight.windows(2) {
        assert!(pair[1].velocity.z > pair[0].velocity.z, "{pair:?}");
    }
    let steered_landing = steered.landing.expect("landed");
    assert!(
        steered_landing.z > 0.5,
        "steered off the line: {steered_landing:?}"
    );
    assert!(
        steered_landing.x > 1.0 && steered_landing.y.abs() < 0.05,
        "{steered_landing:?}"
    );
    assert_eq!(still.phases, vec![NavLinkPhase::Started, NavLinkPhase::Finished]);
    assert_eq!(
        steered.phases,
        vec![NavLinkPhase::Started, NavLinkPhase::Finished]
    );

    // 2. A collision stops the body: steering hard to the side runs it into the face of the
    // block beside the line, and it falls straight into the pit below.
    let walled = mesh(true, jump());
    let hard = NavAirControl {
        acceleration: 20.0,
        max_speed: 10.0,
        ..NavAirControl::on()
    };
    let (side, _) = run(&walled, hard, Vec3::new(0.0, 0.0, 1.0), None);
    let side_flight = flights(&side);
    let hit_at = side_flight
        .iter()
        .position(|f| f.last_hit == Some(NavFlightHit::Wall))
        .expect("the body hit the block's face");
    let hit = side_flight[hit_at];
    assert_eq!(hit.collisions, 1);
    assert!(hit.velocity.x == 0.0 && hit.velocity.z == 0.0, "stopped: {hit:?}");
    assert!(
        hit.position.z < 1.75 && hit.position.x < 1.0,
        "short of the block, over the pit: {hit:?}"
    );
    for f in &side_flight[hit_at..] {
        assert_eq!(f.position.x, hit.position.x, "no horizontal motion after the hit");
        assert_eq!(f.position.z, hit.position.z, "no horizontal motion after the hit");
        assert!(f.position.y <= hit.position.y);
    }
    let fell = side.landing.expect("landed in the pit");
    assert!(
        (fell.y + 3.0).abs() < 0.05
            && (fell.x - hit.position.x).abs() < 1e-6
            && (fell.z - hit.position.z).abs() < 1e-6,
        "{fell:?}"
    );
    assert_eq!(side.crowd.flight_collisions(), 1);

    // A standing agent in the way stops the body too: it comes down short of the link's end.
    let (blocked, _) = run(
        &level,
        NavAirControl::on(),
        Vec3::ZERO,
        Some(Vec3::new(1.9, 0.0, 0.0)),
    );
    let blocked_flight = flights(&blocked);
    let agent_hit = blocked_flight
        .iter()
        .find(|f| matches!(f.last_hit, Some(NavFlightHit::Agent(_))))
        .expect("the body hit the standing agent");
    assert!(
        agent_hit.velocity.x == 0.0 && agent_hit.velocity.z == 0.0,
        "{agent_hit:?}"
    );
    let short = blocked.landing.expect("landed");
    assert!(
        short.y.abs() < 0.05 && (short.x - agent_hit.position.x).abs() < 1e-6,
        "{short:?}"
    );
    assert!(short.x < 1.4, "short of the link's end: {short:?}");

    // 3. Deterministic: a second run gives the same positions and digests, step for step.
    let (again, _) = run(&level, NavAirControl::on(), Vec3::new(0.0, 0.0, 1.0), None);
    for (a, b) in steered.samples.iter().zip(&again.samples) {
        assert_eq!(a.digest, b.digest);
        assert_eq!(
            a.position.to_array().map(f32::to_bits),
            b.position.to_array().map(f32::to_bits)
        );
    }
    let (side_again, _) = run(&walled, hard, Vec3::new(0.0, 0.0, 1.0), None);
    assert_eq!(
        side.samples.iter().map(|s| s.digest).collect::<Vec<_>>(),
        side_again.samples.iter().map(|s| s.digest).collect::<Vec<_>>()
    );
}

#[test]
fn air_control_off_keeps_the_fixed_arc_and_bad_settings_are_refused() {
    let level = mesh(false, jump());
    let (off, id) = run(&level, NavAirControl::default(), Vec3::new(0.0, 0.0, 1.0), None);
    assert!(flights(&off).is_empty(), "no flight state without air control");
    let landing = off.landing.expect("landed");
    assert!(landing.z.abs() < 1e-4, "input ignored: {landing:?}");
    assert_eq!(
        off.crowd.agent(id).expect("agent").air_input(),
        Vec3::new(0.0, 0.0, 1.0)
    );

    let mut crowd = NavCrowd::new(config()).expect("config");
    for bad in [
        NavAirControl {
            acceleration: -1.0,
            ..NavAirControl::on()
        },
        NavAirControl {
            max_speed: 0.0,
            ..NavAirControl::on()
        },
        NavAirControl {
            max_fall: f32::NAN,
            ..NavAirControl::on()
        },
    ] {
        let err = crowd.set_air_control(bad).expect_err("refused");
        assert_eq!(err.code(), "nav_invalid_crowd_config");
    }
    let params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), params)
        .expect("on the mesh");
    let err = crowd
        .set_air_input(id, Vec3::new(f32::INFINITY, 0.0, 0.0))
        .expect_err("refused");
    assert_eq!(err.code(), "nav_invalid_input");
    // The input is flattened and clamped to length 1.
    crowd.set_air_input(id, Vec3::new(3.0, 5.0, 4.0)).expect("input");
    let input = crowd.agent(id).expect("agent").air_input();
    assert!((input - Vec3::new(0.6, 0.0, 0.8)).length() < 1e-6, "{input:?}");
    let err = crowd
        .set_air_input(CrowdAgentId(999), Vec3::X)
        .expect_err("unknown agent");
    assert_eq!(err.code(), "nav_unknown_agent");
}

#[test]
fn speed_limited_jump_up_lands_on_upper_polygon() {
    // A concrete case: defaults (g = 9.81, max_jump_speed = 6, max_climb = 0.5),
    // link from (-1, 0, 0) to (2, 2, 0), upper polygon x >= 0 at y = 2.
    let mut tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, 0.0, 4.0, 0.0).into();
    tris.extend(rect(0.0, -4.0, 6.0, 4.0, 2.0));
    let mut params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    params.agent.radius = 0.0;
    let link = OffMeshLink::new(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(2.0, 2.0, 0.0))
        .with_user_id(5)
        .with_radius(0.5);
    let level = NavMeshBuilder::new(params)
        .build(&tris)
        .expect("stepped floors build")
        .with_off_mesh_links(vec![link]);
    let cfg = config();
    let arc = cfg
        .link_arcs
        .arc(NavLinkKind::Jump, link.from, link.to)
        .expect("jump arc");
    assert!(arc.speed_limited, "2 m jump exceeds max_jump_speed = 6 m/s reach");

    let mut crowd = NavCrowd::new(cfg).expect("config");
    crowd.set_air_control(NavAirControl::on()).expect("air control");
    let agent_params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), agent_params)
        .expect("agent on lower floor");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 2.0, 0.0))
        .expect("target on upper floor");

    let mut phases = Vec::new();
    let mut landing = None;
    let mut flight_steps = 0usize;
    for _ in 0..600 {
        crowd.step(&level);
        for e in crowd.link_events().iter().filter(|e| e.agent == id) {
            phases.push(e.phase);
            if e.phase == NavLinkPhase::Finished {
                landing = Some(e.position);
            }
        }
        if let Some(f) = crowd.agent(id).expect("agent").flight() {
            flight_steps += 1;
            assert_eq!(
                f.collisions, 0,
                "planned upper landing must not be treated as a wall: {f:?}"
            );
            assert_eq!(f.last_hit, None, "{f:?}");
        }
    }
    assert!(flight_steps > 5, "the jumper flew: {phases:?}");
    assert_eq!(phases, vec![NavLinkPhase::Started, NavLinkPhase::Finished]);
    assert_eq!(crowd.flight_collisions(), 0, "no wall collision on upward jump");
    let landed = landing.expect("landed");
    assert!(
        (landed.x - 2.0).abs() < 0.1 && (landed.y - 2.0).abs() < 0.05 && landed.z.abs() < 1e-4,
        "landed on the upper polygon at the arc end: {landed:?}"
    );
    let final_pos = crowd.agent(id).expect("agent").position();
    assert!(
        (final_pos.y - 2.0).abs() < 0.05 && final_pos.x > 3.5,
        "walked on across the upper polygon: {final_pos:?}"
    );

    // Steering an upward jump into a taller wall block beside the flight still records a Wall hit.
    let mut walled_tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, 0.0, 4.0, 0.0).into();
    walled_tris.extend(rect(0.0, -4.0, 6.0, 1.5, 2.0));
    walled_tris.extend(rect(0.0, 1.5, 6.0, 4.0, 4.0));
    let mut walled_params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    walled_params.agent.radius = 0.0;
    let walled_level = NavMeshBuilder::new(walled_params)
        .build(&walled_tris)
        .expect("walled stepped floors build")
        .with_off_mesh_links(vec![link]);
    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd
        .set_air_control(NavAirControl {
            acceleration: 20.0,
            max_speed: 10.0,
            ..NavAirControl::on()
        })
        .expect("air control");
    let id = crowd
        .add_agent(&walled_level, Vec3::new(-4.0, 0.0, 0.0), agent_params)
        .expect("agent");
    crowd
        .set_air_input(id, Vec3::new(0.0, 0.0, 1.0))
        .expect("steer into tall block");
    crowd
        .set_target(&walled_level, id, Vec3::new(4.0, 2.0, 0.0))
        .expect("target");
    let mut wall_hit = false;
    for _ in 0..600 {
        crowd.step(&walled_level);
        if let Some(f) = crowd.agent(id).expect("agent").flight()
            && f.last_hit == Some(NavFlightHit::Wall)
        {
            wall_hit = true;
        }
    }
    assert!(wall_hit, "steering into a taller wall block still hits Wall");
}

#[test]
fn speed_limited_jump_up_lands_on_multi_polygon_upper_surface() {
    // ADR-11915: an L/T-shaped upper surface splits into at least two polygons
    // joined by a same-height portal. The body enters the near polygon (which is neither
    // `corridor.first()` nor holds `arc_end`) while below its top, and must clear it because the
    // ballistic trajectory reaches that height on the portal-connected far polygon.
    let mut tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, 0.0, 4.0, 0.0).into();
    tris.extend(rect(0.0, -1.5, 1.0, 1.5, 2.0));
    tris.extend(rect(1.0, -4.0, 6.0, 4.0, 2.0));
    let mut params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    params.agent.radius = 0.0;
    let link = OffMeshLink::new(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(2.0, 2.0, 0.0))
        .with_user_id(6)
        .with_radius(0.5);
    let level = NavMeshBuilder::new(params)
        .build(&tris)
        .expect("multi-polygon stepped floors build")
        .with_off_mesh_links(vec![link]);

    let near_poly = level
        .polys
        .iter()
        .position(|p| (p.height() - 2.0).abs() < 0.01 && p.contains_xz(0.5, 0.0))
        .expect("near upper polygon");
    let far_poly = level
        .polys
        .iter()
        .position(|p| (p.height() - 2.0).abs() < 0.01 && p.contains_xz(2.0, 0.0))
        .expect("far upper polygon");
    assert_ne!(
        near_poly, far_poly,
        "L/T upper surface must split into distinct near and far polygons"
    );
    assert!(
        level.polys[near_poly]
            .portals
            .iter()
            .any(|p| p.neighbor as usize == far_poly),
        "near and far upper polygons must share a portal"
    );

    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd.set_air_control(NavAirControl::on()).expect("air control");
    let agent_params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), agent_params)
        .expect("agent on lower floor");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 2.0, 0.0))
        .expect("target on far upper polygon");

    let mut phases = Vec::new();
    let mut landing = None;
    let mut flight_steps = 0usize;
    for _ in 0..600 {
        crowd.step(&level);
        for e in crowd.link_events().iter().filter(|e| e.agent == id) {
            phases.push(e.phase);
            if e.phase == NavLinkPhase::Finished {
                landing = Some(e.position);
            }
        }
        if let Some(f) = crowd.agent(id).expect("agent").flight() {
            flight_steps += 1;
            assert_eq!(
                f.collisions, 0,
                "near polygon of a same-height landing surface must not be a wall: {f:?}"
            );
            assert_eq!(f.last_hit, None, "{f:?}");
        }
    }
    assert!(flight_steps > 5, "the jumper flew: {phases:?}");
    assert_eq!(phases, vec![NavLinkPhase::Started, NavLinkPhase::Finished]);
    assert_eq!(crowd.flight_collisions(), 0);
    let landed = landing.expect("landed");
    assert!(
        (landed.x - 2.0).abs() < 0.1 && (landed.y - 2.0).abs() < 0.05 && landed.z.abs() < 1e-4,
        "landed on far upper polygon: {landed:?}"
    );
    let final_pos = crowd.agent(id).expect("agent").position();
    assert!(
        (final_pos.y - 2.0).abs() < 0.05 && final_pos.x > 3.5,
        "walked across the upper surface: {final_pos:?}"
    );
}

#[test]
fn descending_reentry_into_planned_landing_and_low_overhang_hit_wall() {
    // Steering beside the planned landing polygon (`corridor.first()`)
    // until after the apex and below `top - max_climb`, then steering back into its side while
    // descending, must hit Wall rather than tunneling through it.
    let mut tris: Vec<[Vec3; 3]> = rect(-6.0, -12.0, 0.0, 4.0, 0.0).into();
    tris.extend(rect(0.0, -0.5, 12.0, 4.0, 2.0));
    tris.extend(rect(0.0, -12.0, 12.0, -0.5, -3.0));
    let mut params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    params.agent.radius = 0.0;
    let link = OffMeshLink::new(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(2.0, 2.0, 0.0))
        .with_user_id(7)
        .with_radius(0.5);
    let level = NavMeshBuilder::new(params)
        .build(&tris)
        .expect("reentry test floors build")
        .with_off_mesh_links(vec![link]);

    let landing_poly = level
        .polys
        .iter()
        .position(|p| (p.height() - 2.0).abs() < 0.01 && p.contains_xz(2.0, 0.0))
        .expect("single upper landing polygon");

    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd
        .set_air_control(NavAirControl {
            acceleration: 30.0,
            max_speed: 10.0,
            ..NavAirControl::on()
        })
        .expect("air control");
    let agent_params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), agent_params)
        .expect("agent");
    // Steer out toward -Z (over the -3 m pit) so the body stays outside the upper polygon on ascent.
    crowd
        .set_air_input(id, Vec3::new(0.0, 0.0, -1.0))
        .expect("steer out");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 2.0, 0.0))
        .expect("target");

    let mut reversed = false;
    let mut wall_hit: Option<NavFlight> = None;
    let mut landing = None;
    for _ in 0..600 {
        crowd.step(&level);
        for e in crowd.link_events().iter().filter(|e| e.agent == id) {
            if e.phase == NavLinkPhase::Finished {
                landing = Some(e.position);
            }
        }
        let a = crowd.agent(id).expect("agent");
        if let Some(f) = a.flight().copied() {
            if !reversed && f.position.z < -2.5 && f.seconds > 0.45 {
                assert_eq!(
                    a.corridor().first().copied(),
                    Some(landing_poly as u32),
                    "corridor.first() must be the upper landing polygon"
                );
                reversed = true;
                crowd
                    .set_air_input(id, Vec3::new(0.0, 0.0, 1.0))
                    .expect("steer back into landing polygon side");
            }
            if f.last_hit == Some(NavFlightHit::Wall) && wall_hit.is_none() {
                wall_hit = Some(f);
            }
        }
    }
    assert!(reversed, "body steered outside the upper polygon over the pit");
    let hit =
        wall_hit.expect("descending re-entry into corridor.first() below top - max_climb must hit Wall");
    assert_eq!(hit.collisions, 1);
    assert!(
        hit.velocity.y < 0.0 && hit.position.y < 1.5,
        "wall hit must occur while descending below top - max_climb: {hit:?}"
    );
    assert!(
        hit.velocity.x == 0.0 && hit.velocity.z == 0.0,
        "stopped horizontally: {hit:?}"
    );
    assert!(
        hit.position.z <= -0.5,
        "stopped outside the upper polygon side: {hit:?}"
    );
    let fell = landing.expect("landed in the pit");
    assert!(
        (fell.y + 3.0).abs() < 0.05 && fell.z <= -0.5,
        "fell into the pit beside the ledge instead of tunneling: {fell:?}"
    );

    // A low overhang 0.35 m above `arc_end` (within `max_climb` =
    // 0.5 m) must NOT be exempted as a geometric landing; entering it below its top hits Wall.
    // The mesh is layered so the 2 m floor under the overhang is a polygon: a top-only mesh
    // keeps only the overhang there, the link then lands on it and the jump clears it. The
    // speed-limited arc (apex at the 2 m landing) is about 1.9 m up at the overhang's edge
    // (x = 1.75), less than `max_climb` below its top, so a `max_climb` match would let it in.
    let mut ov_tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, 0.0, 4.0, 0.0).into();
    ov_tris.extend(rect(0.0, -4.0, 6.0, 4.0, 2.0));
    ov_tris.extend(rect(1.75, -4.0, 6.0, 4.0, 2.35));
    let mut ov_params = NavMeshBuildParams {
        cell_size: 0.25,
        cell_height: 0.05,
        ..Default::default()
    };
    ov_params.agent.radius = 0.0;
    ov_params.agent.height = 0.2;
    ov_params.agent.max_climb = 0.5;
    let ov_level = NavMeshBuilder::new(ov_params)
        .build_layered(&ov_tris, &[], &[], 4)
        .expect("overhang floors build")
        .with_off_mesh_links(vec![link]);
    let has_overhang = ov_level
        .polys
        .iter()
        .any(|p| (p.height() - 2.35).abs() < 0.08 && p.contains_xz(2.0, 0.0));
    assert!(
        has_overhang,
        "layered navmesh must keep the low overhang polygon over arc_end"
    );
    let has_floor_under = ov_level
        .polys
        .iter()
        .any(|p| (p.height() - 2.0).abs() < 0.08 && p.contains_xz(2.0, 0.0));
    assert!(
        has_floor_under,
        "layered navmesh must keep the 2 m floor under the overhang at arc_end"
    );

    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd.set_air_control(NavAirControl::on()).expect("air control");
    let id = crowd
        .add_agent(&ov_level, Vec3::new(-4.0, 0.0, 0.0), agent_params)
        .expect("agent");
    crowd
        .set_target(&ov_level, id, Vec3::new(4.0, 2.0, 0.0))
        .expect("target under overhang");
    let mut overhang_wall = false;
    for _ in 0..600 {
        crowd.step(&ov_level);
        if let Some(f) = crowd.agent(id).expect("agent").flight()
            && f.last_hit == Some(NavFlightHit::Wall)
        {
            overhang_wall = true;
            break;
        }
    }
    assert!(
        overhang_wall,
        "speed-limited jump whose apex is below the low overhang must hit Wall instead of tunneling"
    );
}

#[test]
fn level_drop_across_a_polygon_border_on_its_take_off_floor_is_not_a_wall() {
    // A level drop leaves with no vertical speed, so it is already below the take-off floor's
    // height when it crosses a polygon border on that floor before the ledge. That border is not
    // a wall face even though the wall height match is strict.
    let mut tris: Vec<[Vec3; 3]> = rect(-6.0, -4.0, -0.75, 4.0, 2.0).into();
    tris.extend(rect(-0.75, -1.0, 0.0, 1.0, 2.0));
    tris.extend(rect(0.0, -4.0, 6.0, 4.0, 0.0));
    let mut params = NavMeshBuildParams {
        cell_size: 0.25,
        ..Default::default()
    };
    params.agent.radius = 0.0;
    let link = OffMeshLink::new(Vec3::new(-1.0, 2.0, 0.0), Vec3::new(2.0, 0.0, 0.0))
        .with_kind(NavLinkKind::Drop)
        .with_user_id(9)
        .with_radius(0.5);
    let level = NavMeshBuilder::new(params)
        .build(&tris)
        .expect("drop test floors build")
        .with_off_mesh_links(vec![link]);
    let upper_at = |x: f32| {
        level
            .polys
            .iter()
            .position(|p| (p.height() - 2.0).abs() < 0.01 && p.contains_xz(x, 0.0))
    };
    let (start_poly, tongue_poly) = (upper_at(-1.0), upper_at(-0.4));
    assert!(
        start_poly.is_some() && tongue_poly.is_some() && start_poly != tongue_poly,
        "the take-off floor has a polygon border between the drop start and the ledge: {start_poly:?} {tongue_poly:?}"
    );

    let mut crowd = NavCrowd::new(config()).expect("config");
    crowd.set_air_control(NavAirControl::on()).expect("air control");
    let id = crowd
        .add_agent(
            &level,
            Vec3::new(-4.0, 2.0, 0.0),
            CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0),
        )
        .expect("agent");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 0.0, 0.0))
        .expect("target");
    let mut flew = false;
    let mut landing = None;
    for _ in 0..600 {
        crowd.step(&level);
        flew |= crowd.agent(id).expect("agent").flight().is_some();
        for e in crowd.link_events().iter().filter(|e| e.agent == id) {
            if e.phase == NavLinkPhase::Finished {
                landing = Some(e.position);
            }
        }
        if landing.is_some() {
            break;
        }
    }
    assert!(flew, "the drop was integrated as a flight");
    assert_eq!(crowd.flight_collisions(), 0, "no wall on the take-off floor");
    let landed = landing.expect("drop finished");
    assert!(
        (landed.x - 2.0).abs() < 0.1 && landed.y.abs() < 0.05 && landed.z.abs() < 1e-3,
        "landed at the drop's end: {landed:?}"
    );
}

#[test]
fn enabling_air_control_mid_crossing_does_not_restart_at_takeoff() {
    let level = mesh(false, jump());
    let params = CrowdAgentParams::new(0.35, 1.6, 3.0, 8.0);

    // Case 1: step once with air control off after traversal starts, then enable it.
    let mut crowd = NavCrowd::new(config()).expect("config");
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), params)
        .expect("agent");
    crowd.set_air_input(id, Vec3::new(0.0, 0.0, 1.0)).expect("input");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 0.0, 0.0))
        .expect("target");
    let mut started = false;
    for _ in 0..300 {
        crowd.step(&level);
        if crowd
            .link_events()
            .iter()
            .any(|e| e.agent == id && e.phase == NavLinkPhase::Started)
        {
            started = true;
            break;
        }
    }
    assert!(started, "traversal started");
    // Step once with air control off.
    crowd.step(&level);
    let mut prev_x = crowd.agent(id).expect("agent").position().x;
    // Enable air control mid-crossing: the fixed arc must finish without restarting at arc.start.
    crowd
        .set_air_control(NavAirControl::on())
        .expect("enable air control");
    let mut landing = None;
    for _ in 0..300 {
        crowd.step(&level);
        let a = crowd.agent(id).expect("agent");
        assert!(
            a.flight().is_none(),
            "fixed-arc crossing must not switch to NavFlight mid-crossing: {:?}",
            a.flight()
        );
        let x = a.position().x;
        assert!(
            x >= prev_x - 1e-5,
            "position jumped backward from {prev_x} to {x}"
        );
        prev_x = x;
        if let Some(e) = crowd
            .link_events()
            .iter()
            .find(|e| e.agent == id && e.phase == NavLinkPhase::Finished)
        {
            landing = Some(e.position);
            break;
        }
    }
    let landing = landing.expect("finished");
    assert!(
        landing.z.abs() < 1e-4,
        "air input must not steer a fixed-arc crossing: {landing:?}"
    );

    // Case 2: halfway along the parabola with air control off, then enable it.
    let mut crowd = NavCrowd::new(config()).expect("config");
    let id = crowd
        .add_agent(&level, Vec3::new(-4.0, 0.0, 0.0), params)
        .expect("agent");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 0.0, 0.0))
        .expect("target");
    let mut mid_x = None;
    for _ in 0..300 {
        crowd.step(&level);
        let a = crowd.agent(id).expect("agent");
        if a.link_traversal().is_some() && a.position().x > 0.0 {
            mid_x = Some(a.position().x);
            break;
        }
    }
    let mid_x = mid_x.expect("reached midpoint of parabola");
    crowd
        .set_air_control(NavAirControl::on())
        .expect("enable air control");
    crowd.step(&level);
    let after = crowd.agent(id).expect("agent");
    assert!(
        after.position().x > mid_x,
        "must not jump back to take-off: was {mid_x}, now {:?}",
        after.position()
    );
    assert!(after.flight().is_none(), "stays on fixed arc until finished");
}

#[test]
fn exact_multiple_walk_places_body_at_takeoff_without_pop() {
    let level = mesh(false, jump());
    let dt = 0.0625_f32; // Exact 1/16 in IEEE-754.
    let cfg = NavCrowdConfig {
        step_seconds: dt,
        link_arcs: NavLinkArcConfig::on(),
        ..Default::default()
    };
    let mut crowd = NavCrowd::new(cfg).expect("config");
    crowd.set_air_control(NavAirControl::on()).expect("air control");
    // Distance from (-2.0, 0, 0) to take-off (-1.5, 0, 0) is 0.5 <= 2.25 * 0.5 = 1.125,
    // so walk_seconds = 0.5 / 4.0 = 0.125 = exactly 2 * dt.
    let params = CrowdAgentParams::new(0.5, 1.6, 4.0, 8.0);
    let id = crowd
        .add_agent(&level, Vec3::new(-2.0, 0.0, 0.0), params)
        .expect("agent");
    crowd
        .set_target(&level, id, Vec3::new(4.0, 0.0, 0.0))
        .expect("target");

    // Step 1: commits to the link; traversal starts at (-2.0, 0, 0).
    crowd.step(&level);
    let t = *crowd
        .agent(id)
        .expect("agent")
        .link_traversal()
        .expect("traversal started on step 1");
    let arc = t.arc.expect("jump arc");
    assert!(
        (t.walk_seconds - 2.0 * dt).abs() < 1e-7,
        "walk_seconds must be an exact multiple of dt: walk={}, dt={}",
        t.walk_seconds,
        dt
    );
    assert!(crowd.agent(id).expect("agent").flight().is_none());

    // Step 2 (elapsed = 1 * dt): halfway through the walk.
    crowd.step(&level);
    let a2 = crowd.agent(id).expect("agent");
    assert!(a2.flight().is_none());
    assert!(
        (a2.position() - Vec3::new(-1.75, 0.0, 0.0)).length() < 1e-5,
        "mid-walk sample: {:?}",
        a2.position()
    );

    // Step 3 (elapsed = 2 * dt == walk_seconds, remainder == 0): must place the body at arc.start
    // and NOT integrate a full flight step.
    crowd.step(&level);
    let a3 = crowd.agent(id).expect("agent");
    assert!(
        (a3.position() - arc.start).length() < 1e-5,
        "zero leftover must place body at arc.start ({:?}), got {:?}",
        arc.start,
        a3.position()
    );
    assert!(
        a3.position().y.abs() < 1e-6,
        "must not pop into the air on the zero-leftover step: {:?}",
        a3.position()
    );
    assert!(
        a3.flight().is_none(),
        "flight integration starts on the next step, got {:?}",
        a3.flight()
    );

    // Step 4 (elapsed = 3 * dt): first flight step of duration dt from arc.start.
    crowd.step(&level);
    let a4 = crowd.agent(id).expect("agent");
    let f = a4.flight().expect("flight integrates on step 4");
    assert_eq!(f.steps, 1);
    assert!((f.seconds - dt).abs() < 1e-6, "{f:?}");
    assert!(
        (f.position - arc.point_at(dt)).length() < 1e-4,
        "first flight sample matches arc.point_at(dt): got {:?}, want {:?}",
        f.position,
        arc.point_at(dt)
    );

    // Finishes cleanly at the link end.
    let mut landing = None;
    for _ in 0..100 {
        crowd.step(&level);
        if let Some(e) = crowd
            .link_events()
            .iter()
            .find(|e| e.agent == id && e.phase == NavLinkPhase::Finished)
        {
            landing = Some(e.position);
            break;
        }
    }
    let landing = landing.expect("landed");
    assert!(
        (landing.x - 1.5).abs() < 0.1 && landing.y.abs() < 0.05 && landing.z.abs() < 1e-4,
        "{landing:?}"
    );
}
