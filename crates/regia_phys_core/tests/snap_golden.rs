// SPDX-License-Identifier: MPL-2.0
//! Strict goldens for the snapshot codec and the slot arena.
//!
//! Each scenario encodes a fixed, seeded sequence and folds the bytes with FNV-1a. The words are
//! locked: every supported target (x86-64, aarch64, any OS) must print the same lines, because a
//! snapshot written on one target is read on another. The inputs come from a local splitmix64, so
//! the words depend on this crate only.

use regia_phys_core::arena::{Arena, EntityId, SlotChange};
use regia_phys_core::snap::{self, Codec, Reader, Writer};
use regia_phys_core::types::{Basis3, BasisPose, Collider, ColliderShape, Vec3};

/// splitmix64: integer-only, the same on every target.
struct Mix64(u64);

impl Mix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn u32(&mut self) -> u32 {
        (self.next() >> 32) as u32
    }
    /// A finite float from raw bits (subnormals, zeros of both signs and large magnitudes
    /// included); a non-finite pattern has its exponent cleared.
    fn f32(&mut self) -> f32 {
        let bits = self.u32();
        let f = f32::from_bits(bits);
        if f.is_finite() {
            f
        } else {
            f32::from_bits(bits & 0x807f_ffff)
        }
    }
    fn vec3(&mut self) -> Vec3 {
        Vec3::new(self.f32(), self.f32(), self.f32())
    }
    fn collider(&mut self) -> Collider {
        let shape = match self.u32() % 4 {
            0 => ColliderShape::None,
            1 => ColliderShape::Sphere { radius: self.f32() },
            2 => ColliderShape::Box {
                centre: [self.f32(), self.f32(), self.f32()],
                half: [self.f32(), self.f32(), self.f32()],
            },
            _ => ColliderShape::Hull {
                centre: [self.f32(), self.f32(), self.f32()],
                radius: self.f32(),
                wall: self.f32(),
            },
        };
        Collider {
            shape,
            mass: self.f32(),
        }
    }
    fn transform(&mut self) -> BasisPose {
        BasisPose {
            position: self.vec3(),
            rotation: Basis3 {
                right: self.vec3(),
                up: self.vec3(),
                front: self.vec3(),
            },
        }
    }
}

/// Every field writer, 4000 times over, in a seeded order.
fn field_stream() -> Vec<u8> {
    let mut m = Mix64(u64::from_le_bytes(*b"RGSNFLD1"));
    let mut w = Writer::new();
    for _ in 0..4000 {
        match m.u32() % 13 {
            0 => w.put_u8(m.u32() as u8),
            1 => w.put_u32(m.u32()),
            2 => w.put_u64(m.next()),
            3 => w.put_i32(m.u32() as i32),
            4 => w.put_f32(m.f32()),
            5 => w.put_flag(m.u32() & 1 == 1),
            6 => w.put_opt_f32((m.u32() & 1 == 1).then(|| m.f32())),
            7 => w.put_opt_i32((m.u32() & 1 == 1).then(|| m.u32() as i32)),
            8 => {
                let n = (m.u32() % 12) as usize;
                let s: String = (0..n).map(|_| char::from(b'a' + (m.u32() % 26) as u8)).collect();
                w.put_str(&s);
            }
            9 => w.put_vec3(m.vec3()),
            10 => w.put_opt_id((m.u32() & 1 == 1).then(|| EntityId {
                index: m.u32(),
                generation: m.u32(),
            })),
            11 => m.transform().encode(&mut w),
            _ => m.collider().encode(&mut w),
        }
    }
    w.finish().unwrap_or_default()
}

/// A seeded run of inserts, removals and planned spawns, then the slot block with a collider and
/// transform per body.
fn arena_block() -> Vec<u8> {
    let mut m = Mix64(u64::from_le_bytes(*b"RGSNARN1"));
    let mut arena: Arena<(BasisPose, Collider)> = Arena::new();
    let mut live: Vec<EntityId> = Vec::new();
    for step in 0..6000u32 {
        match m.u32() % 5 {
            0..=2 => {
                if let Ok(id) = arena.insert((m.transform(), m.collider())) {
                    live.push(id);
                }
            }
            3 if !live.is_empty() => {
                let id = live.swap_remove((m.u32() as usize) % live.len());
                arena.remove(id);
            }
            _ => {
                let changes = [SlotChange::Spawn, SlotChange::Spawn, SlotChange::Spawn];
                let mut plan = arena.spawn_plan();
                let predicted: Vec<Option<EntityId>> = changes.iter().map(|c| plan.push(*c)).collect();
                for p in predicted.into_iter().flatten() {
                    if let Ok(id) = arena.insert((BasisPose::IDENTITY, Collider::NONE)) {
                        assert_eq!(id, p, "step {step}: the plan predicts the insert");
                        live.push(id);
                    }
                }
            }
        }
    }
    let mut w = Writer::new();
    arena.encode(&mut w, |w, (t, c)| {
        t.encode(w);
        c.encode(w);
    });
    let bytes = w.finish().unwrap_or_default();
    let back = Arena::decode(&mut Reader::new(&bytes), 1 << 16, |r| {
        Ok((BasisPose::decode(r)?, Collider::decode(r)?))
    });
    assert_eq!(
        back.as_ref().ok(),
        Some(&arena),
        "the block decodes to the arena it encodes"
    );
    bytes
}

/// Prints the scenario's word and length as one report line (visible with `--nocapture`) and
/// checks them against the locked ones.
fn check(name: &str, bytes: &[u8], locked: (u64, usize)) {
    let got = (snap::fnv1a(bytes), bytes.len());
    println!("golden {name}: 0x{:016x} len {}", got.0, got.1);
    assert_eq!(got, locked, "{name}: the snapshot bytes moved");
}

#[test]
fn field_stream_golden() {
    check("field_stream", &field_stream(), (0xfaec_95bc_a6ae_0507, 35958));
}

#[test]
fn arena_block_golden() {
    check("arena_block", &arena_block(), (0xd624_d382_1c20_9c57, 381_745));
}

#[test]
fn fnv1a_reference_vectors() {
    // The published FNV-1a 64 test vectors.
    assert_eq!(snap::fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(snap::fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(snap::fnv1a(b"foobar"), 0x8594_4171_f739_67e8);
    assert_eq!(
        snap::fnv1a_extend(snap::fnv1a(b"foo"), b"bar"),
        snap::fnv1a(b"foobar")
    );
}
