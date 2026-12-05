// SPDX-License-Identifier: MPL-2.0
//! Opaque blob descriptors (`.blob.ron`, ADR-13213) end to end: the cook wraps the named project
//! file as one FCKD entry at the declared manifest path with a stable `.meta` id, the `cook_chunk`
//! tag places it in the declared chunk, and the chunk pak, the content manifest and the pak's
//! registry sibling agree. `compress: false` stores the entry raw.

use std::path::{Path, PathBuf};

use regia_asset::content::{ContentManifest, hash_file};
use regia_asset::opaque_blob::{COOK_CHUNK_TAG, OPAQUE_BLOB_STORED_TYPE_PATH, OPAQUE_BLOB_TYPE_PATH};
use regia_asset::registry::{AssetRegistry, cache_registry_path, pak_registry_path};
use regia_asset::{
    AssetManifest, MetaSidecar, PakReader, cooked_cache_dir, decode_cooked_file, meta_path_for,
};
use regia_asset_pipeline::chunks::{
    ChunkError, ChunkRules, ChunkWriteOptions, Reason, assign, why_table, write_chunks,
};
use regia_asset_pipeline::{CookOptions, CookReport, cook_project};
use regia_core::id::TypePathHash;

const PLATFORM: &str = "linux";

const RULES: &str = r#"
[cook.chunks.map_test]
include = ["levels/test/**"]
"#;

/// Compressible bytes: lz4 would shrink them, so a raw entry proves `compress: false` held. Text
/// rows compress a few times over, below the pak writer's `FPAK_MAX_BLOCK_RATIO` (64:1)
/// decompression cap; a payload past that cap (long runs of one byte) is stored raw whatever the
/// setting, which would make the raw-entry check prove nothing.
fn material_bytes() -> Vec<u8> {
    const LEN: usize = 64 * 1024;
    let mut out = Vec::with_capacity(LEN);
    let mut row = 0u32;
    while out.len() < LEN {
        out.extend_from_slice(format!("row {row:06} value {:03}\n", row * 7919 % 1000).as_bytes());
        row += 1;
    }
    out.truncate(LEN);
    out
}

/// A project with `Regia.toml` rules, a level in the `map_test` chunk, and one descriptor per
/// `(descriptor path under assets/, descriptor text)`.
fn project(tag: &str, descriptors: &[(&str, String)]) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(root.join("assets/levels/test")).expect("dirs");
    std::fs::create_dir_all(root.join("data/maps/m1")).expect("dirs");
    std::fs::write(root.join("Regia.toml"), RULES).expect("toml");
    std::fs::write(root.join("assets/levels/test/notes.table.csv"), "a,b\n1,2\n").expect("level data");
    std::fs::write(root.join("data/maps/m1/terrain.tpak"), material_bytes()).expect("blob");
    std::fs::write(
        root.join("data/maps/m1/terrain.heights"),
        [1u8, 2, 3, 4].repeat(4096),
    )
    .expect("blob");
    for (path, text) in descriptors {
        let file = root.join("assets").join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("dirs");
        std::fs::write(file, text).expect("descriptor");
    }
    root
}

fn stored_desc(path: &str) -> String {
    format!("(source: \"data/maps/m1/terrain.tpak\", path: \"{path}\", compress: false, chunk: \"map_test\")")
}

fn cook(root: &Path) -> CookReport {
    let report = cook_project(CookOptions {
        project_root: root.to_path_buf(),
        platform: PLATFORM.into(),
        incremental: true,
    })
    .expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    report
}

fn cache(root: &Path) -> PathBuf {
    cooked_cache_dir(root, PLATFORM)
}

fn manifest(root: &Path) -> AssetManifest {
    AssetManifest::read_from_cache(&cache(root))
        .expect("manifest reads")
        .expect("manifest present")
}

fn registry(root: &Path) -> AssetRegistry {
    AssetRegistry::read_from(&cache_registry_path(&cache(root)))
        .expect("registry reads")
        .expect("registry present")
}

