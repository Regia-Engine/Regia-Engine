// SPDX-License-Identifier: MPL-2.0
//! Android asset-pack size caps and the optional-reference warning
//! (`docs/specs/40-content-chunks-dlc-asset-packs.md` § 2.2 and § 2.6, ADR-7236).

use regia_asset::AssetId;
use regia_asset::content::{ChunkEntry, ContentManifest, Delivery};
use regia_asset::registry::{AssetRegistry, RegistryEntry};
use regia_asset_pipeline::chunks::{
    AndroidPackLimits, ChunkError, ChunkRules, OPTIONAL_REFERENCE_TAG, Severity, assign,
    check_android_pack_limits, check_references, check_references_with, optional_references,
};
use regia_core::id::Guid;

const MIB: u64 = 1 << 20;

fn entry(name: &str, delivery: Delivery, size: u64) -> ChunkEntry {
    ChunkEntry {
        name: name.into(),
        file: format!("{name}.fpak"),
        size,
        hash: String::new(),
        delivery,
        requires: Vec::new(),
        overrides: false,
        mount_order: 0,
        assets: 0,
        blocks: Vec::new(),
    }
}

fn manifest(chunks: &[(&str, Delivery, u64)]) -> ContentManifest {
    let mut m = ContentManifest::new("b", "android");
    for (name, delivery, size) in chunks {
        m.chunks.push(entry(name, *delivery, *size));
    }
    m
}

fn limits(max_pack_bytes: u64, max_total_bytes: u64) -> AndroidPackLimits {
    AndroidPackLimits {
        max_packs: 50,
        max_pack_bytes,
        max_total_bytes,
    }
}

/// One pack over the per-pack cap fails with `pack_limit` and names only that pack; a pack exactly
/// at the cap passes.
#[test]
fn a_pack_over_the_per_pack_cap_fails_with_pack_limit_and_names_it() {
    let at_cap = manifest(&[
        ("base", Delivery::Install, 900 * MIB),
        ("arena", Delivery::OnDemand, 100 * MIB),
        ("cave", Delivery::FastFollow, 100 * MIB),
    ]);
    assert!(check_android_pack_limits(&at_cap, &limits(100 * MIB, 4096 * MIB)).is_ok());

    let over = manifest(&[
        ("base", Delivery::Install, 900 * MIB),
        ("arena", Delivery::OnDemand, 100 * MIB + 1),
        ("cave", Delivery::FastFollow, 100 * MIB),
    ]);
    let err = check_android_pack_limits(&over, &limits(100 * MIB, 4096 * MIB)).expect_err("per-pack cap");
    assert_eq!(err.reason(), "pack_limit");
    match &err {
        ChunkError::PackSize {
            scope,
            chunks,
            bytes,
            limit,
        } => {
            assert_eq!(*scope, "pack");
            assert_eq!(chunks, &["arena".to_owned()], "only the offending pack");
            assert_eq!((*bytes, *limit), (100 * MIB + 1, 100 * MIB));
        }
        other => panic!("expected PackSize, got {other:?}"),
    }
    assert!(err.to_string().contains("arena"), "{err}");
    // The install chunk ships inside the base bundle, not as a pack: no per-pack cap on it.
    let big_base = manifest(&[("base", Delivery::Install, 4000 * MIB)]);
    assert!(check_android_pack_limits(&big_base, &limits(100 * MIB, 4096 * MIB)).is_ok());
}

/// Everything the store delivers (install, fast-follow and on-demand chunks) counts toward the total
/// cap; `external` chunks come from the game's own host and do not.
#[test]
fn the_total_cap_counts_store_chunks_and_skips_external_ones() {
    let at_total = manifest(&[
        ("base", Delivery::Install, 600 * MIB),
        ("arena", Delivery::OnDemand, 200 * MIB),
        ("cave", Delivery::FastFollow, 200 * MIB),
        ("dlc", Delivery::External, 5000 * MIB),
    ]);
    assert!(check_android_pack_limits(&at_total, &limits(512 * MIB, 1000 * MIB)).is_ok());

    let over = manifest(&[
        ("base", Delivery::Install, 600 * MIB),
        ("arena", Delivery::OnDemand, 200 * MIB),
        ("cave", Delivery::FastFollow, 200 * MIB + 1),
    ]);
    let err = check_android_pack_limits(&over, &limits(512 * MIB, 1000 * MIB)).expect_err("total cap");
    assert_eq!(err.reason(), "pack_limit");
    match &err {
        ChunkError::PackSize {
            scope,
            chunks,
            bytes,
            limit,
        } => {
            assert_eq!(*scope, "total");
            assert_eq!(chunks, &["arena".to_owned(), "base".into(), "cave".into()]);
            assert_eq!((*bytes, *limit), (1000 * MIB + 1, 1000 * MIB));
        }
        other => panic!("expected PackSize, got {other:?}"),
    }
}

/// The caps come from `Regia.toml` `[content]` (bytes or a size with a binary unit); without the keys
/// the defaults apply; a bad value is `bad_params`; the checks still warn to verify the store's limits.
#[test]
fn caps_are_read_from_regia_toml_with_defaults() {
    let defaults = ChunkRules::from_manifest_toml("").expect("empty");
    let d = defaults.android_limits();
    assert_eq!(d, AndroidPackLimits::default());
    assert_eq!(d.max_packs, 50);
    assert!(d.max_pack_bytes > 0 && d.max_total_bytes >= d.max_pack_bytes);

    let set = ChunkRules::from_manifest_toml(
        "[content]\nandroid_pack_limit = 12\nandroid_pack_max_size = \"256M\"\nandroid_total_max_size = 3221225472\n",
    )
    .expect("caps");
    assert_eq!(
        set.android_limits(),
        AndroidPackLimits {
            max_packs: 12,
            max_pack_bytes: 256 * MIB,
            max_total_bytes: 3 << 30,
        }
    );
    for bad in [
        "[content]\nandroid_pack_max_size = \"lots\"\n",
        "[content]\nandroid_total_max_size = -1\n",
        "[content]\nandroid_pack_max_size = 0\n",
    ] {
        let err = ChunkRules::from_manifest_toml(bad).expect_err(bad);
        assert_eq!(err.reason(), "bad_params", "{bad}");
    }

    let ok = manifest(&[
        ("base", Delivery::Install, MIB),
        ("arena", Delivery::OnDemand, MIB),
    ]);
    let warnings = check_android_pack_limits(&ok, &d).expect("within limits");
    assert!(
        warnings.iter().any(|w| w.contains("verify")),
        "the store's limits change: {warnings:?}"
    );
}

