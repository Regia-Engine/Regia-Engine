// SPDX-License-Identifier: MPL-2.0
//! Solver-world snapshot codec (`regia_phys_core::world_snapshot`, ADR-14304):
//! Raw-body and framed targets. The fixture is a mixed-shape world stepped to contacts; the loader
//! restores, validates, steps once to verify no invariant can panic a solver step, and re-encodes
//! to canonical bytes.

use regia_phys_core::articulation::{ArticulationLinkDef, JointKind, LinkJoint, WorldArticulationDef};
use regia_phys_core::linalg::Transform;
use regia_phys_core::state::{self, DetReadLimits};
use regia_phys_core::world_snapshot::{WORLD_SNAPSHOT_VERSION, WorldCapture, WorldCommand, WorldCommandLog};
use regia_phys_core::{BodyDef, BodyType, Mode, Quaternion, Shape, ShapeDef, Vec3, World, WorldDef};

use super::{FuzzInput, FuzzTarget};

const DT: f32 = 1.0 / 60.0;

/// A ground plane, two stacked cubes and a rolling sphere stepped to active contacts.
fn fixture() -> Vec<u8> {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    let _ = world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    ));
    let _ = world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    ));
    let _ = world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 1.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
    ));
    let mut sphere = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-1.2, 0.4, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
    );
    sphere.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    let _ = world.create_body(&sphere);
    for _ in 0..10 {
        world.step(DT);
    }
    state::to_bytes(&world).unwrap_or_default()
}

/// Restore under bounded limits, validate, verify one step does not panic, and re-encode the
/// restored state. Every refusal is an `Err`, never a panic.
fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let world: World = state::from_bytes(bytes, limits()).map_err(|e| e.to_string())?;
    world
        .validate()
        .map_err(|e| format!("bug: loaded invalid world: {e}"))?;
    let mut stepped = world.clone();
    stepped.step(DT);
    state::to_bytes(&world).map_err(|e| e.to_string())
}

/// A ground plane, a hinged pair of boards lying on it, a three-link chain of capsules falling on
/// the boards and a free cube, stepped to active contacts. The snapshot carries the optional
/// articulation section.
fn articulation_fixture() -> Vec<u8> {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    let _ = world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    ));
    let at = |p: Vec3| Transform::new(p, Quaternion::IDENTITY);
    let link = |key: u32, parent: Option<u32>, joint: LinkJoint, shape: Shape| ArticulationLinkDef {
        key,
        parent,
        joint,
        body: BodyDef::new(BodyType::Dynamic, Vec3::ZERO, ShapeDef::new(shape)),
        collide_with_parent: false,
    };
    let mut hinge = LinkJoint::new(
        JointKind::Revolute,
        at(Vec3::new(0.3, 0.0, 0.0)),
        at(Vec3::new(-0.3, 0.0, 0.0)),
    );
    hinge.axes[0].damping = 0.5;
    hinge.axes[0].enable_limit = true;
    hinge.axes[0].lower = -1.0;
    hinge.axes[0].upper = 1.0;
    let boards = WorldArticulationDef {
        links: vec![
            link(
                0,
                None,
                LinkJoint::new(
                    JointKind::Free,
                    at(Vec3::new(0.0, 0.11, 0.0)),
                    Transform::IDENTITY,
                ),
                Shape::cuboid(0.3, 0.1, 0.2),
            ),
            link(1, Some(0), hinge, Shape::cuboid(0.3, 0.1, 0.2)),
        ],
        positions: Vec::new(),
    };
    let _ = world.create_articulation(&boards);
    let capsule = || Shape::capsule(Vec3::new(0.0, -0.2, 0.0), Vec3::new(0.0, 0.2, 0.0), 0.08);
    let ball = || {
        let mut joint = LinkJoint::new(
            JointKind::Spherical,
            at(Vec3::new(0.0, -0.28, 0.0)),
            at(Vec3::new(0.0, 0.28, 0.0)),
        );
        for axis in joint.axes.iter_mut().take(3) {
            axis.damping = 0.2;
            axis.friction = 0.5;
        }
        joint
    };
    let chain = WorldArticulationDef {
        links: vec![
            link(
                0,
                None,
                LinkJoint::new(JointKind::Free, at(Vec3::new(0.3, 1.2, 0.0)), Transform::IDENTITY),
                capsule(),
            ),
            link(1, Some(0), ball(), capsule()),
            link(2, Some(1), ball(), capsule()),
        ],
        positions: Vec::new(),
    };
    let _ = world.create_articulation(&chain);
    let _ = world.create_body(&BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-0.1, 0.5, 0.0),
        ShapeDef::new(Shape::cuboid(0.15, 0.15, 0.15)),
    ));
    for _ in 0..20 {
        world.step(DT);
    }
    state::to_bytes(&world).unwrap_or_default()
}

