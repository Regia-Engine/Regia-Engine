// SPDX-License-Identifier: MPL-2.0
//! The starter-content pack formats and the engine's own `core` pack (`docs/specs/61` § 4-7,
//! § 10 item 7): the v1 formats load and round-trip, the checked-in `core` pack verifies and
//! regenerates bit-identically, and `verify` reports each kind of damage with its agent code.

use regia_templates::starter::{
    self, ATTRIBUTION_FILE, CORE_PACK_ID, LICENSES_FILE, LicenseManifest, Origin, PACK_FILE,
    PROVENANCE_SUFFIX, PackManifest, Provenance, StarterError, StarterPack, VerifyReport,
};
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/starter_empty")
}

fn core_pack() -> StarterPack {
    starter::open_pack(&repo_root(), CORE_PACK_ID).expect("the core pack opens")
}

fn codes(report: &VerifyReport) -> Vec<(String, String)> {
    report
        .problems
        .iter()
        .map(|p| (p.asset.clone(), p.code.clone()))
        .collect()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("create the copy folder");
    for entry in std::fs::read_dir(from).expect("read the pack folder") {
        let entry = entry.expect("read a folder entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a pack file");
        }
    }
}

/// A writable copy of the `core` pack, opened from its new folder.
fn core_copy(tag: &str) -> StarterPack {
    let root = regia_test_utils::unique_temp_dir(tag);
    let dir = starter::pack_dir(&root, CORE_PACK_ID);
    copy_tree(&core_pack().root, &dir);
    starter::open_pack(&root, CORE_PACK_ID).expect("the copied pack opens")
}

/// The pack-format hook: an empty pack loads through the v1 `pack.ron`, `licenses.ron` and
/// `ATTRIBUTION.md` formats, verifies clean, and each record survives a write and re-read.
#[test]
fn starter_pack_hook_round_trips() {
    let pack = starter::open_pack(&fixture_root(), "empty").expect("the empty fixture opens");
    assert_eq!(pack.manifest.format_version, starter::STARTER_FORMAT_VERSION);
    assert_eq!(pack.manifest.id, "empty");
    assert!(pack.manifest.classes.is_empty());

    let report = starter::verify(&pack);
    assert!(report.ok, "the empty pack verifies: {:?}", report.problems);
    assert_eq!(report.assets, 0);

    let manifest_text = starter::to_ron(&pack.manifest).expect("pack.ron writes");
    let reread: PackManifest = starter::from_ron(PACK_FILE, &manifest_text).expect("pack.ron re-reads");
    assert_eq!(reread, pack.manifest);

    let licenses = starter::read_licenses(&pack).expect("licenses.ron reads");
    let licenses_text = starter::to_ron(&licenses).expect("licenses.ron writes");
    let reread: LicenseManifest =
        starter::from_ron(LICENSES_FILE, &licenses_text).expect("licenses.ron re-reads");
    assert_eq!(reread, licenses);

    let attribution =
        std::fs::read_to_string(pack.root.join(ATTRIBUTION_FILE)).expect("ATTRIBUTION.md reads");
    assert_eq!(attribution, starter::render_attribution(&licenses));

    let record = Provenance {
        format_version: starter::STARTER_FORMAT_VERSION,
        asset: "textures/example.png".into(),
        origin: Origin::Generated {
            generator: "regia_templates:texgen/example".into(),
            seed: 7,
            params_hash: starter::content_hash(b"example"),
        },
        license: "CC0-1.0".into(),
        attribution_required: false,
        attribution_text: None,
        copyright_holder: Some(starter::COPYRIGHT_HOLDER.into()),
        created: "2026-12-02".into(),
        content_hash: starter::content_hash(b""),
    };
    let text = starter::to_ron(&record).expect("a provenance record writes");
    let reread: Provenance = starter::from_ron("example", &text).expect("a provenance record re-reads");
    assert_eq!(reread, record);

    // A record without the additive `copyright_holder` field still reads.
    let without = text
        .lines()
        .filter(|l| !l.contains("copyright_holder"))
        .collect::<Vec<_>>()
        .join("\n");
    let reread: Provenance = starter::from_ron("example", &without).expect("a record without a holder reads");
    assert_eq!(reread.copyright_holder, None);

    // A newer format version is refused, not misread.
    let newer = manifest_text.replace("format_version: 1", "format_version: 2");
    let err = starter::from_ron::<PackManifest>(PACK_FILE, &newer).expect_err("a v2 pack.ron is refused");
    assert_eq!(err.code(), "starter_pack_corrupt");
}

