// SPDX-License-Identifier: MPL-2.0
//! The green documentation checks are gate steps (ADR-11269).
//!
//! [`plan`] is the list of the merge gate's cheap checks, and `ci.yml` runs every step of it
//! (`ci_workflows`). The documentation checks that were green and ran in neither
//! are steps of both: `adr-index --check` and `manual --check`. The build machines gate's CPU runner names
//! its xtask checks one by one (`tools/gaterig/fgate-remote-rig.patch`, which `host-selftest.sh`
//! reads back), so the same commands stand there too. A check that is not green on a base is not
//! wired (`release-notes --check` fails there); the lane that makes one green adds it here, to
//! `DOC_CHECKS`, and to every list this file reads.

use std::path::{Path, PathBuf};

use xtask::preflight::{Scope, Step, StepKind, plan};

/// The documentation checks the gate runs: `(step name, command)`, in plan order.
const DOC_CHECKS: [(&str, &str); 2] = [
    ("adr-index", "cargo xtask adr-index --check"),
    ("manual", "cargo xtask manual --check"),
];

/// The pages that list the gate's steps; each must name every check's command.
const GATE_PAGES: [&str; 3] = [
    "docs/04-conventions.md",
    "docs/06-testing-and-ci.md",
    "book/user-guide/merge-gate.md",
];

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// The commands of `steps`, in order.
fn commands(steps: &[Step]) -> Vec<String> {
    steps.iter().map(Step::display).collect()
}

/// The checks of the build machines gate's explicit check loop in `patch`, as the loop quotes them.
fn gate_loop_checks(patch: &str) -> Vec<String> {
    let line = patch
        .lines()
        .find(|l| l.starts_with("+    for check in "))
        .unwrap_or_else(|| panic!("the farm gate's check loop is not in the patch:\n{patch}"));
    let list = line
        .strip_prefix("+    for check in ")
        .and_then(|l| l.strip_suffix("; do"))
        .unwrap_or_else(|| panic!("unexpected loop line: {line}"));
    let mut checks = Vec::new();
    let mut rest = list;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else { break };
        checks.push(after[..end].to_string());
        rest = &after[end + 1..];
    }
    checks
}

#[test]
fn the_plan_runs_every_green_doc_check_in_every_scope() {
    let scopes = [
        Scope::Workspace,
        Scope::Packages(vec!["regia_core".to_string()]),
        Scope::Packages(Vec::new()),
    ];
    for scope in &scopes {
        for (build, features) in [(true, true), (true, false), (false, true), (false, false)] {
            let steps = plan(scope, build, features, "main");
            let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
            let shown = commands(&steps);
            let mut positions = Vec::new();
            for (name, command) in DOC_CHECKS {
                let at = names.iter().position(|n| *n == name).unwrap_or_else(|| {
                    panic!(
                        "`{command}` is not a preflight step (scope {scope:?}, build {build}, \
                         features {features})"
                    )
                });
                assert_eq!(shown[at], command, "step `{name}` runs another command");
                positions.push(at);
            }
            assert!(
                positions.windows(2).all(|w| w[0] < w[1]),
                "the doc checks are out of plan order: {positions:?}"
            );
            // Beside `book-check`, the other documentation check: after it, before `llms-txt`. A
            // package run reads the ADR index before it compiles instead (ADR-17339): after the
            // book fences, before clippy.
            let book = names
                .iter()
                .position(|n| *n == "book-check")
                .expect("book-check step");
            let llms = names
                .iter()
                .position(|n| *n == "llms-txt")
                .expect("llms-txt step");
            let mut beside_book = positions.clone();
            if matches!(scope, Scope::Packages(names) if !names.is_empty()) {
                let index = beside_book.remove(0);
                let at = |step: &str| names.iter().position(|n| *n == step);
                let (fences, clippy) = (at("book fences"), at("clippy"));
                assert!(
                    fences.is_some_and(|at| at < index) && clippy.is_some_and(|at| index < at),
                    "a package run checks the ADR index between the book fences and clippy: \
                     fences {fences:?}, adr-index {index}, clippy {clippy:?}"
                );
            }
            assert!(
                beside_book.iter().all(|at| book < *at && *at < llms),
                "the doc checks run between `book-check` and `llms-txt`: book-check {book}, \
                 doc checks {positions:?}, llms-txt {llms}"
            );
        }
    }
}

#[test]
fn each_doc_check_is_a_build_free_xtask_command_with_a_fix() {
    let steps = plan(&Scope::Workspace, true, true, "main");
    for (name, command) in DOC_CHECKS {
        let step = steps
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("`{command}` is not a preflight step"));
        let StepKind::Xtask(args) = &step.kind else {
            panic!("step `{name}` is not an xtask command")
        };
        // The subcommand comes first: the step runs no cargo build, test or metadata of its own.
        assert_eq!(args.first().map(String::as_str), Some(name), "`{command}`");
        assert_eq!(
            format!("cargo xtask {}", args.join(" ")),
            command,
            "step `{name}`"
        );
        let fix = step
            .fix
            .unwrap_or_else(|| panic!("step `{name}` has no fix line"));
        // A step that guards a generated file names its generator; a lint's step says what to fix or record.
        if matches!(name, "adr-index" | "manual") {
            let generator = format!("cargo xtask {name}");
            assert!(fix.starts_with(&generator), "`{name}` fix: {fix}");
        } else {
            assert!(
                !fix.is_empty() && !fix.starts_with("cargo xtask"),
                "`{name}` fix: {fix}"
            );
        }
    }
}