fn framed_fixture() -> Vec<u8> {
    let Ok(world) = state::from_bytes::<World>(&fixture(), DetReadLimits::DEFAULT) else {
        return Vec::new();
    };
    world.save_snapshot().unwrap_or_default()
}

fn load_frame(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let (tick, world): (u64, World) = state::restore_with(bytes, limits()).map_err(|e| e.to_string())?;
    load(&state::to_bytes(&world).map_err(|e| e.to_string())?)?;
    state::snapshot(&world, tick).map_err(|e| e.to_string())
}

fn limits() -> DetReadLimits {
    DetReadLimits {
        max_bytes: 1 << 20,
        max_len: 4096,
    }
}

fn log_fixture() -> Vec<u8> {
    let mut log = WorldCommandLog::new();
    let _ = log.push(0, WorldCommand::Step { dt: DT });
    state::to_bytes(&log).unwrap_or_default()
}

fn load_log(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let log: WorldCommandLog = state::from_bytes(bytes, limits()).map_err(|e| e.to_string())?;
    state::to_bytes(&log).map_err(|e| e.to_string())
}

fn capture_fixture() -> Vec<u8> {
    let capture = WorldCapture {
        initial_snapshot: World::new(WorldDef::default())
            .save_snapshot()
            .unwrap_or_default(),
        log: WorldCommandLog::new(),
        checkpoints: Vec::new(),
    };
    state::to_bytes(&capture).unwrap_or_default()
}

fn load_capture(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let capture: WorldCapture = state::from_bytes(bytes, limits()).map_err(|e| e.to_string())?;
    state::to_bytes(&capture).map_err(|e| e.to_string())
}

/// Solver rollback and diagnostic codecs; none is a frozen project-content format.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "phys_world_snapshot",
            format: None,
            format_version: WORLD_SNAPSHOT_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes { fixture, load },
        },
        FuzzTarget {
            name: "phys_world_snapshot_frame",
            format: None,
            format_version: WORLD_SNAPSHOT_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: framed_fixture,
                load: load_frame,
            },
        },
        FuzzTarget {
            name: "phys_world_snapshot_articulation",
            format: None,
            format_version: WORLD_SNAPSHOT_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: articulation_fixture,
                load,
            },
        },
        FuzzTarget {
            name: "phys_world_command_log",
            format: None,
            format_version: 1,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: log_fixture,
                load: load_log,
            },
        },
        FuzzTarget {
            name: "phys_world_capture",
            format: None,
            format_version: 1,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: capture_fixture,
                load: load_capture,
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fixture_loads_and_round_trips() {
        let bytes = fixture();
        assert!(!bytes.is_empty());
        let canonical = load(&bytes).expect("loads");
        assert_eq!(canonical, bytes, "the fixture is already canonical");
        for cut in 0..bytes.len() {
            assert!(load(&bytes[..cut]).is_err(), "a prefix of {cut} bytes loads");
        }
        for target in targets() {
            let FuzzInput::Bytes { fixture, load } = target.input else {
                panic!("binary target")
            };
            let bytes = fixture();
            assert_eq!(
                load(&bytes).expect("valid test fixture"),
                bytes,
                "{}",
                target.name
            );
        }
    }
}

