// SPDX-License-Identifier: MPL-2.0
//! Release evidence: every way a release may not be published, and the one checksum function behind both the
//! manifest and the evidence.

use std::fs;
use std::path::{Path, PathBuf};

use crate::evidence::{
    CATALOG_FILE, EVIDENCE_FILE, EvidenceReport, ReleaseEvidence, ScenarioCatalog, ScenarioResult,
    canonical_evidence_json, check_evidence, gate_evidence, record_evidence,
};
use crate::hash::{checksum_salt, release_checksum, sha256_hex};
use crate::manifest::{ChunkManifest, ChunkRecord, write_manifest_files};
use crate::verify_release;

/// A release of two chunks and a catalog of two scenarios, one with a pinned fixture.
struct Fixture {
    root: PathBuf,
    dir: PathBuf,
    catalog: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn chunk(dir: &Path, name: &str, bytes: &[u8]) -> ChunkRecord {
    let asset = format!("{name}.tar.zst");
    let path = dir.join(&asset);
    fs::write(&path, bytes).expect("chunk");
    ChunkRecord {
        name: name.to_string(),
        group: name.to_string(),
        buckets: 1,
        asset,
        sha256: release_checksum(&path).expect("hash"),
        size: bytes.len() as u64,
        unpacked: 0,
        files: Vec::new(),
        content_key: "not-the-tar".to_string(),
    }
}

fn write_release(dir: &Path, tag: &str, chunks: Vec<ChunkRecord>) {
    let manifest = ChunkManifest {
        format_version: 1,
        platform: "linux".to_string(),
        tag: tag.to_string(),
        product_version: "1".to_string(),
        source_commit: "abc".to_string(),
        libc_required: String::new(),
        tier: String::new(),
        chunks,
        links: Vec::new(),
    };
    write_manifest_files(dir, &manifest).expect("manifest");
}

fn fixture(tag: &str) -> Fixture {
    let root = regia_test_utils::unique_temp_dir(&format!("release_evidence_{tag}"));
    let dir = root.join("release");
    fs::create_dir_all(&dir).expect("release dir");
    let chunks = vec![
        chunk(&dir, "core", b"core bytes"),
        chunk(&dir, "data", b"data bytes"),
    ];
    write_release(&dir, "r1", chunks);
    fs::create_dir_all(root.join("fixtures")).expect("fixtures");
    fs::write(root.join("fixtures/old-install.bin"), b"an old install").expect("fixture");
    let catalog = root.join(CATALOG_FILE);
    fs::write(
        &catalog,
        format!(
            "release_scenarios = 1\n\n[[scenario]]\nname = \"fresh-install\"\ndescription = \"Install on a clean host.\"\n\n\
             [[scenario]]\nname = \"update-in-place\"\ndescription = \"Update an old install.\"\n\n\
             [[scenario.fixture]]\npath = \"fixtures/old-install.bin\"\nsha256 = \"{}\"\n",
            sha256_hex(b"an old install")
        ),
    )
    .expect("catalog");
    Fixture { root, dir, catalog }
}

fn record_all(f: &Fixture) {
    for name in ["fresh-install", "update-in-place"] {
        record_evidence(&f.dir, &f.catalog, name, ScenarioResult::Pass, &[]).expect("record");
    }
}

fn codes(report: &EvidenceReport) -> Vec<&'static str> {
    report.problems.iter().map(|p| p.code).collect()
}

fn read(f: &Fixture) -> ReleaseEvidence {
    ReleaseEvidence::from_json(&fs::read(f.dir.join(EVIDENCE_FILE)).expect("evidence")).expect("parses")
}

fn write(f: &Fixture, evidence: &ReleaseEvidence) {
    fs::write(f.dir.join(EVIDENCE_FILE), evidence.to_json_bytes().expect("json")).expect("evidence");
}

#[test]
fn complete_evidence_passes_and_carries_the_manifest_digests() {
    let f = fixture("ok");
    record_all(&f);
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert!(report.ok(), "{}", report.render_human());
    assert_eq!(report.scenarios, ["fresh-install", "update-in-place"]);
    let evidence = read(&f);
    assert_eq!(
        (evidence.tag.as_str(), evidence.source_commit.as_str()),
        ("r1", "abc")
    );
    let manifest = crate::read_manifest(&f.dir.join("release-chunks.json")).expect("manifest");
    for scenario in &evidence.scenarios {
        let have: Vec<_> = scenario
            .artifacts
            .iter()
            .map(|a| (a.asset.as_str(), a.sha256.as_str()))
            .collect();
        let want: Vec<_> = manifest
            .chunks
            .iter()
            .map(|c| (c.asset.as_str(), c.sha256.as_str()))
            .collect();
        assert_eq!(have, want);
    }
    assert!(
        gate_evidence(&f.dir, Some(&f.catalog), false)
            .expect("gate")
            .is_some()
    );
}

