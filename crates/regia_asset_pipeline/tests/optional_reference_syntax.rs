// SPDX-License-Identifier: MPL-2.0
//! Field-level tokens in `optional_references` (spec 40, ADR-14077, ADR-14194).

use regia_asset::AssetId;
use regia_asset::registry::{AssetRegistry, RegistryEntry};
use regia_asset_pipeline::chunks::{
    ChunkRules, OPTIONAL_REFERENCE_TAG, OptionalReferenceToken, Severity, assign, check_references_with,
    optional_references, parse_optional_reference_syntax,
};
use regia_core::id::Guid;

#[test]
fn field_level_optional_reference_syntax_parses() {
    let tokens = parse_optional_reference_syntax("levels/arena/**, field:mesh, field:material.albedo")
        .expect("syntax");
    assert_eq!(
        tokens,
        vec![
            OptionalReferenceToken::Path("levels/arena/**".into()),
            OptionalReferenceToken::Field("mesh".into()),
            OptionalReferenceToken::Field("material.albedo".into()),
        ]
    );
    let err = parse_optional_reference_syntax("field:").expect_err("empty field");
    assert!(err.starts_with("optional_reference_syntax"), "{err}");
    let err = parse_optional_reference_syntax("field:1bad").expect_err("bad ident");
    assert!(err.starts_with("optional_reference_syntax"), "{err}");
    let err = parse_optional_reference_syntax("field:material.").expect_err("trailing dot");
    assert!(err.starts_with("optional_reference_syntax"), "{err}");
}

fn id(n: u128) -> AssetId {
    AssetId(Guid::from_u128(n))
}

fn rec(n: u128, path: &str, deps: &[u128], tags: &[(&str, String)]) -> RegistryEntry {
    RegistryEntry {
        id: id(n),
        path: format!("assets/{path}"),
        type_path: "regia_asset::CpuMesh".into(),
        dependencies: deps.iter().map(|d| id(*d)).collect(),
        tags: tags.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect(),
        size: 0,
    }
}

const RULES: &str = r#"
[cook.chunks.arena]
include = ["levels/arena/**"]
delivery = "on_demand"
"#;

/// A malformed `field:` token is a typed `optional_reference_syntax` error naming the referrer and
/// the token, and the valid path glob beside it still marks its target optional.
#[test]
fn a_malformed_field_token_is_an_optional_reference_syntax_problem() {
    let reg = AssetRegistry::from_entries([
        rec(
            1,
            "ui/menu.level.ron",
            &[3],
            &[(OPTIONAL_REFERENCE_TAG, "levels/arena/**, field:material.".into())],
        ),
        rec(3, "levels/arena/trophy.glb", &[], &[]),
    ]);
    let rules = ChunkRules::from_manifest_toml(RULES).expect("rules");
    let a = assign(&reg, &rules, &[]).expect("assign");
    let optional = optional_references(&reg);
    assert!(
        optional.contains(&(id(1), id(3))),
        "the valid glob still applies: {optional:?}"
    );
    let problems = check_references_with(&reg, &a, &rules, &optional);
    let syntax: Vec<_> = problems
        .iter()
        .filter(|p| p.reason == "optional_reference_syntax")
        .collect();
    assert_eq!(syntax.len(), 1, "{problems:?}");
    assert_eq!(syntax[0].severity, Severity::Error);
    assert_eq!(syntax[0].asset, id(1));
    assert_eq!(syntax[0].chunk, "base");
    assert!(
        syntax[0].message.contains("field:material."),
        "{}",
        syntax[0].message
    );
    assert!(
        syntax[0].message.contains("assets/ui/menu.level.ron"),
        "{}",
        syntax[0].message
    );
}

/// A `field:` token marks only the path-less dependencies whose `reference_fields` entry names a
/// matching field (the same path, or a path below it); other path-less dependencies stay required.
#[test]
fn a_field_token_marks_only_the_matching_path_less_dependencies() {
    let fields = format!("material.albedo={}, mesh={}, materials.0={}", id(7), id(8), id(9));
    let reg = AssetRegistry::from_entries([
        rec(
            1,
            "ui/menu.level.ron",
            &[7, 8, 9],
            &[
                (OPTIONAL_REFERENCE_TAG, "field:material".into()),
                ("reference_fields", fields),
            ],
        ),
        // A field token with no `reference_fields` entry for the dependency marks nothing.
        rec(
            2,
            "ui/hud.level.ron",
            &[7],
            &[(OPTIONAL_REFERENCE_TAG, "field:mesh".into())],
        ),
    ]);
    let optional = optional_references(&reg);
    assert_eq!(
        optional.into_iter().collect::<Vec<_>>(),
        vec![(id(1), id(7))],
        "material matches material.albedo only (not mesh, not materials.0)"
    );
}

/// A malformed `reference_fields` entry is `optional_reference_syntax` too, and marks nothing.
#[test]
fn a_malformed_reference_fields_entry_is_an_optional_reference_syntax_problem() {
    let reg = AssetRegistry::from_entries([rec(
        1,
        "ui/menu.level.ron",
        &[7],
        &[
            (OPTIONAL_REFERENCE_TAG, "field:mesh".into()),
            ("reference_fields", format!("mesh={}, mesh.=not-an-id", id(7))),
        ],
    )]);
    let rules = ChunkRules::from_manifest_toml(RULES).expect("rules");
    let a = assign(&reg, &rules, &[]).expect("assign");
    let optional = optional_references(&reg);
    assert!(optional.contains(&(id(1), id(7))), "{optional:?}");
    let problems = check_references_with(&reg, &a, &rules, &optional);
    let syntax: Vec<_> = problems
        .iter()
        .filter(|p| p.reason == "optional_reference_syntax")
        .collect();
    assert_eq!(syntax.len(), 1, "{problems:?}");
    assert!(
        syntax[0].message.contains("mesh.=not-an-id"),
        "{}",
        syntax[0].message
    );
}
