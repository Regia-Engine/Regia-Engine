// SPDX-License-Identifier: MPL-2.0
//! Workspace lint: every pretty RON writer goes through `regia_core::ron_pretty()`.
//!
//! `ron::ser::PrettyConfig::default()` writes `\r\n` on Windows, which breaks content hashes,
//! diffs and golden comparisons across hosts. A direct `PrettyConfig::default`/`::new` outside
//! `crates/regia_core/src/ron_fmt.rs` fails this test, so new code cannot regress. So does a
//! `PrettyConfig` from `Default::default()` that does not pin `new_line` on the same or the next line,
//! and a bare `Default::default()` passed straight into a pretty writer, where the type is inferred
//! and the word `PrettyConfig` never appears.

use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &["PrettyConfig::default", "PrettyConfig::new"];
/// Calls that take a `PrettyConfig` (or `Option<PrettyConfig>`) argument: the free functions in
/// `ron::ser`, the `ron::Options` methods and the `ron::Serializer` constructors.
const PRETTY_CALLS: &[&str] = &[
    "to_string_pretty(",
    "to_writer_pretty(",
    "to_io_writer_pretty(",
    "Serializer::new(",
    "Serializer::with_options(",
];
/// Crates whose pretty writers share a name with ron's but take no `PrettyConfig`.
const OTHER_SERIALIZERS: &[&str] = &["toml::", "serde_json::"];
/// How many lines a pretty-writer call may span (rustfmt puts each argument on its own line).
const CALL_SPAN: usize = 16;
const ROOTS: &[&str] = &["crates", "samples", "xtask", "tools", "fuzz"];

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name == "target" || name == "vendor" || name.starts_with('.') {
                continue;
            }
            collect(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Zero-based indexes of the lines of `text` that build a `PrettyConfig` the lint refuses: a direct
/// `PrettyConfig::default`/`::new`, or a `PrettyConfig` from `Default::default()` (the type on the
/// binding, or `<PrettyConfig as Default>::default`) whose line and next line never call `new_line`.
/// The lockstep crates use the second form with `new_line` because they cannot depend on
/// `regia_core`.
fn offending_lines(text: &str) -> Vec<usize> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if FORBIDDEN.iter().any(|p| line.contains(p)) {
            out.push(i);
            continue;
        }
        let via_default = line.contains("PrettyConfig")
            && (line.contains("Default::default()") || line.contains("as Default>::default"));
        if via_default {
            let pinned =
                line.contains("new_line(") || lines.get(i + 1).is_some_and(|next| next.contains("new_line("));
            if !pinned {
                out.push(i);
            }
        }
    }
    out.extend(inferred_default_lines(&lines));
    out.sort_unstable();
    out.dedup();
    out
}

/// True when `text` holds `Default::default()` as a whole path, not as the tail of a longer type
/// name such as `MaterialDefault::default()`.
fn has_bare_default(text: &str) -> bool {
    const NEEDLE: &str = "Default::default()";
    text.match_indices(NEEDLE).any(|(at, _)| {
        !text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
    })
}

/// Zero-based indexes of the lines that hold a bare `Default::default()` inside the argument list of
/// a pretty-writer call (`PRETTY_CALLS`). Inside such a call that expression can only be the config,
/// with its type inferred, so it is ron's platform default (`\r\n` on Windows). The argument list is
/// followed by counting parentheses from the call's `(` across at most `CALL_SPAN` lines.
fn inferred_default_lines(lines: &[&str]) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        for call in PRETTY_CALLS {
            for (at, _) in line.match_indices(call) {
                let before = &line[..at];
                if OTHER_SERIALIZERS.iter().any(|p| before.ends_with(p)) {
                    continue;
                }
                let mut depth = 0_i32;
                let mut start = at + call.len() - 1;
                for (j, text) in lines.iter().enumerate().skip(i).take(CALL_SPAN) {
                    let segment = &text[start..];
                    let mut end = segment.len();
                    for (k, c) in segment.char_indices() {
                        match c {
                            '(' => depth += 1,
                            ')' => depth -= 1,
                            _ => {}
                        }
                        if depth == 0 {
                            end = k + 1;
                            break;
                        }
                    }
                    if has_bare_default(&segment[..end]) {
                        out.push(j);
                    }
                    if depth == 0 {
                        break;
                    }
                    start = 0;
                }
            }
        }
    }
    out
}