#[test]
fn no_evidence_file_is_refused() {
    let f = fixture("missing");
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert_eq!(codes(&report), ["evidence_missing"]);
    let err = gate_evidence(&f.dir, Some(&f.catalog), false).expect_err("refused");
    assert_eq!(err.code, "evidence_missing");
}

#[test]
fn one_scenario_without_evidence_is_refused_and_named() {
    let f = fixture("one-missing");
    record_evidence(&f.dir, &f.catalog, "fresh-install", ScenarioResult::Pass, &[]).expect("record");
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert_eq!(codes(&report), ["evidence_scenario_missing"]);
    assert_eq!(report.problems[0].scenario, "update-in-place");
    let err = gate_evidence(&f.dir, Some(&f.catalog), false).expect_err("refused");
    assert_eq!(err.code, "evidence_scenario_missing");
    assert!(err.message.contains("update-in-place"), "{err}");
}

#[test]
fn a_digest_that_is_not_the_manifests_is_refused() {
    let f = fixture("mismatch");
    record_all(&f);
    let mut evidence = read(&f);
    evidence.scenarios[0].artifacts[0].sha256 = sha256_hex(b"other bytes");
    write(&f, &evidence);
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert!(
        codes(&report).contains(&"evidence_digest_mismatch"),
        "{}",
        report.render_human()
    );
    let err = gate_evidence(&f.dir, Some(&f.catalog), false).expect_err("refused");
    assert_eq!(err.code, "evidence_digest_mismatch");
}

/// A rebuilt chunk with a rebuilt manifest: the manifest is right, the evidence is about the old bytes.
#[test]
fn a_rebuilt_artifact_makes_the_old_evidence_refused() {
    let f = fixture("rebuilt");
    record_all(&f);
    let chunks = vec![
        chunk(&f.dir, "core", b"rebuilt core"),
        chunk(&f.dir, "data", b"data bytes"),
    ];
    write_release(&f.dir, "r1", chunks);
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert_eq!(
        codes(&report),
        ["evidence_digest_mismatch", "evidence_digest_mismatch"],
        "{}",
        report.render_human()
    );
}

/// The file on disk is what gets uploaded, so it is hashed too, not only compared through the manifest.
#[test]
fn an_artifact_changed_on_disk_or_gone_is_refused() {
    let f = fixture("disk");
    record_all(&f);
    fs::write(f.dir.join("core.tar.zst"), b"tampered").expect("tamper");
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert!(codes(&report).contains(&"evidence_digest_mismatch"));
    fs::remove_file(f.dir.join("core.tar.zst")).expect("remove");
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert!(codes(&report).contains(&"evidence_digest_mismatch"));
}

#[test]
fn evidence_of_another_release_or_another_fixture_is_stale() {
    let f = fixture("stale");
    record_all(&f);
    let good = read(&f);
    let mut other = good.clone();
    other.tag = "r0".to_string();
    write(&f, &other);
    assert_eq!(
        codes(&check_evidence(&f.dir, &f.catalog).expect("check")),
        ["evidence_stale"]
    );

    write(&f, &good);
    let text = fs::read_to_string(&f.catalog).expect("catalog");
    fs::write(
        &f.catalog,
        text.replace(&sha256_hex(b"an old install"), &sha256_hex(b"a newer one")),
    )
    .expect("repin");
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert_eq!(codes(&report), ["evidence_stale"]);
    assert_eq!(report.problems[0].scenario, "update-in-place");
}

#[test]
fn a_failed_scenario_is_refused() {
    let f = fixture("failed");
    record_all(&f);
    record_evidence(&f.dir, &f.catalog, "fresh-install", ScenarioResult::Fail, &[]).expect("record");
    assert_eq!(
        codes(&check_evidence(&f.dir, &f.catalog).expect("check")),
        ["evidence_failed"]
    );
}

#[test]
fn a_shipped_file_that_no_scenario_covers_is_refused() {
    let f = fixture("uncovered");
    for name in ["fresh-install", "update-in-place"] {
        record_evidence(
            &f.dir,
            &f.catalog,
            name,
            ScenarioResult::Pass,
            &["core.tar.zst".to_string()],
        )
        .expect("record");
    }
    let report = check_evidence(&f.dir, &f.catalog).expect("check");
    assert_eq!(codes(&report), ["evidence_uncovered"]);
    assert!(report.problems[0].message.contains("data.tar.zst"));
}

