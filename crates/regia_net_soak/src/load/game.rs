// SPDX-License-Identifier: MPL-2.0
//! The load game: an army of units the server simulates and replicates, steered by the players'
//! inputs. The point is realistic load (per-tick inputs in, a state stream out to every client), not
//! gameplay.
//!
//! Each tick the server sends every client one unreliable snapshot holding the next
//! `units_per_tick` units in a rotating window, so a 200-unit army refreshes every
//! `ceil(200 / units_per_tick)` ticks and the datagram stays under one MTU.

use std::collections::BTreeMap;

use regia_net::prelude::*;

/// The game id both ends of a load test carry.
pub const LOAD_GAME_ID: &str = "regia.net_load";
/// Snapshot magic: the first two bytes of every snapshot message.
pub const SNAPSHOT_MAGIC: u16 = 0x4c53;
/// Bytes per unit in a snapshot: x, y and owner, each a `u16`.
pub const UNIT_BYTES: usize = 6;
/// Bytes of the snapshot header: magic, tick, army size, window start, window length.
pub const SNAPSHOT_HEADER_BYTES: usize = 2 + 8 + 2 + 2 + 2;
/// Most units one snapshot carries (keeps the datagram under a 1200-byte payload).
pub const MAX_UNITS_PER_SNAPSHOT: usize = 180;
/// World units a unit moves per tick per input step.
const SPEED: i32 = 24;

/// The load game: messages are snapshot bytes, inputs are [`LoadInput`], joins carry nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadGame;

impl NetGame for LoadGame {
    type Message = Vec<u8>;
    type Input = LoadInput;
    type JoinData = ();
    const GAME_ID: &'static str = LOAD_GAME_ID;
    const PROTOCOL_VERSION: u32 = 1;
}

/// One bot's input for one tick: a move direction and a button mask.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoadInput {
    /// Horizontal step, -1, 0 or 1 (larger values are clamped by the simulation).
    pub dx: i8,
    /// Vertical step, -1, 0 or 1.
    pub dy: i8,
    /// Button bits (the simulation ignores them; they give the input realistic width).
    pub buttons: u8,
}

impl NetCodec for LoadInput {
    fn encode(&self, w: &mut WireWriter) {
        w.u8(self.dx.to_le_bytes()[0]);
        w.u8(self.dy.to_le_bytes()[0]);
        w.u8(self.buttons);
    }

