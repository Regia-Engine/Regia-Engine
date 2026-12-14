// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cell::Cell;
use std::rc::Rc;

use super::*;
use crate::snap::fnv1a;
use crate::{BodyDef, BodyType, Shape, ShapeDef, WorldDef};

#[test]
fn writer_is_fnv1a_64_over_little_endian_bytes() {
    // Published FNV-1a 64 vectors: "" and "a" and "foobar".
    let mut w = DigestWriter::new(FNV_OFFSET, FloatRule::Canonical);
    assert_eq!(w.finish(), 0xcbf2_9ce4_8422_2325);
    w.bytes(b"a");
    assert_eq!(w.finish(), 0xaf63_dc4c_8601_ec8c);
    let mut w = DigestWriter::new(FNV_OFFSET, FloatRule::Canonical);
    w.bytes(b"foobar");
    assert_eq!(w.finish(), 0x8594_4171_f739_67e8);

    let mut w = DigestWriter::new(FNV_OFFSET, FloatRule::Canonical);
    w.u16(0x0201);
    w.u32(0x0605_0403);
    w.u64(0x0e0d_0c0b_0a09_0807);
    w.i32(-1);
    w.bool(true);
    let mut bytes = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14];
    bytes.extend_from_slice(&[0xff; 4]);
    bytes.push(1);
    assert_eq!(w.finish(), fnv1a(&bytes));
}

#[test]
fn floats_feed_canonical_bits_unless_raw() {
    let feed = |rule, v: f32| {
        let mut w = DigestWriter::new(FNV_OFFSET, rule);
        w.f32(v);
        w.finish()
    };
    let c = FloatRule::Canonical;
    assert_eq!(feed(c, -0.0), feed(c, 0.0));
    assert_eq!(
        feed(c, f32::from_bits(0xffc0_0001)),
        fnv1a(&0x7fc0_0000u32.to_le_bytes())
    );
    assert_eq!(feed(c, 1.5), fnv1a(&1.5f32.to_bits().to_le_bytes()));
    assert_ne!(feed(FloatRule::Raw, -0.0), feed(FloatRule::Raw, 0.0));

    let mut a = DigestWriter::new(FNV_OFFSET, c);
    a.transform(Transform::new(Vec3::new(1.0, 2.0, 3.0), Quaternion::IDENTITY));
    let mut b = DigestWriter::new(FNV_OFFSET, c);
    for v in [1.0f32, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0] {
        b.f32(v);
    }
    assert_eq!(a.finish(), b.finish());
}

#[test]
fn no_writer_means_no_work() {
    let hook: DigestHook<[u32]> = DigestHook::default();
    let touched = Cell::new(false);
    let ids = std::iter::from_fn(|| {
        touched.set(true);
        None
    });
    assert_eq!(hook.digest(&[1, 2][..], ids).unwrap(), None);
    assert!(!touched.get());
    assert!(!hook.is_registered());
}

#[test]
fn ids_must_strictly_ascend_and_are_fed_before_fields() {
    let mut hook: DigestHook<[u32]> = DigestHook::default();
    hook.register(|id, v: &[u32], w| w.u32(v[id as usize]));
    let v = [10u32, 20, 30];
    assert_eq!(
        hook.digest(&v[..], [0u64, 2, 1]).unwrap_err(),
        DigestError::UnorderedIds { previous: 2, id: 1 }
    );
    assert_eq!(
        hook.digest(&v[..], [1u64, 1]).unwrap_err().code(),
        "unordered_ids"
    );
    let got = hook.digest(&v[..], [0u64, 2]).unwrap().unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.extend_from_slice(&10u32.to_le_bytes());
    bytes.extend_from_slice(&2u64.to_le_bytes());
    bytes.extend_from_slice(&30u32.to_le_bytes());
    assert_eq!(got, fnv1a(&bytes));
    assert_eq!(hook.digest(&v[..], []).unwrap(), Some(FNV_OFFSET));
}

#[test]
fn id_width_and_offset_basis_are_settings() {
    let v = [7u32];
    let mut narrow: DigestHook<[u32]> = DigestHook::new(DigestSettings {
        ids: DigestIds::U32,
        ..DigestSettings::default()
    });
    narrow.register(|id, v: &[u32], w| w.u32(v[id as usize]));
    let mut bytes = 0u32.to_le_bytes().to_vec();
    bytes.extend_from_slice(&7u32.to_le_bytes());
    assert_eq!(narrow.digest(&v[..], [0u64]).unwrap(), Some(fnv1a(&bytes)));
    assert_eq!(
        narrow.digest(&v[..], [1u64 << 32]).unwrap_err(),
        DigestError::IdTooWide { id: 1 << 32 }
    );

    let mut omit: DigestHook<[u32]> = DigestHook::new(DigestSettings {
        ids: DigestIds::Omit,
        offset_basis: 12345,
        ..DigestSettings::default()
    });
    omit.register(|id, v: &[u32], w| w.u32(v[id as usize]));
    let mut w = DigestWriter::new(12345, FloatRule::Canonical);
    w.u32(7);
    assert_eq!(omit.digest(&v[..], [0u64]).unwrap(), Some(w.finish()));
    omit.unregister();
    assert_eq!(omit.digest(&v[..], [0u64]).unwrap(), None);
}

#[test]
fn world_digest_walks_bodies_in_index_order_and_ignores_the_state_hash() {
    let mut world = World::new(WorldDef::default());
    for i in 0..3 {
        let def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(i as f32, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        world.create_body(&def).unwrap();
    }
    let calls = Rc::new(Cell::new(0u32));
    let seen = Rc::clone(&calls);
    let mut hook: DigestHook<World> = DigestHook::default();
    hook.register(move |id, world: &World, w| {
        seen.set(seen.get() + 1);
        if let Some(body) = world.body_at(id) {
            w.vec3(world.position(body));
        }
    });
    let before = crate::hash::StateHash::state_hash(&world);
    let d = hook.digest_world(&world).unwrap().unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(crate::hash::StateHash::state_hash(&world), before);

    let mut w = DigestWriter::new(FNV_OFFSET, FloatRule::Canonical);
    for i in 0..3u64 {
        w.u64(i);
        w.vec3(Vec3::new(i as f32, 2.0, 0.0));
    }
    assert_eq!(d, w.finish());
    assert!(world.body_at(3).is_none());
    assert_eq!(world.body_at(2).map(|b| b.index()), Some(2));
}
