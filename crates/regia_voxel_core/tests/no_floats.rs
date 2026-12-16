// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 3: the crate's source holds no float type, float literal or float suffix.

use std::path::Path;

/// The float tokens in one line of Rust with its `//` comment removed: `f32` or `f64` as a word or a literal
/// suffix, a decimal point between digits, or a decimal exponent.
fn float_tokens(line: &str) -> Vec<String> {
    let code = line.split("//").next().unwrap_or("");
    let chars: Vec<char> = code.chars().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts_word = i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_');
        if !starts_word || !(c.is_ascii_alphanumeric() || c == '_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let word: String = chars[start..i].iter().collect();
        let is_number = c.is_ascii_digit();
        let hex_or_bin = word.starts_with("0x") || word.starts_with("0b") || word.starts_with("0o");
        let decimal_exponent = is_number
            && !hex_or_bin
            && word
                .trim_start_matches(|d: char| d.is_ascii_digit() || d == '_')
                .starts_with(['e', 'E']);
        let point = is_number
            && !hex_or_bin
            && chars.get(i) == Some(&'.')
            && chars.get(i + 1).is_some_and(char::is_ascii_digit);
        if word == "f32"
            || word == "f64"
            || (is_number && (word.ends_with("f32") || word.ends_with("f64")))
            || decimal_exponent
            || point
        {
            found.push(word);
        }
    }
    found
}

#[test]
fn crate_has_no_float_tokens() {
    // The scanner finds each form it looks for.
    for (line, hits) in [
        ("let x: f32 = 0;", 1),
        ("let y = 1.5;", 1),
        ("let z = 2e3;", 1),
        ("let w = 3f64;", 1),
        ("let r = 0..3; let h = 0x9E37_79B9; let e = x.max(1);", 0),
        ("let s = a; // f64 in a comment", 0),
    ] {
        assert_eq!(float_tokens(line).len(), hits, "{line}");
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files: Vec<_> = std::fs::read_dir(&src)
        .expect("src/ lists")
        .map(|e| e.expect("an entry").path())
        .collect();
    files.sort();
    assert!(files.len() >= 5, "every module is scanned: {files:?}");
    for file in files {
        let text = std::fs::read_to_string(&file).expect("a source file reads");
        for (n, line) in text.lines().enumerate() {
            let hits = float_tokens(line);
            assert!(hits.is_empty(), "{}:{}: {hits:?}", file.display(), n + 1);
        }
    }
}
