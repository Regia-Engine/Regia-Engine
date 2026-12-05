// SPDX-License-Identifier: MPL-2.0
//! Document checks for the UI parity recount (ADR-10674): its format paragraph names the two open
//! wave-2 format rows, and the live rig documents use the public name (plan § 5 O-NAME: Rig Graph,
//! `.riggraph.ron`, `riggraph.*`, `rig_graph`).

use std::fs;
use std::path::{Path, PathBuf};

use regia_test_utils::book::workspace_root;

fn read_repo(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
}

fn slice_between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let from = text
        .find(start)
        .unwrap_or_else(|| panic!("missing start marker {start:?}"));
    let rest = &text[from + start.len()..];
    let until = rest.find(end).unwrap_or(rest.len());
    &rest[..until]
}

fn assert_contains(label: &str, text: &str, needle: &str) {
    assert!(
        text.contains(needle),
        "{label} does not contain {needle:?}.\n\
         ADR-10674's format paragraph says only the v09 comment-frame and render-layer briefs \
         need a frozen-format change by Wed 12-16. P-205 and P-226 are open SHOULD rows, and \
         spec 12 § 4a format batch 3 still lists their formats as unreleased (the rig document \
         and `dsp-graph`). Plan § 3.1: format rows report by Wed 12-16. O-WAVE2 (ruled 11-23) \
         releases those format lanes. The recount text has to name both rows on that date."
    );
}

/// The recount's own format claim, in the three files that commit it.
#[test]
fn recount_format_paragraph_names_p205_and_p226() {
    let root = workspace_root();
    let decisions = read_repo(&root.join("docs/decisions.md"));
    let adr = slice_between(&decisions, "## ADR-10674:", "\n## ADR-");
    let formats = slice_between(adr, "3. **Formats.**", "4. **Stale deferrals.**");
    assert_contains("ADR-10674 point 3", formats, "P-205");
    assert_contains("ADR-10674 point 3", formats, "P-226");
    assert_contains("ADR-10674 point 3", formats, "12-16");

    let roadmap = read_repo(&root.join("docs/specs/ui-parity-roadmap.md"));
    let recount = slice_between(&roadmap, "## 2026-11-23 recount", "\n## ");
    let deadline_lines: String = recount
        .lines()
        .filter(|line| line.contains("12-16"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_contains("roadmap recount 12-16 lines", &deadline_lines, "P-205");
    assert_contains("roadmap recount 12-16 lines", &deadline_lines, "P-226");

    // The release fragment is an internal record the public export leaves out (ADR-11157).
    let Some(fragment) =
        regia_test_utils::internal_files::internal_text("docs/releases/v0.1.28-v08-ui-parity-recount.md")
    else {
        return;
    };
    assert_contains("recount release fragment", &fragment, "P-205");
    assert_contains("recount release fragment", &fragment, "P-226");
}

fn rig_spec_path(root: &Path) -> PathBuf {
    let specs = root.join("docs/specs");
    let renamed = specs.join("104-rig-graph.md");
    if renamed.is_file() {
        renamed
    } else {
        specs.join("104-control-rig.md")
    }
}

fn assert_public_rig_name(path: &Path, text: &str) {
    let lower = text.to_lowercase();
    for old in ["control-rig", "controlrig", "control rig", "control_rig"] {
        assert!(
            !lower.contains(old),
            "{} still contains {old:?}. The 2026-11-23 O-NAME ruling (plan § 5) names this \
             feature Rig Graph. The retired name stays only in the rename ADR. A build lane \
             that follows this file will freeze the retired suffix and agent prefix.",
            path.display()
        );
    }
    assert!(
        text.contains(".riggraph.ron"),
        "{} does not name the public suffix `.riggraph.ron`",
        path.display()
    );
}

/// Spec 104, the spec 12 batch-3 row, and the proposed-format register are what a build change reads.
#[test]
fn live_rig_documents_use_the_public_rig_graph_name() {
    let root = workspace_root();
    let spec = rig_spec_path(&root);
    let spec_text = read_repo(&spec);
    assert_public_rig_name(&spec, &spec_text);
    assert!(
        spec_text.contains("riggraph."),
        "{} does not name the public agent prefix `riggraph.*`",
        spec.display()
    );

    let assets = root.join("docs/specs/12-assets.md");
    assert_public_rig_name(&assets, &read_repo(&assets));

    let proposed = root.join("docs/formats/proposed-formats.ron");
    assert_public_rig_name(&proposed, &read_repo(&proposed));
}
