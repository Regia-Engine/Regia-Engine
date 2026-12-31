// SPDX-License-Identifier: MPL-2.0
//! `.meta` v3 (ADR-10569, `docs/specs/12-assets.md` § 4a, `docs/formats/meta.md`): the glTF
//! importer's `fracture` block stores a box support rule (`support_box`) and the site choice
//! (`sites`). A v3 sidecar with them round-trips; a v2 sidecar upgrades with only its version moved,
//! or, if it named the keys (a v2 importer ignored them), without them.

use regia_asset::{META_FORMAT_VERSION, META_V3_FRACTURE_KEYS, MetaSidecar, meta_migration_sources};

const ID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";

fn meta_text(version: u32, settings: &str) -> String {
    format!(
        "(\n    format_version: {version},\n    id: \"{ID}\",\n    importer: \"gltf\",\n    settings: {settings:?},\n)\n"
    )
}

const BOX_RULE: &str = "(fracture: Some((chunks: 12, seed: 5, support_box: Some((min: (0.3, -1.0, -1.0), max: (1.0, 1.0, \
                        1.0))), sites: Some(impact(at: (0.5, 0.0, 0.0), bias: 2.0)))))";

#[test]
fn the_meta_format_is_v5_with_a_migrator_from_every_older_version() {
    assert_eq!(META_FORMAT_VERSION, 5);
    assert_eq!(meta_migration_sources(), vec![1, 2, 3, 4]);
    // One v2 -> v3 step for two changes (ADR-10705): ADR-10405's bias and clustering keys and the
    // fracture box rule and site choice; the step drops only the latter from a v2 file.
    assert_eq!(
        META_V3_FRACTURE_KEYS,
        ["bias", "impact_at", "clusters", "spread", "support_box", "sites"]
    );
    assert_eq!(
        regia_asset::META_V3_DROPPED_FRACTURE_KEYS,
        ["support_box", "sites"]
    );
}

/// Acceptance: a `.meta` with a box support rule (and a site choice) round-trips byte for byte
/// through the loader and the writer.
#[test]
fn a_v3_meta_with_a_box_support_rule_round_trips() {
    let meta = MetaSidecar::from_ron(meta_text(3, BOX_RULE).as_bytes()).expect("a v3 meta loads");
    assert_eq!(meta.format_version, 5);
    assert_eq!(
        meta.settings.as_deref(),
        Some(BOX_RULE),
        "the rule is kept as written"
    );
    let text = meta.to_ron_string().expect("serialize");
    let back = MetaSidecar::from_ron(text.as_bytes()).expect("reads back");
    assert_eq!(back, meta);
    assert_eq!(back.to_ron_string().expect("serialize"), text);
}

/// Acceptance: an old `.meta` upgrades. A v2 file without the keys moves only its version; a v2
/// file that named them (a v2 importer ignored both) loads without them, every other field kept.
#[test]
fn a_v2_meta_upgrades_to_v5() {
    let plain = "(fracture: Some((chunks: 8, support_below_y: Some(-0.2))), meshlets: true)";
    let meta = MetaSidecar::from_ron(meta_text(2, plain).as_bytes()).expect("a v2 meta loads");
    assert_eq!(meta.format_version, 5);
    assert_eq!(meta.settings.as_deref(), Some(plain));

    let meta = MetaSidecar::from_ron(meta_text(2, BOX_RULE).as_bytes()).expect("a v2 meta loads");
    assert_eq!(meta.format_version, 5);
    assert_eq!(
        meta.settings.as_deref(),
        Some("(fracture: Some((chunks: 12, seed: 5)))"),
        "a v2 importer cooked without the keys, so the upgrade drops them"
    );
    // A v1 file walks every step.
    let meta = MetaSidecar::from_ron(meta_text(1, plain).as_bytes()).expect("a v1 meta loads");
    assert_eq!(meta.format_version, 5);
    assert_eq!(meta.settings.as_deref(), Some(plain));
}
