// SPDX-License-Identifier: MPL-2.0
//! The glossary book page (`book/start/glossary.md`): common tool-neutral terms mapped to Regia
//! Engine names, reachable from Help ▸ Glossary, `editor.help_open { topic: "glossary" }`, the book
//! summary and both quick start pages. The page names no other product and none of the reserved
//! terms of `docs/01-cleanroom.md` § 3.4.

use std::path::{Path, PathBuf};

use regia_editor::about::{HelpTopic, find_help};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel)).unwrap_or_default()
}

/// The page text as lowercase words, so a term matches whole words only.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Whether `phrase` (one or more words) appears as consecutive whole words in `page`.
fn has_phrase(page: &[String], phrase: &str) -> bool {
    let want = words(phrase);
    page.windows(want.len()).any(|w| w == want.as_slice())
}

#[test]
fn the_glossary_page_maps_common_terms_and_is_linked_from_help_and_quick_start() {
    let page = read("book/start/glossary.md");
    assert!(
        page.starts_with("# Glossary"),
        "book/start/glossary.md is missing or has no title"
    );
    for row in [
        "| Scene, map | **Level** |",
        "| Game object, actor, node | **Entity** |",
        "| Template object, reusable asset | **Prefab** |",
        "| Properties panel, details panel | **Inspector** |",
        "| Asset baking, import for platform | **Cook** |",
    ] {
        assert!(page.contains(row), "glossary row missing: {row}");
    }
    assert!(
        read("book/SUMMARY.md").contains("](start/glossary.md)"),
        "SUMMARY.md has no glossary entry"
    );
    assert!(
        read("book/start/quickstart-human.md").contains("](glossary.md)"),
        "the quickstart does not link the glossary"
    );
    assert!(
        read("book/user-guide/quick-start.md").contains("](../start/glossary.md)"),
        "the quick start does not link the glossary"
    );

    let topic = HelpTopic::parse("glossary").expect("help topic `glossary`");
    assert_eq!(topic.name(), "glossary");
    let path = find_help(topic, &[repo_root()]).expect("the glossary page resolves from the repo root");
    assert!(path.is_file(), "{}", path.display());
    assert!(
        path.ends_with("book/start/glossary.md") || path.ends_with("book/build/start/glossary.html"),
        "{}",
        path.display()
    );
}

#[test]
fn the_glossary_page_names_no_other_product_or_reserved_term() {
    let page = words(&read("book/start/glossary.md"));
    assert!(!page.is_empty(), "book/start/glossary.md is missing");
    // docs/01-cleanroom.md § 3.4 reserved terms.
    let reserved = [
        "Unreal",
        "Blueprint",
        "Nanite",
        "Lumen",
        "Niagara",
        "MetaSound",
        "MetaHuman",
        "Chaos",
        "UObject",
        "UCLASS",
        "UPROPERTY",
        "UFUNCTION",
        "Pawn",
        "GameMode",
        "PlayerState",
        "GameInstance",
        "Sequencer",
        "Persona",
        "Cascade",
        "Slate",
        "UMG",
        "World Partition",
    ];
    // Other engines and content tools.
    let products = [
        "Unity",
        "Godot",
        "Blender",
        "Maya",
        "Houdini",
        "Unigine",
        "CryEngine",
        "Lumberyard",
        "O3DE",
        "GameMaker",
        "Roblox",
        "Epic",
        "Autodesk",
    ];
    for term in reserved.iter().chain(products.iter()) {
        assert!(!has_phrase(&page, term), "the glossary uses {term:?}");
    }
    assert!(
        !page.iter().any(|w| w.starts_with("fab")),
        "the glossary uses a reserved Fab* term"
    );
}
