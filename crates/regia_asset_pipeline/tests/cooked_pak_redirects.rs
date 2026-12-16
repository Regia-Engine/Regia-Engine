// SPDX-License-Identifier: MPL-2.0
//! The cook carries the project's asset path redirects (ADR-14445) into the paks: each pak holds
//! the redirects whose asset it ships, as a reserved entry, and a packaged game resolves an old
//! path through it with no project files present. A project without redirects writes the same
//! pak bytes as before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_asset::redirects::{REDIRECTS_ENTRY_ID, Redirects};
use regia_asset::registry::{AssetRegistry, RegistryEntry};
use regia_asset::{AssetId, AssetManifest, AssetServer, AssetServerSettings, ManifestEntry, PakReader};
use regia_asset_pipeline::chunks::{ChunkRules, ChunkWriteOptions, assign, write_chunks};
use regia_asset_pipeline::pack_cooked_directory_report;

const TYPE_PATH: &str = "regia_asset::CookedData";

struct Fixture {
    root: PathBuf,
    cache: PathBuf,
    moved: AssetId,
    other: AssetId,
}

/// A project with two cooked assets, `assets/b.png` (moved there from `assets/a.png`) and
/// `assets/c.png`.
fn fixture(tag: &str) -> Fixture {
    let root = regia_test_utils::unique_temp_dir(&format!("pak-redirects-{tag}"));
    std::fs::create_dir_all(root.join("assets")).expect("assets dir");
    let cache = regia_asset::cooked_cache_dir(&root, "linux");
    std::fs::create_dir_all(&cache).expect("cache dir");
    let moved = AssetId::new_random();
    let other = AssetId::new_random();
    let mut manifest = AssetManifest::default();
    for (path, id) in [("assets/b.png", moved), ("assets/c.png", other)] {
        std::fs::write(cache.join(regia_asset::cooked_file_name(id)), path.as_bytes()).expect("cooked");
        manifest.entries.push(ManifestEntry {
            path: path.to_owned(),
            id,
            type_path: TYPE_PATH.to_owned(),
        });
    }
    manifest.write_to_cache(&cache).expect("manifest");
    Fixture {
        root,
        cache,
        moved,
        other,
    }
}

fn pack(f: &Fixture, out: &Path) -> PathBuf {
    let packed = pack_cooked_directory_report(&f.cache, out, &BTreeMap::new(), true, false).expect("pack");
    packed.paks.into_iter().next().expect("base pak")
}

fn pak_redirects(pak: &Path) -> Option<Redirects> {
    let reader = PakReader::open(pak).expect("open pak");
    reader.contains(REDIRECTS_ENTRY_ID).then(|| {
        let bytes = reader
            .read_decompressed(REDIRECTS_ENTRY_ID)
            .expect("redirect entry");
        Redirects::from_ron_bytes(&bytes).expect("redirect table")
    })
}