#[test]
fn a_missing_pack_is_reported_as_missing() {
    let err = starter::open_pack(&fixture_root(), "no_such_pack").expect_err("no pack there");
    assert!(matches!(err, StarterError::Missing(_)));
    assert_eq!(err.code(), "starter_pack_missing");
}

#[test]
fn core_pack_verifies_and_holds_the_planned_classes() {
    let pack = core_pack();
    let report = starter::verify(&pack);
    assert!(report.ok, "the core pack verifies: {:?}", report.problems);
    let count = |class: &str| pack.manifest.classes.get(class).map_or(0, Vec::len);
    assert_eq!(count("materials"), 24);
    assert_eq!(count("meshes"), 8);
    assert_eq!(count("terrain"), 1);
    assert_eq!(count("textures"), 69);
    assert_eq!(report.assets, 102);
    for (class, ceiling) in &pack.manifest.budget.per_class {
        let used = report.cooked_mb_by_class.get(class).copied().unwrap_or(0.0);
        assert!(
            used <= f64::from(*ceiling),
            "{class}: {used} MiB over {ceiling} MiB"
        );
    }

    let licenses = starter::read_licenses(&pack).expect("licenses.ron reads");
    for entry in &licenses.entries {
        assert_eq!(entry.license, "CC0-1.0", "{}", entry.asset);
        assert_eq!(
            entry.copyright_holder.as_deref(),
            Some(starter::COPYRIGHT_HOLDER),
            "{}",
            entry.asset
        );
        assert!(
            matches!(entry.origin, Origin::Generated { .. }),
            "{} is generated",
            entry.asset
        );
    }
}