#[test]
fn no_direct_pretty_config_construction_outside_the_helper() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ron_fmt.rs");
    let this = Path::new(file!()).file_name().map(|n| n.to_os_string());
    let mut files = Vec::new();
    for r in ROOTS {
        collect(&root.join(r), &mut files);
    }
    let mut offenders = Vec::new();
    for file in files {
        if file.canonicalize().ok() == helper.canonicalize().ok()
            // Sets the line ending itself: `regia_style` depends on no other workspace crate (ADR-16640).
            || file.ends_with("regia_style/src/design_tokens.rs")
            || file.file_name().map(|n| n.to_os_string()) == this
        {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for i in offending_lines(&text) {
            let line = text.lines().nth(i).unwrap_or_default();
            offenders.push(format!("{}:{}: {}", file.display(), i + 1, line.trim()));
        }
    }
    assert!(
        offenders.is_empty(),
        "use regia_core::ron_pretty() instead of a direct PrettyConfig (it writes \\r\\n on Windows):\n{}",
        offenders.join("\n")
    );
}

/// CRLF (ADR-10062): the lint also sees a config
/// built through `Default::default()` with the type written on the binding (the form the lockstep
/// crates use because they cannot depend on `regia_core`), unless the same or the next line pins
/// `new_line`. Proven on planted text, because the CRLF itself only shows on a Windows host.
#[test]
fn the_lint_sees_a_default_typed_config_without_new_line() {
    let planted = "let pretty: ron::ser::PrettyConfig = Default::default();\n\
                   ron::ser::to_string_pretty(&value, pretty).unwrap_or_default()\n";
    assert_eq!(offending_lines(planted), vec![0], "{planted}");
    let pinned_next = "let pretty: ron::ser::PrettyConfig = Default::default();\n\
                       ron::ser::to_string_pretty(&value, pretty.new_line(\"\\n\")).unwrap_or_default()\n";
    assert!(offending_lines(pinned_next).is_empty(), "{pinned_next}");
    let pinned_same = "let config: PrettyConfig = Default::default(); config.new_line(\"\\n\")\n";
    assert!(offending_lines(pinned_same).is_empty(), "{pinned_same}");
    let qualified = "let p = <ron::ser::PrettyConfig as Default>::default();\n\
                     ron::ser::to_string_pretty(&value, p)\n";
    assert_eq!(offending_lines(qualified), vec![0], "{qualified}");
    let direct = "let p = PrettyConfig::default();\n";
    assert_eq!(offending_lines(direct), vec![0], "{direct}");
}

/// The lint also sees a bare `Default::default()` handed straight to a pretty writer: the type is
/// inferred, so the word `PrettyConfig` is nowhere on the line, yet the config is ron's platform
/// default. Single-line and rustfmt's one-argument-per-line forms, the `ron::Options` method and the
/// `ron::Serializer` constructor are all caught; other values and other crates' writers are not.
#[test]
fn the_lint_sees_an_inferred_default_config_in_a_writer_call() {
    let one_line = "let text = ron::ser::to_string_pretty(&value, Default::default())?;\n";
    assert_eq!(offending_lines(one_line), vec![0], "{one_line}");
    let split = "let text = ron::ser::to_string_pretty(\n    self,\n    Default::default(),\n)?;\n";
    assert_eq!(offending_lines(split), vec![2], "{split}");
    let options = "options.to_writer_pretty(&mut out, &value, std::default::Default::default())?;\n";
    assert_eq!(offending_lines(options), vec![0], "{options}");
    let serializer = "let mut s = ron::Serializer::new(&mut out, Some(Default::default()))?;\n";
    assert_eq!(offending_lines(serializer), vec![0], "{serializer}");

    let helper = "ron::ser::to_string_pretty(&Settings::default(), regia_core::ron_pretty())?;\n";
    assert!(offending_lines(helper).is_empty(), "{helper}");
    let longer_name = "ron::ser::to_string_pretty(&MaterialDefault::default(), regia_core::ron_pretty())?;\n";
    assert!(offending_lines(longer_name).is_empty(), "{longer_name}");
    let after_call = "let text = ron::ser::to_string_pretty(&value, regia_core::ron_pretty())?;\n\
                      let other: Settings = Default::default();\n";
    assert!(offending_lines(after_call).is_empty(), "{after_call}");
    let json = "serde_json::to_string_pretty(&Default::default())?;\n";
    assert!(offending_lines(json).is_empty(), "{json}");
}