#[test]
fn cooked_pak_carries_redirects() {
    let f = fixture("carry");

    // No redirects: no entry.
    let plain = pack(&f, &f.root.join("plain"));
    assert!(
        pak_redirects(&plain).is_none(),
        "a project without moves has no redirect entry"
    );
    let plain_bytes = std::fs::read(&plain).expect("plain pak");

    // A redirect whose asset is in no pak (a deleted asset): filtered out, pak bytes unchanged.
    let mut table = Redirects::new();
    table.record_move("assets/gone_old.png", "assets/gone.png", AssetId::new_random());
    table.save(&f.root).expect("save");
    let unrelated = pack(&f, &f.root.join("unrelated"));
    assert_eq!(
        std::fs::read(&unrelated).expect("unrelated pak"),
        plain_bytes,
        "a redirect for an asset the pak does not ship leaves the pak bytes alone"
    );

    // The move a.png -> b.png: the pak carries it.
    table.record_move("assets/a.png", "assets/b.png", f.moved);
    table.save(&f.root).expect("save");
    let pak = pack(&f, &f.root.join("moved"));
    let carried = pak_redirects(&pak).expect("redirect entry");
    assert_eq!(carried.len(), 1, "only the redirects of the pak's own assets");
    let redirect = carried.get("assets/a.png").expect("a.png redirect");
    assert_eq!(redirect.id, f.moved);
    assert_eq!(redirect.to, "assets/b.png");
    let reader = PakReader::open(&pak).expect("open");
    assert!(
        reader.contains(f.moved) && reader.contains(f.other),
        "assets still packed"
    );
    assert_eq!(
        reader.read_decompressed(f.other).expect("other"),
        b"assets/c.png",
        "unmoved asset bytes unchanged"
    );
    drop(reader);

    // A packaged game: no project table, no cache; the old path resolves from the pak alone.
    let content = f.root.join("shipped");
    std::fs::create_dir_all(&content).expect("content dir");
    std::fs::copy(&pak, content.join("base.fpak")).expect("copy pak");
    let game_root = regia_test_utils::unique_temp_dir("pak-redirects-game");
    let server = AssetServer::open(AssetServerSettings {
        project_root: game_root,
        platform: "linux".into(),
        content_dir: Some(content),
    })
    .expect("open");
    assert!(server.has_paks());
    assert_eq!(server.id_for_path("assets/b.png"), Some(f.moved));
    assert_eq!(
        server.id_for_path("assets/a.png"),
        Some(f.moved),
        "the old path resolves through the pak's redirect table"
    );
    assert_eq!(server.redirects().len(), 1);

    // The rule-based chunk writer carries the same entry, and a changed table rewrites the pak.
    let registry = AssetRegistry::from_entries([f.moved, f.other].into_iter().zip(["b.png", "c.png"]).map(
        |(id, rel)| RegistryEntry {
            id,
            path: format!("assets/{rel}"),
            type_path: TYPE_PATH.to_owned(),
            dependencies: Vec::new(),
            tags: BTreeMap::new(),
            size: 0,
        },
    ));
    let rules = ChunkRules::from_manifest_toml("").expect("rules");
    let assignment = assign(&registry, &rules, &[]).expect("assign");
    let out = f.root.join("chunks");
    let options = ChunkWriteOptions {
        platform: "linux".into(),
        compress: true,
        build_id: "redirects".into(),
        ..Default::default()
    };
    write_chunks(&f.cache, &out, &assignment, &rules, &options).expect("chunks");
    let chunk_pak = out.join("base.fpak");
    assert_eq!(
        pak_redirects(&chunk_pak).and_then(|t| t.get("assets/a.png").map(|r| r.id)),
        Some(f.moved)
    );
    table.record_move("assets/b.png", "assets/d.png", f.moved);
    table.save(&f.root).expect("save");
    let (_, report) = write_chunks(&f.cache, &out, &assignment, &rules, &options).expect("chunks again");
    assert!(
        report.written.iter().any(|n| n == "base"),
        "a changed redirect table is a changed chunk input: {report:?}"
    );
    let rewritten = pak_redirects(&chunk_pak).expect("rewritten entry");
    assert_eq!(
        rewritten.get("assets/a.png").map(|r| r.to.as_str()),
        Some("assets/d.png")
    );
    assert_eq!(
        rewritten.get("assets/b.png").map(|r| r.to.as_str()),
        Some("assets/d.png")
    );
}

#[test]
fn corrupt_redirect_table_fails_the_cook() {
    // A pak built without the table would turn every load through an old path into a miss, so a
    // table that does not parse (or loops) stops the pack and the chunk writer with a typed error.
    for (tag, text) in [
        (
            "garbage",
            "(format_version: 1, redirects: [(from: \"assets/a.png\"",
        ),
        (
            "cycle",
            "(format_version: 1, redirects: [\
             (from: \"assets/x.png\", id: \"00000000-0000-0000-0000-000000000001\", to: \"assets/y.png\"), \
             (from: \"assets/y.png\", id: \"00000000-0000-0000-0000-000000000001\", to: \"assets/x.png\")])",
        ),
    ] {
        let f = fixture(&format!("corrupt-{tag}"));
        std::fs::write(Redirects::path_in(&f.root), text).expect("write table");
        let err = pack_cooked_directory_report(&f.cache, &f.root.join("out"), &BTreeMap::new(), true, false)
            .expect_err("a corrupt table fails the pack");
        assert!(
            matches!(err, regia_asset_pipeline::PakWriteError::Redirects(_)),
            "{tag}: {err:?}"
        );
        assert!(
            !f.root.join("out").join("base.fpak").exists(),
            "{tag}: no pak is left behind"
        );

        let registry =
            AssetRegistry::from_entries([(f.moved, "b.png"), (f.other, "c.png")].map(|(id, rel)| {
                RegistryEntry {
                    id,
                    path: format!("assets/{rel}"),
                    type_path: TYPE_PATH.to_owned(),
                    dependencies: Vec::new(),
                    tags: BTreeMap::new(),
                    size: 0,
                }
            }));
        let rules = ChunkRules::from_manifest_toml("").expect("rules");
        let assignment = assign(&registry, &rules, &[]).expect("assign");
        let options = ChunkWriteOptions {
            platform: "linux".into(),
            compress: true,
            build_id: "corrupt".into(),
            ..Default::default()
        };
        let err = write_chunks(&f.cache, &f.root.join("chunks"), &assignment, &rules, &options)
            .expect_err("a corrupt table fails the chunk write");
        assert!(
            matches!(
                err,
                regia_asset_pipeline::chunks::ChunkError::Pak(
                    regia_asset_pipeline::PakWriteError::Redirects(_)
                )
            ),
            "{tag}: {err:?}"
        );
    }
}
