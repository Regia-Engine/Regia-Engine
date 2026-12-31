// SPDX-License-Identifier: MPL-2.0
//! Engine code runs on hosts without bash and without the GNU tools.
//!
//! A stock FreeBSD install has `/bin/sh`, the BSD `sed`, `grep`, `find` and `tar`, and no bash, so a
//! child process the engine, the CLI, `xtask` or a shipped script starts must be a POSIX `sh` program
//! that uses the flags both tool families have. This test reads the Rust sources and the shell scripts
//! of the tree and fails on:
//!
//! - `bash`: a string literal that names the bash program or a bash command line;
//! - `bash-syntax`: bash-only syntax in the program text given to `Command::new("sh")`;
//! - `gnu-flag`: a flag only the GNU tool has, or has in another meaning;
//! - `bash-script`: a shipped script whose first line asks for bash: a `.sh` file, or a file without an
//!   extension that starts with `#!` (`.cargo/remap-rustc`, which cargo runs for every compile).
//!
//! `docs/ci/shell-portability.toml` lists the justified uses; a row that matches nothing fails, so the
//! list only shrinks or is argued for. The scan is textual: a tool name and its flags are read together
//! only inside one string, or inside one `Command::new("tool")` statement.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::Regex;

const ALLOW_LIST: &str = "docs/ci/shell-portability.toml";
/// This file holds the patterns as fixtures.
const SELF: &str = "xtask/tests/shell_portability.rs";
/// The trees with Rust sources that run on a user's or a developer's machine.
const RUST_ROOTS: [&str; 5] = ["crates", "samples", "templates", "tools", "xtask"];
/// The trees with scripts for users and developers. `tools/` holds the build machines' own operator scripts.
const SCRIPT_ROOTS: [&str; 6] = [".cargo", "crates", "samples", "scripts", "templates", "xtask"];

/// One string literal of a Rust file, unescaped, with the line it starts on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Literal {
    line: usize,
    text: String,
}

