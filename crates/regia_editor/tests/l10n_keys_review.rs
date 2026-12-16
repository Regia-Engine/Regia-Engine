// SPDX-License-Identifier: MPL-2.0
//! Editor l10n key checks (spec 126, ADR-10186): display text passed to
//! `action_button_text` (spec § 13.1), parenthetical and split plurals in the a-m catalog
//! (spec § 11), and `EditorL10n::unresolved` keeping a key after a catalog defines it
//! (spec § 7.3, § 12.3).

use std::path::PathBuf;

use regia_editor::agent_parity::{self, SourceFile};

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn src_dir() -> PathBuf {
    crate_dir().join("src")
}

/// Top-level module of a path relative to `src` (`anim/graph.rs` → `anim`).
fn module_of(file: &str) -> &str {
    let first = file.split(['/', '\\']).next().unwrap_or(file);
    first.strip_suffix(".rs").unwrap_or(first)
}

/// Modules of the `a`-`m` keying range (spec § 15.2), except the five keyed by name with the rest.
fn lane_8046(file: &str) -> bool {
    let module = module_of(file);
    const SKIP: &[&str] = &["about", "command", "command_palette", "import_dialog", "menus"];
    if SKIP.contains(&module) {
        return false;
    }
    matches!(module.chars().next(), Some(c) if ('a'..='m').contains(&c))
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Top-level argument spans of the call whose `(` is at `open`, in the original source.
/// String literals are skipped, so a comma inside one is not an argument break.
fn arg_spans(text: &str, open: usize) -> Option<Vec<(usize, usize)>> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut spans = Vec::new();
    let mut start = open + 1;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    spans.push((start, i));
                    return Some(spans);
                }
            }
            b',' if depth == 1 => {
                spans.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The value of one Rust string literal body (escapes decoded enough to see real letters).
fn rust_string_value(body: &str) -> String {
    let mut out = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('0') => out.push('\0'),
            Some('u') => {
                if chars.next() != Some('{') {
                    continue;
                }
                let mut hex = String::new();
                for h in chars.by_ref() {
                    if h == '}' {
                        break;
                    }
                    hex.push(h);
                }
                if let Ok(v) = u32::from_str_radix(hex.trim_start_matches("0x"), 16)
                    && let Some(ch) = char::from_u32(v)
                {
                    out.push(ch);
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn string_literals(arg: &str) -> Vec<String> {
    let bytes = arg.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut body = String::new();
        while j < bytes.len() {
            if bytes[j] == b'\\' && j + 1 < bytes.len() {
                body.push(bytes[j] as char);
                body.push(bytes[j + 1] as char);
                j += 2;
                continue;
            }
            if bytes[j] == b'"' {
                break;
            }
            body.push(arg[j..].chars().next().unwrap_or(' '));
            j += arg[j..].chars().next().map_or(1, char::len_utf8);
        }
        out.push(rust_string_value(&body));
        i = j + 1;
    }
    out
}

/// A letter outside `{…}` placeables: glyph-only and placeholder-only text is not a sentence.
fn has_letter(literal: &str) -> bool {
    let mut depth = 0usize;
    for c in literal.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            c if depth == 0 && c.is_alphabetic() => return true,
            _ => {}
        }
    }
    false
}

fn line_of(text: &str, at: usize) -> usize {
    text[..at].bytes().filter(|b| *b == b'\n').count() + 1
}

fn calls_of<'a>(source: &'a SourceFile, name: &str) -> Vec<(usize, &'a str)> {
    let masked = source.masked.as_str();
    let needle = format!("{name}(");
    let mut from = 0;
    let mut out = Vec::new();
    while let Some(rel) = masked[from..].find(&needle) {
        let at = from + rel;
        from = at + needle.len();
        if at > 0 && is_ident(masked.as_bytes()[at - 1]) {
            continue;
        }
        let open = at + name.len();
        let Some(spans) = arg_spans(&source.text, open) else {
            continue;
        };
        // Text is the third parameter (ui, action, text, …).
        let Some(&(start, end)) = spans.get(2) else {
            continue;
        };
        out.push((open, source.text[start..end].trim()));
    }
    out
}

fn arg_is_localized(arg: &str) -> bool {
    arg.contains("tr!(")
        || arg.contains("ed_str!(")
        || arg.contains("label_text(")
        || arg.contains("table_text(")
}

