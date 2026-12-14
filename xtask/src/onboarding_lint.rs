// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask onboarding-lint`: the user-facing onboarding files agree with the onboarding contract
//! (`xtask/onboarding/contract.md`, numbered like spec 125's sections; ADR-10135, ADR-10230)
//! and with the `regia` CLI.
//!
//! The files: the export overlay `dist/public-root/` (the user `AGENTS.md`, `CLAUDE.md`, `README.md`, the
//! MCP template under `dist/mcp/`), the Claude Code skills' sources under `dist/public-skills/` (the export
//! writes them to `.claude/skills/`) and the two book pages of the assistant path
//! (`book/start/assistant-setup.md`, `book/agents/onboarding.md`).
//! Each finding carries a stable code (documented on `book/agents/onboarding.md`):
//!
//! - **Question labels** (`question_id_mismatch`, `question_total_mismatch`, `question_missing`,
//!   `question_order`, `label_template_missing`): every `Question N of <total> · <id>` label names the id
//!   the contract's § 7 gives that number; the total is the number of numbered questions; Appendix A, the
//!   user `AGENTS.md`, `book/agents/onboarding.md` and the `regia-setup` skill name every question in § 7
//!   order; `AGENTS.md` states both label templates.
//! - **Consent labels** (`consent_step_unknown`): every `Consent · <step>` names a step of § 6.3.
//! - **Commands and flags** (`command_unknown`, `flag_unknown`, `pending_command_exists`): every
//!   `regia <subcommand>` in code (inline or fenced) is a command of `regia_cli` (read from source
//!   as `book-coverage` does) or is listed in `xtask/onboarding/pending-commands.txt`; every `--flag`
//!   passed to a command whose clap definition exists in `regia_cli` is declared by that command (or
//!   a parent/built-in `--help`/`--version`); a listed pending command or method that exists fails,
//!   so the list shrinks as features land.
//! - **Agent methods** (`agent_method_unknown`): every agent protocol method named in code
//!   (`regia agent call <area>.<name>` or standalone `` `<area>.<name>` ``) is registered in
//!   `regia_agent`'s runtime schema, a crate's `MethodSchema` literals, or `pending-commands.txt`.
//! - **Shape** (`agents_md_marker_missing`, `agents_md_too_long`, `agents_md_sections`,
//!   `claude_md_differs`, `skill_missing`, `skill_unknown`, `skill_front_matter`, `skill_too_long`,
//!   `skill_no_agents_link`, `skill_duplicates_rule`, `skill_in_overlay`, `mcp_template_invalid`,
//!   `onboarding_file_missing`): the marker line, at most 200 lines and Appendix A's sections in order for
//!   `AGENTS.md`; `CLAUDE.md` equal to § 4.2; the skills of § 5.1, each with `name` equal to its folder, a
//!   description, a body of at most 120 lines, a link to `AGENTS.md` and no rule copied from it; no
//!   `.claude/` folder inside the overlay (it would load as live skills in sessions on this repository);
//!   the MCP template parses.
//! - **Prerequisites** (`prerequisites_differ`, `install_row_missing`, `prerequisites_code_mismatch`):
//!   the per-OS table of the user `AGENTS.md` names the same backticked items per OS as § 6.1's table,
//!   every distribution its Linux row names has a row in `book/start/install.md`, and when
//!   `crates/regia_cli/src/commands/setup/steps.rs` is present (or `setup` is not pending), its
//!   `DISTRO_PACKAGES`, `check_windows_build_tools` and `check_xcode_clt` definitions agree with
//!   `AGENTS.md` and `book/start/install.md`.
//! - **Links** (`link_missing`): every relative link of an overlay or skill Markdown file resolves in the
//!   overlay or the repository (the export copies the overlay over the root and the skills to
//!   `.claude/skills/`).
//! - **Forbidden terms** (`forbidden_term`): no hand-written overlay or skill file contains a term of
//!   `xtask/onboarding/forbidden-terms.txt` (a private list the export leaves out; in a public export, which
//!   has neither the list nor `xtask/public-export.toml`, this check has no terms). The generated
//!   `llms.txt` and `llms-full.txt` are the book's text and are checked by the export's own scan.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use regex::Regex;

use crate::book_coverage::{cli_commands, cli_sources, nested_cli_commands, row_cells};

/// The onboarding contract, the source of the ids, steps, skills, Appendix A and the `CLAUDE.md` text
/// (ADR-10230; spec 125 takes its place when the v0.8 guided setup lands).
pub const SPEC: &str = "xtask/onboarding/contract.md";
/// The export overlay.
pub const OVERLAY: &str = "dist/public-root";
/// The user skills' sources, one `<name>/SKILL.md` per skill; the export writes them to `.claude/skills/`.
pub const SKILLS: &str = "dist/public-skills";
/// Where the export puts the skills in the snapshot (links in a skill resolve from there).
pub const SKILLS_PUBLISHED: &str = ".claude/skills";
/// Commands the docs name before they exist (one `regia` command path per line, `#` comments).
pub const PENDING: &str = "xtask/onboarding/pending-commands.txt";
/// Terms that must not appear in overlay text (one per line, `#` comments; private).
pub const FORBIDDEN: &str = "xtask/onboarding/forbidden-terms.txt";
/// The public export's private manifest; a public export has neither it nor [`FORBIDDEN`].
pub const EXPORT_MANIFEST: &str = "xtask/public-export.toml";
/// The agent-guide page of the setup flow.
pub const BOOK_ONBOARDING: &str = "book/agents/onboarding.md";
/// The agent-guide reference page of `regia setup` and `regia licence`.
pub const BOOK_SETUP: &str = "book/agents/setup.md";
/// The user page of the assistant path.
pub const BOOK_ASSISTANT: &str = "book/start/assistant-setup.md";
/// The hand-install page.
pub const BOOK_INSTALL: &str = "book/start/install.md";
/// The setup step implementations checked against the documented prerequisites.
pub const SETUP_STEPS: &str = "crates/regia_cli/src/commands/setup/steps.rs";
/// The marker the export checks for on the user `AGENTS.md`.
pub const AGENTS_MARKER: &str = "<!-- regia:user-agents-md -->";
/// Longest user `AGENTS.md`, in lines.
pub const AGENTS_MAX_LINES: usize = 200;
/// Longest skill body (after the front matter), in lines.
pub const SKILL_MAX_LINES: usize = 120;
/// The question label template `AGENTS.md` states, for a script of `total` numbered questions.
pub fn question_template(total: usize) -> String {
    format!("(Question N of {total} · <id>)")
}
/// The consent label template `AGENTS.md` states.
pub const CONSENT_TEMPLATE: &str = "(Consent · <step id>)";
/// The skill that runs the whole question script.
pub const SETUP_SKILL: &str = "regia-setup";

/// One finding: a stable code, the file and the message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    /// Lowercase code.
    pub code: &'static str,
    /// Repository-relative file.
    pub file: String,
    /// What is wrong.
    pub message: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}: {}", self.code, self.file, self.message)
    }
}

/// What the onboarding contract fixes.
#[derive(Debug, Clone, Default)]
pub struct SpecFacts {
    /// § 7 questions in order: (number as written after `Q`, id).
    pub questions: Vec<(String, String)>,
    /// Count of numbered (digit-only) questions: the `N of <total>`.
    pub total: usize,
    /// § 6.3 step ids.
    pub steps: BTreeSet<String>,
    /// § 5.1 skill names.
    pub skills: Vec<String>,
    /// Appendix A's Markdown.
    pub appendix_a: String,
    /// § 4.2's `CLAUDE.md`.
    pub claude_md: String,
    /// § 6.1's prerequisite table: OS → backticked items.
    pub prerequisites: BTreeMap<String, BTreeSet<String>>,
}

/// The rows of the first table after a header whose leading cells are `first`.
fn rows_after(text: &str, first: &[&str]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut in_table = false;
    for line in text.lines() {
        if !line.trim_start().starts_with('|') {
            if in_table {
                break;
            }
            continue;
        }
        let cells = row_cells(line);
        if !in_table {
            in_table = cells.len() >= first.len() && cells.iter().zip(first).all(|(c, f)| c == f);
            continue;
        }
        if cells
            .iter()
            .all(|c| c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
        {
            continue;
        }
        rows.push(cells);
    }
    rows
}

/// The text from the heading line starting with `heading` up to the next heading of the same level.
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let Some(start) = text.find(&format!("\n{heading}")).map(|i| i + 1) else {
        return "";
    };
    let level = heading.chars().take_while(|c| *c == '#').count();
    let marker = format!("\n{} ", "#".repeat(level));
    let body_start = start + heading.len();
    let end = text[body_start..]
        .find(&marker)
        .map_or(text.len(), |i| body_start + i);
    &text[start..end]
}

/// The backticked spans of `cell`.
fn ticks(cell: &str) -> Vec<String> {
    cell.split('`')
        .skip(1)
        .step_by(2)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The body of the first fence opened with `opener` (```` ````markdown ```` or ```` ```markdown ````).
fn fence_body(text: &str, opener: &str) -> Option<String> {
    let start = text.find(opener)?;
    let after = start + text[start..].find('\n')? + 1;
    let ticks_len = opener.chars().take_while(|c| *c == '`').count();
    let close = format!("\n{}\n", "`".repeat(ticks_len));
    let end = text[after - 1..].find(&close).map(|i| after - 1 + i)?;
    Some(text[after..=end].to_string())
}

/// Reads the facts of the contract.
pub fn spec_facts(spec: &str) -> SpecFacts {
    let mut facts = SpecFacts::default();
    for row in rows_after(section(spec, "## 7."), &["#", "Id"]) {
        let (Some(n), Some(id)) = (row.first(), row.get(1).and_then(|c| ticks(c).into_iter().next())) else {
            continue;
        };
        let Some(number) = n.strip_prefix('Q') else {
            continue;
        };
        if number.chars().all(|c| c.is_ascii_digit()) {
            facts.total += 1;
        }
        facts.questions.push((number.to_string(), id));
    }
    for row in rows_after(section(spec, "### 6.3"), &["Id", "Does"]) {
        if let Some(cell) = row.first() {
            facts.steps.extend(ticks(cell));
        }
    }
    for row in rows_after(section(spec, "### 5.1"), &["Skill"]) {
        if let Some(name) = row.first().and_then(|c| ticks(c).into_iter().next()) {
            facts.skills.push(name);
        }
    }
    // Appendix A's fence holds `## ` headings of its own: take the fence, not the section.
    facts.appendix_a = spec
        .find("\n## Appendix A")
        .and_then(|at| fence_body(&spec[at..], "````markdown"))
        .unwrap_or_default();
    facts.claude_md = fence_body(section(spec, "### 4.2"), "```markdown").unwrap_or_default();
    for row in rows_after(section(spec, "### 6.1"), &["OS"]) {
        if let (Some(os), Some(cell)) = (row.first(), row.get(1)) {
            facts
                .prerequisites
                .insert(os.clone(), ticks(cell).into_iter().collect());
        }
    }
    facts
}

/// A question label found in a document.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Label {
    number: String,
    total: Option<usize>,
    id: String,
    line: usize,
}

