// SPDX-License-Identifier: MPL-2.0
//! `docs/security/threat-model.md` stays true to the code (ADR-3206): every mitigation row has a test
//! or says why it has none, every file and symbol it cites exists, every test it names exists and is a
//! test, and it makes no absolute claim. Line numbers drift, so they are checked only for being inside
//! the file; the symbol is the stable reference.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/<name> has a repository root")
        .to_path_buf()
}

fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

/// Every `` `text` `` span of a table cell.
fn spans(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

/// The cells of a Markdown table row; a `|` inside backticks does not occur in this document.
fn cells(line: &str) -> Vec<&str> {
    line.trim().trim_matches('|').split('|').map(str::trim).collect()
}

/// Whether `text` defines `name` as a test: `fn name(` with `#[test]` a short way above it.
fn defines_test(text: &str, name: &str) -> bool {
    let needle = format!("fn {name}(");
    text.match_indices(&needle).any(|(at, _)| {
        let from = at.saturating_sub(400);
        // Back to a character boundary: the span is only searched for an ASCII attribute.
        let from = (from..at).find(|i| text.is_char_boundary(*i)).unwrap_or(at);
        text[from..at].contains("#[test]")
    })
}

struct Problems(Vec<String>);

impl Problems {
    fn check_code(&mut self, root: &Path, line: &str, cell: &str) {
        if cell == "none" {
            return;
        }
        let spans = spans(cell);
        let (Some(place), Some(symbol)) = (spans.first(), spans.get(1)) else {
            self.0.push(format!("no `file:line` `symbol`: {line}"));
            return;
        };
        let Some((file, number)) = place.rsplit_once(':') else {
            self.0.push(format!("no line number in {place}: {line}"));
            return;
        };
        let Ok(text) = std::fs::read_to_string(root.join(file)) else {
            self.0.push(format!("no such file {file}: {line}"));
            return;
        };
        if !text.contains(symbol) {
            self.0.push(format!("{file} has no `{symbol}`: {line}"));
        }
        let number: usize = number.parse().unwrap_or(usize::MAX);
        if number == 0 || number > text.lines().count() {
            self.0
                .push(format!("{place} is past the end of the file: {line}"));
        }
    }

    fn check_test(&mut self, root: &Path, line: &str, cell: &str) {
        if let Some(why) = cell.strip_prefix("untested:") {
            if why.trim().len() < 12 {
                self.0.push(format!("`untested:` needs a reason: {line}"));
            }
            return;
        }
        let tests = spans(cell);
        if tests.is_empty() {
            self.0.push(format!("no test and no `untested: why`: {line}"));
        }
        for test in tests {
            let Some((file, name)) = test.split_once("::") else {
                self.0.push(format!("a test is `file::name`, got {test}: {line}"));
                continue;
            };
            match std::fs::read_to_string(root.join(file)) {
                Ok(text) if defines_test(&text, name) => {}
                Ok(_) => self.0.push(format!("{file} has no test `{name}`: {line}")),
                Err(_) => self.0.push(format!("no such test file {file}: {line}")),
            }
        }
    }
}

#[test]
fn every_row_of_the_threat_model_cites_real_code_and_a_test_or_a_reason() {
    let root = repo_root();
    let doc = read(&root, "docs/security/threat-model.md");
    let mut problems = Problems(Vec::new());
    let mut rows = 0;
    let mut in_table = false;
    for line in doc.lines() {
        if line.starts_with("| Mitigation | Code | Test |") {
            in_table = true;
            continue;
        }
        if !line.starts_with('|') {
            in_table = false;
            continue;
        }
        if !in_table || line.starts_with("|---") {
            continue;
        }
        rows += 1;
        let row = cells(line);
        if row.len() != 3 {
            problems.0.push(format!("{} cells, not 3: {line}", row.len()));
            continue;
        }
        problems.check_code(&root, line, row[1]);
        problems.check_test(&root, line, row[2]);
    }
    assert!(rows > 100, "{rows} rows: the tables were not found");
    assert!(problems.0.is_empty(), "{}", problems.0.join("\n"));
}

/// The brief's list of boundaries: a boundary cannot be dropped without changing this test.
#[test]
fn the_threat_model_covers_every_boundary() {
    let doc = read(&repo_root(), "docs/security/threat-model.md");
    for boundary in [
        "Agent WebSocket server and token",
        "MCP over stdio and HTTP",
        "Planted links in `.regia/agent/`",
        "Project files from a cloned repository",
        "Mods, Workshop content and the Lua sandbox",
        "Dynamic extensions and `[[tool]]` commands",
        "Network packets and transport identity",
        "Content delivery client and server",
        "Save files, replays and demos",
        "Paks and cooked assets",
        "Importers",
        "Crash upload and log scrubbing",
        "The DCC feed",
        "The hot-reload dylib",
        "`regia engine verify` and release trees",
        // X-05 (ADR-11306): hosted agent sessions are a boundary with a by-design residual.
        "Hosted agent sessions",
    ] {
        assert!(
            doc.lines().any(|l| l.starts_with("## ") && l.ends_with(boundary)),
            "no section for {boundary}"
        );
        let in_overview = doc
            .lines()
            .any(|l| l.starts_with("| ") && l.contains(&format!("[{boundary}]")));
        assert!(in_overview, "no overview row for {boundary}");
    }
    assert!(doc.contains("## Trusted by design"));
}

/// No absolute claims, in the document or the book page: say what was tested.
#[test]
fn the_security_pages_make_no_absolute_claim() {
    let root = repo_root();
    for page in ["docs/security/threat-model.md", "book/user-guide/security.md"] {
        let text = read(&root, page).to_ascii_lowercase();
        for claim in [
            "is secure",
            "are secure",
            "fully secure",
            "guarantee",
            "unhackable",
            "impossible to",
            "cannot be exploited",
            "safe from",
        ] {
            assert!(!text.contains(claim), "{page} says {claim:?}");
        }
    }
}

/// Every `ADR-<n>` heading defined in `docs/decisions.md`.
fn decision_adr_headings(decisions: &str) -> HashSet<&str> {
    decisions
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("## ")?;
            let after = rest.strip_prefix("ADR-")?;
            let digits = after.bytes().take_while(u8::is_ascii_digit).count();
            (digits > 0).then_some(&rest[..4 + digits])
        })
        .collect()
}