/// A source file reduced to its code characters and string literals: comments are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Code(char),
    Literal(Literal),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Hit {
    path: String,
    line: usize,
    rule: &'static str,
    text: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowList {
    allow: Vec<Allow>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Allow {
    /// A file, or a directory when it ends with `/`.
    path: String,
    rule: String,
    /// Text the hit must contain; empty for any.
    #[serde(default)]
    contains: String,
    why: String,
}

impl Allow {
    fn covers(&self, hit: &Hit) -> bool {
        let path = if self.path.ends_with('/') {
            hit.path.starts_with(&self.path)
        } else {
            hit.path == self.path
        };
        path && self.rule == hit.rule && hit.text.contains(&self.contains)
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

/// The end of the raw string that opens at `at` (`r"`, `r#"`, ...), as `(text start, text end, after)`.
fn raw_string(chars: &[char], at: usize) -> Option<(usize, usize, usize)> {
    let mut open = at + 1;
    while chars.get(open) == Some(&'#') {
        open += 1;
    }
    let hashes = open - at - 1;
    if chars.get(at) != Some(&'r') || chars.get(open) != Some(&'"') {
        return None;
    }
    let mut end = open + 1;
    while end < chars.len() {
        let closes = chars[end] == '"'
            && chars.len() >= end + 1 + hashes
            && chars[end + 1..end + 1 + hashes].iter().all(|&c| c == '#');
        if closes {
            return Some((open + 1, end, end + 1 + hashes));
        }
        end += 1;
    }
    None
}

/// The text of the quoted string that opens at `at`, unescaped, and the index after it.
fn quoted_string(chars: &[char], at: usize) -> (String, usize) {
    let mut text = String::new();
    let mut i = at + 1;
    while i < chars.len() && chars[i] != '"' {
        if chars[i] != '\\' {
            text.push(chars[i]);
            i += 1;
            continue;
        }
        match chars.get(i + 1) {
            Some('n') => text.push('\n'),
            Some('t') => text.push('\t'),
            // A line continuation drops the newline and the next line's indent.
            Some('\n') => {
                i += 2;
                while chars.get(i).is_some_and(|c| c.is_whitespace()) {
                    i += 1;
                }
                continue;
            }
            Some(&c) => text.push(c),
            None => {}
        }
        i += 2;
    }
    (text, i + 1)
}

fn lex(source: &str) -> Vec<Token> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let (mut i, mut line) = (0, 1);
    while i < chars.len() {
        let start = i;
        let ident_before = i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');
        match (chars[i], chars.get(i + 1)) {
            ('/', Some('/')) => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            ('/', Some('*')) => {
                let mut depth = 0;
                while i < chars.len() {
                    match (chars[i], chars.get(i + 1)) {
                        ('/', Some('*')) => {
                            depth += 1;
                            i += 2;
                        }
                        ('*', Some('/')) => {
                            depth -= 1;
                            i += 2;
                        }
                        _ => i += 1,
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            // `b` and `c` prefixes stay code characters; only a raw prefix changes the reading.
            ('r', Some('"' | '#'))
                if (!ident_before || matches!(chars[i - 1], 'b' | 'c'))
                    && raw_string(&chars, i).is_some() =>
            {
                if let Some((from, to, after)) = raw_string(&chars, i) {
                    tokens.push(Token::Literal(Literal {
                        line,
                        text: chars[from..to].iter().collect(),
                    }));
                    i = after;
                }
            }
            ('"', _) => {
                let (text, after) = quoted_string(&chars, i);
                tokens.push(Token::Literal(Literal { line, text }));
                i = after;
            }
            // A character literal (`'"'`, `'\''`), not a lifetime.
            ('\'', Some('\\')) => {
                i += 3;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            }
            ('\'', Some(_)) if chars.get(i + 2) == Some(&'\'') => i += 3,
            (c, _) => {
                if !c.is_whitespace() {
                    tokens.push(Token::Code(c));
                }
                i += 1;
            }
        }
        i = i.min(chars.len());
        line += chars[start..i].iter().filter(|&&c| c == '\n').count();
    }
    tokens
}

/// The literals of each `Command::new("tool")...;` statement, the tool first.
fn command_lines(tokens: &[Token]) -> Vec<Vec<Literal>> {
    let opener: Vec<Token> = "Command::new(".chars().map(Token::Code).collect();
    let mut commands = Vec::new();
    for at in 0..tokens.len() {
        if !tokens[at..].starts_with(&opener) {
            continue;
        }
        let rest = &tokens[at + opener.len()..];
        if !matches!(rest.first(), Some(Token::Literal(_))) {
            continue;
        }
        commands.push(
            rest.iter()
                .take_while(|token| **token != Token::Code(';'))
                .filter_map(|token| match token {
                    Token::Literal(literal) => Some(literal.clone()),
                    Token::Code(_) => None,
                })
                .collect(),
        );
    }
    commands
}

struct Rules {
    bash: Regex,
    bash_syntax: Regex,
    gnu_flag: Regex,
}

impl Rules {
    fn new() -> Self {
        let flags = [
            // `sed -i` takes a mandatory suffix argument on BSD; `sed -i.bak` is read alike by both.
            r"\bsed\s+(?:-\S+\s+)*(?:-[a-zA-Z]*i(?:\s|$)|--in-place)",
            r"\bgrep\s+(?:-\S+\s+)*(?:-[a-zA-Z]*P|--perl-regexp)",
            r"\breadlink\s+(?:-\S+\s+)*-[a-zA-Z]*f",
            r"\bstat\s+(?:-\S+\s+)*(?:-[a-zA-Z]*c\b|--format|--printf)",
            r"\bdate\s+(?:[-+]\S+\s+)*(?:-d\b|--date)",
            r"--reflink",
            r"\bfind\s[^|;]*-printf\b",
            r"\bxargs\s+(?:-\S+\s+)*(?:-r\b|--no-run-if-empty)",
            r"\btar\s[^|;]*--(?:sort|owner|group|mtime|transform|wildcards)\b",
            r"\bbase64\s+(?:-\S+\s+)*(?:-w|--wrap)",
        ];
        let regex = |pattern: &str| Regex::new(pattern).unwrap_or_else(|e| panic!("{pattern}: {e}"));
        Self {
            bash: regex(
                r"^(?:/\S*/)?bash$|^#!\s*/\S*(?:/|\s)bash\b|(?:^|[\s;&|(/])bash\s+(?:-\S+\s+)*-[a-z]*c\b",
            ),
            bash_syntax: regex(
                r"\[\[\s|\s=~\s|<\(|<<<|&>|\$\{\w+\[|\bPIPESTATUS\b|(?:^|[\s;])(?:function\s+\w|source\s|declare\s|shopt\s)|\$'",
            ),
            gnu_flag: regex(&flags.join("|")),
        }
    }

    fn rust(&self, path: &str, source: &str) -> Vec<Hit> {
        let tokens = lex(source);
        let mut hits = BTreeSet::new();
        let mut add = |line, rule, text: &str| {
            hits.insert(Hit {
                path: path.to_owned(),
                line,
                rule,
                text: text.to_owned(),
            });
        };
        for token in &tokens {
            let Token::Literal(literal) = token else { continue };
            if self.bash.is_match(&literal.text) {
                add(literal.line, "bash", &literal.text);
            }
            if self.gnu_flag.is_match(&literal.text) {
                add(literal.line, "gnu-flag", &literal.text);
            }
        }
        for command in command_lines(&tokens) {
            let texts: Vec<&str> = command.iter().map(|literal| literal.text.as_str()).collect();
            let joined = texts.join(" ");
            let line = command[0].line;
            if self.gnu_flag.is_match(&joined) {
                add(line, "gnu-flag", &joined);
            }
            if matches!(texts[0], "sh" | "/bin/sh") && self.bash_syntax.is_match(&joined) {
                add(line, "bash-syntax", &joined);
            }
        }
        hits.into_iter().collect()
    }

    /// A bash script is one hit: its body is bash by choice. The lines of any other are read one by one.
    fn script(&self, path: &str, source: &str) -> Vec<Hit> {
        let hit = |line, rule, text: &str| Hit {
            path: path.to_owned(),
            line,
            rule,
            text: text.trim().to_owned(),
        };
        let first = source.lines().next().unwrap_or_default();
        if first.starts_with("#!") && first.contains("bash") {
            return vec![hit(1, "bash-script", first)];
        }
        let mut hits = Vec::new();
        for (index, line) in source.lines().enumerate() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            if self.bash_syntax.is_match(line) {
                hits.push(hit(index + 1, "bash-syntax", line));
            }
            if self.gnu_flag.is_match(line) {
                hits.push(hit(index + 1, "gnu-flag", line));
            }
        }
        hits
    }
}

/// True for a file without an extension whose first two bytes are `#!`.
fn is_bare_script(path: &Path) -> bool {
    let mut start = [0; 2];
    path.extension().is_none()
        && std::fs::File::open(path)
            .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut start))
            .is_ok_and(|()| start == *b"#!")
}

/// The files under `dir` with extension `ext`, sorted; build output, vendored code and links stay out.
/// `sh` also takes the scripts that have no extension.
fn files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let Ok(kind) = entry.file_type() else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        if kind.is_dir() {
            if !name.starts_with('.') && !matches!(&*name, "target" | "vendor" | "node_modules") {
                files(&path, ext, out);
            }
        } else if kind.is_file()
            && (path.extension().is_some_and(|e| e == ext) || (ext == "sh" && is_bare_script(&path)))
        {
            out.push(path);
        }
    }
}

fn scan(root: &Path) -> Vec<Hit> {
    let rules = Rules::new();
    let mut hits = Vec::new();
    for (roots, ext) in [(&RUST_ROOTS[..], "rs"), (&SCRIPT_ROOTS[..], "sh")] {
        let mut paths = Vec::new();
        for dir in roots {
            files(&root.join(dir), ext, &mut paths);
        }
        assert!(!paths.is_empty(), "no .{ext} file found under {}", root.display());
        assert!(
            ext != "sh" || paths.contains(&root.join(".cargo/remap-rustc")),
            "the compiler wrapper must be read: without bash, no crate builds through a bash wrapper"
        );
        for path in paths {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let rel = rel.to_string_lossy().replace('\\', "/");
            if rel == SELF {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
            hits.extend(if ext == "rs" {
                rules.rust(&rel, &source)
            } else {
                rules.script(&rel, &source)
            });
        }
    }
    hits
}

#[test]
fn engine_code_needs_no_bash_and_no_gnu_flags() {
    let root = root();
    let text = std::fs::read_to_string(root.join(ALLOW_LIST)).expect("the allow-list");
    let list: AllowList = toml::from_str(&text).expect("a valid allow-list");
    let hits = scan(&root);
    let mut problems = Vec::new();
    for hit in &hits {
        if !list.allow.iter().any(|row| row.covers(hit)) {
            problems.push(format!("{}:{}: {}: {:?}", hit.path, hit.line, hit.rule, hit.text));
        }
    }
    for row in &list.allow {
        if row.why.trim().is_empty() {
            problems.push(format!(
                "{ALLOW_LIST}: {} ({}) gives no reason",
                row.path, row.rule
            ));
        }
        // A source export leaves some trees out; their rows have nothing to match there.
        if root.join(&row.path).exists() && !hits.iter().any(|hit| row.covers(hit)) {
            problems.push(format!(
                "{ALLOW_LIST}: {} ({}, {:?}) matches nothing: remove the row",
                row.path, row.rule, row.contains
            ));
        }
    }
    assert!(
        problems.is_empty(),
        "write POSIX sh and flags the BSD tools have too, or add a row with a reason to {ALLOW_LIST}:\n{}",
        problems.join("\n")
    );
}

/// The `(rule, line)` pairs of a Rust fixture.
fn rust_hits(source: &str) -> Vec<(&'static str, usize)> {
    Rules::new()
        .rust("x.rs", source)
        .into_iter()
        .map(|hit| (hit.rule, hit.line))
        .collect()
}

#[test]
fn a_bash_program_is_found_and_prose_about_bash_is_not() {
    assert_eq!(
        rust_hits("fn f() {\n    Command::new(\"bash\");\n}"),
        [("bash", 2)]
    );
    assert_eq!(
        rust_hits(r##"let s = "#!/usr/bin/env bash\necho";"##),
        [("bash", 1)]
    );
    assert_eq!(
        rust_hits(r#"let s = "env -i bash --norc -c true";"#),
        [("bash", 1)]
    );
    assert_eq!(rust_hits(r#"let s = r"/usr/local/bin/bash";"#), [("bash", 1)]);
    assert!(rust_hits("// Command::new(\"bash\")\n/* \"bash\" */").is_empty());
    assert!(rust_hits(r#"let s = "bash completion goes to stdout";"#).is_empty());
    assert!(rust_hits(r#"let s = "shells/regia.bash";"#).is_empty());
}

#[test]
fn gnu_flags_are_found_in_one_string_and_across_the_arguments_of_a_command() {
    for text in [
        "sed -i s/a/b/ f",
        "sed -n -i s/a/b/ f",
        "grep -oP x f",
        "readlink -f f",
        "stat -c %s f",
        "date -u -d yesterday",
        "cp --reflink=auto a b",
        "find . -type f -printf %p",
        "ls | xargs -r rm",
        "tar -c --sort=name d",
        "base64 -w0 f",
    ] {
        assert_eq!(
            rust_hits(&format!("let s = {text:?};")),
            [("gnu-flag", 1)],
            "{text}"
        );
    }
    for text in [
        "sed -i.bak s/a/b/ f",
        "grep -Eq x f",
        "readlink f",
        "date -u +%s",
        "find . -print",
        "update -d",
        "ls | xargs rm",
        "tar -czf a.tgz -C d .",
    ] {
        assert!(rust_hits(&format!("let s = {text:?};")).is_empty(), "{text}");
    }
    let split = "Command::new(\"stat\")\n    .arg(\"-c\")\n    .arg(\"%s\");";
    assert_eq!(rust_hits(split), [("gnu-flag", 1)]);
    let two = "Command::new(\"stat\").arg(\"f\"); Command::new(\"cc\").arg(\"-c\");";
    assert!(rust_hits(two).is_empty());
}

#[test]
fn bash_syntax_in_an_sh_program_is_found() {
    for program in [
        "[[ -f x ]] && y",
        "diff <(a) <(b)",
        "a &> log",
        "source env",
        "cat <<< x",
    ] {
        let source = format!("Command::new(\"sh\").args([\"-c\", {program:?}]);");
        assert_eq!(rust_hits(&source), [("bash-syntax", 1)], "{program}");
    }
    let posix = "[ -f x ] && y 2>&1 | z; case $a in [[:space:]]) ;; esac";
    assert!(rust_hits(&format!("Command::new(\"sh\").args([\"-c\", {posix:?}]);")).is_empty());
}

#[test]
fn the_lexer_keeps_quotes_lifetimes_and_lines_apart() {
    let source = "fn f<'a>(x: &'a str) { let q = '\"'; let e = '\\''; }\nlet s = r#\"a \"b\" c\"#;\nlet t = \"one \\\n    two\";\nlet u = \"three\";";
    let literals: Vec<(usize, String)> = lex(source)
        .into_iter()
        .filter_map(|token| match token {
            Token::Literal(literal) => Some((literal.line, literal.text)),
            Token::Code(_) => None,
        })
        .collect();
    let expected = [(2, "a \"b\" c"), (3, "one two"), (5, "three")];
    assert_eq!(literals, expected.map(|(line, text)| (line, text.to_owned())));
}

#[test]
fn a_script_is_judged_by_its_first_line_and_then_line_by_line() {
    let rules = Rules::new();
    let found = |source: &str| -> Vec<(&'static str, usize)> {
        rules
            .script("x.sh", source)
            .into_iter()
            .map(|hit| (hit.rule, hit.line))
            .collect()
    };
    assert_eq!(found("#!/usr/bin/env bash\n[[ a ]]\n"), [("bash-script", 1)]);
    assert_eq!(
        found("#!/bin/sh\n# sed -i x\nsed -i x f\n[[ a ]]\n"),
        [("gnu-flag", 3), ("bash-syntax", 4)]
    );
    assert!(found("#!/bin/sh\nset -eu\nsed -e s/a/b/ f > g\n").is_empty());
}