fn id(n: u128) -> AssetId {
    AssetId(Guid::from_u128(n))
}

fn rec(n: u128, path: &str, deps: &[u128], tags: &[(&str, &str)]) -> RegistryEntry {
    RegistryEntry {
        id: id(n),
        path: format!("assets/{path}"),
        type_path: "regia_asset::CpuMesh".into(),
        dependencies: deps.iter().map(|d| id(*d)).collect(),
        tags: tags
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        size: 0,
    }
}

const RULES: &str = r#"
[cook.chunks.arena]
include = ["levels/arena/**"]
delivery = "on_demand"
"#;

/// A base asset referencing an asset of another chunk through a reference marked optional is a
/// warning (`chunk_base_reference`, severity warning); the same reference without the mark stays a
/// cook error.
#[test]
fn an_optional_base_reference_is_a_warning_and_a_plain_one_stays_an_error() {
    let reg = AssetRegistry::from_entries([
        rec(
            1,
            "ui/menu.level.ron",
            &[3, 4],
            &[(OPTIONAL_REFERENCE_TAG, "levels/arena/trophy.glb")],
        ),
        rec(3, "levels/arena/trophy.glb", &[], &[]),
        rec(4, "levels/arena/boss.glb", &[], &[]),
    ]);
    let rules = ChunkRules::from_manifest_toml(RULES).expect("rules");
    let a = assign(&reg, &rules, &[]).expect("assign");
    let optional = optional_references(&reg);
    assert_eq!(optional.len(), 1, "{optional:?}");
    assert!(optional.contains(&(id(1), id(3))));

    let problems = check_references_with(&reg, &a, &rules, &optional);
    let rows: Vec<(AssetId, &str, Severity)> = problems
        .iter()
        .map(|p| (p.target, p.reason, p.severity))
        .collect();
    assert_eq!(
        rows,
        [
            (id(3), "chunk_base_reference", Severity::Warning),
            (id(4), "chunk_base_reference", Severity::Error),
        ]
    );
    assert!(
        problems[0].message.contains("optional"),
        "{}",
        problems[0].message
    );

    // Without the optional set (the old entry point) both stay errors.
    let plain = check_references(&reg, &a, &rules);
    assert!(plain.iter().all(|p| p.severity == Severity::Error), "{plain:?}");
}

/// The mark lists targets by path glob (comma separated); a glob that matches no dependency marks
/// nothing, and a mark never relaxes chunk-to-unlisted-chunk references (only base references are
/// warnings, per spec 40 § 2.2).
#[test]
fn optional_marks_match_dependency_paths_by_glob_and_only_relax_base_references() {
    let reg = AssetRegistry::from_entries([
        rec(
            1,
            "ui/menu.level.ron",
            &[3, 4],
            &[(OPTIONAL_REFERENCE_TAG, "levels/arena/**, nothing/*")],
        ),
        rec(
            2,
            "levels/forest/f.level.ron",
            &[3],
            &[(OPTIONAL_REFERENCE_TAG, "levels/arena/**")],
        ),
        rec(3, "levels/arena/trophy.glb", &[], &[]),
        rec(4, "levels/arena/boss.glb", &[], &[]),
    ]);
    let rules = ChunkRules::from_manifest_toml(&format!(
        "{RULES}\n[cook.chunks.forest]\ninclude = [\"levels/forest/**\"]\n"
    ))
    .expect("rules");
    let a = assign(&reg, &rules, &[]).expect("assign");
    let optional = optional_references(&reg);
    assert!(optional.contains(&(id(1), id(3))) && optional.contains(&(id(1), id(4))));
    let problems = check_references_with(&reg, &a, &rules, &optional);
    let rows: Vec<(&str, &str, Severity)> = problems
        .iter()
        .map(|p| (p.chunk.as_str(), p.reason, p.severity))
        .collect();
    assert_eq!(
        rows,
        [
            ("base", "chunk_base_reference", Severity::Warning),
            ("base", "chunk_base_reference", Severity::Warning),
            ("forest", "chunk_unlisted_reference", Severity::Error),
        ]
    );
}

type WriteResult = Result<(ContentManifest, regia_asset_pipeline::chunks::ChunkWriteReport), ChunkError>;

/// Exercise the writer used by the package auto-cook with small configured caps.
fn write_android_chunks(
    pack_cap: u64,
    total_cap: u64,
    compress: bool,
) -> (regia_test_utils::TempDir, WriteResult) {
    use regia_asset::{AssetManifest, ManifestEntry};
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_chunks};
    let root = regia_test_utils::TempDir::new("android-caps-before-write");
    let cache = root.join("cache");
    std::fs::create_dir_all(&cache).expect("cache");
    let mut cooked = AssetManifest::default();
    let mut registry = Vec::new();
    for n in 1..=2 {
        let asset = id(n);
        let path = format!("assets/pack{n}/data.bin");
        regia_test_utils::write_atomic(&cache.join(regia_asset::cooked_file_name(asset)), &[42; 128])
            .expect("payload");
        cooked.entries.push(ManifestEntry {
            id: asset,
            path: path.clone(),
            type_path: "regia_asset::CookedData".into(),
        });
        registry.push(rec(n, &format!("pack{n}/data.bin"), &[], &[]));
    }
    cooked.write_to_cache(&cache).expect("manifest");
    let rules = ChunkRules::from_manifest_toml(&format!(
        r#"
[content]
android_pack_max_size = {pack_cap}
android_total_max_size = {total_cap}
[cook.chunks.pack1]
include = ["pack1/**"]
delivery = "on_demand"
[cook.chunks.pack2]
include = ["pack2/**"]
delivery = "on_demand"
"#
    ))
    .expect("rules");
    let assignment = assign(&AssetRegistry::from_entries(registry), &rules, &[]).expect("assign");
    let result = write_chunks(
        &cache,
        &root.join("paks"),
        &assignment,
        &rules,
        &ChunkWriteOptions {
            platform: "android".into(),
            compress,
            build_id: "caps-test".into(),
            ..Default::default()
        },
    );
    (root, result)
}

