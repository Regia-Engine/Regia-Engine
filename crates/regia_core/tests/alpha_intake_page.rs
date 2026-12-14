// SPDX-License-Identifier: MPL-2.0
//! The alpha issue-intake pages (`book/user-guide/alpha-issue-intake.md` and
//! `book/agents/alpha-issue-intake.md`, ADR-12414) tell a tester where to send a report and what to put
//! in it, and carry no secret.
//!
//! "Where" is the issue tracker of the release host recorded in `docs/07-licensing.md` and a private
//! route for security problems and files that cannot be public. "What" is a fixed list of commands,
//! files and report fields; every `regia` subcommand the pages name must be documented in
//! `book/reference/cli.md` and every agent method in `book/COVERAGE.md`, so the pages cannot point a
//! tester at a command that does not exist.
//!
//! "No secret" runs the engine's own report scrubbers (`regia_core::privacy::redact_secrets` and
//! `redact_emails`, which a crash report passes through before it leaves a machine) over each page and
//! adds the credential shapes those scrubbers do not look for (hosting tokens, cloud keys, a URL with a
//! user and password, a personal home directory, a long opaque run of mixed characters). The checker
//! is itself tested on planted samples, so a checker that finds nothing cannot pass silently.

use std::path::{Path, PathBuf};

use regia_core::privacy::{redact_emails, redact_secrets};

/// The tester page and the agent page, relative to the repository root.
const PAGES: [&str; 2] = [
    "book/user-guide/alpha-issue-intake.md",
    "book/agents/alpha-issue-intake.md",
];

/// The release host's repository: the issue tracker lives under it.
const RELEASE_HOST: &str = "https://github.com/Regia-Engine/Regia-Engine";

/// What the tester page must ask for: the commands that identify the engine and the machine, the
/// files the engine writes for a bug, and the fields of a reproducible report.
const TESTER_PAGE_MUST_NAME: [&str; 14] = [
    "regia --version",
    "regia engine info --json",
    "regia doctor --json --redact",
    "feedback-",
    "-crash.zip",
    "crash-",
    "build_info.json",
    "Steps to reproduce",
    "Expected",
    "Actual",
    "smallest project",
    "Platform",
    "Severity",
    "Do not send",
];

/// The agent methods the agent page uses to collect a report.
const AGENT_METHODS: [&str; 4] = [
    "feedback.capture",
    "feedback.list",
    "diagnostics.crash_reports",
    "platform.paths",
];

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

/// The page text with fenced code blocks kept: commands in fences are what a tester copies.
fn page(rel: &str) -> String {
    read(&repo_root(), rel)
}

#[test]
fn pages_exist_and_are_in_the_summary() {
    let root = repo_root();
    let summary = read(&root, "book/SUMMARY.md");
    for rel in PAGES {
        assert!(root.join(rel).is_file(), "{rel} is missing");
        let link = rel.trim_start_matches("book/");
        assert!(
            summary.contains(&format!("]({link})")),
            "book/SUMMARY.md does not link {link}"
        );
    }
}

#[test]
fn tester_page_says_where_to_send() {
    let root = repo_root();
    let licensing = read(&root, "docs/07-licensing.md");
    assert!(
        licensing.contains(RELEASE_HOST),
        "docs/07-licensing.md no longer records {RELEASE_HOST} as the release host: move the intake page to the new host"
    );
    let text = page(PAGES[0]);
    let issues = format!("{RELEASE_HOST}/issues");
    assert!(
        text.contains(&issues),
        "the page does not send reports to {issues}"
    );
    let private = format!("{RELEASE_HOST}/security/advisories/new");
    assert!(
        text.contains(&private),
        "the page has no private route ({private}) for security problems and private files"
    );
    for heading in ["## Where to send", "## What to send", "## Do not send"] {
        assert!(
            text.lines().any(|l| l.trim_end() == heading),
            "the page has no `{heading}` section"
        );
    }
}

#[test]
fn tester_page_says_what_to_send() {
    let text = page(PAGES[0]);
    let missing: Vec<_> = TESTER_PAGE_MUST_NAME
        .iter()
        .filter(|item| !text.contains(*item))
        .collect();
    assert!(missing.is_empty(), "the tester page does not name {missing:?}");
}

#[test]
fn agent_page_names_documented_methods() {
    let root = repo_root();
    let coverage = read(&root, "book/COVERAGE.md");
    let text = page(PAGES[1]);
    for method in AGENT_METHODS {
        assert!(
            text.contains(&format!("`{method}`")),
            "the agent page does not name `{method}`"
        );
        assert!(
            coverage.contains(&format!("| `{method}` |")),
            "`{method}` is not an agent method in book/COVERAGE.md"
        );
    }
    let tester = PAGES[0].trim_start_matches("book/");
    assert!(
        text.contains(&format!("../{tester}")),
        "the agent page does not link the tester page"
    );
}

/// The subcommand after each `regia ` on the page: the first word, when it is a lowercase name.
fn subcommands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (at, _) in text.match_indices("regia ") {
        // `regia_core`, `the regia engine`: only the command word counts, after a code span or a
        // line start inside a fence.
        let before = text[..at].chars().next_back();
        if !matches!(before, None | Some('`' | '\n' | ' ' | '$')) {
            continue;
        }
        let word: String = text[at + 6..]
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || *c == '-')
            .collect();
        if !word.is_empty() && !word.starts_with('-') && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