#[cfg(test)]
mod hostile_tests {
    use super::*;
    use regia_phys_core::world_snapshot::{TAG_ARTICULATIONS, TAG_STEP, parse_sections};

    #[test]
    fn the_articulation_fixture_carries_its_section_and_refuses_every_prefix() {
        let bytes = articulation_fixture();
        let (_, sections) = parse_sections(&bytes).expect("valid test fixture");
        let section = sections
            .iter()
            .find(|s| s.tag == TAG_ARTICULATIONS)
            .expect("the fixture holds articulations");
        assert!(section.payload_len > 0);
        let world: World = state::from_bytes(&bytes, limits()).expect("loads");
        assert_eq!(world.articulation_count(), 2);
        assert_eq!(world.articulation_link_count(), 5);
        assert_eq!(
            load(&bytes).expect("loads"),
            bytes,
            "the fixture is already canonical"
        );
        for cut in section.header_offset..bytes.len() {
            assert!(load(&bytes[..cut]).is_err(), "a prefix of {cut} bytes loads");
        }
    }

    #[test]
    fn body_mutations_reach_world_validation_without_an_integrity_barrier() {
        let mut bytes = fixture();
        let (_, sections) = parse_sections(&bytes).expect("valid test fixture");
        let pos = sections
            .iter()
            .find(|s| s.tag == TAG_STEP)
            .expect("valid test fixture")
            .payload_offset;
        bytes[pos..pos + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(
            load(&bytes)
                .expect_err("hostile fixture must be refused")
                .contains("step count exceeds snapshot ceiling")
        );
        bytes[pos..pos + 8].copy_from_slice(&17u64.to_le_bytes());
        assert_eq!(load(&bytes).expect("valid test fixture"), bytes);
    }

    #[test]
    fn hostile_next_sequence_reaches_log_and_nested_capture_decoders() {
        let mut bytes = log_fixture();
        bytes[..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(
            load_log(&bytes)
                .expect_err("hostile fixture must be refused")
                .contains("invalid command log next sequence")
        );
        let mut bytes = capture_fixture();
        let offset = 4 + u32::from_le_bytes(bytes[..4].try_into().expect("length word")) as usize;
        bytes[offset..offset + 4].copy_from_slice(&1u32.to_le_bytes());
        assert!(
            load_capture(&bytes)
                .expect_err("hostile fixture must be refused")
                .contains("invalid command log next sequence")
        );
    }
}

#[cfg(test)]
mod protocol_tests {
    use serde_json::{Value, json};

    fn call(world: &mut regia_app::prelude::World, method: &str, params: Value) -> Value {
        match crate::call_local(world, method, params, None) {
            crate::LocalReply::Done(result) => result.expect("immediate fuzz response"),
            crate::LocalReply::Pending(_) => panic!("fuzz calls must answer immediately"),
        }
    }

    #[test]
    fn the_agent_lists_and_runs_each_solver_codec() {
        let mut world = regia_app::prelude::World::new();
        world.insert_resource(regia_app::prelude::Time::default());
        let listed = call(&mut world, "fuzz.targets", json!({}));
        let targets = listed["targets"].as_array().expect("target array");
        for name in [
            "phys_world_snapshot",
            "phys_world_snapshot_frame",
            "phys_world_snapshot_articulation",
            "phys_world_command_log",
            "phys_world_capture",
        ] {
            let target = targets
                .iter()
                .find(|target| target["name"] == name)
                .expect("registered codec");
            assert!(target["format"].is_null());
            assert_eq!(target["input"], "bytes");
            assert_eq!(target["round_trip"], true);
            let result = call(
                &mut world,
                "fuzz.run",
                json!({"target": name, "seed": 14304, "iterations": 64}),
            );
            assert_eq!(result["clean"], true, "{name}: {result}");
            assert!(result["first_failure"].is_null(), "{name}: {result}");
            assert_eq!(
                result["accepted"].as_u64().expect("accepted count")
                    + result["rejected"].as_u64().expect("rejected count"),
                64,
            );
        }
    }
}