/// A configured per-pack cap rejects before any output is created (512 MiB remains the default).
#[test]
fn android_pack_over_512_mib_fails_pack_limit() {
    assert_eq!(AndroidPackLimits::default().max_pack_bytes, 512 * MIB);
    let (root, result) = write_android_chunks(1, 4 << 30, false);
    let error = result.expect_err("per-pack cap");
    assert_eq!(error.reason(), "pack_limit");
    assert!(matches!(error, ChunkError::PackSize { scope: "pack", .. }));
    assert!(!root.join("paks").exists(), "rejection must precede pack output");
}

/// Legal individual packs still fail before output when their aggregate is over the total cap.
#[test]
fn android_total_over_cap_fails_pack_limit() {
    assert_eq!(AndroidPackLimits::default().max_total_bytes, 4 << 30);
    let (root, result) = write_android_chunks(512 * MIB, 1, false);
    let error = result.expect_err("total cap");
    assert_eq!(error.reason(), "pack_limit");
    assert!(matches!(error, ChunkError::PackSize { scope: "total", .. }));
    assert!(!root.join("paks").exists(), "rejection must precede pack output");
}

/// The same input publishes when both caps permit it.
#[test]
fn android_under_both_caps_still_packages() {
    let (root, result) = write_android_chunks(512 * MIB, 4 << 30, false);
    let (manifest, report) = result.expect("legal packs");
    assert_eq!(manifest.chunks.len(), 3);
    assert_eq!(report.written.len(), 3);
    for chunk in manifest.chunks {
        assert_eq!(
            std::fs::metadata(root.join("paks").join(chunk.file))
                .expect("pak")
                .len(),
            chunk.size
        );
    }
}

/// Exact encoded-byte boundaries hold with and without compression; one byte below fails.
#[test]
fn android_caps_use_exact_encoded_lengths_at_the_boundary() {
    let mut raw_size = 0;
    for compress in [false, true] {
        let (_root, result) = write_android_chunks(512 * MIB, 4 << 30, compress);
        let (manifest, _) = result.expect("measure legal packs");
        let pack_size = manifest
            .chunks
            .iter()
            .filter(|c| c.delivery == Delivery::OnDemand)
            .map(|c| c.size)
            .max()
            .expect("pack");
        let total = manifest.chunks.iter().map(|c| c.size).sum();
        if compress {
            assert!(pack_size < raw_size, "fixture must exercise compression");
        } else {
            raw_size = pack_size;
        }
        let (_root, result) = write_android_chunks(pack_size, total, compress);
        assert!(result.is_ok(), "exact caps: {result:?}");
        let (root, result) = write_android_chunks(pack_size - 1, total, compress);
        assert_eq!(result.expect_err("one byte over pack cap").reason(), "pack_limit");
        assert!(!root.join("paks").exists());
        let (root, result) = write_android_chunks(pack_size, total - 1, compress);
        assert_eq!(
            result.expect_err("one byte over total cap").reason(),
            "pack_limit"
        );
        assert!(!root.join("paks").exists());
    }
}

/// A rejected replacement never changes an earlier successful publication.
#[test]
fn android_cap_rejection_preserves_previous_output() {
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_chunks};
    let (root, result) = write_android_chunks(512 * MIB, 4 << 30, false);
    result.expect("initial publication");
    let output = root.join("paks");
    let snapshot = || {
        let mut files = std::collections::BTreeMap::new();
        for entry in std::fs::read_dir(&output).expect("output") {
            let entry = entry.expect("entry");
            files.insert(entry.file_name(), std::fs::read(entry.path()).expect("bytes"));
        }
        files
    };
    let before = snapshot();
    let rules = ChunkRules::from_manifest_toml("[content]\nandroid_total_max_size = 1\n").expect("rules");
    let registry = AssetRegistry::from_entries([
        rec(1, "pack1/data.bin", &[], &[]),
        rec(2, "pack2/data.bin", &[], &[]),
    ]);
    let assignment = assign(&registry, &rules, &[]).expect("assignment");
    let error = write_chunks(
        &root.join("cache"),
        &output,
        &assignment,
        &rules,
        &ChunkWriteOptions {
            platform: "android".into(),
            build_id: "replacement".into(),
            ..Default::default()
        },
    )
    .expect_err("total cap");
    assert_eq!(error.reason(), "pack_limit");
    assert_eq!(
        snapshot(),
        before,
        "all previous bytes and file names survive rejection"
    );
}

struct AndroidDlcFixture {
    root: regia_test_utils::TempDir,
    dlc_cache: std::path::PathBuf,
    base_manifest: ContentManifest,
    base_reg: AssetRegistry,
    dlc_reg: AssetRegistry,
}