#[test]
fn recording_refuses_an_unpinned_fixture_an_unknown_scenario_and_a_bad_artifact() {
    let f = fixture("record");
    let code = |name: &str, artifacts: &[String]| {
        record_evidence(&f.dir, &f.catalog, name, ScenarioResult::Pass, artifacts)
            .expect_err("refused")
            .code
    };
    assert_eq!(code("no-such-scenario", &[]), "evidence_scenario_unknown");
    assert_eq!(code("fresh-install", &["../core".to_string()]), "path_rejected");
    assert_eq!(
        code("fresh-install", &["absent.zip".to_string()]),
        "evidence_digest_mismatch"
    );
    fs::write(f.root.join("fixtures/old-install.bin"), b"changed").expect("change");
    assert_eq!(code("update-in-place", &[]), "evidence_fixture_mismatch");
    fs::write(f.dir.join("core.tar.zst"), b"tampered").expect("tamper");
    assert_eq!(code("fresh-install", &[]), "evidence_digest_mismatch");
    assert!(
        !f.dir.join(EVIDENCE_FILE).exists(),
        "a refused record writes nothing"
    );
}

/// Recording for a new tag drops what was recorded for the old one, so results are never mixed.
#[test]
fn recording_for_another_release_starts_over() {
    let f = fixture("restart");
    record_all(&f);
    write_release(
        &f.dir,
        "r2",
        vec![
            chunk(&f.dir, "core", b"core bytes"),
            chunk(&f.dir, "data", b"data bytes"),
        ],
    );
    let recorded =
        record_evidence(&f.dir, &f.catalog, "fresh-install", ScenarioResult::Pass, &[]).expect("record");
    assert_eq!(recorded.dropped, ["fresh-install", "update-in-place"]);
    let evidence = read(&f);
    assert_eq!(evidence.tag, "r2");
    assert_eq!(evidence.scenarios.len(), 1);
}

/// A release with no chunk manifest (a set of archives and `SHA256SUMS`) is checked against that file.
#[test]
fn sha256sums_is_the_listing_when_there_is_no_manifest() {
    let f = fixture("sums");
    let dir = f.root.join("archives");
    fs::create_dir_all(&dir).expect("dir");
    fs::write(dir.join("app.zip"), b"app").expect("app");
    let refused = record_evidence(&dir, &f.catalog, "fresh-install", ScenarioResult::Pass, &[]);
    assert_eq!(refused.expect_err("nothing listed").code, "evidence_no_listing");
    fs::write(
        dir.join("SHA256SUMS"),
        format!("{}  app.zip\n", sha256_hex(b"app")),
    )
    .expect("sums");
    for name in ["fresh-install", "update-in-place"] {
        record_evidence(&dir, &f.catalog, name, ScenarioResult::Pass, &[]).expect("record");
    }
    let report = check_evidence(&dir, &f.catalog).expect("check");
    assert!(report.ok(), "{}", report.render_human());
    fs::write(
        dir.join("SHA256SUMS"),
        format!("{} *./app.zip\n", sha256_hex(b"new app")),
    )
    .expect("sums");
    assert_eq!(
        codes(&check_evidence(&dir, &f.catalog).expect("check")),
        ["evidence_digest_mismatch", "evidence_digest_mismatch"]
    );
}

/// The manifest writer, the verifier and the evidence share [`release_checksum`]: with that one function
/// changed, the manifest digest and the evidence digest both change, and they still agree.
#[test]
fn the_manifest_and_the_evidence_use_one_checksum_function() {
    let plain = fixture("one-function");
    record_all(&plain);
    let before = read(&plain).scenarios[0].artifacts[0].sha256.clone();
    assert_eq!(before, sha256_hex(b"core bytes"));

    let _salt = checksum_salt("changed");
    let changed = fixture("one-function-changed");
    fs::write(
        &changed.catalog,
        "release_scenarios = 1\n[[scenario]]\nname = \"fresh-install\"\n",
    )
    .expect("catalog");
    record_evidence(
        &changed.dir,
        &changed.catalog,
        "fresh-install",
        ScenarioResult::Pass,
        &[],
    )
    .expect("record");
    let manifest = crate::read_manifest(&changed.dir.join("release-chunks.json")).expect("manifest");
    let after = read(&changed).scenarios[0].artifacts[0].sha256.clone();
    assert_ne!(after, before, "the evidence digest follows the function");
    assert_eq!(
        after, manifest.chunks[0].sha256,
        "and so does the manifest digest"
    );
    assert!(
        check_evidence(&changed.dir, &changed.catalog)
            .expect("check")
            .ok()
    );
    let verified = verify_release(&changed.dir, &crate::VerifyOptions::default());
    assert!(verified.ok(), "{}", verified.render_human());
    // What was written with the unchanged function no longer agrees with either.
    assert!(!check_evidence(&plain.dir, &plain.catalog).expect("check").ok());
    assert!(!verify_release(&plain.dir, &crate::VerifyOptions::default()).ok());
}