/// Every `ADR-<n>` token in `text` bounded by non-identifier bytes.
fn cited_adrs(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    for (start, _) in text.match_indices("ADR-") {
        if start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            continue;
        }
        let after = &text[start + 4..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            continue;
        }
        let end = start + 4 + digits;
        if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            continue;
        }
        found.push(&text[start..end]);
    }
    found
}

/// Every ADR number cited in the threat model or this test file exists in `docs/decisions.md`.
#[test]
fn every_adr_cited_in_threat_model_and_its_test_exists_in_decisions() {
    let root = repo_root();
    let decisions = read(&root, "docs/decisions.md");
    let headings = decision_adr_headings(&decisions);
    assert!(
        headings.len() > 100,
        "{} ADR headings: docs/decisions.md was not parsed",
        headings.len()
    );
    let mut missing = Vec::new();
    for rel in [
        "docs/security/threat-model.md",
        "crates/regia_core/tests/threat_model_doc.rs",
    ] {
        let text = read(&root, rel);
        let cited = cited_adrs(&text);
        assert!(!cited.is_empty(), "{rel} cites no ADR headings");
        for adr in cited {
            if !headings.contains(adr) {
                missing.push(format!(
                    "{rel} cites {adr}, which has no heading in docs/decisions.md"
                ));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// The Linux bubblewrap example in `book/agents/agent-panel.md` masks per-user runtime sockets,
/// states what `--ro-bind / /` and the shared network namespace leave reachable, and creates the
/// destination directory before binding paths under `$HOME` (ADR-11909).
#[test]
fn agent_panel_bubblewrap_example_documents_limits_and_home_bind_prerequisites() {
    let doc = read(&repo_root(), "book/agents/agent-panel.md");
    assert!(
        doc.contains("--tmpfs /run/user"),
        "book/agents/agent-panel.md must mask /run/user in the bubblewrap example"
    );
    assert!(
        doc.contains("outside $HOME and /run/user"),
        "book/agents/agent-panel.md must state what --ro-bind / / leaves readable outside $HOME and /run/user"
    );
    assert!(
        doc.contains("abstract Unix sockets"),
        "book/agents/agent-panel.md must state the shared network namespace / abstract Unix sockets limit"
    );
    assert!(
        doc.contains("Regia's tests do not run this example"),
        "book/agents/agent-panel.md must keep the notice that Regia's tests do not run the example"
    );
    let home_tmpfs = doc
        .find("--tmpfs \"$HOME\"")
        .expect("bubblewrap example masks $HOME with --tmpfs");
    let after_home = &doc[home_tmpfs..];
    let dir_pwd = after_home.find("--dir \"$PWD\"");
    let bind_pwd = after_home.find("--bind \"$PWD\" \"$PWD\"");
    assert!(
        matches!((dir_pwd, bind_pwd), (Some(d), Some(b)) if d < b),
        "bubblewrap example must create `--dir \"$PWD\"` after `--tmpfs \"$HOME\"` and before `--bind \"$PWD\" \"$PWD\"`"
    );
    assert!(
        doc.contains("project under `$HOME`") || doc.contains("projects under `$HOME`"),
        "book/agents/agent-panel.md must explain that a project under `$HOME` needs the destination directory created before binding"
    );
    assert!(
        doc.contains("--dir <its folder> --ro-bind <its folder> <its folder>"),
        "book/agents/agent-panel.md must create the destination directory before `--ro-bind` for an agent under `$HOME`"
    );
}
