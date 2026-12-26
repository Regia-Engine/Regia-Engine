// SPDX-License-Identifier: MPL-2.0
//! Signed `SHA256SUMS` tests: a good release verifies; a tampered file, a wrong signer, a changed sums file, a
//! legacy signature and a cut-short download are refused.

use std::sync::atomic::{AtomicU32, Ordering};

use super::test_signer::TestSigner;
use super::*;

const SEED_A: [u8; 32] = [7; 32];
const SEED_B: [u8; 32] = [9; 32];
const ID_A: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];
const ID_B: [u8; 8] = [8, 7, 6, 5, 4, 3, 2, 1];

/// A temporary folder removed on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("regia-update-sums-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap_or_else(|err| panic!("{err}"));
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn signer(seed: [u8; 32], id: [u8; 8]) -> (TestSigner, Signer) {
    let test = TestSigner::new(seed, id);
    let pinned = Signer::parse(&test.public_key()).unwrap_or_else(|err| panic!("{err}"));
    (test, pinned)
}

const ARCHIVE: &[u8] = b"release archive bytes";

fn sums_text() -> String {
    format!(
        "{}  regia-v9.9.9-linux-x86_64.tar.gz\n{} *regia-v9.9.9-windows-x64.zip\n",
        hex::encode(&digest::sha256(ARCHIVE)),
        hex::encode(&digest::sha256(b"windows archive"))
    )
}

#[test]
fn a_signed_release_verifies_and_its_file_matches() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    let signature = test.sign(sums.as_bytes(), "timestamp:0\tfile:SHA256SUMS\tversion:9.9.9");
    let signed = verify(sums.as_bytes(), &signature, std::slice::from_ref(&pinned))
        .unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(signed.entries().len(), 2);
    assert_eq!(signed.signer(), pinned.key_id());
    assert_eq!(
        signed.trusted_comment(),
        "timestamp:0\tfile:SHA256SUMS\tversion:9.9.9"
    );
    let dir = Scratch::new("good");
    let path = dir.0.join("regia-v9.9.9-linux-x86_64.tar.gz");
    std::fs::write(&path, ARCHIVE).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        signed.check_file("regia-v9.9.9-linux-x86_64.tar.gz", &path),
        Ok(ARCHIVE.len() as u64)
    );
}

#[test]
fn the_whole_pub_file_and_the_bare_line_both_parse() {
    let test = TestSigner::new(SEED_A, ID_A);
    let from_file = Signer::parse(&test.public_key_file()).unwrap_or_else(|err| panic!("{err}"));
    let from_line = Signer::parse(&test.public_key()).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(from_file.key_id(), from_line.key_id());
    assert_eq!(from_line.key_id(), format!("{:016X}", u64::from_le_bytes(ID_A)));
    for bad in ["", "not base64!", "RWQ=", "untrusted comment: x\n"] {
        assert_eq!(
            Signer::parse(bad).map_err(|err| err.code()).err(),
            Some("bad_key"),
            "{bad:?}"
        );
    }
}

#[test]
fn a_tampered_file_is_refused() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    let signature = test.sign(sums.as_bytes(), "file:SHA256SUMS");
    let signed = verify(sums.as_bytes(), &signature, &[pinned]).unwrap_or_else(|err| panic!("{err}"));
    let dir = Scratch::new("tampered");
    let path = dir.0.join("archive");
    let mut changed = ARCHIVE.to_vec();
    changed[3] ^= 0x01;
    std::fs::write(&path, &changed).unwrap_or_else(|err| panic!("{err}"));
    let err = signed
        .check_file("regia-v9.9.9-linux-x86_64.tar.gz", &path)
        .err()
        .unwrap_or_else(|| panic!("a changed file was accepted"));
    assert_eq!(err.code(), "hash_mismatch");
}

#[test]
fn a_truncated_download_is_refused() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    let signature = test.sign(sums.as_bytes(), "file:SHA256SUMS");
    let signed = verify(sums.as_bytes(), &signature, &[pinned]).unwrap_or_else(|err| panic!("{err}"));
    let dir = Scratch::new("truncated");
    let path = dir.0.join("archive");
    std::fs::write(&path, &ARCHIVE[..ARCHIVE.len() - 4]).unwrap_or_else(|err| panic!("{err}"));
    match signed.check_file("regia-v9.9.9-linux-x86_64.tar.gz", &path) {
        Err(SumsError::HashMismatch { size, .. }) => assert_eq!(size, ARCHIVE.len() as u64 - 4),
        other => panic!("a cut-short download gave {other:?}"),
    }
    std::fs::write(&path, b"").unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        signed
            .check_file("regia-v9.9.9-linux-x86_64.tar.gz", &path)
            .map_err(|err| err.code()),
        Err("hash_mismatch")
    );
    assert_eq!(
        signed
            .check_file("regia-other.tar.gz", &path)
            .map_err(|err| err.code()),
        Err("not_listed")
    );
}

#[test]
fn a_wrong_signer_is_refused() {
    let (_, pinned) = signer(SEED_A, ID_A);
    let (other, _) = signer(SEED_B, ID_B);
    let sums = sums_text();
    let signature = other.sign(sums.as_bytes(), "file:SHA256SUMS");
    let err = verify(sums.as_bytes(), &signature, &[pinned])
        .err()
        .unwrap_or_else(|| panic!("a stranger's signature was accepted"));
    assert_eq!(
        err,
        SumsError::WrongSigner(format!("{:016X}", u64::from_le_bytes(ID_B)))
    );
    assert_eq!(err.code(), "wrong_signer");
}