/// `action_button_text` and the Color Vision menu must not draw raw English in the `a`-`m` modules.
///
/// Spec § 13.1 puts every editor helper that takes display text on the ratchet.
/// ADR-10186 lists the a11y helpers but not `action_button_text`; the ratchet must list it too,
/// so a string passed there becomes a `tr!`. Spec § 5.2: a table found while keying
/// (`ColorVisionChoice`) gets a derived key and the drawn label goes through `table_text`. The
/// agent list keeps `.label`.
#[test]
fn action_override_labels_in_a_m_are_keyed() {
    let scan = std::fs::read_to_string(crate_dir().join("tests/l10n_scan/mod.rs")).expect("read the scanner");
    let mut problems = Vec::new();
    if !scan.contains("action_button_text") {
        problems.push(
            "tests/l10n_scan/mod.rs: the ratchet does not list action_button_text (spec § 13.1, text argument index 2)"
                .to_owned(),
        );
    }
    let sources = agent_parity::non_test_sources(&src_dir()).expect("read editor sources");
    for source in &sources {
        if !lane_8046(&source.file) {
            continue;
        }
        for (open, arg) in calls_of(source, "action_button_text") {
            if arg_is_localized(arg) {
                continue;
            }
            let literals = string_literals(arg);
            let english: Vec<&str> = literals
                .iter()
                .filter(|lit| has_letter(lit))
                .map(String::as_str)
                .collect();
            if english.is_empty() {
                continue;
            }
            problems.push(format!(
                "{}:{}: action_button_text draws raw English {english:?} (arg `{arg}`)",
                source.file,
                line_of(&source.text, open)
            ));
        }
        for (open, arg) in calls_of(source, "action_selectable") {
            if arg == "choice.label" {
                problems.push(format!(
                    "{}:{}: Color Vision menu draws choice.label; spec § 5.2 wants table_text \
                     and the agent response keeps the English field",
                    source.file,
                    line_of(&source.text, open)
                ));
            }
        }
    }
    // Hoisted one statement above the helper, so the call itself shows only the variable.
    // Doc comments also say "Pin to top"; match the assignment, which a `tr!` rewrite removes.
    let reflect =
        std::fs::read_to_string(src_dir().join("inspector/reflect_ui.rs")).expect("read reflect_ui");
    let hoisted = r#"let pin = if pinned { "Unpin from top" } else { "Pin to top" };"#;
    if reflect.contains(hoisted) {
        problems.push(
            "inspector/reflect_ui.rs: the pin button's text is `Unpin from top` / `Pin to top` \
             and is not a tr!/ed_str! source"
                .to_owned(),
        );
    }
    assert!(
        problems.is_empty(),
        "{} unkeyed display label(s) in modules a-m:\n{}",
        problems.len(),
        problems.join("\n")
    );
}

fn owned_message(file: &str) -> bool {
    !file.is_empty() && lane_8046(file)
}

/// `word(s)` / `word(ies)` glued to a letter, or a stem split as `entr{` plus a suffix variable.
fn bad_plural(value: &str) -> Option<&'static str> {
    if value.contains("entr{") {
        return Some("the word is split across a placeable (`entr{…}` plus a y/ies variable)");
    }
    let bytes = value.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        if bytes[i].is_ascii_alphabetic() && bytes[i + 1] == b'(' {
            let rest = &value[i + 1..];
            if rest.starts_with("(s)") {
                return Some("parenthetical plural `(s)` glued to a word");
            }
            if rest.starts_with("(ies)") {
                return Some("parenthetical plural `(ies)` glued to a word");
            }
        }
        i += 1;
    }
    None
}

struct CatalogMessage {
    file: String,
    key: String,
    value: String,
}

