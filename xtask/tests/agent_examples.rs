// SPDX-License-Identifier: MPL-2.0
//! ADR-12468: every agent method of `book/COVERAGE.md` has an example block (a fenced call on
//! one of the pages it is mapped to), and the JSON examples stay valid against the protocol.

use std::path::PathBuf;

use xtask::agent_examples;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask parent")
        .to_path_buf()
}

/// The acceptance test of the lane: on the integration base 1 1xx methods of the method table
/// and the host extension table had no fenced call on any of their pages.
#[test]
fn every_agent_method_has_an_example_block() {
    let report = agent_examples::check(&workspace_root()).expect("check");
    assert!(
        report.gaps.is_empty(),
        "{} method(s) without an example block:\n{}",
        report.gaps.len(),
        report.gaps.join("\n")
    );
}

/// The `book-check` hook (ADR-12468): with a dispatcher present, a method whose page names it but
/// never calls it is an error, and a fenced call on the page clears it. The guide topics the
/// check also reads may bring their own findings; this test looks at the example-block lines.
#[test]
fn book_check_fails_for_a_method_without_an_example_block() {
    let root = regia_test_utils::unique_temp_dir("xtask-agent-examples-hook");
    let write = |rel: &str, contents: &str| {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, contents).expect("write");
    };
    write(
        "crates/regia_agent/src/dispatch.rs",
        "fn route(method: &str) {\n    match method {\n        \"agent.hello\" => {}\n        other => {}\n    }\n}\n",
    );
    write(
        "book/COVERAGE.md",
        "| Method | MCP tool | Agent page |\n|---|---|---|\n| `agent.hello` | `hello` | [protocol](agents/protocol.md) |\n",
    );
    write(
        "book/agents/protocol.md",
        "# Protocol\n\nStart with `agent.hello`: it reports the protocol version.\n",
    );
    let errors = agent_examples::book_check_errors(&root);
    assert!(
        errors
            .iter()
            .any(|e| e.contains("`agent.hello` has no example block")),
        "{errors:#?}"
    );
    write(
        "book/agents/protocol.md",
        "# Protocol\n\n```json\nagent.hello { \"client\": \"cli\", \"model\": \"m\" }\n```\n",
    );
    let errors = agent_examples::book_check_errors(&root);
    let gaps: Vec<_> = errors
        .iter()
        .filter(|e| e.contains("has no example block"))
        .collect();
    assert!(gaps.is_empty(), "{gaps:#?}; other lines: {errors:#?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The examples the lane appended are `json` fences, which `cargo xtask agent-examples` reads:
/// none may be a new finding (an undeclared param, a missing required one, a wrong kind, a method
/// outside the protocol). `cargo xtask agent-examples` is the same check as a command.
#[test]
fn the_workspace_examples_add_no_finding() {
    let report = agent_examples::check(&workspace_root()).expect("check");
    assert!(
        report.new.is_empty(),
        "{} new finding(s):\n{}",
        report.new.len(),
        report
            .new
            .iter()
            .map(|f| format!("{f:?}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(report.stale.is_empty(), "{:?}", report.stale);
}
