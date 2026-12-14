// SPDX-License-Identifier: MPL-2.0

#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::hash::StateHash;

#[derive(Debug, Clone, PartialEq)]
struct Probe {
    pos: [f32; 3],
    n: u32,
}

impl DetState for Probe {
    const STATE_TAG: [u8; 8] = *b"probe\0\0\0";
    const STATE_VERSION: u32 = 2;
    fn save(&self, w: &mut DetWriter) {
        for v in self.pos {
            w.f32(v);
        }
        w.u32(self.n);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            pos: [r.f32()?, r.f32()?, r.f32()?],
            n: r.u32()?,
        })
    }
}

fn probe() -> Probe {
    Probe {
        pos: [-0.0, f32::from_bits(0x7fc0_1234), 3.5],
        n: 9,
    }
}

fn sample(buf: &mut Vec<u8>) -> ContainerInfo {
    let mut game = GameBuffer::new(*b"game\0\0\0\0", 4);
    game.write(|w| w.u64(0xdead_beef)).unwrap();
    let mut c = ContainerWriter::begin(
        buf,
        ContainerHeader {
            game_version: 11,
            tick: 77,
        },
    );
    c.state(&probe());
    c.game_buffer(&game);
    c.bytes(*b"empty\0\0\0", 1, &[]);
    c.finish().unwrap()
}

#[test]
fn round_trip_keeps_raw_float_bits_and_header() {
    let mut buf = Vec::new();
    let info = sample(&mut buf);
    assert_eq!(info.bytes, buf.len());
    assert_eq!(info.sections, 3);
    let c = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(
        c.header(),
        ContainerHeader {
            game_version: 11,
            tick: 77
        }
    );
    assert_eq!(c.len(), 3);
    c.expect_game_version(11).unwrap();
    assert_eq!(c.expect_game_version(12).unwrap_err().code(), "bad_version");
    let back: Probe = c.require().unwrap();
    assert_eq!(back.pos.map(f32::to_bits), probe().pos.map(f32::to_bits));
    assert_eq!(back.n, 9);
    let g = c.game_buffer(*b"game\0\0\0\0").unwrap().unwrap();
    assert_eq!(g.version, 4);
    assert_eq!(g.read(DetReadLimits::DEFAULT, |r| r.u64()).unwrap(), 0xdead_beef);
    assert_eq!(c.section(*b"empty\0\0\0").unwrap().payload, &[] as &[u8]);
    assert!(c.game_buffer(*b"absent\0\0").unwrap().is_none());
    let tags: Vec<[u8; 8]> = c.sections().map(|s| s.tag).collect();
    assert_eq!(tags, [*b"probe\0\0\0", *b"game\0\0\0\0", *b"empty\0\0\0"]);
}

#[test]
fn same_states_give_same_bytes() {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    sample(&mut a);
    sample(&mut b);
    assert_eq!(a, b);
}

#[test]
fn the_callers_buffer_is_reused_without_growing() {
    let mut buf = Vec::new();
    sample(&mut buf);
    let cap = buf.capacity();
    let ptr = buf.as_ptr();
    for _ in 0..50 {
        sample(&mut buf);
        assert_eq!(buf.capacity(), cap);
        assert_eq!(buf.as_ptr(), ptr);
    }
}

#[test]
fn an_abandoned_or_failed_writer_leaves_an_empty_buffer_with_capacity() {
    let mut buf = Vec::with_capacity(4096);
    {
        let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
        c.state(&probe());
    }
    assert!(buf.is_empty());
    assert!(buf.capacity() >= 4096);

    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.state(&probe());
    c.state(&probe());
    assert!(c.contains(Probe::STATE_TAG));
    let err = c.finish().unwrap_err();
    assert_eq!(err.code(), "bad_value");
    assert!(err.to_string().contains("duplicate"), "{err}");
    assert!(buf.is_empty());
    assert!(buf.capacity() >= 4096);
}

#[test]
fn too_many_sections_is_length_limit() {
    let mut buf = Vec::new();
    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    for i in 0..=MAX_SECTIONS {
        let mut tag = [0u8; 8];
        tag[..4].copy_from_slice(&i.to_le_bytes());
        c.bytes(tag, 0, &[]);
    }
    assert_eq!(c.finish().unwrap_err().code(), "length_limit");
}

#[test]
fn a_missing_or_other_version_section_is_reported() {
    let mut buf = Vec::new();
    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.bytes(Probe::STATE_TAG, 1, &[0; 16]);
    c.finish().unwrap();
    let open = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    let err = open.state::<Probe>().unwrap_err();
    assert_eq!(
        err,
        DetStateError::BadVersion {
            found: 1,
            expected: 2
        }
    );

    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.bytes(Probe::STATE_TAG, 2, &[0; 17]);
    c.finish().unwrap();
    let open = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    assert_eq!(open.state::<Probe>().unwrap_err().code(), "trailing_bytes");

    let c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.finish().unwrap();
    let open = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    assert!(open.is_empty());
    assert_eq!(open.state::<Probe>().unwrap(), None);
    let err = open.require::<Probe>().unwrap_err();
    assert!(
        err.to_string().contains("missing container section probe"),
        "{err}"
    );
}