/// Every checked-in file of the `core` pack is what the generators write today, byte for byte.
#[test]
fn core_pack_regenerates_bit_identically() {
    let out = regia_test_utils::unique_temp_dir("starter-regen").join(CORE_PACK_ID);
    let summary = starter::build_core_pack(&out).expect("the core pack builds");
    assert_eq!(summary.assets, 102);
    let checked_in = core_pack().root;
    let mut files = Vec::new();
    collect_files(&out, &out, &mut files);
    let mut on_disk = Vec::new();
    collect_files(&checked_in, &checked_in, &mut on_disk);
    assert_eq!(files, on_disk, "the generated and checked-in file lists match");
    assert_eq!(files.len(), summary.files);
    for rel in &files {
        let fresh = std::fs::read(out.join(rel)).expect("read a generated file");
        let kept = std::fs::read(checked_in.join(rel)).expect("read a checked-in file");
        assert!(
            fresh == kept,
            "{rel} differs from a fresh generation; run the gen_starter_core example"
        );
    }
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read a folder")
        .map(|e| e.expect("read a folder entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(root, &path, out);
        } else {
            let rel = path.strip_prefix(root).expect("under the root");
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    out.sort();
}

#[test]
fn a_removed_provenance_record_is_a_license_rejection() {
    let pack = core_copy("starter-no-record");
    let asset = "materials/brick_red.material.ron";
    std::fs::remove_file(pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"))).expect("remove the record");
    let report = starter::verify(&pack);
    assert!(!report.ok);
    assert!(codes(&report).contains(&(asset.into(), "starter_license_rejected".into())));
    // licenses.ron now lists a record no sidecar backs.
    assert!(codes(&report).contains(&(LICENSES_FILE.into(), "starter_license_rejected".into())));
}

#[test]
fn a_license_off_the_allow_list_is_rejected() {
    let pack = core_copy("starter-bad-license");
    let asset = "meshes/cube.glb";
    let sidecar = pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"));
    let text = std::fs::read_to_string(&sidecar).expect("read the record");
    std::fs::write(&sidecar, text.replace("\"CC0-1.0\"", "\"CC-BY-NC-4.0\"")).expect("write the record");
    let report = starter::verify(&pack);
    assert!(codes(&report).contains(&(asset.into(), "starter_license_rejected".into())));
}

#[test]
fn required_attribution_without_text_is_rejected() {
    let pack = core_copy("starter-attribution-text");
    let asset = "meshes/sphere.glb";
    let sidecar = pack.root.join(format!("{asset}{PROVENANCE_SUFFIX}"));
    let text = std::fs::read_to_string(&sidecar).expect("read the record");
    let edited = text.replace("attribution_required: false", "attribution_required: true");
    assert_ne!(edited, text, "the record carries attribution_required: false");
    std::fs::write(&sidecar, edited).expect("write the record");
    let report = starter::verify(&pack);
    let problem = report
        .problems
        .iter()
        .find(|p| p.asset == asset && p.code == "starter_license_rejected")
        .expect("the record is rejected");
    assert!(problem.detail.contains("attribution text"), "{}", problem.detail);
}

#[test]
fn a_changed_asset_fails_its_content_hash() {
    let pack = core_copy("starter-bad-hash");
    let asset = "terrain/core.terrain.layers.ron";
    let path = pack.root.join(asset);
    let mut bytes = std::fs::read(&path).expect("read the asset");
    bytes.push(b'\n');
    std::fs::write(&path, bytes).expect("write the asset");
    let report = starter::verify(&pack);
    assert_eq!(
        codes(&report),
        vec![(asset.to_owned(), "starter_pack_corrupt".to_owned())]
    );
}

#[test]
fn a_class_over_budget_is_reported() {
    let pack = core_copy("starter-budget");
    let manifest_path = pack.root.join(PACK_FILE);
    let mut manifest = pack.manifest.clone();
    manifest.budget.per_class.insert("textures".into(), 1);
    std::fs::write(
        &manifest_path,
        starter::to_ron(&manifest).expect("write pack.ron"),
    )
    .expect("save pack.ron");
    let pack = starter::open_pack_dir(&pack.root).expect("reopen");
    let report = starter::verify(&pack);
    assert_eq!(
        codes(&report),
        vec![(PACK_FILE.to_owned(), "starter_budget_exceeded".to_owned())]
    );
}

#[test]
fn an_edited_attribution_file_is_reported() {
    let pack = core_copy("starter-attribution");
    let path = pack.root.join(ATTRIBUTION_FILE);
    let text = std::fs::read_to_string(&path).expect("read ATTRIBUTION.md");
    std::fs::write(&path, text.replace("## Credits", "## Thanks")).expect("write ATTRIBUTION.md");
    let report = starter::verify(&pack);
    assert_eq!(
        codes(&report),
        vec![(ATTRIBUTION_FILE.to_owned(), "starter_pack_corrupt".to_owned())]
    );
}

#[test]
fn attribution_is_stable_and_names_the_copyright_holder() {
    let pack = core_pack();
    let licenses = starter::read_licenses(&pack).expect("licenses.ron reads");
    let first = starter::render_attribution(&licenses);
    assert_eq!(first, starter::render_attribution(&licenses));
    assert!(first.contains(&format!("- {}: assets made by ", starter::COPYRIGHT_HOLDER)));
    assert!(first.contains("### CC0-1.0: Creative Commons Zero v1.0 Universal"));
    assert!(first.contains("| CC0-1.0 | 102 |"));
}

/// Every material is stamped with the current `.material.ron` version, parses, and names only
/// textures that are in the pack.
#[test]
fn core_materials_parse_and_name_pack_textures() {
    let pack = core_pack();
    for asset in &pack.manifest.classes["materials"] {
        let bytes = std::fs::read(pack.root.join(asset)).expect("read a material");
        let stamp = format!("format_version: {},", regia_asset::MATERIAL_FORMAT_VERSION);
        assert!(
            String::from_utf8_lossy(&bytes).contains(&stamp),
            "{asset} is not written at the current material version ({stamp})"
        );
        let material = regia_asset::MaterialAssetRon::from_ron(&bytes)
            .unwrap_or_else(|e| panic!("{asset} does not parse: {e}"));
        let base = &material.base;
        for slot in [&base.base_color_map, &base.normal_map, &base.orm_map]
            .into_iter()
            .flatten()
        {
            let regia_asset::TextureSlot::Path(path) = slot else {
                panic!("{asset}: texture slot is not a path");
            };
            let in_pack = path
                .strip_prefix("starter/")
                .unwrap_or_else(|| panic!("{asset}: {path} not under starter/"));
            assert!(
                pack.manifest.classes["textures"].iter().any(|t| t == in_pack),
                "{asset}: {path} is not in the pack"
            );
        }
    }
}

/// Every primitive is a valid glTF 2.0 binary with positions, normals, tangents, UVs and
/// indices, and every texture map has the planned size.
#[test]
fn core_meshes_and_textures_are_well_formed() {
    let pack = core_pack();
    for asset in &pack.manifest.classes["meshes"] {
        let bytes = std::fs::read(pack.root.join(asset)).expect("read a mesh");
        let gltf = gltf::Gltf::from_slice(&bytes).unwrap_or_else(|e| panic!("{asset}: {e}"));
        let mesh = gltf.meshes().next().unwrap_or_else(|| panic!("{asset}: no mesh"));
        for primitive in mesh.primitives() {
            for semantic in [
                gltf::Semantic::Positions,
                gltf::Semantic::Normals,
                gltf::Semantic::Tangents,
                gltf::Semantic::TexCoords(0),
            ] {
                assert!(primitive.get(&semantic).is_some(), "{asset}: no {semantic:?}");
            }
            let indices = primitive
                .indices()
                .unwrap_or_else(|| panic!("{asset}: no indices"));
            assert_eq!(indices.count() % 3, 0, "{asset}: not a triangle list");
        }
        let copyright = gltf.document.as_json().asset.copyright.clone();
        assert_eq!(copyright.as_deref(), Some(starter::COPYRIGHT_HOLDER), "{asset}");
    }
    for asset in &pack.manifest.classes["textures"] {
        let bytes = std::fs::read(pack.root.join(asset)).expect("read a texture");
        let (_, width, height) = starter::decode_png(&bytes).unwrap_or_else(|e| panic!("{asset}: {e}"));
        let full = u32::try_from(starter::TEXTURE_SIZE).expect("size fits");
        let expected = if asset.ends_with("_albedo.png") || asset.ends_with("_normal.png") {
            full
        } else {
            full / 2
        };
        assert_eq!((width, height), (expected, expected), "{asset}");
    }
}

fn write_provenance(path: &Path, asset: &str, bytes: &[u8]) {
    let record = Provenance {
        format_version: starter::STARTER_FORMAT_VERSION,
        asset: asset.into(),
        origin: Origin::Authored {
            author: "Test Author".into(),
        },
        license: "CC0-1.0".into(),
        attribution_required: false,
        attribution_text: None,
        copyright_holder: Some(starter::COPYRIGHT_HOLDER.into()),
        created: "2026-12-07".into(),
        content_hash: starter::content_hash(bytes),
    };
    std::fs::write(path, starter::to_ron(&record).expect("serialize provenance")).expect("write provenance");
}

#[test]
fn non_portable_and_escaping_asset_ids_are_rejected_without_reading_outside_files() {
    let root = regia_test_utils::unique_temp_dir("starter-escape");
    let outside_bytes = b"outside-secret-payload-for-traversal-test";
    let outside = root.join("outside.bin");
    std::fs::write(&outside, outside_bytes).expect("write outside file");
    let abs_id = outside.to_string_lossy().replace('\\', "/");
    let outside_sidecar = PathBuf::from(format!("{}{PROVENANCE_SUFFIX}", outside.display()));
    write_provenance(&outside_sidecar, &abs_id, outside_bytes);

    let pack_root = starter::pack_dir(&root, "empty");
    copy_tree(&fixture_root().join("starter-content/empty"), &pack_root);

    let rel_escape = "../../outside.bin".to_owned();
    let drive_slash = "C:/outside.bin".to_owned();
    let drive_rel = "C:outside.bin".to_owned();
    let colon_stream = "notes/read:me.txt".to_owned();
    let cur_dir = "./meshes/cube.glb".to_owned();

    // On Unix, materialize files at the Windows-prefix and colon-stream relative paths inside the
    // pack so that failing to reject those ids before filesystem access reads real bytes.
    #[cfg(unix)]
    for id in [&drive_slash, &drive_rel, &colon_stream] {
        let file_path = pack_root.join(id);
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent).expect("create test subfolder");
        }
        std::fs::write(&file_path, outside_bytes).expect("write test asset");
        let sidecar_path = pack_root.join(format!("{id}{PROVENANCE_SUFFIX}"));
        write_provenance(&sidecar_path, id, outside_bytes);
    }

    let mut pack = starter::open_pack_dir(&pack_root).expect("open copied empty pack");
    let bad_ids = vec![
        abs_id.clone(),
        rel_escape.clone(),
        drive_slash.clone(),
        drive_rel.clone(),
        colon_stream.clone(),
        cur_dir.clone(),
    ];
    pack.manifest.classes.insert("textures".into(), bad_ids.clone());
    std::fs::write(
        pack_root.join(PACK_FILE),
        starter::to_ron(&pack.manifest).expect("serialize pack.ron"),
    )
    .expect("write pack.ron");
    let pack = starter::open_pack_dir(&pack_root).expect("reopen pack");

    let listed = starter::list_assets(&pack);
    assert_eq!(listed.len(), bad_ids.len());
    for info in &listed {
        assert_eq!(info.bytes, 0, "must not stat {}", info.id);
        assert_eq!(info.license, None, "must not read provenance for {}", info.id);
        assert_eq!(info.generator, None, "must not read generator for {}", info.id);
    }

    for id in &bad_ids {
        let Err(err) = starter::read_provenance(&pack, id) else {
            panic!("read_provenance must reject {id}");
        };
        assert!(
            matches!(err, StarterError::Corrupt { .. }),
            "{id} must fail as Corrupt without touching disk, got {err:?}"
        );
        assert_eq!(err.code(), "starter_pack_corrupt");
    }

    let report = starter::verify(&pack);
    assert!(!report.ok);
    for id in &bad_ids {
        let corrupt = report
            .problems
            .iter()
            .find(|p| p.asset == *id && p.code == "starter_pack_corrupt")
            .unwrap_or_else(|| {
                panic!(
                    "verify must report starter_pack_corrupt for {id}: {:#?}",
                    report.problems
                )
            });
        assert!(
            !corrupt.detail.starts_with("cannot read the asset"),
            "{id} must be rejected before attempting to read it: {}",
            corrupt.detail
        );
    }

    let credits = starter::pack_credits(&pack).expect("pack_credits runs");
    for id in &bad_ids {
        assert!(
            credits.lines.iter().all(|l| !l.file.ends_with(id)),
            "pack_credits must not credit invalid asset id {id}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn oversized_png_ihdr_saturates_cooked_bytes_and_exceeds_budget() {
    let mut header = Vec::with_capacity(24);
    header.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    header.extend_from_slice(&13_u32.to_be_bytes());
    header.extend_from_slice(b"IHDR");
    header.extend_from_slice(&2_147_483_648_u32.to_be_bytes());
    header.extend_from_slice(&2_147_483_648_u32.to_be_bytes());

    let cooked = starter::estimated_cooked_bytes("textures/huge.png", &header);
    assert!(
        cooked > 1024 * 1024 * 1024,
        "oversized PNG IHDR must saturate instead of wrapping: {cooked}"
    );

    let root = regia_test_utils::unique_temp_dir("starter-png-overflow");
    let pack_root = starter::pack_dir(&root, "empty");
    copy_tree(&fixture_root().join("starter-content/empty"), &pack_root);
    let mut pack = starter::open_pack_dir(&pack_root).expect("open empty copy");
    let asset = "textures/huge.png";
    let asset_path = pack_root.join(asset);
    std::fs::create_dir_all(asset_path.parent().expect("parent")).expect("create textures dir");
    std::fs::write(&asset_path, &header).expect("write oversized IHDR PNG");
    write_provenance(
        &pack_root.join(format!("{asset}{PROVENANCE_SUFFIX}")),
        asset,
        &header,
    );
    pack.manifest
        .classes
        .insert("textures".into(), vec![asset.into()]);
    std::fs::write(
        pack_root.join(PACK_FILE),
        starter::to_ron(&pack.manifest).expect("serialize pack.ron"),
    )
    .expect("write pack.ron");
    let pack = starter::open_pack_dir(&pack_root).expect("reopen pack");

    let report = starter::verify(&pack);
    assert!(!report.ok);
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.asset == PACK_FILE && p.code == "starter_budget_exceeded"),
        "verify must report starter_budget_exceeded for oversized PNG IHDR: {:#?}",
        report.problems
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The core pack is checked in, so this hash has to hold in every build configuration,
/// including one that turns on flate2's zlib-rs backend.
#[test]
fn starter_png_bytes_are_independent_of_the_flate2_backend() {
    let side = 16usize;
    let pixels: Vec<u8> = (0..side * side * 3)
        .map(|i| (i.wrapping_mul(17).wrapping_add(3) % 251) as u8)
        .collect();
    let bytes = starter::encode_png(&pixels, side, 3).expect("encode");
    let (back, w, h) = starter::decode_png(&bytes).expect("decode");
    assert_eq!((w, h), (16, 16));
    assert_eq!(back, pixels);
    assert_eq!(
        starter::content_hash(&bytes),
        "b3:c534760fd5c8224608e71a018bd2af4629ee4f6beaff2101861544465be7e621",
        "pinned blake3 of the fixed texture; update only when the encoder itself changes"
    );
}