fn rules(root: &Path) -> ChunkRules {
    ChunkRules::from_manifest_toml(&std::fs::read_to_string(root.join("Regia.toml")).expect("toml"))
        .expect("rules parse")
}

fn opts(compress: bool) -> ChunkWriteOptions {
    ChunkWriteOptions {
        compress,
        min_ratio: 0.0,
        gpu_meshes: false,
        build_id: "1.0-1-opaque".into(),
        platform: PLATFORM.into(),
        compatible_with: Vec::new(),
    }
}

/// The acceptance test: a `compress: false` descriptor lands raw in its declared chunk, readable
/// by `PakReader` as the source file's bytes, and the manifest, registry and content manifest agree.
#[test]
fn stored_blob_lands_raw_in_declared_chunk() {
    let path = "maps/m1/cooked/terrain/terrain.tpak";
    let root = project("opaque-blob-stored", &[("maps/m1.blob.ron", stored_desc(path))]);
    cook(&root);

    let entry = manifest(&root)
        .entries
        .into_iter()
        .find(|e| e.path == path)
        .expect("manifest entry at the declared path");
    assert_eq!(entry.type_path, OPAQUE_BLOB_STORED_TYPE_PATH);
    let meta_bytes = std::fs::read(meta_path_for(&root.join("assets/maps/m1.blob.ron"))).expect("meta file");
    let meta = MetaSidecar::from_ron(&meta_bytes).expect("meta");
    assert_eq!(meta.id, entry.id, "the descriptor's .meta id is the entry id");
    assert!(
        !manifest(&root)
            .entries
            .iter()
            .any(|e| e.path == "assets/maps/m1.blob.ron"),
        "the descriptor itself is not an entry"
    );

    let reg = registry(&root);
    let rec = reg.by_path(path).expect("registry record");
    assert_eq!(rec.id, entry.id);
    assert_eq!(rec.tags.get(COOK_CHUNK_TAG).map(String::as_str), Some("map_test"));

    let r = rules(&root);
    let a = assign(&reg, &r, &[]).expect("assign");
    assert_eq!(a.chunk_of.get(&entry.id).map(String::as_str), Some("map_test"));
    assert!(matches!(
        a.reason.get(&entry.id),
        Some(Reason::Rule { chunk, rule_index: 1 }) if chunk == "map_test"
    ));
    let why = why_table(&reg, &a, &r);
    assert_eq!(
        why.selectors
            .get("map_test")
            .and_then(|s| s.get(1))
            .map(String::as_str),
        Some("tag:cook_chunk=map_test"),
        "the declared selector follows the rule's own"
    );

    let out = root.join("paks");
    // Compression on for the build: the stored type alone keeps the entry raw.
    let (content, _) = write_chunks(&cache(&root), &out, &a, &r, &opts(true)).expect("write");
    let chunk = content.chunk("map_test").expect("map_test chunk");
    let pak_path = out.join(&chunk.file);
    assert_eq!(
        hash_file(&pak_path).expect("hash"),
        chunk.hash,
        "content manifest hash"
    );
    assert_eq!(
        ContentManifest::read_from_dir(&out)
            .expect("read")
            .expect("present"),
        content
    );

    let pak = PakReader::open(&pak_path).expect("open pak");
    let toc = pak.entry(entry.id).expect("pak entry");
    assert_eq!(toc.type_tag, TypePathHash::of(OPAQUE_BLOB_STORED_TYPE_PATH));
    assert_eq!(toc.size, toc.compressed_size, "stored raw");
    assert_eq!(toc.block_table_offset, 0, "no block table");
    let raw = pak.read_raw(entry.id).expect("read raw");
    let (header, payload) = decode_cooked_file(&raw).expect("FCKD");
    assert_eq!(header.asset_id, entry.id);
    assert_eq!(payload, material_bytes().as_slice(), "the source file's bytes");

    let sibling = AssetRegistry::read_from(&pak_registry_path(&pak_path))
        .expect("sibling reads")
        .expect("sibling present");
    assert_eq!(
        sibling.by_path(path).map(|r| r.id),
        Some(entry.id),
        "pak registry agrees"
    );
}

