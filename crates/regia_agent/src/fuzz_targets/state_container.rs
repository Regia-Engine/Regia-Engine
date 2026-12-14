// SPDX-License-Identifier: MPL-2.0
//! Versioned state container (`regia_phys_core::container`, ADR-14330): `phys_state_container`.
//! The fixture is a container holding a solver world stepped to contacts, a game buffer and a hit
//! history; the loader opens it, loads every known section (the world is validated and stepped
//! once so no invariant can panic a solver step), keeps unknown sections as bytes and re-encodes
//! the lot to canonical bytes.

use regia_phys_core::container::{CONTAINER_VERSION, Container, ContainerHeader, ContainerWriter};
use regia_phys_core::history::{HitHistory, HitHistorySettings, HitPart, HitSample, HitVolume};
use regia_phys_core::state::{self, DetReadLimits, DetState};
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, Vec3, World, WorldDef};

use super::{FuzzInput, FuzzTarget};

const DT: f32 = 1.0 / 60.0;

/// A ground plane, a cube and a rolling sphere stepped to contacts, a game buffer and a
/// three-tick hit history of the two moving bodies.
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
    let mut sphere = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(-1.2, 0.4, 0.0),
        ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
    );
    sphere.linear_velocity = Vec3::new(1.5, 0.0, 0.0);
    let _ = world.create_body(&sphere);

    let Ok(mut history) = HitHistory::new(HitHistorySettings {
        capacity_ticks: 4,
        max_entities: 8,
        max_parts_per_entity: 2,
    }) else {
        return Vec::new();
    };
    let parts = [
        HitPart::new(HitVolume::Sphere { radius: 0.4 }, 1),
        HitPart::new(
            HitVolume::Box {
                half_extents: Vec3::new(0.5, 0.5, 0.5),
            },
            2,
        ),
    ];
    for tick in 0..6u64 {
        world.step(DT);
        let samples: Vec<HitSample<'_>> = (1..3u64)
            .filter_map(|i| world.body_at(i).map(|id| (i, id)))
            .map(|(i, id)| HitSample {
                id: i,
                pose: world.transform(id),
                parts: &parts[..i as usize],
            })
            .collect();
        if history.record(tick, &samples).is_err() {
            return Vec::new();
        }
    }

    let mut out = Vec::new();
    let mut c = ContainerWriter::begin(
        &mut out,
        ContainerHeader {
            game_version: 3,
            tick: world.step_count(),
        },
    );
    c.state(&world);
    c.bytes(*b"game\0\0\0\0", 1, &[1, 2, 3, 4, 0, 0, 0, 0x80]);
    c.state(&history);
    if c.finish().is_err() {
        return Vec::new();
    }
    out
}