fn question_re() -> Regex {
    // `Question 3 of 7 · install_from`, `Question 5b · client`, the template `Question N of 7 · <id>`.
    Regex::new(r"Question\s+([0-9]+[a-z]?|N)(?:\s+of\s+([0-9]+))?\s+·\s+(<id>|[a-z_]+)").expect("valid regex")
}

fn consent_re() -> Regex {
    Regex::new(r"Consent\s+·\s+(<step id>|[a-z_]+)").expect("valid regex")
}

/// Every concrete question label of `text` (templates skipped).
fn labels(text: &str) -> Vec<Label> {
    let re = question_re();
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        for c in re.captures_iter(line) {
            let number = c[1].to_string();
            let id = c[3].to_string();
            if number == "N" || id == "<id>" {
                continue;
            }
            out.push(Label {
                number,
                total: c.get(2).and_then(|m| m.as_str().parse().ok()),
                id,
                line: i + 1,
            });
        }
    }
    out
}

/// Checks the question and consent labels of one document. `complete` requires every § 7 question
/// in order.
fn check_labels(facts: &SpecFacts, file: &str, text: &str, complete: bool, out: &mut Vec<Finding>) {
    let by_number: BTreeMap<&str, &str> = facts
        .questions
        .iter()
        .map(|(n, i)| (n.as_str(), i.as_str()))
        .collect();
    let found = labels(text);
    for l in &found {
        match by_number.get(l.number.as_str()) {
            Some(id) if *id == l.id => {}
            Some(id) => out.push(Finding {
                code: "question_id_mismatch",
                file: file.into(),
                message: format!(
                    "line {}: `Question {} · {}`, but the contract § 7 has Q{} = `{id}`",
                    l.line, l.number, l.id, l.number
                ),
            }),
            None => out.push(Finding {
                code: "question_id_mismatch",
                file: file.into(),
                message: format!(
                    "line {}: `Question {}` is not a question of the contract § 7",
                    l.line, l.number
                ),
            }),
        }
        if let Some(total) = l.total
            && total != facts.total
        {
            out.push(Finding {
                code: "question_total_mismatch",
                file: file.into(),
                message: format!(
                    "line {}: `of {total}`, but the contract § 7 has {} questions",
                    l.line, facts.total
                ),
            });
        }
    }
    if complete {
        let mut order: Vec<&str> = Vec::new();
        for l in &found {
            if !order.contains(&l.id.as_str()) {
                order.push(&l.id);
            }
        }
        for (n, id) in &facts.questions {
            if !order.contains(&id.as_str()) {
                out.push(Finding {
                    code: "question_missing",
                    file: file.into(),
                    message: format!("no label for Q{n} `{id}`"),
                });
            }
        }
        let expected: Vec<&str> = facts
            .questions
            .iter()
            .map(|(_, id)| id.as_str())
            .filter(|id| order.contains(id))
            .collect();
        let seen: Vec<&str> = order.iter().copied().filter(|id| expected.contains(id)).collect();
        if seen != expected {
            out.push(Finding {
                code: "question_order",
                file: file.into(),
                message: format!(
                    "questions first appear as {seen:?}, the contract § 7 order is {expected:?}"
                ),
            });
        }
    }
    let consent = consent_re();
    for (i, line) in text.lines().enumerate() {
        for c in consent.captures_iter(line) {
            let step = &c[1];
            if step != "<step id>" && !facts.steps.contains(step) {
                out.push(Finding {
                    code: "consent_step_unknown",
                    file: file.into(),
                    message: format!(
                        "line {}: `Consent · {step}` names no step of the contract § 6.3",
                        i + 1
                    ),
                });
            }
        }
    }
}

/// The code text of a Markdown document: fenced blocks whole, inline code spans, one string per
/// line or span, with the line number.
pub fn code_segments(text: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut fence = false;
    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
            continue;
        }
        if fence {
            out.push((i + 1, line.to_string()));
            continue;
        }
        for span in line.split('`').skip(1).step_by(2) {
            if !span.trim().is_empty() {
                out.push((i + 1, span.to_string()));
            }
        }
    }
    out
}

/// Every `regia <cmd> ...` invocation in code segments of `text`, returning `(line, words, flags)`
/// where `words` holds up to three leading subcommand words and `flags` holds every `--<name>`
/// long option in that invocation.
fn command_invocations(text: &str) -> Vec<(usize, Vec<String>, Vec<String>)> {
    let re =
        Regex::new(r#"(?:^|[\s/\\("'$=])regia(?:\.exe)?[ \t]+([a-z][a-z0-9-]*)(.*)"#).expect("valid regex");
    let cargo = Regex::new(r"-p[ \t]+regia_cli[ \t]+--[ \t]+([a-z][a-z0-9-]*)(.*)").expect("valid regex");
    let mut out = Vec::new();
    for (line, code) in code_segments(text) {
        for re in [&re, &cargo] {
            for c in re.captures_iter(&code) {
                let first = c[1].to_string();
                let tail = c.get(2).map_or("", |m| m.as_str());
                // Stop before shell comments, command separators, or an end-of-options marker.
                let tail = tail.split('#').next().unwrap_or(tail);
                let tail = tail.split("&&").next().unwrap_or(tail);
                let tail = tail.split("||").next().unwrap_or(tail);
                let tail = tail.split(';').next().unwrap_or(tail);
                let tail = tail.split('|').next().unwrap_or(tail);
                let mut words = vec![first];
                let mut flags = Vec::new();
                let mut taking_subcommands = true;
                for raw_tok in tail.split_whitespace() {
                    if raw_tok == "--" {
                        break;
                    }
                    let tok = raw_tok.trim_matches(|ch: char| {
                        matches!(ch, '[' | ']' | '(' | ')' | ',' | '.' | ';' | '\'' | '"')
                    });
                    if tok.is_empty() {
                        continue;
                    }
                    if let Some(rest) = tok.strip_prefix("--") {
                        taking_subcommands = false;
                        let name = rest.split('=').next().unwrap_or(rest);
                        if !name.is_empty()
                            && name.starts_with(|ch: char| ch.is_ascii_lowercase())
                            && name
                                .chars()
                                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
                        {
                            flags.push(name.to_string());
                        }
                        continue;
                    }
                    if taking_subcommands
                        && words.len() < 3
                        && !raw_tok.starts_with('[')
                        && !raw_tok.starts_with('<')
                        && !raw_tok.starts_with('-')
                        && !raw_tok.starts_with('"')
                        && !raw_tok.starts_with('\'')
                        && tok.starts_with(|ch: char| ch.is_ascii_lowercase())
                        && tok
                            .chars()
                            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
                    {
                        words.push(tok.to_string());
                    } else {
                        taking_subcommands = false;
                    }
                }
                out.push((line, words, flags));
            }
        }
    }
    out
}

/// Every `regia <word> [<word>]` command path named in code segments of `text`, with its line.
/// `cargo run -p regia_cli -- <word>` counts as `regia <word>`.
pub fn command_mentions(text: &str) -> Vec<(usize, Vec<String>)> {
    command_invocations(text)
        .into_iter()
        .map(|(line, mut words, _)| {
            words.truncate(2);
            (line, words)
        })
        .collect()
}

/// The `regia` CLI surface: top-level commands, nested command paths, and per-command long flags,
/// read from source.
#[derive(Debug, Clone, Default)]
pub struct CliSurface {
    /// Top-level subcommands.
    pub commands: BTreeSet<String>,
    /// Nested paths (`agent call`, `mcp token`).
    pub nested: BTreeSet<String>,
    /// Long flags (without `--`) accepted by each command path whose clap definition was parsed.
    pub flags: BTreeMap<String, BTreeSet<String>>,
}

#[derive(Default)]
struct ClapStructInfo {
    module: String,
    flags: BTreeSet<String>,
    flattens: Vec<(Option<String>, String)>,
    subcommand: Option<(Option<String>, String)>,
}

struct ClapVariantInfo {
    name: String,
    flags: BTreeSet<String>,
    flattens: Vec<(Option<String>, String)>,
    payload: Option<(Option<String>, String)>,
    is_subcommand: bool,
}

fn kebab_case_ident(ident: &str) -> String {
    let mut out = String::new();
    for (i, ch) in ident.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

fn type_path_key(ty: &syn::Type) -> Option<(Option<String>, String)> {
    let syn::Type::Path(tp) = ty else {
        return None;
    };
    let segs: Vec<&syn::PathSegment> = tp.path.segments.iter().collect();
    let last = *segs.last()?;
    let name = last.ident.to_string();
    if matches!(name.as_str(), "Option" | "Box")
        && let syn::PathArguments::AngleBracketed(args) = &last.arguments
        && let Some(syn::GenericArgument::Type(inner)) = args.args.first()
    {
        return type_path_key(inner);
    }
    let qualifier = segs
        .len()
        .checked_sub(2)
        .map(|i| segs[i].ident.to_string())
        .filter(|q| !matches!(q.as_str(), "self" | "super" | "crate"));
    Some((qualifier, name))
}

fn extract_arg_flags(
    field: &syn::Field,
    flags: &mut BTreeSet<String>,
    flattens: &mut Vec<(Option<String>, String)>,
) -> bool {
    let mut is_subcommand = false;
    let field_name = field
        .ident
        .as_ref()
        .map(|id| id.to_string().trim_start_matches("r#").replace('_', "-"));
    for attr in &field.attrs {
        if attr.path().is_ident("command") {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("subcommand") {
                    is_subcommand = true;
                } else if meta.path.is_ident("flatten")
                    && let Some(ty_key) = type_path_key(&field.ty)
                {
                    flattens.push(ty_key);
                } else if meta.input.peek(syn::Token![=]) {
                    let _: syn::Expr = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let _content;
                    syn::parenthesized!(_content in meta.input);
                    let _: proc_macro2::TokenStream = _content.parse()?;
                }
                Ok(())
            });
        } else if attr.path().is_ident("arg") {
            let _ = attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("long") {
                    if meta.input.peek(syn::Token![=]) {
                        let lit: syn::LitStr = meta.value()?.parse()?;
                        flags.insert(lit.value());
                    } else if let Some(name) = &field_name {
                        flags.insert(name.clone());
                    }
                } else if meta.path.is_ident("alias") || meta.path.is_ident("visible_alias") {
                    if meta.input.peek(syn::Token![=]) {
                        let lit: syn::LitStr = meta.value()?.parse()?;
                        flags.insert(lit.value());
                    }
                } else if meta.path.is_ident("flatten") {
                    if let Some(ty_key) = type_path_key(&field.ty) {
                        flattens.push(ty_key);
                    }
                } else if meta.input.peek(syn::Token![=]) {
                    let _: syn::Expr = meta.value()?.parse()?;
                } else if meta.input.peek(syn::token::Paren) {
                    let _content;
                    syn::parenthesized!(_content in meta.input);
                    let _: proc_macro2::TokenStream = _content.parse()?;
                }
                Ok(())
            });
        }
    }
    is_subcommand
}