#[test]
fn header_damage_gets_its_own_code() {
    let mut buf = Vec::new();
    sample(&mut buf);
    let open = |b: &[u8]| Container::open_trusted(b, DetReadLimits::DEFAULT).map(|_| ());

    let mut bad = buf.clone();
    bad[0] = b'X';
    assert_eq!(open(&bad).unwrap_err().code(), "bad_tag");
    let mut bad = buf.clone();
    bad[4] = 2;
    assert_eq!(open(&bad).unwrap_err().code(), "bad_version");
    let mut bad = buf.clone();
    bad[12] = 1;
    assert_eq!(open(&bad).unwrap_err().code(), "bad_value");
    let mut bad = buf.clone();
    bad[COUNT_AT..COUNT_AT + 4].copy_from_slice(&(MAX_SECTIONS + 1).to_le_bytes());
    assert_eq!(open(&bad).unwrap_err().code(), "length_limit");
    let mut bad = buf.clone();
    bad[COUNT_AT..COUNT_AT + 4].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(open(&bad).unwrap_err().code(), "trailing_bytes");
    let mut bad = buf.clone();
    bad[COUNT_AT..COUNT_AT + 4].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(open(&bad).unwrap_err().code(), "truncated");

    let tiny = DetReadLimits {
        max_bytes: buf.len() - 1,
        max_len: 1 << 20,
    };
    assert_eq!(Container::open(&buf, tiny).unwrap_err().code(), "length_limit");
}

#[test]
fn a_duplicate_tag_in_the_bytes_is_refused() {
    let mut buf = Vec::new();
    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.bytes(*b"aaaaaaaa", 0, &[1]);
    c.bytes(*b"bbbbbbbb", 0, &[2]);
    c.finish().unwrap();
    let second = CONTAINER_HEADER_LEN + SECTION_HEADER_LEN + 1;
    buf[second..second + 8].copy_from_slice(b"aaaaaaaa");
    let err = Container::open_trusted(&buf, DetReadLimits::DEFAULT).unwrap_err();
    assert!(err.to_string().contains("duplicate"), "{err}");
}

#[test]
fn every_flipped_bit_is_caught_by_the_checksum() {
    let mut buf = Vec::new();
    sample(&mut buf);
    for byte in 0..buf.len() {
        for bit in 0..8 {
            let mut bad = buf.clone();
            bad[byte] ^= 1 << bit;
            assert!(
                Container::open(&bad, DetReadLimits::DEFAULT).is_err(),
                "byte {byte} bit {bit}"
            );
            // Unchecked open must never panic either, whatever it returns.
            if let Ok(c) = Container::open_trusted(&bad, DetReadLimits::DEFAULT) {
                let _ = c.state::<Probe>();
            }
        }
    }
}

#[test]
fn every_truncation_is_an_error_not_a_panic() {
    let mut buf = Vec::new();
    sample(&mut buf);
    for len in 0..buf.len() {
        assert!(
            Container::open(&buf[..len], DetReadLimits::DEFAULT).is_err(),
            "len {len}"
        );
        assert!(
            Container::open_trusted(&buf[..len], DetReadLimits::DEFAULT).is_err(),
            "len {len}"
        );
    }
    let mut longer = buf.clone();
    longer.push(0);
    assert!(Container::open(&longer, DetReadLimits::DEFAULT).is_err());
}

#[test]
fn layout_is_pinned() {
    let mut buf = Vec::new();
    let mut c = ContainerWriter::begin(
        &mut buf,
        ContainerHeader {
            game_version: 5,
            tick: 6,
        },
    );
    c.bytes(*b"tagtagt\0", 7, &[0xaa, 0xbb]);
    let info = c.finish().unwrap();
    let mut expect = Vec::new();
    expect.extend_from_slice(b"RGSC");
    expect.extend_from_slice(&1u32.to_le_bytes());
    expect.extend_from_slice(&5u32.to_le_bytes());
    expect.extend_from_slice(&0u32.to_le_bytes());
    expect.extend_from_slice(&6u64.to_le_bytes());
    expect.extend_from_slice(&1u32.to_le_bytes());
    expect.extend_from_slice(b"tagtagt\0");
    expect.extend_from_slice(&7u32.to_le_bytes());
    expect.extend_from_slice(&2u32.to_le_bytes());
    expect.extend_from_slice(&[0xaa, 0xbb]);
    assert_eq!(&buf[..expect.len()], &expect[..]);
    let mut mix = Mix::new(CONTAINER_HASH_TAG);
    mix.bytes(&expect);
    let sum = mix.finish();
    assert_eq!(info.checksum, sum);
    assert_eq!(&buf[expect.len()..], &sum.to_le_bytes());
    assert_eq!(
        buf.len(),
        CONTAINER_HEADER_LEN + SECTION_HEADER_LEN + 2 + CONTAINER_TRAILER_LEN
    );
}

