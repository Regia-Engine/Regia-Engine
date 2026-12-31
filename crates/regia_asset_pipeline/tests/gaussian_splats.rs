// SPDX-License-Identifier: MPL-2.0
//! Source fuzzing and the real project cooker for Gaussian capture assets.
use regia_asset::gaussian_splats::{SPLAT_TYPE_PATH, SplatAsset};
use regia_asset::{AssetManifest, cooked_cache_dir, cooked_file_name, decode_cooked_file};
use regia_asset_pipeline::{
    CookOptions, cook_project, host_platform,
    ply_import::gaussian::{fuzz_fixture, import_gaussian_ply},
};

#[test]
fn plain_gaussian_ply_mutations_never_panic() {
    regia_test_utils::fuzz::fuzz_loader(&fuzz_fixture(), 0x15477, 1000, import_gaussian_ply);
}
#[test]
fn project_cooks_gaussian_ply_to_typed_capture_and_skips_unchanged() {
    let root = regia_test_utils::unique_temp_dir("splat-cook");
    std::fs::create_dir_all(root.join("assets")).expect("valid test fixture");
    std::fs::write(root.join("assets/capture.tmp"), fuzz_fixture()).expect("valid test fixture");
    std::fs::rename(root.join("assets/capture.tmp"), root.join("assets/capture.ply"))
        .expect("valid test fixture");
    let report = cook_project(CookOptions::for_host(root.clone())).expect("valid test fixture");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(report.cooked, 1);
    let cache = cooked_cache_dir(&root, host_platform());
    let manifest = AssetManifest::read_from_cache(&cache)
        .expect("valid test fixture")
        .expect("valid test fixture");
    let entry = manifest
        .entries
        .iter()
        .find(|e| e.path == "assets/capture.ply")
        .expect("valid test fixture");
    assert_eq!(entry.type_path, SPLAT_TYPE_PATH);
    let bytes = std::fs::read(cache.join(cooked_file_name(entry.id))).expect("valid test fixture");
    let (header, payload) = decode_cooked_file(&bytes).expect("valid test fixture");
    assert_eq!(header.type_tag, regia_core::id::TypePathHash::of(SPLAT_TYPE_PATH));
    let asset = SplatAsset::decode(payload).expect("valid test fixture");
    assert_eq!(
        asset,
        import_gaussian_ply(&fuzz_fixture()).expect("valid test fixture")
    );
    let report = cook_project(CookOptions::for_host(root.clone())).expect("valid test fixture");
    assert!(report.errors.is_empty());
    assert_eq!(report.cooked, 0);
    assert_eq!(report.imports_skipped, 1);
    assert_eq!(
        std::fs::read(cache.join(cooked_file_name(entry.id))).expect("cached bytes"),
        bytes,
    );
    let changed = String::from_utf8(fuzz_fixture())
        .expect("ASCII fixture")
        .replace("0 0 -2 -2 -2 -2", "0 0 -3 -2 -2 -2");
    std::fs::write(root.join("assets/capture.tmp"), changed).expect("changed source");
    std::fs::rename(root.join("assets/capture.tmp"), root.join("assets/capture.ply"))
        .expect("publish source");
    let changed_report = cook_project(CookOptions::for_host(root.clone())).expect("recook");
    assert!(changed_report.errors.is_empty(), "{:?}", changed_report.errors);
    assert_eq!((changed_report.cooked, changed_report.imports_skipped), (1, 0));
    let changed_bytes = std::fs::read(cache.join(cooked_file_name(entry.id))).expect("changed output");
    assert_ne!(changed_bytes, bytes);
    let (_, payload) = decode_cooked_file(&changed_bytes).expect("cooked envelope");
    assert_eq!(
        SplatAsset::decode(payload).expect("capture").splats()[0].position[2],
        -3.0
    );
    std::fs::remove_file(cache.join(cooked_file_name(entry.id))).expect("remove output");
    let missing_report = cook_project(CookOptions::for_host(root.clone())).expect("repair output");
    assert!(missing_report.errors.is_empty());
    assert_eq!((missing_report.cooked, missing_report.imports_skipped), (1, 0));
    assert!(cache.join(cooked_file_name(entry.id)).is_file());
    std::fs::remove_dir_all(root).expect("valid test fixture");
}

#[test]
fn plain_gaussian_ply_sh_channel_order_and_property_order_are_preserved() {
    let mut fields: Vec<(String, f32)> = [
        ("x", 0.0),
        ("y", 0.0),
        ("z", -2.0),
        ("scale_0", 0.0),
        ("scale_1", 0.0),
        ("scale_2", 0.0),
        ("rot_0", 2.0),
        ("rot_1", 0.0),
        ("rot_2", 0.0),
        ("rot_3", 0.0),
        ("opacity", 0.0),
        ("f_dc_0", 1.0),
        ("f_dc_1", 2.0),
        ("f_dc_2", 3.0),
    ]
    .into_iter()
    .map(|(name, value)| (name.into(), value))
    .collect();
    fields.extend((0..45).map(|i| (format!("f_rest_{i}"), i as f32 * 0.01)));
    fields.reverse();
    let mut header = String::from("ply\nformat binary_big_endian 1.0\nelement vertex 1\n");
    for (name, _) in &fields {
        header.push_str(&format!("property float {name}\n"));
    }
    header.push_str("end_header\n");
    let mut bytes = header.into_bytes();
    bytes.extend(fields.iter().flat_map(|(_, v)| v.to_be_bytes()));
    let asset = import_gaussian_ply(&bytes).expect("valid test fixture");
    assert_eq!(asset.degree(), 3);
    let s = &asset.splats()[0];
    assert_eq!(s.sh[0], [1.0, 2.0, 3.0]);
    for (i, c) in s.sh.iter().enumerate().skip(1) {
        assert_eq!(
            *c,
            [
                (i - 1) as f32 * 0.01,
                (i + 14) as f32 * 0.01,
                (i + 29) as f32 * 0.01
            ]
        );
    }
    assert_eq!(s.rotation, [0.0, 0.0, 0.0, 1.0]);
}