/// Write a frozen Android base plus a v2 cooked cache/registry containing additional DLC assets.
fn android_dlc_fixture(
    tag: &str,
    base_toml: &str,
    base_assets: &[(u128, &str, Vec<u8>)],
    dlc_assets: &[(u128, &str, Vec<u8>, Vec<u128>)],
) -> AndroidDlcFixture {
    use regia_asset::{AssetManifest, ManifestEntry};
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_chunks};

    let root = regia_test_utils::TempDir::new(tag);
    let base_cache = root.join("v1/cache");
    std::fs::create_dir_all(&base_cache).expect("base cache");
    let mut base_cooked = AssetManifest::default();
    let mut base_entries = Vec::new();
    for (n, rel, payload) in base_assets {
        let asset = id(*n);
        let path = format!("assets/{rel}");
        regia_test_utils::write_atomic(&base_cache.join(regia_asset::cooked_file_name(asset)), payload)
            .expect("base payload");
        base_cooked.entries.push(ManifestEntry {
            id: asset,
            path,
            type_path: "regia_asset::CookedData".into(),
        });
        base_entries.push(rec(*n, rel, &[], &[]));
    }
    base_cooked.write_to_cache(&base_cache).expect("base manifest");
    let base_reg = AssetRegistry::from_entries(base_entries.clone());
    let base_rules = ChunkRules::from_manifest_toml(base_toml).expect("base rules");
    let base_assign = assign(&base_reg, &base_rules, &[]).expect("base assign");
    let (base_manifest, _) = write_chunks(
        &base_cache,
        &root.join("v1/paks"),
        &base_assign,
        &base_rules,
        &ChunkWriteOptions {
            platform: "android".into(),
            compress: false,
            build_id: "dlc-base-1".into(),
            ..Default::default()
        },
    )
    .expect("base paks");

    let dlc_cache = root.join("v2/cache");
    std::fs::create_dir_all(&dlc_cache).expect("dlc cache");
    let mut dlc_cooked = base_cooked;
    for (n, _, payload) in base_assets {
        let asset = id(*n);
        regia_test_utils::write_atomic(&dlc_cache.join(regia_asset::cooked_file_name(asset)), payload)
            .expect("copied base payload");
    }
    let mut dlc_entries = base_entries;
    for (n, rel, payload, deps) in dlc_assets {
        let asset = id(*n);
        let path = format!("assets/{rel}");
        regia_test_utils::write_atomic(&dlc_cache.join(regia_asset::cooked_file_name(asset)), payload)
            .expect("dlc payload");
        dlc_cooked.entries.push(ManifestEntry {
            id: asset,
            path,
            type_path: "regia_asset::CookedData".into(),
        });
        dlc_entries.push(rec(*n, rel, deps, &[]));
    }
    dlc_cooked.write_to_cache(&dlc_cache).expect("dlc manifest");
    let dlc_reg = AssetRegistry::from_entries(dlc_entries);
    AndroidDlcFixture {
        root,
        dlc_cache,
        base_manifest,
        base_reg,
        dlc_reg,
    }
}

