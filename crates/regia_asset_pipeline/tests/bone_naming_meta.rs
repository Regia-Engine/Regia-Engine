// SPDX-License-Identifier: MPL-2.0
//! The optional `bone_naming` importer key (`docs/formats/meta.md`): a `.meta` without it loads,
//! saves and reads as before, a known id is kept, and an unknown id is a named problem.

use regia_asset::MetaSidecar;
use regia_asset_pipeline::GltfImporterSettings;

/// A current-version sidecar as the engine writes it, with `settings` as its settings string.
fn sidecar(settings: &str) -> String {
    let text = format!(
        "(\n    format_version: 5,\n    id: \"67e55044-10b1-426f-9247-bb680e5fe0c8\",\n    importer: \
         \"gltf\",\n    settings: {settings:?},\n)\n"
    );
    MetaSidecar::from_ron(text.as_bytes())
        .expect("sidecar")
        .to_ron_string()
        .expect("written")
}

#[test]
fn meta_without_bone_naming_loads_and_saves_unchanged() {
    let text = sidecar("(forward: Convert, lossless_clip_names: [\"Idle\"])");
    let meta = MetaSidecar::from_ron(text.as_bytes()).expect("loads");
    assert_eq!(meta.format_version, 5, "the key is optional: no version step");
    assert_eq!(meta.to_ron_string().expect("saves"), text, "bytes equal");
    let settings = GltfImporterSettings::from_meta_string(meta.settings.as_deref());
    assert_eq!(settings.bone_naming, "auto", "an absent key is the default");
    assert_eq!(settings.bone_naming_problem(), None);
    // The settings written back out do not gain the key either.
    let written = ron::to_string(&settings).expect("settings");
    assert!(!written.contains("bone_naming"), "{written}");
}

#[test]
fn meta_with_bone_naming_keeps_the_id() {
    let text = sidecar("(bone_naming: \"namespaced_camel\")");
    let meta = MetaSidecar::from_ron(text.as_bytes()).expect("loads");
    assert_eq!(meta.format_version, 5);
    assert_eq!(meta.to_ron_string().expect("saves"), text);
    let settings = GltfImporterSettings::from_meta_string(meta.settings.as_deref());
    assert_eq!(settings.bone_naming, "namespaced_camel");
    assert_eq!(settings.bone_naming_problem(), None);
    let written = ron::to_string(&settings).expect("settings");
    let read = GltfImporterSettings::from_meta_string(Some(&written));
    assert_eq!(read.bone_naming, "namespaced_camel");
}

#[test]
fn unknown_bone_naming_is_a_named_problem() {
    let settings =
        GltfImporterSettings::from_meta_string(Some("(scale: 2.0, bone_naming: \"no_such_naming\")"));
    let problem = settings.bone_naming_problem().expect("refused");
    assert!(problem.starts_with("bone_naming_unknown:"), "{problem}");
    assert!(problem.contains("no_such_naming"), "{problem}");
    assert!(
        problem.contains("namespaced_camel"),
        "lists the known ids: {problem}"
    );
    assert_eq!(settings.scale, 2.0, "the other settings are still read");
}
