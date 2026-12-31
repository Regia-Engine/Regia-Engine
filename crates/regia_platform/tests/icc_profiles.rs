// SPDX-License-Identifier: MPL-2.0
//! Installed ICC profile discovery (ADR-16019): a folder scan finds well-formed profiles and
//! refuses files whose header does not identify them. The fixture profiles are built here.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_platform::icc::{IccClass, IccError, IccHeader, profile_id, scan_icc_dirs};
use regia_test_utils::unique_temp_dir;

/// A display RGB profile: the header and one `desc` tag holding `name`, padded.
fn fixture(name: &str) -> Vec<u8> {
    let mut p = vec![0u8; 128];
    p[8..12].copy_from_slice(&[4, 0x30, 0, 0]);
    p[12..16].copy_from_slice(b"mntr");
    p[16..20].copy_from_slice(b"RGB ");
    p[20..24].copy_from_slice(b"XYZ ");
    p[36..40].copy_from_slice(b"acsp");
    p.extend(1u32.to_be_bytes());
    p.extend(b"desc");
    p.extend(144u32.to_be_bytes());
    // `mluc`: one en-US record of UTF-16BE text.
    let text: Vec<u8> = name.encode_utf16().flat_map(u16::to_be_bytes).collect();
    p.extend((28 + text.len() as u32).to_be_bytes());
    p.extend(b"mluc\0\0\0\0");
    p.extend(1u32.to_be_bytes());
    p.extend(12u32.to_be_bytes());
    p.extend(b"enUS");
    p.extend((text.len() as u32).to_be_bytes());
    p.extend(28u32.to_be_bytes());
    p.extend(text);
    while !p.len().is_multiple_of(4) {
        p.push(0);
    }
    let size = p.len() as u32;
    p[0..4].copy_from_slice(&size.to_be_bytes());
    p
}

fn with_id(mut p: Vec<u8>) -> Vec<u8> {
    let id = profile_id(&p).expect("long enough");
    p[84..100].copy_from_slice(&id);
    p
}

#[test]
fn a_scan_finds_the_fixture_and_rejects_bad_signature_and_size() {
    let dir = unique_temp_dir("icc_scan");
    let write = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).expect("write");
    write("wide.icc", &with_id(fixture("Wide Display")));
    std::fs::create_dir(dir.join("vendor")).expect("mkdir");
    write("vendor/plain.ICM", &fixture("Plain Display"));

    let mut bad_sig = fixture("Bad signature");
    bad_sig[36..40].copy_from_slice(b"nope");
    write("bad_signature.icc", &bad_sig);
    let mut bad_size = fixture("Bad size");
    bad_size.extend([0; 8]);
    write("bad_size.icc", &bad_size);
    let mut bad_id = with_id(fixture("Bad id"));
    *bad_id.last_mut().unwrap() ^= 1;
    write("bad_id.icc", &bad_id);
    write("short.icc", &[0; 40]);
    write("notes.txt", b"not a profile");

    let scan = scan_icc_dirs(&[dir.clone(), dir.join("missing")]);
    let found: Vec<_> = scan
        .profiles
        .iter()
        .map(|p| (p.name.as_str(), p.header.class, p.id_checked))
        .collect();
    assert_eq!(
        found,
        [
            ("Plain Display", IccClass::Display, false),
            ("Wide Display", IccClass::Display, true),
        ]
    );
    let mut refused: Vec<_> = scan
        .rejected
        .iter()
        .map(|r| (r.path.file_name().unwrap().to_str().unwrap(), r.error.code()))
        .collect();
    refused.sort_unstable();
    assert_eq!(
        refused,
        [
            ("bad_id.icc", "profile_id_mismatch"),
            ("bad_signature.icc", "bad_signature"),
            ("bad_size.icc", "size_mismatch"),
            ("short.icc", "too_short"),
        ]
    );
    assert!(!scan.truncated);
}

#[test]
fn copies_of_one_profile_are_listed_once() {
    let dir = unique_temp_dir("icc_copies");
    let bytes = fixture("Twice");
    std::fs::write(dir.join("a.icc"), &bytes).expect("write");
    std::fs::write(dir.join("b.icc"), with_id(bytes)).expect("write");
    // The same folder twice is read once too.
    let scan = scan_icc_dirs(&[dir.clone(), dir.clone()]);
    assert_eq!(scan.profiles.len(), 1, "{:?}", scan.profiles);
    assert_eq!(scan.duplicates, 1);
}

#[test]
fn the_header_parser_reads_the_fields_and_names_the_fault() {
    let p = fixture("Fields");
    let h = IccHeader::parse(&p).expect("header");
    assert_eq!((h.size as usize, h.version), (p.len(), [4, 3]));
    assert_eq!((&h.color_space, &h.pcs), (b"RGB ", b"XYZ "));
    let mut wrong = p.clone();
    wrong[0..4].copy_from_slice(&7u32.to_be_bytes());
    assert_eq!(
        IccHeader::parse(&wrong),
        Err(IccError::SizeMismatch {
            header: 7,
            actual: p.len() as u64
        })
    );
}

/// The ICC.1 profile ID zeroes the flags, the rendering intent and the ID itself. The expected
/// value is the MD5 of 160 zero bytes with only the size field set, computed outside this code.
#[test]
fn the_profile_id_ignores_the_fields_icc_1_excludes() {
    let mut p = vec![0u8; 160];
    p[3] = 160;
    let want = profile_id(&p).expect("id");
    assert_eq!(hex(&want), "ba7e2968752fbc4921249cf1e2332008");
    for at in [44, 47, 64, 67, 84, 99] {
        p[at] = 0xAB;
    }
    assert_eq!(profile_id(&p), Some(want));
    p[100] = 1;
    assert_ne!(profile_id(&p), Some(want));
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The machine's own folders: whatever is there, every listed profile passed the check.
#[test]
fn the_installed_scan_lists_only_checked_profiles() {
    let scan = regia_platform::icc::installed_icc_profiles();
    for p in &scan.profiles {
        assert!(p.header.size >= 128 && !p.name.is_empty(), "{p:?}");
    }
}
