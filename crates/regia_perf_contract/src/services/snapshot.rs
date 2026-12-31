// SPDX-License-Identifier: MPL-2.0
//! Service 9: snapshot encoding, one encoder per recipient.
//!
//! The authoritative state is built once per send and shared read-only. Every recipient owns a
//! [`SnapshotEncoder`] (its own baseline ring) and acknowledges the packet sent two sends earlier,
//! the steady state at 20 Hz with about 100 ms round trip. Encoders are independent, so the batch
//! item is one recipient; packets come back in recipient order and are digested byte for byte.

use glam::{Quat, Vec3};
use regia_net::model::{NetId, NetTick};
use regia_net::{
    EntitySnapshot, FieldDef, FieldKind, FieldValue, Seq, SnapshotEncoder, SnapshotSchema, WorldSnapshot,
};

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// Bytes per packet: 1 Mbit/s at 20 sends per second.
pub const BUDGET_BYTES: usize = 6250;

/// One entity's state.
#[derive(Debug, Clone, Copy)]
struct Entity {
    pos: Vec3,
    vel: Vec3,
    yaw: f32,
    hp: u16,
    flags: u8,
}

/// One recipient.
struct Recipient {
    encoder: SnapshotEncoder,
    sent: Vec<Seq>,
}

/// The snapshot workload.
pub struct Snapshot {
    entities: Vec<Entity>,
    recipients: Vec<Recipient>,
    rng: Rng,
}

/// Position, rotation, velocity, health and flags: a unit's replicated state.
fn schema() -> Result<SnapshotSchema, String> {
    SnapshotSchema::new(vec![
        FieldDef::new(
            "pos",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-1024.0),
                max: Vec3::splat(1024.0),
                bits: 18,
            },
        ),
        FieldDef::new("rot", FieldKind::QuatSmallestThree { bits: 10 }),
        FieldDef::new(
            "vel",
            FieldKind::Vec3Quantised {
                min: Vec3::splat(-64.0),
                max: Vec3::splat(64.0),
                bits: 12,
            },
        ),
        FieldDef::new("hp", FieldKind::U16),
        FieldDef::new("flags", FieldKind::U8),
    ])
    .map_err(|e| format!("snapshot schema: {e}"))
}

impl Snapshot {
    /// One entity per unit and per live shot, `shape.recipients` recipients.
    ///
    /// # Errors
    ///
    /// A message when the encoder rejects the schema.
    pub fn new(shape: &Shape, seed: u64) -> Result<Self, String> {
        let schema = schema()?;
        let mut rng = Rng::new(seed ^ 0x09);
        let entities = (0..shape.units + shape.shots)
            .map(|_| Entity {
                pos: Vec3::new(
                    rng.range(-800.0, 800.0),
                    rng.range(0.0, 40.0),
                    rng.range(-800.0, 800.0),
                ),
                vel: Vec3::new(rng.range(-8.0, 8.0), 0.0, rng.range(-8.0, 8.0)),
                yaw: rng.range(0.0, std::f32::consts::TAU),
                hp: 1000,
                flags: 0,
            })
            .collect();
        let recipients = (0..shape.recipients)
            .map(|_| Recipient {
                encoder: SnapshotEncoder::new(schema.clone()),
                sent: Vec::new(),
            })
            .collect();
        Ok(Snapshot {
            entities,
            recipients,
            rng,
        })
    }
}

impl Kernel for Snapshot {
    fn items(&self) -> usize {
        self.recipients.len()
    }

    fn step(&mut self, tick: u32, exec: Exec) -> Result<Digest, String> {
        let dt = 1.0 / 20.0;
        // About a third of the entities change per send; the rest delta to nothing.
        for e in &mut self.entities {
            if self.rng.below(3) == 0 {
                e.vel += Vec3::new(self.rng.range(-1.0, 1.0), 0.0, self.rng.range(-1.0, 1.0));
                e.pos += e.vel * dt;
                e.yaw += self.rng.range(-0.1, 0.1);
                e.hp = e.hp.saturating_sub(self.rng.below(3) as u16);
                e.flags ^= 1 << self.rng.below(8);
            }
        }
        let world = WorldSnapshot::new(
            self.entities
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    EntitySnapshot::new(
                        NetId(i as u32 + 1),
                        vec![
                            FieldValue::Vec3(e.pos),
                            FieldValue::Quat(Quat::from_rotation_y(e.yaw)),
                            FieldValue::Vec3(e.vel),
                            FieldValue::U16(e.hp),
                            FieldValue::U8(e.flags),
                        ],
                    )
                })
                .collect(),
        );
        // One recipient per task: an encoder is the unit of work.
        let exec = match exec {
            Exec::Parallel { .. } => Exec::Parallel { chunk: 1 },
            Exec::Serial => Exec::Serial,
        };
        let world = &world;
        let packets = ordered_map(&mut self.recipients, exec, |r, rec| {
            let ack = rec.sent.len().checked_sub(2).map(|i| rec.sent[i]);
            let seq = rec.encoder.next_seq();
            let packet = rec
                .encoder
                .encode(NetTick(tick), world, ack, BUDGET_BYTES)
                .map_err(|e| format!("recipient {r}: {e}"))?;
            rec.sent.push(seq);
            if rec.sent.len() > 8 {
                rec.sent.remove(0);
            }
            Ok::<Vec<u8>, String>(packet)
        });
        let mut digest = Digest::default();
        for packet in packets {
            let packet = packet?;
            digest.push(packet.len() as u64);
            for word in packet.chunks(8) {
                let mut bytes = [0u8; 8];
                bytes[..word.len()].copy_from_slice(word);
                digest.push(u64::from_le_bytes(bytes));
            }
        }
        Ok(digest)
    }
}