/// `compress` defaults to true: the entry is compressible and lz4 stores it in a block table.
#[test]
fn default_blob_is_compressed() {
    let desc = "(source: \"data/maps/m1/terrain.tpak\", path: \"maps/m1/cooked/terrain/terrain.runtime\", \
                chunk: \"map_test\")";
    let root = project("opaque-blob-compressed", &[("maps/m1.blob.ron", desc.into())]);
    cook(&root);
    let entry = manifest(&root)
        .entries
        .into_iter()
        .find(|e| e.path == "maps/m1/cooked/terrain/terrain.runtime")
        .expect("entry");
    assert_eq!(entry.type_path, OPAQUE_BLOB_TYPE_PATH);
    let reg = registry(&root);
    let r = rules(&root);
    let a = assign(&reg, &r, &[]).expect("assign");
    let out = root.join("paks");
    let (content, _) = write_chunks(&cache(&root), &out, &a, &r, &opts(true)).expect("write");
    let pak = PakReader::open(&out.join(&content.chunk("map_test").expect("chunk").file)).expect("open");
    let toc = pak.entry(entry.id).expect("pak entry");
    assert!(toc.compressed_size < toc.size, "lz4 shrank the entry");
    let bytes = pak.read_decompressed(entry.id).expect("read");
    let (_, payload) = decode_cooked_file(&bytes).expect("FCKD");
    assert_eq!(payload, material_bytes().as_slice());
}

/// A descriptor without `chunk` follows the chunk rules like any asset (here: `base`).
#[test]
fn blob_without_chunk_follows_rules() {
    let desc = "(source: \"data/maps/m1/terrain.heights\", path: \"maps/m1/terrain.heights\")";
    let root = project("opaque-blob-unplaced", &[("maps/m1.blob.ron", desc.into())]);
    cook(&root);
    let reg = registry(&root);
    let rec = reg.by_path("maps/m1/terrain.heights").expect("record");
    assert!(!rec.tags.contains_key(COOK_CHUNK_TAG));
    let a = assign(&reg, &rules(&root), &[]).expect("assign");
    assert_eq!(a.chunk_of.get(&rec.id).map(String::as_str), Some("base"));
}

/// Re-cooks keep the `.meta` id; a changed source re-cooks the payload; a moved manifest path
/// leaves no entry behind at the old path; a deleted descriptor removes the entry.
#[test]
fn recook_keeps_id_and_follows_changes() {
    let old = "maps/m1/cooked/terrain/terrain.tpak";
    let root = project("opaque-blob-recook", &[("maps/m1.blob.ron", stored_desc(old))]);
    cook(&root);
    let id = manifest(&root)
        .entries
        .iter()
        .find(|e| e.path == old)
        .expect("entry")
        .id;

    let second = cook(&root);
    assert_eq!(
        manifest(&root)
            .entries
            .iter()
            .find(|e| e.path == old)
            .map(|e| e.id),
        Some(id)
    );
    assert!(second.errors.is_empty());

    let changed: Vec<u8> = material_bytes().iter().map(|b| b ^ 0x5a).collect();
    std::fs::write(root.join("data/maps/m1/terrain.tpak"), &changed).expect("rewrite");
    cook(&root);
    let cooked = std::fs::read(cache(&root).join(regia_asset::cooked_file_name(id))).expect("cooked file");
    let (_, payload) = decode_cooked_file(&cooked).expect("FCKD");
    assert_eq!(payload, changed.as_slice(), "the new source bytes");

    let moved = "maps/m1/cooked/terrain_backdrop/terrain.tpak";
    std::fs::write(root.join("assets/maps/m1.blob.ron"), stored_desc(moved)).expect("move");
    cook(&root);
    let m = manifest(&root);
    assert!(!m.entries.iter().any(|e| e.path == old), "old path gone");
    assert_eq!(
        m.entries.iter().find(|e| e.path == moved).map(|e| e.id),
        Some(id),
        "same id"
    );
    let reg = registry(&root);
    assert!(reg.by_path(old).is_none(), "registry dropped the old path");
    assert_eq!(reg.by_path(moved).map(|r| r.id), Some(id));

    std::fs::remove_file(root.join("assets/maps/m1.blob.ron")).expect("delete");
    cook(&root);
    assert!(
        !manifest(&root).entries.iter().any(|e| e.id == id),
        "entry removed"
    );
    assert!(registry(&root).by_path(moved).is_none());
}

