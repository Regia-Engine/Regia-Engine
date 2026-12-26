// SPDX-License-Identifier: MPL-2.0
//! No body model, dataset or pose network whose license forbids commercial use may enter the
//! engine: not as code, not as a default, not as a weight file.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

/// The excluded names, spelled in halves so this file does not contain them.
const EXCLUDED: [(&str, &str); 7] = [
    ("sm", "pl"),
    ("sm", "plx"),
    ("sm", "plh"),
    ("am", "ass"),
    ("gh", "um"),
    ("mano", "layer"),
    ("vpo", "ser"),
];

/// Directories read, relative to the workspace root.
const ROOTS: [&str; 8] = [
    "crates",
    "assets",
    "samples",
    "examples",
    "starter-content",
    "vendor",
    "xtask",
    "tools",
];

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        let name = entry.file_name();
        if kind.is_dir() {
            if name != "target" && name != ".git" {
                files(&path, out);
            }
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

/// The excluded words `text` holds, split at anything that is not a letter or a digit (so
/// `foo_bar.npz`, `foo-bar` and `FooBar::new` paths are all seen by their parts).
fn excluded_words(text: &str) -> Vec<String> {
    let names: Vec<String> = EXCLUDED.iter().map(|(a, b)| format!("{a}{b}")).collect();
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| (4..=16).contains(&w.len()))
        .map(str::to_ascii_lowercase)
        .filter(|w| names.iter().any(|n| w == n))
        .collect()
}

#[test]
fn no_restricted_model_names_in_tree() {
    let (a, b) = EXCLUDED[0];
    assert_eq!(
        excluded_words(&format!(
            "load {a}{b}-model, {}{b}_body.npz; simple sample",
            a.to_uppercase()
        ))
        .len(),
        2,
        "the scan sees an excluded name"
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut all = Vec::new();
    for dir in ROOTS {
        files(&root.join(dir), &mut all);
    }
    assert!(
        all.len() > 100,
        "the scan reads the workspace ({} files)",
        all.len()
    );
    let port = root.join("crates/regia_animation/src/retarget_solve.rs");
    assert!(
        all.iter()
            .any(|p| p.ends_with("regia_animation/src/retarget_solve.rs")),
        "{port:?} is scanned"
    );
    let mut hits = Vec::new();
    for path in &all {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for word in excluded_words(&name) {
            hits.push(format!("{}: file name {word}", path.display()));
        }
        let source = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e,
                "rs" | "toml" | "ron" | "py" | "wgsl" | "json" | "yml" | "yaml" | "sh"
            )
        });
        if !source {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            for word in excluded_words(&text) {
                hits.push(format!("{}: {word}", path.display()));
            }
        }
    }
    assert!(hits.is_empty(), "excluded models: {hits:#?}");
}