fn module_name_of(path: &Path) -> String {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    if stem == "mod" {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    } else {
        stem.to_string()
    }
}

struct ClapIndex {
    structs_by_mod: BTreeMap<(String, String), ClapStructInfo>,
    structs_by_name: BTreeMap<String, String>,
    enums_by_mod: BTreeMap<(String, String), (String, Vec<ClapVariantInfo>)>,
    enums_by_name: BTreeMap<String, String>,
}

impl ClapIndex {
    fn get_struct(&self, cur_mod: &str, key: &(Option<String>, String)) -> Option<&ClapStructInfo> {
        if let Some(q) = &key.0
            && let Some(s) = self.structs_by_mod.get(&(q.clone(), key.1.clone()))
        {
            return Some(s);
        }
        if let Some(s) = self.structs_by_mod.get(&(cur_mod.to_string(), key.1.clone())) {
            return Some(s);
        }
        let fallback_mod = self.structs_by_name.get(&key.1)?;
        self.structs_by_mod.get(&(fallback_mod.clone(), key.1.clone()))
    }

    fn get_enum(
        &self,
        cur_mod: &str,
        key: &(Option<String>, String),
    ) -> Option<&(String, Vec<ClapVariantInfo>)> {
        if let Some(q) = &key.0
            && let Some(e) = self.enums_by_mod.get(&(q.clone(), key.1.clone()))
        {
            return Some(e);
        }
        if let Some(e) = self.enums_by_mod.get(&(cur_mod.to_string(), key.1.clone())) {
            return Some(e);
        }
        let fallback_mod = self.enums_by_name.get(&key.1)?;
        self.enums_by_mod.get(&(fallback_mod.clone(), key.1.clone()))
    }
}

fn parse_clap_items(sources: &[(String, String)]) -> ClapIndex {
    let mut index = ClapIndex {
        structs_by_mod: BTreeMap::new(),
        structs_by_name: BTreeMap::new(),
        enums_by_mod: BTreeMap::new(),
        enums_by_name: BTreeMap::new(),
    };
    for (module, src) in sources {
        let Ok(file) = syn::parse_file(src) else {
            continue;
        };
        for item in file.items {
            match item {
                syn::Item::Struct(s) => {
                    let mut info = ClapStructInfo {
                        module: module.clone(),
                        ..Default::default()
                    };
                    if let syn::Fields::Named(named) = &s.fields {
                        for field in &named.named {
                            if extract_arg_flags(field, &mut info.flags, &mut info.flattens) {
                                info.subcommand = type_path_key(&field.ty);
                            }
                        }
                    }
                    let name = s.ident.to_string();
                    index
                        .structs_by_name
                        .entry(name.clone())
                        .or_insert_with(|| module.clone());
                    index.structs_by_mod.insert((module.clone(), name), info);
                }
                syn::Item::Enum(e) => {
                    let mut variants = Vec::new();
                    for v in &e.variants {
                        let mut rename: Option<String> = None;
                        let mut is_subcommand = false;
                        for attr in &v.attrs {
                            if attr.path().is_ident("command") {
                                let _ = attr.parse_nested_meta(|meta| {
                                    if meta.path.is_ident("name") && meta.input.peek(syn::Token![=]) {
                                        let lit: syn::LitStr = meta.value()?.parse()?;
                                        rename = Some(lit.value());
                                    } else if meta.path.is_ident("subcommand") {
                                        is_subcommand = true;
                                    } else if meta.input.peek(syn::Token![=]) {
                                        let _: syn::Expr = meta.value()?.parse()?;
                                    } else if meta.input.peek(syn::token::Paren) {
                                        let _content;
                                        syn::parenthesized!(_content in meta.input);
                                        let _: proc_macro2::TokenStream = _content.parse()?;
                                    }
                                    Ok(())
                                });
                            }
                        }
                        let name = rename.unwrap_or_else(|| kebab_case_ident(&v.ident.to_string()));
                        let mut flags = BTreeSet::new();
                        let mut flattens = Vec::new();
                        let mut payload = None;
                        match &v.fields {
                            syn::Fields::Named(named) => {
                                for field in &named.named {
                                    extract_arg_flags(field, &mut flags, &mut flattens);
                                }
                            }
                            syn::Fields::Unnamed(unnamed) if unnamed.unnamed.len() == 1 => {
                                payload = type_path_key(&unnamed.unnamed[0].ty);
                            }
                            _ => {}
                        }
                        variants.push(ClapVariantInfo {
                            name,
                            flags,
                            flattens,
                            payload,
                            is_subcommand,
                        });
                    }
                    let name = e.ident.to_string();
                    index
                        .enums_by_name
                        .entry(name.clone())
                        .or_insert_with(|| module.clone());
                    index
                        .enums_by_mod
                        .insert((module.clone(), name), (module.clone(), variants));
                }
                _ => {}
            }
        }
    }
    index
}

fn collect_struct_flags(
    cur_mod: &str,
    key: &(Option<String>, String),
    index: &ClapIndex,
    visited: &mut BTreeSet<(String, String)>,
    out: &mut BTreeSet<String>,
) -> Option<String> {
    let info = index.get_struct(cur_mod, key)?;
    if !visited.insert((info.module.clone(), key.1.clone())) {
        return Some(info.module.clone());
    }
    out.extend(info.flags.iter().cloned());
    for flat in &info.flattens {
        collect_struct_flags(&info.module, flat, index, visited, out);
    }
    Some(info.module.clone())
}

fn populate_command_flags(
    cur_mod: &str,
    enum_key: &(Option<String>, String),
    prefix: &str,
    inherited: &BTreeSet<String>,
    index: &ClapIndex,
    out: &mut BTreeMap<String, BTreeSet<String>>,
    depth: usize,
) {
    if depth > 6 {
        return;
    }
    let Some((enum_mod, variants)) = index.get_enum(cur_mod, enum_key) else {
        return;
    };
    for v in variants {
        let path = if prefix.is_empty() {
            v.name.clone()
        } else {
            format!("{prefix} {}", v.name)
        };
        let mut flags = inherited.clone();
        flags.extend(v.flags.iter().cloned());
        let mut resolved = !v.flags.is_empty() || !v.flattens.is_empty();
        for flat in &v.flattens {
            resolved |=
                collect_struct_flags(enum_mod, flat, index, &mut BTreeSet::new(), &mut flags).is_some();
        }
        let mut child_enum: Option<(String, (Option<String>, String))> = None;
        if let Some(payload) = &v.payload {
            if v.is_subcommand && index.get_enum(enum_mod, payload).is_some() {
                child_enum = Some((enum_mod.clone(), payload.clone()));
                resolved = true;
            } else if let Some(struct_mod) =
                collect_struct_flags(enum_mod, payload, index, &mut BTreeSet::new(), &mut flags)
            {
                resolved = true;
                if let Some(info) = index.get_struct(enum_mod, payload)
                    && let Some(sub) = &info.subcommand
                {
                    child_enum = Some((struct_mod, sub.clone()));
                }
            }
        }
        if resolved {
            out.insert(path.clone(), flags.clone());
        }
        if let Some((sub_mod, sub_key)) = child_enum {
            populate_command_flags(&sub_mod, &sub_key, &path, &flags, index, out, depth + 1);
        }
    }
}

impl CliSurface {
    /// Reads `crates/regia_cli/src`.
    pub fn read(root: &Path) -> Result<Self> {
        let main_path = root.join("crates/regia_cli/src/main.rs");
        let main = std::fs::read_to_string(&main_path)
            .with_context(|| format!("reading {}", main_path.display()))?;
        let mut sources = cli_sources(root)?;
        sources.push(main.clone());
        let mut named_sources = Vec::new();
        let cli_dir = root.join("crates/regia_cli/src");
        let mut rs_files = Vec::new();
        if cli_dir.is_dir() {
            crate::agent_coverage::walk_rs(&cli_dir, &mut rs_files)?;
            rs_files.sort();
            for path in rs_files {
                let text =
                    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
                named_sources.push((module_name_of(&path), text));
            }
        }
        let index = parse_clap_items(&named_sources);
        let mut flags = BTreeMap::new();
        populate_command_flags(
            "main",
            &(Some("main".to_string()), "CliCommand".to_string()),
            "",
            &BTreeSet::new(),
            &index,
            &mut flags,
            0,
        );
        Ok(Self {
            commands: cli_commands(&main)
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .collect(),
            nested: nested_cli_commands(&main, &sources)
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .collect(),
            flags,
        })
    }