#[test]
fn ci_and_the_gate_runner_name_each_doc_check() {
    let ci = read(".github/workflows/ci.yml");
    let checks = gate_loop_checks(&read("tools/gaterig/fgate-remote-rig.patch"));
    let selftest = read("tools/gaterig/host-selftest.sh");
    for (name, command) in DOC_CHECKS {
        let line = format!("- run: {command}");
        assert!(
            ci.lines().any(|l| l.trim() == line),
            "ci.yml does not run `{command}` (gate step `{name}`)"
        );
        let args = command
            .strip_prefix("cargo xtask ")
            .unwrap_or_else(|| panic!("`{command}` is not an xtask command"));
        assert!(
            checks.iter().any(|c| c == args),
            "the farm gate's check loop does not run `{args}` (it runs {checks:?})"
        );
        // The gate host's selftest reads the loop back by word and by mocked command.
        let word = format!("'{args}'");
        assert!(
            selftest.contains(&word),
            "host-selftest.sh does not require the word {word}"
        );
        let called = format!("'xtask {args}'");
        assert!(
            selftest.contains(&called),
            "host-selftest.sh does not require the command {called}"
        );
    }
}

#[test]
fn the_gate_documentation_names_each_doc_check() {
    for page in GATE_PAGES {
        let text = read(page);
        for (name, command) in DOC_CHECKS {
            let args = command
                .strip_prefix("cargo xtask ")
                .unwrap_or_else(|| panic!("`{command}` is not an xtask command"));
            assert!(
                text.contains(&format!("`{args}`")),
                "{page} does not name the gate step `{args}` (`{name}`)"
            );
        }
    }
}

/// The bullet of `page` that starts with `lead`, up to the next top-level bullet or heading.
fn bullet<'a>(page: &'a str, lead: &str) -> &'a str {
    let start = page
        .find(lead)
        .unwrap_or_else(|| panic!("no bullet starts with {lead:?}"));
    let rest = &page[start..];
    let end = rest
        .match_indices('\n')
        .map(|(i, _)| i + 1)
        .find(|&i| rest[i..].starts_with("- ") || rest[i..].starts_with('#') || rest[i..].starts_with('\n'))
        .unwrap_or(rest.len());
    &rest[..end]
}

/// The backtick spans of `text`, in order.
fn code_spans(text: &str) -> Vec<&str> {
    text.split('`').skip(1).step_by(2).collect()
}

#[test]
fn the_merge_gate_page_lists_the_doc_checks_in_plan_order() {
    let page = read("book/user-guide/merge-gate.md");
    let order = bullet(&page, "- the xtask checks in the farm gate's order:");
    let steps = commands(&plan(&Scope::Workspace, true, true, "main"));
    // Each span that is a plan step's xtask command, with its plan position, in page order. The
    // list ends at `api-snapshot`; later spans in the bullet are prose.
    let mut listed: Vec<(&str, usize)> = Vec::new();
    for span in code_spans(order) {
        if let Some(at) = steps.iter().position(|c| *c == format!("cargo xtask {span}")) {
            if listed.iter().any(|(s, _)| *s == span) {
                continue;
            }
            listed.push((span, at));
        }
        if span == "api-snapshot" {
            break;
        }
    }
    assert!(
        listed.windows(2).all(|w| w[0].1 < w[1].1),
        "the farm-gate-order bullet is out of plan order: {listed:?}"
    );
    let names: Vec<&str> = listed.iter().map(|(s, _)| *s).collect();
    let book = names
        .iter()
        .position(|n| *n == "book-check")
        .unwrap_or_else(|| panic!("the bullet does not list `book-check`: {names:?}"));
    let expected: Vec<&str> = DOC_CHECKS
        .iter()
        .map(|(_, c)| c.strip_prefix("cargo xtask ").unwrap_or(c))
        .collect();
    assert_eq!(
        names.get(book + 1..book + 1 + expected.len()),
        Some(&expected[..]),
        "the doc checks are not listed directly after `book-check`: {names:?}"
    );
    assert!(
        order.contains("red until then"),
        "the bullet no longer says the generated-file checks are red until regenerated:\n{order}"
    );
}

#[test]
fn the_loop_reader_keeps_quoted_arguments_together() {
    let patch = "+  if [ \"${FGATE_RIG_SERIAL:-0}\" = 1 ]; then\n\
                 +    for check in \"check-features\" \"perf-budgets --counts-only --enforce\" \"net-soak --plan gate --release --jobs 8\"; do\n\
                 +      name=${check%% *}\n";
    assert_eq!(
        gate_loop_checks(patch),
        [
            "check-features",
            "perf-budgets --counts-only --enforce",
            "net-soak --plan gate --release --jobs 8"
        ]
    );
}
