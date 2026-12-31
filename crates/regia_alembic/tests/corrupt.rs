// SPDX-License-Identifier: MPL-2.0
//! Truncated and damaged archives give errors, and never a panic, an endless read or a huge allocation.
#![allow(clippy::unwrap_used)]

mod common;

use std::io::Cursor;

use common::{open, read_all, scene_of, write};
use regia_alembic::{ArchiveReader, ArchiveWriter, Error, ObjectId, ReadLimits, TimeSamplingId};

#[test]
fn every_truncation_is_an_error() {
    let file = scene_of(2);
    read_all(&file).unwrap();
    for len in 0..file.len() {
        assert!(read_all(&file[..len]).is_err(), "{len} of {} bytes", file.len());
    }
}

/// Some damage goes unnoticed, for example in a position or a name, so only the absence of panics is checked.
#[test]
fn every_damaged_byte_is_survived() {
    let mut file = scene_of(2);
    let mut errors = 0;
    for at in 0..file.len() {
        let original = file[at];
        for damaged in [0, 0xff, original ^ 1, original ^ 0x80] {
            file[at] = damaged;
            errors += usize::from(read_all(&file).is_err());
        }
        file[at] = original;
    }
    assert!(
        errors > file.len() / 4,
        "only {errors} errors in {} bytes",
        file.len()
    );
}

/// Replaces every aligned word with references to other records, which makes cycles and shared groups.
#[test]
fn every_misdirected_reference_is_survived() {
    let mut file = scene_of(1);
    let root = file[8..16].try_into().map(u64::from_le_bytes).unwrap();
    let words = [root, root | 1 << 63, 16, 16 | 1 << 63, u64::MAX, u64::MAX >> 1, 0];
    for at in 8..file.len() - 8 {
        let original: [u8; 8] = file[at..at + 8].try_into().unwrap();
        for word in words.into_iter().chain([at as u64, at as u64 - 8]) {
            file[at..at + 8].copy_from_slice(&word.to_le_bytes());
            let _ = read_all(&file);
        }
        file[at..at + 8].copy_from_slice(&original);
    }
}

#[test]
fn a_hierarchy_that_contains_itself_is_an_error() {
    let file = write(|archive| {
        let parent = archive
            .add_xform(ObjectId::ROOT, "a", TimeSamplingId::STATIC)
            .unwrap();
        archive.add_xform(parent, "b", TimeSamplingId::STATIC).unwrap();
    });
    let word = |at: usize| file[at..at + 8].try_into().map(u64::from_le_bytes).unwrap();
    let root = word(8) as usize;
    // The third child of the root group is the top object, whose second child is `/a`, whose second child is `/a/b`.
    let top = word(root + 8 + 16) as usize;
    let a = word(top + 8 + 8) as usize;
    let mut cycle = file.clone();
    cycle[a + 16..a + 24].copy_from_slice(&(a as u64).to_le_bytes());
    assert!(matches!(
        read_all(&cycle),
        Err(Error::Corrupt(_) | Error::LimitExceeded { .. })
    ));
}

#[test]
fn limits_are_enforced() {
    let file = write(|archive| {
        let mut parent = ObjectId::ROOT;
        for _ in 0..10 {
            parent = archive.add_xform(parent, "x", TimeSamplingId::STATIC).unwrap();
        }
        archive.write_xform(parent, &common::xform(1)).unwrap();
    });
    let read = |limits| ArchiveReader::with_limits(Cursor::new(&file), limits).map(drop);
    let exact = ReadLimits {
        max_objects: 10,
        max_properties: 5,
        max_depth: 10,
    };
    read(exact).unwrap();
    let smaller = [
        ReadLimits {
            max_objects: 9,
            ..exact
        },
        ReadLimits {
            max_properties: 4,
            ..exact
        },
        ReadLimits {
            max_depth: 9,
            ..exact
        },
    ];
    for limits in smaller {
        assert!(
            matches!(read(limits), Err(Error::LimitExceeded { .. })),
            "{limits:?}"
        );
    }
}

#[test]
fn the_deepest_hierarchy_written_can_be_read() {
    let mut archive = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    let mut parent = ObjectId::ROOT;
    let mut depth = 0;
    let error = loop {
        match archive.add_xform(parent, "x", TimeSamplingId::STATIC) {
            Ok(child) => parent = child,
            Err(error) => break error,
        }
        depth += 1;
    };
    assert!(matches!(error, Error::TooDeep { limit } if limit == depth));
    let archive = open(archive.finish().unwrap().into_inner());
    assert_eq!(archive.objects().count(), depth + 1);
}

#[test]
fn an_unfinished_archive_is_refused() {
    let mut file = Cursor::new(Vec::new());
    let mut archive = ArchiveWriter::new(&mut file).unwrap();
    archive
        .add_xform(ObjectId::ROOT, "x", TimeSamplingId::STATIC)
        .unwrap();
    drop(archive);
    assert!(matches!(ArchiveReader::new(file), Err(Error::Incomplete)));
}
