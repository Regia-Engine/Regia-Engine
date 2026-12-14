// SPDX-License-Identifier: MPL-2.0
//! Snapshot consistency regressions.

use super::*;
use crate::state::DetReadLimits;

#[test]
fn snapshot_refuses_orphan_eviction_entries() {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    sys.removal_queue.push(RemovalEntry {
        spawn_tick: 0,
        id: ChunkId(99),
    });
    let mut w = DetWriter::new();
    sys.save(&mut w);
    let bytes = w.into_bytes().expect("snapshot bytes");
    let mut r = DetReader::new(&bytes, DetReadLimits::default()).expect("reader");
    assert!(DebrisSystem::load(&mut r).is_err());
}

#[test]
fn snapshot_refuses_static_rigid_body_reference() -> Result<(), DetStateError> {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    let body_id = sys
        .world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::cuboid(0.2, 0.2, 0.2)),
        ))
        .expect("static body");
    sys.next_chunk_id = 2;
    sys.chunks.push(ChunkRecord {
        id: ChunkId(1),
        spawn_tick: 0,
        age_ticks: 0,
        age_s: 0.0,
        lifetime_s: 0.0,
        state: ChunkState::Rigid {
            body_id,
            half_height: 0.2,
            quantized: None,
        },
    });
    sys.removal_queue.push(RemovalEntry {
        spawn_tick: 0,
        id: ChunkId(1),
    });
    let mut w = DetWriter::new();
    sys.save(&mut w);
    let bytes = w.into_bytes()?;
    let mut r = DetReader::new(&bytes, DetReadLimits::default())?;
    assert!(DebrisSystem::load(&mut r).is_err());
    Ok(())
}