#[test]
fn game_buffer_hash_covers_tag_version_and_bytes() {
    let mut a = GameBuffer::new(*b"g\0\0\0\0\0\0\0", 1);
    a.write(|w| w.u32(1)).unwrap();
    let base = a.state_hash();
    let mut b = a.clone();
    b.version = 2;
    assert_ne!(b.state_hash(), base);
    let mut b = a.clone();
    b.tag = *b"h\0\0\0\0\0\0\0";
    assert_ne!(b.state_hash(), base);
    let mut b = a.clone();
    b.write(|w| w.u32(2)).unwrap();
    assert_ne!(b.state_hash(), base);
    assert_eq!(a.clone().state_hash(), base);
}

#[test]
fn game_buffer_into_reuses_capacity_and_keeps_absent_untouched() {
    let mut buf = Vec::new();
    sample(&mut buf);
    let c = Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
    let mut g = GameBuffer::new(*b"game\0\0\0\0", 0);
    g.bytes.reserve(256);
    let cap = g.bytes.capacity();
    assert!(c.game_buffer_into(&mut g).unwrap());
    assert_eq!(g.bytes.capacity(), cap);
    assert_eq!(g.version, 4);
    let mut other = GameBuffer::new(*b"nope\0\0\0\0", 9);
    other.bytes.push(1);
    assert!(!c.game_buffer_into(&mut other).unwrap());
    assert_eq!((other.version, other.bytes.as_slice()), (9, &[1u8][..]));
}

#[test]
fn failed_and_abandoned_replacements_preserve_the_last_container() {
    let mut buf = Vec::new();
    sample(&mut buf);
    let before = buf.clone();
    {
        let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
        c.bytes(*b"changed!", 9, &[8; 31]);
    }
    assert_eq!(buf, before, "abandon must preserve the committed bytes");
    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.with(*b"changed!", 9, |w| {
        w.u64(123);
        w.fail(DetStateError::bad_value("payload failed"));
    });
    assert_eq!(c.finish().unwrap_err().code(), "bad_value");
    assert_eq!(buf, before, "failure must preserve the committed bytes");
    Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
}

#[test]
fn failed_game_buffer_replacement_preserves_the_previous_state() {
    let mut game = GameBuffer::new(*b"gamebits", 7);
    game.write(|w| w.f32(f32::from_bits(0x7fc0_1234))).unwrap();
    let before = game.clone();
    let hash = game.state_hash();
    assert_eq!(
        game.write(|w| {
            w.u32(999);
            w.fail(DetStateError::bad_value("payload failed"));
        })
        .unwrap_err()
        .code(),
        "bad_value"
    );
    assert_eq!(game, before);
    assert_eq!(game.state_hash(), hash);
}

#[test]
fn game_buffer_replacements_have_fresh_offsets_without_growth() {
    let mut game = GameBuffer::new(*b"gamebits", 1);
    let write = |w: &mut DetWriter| {
        assert_eq!(w.written(), 0);
        assert!(w.as_bytes().is_empty());
        assert!(w.clone().into_parts().0.is_empty());
        w.f32(-0.0);
        w.u64(123);
    };
    game.write(write).unwrap();
    let before = game.bytes.clone();
    let cap = game.bytes.capacity();
    let ptr = game.bytes.as_ptr();
    for _ in 0..32 {
        game.write(write).unwrap();
        assert_eq!(game.bytes, before);
        assert_eq!(game.bytes.capacity(), cap);
        assert_eq!(game.bytes.as_ptr(), ptr);
    }
}

#[test]
fn restored_world_counter_saturates_identically_in_both_modes() {
    use crate::{Mode, World, WorldDef};
    for mode in [Mode::Strict, Mode::Fast] {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        world.step_count = u64::MAX - 1;
        let mut bytes = Vec::new();
        let mut c = ContainerWriter::begin(
            &mut bytes,
            ContainerHeader {
                game_version: 1,
                tick: u64::MAX,
            },
        );
        c.state(&world);
        c.finish().unwrap();
        let mut restored: World = Container::open(&bytes, DetReadLimits::DEFAULT)
            .unwrap()
            .require()
            .unwrap();
        restored.set_mode(mode);
        world.step(0.0);
        restored.step(0.0);
        assert_eq!(world.step_count(), u64::MAX - 1);
        assert_eq!(restored.step_count(), u64::MAX - 1);
        assert_eq!(
            crate::state::to_bytes(&restored).unwrap(),
            crate::state::to_bytes(&world).unwrap()
        );
    }
}

#[test]
fn failed_container_replacement_preserves_the_last_container() {
    let mut buf = Vec::new();
    sample(&mut buf);
    let before = buf.clone();
    let mut c = ContainerWriter::begin(&mut buf, ContainerHeader::default());
    c.with(*b"changed!", 9, |w| {
        w.u64(123);
        w.fail(DetStateError::bad_value("payload failed"));
    });
    assert_eq!(c.finish().unwrap_err().code(), "bad_value");
    assert_eq!(buf, before);
    Container::open(&buf, DetReadLimits::DEFAULT).unwrap();
}