    /// Whether a command path (`setup`, `mcp token`) exists.
    pub fn has(&self, path: &str) -> bool {
        if path.contains(' ') {
            self.nested.contains(path)
        } else {
            self.commands.contains(path)
        }
    }

    fn has_children(&self, top: &str) -> bool {
        let prefix = format!("{top} ");
        self.nested.iter().any(|p| p.starts_with(&prefix))
    }

    /// Accepted long flags for `path`, when its clap definition was parsed.
    pub fn flags_for(&self, path: &str) -> Option<&BTreeSet<String>> {
        self.flags.get(path)
    }
}

/// The registered agent-protocol method surface (runtime schema + crate `MethodSchema` literals).
#[derive(Debug, Clone, Default)]
pub struct AgentSurface {
    /// Every registered `area.name` method.
    pub methods: BTreeSet<String>,
    /// Recognized agent method area prefixes (including `setup`).
    pub areas: BTreeSet<String>,
}

/// File extensions that never denote an agent-protocol method name in standalone `<word>.<ext>` spans.
const NON_METHOD_EXTENSIONS: &[&str] = &[
    "aab", "apk", "css", "example", "exe", "fish", "gz", "html", "jpg", "js", "json", "lock", "log", "md",
    "png", "ron", "rs", "sh", "svg", "tar", "toml", "txt", "wasm", "yaml", "yml", "zip",
];

impl AgentSurface {
    /// Reads runtime schema methods and any non-test `MethodSchema` literals under `crates/`.
    pub fn read(root: &Path) -> Result<Self> {
        let mut methods: BTreeSet<String> = regia_agent::schema::METHODS
            .iter()
            .map(|m| m.name.to_string())
            .collect();
        let crates_dir = root.join("crates");
        if crates_dir.is_dir() {
            for (_, text) in crate::book_coverage::shipped_sources(root, &crates_dir)? {
                methods.extend(crate::book_coverage::method_schema_names(&text));
            }
        }
        let mut areas: BTreeSet<String> = methods
            .iter()
            .filter_map(|m| m.split_once('.').map(|(a, _)| a.to_string()))
            .collect();
        // Keep `setup` recognized as an agent method area even before `setup.status` is registered.
        areas.insert("setup".to_string());
        Ok(Self { methods, areas })
    }

    /// Whether `method` is registered.
    pub fn has(&self, method: &str) -> bool {
        self.methods.contains(method)
    }
}