    fn decode(r: &mut WireReader<'_>) -> Result<Self, WireError> {
        Ok(Self {
            dx: i8::from_le_bytes([r.u8()?]),
            dy: i8::from_le_bytes([r.u8()?]),
            buttons: r.u8()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unit {
    x: u16,
    y: u16,
    /// Owning peer id; 0 while nobody owns it.
    owner: u32,
}

/// The replicated army: units on a `u16` grid, each owned by one connected peer (round robin) and
/// moved by that peer's input.
#[derive(Debug, Clone)]
pub struct Army {
    units: Vec<Unit>,
    cursor: usize,
    units_per_tick: usize,
}

impl Army {
    /// An army of `count` units on a square grid; each snapshot carries `units_per_tick` units
    /// (clamped to 1..=[`MAX_UNITS_PER_SNAPSHOT`] and to the army size).
    pub fn new(count: usize, units_per_tick: usize) -> Self {
        let side = (count as f64).sqrt().ceil().max(1.0) as usize;
        let spacing = (u16::MAX as usize / (side + 1)).max(1);
        let units = (0..count)
            .map(|i| Unit {
                x: u16::try_from((i % side + 1) * spacing).unwrap_or(u16::MAX),
                y: u16::try_from((i / side + 1) * spacing).unwrap_or(u16::MAX),
                owner: 0,
            })
            .collect();
        Self {
            units,
            cursor: 0,
            units_per_tick: units_per_tick.clamp(1, MAX_UNITS_PER_SNAPSHOT).min(count.max(1)),
        }
    }

    /// Units in the army.
    pub fn len(&self) -> usize {
        self.units.len()
    }

    /// True when the army has no units.
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Hands the units out to `peers` round robin (unit `i` to `peers[i % peers.len()]`); with no
    /// peers every unit is unowned.
    pub fn assign(&mut self, peers: &[PeerId]) {
        for (i, unit) in self.units.iter_mut().enumerate() {
            unit.owner = if peers.is_empty() {
                0
            } else {
                peers[i % peers.len()].0
            };
        }
    }

    /// One simulation tick: each owned unit moves by its owner's input of this tick (a peer
    /// without an input this tick holds still); unowned units drift on a fixed pattern.
    pub fn step(&mut self, tick: u64, inputs: &TickInputs<LoadInput>) {
        let by_peer: BTreeMap<u32, LoadInput> = inputs.iter().map(|(p, i)| (p.0, *i)).collect();
        for (i, unit) in self.units.iter_mut().enumerate() {
            let (dx, dy) = if unit.owner == 0 {
                let phase = (tick / 30 + i as u64) % 4;
                [(1, 0), (0, 1), (-1, 0), (0, -1)][phase as usize]
            } else if let Some(input) = by_peer.get(&unit.owner) {
                (i32::from(input.dx.clamp(-1, 1)), i32::from(input.dy.clamp(-1, 1)))
            } else {
                (0, 0)
            };
            unit.x = move_axis(unit.x, dx);
            unit.y = move_axis(unit.y, dy);
        }
    }

    /// The next snapshot: the header, then the next window of units; the window advances.
    pub fn snapshot(&mut self, tick: u64) -> Vec<u8> {
        let total = self.units.len();
        let count = self.units_per_tick.min(total);
        let first = if total == 0 { 0 } else { self.cursor % total };
        let mut w = WireWriter::with_capacity(SNAPSHOT_HEADER_BYTES + count * UNIT_BYTES);
        w.u16(SNAPSHOT_MAGIC);
        w.u64(tick);
        w.u16(u16::try_from(total).unwrap_or(u16::MAX));
        w.u16(u16::try_from(first).unwrap_or(u16::MAX));
        w.u16(u16::try_from(count).unwrap_or(u16::MAX));
        for k in 0..count {
            let unit = self.units[(first + k) % total];
            w.u16(unit.x);
            w.u16(unit.y);
            w.u16(u16::try_from(unit.owner).unwrap_or(u16::MAX));
        }
        if total > 0 {
            self.cursor = (first + count) % total;
        }
        w.finish()
    }
}

fn move_axis(v: u16, d: i32) -> u16 {
    let next = i32::from(v) + d * SPEED;
    u16::try_from(next.clamp(0, i32::from(u16::MAX))).unwrap_or(v)
}

/// The header of a snapshot, as a client reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotHeader {
    /// The server tick the snapshot is for.
    pub tick: u64,
    /// Units in the army.
    pub total: u16,
    /// Index of the first unit in the window.
    pub first: u16,
    /// Units in the window.
    pub count: u16,
}

/// Reads a snapshot's header and checks its length; `None` for anything else.
pub fn decode_snapshot(bytes: &[u8]) -> Option<SnapshotHeader> {
    let mut r = WireReader::new(bytes);
    if r.u16().ok()? != SNAPSHOT_MAGIC {
        return None;
    }
    let header = SnapshotHeader {
        tick: r.u64().ok()?,
        total: r.u16().ok()?,
        first: r.u16().ok()?,
        count: r.u16().ok()?,
    };
    (bytes.len() == SNAPSHOT_HEADER_BYTES + usize::from(header.count) * UNIT_BYTES).then_some(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_round_trips() {
        let input = LoadInput {
            dx: -1,
            dy: 1,
            buttons: 0b101,
        };
        let mut w = WireWriter::with_capacity(3);
        input.encode(&mut w);
        let bytes = w.finish();
        let mut r = WireReader::new(&bytes);
        assert_eq!(LoadInput::decode(&mut r).ok(), Some(input));
    }

    #[test]
    fn snapshots_rotate_through_the_army_under_one_mtu() {
        let mut army = Army::new(200, 64);
        let mut seen = Vec::new();
        for tick in 0..4 {
            let bytes = army.snapshot(tick);
            assert!(bytes.len() <= 1200, "{}", bytes.len());
            let header = decode_snapshot(&bytes).expect("a snapshot");
            assert_eq!((header.tick, header.total, header.count), (tick, 200, 64));
            seen.push(header.first);
        }
        assert_eq!(seen, vec![0, 64, 128, 192]);
        assert!(decode_snapshot(&[1, 2, 3]).is_none());
    }

    #[test]
    fn owned_units_follow_their_owner_and_others_hold() {
        let mut army = Army::new(4, 4);
        army.assign(&[PeerId(1), PeerId(2)]);
        let before = army.units.clone();
        let mut inputs = TickInputs::new();
        inputs.insert(
            PeerId(1),
            LoadInput {
                dx: 1,
                dy: 0,
                buttons: 0,
            },
        );
        army.step(0, &inputs);
        assert_eq!(army.units[0].x, before[0].x + SPEED as u16);
        assert_eq!(army.units[2].x, before[2].x + SPEED as u16);
        assert_eq!(army.units[1], before[1], "peer 2 sent no input: its units hold");
        army.assign(&[]);
        assert!(army.units.iter().all(|u| u.owner == 0));
    }
}