/// Open under bounded limits, load the known sections, verify one world step does not panic, and
/// re-encode. Every refusal is an `Err`, never a panic.
fn load_inner(bytes: &[u8], verify: bool) -> Result<Vec<u8>, String> {
    let limits = DetReadLimits {
        max_bytes: 1 << 20,
        max_len: 4096,
    };
    let open = if verify {
        Container::open(bytes, limits)
    } else {
        Container::open_trusted(bytes, limits)
    }
    .map_err(|e| e.to_string())?;
    let world: Option<World> = open.state().map_err(|e| e.to_string())?;
    let history: Option<HitHistory> = open.state().map_err(|e| e.to_string())?;
    if let Some(world) = &world {
        world
            .validate()
            .map_err(|e| format!("bug: loaded invalid world: {e}"))?;
        let mut stepped = world.clone();
        stepped.step(DT);
    }

    let mut out = Vec::new();
    let mut c = ContainerWriter::begin(&mut out, open.header());
    for section in open.sections() {
        match section.tag {
            World::STATE_TAG => {
                if let Some(world) = &world {
                    c.state(world);
                }
            }
            HitHistory::STATE_TAG => {
                if let Some(history) = &history {
                    c.state(history);
                }
            }
            tag => c.bytes(tag, section.version, section.payload),
        }
    }
    c.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

fn load(bytes: &[u8]) -> Result<Vec<u8>, String> {
    load_inner(bytes, true)
}

fn load_trusted(bytes: &[u8]) -> Result<Vec<u8>, String> {
    load_inner(bytes, false)
}

fn history_fixture() -> Vec<u8> {
    let bytes = fixture();
    let history = Container::open(&bytes, DetReadLimits::DEFAULT).and_then(|c| c.require::<HitHistory>());
    history.and_then(|h| state::snapshot(&h, 5)).unwrap_or_default()
}

fn load_history(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let limits = DetReadLimits {
        max_bytes: 1 << 20,
        max_len: 4096,
    };
    let (tick, history): (u64, HitHistory) = state::restore_with(bytes, limits).map_err(|e| e.to_string())?;
    state::snapshot(&history, tick).map_err(|e| e.to_string())
}

fn history_payload_fixture() -> Vec<u8> {
    let bytes = fixture();
    Container::open(&bytes, DetReadLimits::DEFAULT)
        .ok()
        .and_then(|c| c.section(HitHistory::STATE_TAG))
        .map_or_else(Vec::new, |s| s.payload.to_vec())
}

fn load_history_payload(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let limits = DetReadLimits {
        max_bytes: 1 << 20,
        max_len: 4096,
    };
    let history: HitHistory = state::from_bytes(bytes, limits).map_err(|e| e.to_string())?;
    state::to_bytes(&history).map_err(|e| e.to_string())
}

/// The state container target.
pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "phys_state_container",
            format: Some("phys-state-container"),
            format_version: CONTAINER_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes { fixture, load },
        },
        FuzzTarget {
            name: "phys_state_container_trusted",
            format: None,
            format_version: CONTAINER_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture,
                load: load_trusted,
            },
        },
        FuzzTarget {
            name: "phys_hit_history",
            format: Some("phys-hit-history"),
            format_version: HitHistory::STATE_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: history_fixture,
                load: load_history,
            },
        },
        FuzzTarget {
            name: "phys_hit_history_payload",
            format: None,
            format_version: HitHistory::STATE_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: history_payload_fixture,
                load: load_history_payload,
            },
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_v1_container_decodes_the_pinned_field_values() {
        let bytes = include_bytes!("../../tests/fixtures/format-corpus/phys-state-container/v1-oriented.bin");
        let open = Container::open(bytes, DetReadLimits::DEFAULT).expect("v1 container");
        assert_eq!(
            open.header(),
            ContainerHeader {
                game_version: 11,
                tick: 3
            }
        );
        let history: HitHistory = open.require().expect("history");
        assert_eq!(history.ticks().collect::<Vec<_>>(), [1, 2, 3]);
        let window = history
            .window_for(regia_phys_core::history::HitTime::at(1))
            .expect("window");
        let (pose, parts) = window.entity(7).expect("entity");
        assert_eq!(
            [pose.p.x, pose.p.y, pose.p.z].map(f32::to_bits),
            [1.0f32.to_bits(), (-0.0f32).to_bits(), 3.0f32.to_bits()]
        );
        assert_eq!(
            [pose.q.v.x, pose.q.v.y, pose.q.v.z, pose.q.s].map(f32::to_bits),
            [0, 0x3f35_04f3, 0, 0x3f35_04f3]
        );
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].volume, HitVolume::Sphere { radius: 0.5 });
        assert_eq!(parts[0].offset.p, Vec3::new(0.25, 0.5, 0.75));
        let q = parts[0].offset.q;
        assert_eq!(
            [q.v.x, q.v.y, q.v.z, q.s].map(f32::to_bits),
            [0, 0, 0x3f35_04f3, 0x3f35_04f3]
        );
        let game = open
            .game_buffer(*b"gamebits")
            .expect("game section")
            .expect("present");
        assert_eq!(game.version, 7);
        assert_eq!(
            game.read(DetReadLimits::DEFAULT, |r| Ok((r.u32()?, r.u32()?)))
                .expect("raw words"),
            (0x8000_0000, 0x7fc0_1234)
        );
    }

    #[test]
    fn the_fixture_loads_and_round_trips() {
        let bytes = fixture();
        assert!(!bytes.is_empty());
        let canonical = load(&bytes).expect("loads");
        assert_eq!(canonical, bytes, "the fixture is already canonical");
        for cut in 0..bytes.len() {
            assert!(load(&bytes[..cut]).is_err(), "a prefix of {cut} bytes loads");
        }
    }
}