/// Every agent method named in code segments of `text`, either via `regia agent call <method>` or
/// as a standalone `` `<area>.<name>` `` inline code span.
fn agent_method_mentions(text: &str, areas: &BTreeSet<String>) -> Vec<(usize, String)> {
    let call_re =
        Regex::new(r#"\bagent[ \t]+call[ \t]+([a-z][a-z0-9_]*\.[a-z][a-z0-9_]*)\b"#).expect("valid regex");
    let span_re = Regex::new(r"^([a-z][a-z0-9_]*)\.([a-z][a-z0-9_]*)(?:\s+\{.*\})?$").expect("valid regex");
    let mut out = Vec::new();
    for (line, code) in code_segments(text) {
        let mut matched_call = false;
        for c in call_re.captures_iter(&code) {
            out.push((line, c[1].to_string()));
            matched_call = true;
        }
        if matched_call {
            continue;
        }
        let trimmed = code.trim();
        if let Some(c) = span_re.captures(trimmed) {
            let area = &c[1];
            let name = &c[2];
            if areas.contains(area) && !NON_METHOD_EXTENSIONS.contains(&name) {
                out.push((line, format!("{area}.{name}")));
            }
        }
    }
    out
}

fn check_agent_methods(
    agent: &AgentSurface,
    pending: &BTreeSet<String>,
    file: &str,
    text: &str,
    out: &mut Vec<Finding>,
) {
    for (line, method) in agent_method_mentions(text, &agent.areas) {
        if pending.contains(&method) {
            continue;
        }
        if !agent.has(&method) {
            out.push(Finding {
                code: "agent_method_unknown",
                file: file.into(),
                message: format!(
                    "line {line}: `{method}` is not a registered agent method and not in {PENDING}"
                ),
            });
        }
    }
}

/// Reads a one-entry-per-line list with `#` comments.
fn read_list(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

fn check_commands(
    cli: &CliSurface,
    pending: &BTreeSet<String>,
    file: &str,
    text: &str,
    out: &mut Vec<Finding>,
) {
    for (line, words, flags) in command_invocations(text) {
        let top = &words[0];
        if pending.contains(top) {
            continue;
        }
        let pair = words.get(1).map(|w| format!("{top} {w}"));
        if pair.as_ref().is_some_and(|p| pending.contains(p)) {
            continue;
        }
        if !cli.has(top) {
            out.push(Finding {
                code: "command_unknown",
                file: file.into(),
                message: format!("line {line}: `regia {top}` is not a `regia` command and not in {PENDING}"),
            });
            continue;
        }
        if let Some(pair) = &pair
            && cli.has_children(top)
            && !cli.has(pair)
        {
            out.push(Finding {
                code: "command_unknown",
                file: file.into(),
                message: format!("line {line}: `regia {pair}` is not a `regia` command and not in {PENDING}"),
            });
            continue;
        }
        // Resolve the deepest known command path to validate its long flags.
        let resolved = if words.len() >= 3 {
            let triple = format!("{} {} {}", words[0], words[1], words[2]);
            if cli.has(&triple) {
                triple
            } else if let Some(p) = &pair
                && cli.has(p)
            {
                p.clone()
            } else {
                top.clone()
            }
        } else if let Some(p) = &pair
            && cli.has(p)
        {
            p.clone()
        } else {
            top.clone()
        };
        if pending.contains(&resolved) {
            continue;
        }
        if let Some(allowed) = cli.flags_for(&resolved) {
            for flag in flags {
                if flag == "help" || flag == "version" {
                    continue;
                }
                if !allowed.contains(&flag) {
                    out.push(Finding {
                        code: "flag_unknown",
                        file: file.into(),
                        message: format!(
                            "line {line}: `regia {resolved} --{flag}` is not a declared flag of `regia {resolved}`"
                        ),
                    });
                }
            }
        }
    }
}

/// One distribution entry parsed from `DISTRO_PACKAGES` in `crates/regia_cli/src/commands/setup/steps.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DistroPackagesSpec {
    label: String,
    install: String,
    build: Vec<String>,
    diagnostic: Vec<String>,
}

fn expr_lit_str(expr: &syn::Expr) -> Option<String> {
    if let syn::Expr::Lit(lit) = expr
        && let syn::Lit::Str(s) = &lit.lit
    {
        return Some(s.value());
    }
    None
}

fn expr_str_slice(expr: &syn::Expr) -> Option<Vec<String>> {
    let inner = match expr {
        syn::Expr::Reference(r) => &*r.expr,
        other => other,
    };
    let syn::Expr::Array(arr) = inner else {
        return None;
    };
    let mut out = Vec::new();
    for elem in &arr.elems {
        out.push(expr_lit_str(elem)?);
    }
    Some(out)
}

fn parse_distro_packages(file: &syn::File) -> Vec<DistroPackagesSpec> {
    let mut out = Vec::new();
    for item in &file.items {
        let syn::Item::Const(c) = item else {
            continue;
        };
        if c.ident != "DISTRO_PACKAGES" {
            continue;
        }
        let inner = match &*c.expr {
            syn::Expr::Reference(r) => &*r.expr,
            other => other,
        };
        let syn::Expr::Array(arr) = inner else {
            continue;
        };
        for elem in &arr.elems {
            let syn::Expr::Struct(st) = elem else {
                continue;
            };
            let (mut label, mut install, mut build, mut diagnostic) = (None, None, Vec::new(), Vec::new());
            for fv in &st.fields {
                let syn::Member::Named(id) = &fv.member else {
                    continue;
                };
                match id.to_string().as_str() {
                    "label" => label = expr_lit_str(&fv.expr),
                    "install" => install = expr_lit_str(&fv.expr),
                    "build" => build = expr_str_slice(&fv.expr).unwrap_or_default(),
                    "diagnostic" => diagnostic = expr_str_slice(&fv.expr).unwrap_or_default(),
                    _ => {}
                }
            }
            if let (Some(label), Some(install)) = (label, install) {
                out.push(DistroPackagesSpec {
                    label,
                    install,
                    build,
                    diagnostic,
                });
            }
        }
    }
    out
}

fn fn_string_literals(file: &syn::File, fn_name: &str) -> Option<Vec<String>> {
    let item_fn = file.items.iter().find_map(|item| match item {
        syn::Item::Fn(f) if f.sig.ident == fn_name => Some(f),
        _ => None,
    })?;
    let mut lits = Vec::new();
    fn walk_tokens(stream: proc_macro2::TokenStream, out: &mut Vec<String>) {
        for tt in stream {
            match tt {
                proc_macro2::TokenTree::Group(g) => walk_tokens(g.stream(), out),
                proc_macro2::TokenTree::Literal(lit) => {
                    if let Ok(s) = syn::parse2::<syn::LitStr>(proc_macro2::TokenTree::Literal(lit).into()) {
                        out.push(s.value());
                    }
                }
                _ => {}
            }
        }
    }
    let body = &item_fn.block;
    walk_tokens(quote::quote!(#body), &mut lits);
    Some(lits)
}

/// Checks `crates/regia_cli/src/commands/setup/steps.rs` against `AGENTS.md` and `book/start/install.md`.
fn check_setup_steps_prerequisites(
    steps_src: &str,
    agents: &str,
    install: Option<&str>,
    out: &mut Vec<Finding>,
) {
    let Ok(parsed) = syn::parse_file(steps_src) else {
        out.push(Finding {
            code: "prerequisites_code_mismatch",
            file: SETUP_STEPS.into(),
            message: "failed to parse setup steps source".into(),
        });
        return;
    };
    let distros = parse_distro_packages(&parsed);
    if distros.is_empty() {
        out.push(Finding {
            code: "prerequisites_code_mismatch",
            file: SETUP_STEPS.into(),
            message: "`DISTRO_PACKAGES` has no entries".into(),
        });
        return;
    }
    if let Some(install_md) = install {
        let build_rows: BTreeMap<String, Vec<String>> = rows_after(install_md, &["Distribution", "Command"])
            .into_iter()
            .filter_map(|r| Some((r.first()?.clone(), ticks(r.get(1)?))))
            .collect();
        let diag_rows: BTreeMap<String, Vec<String>> =
            rows_after(install_md, &["Distribution", "Diagnostic tools"])
                .into_iter()
                .filter_map(|r| Some((r.first()?.clone(), ticks(r.get(1)?))))
                .collect();
        for d in &distros {
            let expected_build = format!("{} {}", d.install, d.build.join(" "));
            match build_rows.get(&d.label) {
                Some(cmds) if cmds.iter().any(|c| c == &expected_build) => {}
                other => out.push(Finding {
                    code: "prerequisites_code_mismatch",
                    file: SETUP_STEPS.into(),
                    message: format!(
                        "`DISTRO_PACKAGES` build command for `{}` is `{expected_build}`, but `{BOOK_INSTALL}` has {other:?}",
                        d.label
                    ),
                }),
            }
            if !diag_rows.is_empty() && !d.diagnostic.is_empty() {
                let expected_diag = format!("{} {}", d.install, d.diagnostic.join(" "));
                match diag_rows.get(&d.label) {
                    Some(cmds) if cmds.iter().any(|c| c == &expected_diag) => {}
                    other => out.push(Finding {
                        code: "prerequisites_code_mismatch",
                        file: SETUP_STEPS.into(),
                        message: format!(
                            "`DISTRO_PACKAGES` diagnostic command for `{}` is `{expected_diag}`, but `{BOOK_INSTALL}` has {other:?}",
                            d.label
                        ),
                    }),
                }
            }
        }
    }
    let os_rows = prerequisite_rows(agents);
    if let Some(linux_items) = os_rows.get("Linux") {
        let all_build_pkgs: BTreeSet<&str> = distros
            .iter()
            .flat_map(|d| d.build.iter().map(String::as_str))
            .collect();
        for item in linux_items {
            if item == "git" || item.contains('/') || item.ends_with(".md") {
                continue;
            }
            for pkg in item.split_whitespace() {
                if !all_build_pkgs.contains(pkg) {
                    out.push(Finding {
                        code: "prerequisites_code_mismatch",
                        file: SETUP_STEPS.into(),
                        message: format!(
                            "AGENTS.md Linux prerequisite `{pkg}` is absent from `DISTRO_PACKAGES` in `{SETUP_STEPS}`"
                        ),
                    });
                }
            }
        }
    }
    if os_rows.contains_key("Windows") {
        let win_ok = fn_string_literals(&parsed, "check_windows_build_tools").is_some_and(|lits| {
            lits.iter()
                .any(|s| s.contains("Visual Studio") || s.contains("VCTools"))
        });
        if !win_ok {
            out.push(Finding {
                code: "prerequisites_code_mismatch",
                file: SETUP_STEPS.into(),
                message: "`check_windows_build_tools` does not match the Windows prerequisite (Visual Studio Build Tools / VCTools)".into(),
            });
        }
    }
    if let Some(mac_items) = os_rows.get("macOS") {
        match fn_string_literals(&parsed, "check_xcode_clt") {
            Some(lits) => {
                for item in mac_items {
                    if !lits.iter().any(|s| s.contains(item.as_str())) {
                        out.push(Finding {
                            code: "prerequisites_code_mismatch",
                            file: SETUP_STEPS.into(),
                            message: format!(
                                "`check_xcode_clt` does not mention macOS prerequisite `{item}` from AGENTS.md"
                            ),
                        });
                    }
                }
            }
            None => out.push(Finding {
                code: "prerequisites_code_mismatch",
                file: SETUP_STEPS.into(),
                message: "`check_xcode_clt` is missing from setup steps".into(),
            }),
        }
    }
}

/// Whether `term` occurs in `lower` (already lowercase): whole-word for word-only terms, substring
/// otherwise.
fn has_term(lower: &str, term: &str) -> bool {
    let term = term.to_lowercase();
    let wordy = term.chars().all(|c| c.is_alphanumeric() || c == '_');
    if !wordy {
        return lower.contains(&term);
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    lower.match_indices(&term).any(|(i, m)| {
        let before = lower[..i].chars().next_back();
        let after = lower[i + m.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// The H2 headings of `text` outside fences.
fn h2s(text: &str) -> Vec<String> {
    let mut fence = false;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            continue;
        }
        if !fence && let Some(h) = line.strip_prefix("## ") {
            out.push(h.trim().to_string());
        }
    }
    out
}

/// Splits `---` front matter into `key: value` pairs and the body.
pub fn front_matter(text: &str) -> Option<(BTreeMap<String, String>, String)> {
    let rest = text.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    let mut map = BTreeMap::new();
    for line in rest[..end].lines() {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
        }
    }
    Some((map, rest[end + 5..].to_string()))
}

/// The numbered rules of the `## Rules` section, whitespace-normalized.
fn rules(agents: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in section(agents, "## Rules").lines().skip(1) {
        let t = line.trim();
        let numbered = t
            .split_once(". ")
            .filter(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
        if let Some((_, rest)) = numbered {
            out.push(rest.to_string());
        } else if !t.is_empty()
            && line.starts_with(' ')
            && let Some(last) = out.last_mut()
        {
            last.push(' ');
            last.push_str(t);
        }
    }
    out.into_iter()
        .map(|r| r.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

/// The OS rows of the first `| OS |` table of `text`.
fn prerequisite_rows(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    rows_after(text, &["OS"])
        .into_iter()
        .filter_map(|r| Some((r.first()?.clone(), ticks(r.get(1)?).into_iter().collect())))
        .collect()
}

/// Every relative Markdown link target of `text` outside code.
fn relative_links(text: &str) -> Vec<(usize, String)> {
    let re = Regex::new(r"\]\(([^)\s]+)").expect("valid regex");
    let mut out = Vec::new();
    let mut fence = false;
    for (i, line) in text.lines().enumerate() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
            continue;
        }
        if fence {
            continue;
        }
        let prose: String = line.split('`').step_by(2).collect::<Vec<_>>().join(" ");
        for c in re.captures_iter(&prose) {
            let t = &c[1];
            if t.starts_with('#') || t.contains("://") || t.starts_with("mailto:") || t.starts_with('<') {
                continue;
            }
            out.push((i + 1, t.split('#').next().unwrap_or(t).to_string()));
        }
    }
    out
}

/// `a/b/../c` as `a/c`, without touching the filesystem; `None` when it climbs above the start.
fn normalize(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

/// Every file under `dir`, sorted, relative to `dir`.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
        for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                walk(base, &path, out)?;
            } else {
                out.push(path.strip_prefix(base).unwrap_or(&path).to_path_buf());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if dir.is_dir() {
        walk(dir, dir, &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// Runs every check on the tree at `root`.
pub fn lint(root: &Path) -> Result<Vec<Finding>> {
    let mut out = Vec::new();
    let read = |rel: &str, out: &mut Vec<Finding>| -> Option<String> {
        match std::fs::read_to_string(root.join(rel)) {
            Ok(t) => Some(t),
            Err(_) => {
                out.push(Finding {
                    code: "onboarding_file_missing",
                    file: rel.into(),
                    message: "missing".into(),
                });
                None
            }
        }
    };
    let Some(spec) = read(SPEC, &mut out) else {
        return Ok(out);
    };
    let facts = spec_facts(&spec);
    let overlay = root.join(OVERLAY);
    let cli = CliSurface::read(root)?;
    let agent = AgentSurface::read(root)?;
    let pending: BTreeSet<String> = read_list(&root.join(PENDING))?.into_iter().collect();
    // The list is private: the public export drops it together with its own manifest (whose `--check` already
    // ran the overlay against these terms), so only a tree without both reads it as empty (ADR-11157).
    let forbidden = if !root.join(FORBIDDEN).exists() && !root.join(EXPORT_MANIFEST).exists() {
        Vec::new()
    } else {
        read_list(&root.join(FORBIDDEN))?
    };

    for entry in &pending {
        if cli.has(entry) || (entry.contains('.') && agent.has(entry)) {
            out.push(Finding {
                code: "pending_command_exists",
                file: PENDING.into(),
                message: format!("`{entry}` exists now: remove it from the pending list"),
            });
        }
    }

    // Spec self-consistency: Appendix A uses the labels it defines.
    check_labels(
        &facts,
        &format!("{SPEC} (Appendix A)"),
        &facts.appendix_a,
        true,
        &mut out,
    );
    check_commands(
        &cli,
        &pending,
        &format!("{SPEC} (Appendix A)"),
        &facts.appendix_a,
        &mut out,
    );
    check_agent_methods(
        &agent,
        &pending,
        &format!("{SPEC} (Appendix A)"),
        &facts.appendix_a,
        &mut out,
    );

    let agents_rel = format!("{OVERLAY}/AGENTS.md");
    let agents = read(&agents_rel, &mut out).unwrap_or_default();
    if !agents.is_empty() {
        if agents.lines().next() != Some(AGENTS_MARKER) {
            out.push(Finding {
                code: "agents_md_marker_missing",
                file: agents_rel.clone(),
                message: format!("the first line must be `{AGENTS_MARKER}`"),
            });
        }
        let lines = agents.lines().count();
        if lines > AGENTS_MAX_LINES {
            out.push(Finding {
                code: "agents_md_too_long",
                file: agents_rel.clone(),
                message: format!("{lines} lines, at most {AGENTS_MAX_LINES}"),
            });
        }
        let (want, have) = (h2s(&facts.appendix_a), h2s(&agents));
        if want != have {
            out.push(Finding {
                code: "agents_md_sections",
                file: agents_rel.clone(),
                message: format!("sections {have:?}, the contract's Appendix A has {want:?}"),
            });
        }
        for template in [question_template(facts.total), CONSENT_TEMPLATE.to_string()] {
            if !agents.contains(&template) {
                out.push(Finding {
                    code: "label_template_missing",
                    file: agents_rel.clone(),
                    message: format!("the rules must state the label `{template}`"),
                });
            }
        }
        check_labels(&facts, &agents_rel, &agents, true, &mut out);
        let have = prerequisite_rows(&agents);
        if have != facts.prerequisites {
            out.push(Finding {
                code: "prerequisites_differ",
                file: agents_rel.clone(),
                message: format!(
                    "the `| OS |` table names {have:?}, the contract § 6.1 names {:?}",
                    facts.prerequisites
                ),
            });
        }
        let install_md = read(BOOK_INSTALL, &mut out);
        if let Some(install) = &install_md {
            let distros: Vec<String> = rows_after(install, &["Distribution"])
                .into_iter()
                .filter_map(|r| r.first().cloned())
                .collect();
            let linux = rows_after(&agents, &["OS"])
                .into_iter()
                .find(|r| r.first().map(String::as_str) == Some("Linux"))
                .and_then(|r| r.get(1).cloned())
                .unwrap_or_default();
            for name in ["Debian", "Fedora", "Arch"] {
                if linux.contains(name) && !distros.iter().any(|d| d.contains(name)) {
                    out.push(Finding {
                        code: "install_row_missing",
                        file: BOOK_INSTALL.into(),
                        message: format!(
                            "the user AGENTS.md names {name}, the `| Distribution |` table has no row"
                        ),
                    });
                }
            }
        }
        if (root.join(SETUP_STEPS).is_file() || !pending.contains("setup"))
            && let Some(steps_src) = read(SETUP_STEPS, &mut out)
        {
            check_setup_steps_prerequisites(&steps_src, &agents, install_md.as_deref(), &mut out);
        }
    }

    let claude_rel = format!("{OVERLAY}/CLAUDE.md");
    if let Some(claude) = read(&claude_rel, &mut out)
        && claude.trim_end() != facts.claude_md.trim_end()
    {
        out.push(Finding {
            code: "claude_md_differs",
            file: claude_rel,
            message: "must equal the contract § 4.2 exactly".into(),
        });
    }

    // Skills: sources outside the overlay, so a session on this repository never loads them as its own.
    if overlay.join(".claude").exists() {
        out.push(Finding {
            code: "skill_in_overlay",
            file: format!("{OVERLAY}/.claude"),
            message: format!(
                "a `.claude/` folder in the overlay loads as live skills in sessions on this repository: keep the skills in {SKILLS}/"
            ),
        });
    }
    let skills_dir = root.join(SKILLS);
    let present: BTreeSet<String> = std::fs::read_dir(&skills_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    let agent_rules = rules(&agents);
    for name in &facts.skills {
        if !present.contains(name) {
            out.push(Finding {
                code: "skill_missing",
                file: format!("{SKILLS}/{name}/SKILL.md"),
                message: "the contract § 5.1 lists this skill".into(),
            });
        }
    }
    for folder in &present {
        let rel = format!("{SKILLS}/{folder}/SKILL.md");
        if !facts.skills.contains(folder) {
            out.push(Finding {
                code: "skill_unknown",
                file: rel.clone(),
                message: "not a skill of the contract § 5.1".into(),
            });
        }
        let Some(text) = read(&rel, &mut out) else {
            continue;
        };
        let Some((meta, body)) = front_matter(&text) else {
            out.push(Finding {
                code: "skill_front_matter",
                file: rel,
                message: "no `---` front matter".into(),
            });
            continue;
        };
        if meta.get("name") != Some(folder) {
            out.push(Finding {
                code: "skill_front_matter",
                file: rel.clone(),
                message: format!("`name` is {:?}, the folder is `{folder}`", meta.get("name")),
            });
        }
        if meta.get("description").is_none_or(|d| d.is_empty()) {
            out.push(Finding {
                code: "skill_front_matter",
                file: rel.clone(),
                message: "empty `description`".into(),
            });
        }
        let lines = body.lines().count();
        if lines > SKILL_MAX_LINES {
            out.push(Finding {
                code: "skill_too_long",
                file: rel.clone(),
                message: format!("body has {lines} lines, at most {SKILL_MAX_LINES}"),
            });
        }
        if !body.contains("AGENTS.md") {
            out.push(Finding {
                code: "skill_no_agents_link",
                file: rel.clone(),
                message: "the body must link the AGENTS.md section it implements".into(),
            });
        }
        let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
        for rule in &agent_rules {
            if rule.len() > 40 && flat.contains(rule.as_str()) {
                out.push(Finding {
                    code: "skill_duplicates_rule",
                    file: rel.clone(),
                    message: format!("repeats an AGENTS.md rule (link it instead): {rule}"),
                });
            }
        }
        check_labels(&facts, &rel, &body, folder == SETUP_SKILL, &mut out);
    }

    // The book pages.
    if let Some(page) = read(BOOK_ONBOARDING, &mut out) {
        check_labels(&facts, BOOK_ONBOARDING, &page, true, &mut out);
        check_commands(&cli, &pending, BOOK_ONBOARDING, &page, &mut out);
        check_agent_methods(&agent, &pending, BOOK_ONBOARDING, &page, &mut out);
    }
    if let Some(page) = read(BOOK_ASSISTANT, &mut out) {
        check_labels(&facts, BOOK_ASSISTANT, &page, false, &mut out);
        check_commands(&cli, &pending, BOOK_ASSISTANT, &page, &mut out);
        check_agent_methods(&agent, &pending, BOOK_ASSISTANT, &page, &mut out);
    }
    if root.join(BOOK_SETUP).is_file()
        && let Some(page) = read(BOOK_SETUP, &mut out)
    {
        check_commands(&cli, &pending, BOOK_SETUP, &page, &mut out);
        check_agent_methods(&agent, &pending, BOOK_SETUP, &page, &mut out);
    }

    // The MCP template.
    let mcp_rel = format!("{OVERLAY}/dist/mcp/regia.mcp.json.example");
    if let Some(text) = read(&mcp_rel, &mut out) {
        let ok = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .is_some_and(|v| {
                v["mcpServers"]["regia"]["command"].is_string()
                    && v["mcpServers"]["regia"]["args"]
                        .as_array()
                        .is_some_and(|a| a.first().and_then(|x| x.as_str()) == Some("mcp"))
            });
        if !ok {
            out.push(Finding {
                code: "mcp_template_invalid",
                file: mcp_rel,
                message: "must be JSON with `mcpServers.regia.command` and `args` starting with `mcp` (the contract)".into(),
            });
        }
    }

    // Every overlay and skill text file: commands, links, forbidden terms. A link resolves from where the
    // export puts the file (the overlay at the root, the skills under `.claude/skills/`).
    let sources = [
        (overlay.clone(), OVERLAY, PathBuf::new()),
        (skills_dir.clone(), SKILLS, PathBuf::from(SKILLS_PUBLISHED)),
    ];
    for (dir_abs, prefix, published) in &sources {
        for rel in files_under(dir_abs)? {
            let name = rel.to_string_lossy().replace('\\', "/");
            if prefix == &OVERLAY
                && (name == crate::llms_txt::LLMS_TXT || name == crate::llms_txt::LLMS_FULL_TXT)
            {
                continue;
            }
            let file = format!("{prefix}/{name}");
            let Ok(text) = std::fs::read_to_string(dir_abs.join(&rel)) else {
                continue;
            };
            if name.ends_with(".md") {
                check_commands(&cli, &pending, &file, &text, &mut out);
                check_agent_methods(&agent, &pending, &file, &text, &mut out);
                let dir = published.join(rel.parent().unwrap_or(Path::new("")));
                for (line, target) in relative_links(&text) {
                    // Lexically: `dist/mcp/../../book` must not need `dist/mcp` to exist in the private root.
                    let path = normalize(&dir.join(&target));
                    if !path
                        .as_ref()
                        .is_some_and(|p| overlay.join(p).exists() || root.join(p).exists())
                    {
                        out.push(Finding {
                            code: "link_missing",
                            file: file.clone(),
                            message: format!(
                                "line {line}: `{target}` resolves neither in the overlay nor the repository"
                            ),
                        });
                    }
                }
            }
            let lower = text.to_lowercase();
            for term in &forbidden {
                if has_term(&lower, term) {
                    out.push(Finding {
                        code: "forbidden_term",
                        file: file.clone(),
                        message: format!("contains a term from {FORBIDDEN} (`{term}`)"),
                    });
                }
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Runs `cargo xtask onboarding-lint`.
pub fn run(root: &Path) -> Result<ExitCode> {
    let findings = lint(root)?;
    if findings.is_empty() {
        println!("onboarding-lint: ok");
        return Ok(ExitCode::SUCCESS);
    }
    for f in &findings {
        eprintln!("onboarding-lint: {f}");
    }
    eprintln!("onboarding-lint: {} finding(s)", findings.len());
    Ok(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A spec with the sections the lint reads.
    const SPEC_TEXT: &str = "# 125\n\n### 4.2 `CLAUDE.md`\n\n```markdown\n@AGENTS.md\n\nUse the skills.\n```\n\n\
        ### 5.1 Skills\n\n| Skill | Description (trigger) | Body |\n|---|---|---|\n| `regia-setup` | Set up. | x |\n\
        | `regia-troubleshoot` | Fix. | y |\n\n### 6.1 Bootstrap\n\n| OS | Prerequisites |\n|---|---|\n\
        | Linux | `build-essential` (Debian), `base-devel` (Arch) |\n| macOS | `xcode-select --install` |\n\n\
        ### 6.3 `regia setup`\n\n| Id | Does | Consent class |\n|---|---|---|\n| `licence` | a | b |\n\
        | `rust_toolchain` | a | b |\n| `android_sdk`, `jdk` | a | b |\n\n## 7. The question script\n\n\
        | # | Id | Ask |\n|---|---|---|\n| — | `intro` | x |\n| Q1 | `machine` | x |\n| Q2 | `licence` | x |\n\
        | Q2b | `client` | x |\n| Q3 | `mode` | x |\n\n## Appendix A. Draft\n\n````markdown\n\
        <!-- regia:user-agents-md -->\n# Regia\n\nIntro.\n\n## Rules\n\n1. Label `(Question N of 3 · <id>)`.\n\n\
        ## Setting up\n\n(Question 1 of 3 · machine) (Question 2 of 3 · licence) (Question 2b · client)\n\
        (Question 3 of 3 · mode)\n````\n\n## Appendix B\n";

    const AGENTS: &str = "<!-- regia:user-agents-md -->\n# Regia\n\nRegia is an engine.\n\n## Rules\n\n\
        1. Ask the setup questions one at a time, labeled `(Question N of 3 · <id>)`, and consents\n   \
        `(Consent · <step id>)`.\n2. Never accept the license for the user; the user runs `regia licence accept`.\n\n\
        ## Setting up\n\n| OS | Prerequisites |\n|---|---|\n| Linux | `build-essential` (Debian), `base-devel` (Arch) |\n\
        | macOS | `xcode-select --install` |\n\n(Question 1 of 3 · machine) `regia doctor --json`\n\
        (Question 2 of 3 · licence) (Consent · rust_toolchain)\n(Question 2b · client)\n(Question 3 of 3 · mode) \
        `regia mcp token` and `cargo run -p regia_cli -- setup --plan`.\n";

    const SKILL_SETUP: &str = "---\nname: regia-setup\ndescription: Set up Regia.\n---\n\n\
        Follow AGENTS.md § Setting up. (Question 1 of 3 · machine) (Question 2 of 3 · licence)\n\
        (Question 2b · client) (Question 3 of 3 · mode) `regia setup run`\n";

    const SKILL_FIX: &str = "---\nname: regia-troubleshoot\ndescription: Fix a failed install.\n---\n\n\
        See AGENTS.md. Run `regia doctor --json` and `regia agent call agent.hello`.\n";

    const ONBOARDING: &str = "# Onboarding\n\n(Question 1 of 3 · machine) (Question 2 of 3 · licence) \
        (Question 2b · client) (Question 3 of 3 · mode)\n\n```console\n$ regia setup status --json\n```\n";

    const MAIN_RS: &str = "enum AgentCommand { Call(CallArgs) }\nenum CliCommand {\n    #[command(subcommand)]\n    \
        Agent(AgentCommand),\n    Doctor(DoctorArgs),\n    Mcp(McpArgs),\n    New(NewArgs),\n}\n\
        fn attach(c: Command) { c.find_subcommand_mut(\"mcp\"); Command::new(\"token\"); }\n";

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        std::fs::write(p, text).expect("write");
    }

    /// A tree that passes every check.
    fn fixture() -> PathBuf {
        let root = regia_test_utils::unique_temp_dir("onboarding_lint");
        write(&root, SPEC, SPEC_TEXT);
        write(&root, "crates/regia_cli/src/main.rs", MAIN_RS);
        write(
            &root,
            PENDING,
            "# commands the docs name before they land\nsetup\nlicence\n",
        );
        write(&root, FORBIDDEN, "# private\nfarm\nlane\nhost-a\n10.1.2.\n");
        write(&root, &format!("{OVERLAY}/AGENTS.md"), AGENTS);
        write(
            &root,
            &format!("{OVERLAY}/CLAUDE.md"),
            "@AGENTS.md\n\nUse the skills.\n",
        );
        write(
            &root,
            &format!("{OVERLAY}/README.md"),
            "# Regia\n\nRead [AGENTS](AGENTS.md) and [install](book/start/install.md).\n",
        );
        write(&root, &format!("{SKILLS}/regia-setup/SKILL.md"), SKILL_SETUP);
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), SKILL_FIX);
        write(
            &root,
            &format!("{OVERLAY}/dist/mcp/regia.mcp.json.example"),
            "{\"mcpServers\": {\"regia\": {\"command\": \"/abs/regia\", \"args\": [\"mcp\", \"--project\", \"/abs/p\"]}}}\n",
        );
        write(&root, BOOK_ONBOARDING, ONBOARDING);
        write(
            &root,
            BOOK_ASSISTANT,
            "# Assistant setup\n\nSay `regia new \"My Game\"`.\n",
        );
        write(
            &root,
            BOOK_INSTALL,
            "# Install\n\n| Distribution | Command |\n|---|---|\n| Debian, Ubuntu | x |\n| Arch | y |\n",
        );
        root
    }

    fn codes(root: &Path) -> Vec<&'static str> {
        lint(root).expect("lint").into_iter().map(|f| f.code).collect()
    }

    #[test]
    fn the_spec_facts_are_read() {
        let f = spec_facts(SPEC_TEXT);
        assert_eq!(
            f.questions,
            [
                ("1", "machine"),
                ("2", "licence"),
                ("2b", "client"),
                ("3", "mode")
            ]
            .map(|(a, b)| (a.to_string(), b.to_string()))
        );
        assert_eq!(f.total, 3);
        assert_eq!(
            f.steps.iter().map(String::as_str).collect::<Vec<_>>(),
            ["android_sdk", "jdk", "licence", "rust_toolchain"]
        );
        assert_eq!(f.skills, ["regia-setup", "regia-troubleshoot"]);
        assert_eq!(f.claude_md, "@AGENTS.md\n\nUse the skills.\n");
        assert!(f.appendix_a.starts_with("<!-- regia:user-agents-md -->\n"));
        assert_eq!(f.prerequisites.len(), 2);
    }

    #[test]
    fn a_consistent_tree_passes() {
        let root = fixture();
        let findings = lint(&root).expect("lint");
        assert!(findings.is_empty(), "{findings:#?}");
    }

    /// The public export has no forbidden-terms list and no export manifest: the lint still runs. A tree that has
    /// the manifest (the private repository) must have the list.
    #[test]
    fn only_a_public_export_lints_without_the_forbidden_list() {
        let root = fixture();
        std::fs::remove_file(root.join(FORBIDDEN)).expect("remove the list");
        let findings = lint(&root).expect("a public export lints");
        assert!(findings.is_empty(), "{findings:#?}");
        write(&root, EXPORT_MANIFEST, "# private manifest\n");
        let err = lint(&root).expect_err("the private repository needs the list");
        assert!(format!("{err:#}").contains("forbidden-terms.txt"), "{err:#}");
    }

    #[test]
    fn a_planted_question_id_mismatch_fails() {
        let root = fixture();
        let rel = format!("{OVERLAY}/AGENTS.md");
        write(
            &root,
            &rel,
            &AGENTS.replace("(Question 2 of 3 · licence)", "(Question 2 of 3 · install_from)"),
        );
        let c = codes(&root);
        assert!(c.contains(&"question_id_mismatch"), "{c:?}");
        assert!(c.contains(&"question_missing"), "{c:?}");
        // A wrong total, and an out-of-order book page.
        let root = fixture();
        write(
            &root,
            BOOK_ONBOARDING,
            &ONBOARDING.replace("2 of 3 · licence", "2 of 7 · licence"),
        );
        assert_eq!(codes(&root), ["question_total_mismatch"]);
        let root = fixture();
        write(
            &root,
            BOOK_ONBOARDING,
            "(Question 2 of 3 · licence) (Question 1 of 3 · machine) (Question 2b · client) (Question 3 of 3 · mode)\n",
        );
        assert_eq!(codes(&root), ["question_order"]);
    }

    #[test]
    fn a_planted_unknown_subcommand_fails() {
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/README.md"),
            "# Regia\n\nRun `regia frobnicate --all`.\n",
        );
        assert_eq!(codes(&root), ["command_unknown"]);
        // A nested path under a command with children is checked too; prose is not code.
        let root = fixture();
        write(
            &root,
            BOOK_ASSISTANT,
            "# A\n\nThe regia frobnicate tool.\n\n```\nregia agent poke x\n```\n",
        );
        let f = lint(&root).expect("lint");
        assert_eq!(f.len(), 1, "{f:#?}");
        assert!(f[0].message.contains("`regia agent poke`"), "{f:#?}");
    }

    #[test]
    fn a_pending_command_that_exists_fails() {
        let root = fixture();
        write(&root, PENDING, "setup\nlicence\ndoctor\nmcp token\n");
        let f = lint(&root).expect("lint");
        let c: Vec<_> = f.iter().map(|f| f.code).collect();
        assert_eq!(c, ["pending_command_exists", "pending_command_exists"], "{f:#?}");
    }

    #[test]
    fn a_201_line_agents_md_fails() {
        let root = fixture();
        let long = format!(
            "{AGENTS}{}",
            "\n".repeat(AGENTS_MAX_LINES + 1 - AGENTS.lines().count())
        );
        assert_eq!(long.lines().count(), AGENTS_MAX_LINES + 1);
        write(&root, &format!("{OVERLAY}/AGENTS.md"), &long);
        assert_eq!(codes(&root), ["agents_md_too_long"]);
        let ok = format!(
            "{AGENTS}{}",
            "\n".repeat(AGENTS_MAX_LINES - AGENTS.lines().count())
        );
        write(&root, &format!("{OVERLAY}/AGENTS.md"), &ok);
        assert!(codes(&root).is_empty());
    }

    #[test]
    fn a_skill_name_differing_from_its_folder_fails() {
        let root = fixture();
        write(
            &root,
            &format!("{SKILLS}/regia-troubleshoot/SKILL.md"),
            &SKILL_FIX.replace("name: regia-troubleshoot", "name: regia-fix"),
        );
        assert_eq!(codes(&root), ["skill_front_matter"]);
        // An over-long body, a missing description and a copied rule fail too.
        let root = fixture();
        let body = format!("{SKILL_FIX}{}", "line\n".repeat(SKILL_MAX_LINES));
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), &body);
        assert_eq!(codes(&root), ["skill_too_long"]);
        let root = fixture();
        let copied = format!(
            "{}\nNever accept the license for the user; the user runs `regia licence accept`.\n",
            SKILL_FIX.replace("description: Fix a failed install.", "description:")
        );
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), &copied);
        assert_eq!(codes(&root), ["skill_duplicates_rule", "skill_front_matter"]);
    }

    #[test]
    fn a_planted_forbidden_term_fails() {
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/README.md"),
            "# Regia\n\nBuilt on our Farm at 10.1.2.3.\n",
        );
        let f = lint(&root).expect("lint");
        assert_eq!(f.len(), 2, "{f:#?}");
        assert!(f.iter().all(|f| f.code == "forbidden_term"));
        // Whole words only for word terms: `planet`, `farmhouse` and `lanes` are fine.
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/README.md"),
            "# Regia\n\nA planet near a farmhouse with lanes.\n",
        );
        assert!(codes(&root).is_empty());
    }

    #[test]
    fn shape_checks_catch_marker_sections_claude_md_links_and_mcp() {
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/AGENTS.md"),
            &AGENTS.replacen("<!-- regia:user-agents-md -->\n", "", 1),
        );
        assert_eq!(codes(&root), ["agents_md_marker_missing"]);
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/AGENTS.md"),
            &AGENTS.replace("## Setting up", "## Setup"),
        );
        assert_eq!(codes(&root), ["agents_md_sections"]);
        let root = fixture();
        write(&root, &format!("{OVERLAY}/CLAUDE.md"), "@AGENTS.md\n");
        assert_eq!(codes(&root), ["claude_md_differs"]);
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/README.md"),
            "# Regia\n\n[gone](book/nowhere.md)\n",
        );
        assert_eq!(codes(&root), ["link_missing"]);
        // A nested overlay file links up into the root book: resolved lexically.
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/dist/mcp/README.md"),
            "# MCP\n\n[install](../../book/start/install.md)\n",
        );
        assert!(codes(&root).is_empty());
        write(
            &root,
            &format!("{OVERLAY}/dist/mcp/README.md"),
            "# MCP\n\n[out](../../../../x.md)\n",
        );
        assert_eq!(codes(&root), ["link_missing"]);
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/dist/mcp/regia.mcp.json.example"),
            "{\"mcpServers\": {}}\n",
        );
        assert_eq!(codes(&root), ["mcp_template_invalid"]);
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/AGENTS.md"),
            &AGENTS.replace("(Consent · rust_toolchain)", "(Consent · rust)"),
        );
        assert_eq!(codes(&root), ["consent_step_unknown"]);
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/AGENTS.md"),
            &AGENTS.replace("`base-devel` (Arch)", "`base-devel` `git` (Arch)"),
        );
        assert_eq!(codes(&root), ["prerequisites_differ"]);
        let root = fixture();
        write(
            &root,
            BOOK_INSTALL,
            "# Install\n\n| Distribution | Command |\n|---|---|\n| Arch | y |\n",
        );
        assert_eq!(codes(&root), ["install_row_missing"]);
        let root = fixture();
        std::fs::create_dir_all(root.join(format!("{SKILLS}/regia-extra"))).expect("mkdir");
        write(
            &root,
            &format!("{SKILLS}/regia-extra/SKILL.md"),
            "---\nname: regia-extra\ndescription: x\n---\nAGENTS.md\n",
        );
        assert_eq!(codes(&root), ["skill_unknown"]);
    }

    #[test]
    fn a_claude_folder_in_the_overlay_fails() {
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/.claude/skills/regia-setup/SKILL.md"),
            SKILL_SETUP,
        );
        assert_eq!(codes(&root), ["skill_in_overlay"]);
    }

    #[test]
    fn a_skill_link_resolves_from_its_published_folder() {
        // Published at `.claude/skills/regia-troubleshoot/`: three levels up is the snapshot root.
        let root = fixture();
        let linked = format!("{SKILL_FIX}\n[install](../../../book/start/install.md)\n");
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), &linked);
        assert!(codes(&root).is_empty(), "{:?}", codes(&root));
        // Resolved from the source folder instead, it would climb out of the repository.
        let wrong = format!("{SKILL_FIX}\n[install](../../book/start/install.md)\n");
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), &wrong);
        assert_eq!(codes(&root), ["link_missing"]);
        // Skills are scanned for forbidden terms and commands like overlay files.
        let root = fixture();
        let bad = format!("{SKILL_FIX}\nAsk the farm; run `regia frobnicate`.\n");
        write(&root, &format!("{SKILLS}/regia-troubleshoot/SKILL.md"), &bad);
        assert_eq!(codes(&root), ["command_unknown", "forbidden_term"]);
    }

    #[test]
    fn the_label_template_follows_the_question_count() {
        assert_eq!(question_template(6), "(Question N of 6 · <id>)");
        let root = fixture();
        write(
            &root,
            &format!("{OVERLAY}/AGENTS.md"),
            &AGENTS.replace("(Question N of 3 · <id>)", "(Question N of 7 · <id>)"),
        );
        assert_eq!(codes(&root), ["label_template_missing"]);
    }

    #[test]
    fn command_mentions_read_code_only() {
        let text = "Prose regia frobnicate.\n`regia doctor --json` and `<engine>/bin/regia setup run`.\n\
                    ```sh\nregia mcp token --project .\ncargo run --release -p regia_cli -- setup --plan\n```\n\
                    `regia-setup` and `regia_cli` and the `regia` server.\n";
        let m: Vec<(usize, Vec<String>)> = command_mentions(text);
        let words: Vec<String> = m.iter().map(|(_, w)| w.join(" ")).collect();
        assert_eq!(words, ["doctor", "setup run", "mcp token", "setup"]);
    }

    const STEPS_RS_FIXTURE: &str = r#"