/// An Android on-demand DLC under the project's caps is written, exact per-pack boundaries pass,
/// one byte over `android_pack_max_size` returns `pack_limit` without creating the pak or staging
/// output, and a rejected replacement leaves an earlier published DLC intact.
#[test]
fn android_dlc_under_caps_publishes_and_over_pack_cap_fails_without_output() {
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_dlc};

    let AndroidDlcFixture {
        root,
        dlc_cache,
        base_manifest,
        base_reg,
        dlc_reg,
    } = android_dlc_fixture(
        "android-dlc-pack-cap",
        "",
        &[(1, "ui/menu.png", vec![11; 256])],
        &[
            (20, "dlc/island.bin", vec![22; 192], vec![1, 21]),
            (21, "dlc/sand.bin", vec![33; 192], vec![]),
        ],
    );
    let opts = ChunkWriteOptions {
        platform: "android".into(),
        compress: false,
        build_id: "dlc-v2".into(),
        ..Default::default()
    };
    let default_rules = ChunkRules::from_manifest_toml(
        "[cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"on_demand\"\n",
    )
    .expect("rules");
    let out_ok = root.join("dlc_ok");
    let entry = write_dlc(
        &dlc_cache,
        &out_ok,
        &dlc_reg,
        &default_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("on-demand Android DLC under default caps must publish");
    assert_eq!(entry.name, "island");
    assert_eq!(entry.delivery, Delivery::OnDemand);
    assert_eq!(entry.assets, 2, "base dependency stays out of the DLC");
    let pak_path = out_ok.join("island.fpak");
    assert!(pak_path.is_file());
    assert!(out_ok.join("island.chunk.ron").is_file());
    assert!(out_ok.join("island.chunk-map.bin").is_file());
    assert_eq!(std::fs::metadata(&pak_path).expect("pak").len(), entry.size);

    // Exact per-pack boundary succeeds.
    let exact_rules = ChunkRules::from_manifest_toml(&format!(
        "[content]\nandroid_pack_max_size = {}\n\
         [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"on_demand\"\n",
        entry.size
    ))
    .expect("exact rules");
    let out_exact = root.join("dlc_exact");
    write_dlc(
        &dlc_cache,
        &out_exact,
        &dlc_reg,
        &exact_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("exact per-pack cap passes");

    // One byte over `android_pack_max_size` returns `pack_limit` and creates no output.
    let over_rules = ChunkRules::from_manifest_toml(&format!(
        "[content]\nandroid_pack_max_size = {}\n\
         [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"on_demand\"\n",
        entry.size - 1
    ))
    .expect("over rules");
    let out_over = root.join("dlc_over");
    let err = write_dlc(
        &dlc_cache,
        &out_over,
        &dlc_reg,
        &over_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect_err("one byte over per-pack cap must fail");
    assert_eq!(err.reason(), "pack_limit");
    assert!(
        matches!(
            &err,
            ChunkError::PackSize {
                scope: "pack",
                bytes,
                limit,
                chunks,
            } if *bytes == entry.size && *limit == entry.size - 1 && chunks == &["island".to_owned()]
        ),
        "unexpected error: {err:?}"
    );
    assert!(
        !out_over.exists(),
        "rejected DLC must not create output or staging directory"
    );

    // A rejected replacement into an existing directory preserves the earlier published DLC.
    let snapshot = || {
        let mut files = std::collections::BTreeMap::new();
        for item in std::fs::read_dir(&out_ok).expect("out_ok") {
            let item = item.expect("entry");
            files.insert(item.file_name(), std::fs::read(item.path()).expect("bytes"));
        }
        files
    };
    let before = snapshot();
    let err = write_dlc(
        &dlc_cache,
        &out_ok,
        &dlc_reg,
        &over_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect_err("rejected replacement");
    assert_eq!(err.reason(), "pack_limit");
    assert_eq!(snapshot(), before, "existing published DLC stays untouched");
}

/// Android DLC total, pack-count, fast-follow and pack-name collision checks account for the
/// frozen base manifest's store chunks (ignoring `external` chunks and never counting an empty
/// staging `base`).
#[test]
fn android_dlc_total_cap_counts_frozen_base_store_chunks() {
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_dlc};

    let base_toml = r#"
[cook.chunks.dlc-a]
include = ["pack1/**"]
delivery = "on_demand"
[cook.chunks.ext]
include = ["ext/**"]
delivery = "external"
"#;
    let AndroidDlcFixture {
        root,
        dlc_cache,
        base_manifest,
        base_reg,
        dlc_reg,
    } = android_dlc_fixture(
        "android-dlc-total-cap",
        base_toml,
        &[
            (1, "ui/menu.png", vec![1; 2048]),
            (2, "pack1/a.bin", vec![2; 1024]),
            (3, "ext/big.bin", vec![3; 8192]),
        ],
        &[
            (20, "dlc/island.bin", vec![4; 512], vec![1]),
            (21, "collision/c.bin", vec![5; 128], vec![]),
        ],
    );
    let opts = ChunkWriteOptions {
        platform: "android".into(),
        compress: false,
        build_id: "dlc-v2".into(),
        ..Default::default()
    };

    let base_store_total: u64 = base_manifest
        .chunks
        .iter()
        .filter(|c| c.delivery != Delivery::External)
        .map(|c| c.size)
        .sum();
    let ext_size = base_manifest.chunk("ext").expect("ext").size;
    assert!(
        ext_size > base_store_total,
        "fixture makes external chunk exceed store total"
    );

    // Check both on_demand and install-delivery DLCs against the exact real store total.
    for delivery in ["on_demand", "install"] {
        let probe_rules = ChunkRules::from_manifest_toml(&format!(
            "[cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"{delivery}\"\n"
        ))
        .expect("probe rules");
        let probe = write_dlc(
            &dlc_cache,
            &root.join(format!("probe_{delivery}")),
            &dlc_reg,
            &probe_rules,
            "island",
            (&base_manifest, &base_reg),
            &opts,
        )
        .expect("probe dlc");
        let combined = base_store_total + probe.size;

        // Exact combined store total passes (proves empty staging base is not double-counted
        // and external base chunks are excluded).
        let exact_rules = ChunkRules::from_manifest_toml(&format!(
            "[content]\nandroid_total_max_size = {combined}\n\
             [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"{delivery}\"\n"
        ))
        .expect("exact total rules");
        write_dlc(
            &dlc_cache,
            &root.join(format!("exact_{delivery}")),
            &dlc_reg,
            &exact_rules,
            "island",
            (&base_manifest, &base_reg),
            &opts,
        )
        .unwrap_or_else(|e| panic!("exact total cap for {delivery} DLC failed: {e}"));

        // One byte below combined store total fails with `pack_limit` (scope "total") before output.
        let over_rules = ChunkRules::from_manifest_toml(&format!(
            "[content]\nandroid_total_max_size = {}\n\
             [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"{delivery}\"\n",
            combined - 1
        ))
        .expect("over total rules");
        let out_over = root.join(format!("over_total_{delivery}"));
        let err = write_dlc(
            &dlc_cache,
            &out_over,
            &dlc_reg,
            &over_rules,
            "island",
            (&base_manifest, &base_reg),
            &opts,
        )
        .expect_err("one byte over total cap must fail");
        assert_eq!(err.reason(), "pack_limit");
        assert!(
            matches!(
                &err,
                ChunkError::PackSize {
                    scope: "total",
                    bytes,
                    limit,
                    ..
                } if *bytes == combined && *limit == combined - 1
            ),
            "unexpected total error for {delivery}: {err:?}"
        );
        assert!(
            !out_over.exists(),
            "rejected {delivery} DLC must not create output"
        );
    }

    // An external DLC does not count toward the store total.
    let ext_dlc_rules = ChunkRules::from_manifest_toml(&format!(
        "[content]\nandroid_total_max_size = {base_store_total}\n\
         [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"external\"\n"
    ))
    .expect("external dlc rules");
    write_dlc(
        &dlc_cache,
        &root.join("ext_dlc"),
        &dlc_reg,
        &ext_dlc_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("external DLC does not push store total over cap");

    // Pack count limit counts frozen base packs (`dlc-a`) plus the new DLC (`island`).
    let count_over_rules = ChunkRules::from_manifest_toml(
        "[content]\nandroid_pack_limit = 1\n\
         [cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"on_demand\"\n",
    )
    .expect("count over");
    let out_count = root.join("over_count");
    let err = write_dlc(
        &dlc_cache,
        &out_count,
        &dlc_reg,
        &count_over_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect_err("base pack + dlc pack exceeds android_pack_limit = 1");
    assert_eq!(err.reason(), "pack_limit");
    assert!(matches!(
        err,
        ChunkError::PackLimit {
            count: 2,
            limit: 1,
            ..
        }
    ));
    assert!(!out_count.exists());

    // Pack-name collision with frozen base pack (`dlc-a` vs `dlc_a`) fails before output.
    let collide_rules = ChunkRules::from_manifest_toml(
        "[cook.chunks.dlc_a]\ninclude = [\"collision/**\"]\ndelivery = \"on_demand\"\n",
    )
    .expect("collision rules");
    let out_collide = root.join("collide");
    let err = write_dlc(
        &dlc_cache,
        &out_collide,
        &dlc_reg,
        &collide_rules,
        "dlc_a",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect_err("pack name collision with frozen base");
    assert_eq!(err.reason(), "pack_name_collision");
    assert!(matches!(err, ChunkError::PackNameCollision(..)));
    assert!(!out_collide.exists());

    // A legal fast-follow DLC publishes when the frozen base has no fast-follow pack,
    // and fails before output when the frozen base already has one.
    let ff_rules = ChunkRules::from_manifest_toml(
        "[cook.chunks.island]\ninclude = [\"dlc/**\"]\ndelivery = \"fast_follow\"\n",
    )
    .expect("fast_follow rules");
    let out_ff_ok = root.join("ff_ok");
    let ff_entry = write_dlc(
        &dlc_cache,
        &out_ff_ok,
        &dlc_reg,
        &ff_rules,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("fast_follow DLC publishes when base has no fast_follow pack");
    assert_eq!(ff_entry.delivery, Delivery::FastFollow);
    assert!(out_ff_ok.join("island.fpak").is_file());

    let mut base_with_ff = base_manifest.clone();
    base_with_ff
        .chunks
        .push(entry("existing_ff", Delivery::FastFollow, 128));
    let out_ff_over = root.join("ff_over");
    let err = write_dlc(
        &dlc_cache,
        &out_ff_over,
        &dlc_reg,
        &ff_rules,
        "island",
        (&base_with_ff, &base_reg),
        &opts,
    )
    .expect_err("second fast_follow pack must fail");
    assert_eq!(err.reason(), "pack_limit");
    assert!(matches!(
        err,
        ChunkError::PackLimit {
            count: 2,
            limit: 1,
            ..
        }
    ));
    assert!(!out_ff_over.exists());
}

fn dlc_rule(name: &str, include: &str, delivery: &str, extra: &str) -> ChunkRules {
    ChunkRules::from_manifest_toml(&format!(
        "{extra}[cook.chunks.{name}]\ninclude = [\"{include}\"]\ndelivery = \"{delivery}\"\n"
    ))
    .unwrap_or_else(|e| panic!("rules for {name}: {e}"))
}

fn dir_bytes(dir: &std::path::Path) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for item in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
        let item = item.expect("entry");
        if item.path().is_file() {
            files.insert(item.file_name(), std::fs::read(item.path()).expect("bytes"));
        }
    }
    files
}

/// Android caps count `<chunk>.chunk.ron` packs already published in the output directory and
/// DLC entries the caller folded onto the base manifest (`--against`), and still measure a
/// same-named replacement only once. `external` siblings stay outside the store total.
#[test]
fn android_dlc_caps_count_already_published_sibling_packs() {
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_dlc};

    let AndroidDlcFixture {
        root,
        dlc_cache,
        base_manifest,
        base_reg,
        dlc_reg,
    } = android_dlc_fixture(
        "android-dlc-sibling-caps",
        "",
        &[(1, "ui/menu.png", vec![1; 256])],
        &[
            (20, "dlc/island.bin", vec![2; 400], vec![]),
            (21, "dlc/beach.bin", vec![3; 400], vec![]),
            (22, "dlc/depot.bin", vec![4; 8000], vec![]),
        ],
    );
    let opts = ChunkWriteOptions {
        platform: "android".into(),
        compress: false,
        build_id: "dlc-v2".into(),
        ..Default::default()
    };
    let base = (&base_manifest, &base_reg);
    let base_store: u64 = base_manifest
        .chunks
        .iter()
        .filter(|c| c.delivery != Delivery::External)
        .map(|c| c.size)
        .sum();

    // Replacing the same fast-follow chunk counts it once. A second fast-follow name does not.
    let island_ff = dlc_rule("island", "dlc/island.bin", "fast_follow", "");
    let ff_out = root.join("ff_out");
    write_dlc(&dlc_cache, &ff_out, &dlc_reg, &island_ff, "island", base, &opts)
        .expect("first fast_follow publishes");
    write_dlc(&dlc_cache, &ff_out, &dlc_reg, &island_ff, "island", base, &opts)
        .expect("replacing the same fast_follow chunk still publishes");
    let before_second = dir_bytes(&ff_out);
    let beach_ff = dlc_rule("beach", "dlc/beach.bin", "fast_follow", "");
    let err = write_dlc(&dlc_cache, &ff_out, &dlc_reg, &beach_ff, "beach", base, &opts)
        .expect_err("second fast_follow pack");
    assert_eq!(err.reason(), "pack_limit");
    assert!(
        matches!(
            &err,
            ChunkError::PackLimit {
                count: 2,
                limit: 1,
                chunks,
            } if chunks.iter().any(|c| c == "island") && chunks.iter().any(|c| c == "beach")
        ),
        "unexpected fast_follow error: {err:?}"
    );
    assert!(!ff_out.join("beach.fpak").exists());
    assert!(!ff_out.join("beach.chunk.ron").exists());
    assert_eq!(dir_bytes(&ff_out), before_second, "first fast_follow pack stays");

    // A sibling outside `out` counts only when the caller folds it onto the manifest, which is
    // how `regia content dlc` passes `--against`.
    let beside = root.join("beside");
    write_dlc(&dlc_cache, &beside, &dlc_reg, &island_ff, "island", base, &opts).expect("beside pack");
    let ignored = root.join("ignored_beside");
    write_dlc(&dlc_cache, &ignored, &dlc_reg, &beach_ff, "beach", base, &opts)
        .expect("write_dlc does not scan directories other than out");
    let mut with_beside = base_manifest.clone();
    let skipped = with_beside.add_dlc_entries(&beside);
    assert!(
        skipped.iter().all(|w| w.contains("already listed")),
        "beside entry must join the manifest, skipped: {skipped:?}"
    );
    assert!(with_beside.chunk("island").is_some(), "folded fast_follow pack");
    let fresh = root.join("count_beside");
    let err = write_dlc(
        &dlc_cache,
        &fresh,
        &dlc_reg,
        &beach_ff,
        "beach",
        (&with_beside, &base_reg),
        &opts,
    )
    .expect_err("folded --against entries count toward the fast_follow cap");
    assert_eq!(err.reason(), "pack_limit");
    assert!(matches!(
        err,
        ChunkError::PackLimit {
            count: 2,
            limit: 1,
            ..
        }
    ));
    assert!(!fresh.exists(), "rejected DLC creates no output");
    assert!(beside.join("island.fpak").is_file());

    // Pack-name collision with a sibling already in `out` (`shore-a` / `shore_a`).
    let shore_a = dlc_rule("shore-a", "dlc/island.bin", "on_demand", "");
    let shore_us = dlc_rule("shore_a", "dlc/beach.bin", "on_demand", "");
    let name_out = root.join("name_out");
    write_dlc(&dlc_cache, &name_out, &dlc_reg, &shore_a, "shore-a", base, &opts).expect("shore-a");
    let before_name = dir_bytes(&name_out);
    let err = write_dlc(&dlc_cache, &name_out, &dlc_reg, &shore_us, "shore_a", base, &opts)
        .expect_err("sibling pack name collision");
    assert_eq!(err.reason(), "pack_name_collision");
    assert!(matches!(err, ChunkError::PackNameCollision(..)));
    assert!(!name_out.join("shore_a.fpak").exists());
    assert_eq!(dir_bytes(&name_out), before_name);

    // Store total is frozen base + every published on-demand sibling + the new pak.
    let island_od = dlc_rule("island", "dlc/island.bin", "on_demand", "");
    let total_out = root.join("total_out");
    let island = write_dlc(
        &dlc_cache, &total_out, &dlc_reg, &island_od, "island", base, &opts,
    )
    .expect("island on_demand");
    let beach_probe = write_dlc(
        &dlc_cache,
        &root.join("beach_probe"),
        &dlc_reg,
        &dlc_rule("beach", "dlc/beach.bin", "on_demand", ""),
        "beach",
        base,
        &opts,
    )
    .expect("beach probe");
    let combined = base_store + island.size + beach_probe.size;
    let before_total = dir_bytes(&total_out);
    let err = write_dlc(
        &dlc_cache,
        &total_out,
        &dlc_reg,
        &dlc_rule(
            "beach",
            "dlc/beach.bin",
            "on_demand",
            &format!("[content]\nandroid_total_max_size = {}\n", combined - 1),
        ),
        "beach",
        base,
        &opts,
    )
    .expect_err("one byte over the store total that includes the sibling");
    assert_eq!(err.reason(), "pack_limit");
    assert!(
        matches!(
            &err,
            ChunkError::PackSize {
                scope: "total",
                bytes,
                limit,
                ..
            } if *bytes == combined && *limit == combined - 1
        ),
        "unexpected total error: {err:?}"
    );
    assert!(!total_out.join("beach.fpak").exists());
    assert_eq!(
        dir_bytes(&total_out),
        before_total,
        "sibling pak stays on total rejection"
    );
    write_dlc(
        &dlc_cache,
        &total_out,
        &dlc_reg,
        &dlc_rule(
            "beach",
            "dlc/beach.bin",
            "on_demand",
            &format!("[content]\nandroid_total_max_size = {combined}\n"),
        ),
        "beach",
        base,
        &opts,
    )
    .expect("exact store total including the sibling publishes");
    assert!(total_out.join("beach.fpak").is_file());

    // An already published external pack does not consume the store total.
    let depot = dlc_rule("depot", "dlc/depot.bin", "external", "");
    let ext_out = root.join("ext_out");
    let depot_entry = write_dlc(&dlc_cache, &ext_out, &dlc_reg, &depot, "depot", base, &opts).expect("depot");
    assert!(
        depot_entry.size > island.size,
        "external sibling is large enough to matter"
    );
    write_dlc(
        &dlc_cache,
        &ext_out,
        &dlc_reg,
        &dlc_rule(
            "island",
            "dlc/island.bin",
            "on_demand",
            &format!(
                "[content]\nandroid_total_max_size = {}\n",
                base_store + island.size
            ),
        ),
        "island",
        base,
        &opts,
    )
    .expect("external sibling is outside the store total");
}

/// A published `<chunk>.chunk.ron` whose chunk the measured manifest already lists still counts
/// in the Android caps. The store bundles the published pak, so the row is measured with the
/// larger of the two sizes and the stricter delivery. Before this, the sidecar was skipped and the
/// listed row's size and delivery stood in for the pak.
#[test]
fn android_dlc_caps_count_a_published_pack_whose_name_is_already_listed() {
    use regia_asset_pipeline::chunks::{ChunkWriteOptions, write_dlc};

    let AndroidDlcFixture {
        root,
        dlc_cache,
        base_manifest,
        base_reg,
        dlc_reg,
    } = android_dlc_fixture(
        "android-dlc-listed-sidecar",
        "",
        &[(1, "ui/menu.png", vec![1; 256])],
        &[
            (20, "dlc/island.bin", vec![2; 400], vec![]),
            (21, "dlc/beach.bin", vec![3; 400], vec![]),
        ],
    );
    let opts = ChunkWriteOptions {
        platform: "android".into(),
        compress: false,
        build_id: "dlc-v2".into(),
        ..Default::default()
    };
    let base_store: u64 = base_manifest
        .chunks
        .iter()
        .filter(|c| c.delivery != Delivery::External)
        .map(|c| c.size)
        .sum();
    // The frozen manifest lists `island` as a one-byte install chunk.
    let mut frozen = base_manifest.clone();
    frozen.chunks.push(entry("island", Delivery::Install, 1));
    let base = (&frozen, &base_reg);

    // `island` republished as fast-follow into `out`, then a second fast-follow name.
    let island_ff = dlc_rule("island", "dlc/island.bin", "fast_follow", "");
    let beach_ff = dlc_rule("beach", "dlc/beach.bin", "fast_follow", "");
    let ff_out = root.join("ff_out");
    let island = write_dlc(&dlc_cache, &ff_out, &dlc_reg, &island_ff, "island", base, &opts)
        .expect("island as fast_follow replaces the install row for its own publish");
    assert_eq!(island.delivery, Delivery::FastFollow);
    let before = dir_bytes(&ff_out);
    let err = write_dlc(&dlc_cache, &ff_out, &dlc_reg, &beach_ff, "beach", base, &opts)
        .expect_err("the published fast_follow `island` pak counts, not the install row");
    assert_eq!(err.reason(), "pack_limit");
    assert!(
        matches!(
            &err,
            ChunkError::PackLimit {
                count: 2,
                limit: 1,
                chunks,
            } if chunks.iter().any(|c| c == "island") && chunks.iter().any(|c| c == "beach")
        ),
        "unexpected fast_follow error: {err:?}"
    );
    assert!(!ff_out.join("beach.fpak").exists());
    assert_eq!(dir_bytes(&ff_out), before, "rejected DLC leaves out unchanged");

    // The store total uses the published pak's size, not the one-byte row.
    let island_od = dlc_rule("island", "dlc/island.bin", "on_demand", "");
    let beach_od = dlc_rule("beach", "dlc/beach.bin", "on_demand", "");
    let total_out = root.join("total_out");
    let island = write_dlc(
        &dlc_cache, &total_out, &dlc_reg, &island_od, "island", base, &opts,
    )
    .expect("island on_demand");
    assert!(island.size > 1, "published pak is larger than the listed row");
    let beach_probe = write_dlc(
        &dlc_cache,
        &root.join("beach_probe"),
        &dlc_reg,
        &beach_od,
        "beach",
        base,
        &opts,
    )
    .expect("beach probe");
    let combined = base_store + island.size + beach_probe.size;
    let capped = |limit: u64| {
        dlc_rule(
            "beach",
            "dlc/beach.bin",
            "on_demand",
            &format!("[content]\nandroid_total_max_size = {limit}\n"),
        )
    };
    let before = dir_bytes(&total_out);
    let err = write_dlc(
        &dlc_cache,
        &total_out,
        &dlc_reg,
        &capped(combined - 1),
        "beach",
        base,
        &opts,
    )
    .expect_err("one byte over the total that holds the published island pak");
    assert_eq!(err.reason(), "pack_limit");
    assert!(
        matches!(
            &err,
            ChunkError::PackSize {
                scope: "total",
                bytes,
                limit,
                ..
            } if *bytes == combined && *limit == combined - 1
        ),
        "unexpected total error: {err:?}"
    );
    assert_eq!(dir_bytes(&total_out), before, "rejected DLC leaves out unchanged");
    let beach = write_dlc(
        &dlc_cache,
        &total_out,
        &dlc_reg,
        &capped(combined),
        "beach",
        base,
        &opts,
    )
    .expect("exact store total publishes");
    assert_eq!(
        beach.mount_order, beach_probe.mount_order,
        "a folded sidecar does not move the frozen mount position"
    );

    // Two published copies of `island`, one beside the base (folded by the caller, as
    // `regia content dlc` folds `--against`) as on_demand and one in `out` as fast_follow:
    // the fast_follow copy counts.
    let against = root.join("against");
    write_dlc(
        &dlc_cache,
        &against,
        &dlc_reg,
        &island_od,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("island on_demand beside the base");
    let mut with_against = base_manifest.clone();
    let skipped = with_against.add_dlc_entries(&against);
    assert!(
        skipped.is_empty(),
        "against entry joins the manifest: {skipped:?}"
    );
    let both_out = root.join("both_out");
    write_dlc(
        &dlc_cache,
        &both_out,
        &dlc_reg,
        &island_ff,
        "island",
        (&base_manifest, &base_reg),
        &opts,
    )
    .expect("island fast_follow in out");
    let err = write_dlc(
        &dlc_cache,
        &both_out,
        &dlc_reg,
        &beach_ff,
        "beach",
        (&with_against, &base_reg),
        &opts,
    )
    .expect_err("the fast_follow copy in out counts over the on_demand copy beside the base");
    assert_eq!(err.reason(), "pack_limit");
    assert!(matches!(
        err,
        ChunkError::PackLimit {
            count: 2,
            limit: 1,
            ..
        }
    ));
    assert!(!both_out.join("beach.fpak").exists());
}

/// `fold_published_dlc_entries` (what `regia content dlc` runs on `--against`, and `write_dlc` on
/// `out`): a published entry for a listed chunk raises that row to the larger size and the
/// stricter delivery, keeps the row's `requires` and `mount_order`, gives the same rows in either
/// folding order and when folded twice, and is ignored when it records no `base@<build id>`.
#[test]
fn folding_published_entries_onto_listed_rows_is_order_free_and_keeps_the_frozen_row() {
    use regia_asset_pipeline::chunks::fold_published_dlc_entries;

    let root = regia_test_utils::TempDir::new("android-fold-listed");
    let write = |dir: &str, name: &str, delivery: Delivery, size: u64, base: bool| {
        let mut published = entry(name, delivery, size);
        if base {
            published.requires = vec!["base@b".into()];
        }
        published.mount_order = 9;
        let text = ron::to_string(&published).expect("entry text");
        let path = root.join(dir).join(format!("{name}.chunk.ron"));
        std::fs::create_dir_all(root.join(dir)).expect("dir");
        regia_test_utils::write_atomic(&path, text.as_bytes()).expect("entry file");
    };
    write("against", "island", Delivery::FastFollow, 50, true);
    write("against", "reef", Delivery::OnDemand, 70, true);
    write("out", "island", Delivery::OnDemand, 80, true);
    write("out", "reef", Delivery::FastFollow, 10, true);
    write("unbased", "island", Delivery::FastFollow, 5000, false);

    let mut frozen = manifest(&[("base", Delivery::Install, 100), ("island", Delivery::Install, 1)]);
    frozen.chunks[1].mount_order = 3;
    let fold = |dirs: &[&str]| {
        let mut measured = frozen.clone();
        for dir in dirs {
            fold_published_dlc_entries(&mut measured, &root.join(dir));
        }
        measured
    };
    let row = |m: &ContentManifest, name: &str| {
        let c = m.chunk(name).unwrap_or_else(|| panic!("{name} folded"));
        (c.delivery, c.size, c.requires.clone(), c.mount_order)
    };

    let forward = fold(&["against", "out"]);
    assert_eq!(
        row(&forward, "island"),
        (Delivery::FastFollow, 80, Vec::new(), 3),
        "frozen row keeps requires and mount_order, takes the larger size and fast_follow"
    );
    assert_eq!(
        row(&forward, "reef"),
        (Delivery::FastFollow, 70, vec!["base@b".to_owned()], 9),
        "a chunk only the published entries list folds the same way"
    );
    assert_eq!(fold(&["out", "against"]).chunks.len(), forward.chunks.len());
    for name in ["base", "island", "reef"] {
        assert_eq!(
            row(&fold(&["out", "against"]), name),
            row(&forward, name),
            "order of {name}"
        );
        assert_eq!(
            row(&fold(&["against", "out", "out", "against"]), name),
            row(&forward, name),
            "refold of {name}"
        );
    }
    assert_eq!(
        row(&fold(&["unbased"]), "island"),
        (Delivery::Install, 1, Vec::new(), 3),
        "an entry with no base build is not a published pack"
    );
}
