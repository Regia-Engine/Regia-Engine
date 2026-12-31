// SPDX-License-Identifier: MPL-2.0
//! `book-check`'s logic-task rule (spec 143 § 4.3): every task under `logic::`, `kit::` and
//! `rules::` has a `TaskDoc` (the palette label, category, parameter help) and is named on an
//! agent-guide page under `book/agents/`.
//!
//! The task set is the engine's tables (`regia_ai::logic::BUILTIN_TASKS`, `INTEGRATION_ACTIONS`,
//! `ENGINE_TASKS`) plus every task path a crate registers in source: a `register(`,
//! `register_factory(` or `register_doc(` call whose first argument is a `"logic::Name"` literal or a `const` holding
//! one. The documented set is `regia_ai::logic::engine_task_docs` plus the paths of every
//! `register_doc(` call. Test code (files named `tests.rs` or `*_tests.rs`, `tests/` directories,
//! and a file's tail from `#[cfg(test)]` on) is not scanned.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

/// The task path prefixes the rule covers.
pub const PREFIXES: [&str; 3] = ["logic::", "kit::", "rules::"];

/// Whether `path` is a covered task path: a prefix, then a type-like name.
fn covered(path: &str) -> bool {
    PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix).is_some_and(|name| {
            name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

/// What a source scan found.
#[derive(Debug, Default)]
pub struct Scan {
    /// Registered covered task paths, with the file that registers each.
    pub registered: BTreeMap<String, String>,
    /// Paths a `register_doc(` call documents.
    pub documented: BTreeSet<String>,
}

fn is_test_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name == "tests.rs"
        || name.ends_with("_tests.rs")
        || path
            .components()
            .any(|c| c.as_os_str() == "tests" || c.as_os_str() == "benches")
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_sources(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") && !is_test_file(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// The file's text before its first `#[cfg(test)]`.
fn non_test_text(text: &str) -> &str {
    text.find("#[cfg(test)]").map_or(text, |at| &text[..at])
}

/// The string literal or identifier that starts `rest` (after whitespace).
enum Arg<'a> {
    Literal(&'a str),
    Ident(&'a str),
}

fn first_arg(rest: &str) -> Option<Arg<'_>> {
    let rest = rest.trim_start();
    if let Some(body) = rest.strip_prefix('"') {
        return body.find('"').map(|end| Arg::Literal(&body[..end]));
    }
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
        .unwrap_or(rest.len());
    let ident = &rest[..end];
    // `crate::logic::FOO` names the constant `FOO`.
    let ident = ident.rsplit("::").next().unwrap_or(ident);
    (!ident.is_empty()).then_some(Arg::Ident(ident))
}

/// `const NAME: &str = "logic::Name";` declarations.
fn task_consts(text: &str, out: &mut BTreeMap<String, String>) {
    for line in text.lines() {
        let line = line.trim_start();
        let line = line.strip_prefix("pub ").unwrap_or(line);
        let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
        let Some(rest) = line.strip_prefix("const ") else {
            continue;
        };
        let Some((name, value)) = rest.split_once(':') else {
            continue;
        };
        let Some((_, value)) = value.split_once('=') else {
            continue;
        };
        if let Some(Arg::Literal(path)) = first_arg(value)
            && covered(path)
        {
            out.insert(name.trim().to_string(), path.to_string());
        }
    }
}

/// The resolved first arguments of every `<call>(` in `text`.
fn call_paths(text: &str, call: &str, consts: &BTreeMap<String, String>) -> Vec<String> {
    let needle = format!("{call}(");
    let mut paths = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find(&needle) {
        let start = from + at;
        from = start + needle.len();
        // A whole call name: `.register(`, `register(`, not `unregister(`.
        let before = text[..start].chars().next_back();
        if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let path = match first_arg(&text[from..]) {
            Some(Arg::Literal(path)) => Some(path.to_string()),
            Some(Arg::Ident(name)) => consts.get(name).cloned(),
            None => None,
        };
        if let Some(path) = path.filter(|p| covered(p)) {
            paths.push(path);
        }
    }
    paths
}

/// Scans every crate's non-test sources under `root/crates`.
///
/// # Errors
///
/// A directory or file that cannot be read.
pub fn scan(root: &Path) -> Result<Scan> {
    let mut files = Vec::new();
    let crates = root.join("crates");
    if crates.is_dir() {
        rust_sources(&crates, &mut files)?;
    }
    files.sort();
    let texts = files
        .iter()
        .map(|f| Ok((f, std::fs::read_to_string(f)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut consts = BTreeMap::new();
    for (_, text) in &texts {
        task_consts(non_test_text(text), &mut consts);
    }
    let mut scan = Scan::default();
    for (file, text) in &texts {
        let text = non_test_text(text);
        let rel = file
            .strip_prefix(root)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        for call in ["register", "register_factory"] {
            for path in call_paths(text, call, &consts) {
                scan.registered.entry(path).or_insert_with(|| rel.clone());
            }
        }
        for path in call_paths(text, "register_doc", &consts) {
            scan.registered.entry(path.clone()).or_insert_with(|| rel.clone());
            scan.documented.insert(path);
        }
    }
    Ok(scan)
}

/// The text of every `book/agents/*.md` page.
fn guide_pages(root: &Path) -> Result<Vec<String>> {
    let dir = root.join("book/agents");
    let mut pages = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md") {
                pages.push(std::fs::read_to_string(&path)?);
            }
        }
    }
    Ok(pages)
}

/// The rule's problems for the workspace (or fixture) at `root`, given the engine's own task
/// paths and documented paths.
///
/// # Errors
///
/// A source or guide page that cannot be read.
pub fn errors_with(root: &Path, engine_tasks: &[&str], engine_docs: &BTreeSet<&str>) -> Result<Vec<String>> {
    let scan = scan(root)?;
    let pages = guide_pages(root)?;
    let mut tasks: BTreeMap<String, String> = engine_tasks
        .iter()
        .filter(|p| covered(p))
        .map(|p| ((*p).to_string(), "crates/regia_ai/src/logic".to_string()))
        .collect();
    for (path, file) in scan.registered {
        tasks.entry(path).or_insert(file);
    }
    let mut errors = Vec::new();
    for (path, file) in &tasks {
        if !engine_docs.contains(path.as_str()) && !scan.documented.contains(path) {
            errors.push(format!(
                "logic task `{path}` (registered in {file}) has no TaskDoc: add it to \
                 regia_ai::logic::docs or register it with BtTaskRegistry::register_doc"
            ));
        }
        if !pages.iter().any(|page| regia_agent::mentions_token(page, path)) {
            errors.push(format!(
                "logic task `{path}` (registered in {file}) is named on no agent-guide page under book/agents/"
            ));
        }
    }
    Ok(errors)
}

/// The rule's problems for the workspace at `root` (the engine tables from `regia_ai`).
///
/// # Errors
///
/// A source or guide page that cannot be read.
pub fn errors(root: &Path) -> Result<Vec<String>> {
    let mut engine: Vec<&str> = regia_ai::logic::BUILTIN_TASKS.to_vec();
    engine.extend(regia_ai::logic::INTEGRATION_ACTIONS.iter().map(|t| t.task));
    engine.extend(regia_ai::logic::ENGINE_TASKS.iter().map(|(p, _)| *p));
    let docs: BTreeSet<&str> = regia_ai::logic::engine_task_docs().map(|(p, _)| p).collect();
    errors_with(root, &engine, &docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(files: &[(&str, &str)]) -> PathBuf {
        let root = regia_test_utils::unique_temp_dir("task-docs-fixture");
        for (name, text) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        }
        root
    }

    const GAME: &str = r#"
pub const OPEN: &str = "logic::OpenGate";
fn plugin(registry: &mut BtTaskRegistry) {
    registry.register(OPEN, |_| Box::new(Open));
    registry.register_factory("logic::Undocumented", || Box::new(Open));
    registry.register_doc("kit::Collect", TaskDoc::new("Pickups", "Collect"), |_| Box::new(Open));
    registry.register("game::Other", |_| Box::new(Open));
}
#[cfg(test)]
mod tests {
    fn t(registry: &mut BtTaskRegistry) { registry.register("logic::TestOnly", |_| Box::new(Open)); }
}
"#;

    #[test]
    fn book_check_fails_on_an_undocumented_logic_task() {
        let root = fixture(&[
            ("crates/game/src/lib.rs", GAME),
            (
                "crates/game/src/tests.rs",
                r#"registry.register("logic::InTests", f);"#,
            ),
            (
                "book/agents/logic.md",
                "Tasks: `logic::OpenGate`, `kit::Collect`, `logic::Undocumented`.\n",
            ),
        ]);
        let docs: BTreeSet<&str> = ["logic::OpenGate"].into_iter().collect();
        let errors = errors_with(&root, &[], &docs).expect("scan");
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].contains("`logic::Undocumented`") && errors[0].contains("no TaskDoc"));
        // A task the guide does not name fails too; tasks outside the prefixes are not covered.
        let root = fixture(&[
            ("crates/game/src/lib.rs", GAME),
            (
                "book/agents/logic.md",
                "Tasks: `logic::OpenGate`, `logic::Undocumented`.\n",
            ),
        ]);
        let docs: BTreeSet<&str> = ["logic::OpenGate", "logic::Undocumented"].into_iter().collect();
        let errors = errors_with(&root, &[], &docs).expect("scan");
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].contains("`kit::Collect`") && errors[0].contains("agent-guide"));
    }

    #[test]
    fn engine_tables_count_as_registered() {
        let root = fixture(&[("book/agents/logic.md", "`rules::AddScore`\n")]);
        let docs = BTreeSet::new();
        let errors = errors_with(&root, &["rules::AddScore", "regia_ai::MoveTo"], &docs).expect("scan");
        assert_eq!(errors.len(), 1, "{errors:#?}");
        assert!(errors[0].contains("`rules::AddScore`"));
    }

    /// The workspace itself passes: every engine task is documented and named in the guide.
    #[test]
    fn the_workspace_documents_every_logic_task() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let errors = errors(&root).expect("scan");
        assert!(errors.is_empty(), "{errors:#?}");
    }
}