/// The real cut path, not a hand-built manifest: its chunk digest is [`release_checksum`] of the chunk.
#[test]
fn a_cut_release_records_the_shared_checksum() {
    let root = regia_test_utils::unique_temp_dir("release_evidence_cut");
    let _salt = checksum_salt("cut");
    let (tree, out) = (root.join("tree"), root.join("out"));
    fs::create_dir_all(&tree).expect("tree");
    fs::write(tree.join("app.bin"), b"payload").expect("payload");
    let request = crate::CutRequest {
        source: tree,
        output: out.clone(),
        settings: crate::ChunkSettings::default(),
        platform: "linux".to_string(),
        tag: "r1".to_string(),
        product_version: "1".to_string(),
        source_commit: String::new(),
        libc_required: String::new(),
        tier: String::new(),
    };
    let manifest = crate::cut_tree(&request, &crate::Identity).expect("cut");
    let first = &manifest.chunks[0];
    assert_eq!(
        first.sha256,
        release_checksum(&out.join(&first.asset)).expect("hash")
    );
    assert_ne!(
        first.sha256,
        sha256_hex(&fs::read(out.join(&first.asset)).expect("chunk"))
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn without_a_catalog_the_gate_is_off_unless_asked_for_or_evidence_exists() {
    let f = fixture("no-catalog");
    assert!(
        gate_evidence(&f.dir, None, false)
            .expect("not configured")
            .is_none()
    );
    let required = gate_evidence(&f.dir, None, true).expect_err("required");
    assert_eq!(required.code, "evidence_no_catalog");
    record_all(&f);
    let orphan = gate_evidence(&f.dir, None, false).expect_err("evidence and no catalog");
    assert_eq!(orphan.code, "evidence_no_catalog");
}

#[test]
fn bad_catalogs_and_bad_evidence_are_refused_with_a_code() {
    let root = regia_test_utils::unique_temp_dir("release_evidence_bad");
    let path = root.join(CATALOG_FILE);
    let scenario = "[[scenario]]\nname = \"a\"\n";
    let digest = sha256_hex(b"x");
    for (text, needle) in [
        ("release_scenarios = 2\n".to_string(), "newer"),
        ("release_scenarios = 1\n".to_string(), "no scenario"),
        (format!("release_scenarios = 1\n{scenario}{scenario}"), "twice"),
        (
            "release_scenarios = 1\n[[scenario]]\nname = \"A B\"\n".to_string(),
            "name",
        ),
        (format!("release_scenarios = 1\nextra = 1\n{scenario}"), "extra"),
        (
            format!(
                "release_scenarios = 1\n{scenario}[[scenario.fixture]]\npath = \"../x\"\nsha256 = \"{digest}\"\n"
            ),
            "..",
        ),
        (
            format!("release_scenarios = 1\n{scenario}[[scenario.fixture]]\npath = \"x\"\nsha256 = \"12\"\n"),
            "64",
        ),
    ] {
        fs::write(&path, &text).expect("catalog");
        let err = ScenarioCatalog::load(&path).expect_err(&text);
        assert_eq!(err.code, "evidence_catalog_invalid", "{text}");
        assert!(err.message.contains(needle), "{needle:?} in {err}");
    }
    assert_eq!(
        ScenarioCatalog::load(&root.join("absent.toml"))
            .expect_err("absent")
            .code,
        "evidence_no_catalog"
    );
    let _ = fs::remove_dir_all(root);

    let f = fixture("bad-evidence");
    fs::write(f.dir.join(EVIDENCE_FILE), b"{").expect("evidence");
    assert_eq!(
        codes(&check_evidence(&f.dir, &f.catalog).expect("check")),
        ["evidence_invalid"]
    );
    record_all(&fixture("bad-evidence-other"));
    let newer = br#"{"format_version":2,"tag":"","source_commit":"","scenarios":[]}"#;
    let err = canonical_evidence_json(newer).expect_err("newer");
    assert_eq!(err.code, "release_evidence_newer");
    assert!(err.message.contains('2'), "{err}");
}

/// The registered example is byte for byte what the writer writes.
#[test]
fn the_evidence_example_is_what_the_writer_writes() {
    let example = include_bytes!("../../../../docs/formats/release-evidence.example.json");
    assert_eq!(
        canonical_evidence_json(example).expect("reads"),
        example,
        "docs/formats/release-evidence.example.json"
    );
}