pub const DISTRO_PACKAGES: &[DistroPackages] = &[
    DistroPackages {
        family: "debian",
        label: "Debian, Ubuntu",
        install: "sudo apt install",
        build: &[
            "build-essential",
            "pkg-config",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
    DistroPackages {
        family: "arch",
        label: "Arch",
        install: "sudo pacman -S --needed",
        build: &[
            "base-devel",
            "pkgconf",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
];

fn check_windows_build_tools() {
    let _ = "Visual Studio Build Tools with the C++ workload";
    let _ = "Microsoft.VisualStudio.Workload.VCTools";
}

fn check_xcode_clt() {
    let _ = "xcode-select --install";
}
"#;

    const INSTALL_MATCHING_STEPS: &str = "\
# Install

| Distribution | Command |
|---|---|
| Debian, Ubuntu | `sudo apt install build-essential pkg-config` |
| Arch | `sudo pacman -S --needed base-devel pkgconf` |

| Distribution | Diagnostic tools |
|---|---|
| Debian, Ubuntu | `sudo apt install vulkan-tools spirv-tools` |
| Arch | `sudo pacman -S --needed vulkan-tools spirv-tools` |
";

    #[test]
    fn prerequisites_lint_catches_setup_step_code_drift() {
        let root = fixture();
        write(&root, BOOK_INSTALL, INSTALL_MATCHING_STEPS);
        write(
            &root,
            "crates/regia_cli/src/commands/setup/steps.rs",
            STEPS_RS_FIXTURE,
        );
        assert!(codes(&root).is_empty(), "{:?}", lint(&root));

        // Mutating a build package in steps.rs without updating install.md must fail.
        write(
            &root,
            "crates/regia_cli/src/commands/setup/steps.rs",
            &STEPS_RS_FIXTURE.replace("\"pkg-config\"", "\"pkgconf-other\""),
        );
        assert!(
            codes(&root).contains(&"prerequisites_code_mismatch"),
            "{:?}",
            lint(&root)
        );

        // Mutating the macOS xcode-select command in steps.rs must fail.
        write(
            &root,
            "crates/regia_cli/src/commands/setup/steps.rs",
            &STEPS_RS_FIXTURE.replace("xcode-select --install", "brew install llvm"),
        );
        assert!(
            codes(&root).contains(&"prerequisites_code_mismatch"),
            "{:?}",
            lint(&root)
        );
    }

    #[test]
    fn flag_lint_catches_unknown_flags_including_doctor_redact_and_new_list_templates() {
        let root = fixture();
        write(
            &root,
            "crates/regia_cli/src/commands/doctor.rs",
            "#[derive(clap::Args)]\npub struct DoctorArgs {\n    #[arg(long)]\n    pub json: bool,\n    #[arg(long)]\n    pub redact: bool,\n}\n",
        );
        write(
            &root,
            "crates/regia_cli/src/commands/new_project.rs",
            "#[derive(clap::Args)]\npub struct NewArgs {\n    #[arg(long)]\n    pub list_templates: bool,\n    #[arg(long)]\n    pub json: bool,\n}\n",
        );
        write(
            &root,
            BOOK_ASSISTANT,
            "# Assistant\n\nRun `regia doctor --json --redact` and `regia new --list-templates --json`.\n",
        );
        assert!(codes(&root).is_empty(), "{:?}", lint(&root));

        // Planting an unknown flag must fail with `flag_unknown`.
        write(
            &root,
            BOOK_ASSISTANT,
            "# Assistant\n\nRun `regia doctor --json --not-a-flag`.\n",
        );
        assert!(codes(&root).contains(&"flag_unknown"), "{:?}", lint(&root));

        // Removing `--redact` from DoctorArgs while docs mention it must fail.
        write(
            &root,
            "crates/regia_cli/src/commands/doctor.rs",
            "#[derive(clap::Args)]\npub struct DoctorArgs {\n    #[arg(long)]\n    pub json: bool,\n}\n",
        );
        write(
            &root,
            BOOK_ASSISTANT,
            "# Assistant\n\nRun `regia doctor --json --redact`.\n",
        );
        assert!(codes(&root).contains(&"flag_unknown"), "{:?}", lint(&root));
    }

    #[test]
    fn agent_method_lint_catches_unknown_methods_including_setup_status() {
        let root = fixture();
        // `setup.status` is not registered in the fixture: mentioning it must fail.
        write(
            &root,
            BOOK_ASSISTANT,
            "# Assistant\n\nCall `setup.status` to inspect onboarding state.\n",
        );
        assert!(
            codes(&root).contains(&"agent_method_unknown"),
            "{:?}",
            lint(&root)
        );

        // Registering `setup.status` as a MethodSchema makes the mention valid.
        write(
            &root,
            "crates/regia_editor/src/setup_status.rs",
            "const S: MethodSchema = MethodSchema { name: \"setup.status\", tool: \"setup_status\" };\n",
        );
        assert!(codes(&root).is_empty(), "{:?}", lint(&root));
    }

    #[test]
    fn real_repository_tree_passes_onboarding_lint() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let cli = CliSurface::read(&root).expect("cli surface");
        assert!(
            cli.flags_for("doctor").is_some_and(|f| f.contains("redact")),
            "doctor --redact must be parsed from DoctorArgs: {:?}",
            cli.flags_for("doctor")
        );
        assert!(
            cli.flags_for("new").is_some_and(|f| f.contains("list-templates")),
            "new --list-templates must be parsed from NewArgs: {:?}",
            cli.flags_for("new")
        );
        let findings = lint(&root).expect("lint real repo");
        assert!(
            findings.is_empty(),
            "real repo onboarding-lint findings: {findings:#?}"
        );
    }
}