fn catalog_messages(ftl: &str) -> Vec<CatalogMessage> {
    let mut out = Vec::new();
    let mut file = String::new();
    let mut key = String::new();
    let mut value = String::new();
    let flush = |file: &str, key: &mut String, value: &mut String, out: &mut Vec<CatalogMessage>| {
        if key.is_empty() {
            return;
        }
        out.push(CatalogMessage {
            file: file.to_owned(),
            key: std::mem::take(key),
            value: std::mem::take(value),
        });
    };
    for line in ftl.lines() {
        if let Some(rest) = line.strip_prefix("# ") {
            if rest.ends_with(".rs") && !rest.contains(' ') {
                flush(&file, &mut key, &mut value, &mut out);
                file = rest.to_owned();
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(" = ")
            && k.starts_with("ed-")
            && !k.contains(' ')
        {
            flush(&file, &mut key, &mut value, &mut out);
            key = k.to_owned();
            value = v.to_owned();
            continue;
        }
        if line.starts_with("    ") && !key.is_empty() {
            value.push('\n');
            value.push_str(line.trim_start());
            continue;
        }
        if line.is_empty() {
            flush(&file, &mut key, &mut value, &mut out);
        }
    }
    flush(&file, &mut key, &mut value, &mut out);
    out
}

/// Spec § 11: a count is one Fluent select. The generated a-m catalog still has `error(s)`,
/// `layer(s)`, `entr(ies)`, and `entr{ $n3 }` with the suffix chosen by `== 1` in Rust.
/// `Duration (s)` (a space, then the seconds unit) is not this pattern.
#[test]
fn a_m_catalog_plurals_are_fluent_selects() {
    let ftl =
        std::fs::read_to_string(crate_dir().join("l10n/en/editor.ftl")).expect("read the English catalog");
    let mut problems = Vec::new();
    for message in catalog_messages(&ftl) {
        if !owned_message(&message.file) {
            continue;
        }
        if let Some(why) = bad_plural(&message.value) {
            problems.push(format!("{} ({}): {why}", message.key, message.file));
        }
    }
    assert!(
        problems.is_empty(),
        "{} a-m catalog message(s) are not Fluent selects (spec § 11):\n{}",
        problems.len(),
        problems.join("\n")
    );
}

/// Both shipped messages format zero, one and many independently, without source fallback.
#[test]
fn content_and_locale_counts_format_in_english_and_german() {
    use regia_ui::localization::Localization;

    let catalogs = ["en", "de"].map(|tag| {
        let text = std::fs::read_to_string(crate_dir().join(format!("l10n/{tag}/editor.ftl")))
            .expect("shipped catalog");
        (tag.to_owned(), text)
    });
    let localization = Localization::new(catalogs.into(), Some("en".into())).expect("valid catalogs");
    for tag in ["en", "de"] {
        for count in [0, 1, 3] {
            let line = if count == 1 { "line" } else { "lines" };
            let zeile = if count == 1 { "Zeile" } else { "Zeilen" };
            let expected = if tag == "en" {
                format!("Copied {count} {line}")
            } else {
                format!("{count} {zeile} kopiert")
            };
            assert_eq!(
                localization.resolve_in(
                    tag,
                    "ed-content-copied-lines",
                    &[("count".into(), count.to_string())]
                ),
                Some(expected),
                "{tag}, count={count}"
            );
        }
        for locales in [0, 1, 3] {
            for keys in [0, 1, 3] {
                let locale = if locales == 1 { "locale" } else { "locales" };
                let key = if keys == 1 { "key" } else { "keys" };
                let sprache = if locales == 1 { "Sprache" } else { "Sprachen" };
                let expected = if tag == "en" {
                    format!("source en · {locales} {locale} · {keys} {key}")
                } else {
                    format!("Quelle en · {locales} {sprache} · {keys} Schlüssel")
                };
                assert_eq!(
                    localization.resolve_in(
                        tag,
                        "ed-loc-panel-header-detail",
                        &[
                            ("source".into(), "en".into()),
                            ("locales".into(), locales.to_string()),
                            ("keys".into(), keys.to_string()),
                        ]
                    ),
                    Some(expected),
                    "{tag}, locales={locales}, keys={keys}"
                );
            }
        }
    }
}

/// Puts the shipped English catalog back if a test replaced it on this thread.
struct RestoreEn;

impl Drop for RestoreEn {
    fn drop(&mut self) {
        regia_editor::l10n::with(|state| {
            let _ = state.add_catalog("en", include_str!("../l10n/en/editor.ftl"));
        });
    }
}

/// Spec § 7.3 / § 12.3: `unresolved` is keys used by the running code that no catalog of the
/// chain defines. A key that fell back once and then gained a message stays in the set today,
/// so `editor.l10n_missing_keys` would keep reporting it.
#[test]
fn unresolved_drops_a_key_once_the_catalog_defines_it() {
    const KEY: &str = "ed-l10n-review-unresolved-gap";
    let before = regia_editor::tr!("ed-l10n-review-unresolved-gap", "Gap text");
    assert_eq!(before, "Gap text");
    let _restore = RestoreEn;
    let extended = format!("{}\n{KEY} = Present\n", include_str!("../l10n/en/editor.ftl"));
    regia_editor::l10n::with(|state| {
        assert!(
            state.unresolved().iter().any(|k| k == KEY),
            "the source-text fallback records the key"
        );
        assert!(
            state.add_catalog("en", &extended),
            "en plus one message still parses"
        );
    });
    let after = regia_editor::tr!("ed-l10n-review-unresolved-gap", "Gap text");
    assert_eq!(
        after, "Present",
        "the catalog message replaces the source-text fallback"
    );
    let stuck = regia_editor::l10n::with(|state| state.unresolved().iter().any(|k| k == KEY));
    assert!(
        !stuck,
        "{KEY} is in the en catalog now, so it is not unresolved (spec § 7.3, § 12.3)"
    );
}
