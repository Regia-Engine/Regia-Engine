// SPDX-License-Identifier: MPL-2.0
//! Crowd files from a tool (ADR-16641): every example in the book page and the format document loads, and
//! `crowd.validate` answers through the dispatcher for a project file.

use std::path::{Path, PathBuf};

use regia_agent::crowd_files::{CrowdFileFormat, check_crowd_bytes};
use regia_agent::{AgentSettings, LocalReply, call_local};
use regia_app::prelude::App;
use serde_json::{Value, json};

const BRAIN: &str = include_str!("fixtures/format-corpus/crowd-brain/v1.crowdbrain.ron");
const RON_FORMATS: [CrowdFileFormat; 4] = [
    CrowdFileFormat::Brain,
    CrowdFileFormat::MotionTree,
    CrowdFileFormat::Placement,
    CrowdFileFormat::Archetype,
];

/// The `ron` blocks of a page, each with the format its `## ` section names by suffix.
fn examples(page: &str) -> Vec<(CrowdFileFormat, usize, String)> {
    let (mut found, mut section, mut block) = (Vec::new(), None, None::<(usize, String)>);
    for (index, line) in page.lines().enumerate() {
        if let Some((start, mut text)) = block.take() {
            if line == "```" {
                let format = section.unwrap_or_else(|| panic!("line {start}: no format in the heading"));
                found.push((format, start, text));
            } else {
                text.push_str(line);
                text.push('\n');
                block = Some((start, text));
            }
        } else if line == "```ron" {
            block = Some((index + 1, String::new()));
        } else if line.starts_with("## ") {
            section = CrowdFileFormat::ALL
                .into_iter()
                .find(|format| line.contains(format.suffix()));
        }
    }
    assert!(block.is_none(), "an example is not closed");
    found
}

fn repo_file(path: &str) -> String {
    let full = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").join(path);
    std::fs::read_to_string(&full).unwrap_or_else(|error| panic!("{path}: {error}"))
}

#[test]
fn every_documented_example_loads() {
    for path in ["book/agents/crowd-files.md", "docs/formats/crowds.md"] {
        let examples = examples(&repo_file(path));
        for format in RON_FORMATS {
            let count = examples.iter().filter(|(found, ..)| *found == format).count();
            assert_eq!(count, 1, "{path}: {} examples", format.name());
        }
        for (format, line, text) in examples {
            let report = check_crowd_bytes(None, format, text.as_bytes());
            assert!(report.ok, "{path}:{line}: {:?}", report.errors);
        }
    }
}

fn call(app: &mut App, params: Value) -> Result<Value, String> {
    match call_local(
        app.world_mut(),
        "crowd.validate",
        params,
        Some("crowd-files-test"),
    ) {
        LocalReply::Done(Ok(value)) => Ok(value),
        LocalReply::Done(Err(error)) => Err(format!("{error:?}")),
        reply => panic!("crowd.validate: {reply:?}"),
    }
}

fn project_with(files: &[(&str, &str)]) -> (App, PathBuf) {
    let project = regia_test_utils::unique_temp_dir("crowd-validate");
    std::fs::create_dir_all(project.join("assets/ai")).expect("dir");
    for (name, text) in files {
        std::fs::write(project.join(name), text).expect("write");
    }
    let mut app = App::new();
    app.insert_resource(AgentSettings {
        project_dir: Some(project.clone()),
    });
    (app, project)
}

#[test]
fn crowd_files_are_validated_through_the_dispatcher() {
    let bad = BRAIN.replacen("commitment_bonus: 0.05", "commitment_bonus: 1.5", 1);
    assert_ne!(bad, BRAIN);
    let (mut app, project) = project_with(&[
        ("assets/ai/troop.crowdbrain.ron", BRAIN),
        ("assets/ai/broken.crowdbrain.ron", &bad),
        ("assets/ai/notes.txt", "not a crowd file"),
    ]);

    let ok = call(&mut app, json!({ "path": "assets/ai/troop.crowdbrain.ron" })).expect("answers");
    assert_eq!(ok["ok"], true, "{ok}");
    assert_eq!(ok["path"], "assets/ai/troop.crowdbrain.ron");
    assert_eq!(
        (&ok["format"], &ok["format_version"]),
        (&json!("crowd-brain"), &json!(1))
    );
    assert_eq!(ok["errors"], json!([]));

    let broken = call(&mut app, json!({ "path": "assets/ai/broken.crowdbrain.ron" })).expect("answers");
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["errors"][0]["code"], "crowd_brain_invalid", "{broken}");
    assert_eq!(broken["errors"][0]["path"], "commitment_bonus", "{broken}");

    let other = call(&mut app, json!({ "path": "assets/ai/notes.txt" })).expect("answers");
    assert_eq!(other["errors"][0]["code"], "crowd_file_format", "{other}");

    assert!(call(&mut app, json!({ "path": "../outside.crowdbrain.ron" })).is_err());
    assert!(call(&mut app, json!({})).is_err());
    let _ = std::fs::remove_dir_all(&project);
}
