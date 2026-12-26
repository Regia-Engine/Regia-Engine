// SPDX-License-Identifier: MPL-2.0
//! `.meta` v3 keeps the fracture step and the per-clip lossless list in one version
//! (ADR-10569, ADR-13933). A v2 file upgrades once: dropped fracture keys and
//! `lossless_clip_names` are removed, and a v3 file that names the list keeps it.

use regia_asset::{
    LOSSLESS_CLIP_NAMES_KEY, META_FORMAT_VERSION, MetaSidecar, clip_cooks_lossless, clip_skips_key_reduction,
    lossless_clip_names, meta_migration_sources, meta_schema_fingerprint,
};

const ID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

fn meta_text(version: u32, settings: &str) -> String {
    format!(
        "(\n    format_version: {version},\n    id: \"{ID}\",\n    importer: \"gltf\",\n    settings: {settings:?},\n)\n"
    )
}

const V2_WITH_BOTH: &str = "(lossless_clips: true, lossless_clip_names: [\"take\"], fracture: Some((chunks: 12, seed: 5, \
                            support_box: Some((min: (0.3, -1.0, -1.0), max: (1.0, 1.0, 1.0))), sites: Some(impact(at: (0.5, \
                            0.0, 0.0), bias: 2.0)))))";

#[test]
fn meta_v5_keeps_the_fracture_step_and_the_anim_field() {
    assert_eq!(META_FORMAT_VERSION, 5);
    let sources = meta_migration_sources();
    assert_eq!(sources, vec![1, 2, 3, 4], "{sources:?}");
    assert!(
        meta_schema_fingerprint().contains(LOSSLESS_CLIP_NAMES_KEY),
        "the schema lists the anim field"
    );

    let upgraded = MetaSidecar::from_ron(meta_text(2, V2_WITH_BOTH).as_bytes()).expect("v2 loads");
    assert_eq!(upgraded.format_version, 5);
    let settings = upgraded.settings.as_deref().expect("settings");
    assert_eq!(
        settings, "(lossless_clips: true, fracture: Some((chunks: 12, seed: 5)))",
        "v2 -> v3 -> v4 drops the v3 fracture keys and the v4 anim list"
    );
    assert!(lossless_clip_names(Some(settings)).expect("read").is_none());
    assert!(clip_cooks_lossless(Some(settings), "take").expect("bool"));
    assert!(!clip_skips_key_reduction(Some(settings), "take").expect("reduction"));

    let authored =
        "(lossless_clips: false, lossless_clip_names: [\"take\"], fracture: Some((chunks: 12, seed: 5)))";
    // A v3 file ignored `lossless_clip_names`, so v3 -> v4 drops it.
    let v3_upgraded = MetaSidecar::from_ron(meta_text(3, authored).as_bytes()).expect("v3 loads");
    assert_eq!(v3_upgraded.format_version, 5);
    assert_eq!(
        v3_upgraded.settings.as_deref(),
        Some("(lossless_clips: false, fracture: Some((chunks: 12, seed: 5)))")
    );
    assert!(
        lossless_clip_names(v3_upgraded.settings.as_deref())
            .expect("read")
            .is_none()
    );

    // A v4 file keeps `lossless_clip_names` through v4 -> v5.
    let kept = MetaSidecar::from_ron(meta_text(4, authored).as_bytes()).expect("v4 loads");
    assert_eq!(kept.format_version, 5);
    assert_eq!(kept.settings.as_deref(), Some(authored));
    assert_eq!(
        lossless_clip_names(kept.settings.as_deref()).expect("read"),
        Some(vec!["take".to_string()])
    );
    assert!(clip_cooks_lossless(Some(authored), "take").expect("named"));
    assert!(!clip_cooks_lossless(Some(authored), "other").expect("other"));
    assert!(clip_skips_key_reduction(Some(authored), "take").expect("skip"));
    assert!(!clip_skips_key_reduction(Some("(lossless_clips: true)"), "take").expect("bool does not skip"));

    assert!(lossless_clip_names(Some("(lossless_clip_names: true)")).is_err());
    assert!(lossless_clip_names(Some("(lossless_clip_names: [\"\"])")).is_err());
}