#[test]
fn every_regia_command_on_the_pages_is_documented() {
    let root = repo_root();
    let cli = read(&root, "book/reference/cli.md");
    for rel in PAGES {
        let text = page(rel);
        let commands = subcommands(&text);
        assert!(!commands.is_empty(), "{rel} names no `regia` command");
        for word in commands {
            // A word of running prose ("Regia Engine" is capitalized, so only lowercase prose is
            // seen here) is not a command; a command is written in a code span or a fence.
            let as_code = text.contains(&format!("`regia {word}"))
                || text.contains(&format!("\nregia {word}"))
                || text.contains(&format!("$ regia {word}"));
            if !as_code {
                continue;
            }
            assert!(
                cli.contains(&format!("`regia {word}")),
                "{rel} names `regia {word}`, which book/reference/cli.md does not document"
            );
        }
    }
}

#[test]
fn relative_links_on_the_pages_resolve() {
    let root = repo_root();
    for rel in PAGES {
        let text = page(rel);
        let dir = root.join(rel);
        let dir = dir.parent().expect("a page has a folder");
        for (at, _) in text.match_indices("](") {
            let rest = &text[at + 2..];
            let Some(end) = rest.find(')') else { continue };
            let target = &rest[..end];
            if target.contains("://") || target.starts_with('#') {
                continue;
            }
            let file = target.split('#').next().unwrap_or(target);
            assert!(
                dir.join(file).is_file(),
                "{rel} links {target}, which does not exist"
            );
        }
    }
}

/// Every reason `text` may hold a secret, empty when it is clean.
fn secret_findings(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    if redact_secrets(text) != text {
        found.push("a key=value or key: value secret, a private key block or an authorization credential (redact_secrets)".to_owned());
    }
    if redact_emails(text) != text {
        found.push("an email address (redact_emails)".to_owned());
    }
    if text.contains('@') {
        found.push("an `@`: an address or a handle that would notify a real account".to_owned());
    }
    for word in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '<' | '>' | ',' | ';')
    }) {
        let word = word.trim_end_matches(['.', ':']);
        for prefix in [
            "ghp_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "github_pat_",
            "glpat-",
            "xoxb-",
            "xoxp-",
            "xoxa-",
            "AKIA",
            "ASIA",
            "AIza",
            "sk-",
            "eyJ",
        ] {
            if word.starts_with(prefix) && word.len() >= prefix.len() + 16 {
                found.push(format!("a credential-shaped word starting `{prefix}`"));
            }
        }
        if let Some((_, after)) = word.split_once("://")
            && let Some((userinfo, _)) = after.split_once('@')
            && userinfo.contains(':')
        {
            found.push("a URL with a user and password".to_owned());
        }
        if is_opaque(word) {
            found.push(format!("a long opaque run ({} characters)", word.len()));
        }
    }
    for base in ["/home/", "/Users/", "\\Users\\", "/Users\\", "\\Users/"] {
        for (at, _) in text.match_indices(base) {
            let name: String = text[at + base.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect();
            // `<you>` and `~` are placeholders; any other name is somebody's account.
            if !name.is_empty() {
                found.push(format!("a personal home directory ({base}{name})"));
            }
        }
    }
    for entity in [" LLC", " Inc.", " Ltd", " GmbH", " S.A.", " B.V."] {
        if text.contains(entity) {
            found.push(format!("a company name (`{}`)", entity.trim()));
        }
    }
    found
}

/// A run of 32 or more key-alphabet characters with upper case, lower case and digits: the shape of
/// an API key or a password, not of prose, a path or a lowercase hash.
fn is_opaque(word: &str) -> bool {
    word.len() >= 32
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'))
        && word.bytes().any(|b| b.is_ascii_uppercase())
        && word.bytes().any(|b| b.is_ascii_lowercase())
        && word.bytes().any(|b| b.is_ascii_digit())
}

#[test]
fn pages_carry_no_secret() {
    for rel in PAGES {
        let text = page(rel);
        let found = secret_findings(&text);
        assert!(found.is_empty(), "{rel} carries {found:?}");
    }
}

#[test]
fn secret_checker_catches_planted_samples() {
    // Built at run time so this file holds no credential-shaped literal of its own.
    let filler = "Ab1".repeat(12);
    let samples = [
        format!("token: {filler}"),
        format!("password={filler}"),
        "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----".to_owned(),
        format!("mail ann{}example.org", '@'),
        format!("{}{}", "ghp_", "a".repeat(36)),
        format!("{}{}", "github_pat_", "b".repeat(40)),
        format!("{}{}", "AKIA", "Q".repeat(16)),
        format!("https://ann:{}{}host.example/x", "pw", '@'),
        "see /home/ann/.config".to_owned(),
        "see C:\\Users\\ann\\AppData".to_owned(),
        format!("key {filler}"),
        "Example Holdings LLC".to_owned(),
    ];
    for sample in &samples {
        assert!(
            !secret_findings(sample).is_empty(),
            "the checker misses a planted secret: {sample:?}"
        );
    }
    let clean = "Send `regia doctor --json --redact` to https://github.com/Regia-Engine/Regia-Engine/issues; \
                 logs are in `~/.local/share/RegiaEngine/<game>/logs` or `/home/<you>/...`.";
    assert!(
        secret_findings(clean).is_empty(),
        "the checker flags clean text: {:?}",
        secret_findings(clean)
    );
}