/// Two descriptors declaring the same manifest path: the second is a cook error with
/// `opaque_blob_path_taken`, and the path keeps one entry, the first descriptor's id.
#[test]
fn duplicate_declared_path_fails_cook() {
    let path = "maps/m1/cooked/terrain/terrain.tpak";
    let root = project(
        "opaque-blob-duplicate",
        &[
            ("maps/a.blob.ron", stored_desc(path)),
            ("maps/b.blob.ron", stored_desc(path)),
        ],
    );
    let report = cook_project(CookOptions {
        project_root: root.clone(),
        platform: PLATFORM.into(),
        incremental: true,
    })
    .expect("cook runs");
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    let (file, message) = &report.errors[0];
    assert!(message.contains("opaque_blob_path_taken"), "{message}");
    // The descriptor that did not fail owns the path.
    let winner = if file.ends_with("maps/a.blob.ron") {
        "assets/maps/b.blob.ron"
    } else {
        assert!(file.ends_with("maps/b.blob.ron"), "{file}");
        "assets/maps/a.blob.ron"
    };
    let meta_bytes = std::fs::read(meta_path_for(&root.join(winner))).expect("winner meta");
    let winner_id = MetaSidecar::from_ron(&meta_bytes).expect("meta").id;
    let at_path: Vec<_> = manifest(&root)
        .entries
        .into_iter()
        .filter(|e| e.path == path)
        .map(|e| e.id)
        .collect();
    assert_eq!(
        at_path,
        vec![winner_id],
        "one entry at the declared path, the first descriptor's"
    );
}

/// A descriptor error (a path under `assets/`, a missing source) is a cook error for that file
/// with its code, and nothing is written for it.
#[test]
fn bad_descriptors_report_codes() {
    let root = project(
        "opaque-blob-bad",
        &[
            (
                "maps/in_assets.blob.ron",
                "(source: \"data/maps/m1/terrain.tpak\", path: \"assets/x.bin\")".into(),
            ),
            (
                "maps/missing.blob.ron",
                "(source: \"data/none.bin\", path: \"maps/none.bin\")".into(),
            ),
        ],
    );
    let report = cook_project(CookOptions {
        project_root: root.clone(),
        platform: PLATFORM.into(),
        incremental: true,
    })
    .expect("cook runs");
    let text = format!("{:?}", report.errors);
    assert!(text.contains("opaque_blob_path_in_assets"), "{text}");
    assert!(text.contains("opaque_blob_source_missing"), "{text}");
    let m = manifest(&root);
    assert!(
        !m.entries
            .iter()
            .any(|e| e.path == "maps/none.bin" || e.path == "assets/x.bin")
    );
}

/// A declared chunk without a `[cook.chunks.<name>]` rule fails the assignment with
/// `chunk_declared_missing` rather than shipping the entry in `base`.
#[test]
fn unknown_declared_chunk_fails_assignment() {
    let desc = "(source: \"data/maps/m1/terrain.tpak\", path: \"maps/m1/x.tpak\", chunk: \"nowhere\")";
    let root = project("opaque-blob-unknown-chunk", &[("maps/m1.blob.ron", desc.into())]);
    cook(&root);
    let err = assign(&registry(&root), &rules(&root), &[]).expect_err("unknown chunk");
    assert!(matches!(&err, ChunkError::DeclaredChunkMissing { chunk, .. } if chunk == "nowhere"));
    assert_eq!(err.reason(), "chunk_declared_missing");
}