#[test]
fn a_stranger_key_claiming_the_pinned_id_is_refused() {
    // A forged signature that copies the pinned key id but is made with another key.
    let (_, pinned) = signer(SEED_A, ID_A);
    let (forger, _) = signer(SEED_B, ID_A);
    let sums = sums_text();
    let signature = forger.sign(sums.as_bytes(), "file:SHA256SUMS");
    assert_eq!(
        verify(sums.as_bytes(), &signature, &[pinned])
            .map_err(|err| err.code())
            .err(),
        Some("bad_signature")
    );
}

#[test]
fn a_changed_sums_file_or_trusted_comment_is_refused() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    let signature = test.sign(sums.as_bytes(), "file:SHA256SUMS");
    let mut changed = sums.clone().into_bytes();
    changed[0] = if changed[0] == b'0' { b'1' } else { b'0' };
    assert_eq!(
        verify(&changed, &signature, std::slice::from_ref(&pinned))
            .map_err(|err| err.code())
            .err(),
        Some("bad_signature")
    );
    let edited = signature.replace(
        "trusted comment: file:SHA256SUMS",
        "trusted comment: file:SHA256SUMS2",
    );
    assert_eq!(
        verify(sums.as_bytes(), &edited, &[pinned])
            .map_err(|err| err.code())
            .err(),
        Some("bad_signature")
    );
}

#[test]
fn a_rotation_trusts_either_key_and_never_three() {
    let (a, pinned_a) = signer(SEED_A, ID_A);
    let (b, pinned_b) = signer(SEED_B, ID_B);
    let sums = sums_text();
    for test in [&a, &b] {
        let signature = test.sign(sums.as_bytes(), "file:SHA256SUMS");
        assert!(verify(sums.as_bytes(), &signature, &[pinned_a.clone(), pinned_b.clone()]).is_ok());
    }
    let signature = a.sign(sums.as_bytes(), "file:SHA256SUMS");
    assert_eq!(
        verify(
            sums.as_bytes(),
            &signature,
            &[pinned_a.clone(), pinned_b, pinned_a]
        )
        .map_err(|err| err.code())
        .err(),
        Some("too_many_keys")
    );
    assert_eq!(
        verify(sums.as_bytes(), &signature, &[])
            .map_err(|err| err.code())
            .err(),
        Some("no_pinned_key")
    );
}

#[test]
fn a_legacy_signature_is_refused() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    let signature = test.sign_legacy(sums.as_bytes(), "file:SHA256SUMS");
    assert_eq!(
        verify(sums.as_bytes(), &signature, &[pinned])
            .map_err(|err| err.code())
            .err(),
        Some("bad_signature_file")
    );
}

#[test]
fn garbage_signatures_are_refused() {
    let (_, pinned) = signer(SEED_A, ID_A);
    let sums = sums_text();
    for bad in ["", "one line", "a\nnot base64\nc\nd", &"x\n".repeat(4000)] {
        assert_eq!(
            verify(sums.as_bytes(), bad, std::slice::from_ref(&pinned))
                .map_err(|err| err.code())
                .err(),
            Some("bad_signature_file"),
            "{:?}",
            &bad[..bad.len().min(20)]
        );
    }
}

#[test]
fn unsafe_or_malformed_lines_are_refused_after_a_good_signature() {
    let (test, pinned) = signer(SEED_A, ID_A);
    let hash = hex::encode(&digest::sha256(ARCHIVE));
    for sums in [
        format!("{hash}  ../regia.tar.gz\n"),
        format!("{hash}  dir/regia.tar.gz\n"),
        format!("{hash}  C:regia.tar.gz\n"),
        format!("{hash}  regia.tar.gz\n{hash}  regia.tar.gz\n"),
        format!("{hash} regia.tar.gz\n"),
        format!("{}  regia.tar.gz\n", &hash[..63]),
        "\n\n".to_owned(),
    ] {
        let signature = test.sign(sums.as_bytes(), "file:SHA256SUMS");
        assert_eq!(
            verify(sums.as_bytes(), &signature, std::slice::from_ref(&pinned))
                .map_err(|err| err.code())
                .err(),
            Some("bad_sums"),
            "{sums:?}"
        );
    }
    let crlf = format!("{hash}  regia.tar.gz\r\n");
    let signature = test.sign(crlf.as_bytes(), "file:SHA256SUMS");
    let signed = verify(crlf.as_bytes(), &signature, &[pinned]).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(signed.sha256("regia.tar.gz"), Some(digest::sha256(ARCHIVE)));
}

#[test]
fn base64_round_trips() {
    for len in 0..40usize {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
        let text = base64_encode(&bytes);
        if len == 0 {
            assert_eq!(base64_decode(&text), None);
        } else {
            assert_eq!(base64_decode(&text), Some(bytes), "{len}");
        }
    }
    assert_eq!(base64_decode("QQ=="), Some(b"A".to_vec()));
    assert_eq!(base64_decode("Q==="), None);
    assert_eq!(base64_decode("QQ==QQ=="), None);
}
