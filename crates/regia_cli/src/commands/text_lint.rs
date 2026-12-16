// SPDX-License-Identifier: MPL-2.0
//! Player-text checks behind `regia loc lint-text` (ADR-14449): spelling against a UK→US table,
//! emoji, and sentence case.
//!
//! The checks are line-oriented and conservative: they read Fluent message values and Rust
//! string literals as plain text, with placeables replaced by [`PLACEABLE`], and report words, not
//! grammar. The project file `loc-lint.txt` and command-line flags extend the allow-lists.

use std::collections::{BTreeMap, BTreeSet};

/// Stand-in for a stripped placeable (`{ $count }`, `{ -term }`): no letters, so it is never a
/// word, and a string that starts with one is not held to the capital-first rule.
pub const PLACEABLE: char = '\u{FFFC}';

/// The UK→US table shipped with the command.
const US_SPELLING: &str = include_str!("us_spelling.txt");

/// Suffixes tried on a word that is not itself in the spelling table.
const SUFFIXES: [&str; 14] = [
    "s", "es", "ed", "d", "ing", "er", "ers", "al", "ful", "less", "ly", "able", "ably", "ness",
];

/// Names that are capitalized mid-sentence in English: weekdays, months, common language and
/// nationality names.
const DEFAULT_PROPER_NOUNS: &[&str] = &[
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
    "English",
    "French",
    "German",
    "Spanish",
    "Italian",
    "Portuguese",
    "Russian",
    "Japanese",
    "Chinese",
    "Korean",
    "Arabic",
    "Polish",
    "Dutch",
    "Turkish",
    "Swedish",
    "Norwegian",
    "Danish",
    "Finnish",
    "Czech",
    "Hungarian",
    "Greek",
    "Hebrew",
    "Hindi",
    "Thai",
    "Vietnamese",
    "Ukrainian",
    "Indonesian",
    "Internet",
];

/// The glyphs in emoji blocks that UI copy uses as plain symbols.
const ALLOWED_SYMBOLS: &[char] = &['✓', '✗', '⚠'];

/// One text check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Check {
    /// A UK spelling with a US equivalent in the table.
    Spelling,
    /// An emoji or emoji modifier character.
    Emoji,
    /// Sentence case: a lowercase start, or a capitalized word mid-sentence.
    Case,
}

impl Check {
    /// Every check, in report order.
    pub const ALL: [Self; 3] = [Self::Spelling, Self::Emoji, Self::Case];

    /// The stable finding code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Spelling => "spelling",
            Self::Emoji => "emoji",
            Self::Case => "case",
        }
    }

    /// Parses a finding code.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|c| c.code().eq_ignore_ascii_case(name))
    }
}

/// One finding in one string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextFinding {
    /// Which check fired.
    pub check: Check,
    /// The word or character it fired on.
    pub word: String,
    /// The suggested replacement, for spelling.
    pub suggestion: Option<String>,
    /// A one-line explanation.
    pub message: String,
}

/// What the checks accept, merged from defaults, `loc-lint.txt` and flags.
#[derive(Debug, Clone)]
pub struct TextRules {
    spelling: BTreeMap<String, String>,
    /// Correct US words a suffix rule would otherwise flag (`!word` lines of the table).
    us_words: BTreeSet<String>,
    allow: BTreeSet<String>,
    allow_chars: BTreeSet<char>,
    proper_nouns: BTreeSet<String>,
    skip: BTreeSet<Check>,
}

impl TextRules {
    /// The shipped US spelling table and default proper nouns; `us_spelling` off leaves the
    /// spelling table empty.
    pub fn new(us_spelling: bool) -> Self {
        let mut spelling = BTreeMap::new();
        let mut us_words = BTreeSet::new();
        if us_spelling {
            for line in US_SPELLING.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if let Some(word) = line.strip_prefix('!') {
                    us_words.insert(word.trim().to_lowercase());
                    continue;
                }
                if let Some((uk, us)) = line.split_once(char::is_whitespace) {
                    spelling.insert(uk.trim().to_lowercase(), us.trim().to_lowercase());
                }
            }
        }
        Self {
            spelling,
            us_words,
            allow: BTreeSet::new(),
            allow_chars: ALLOWED_SYMBOLS.iter().copied().collect(),
            proper_nouns: DEFAULT_PROPER_NOUNS.iter().map(|w| w.to_lowercase()).collect(),
            skip: BTreeSet::new(),
        }
    }

    /// Accepts a word everywhere (spelling and case), or a single symbol character for the emoji
    /// check.
    pub fn allow(&mut self, word: &str) {
        let word = word.trim();
        let mut chars = word.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_alphabetic() => {
                self.allow_chars.insert(c);
            }
            _ => {
                self.allow.insert(word.to_lowercase());
            }
        }
    }

    /// Accepts a capitalized name mid-sentence and in its own spelling; several words are added
    /// one by one.
    pub fn proper_noun(&mut self, name: &str) {
        for word in words(name) {
            self.proper_nouns.insert(word.to_lowercase());
        }
    }

    /// Adds a spelling pair.
    pub fn spelling_pair(&mut self, uk: &str, us: &str) {
        self.spelling
            .insert(uk.trim().to_lowercase(), us.trim().to_lowercase());
    }

    /// Turns a check off.
    pub fn skip(&mut self, check: Check) {
        self.skip.insert(check);
    }

    /// Applies a `loc-lint.txt` project file: one directive per line, `#` comments.
    ///
    /// - `allow WORD` — as `--allow`;
    /// - `proper-noun NAME` — as `--proper-noun` (the rest of the line is the name);
    /// - `acronym WORD` — a capitalized short form accepted mid-sentence (as a proper noun);
    /// - `spelling UK US` — an extra spelling pair.
    ///
    /// # Errors
    /// The 1-based line number and text of the first line that is not a known directive.
    pub fn apply_file(&mut self, text: &str) -> Result<(), (usize, String)> {
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (directive, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let rest = rest.trim();
            let bad = || (index + 1, line.to_string());
            match directive {
                "allow" if !rest.is_empty() => self.allow(rest),
                "proper-noun" | "acronym" if !rest.is_empty() => self.proper_noun(rest),
                "spelling" => {
                    let mut parts = rest.split_whitespace();
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(uk), Some(us), None) => self.spelling_pair(uk, us),
                        _ => return Err(bad()),
                    }
                }
                _ => return Err(bad()),
            }
        }
        Ok(())
    }

    fn accepted(&self, word: &str) -> bool {
        let lower = word.to_lowercase();
        self.allow.contains(&lower) || self.proper_nouns.contains(&lower)
    }

    /// The US spelling of `word` (lowercase), through the table and the suffix rules.
    fn us_spelling(&self, lower: &str) -> Option<String> {
        if self.us_words.contains(lower) {
            return None;
        }
        if let Some(us) = self.spelling.get(lower) {
            return Some(us.clone());
        }
        for suffix in SUFFIXES {
            let Some(stem) = lower.strip_suffix(suffix) else {
                continue;
            };
            if stem.len() < 3 {
                continue;
            }
            if let Some(us) = self.spelling.get(stem) {
                // `-d` only extends forms ending in `e` (`organise` → `organised`).
                if suffix != "d" || us.ends_with('e') {
                    return Some(format!("{us}{suffix}"));
                }
            }
            let starts_vowel = suffix.starts_with(['a', 'e', 'i']);
            if starts_vowel
                && let Some(us) = self.spelling.get(&format!("{stem}e"))
                && let Some(us_stem) = us.strip_suffix('e')
            {
                return Some(format!("{us_stem}{suffix}"));
            }
        }
        None
    }
}

/// The alphabetic words of a text (apostrophes inside a word kept), in order.
pub fn words(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    for (i, &(at, c)) in chars.iter().enumerate() {
        let inner_apostrophe = (c == '\'' || c == '’')
            && start.is_some()
            && chars.get(i + 1).is_some_and(|(_, next)| next.is_alphabetic());
        if c.is_alphabetic() || inner_apostrophe {
            start.get_or_insert(at);
        } else if let Some(s) = start.take() {
            out.push(&text[s..at]);
        }
    }
    if let Some(s) = start {
        out.push(&text[s..]);
    }
    out
}

/// Matches the case of `model` on `word`: Capitalized or ALL CAPS.
fn match_case(model: &str, word: &str) -> String {
    let upper = model
        .chars()
        .filter(|c| c.is_alphabetic())
        .all(char::is_uppercase);
    if upper && model.chars().count() > 1 {
        return word.to_uppercase();
    }
    if model.chars().next().is_some_and(char::is_uppercase) {
        let mut chars = word.chars();
        return chars
            .next()
            .map(|c| c.to_uppercase().chain(chars).collect())
            .unwrap_or_default();
    }
    word.to_string()
}

fn is_emoji(c: char) -> bool {
    matches!(u32::from(c),
        0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0xFE0F | 0x200D | 0x2B50 | 0x2B55 | 0x2B1B | 0x2B1C)
}

fn all_caps(word: &str) -> bool {
    word.chars().filter(|c| c.is_alphabetic()).count() >= 2
        && word.chars().filter(|c| c.is_alphabetic()).all(char::is_uppercase)
}

fn capitalized(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_uppercase)
}

/// Removes key hints such as `[E]` or `[Esc]` (a bracketed token without spaces).
fn strip_key_hints(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let Some(close) = rest[open..].find(']') else {
            break;
        };
        let inner = &rest[open + 1..open + close];
        out.push_str(&rest[..open]);
        if inner.is_empty() || inner.contains(char::is_whitespace) || inner.chars().count() > 12 {
            out.push_str(&rest[open..=open + close]);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// Sentence-case findings of one string.
///
/// A string with no space is a label word and exempt, as are all-caps strings and strings whose
/// first word is all caps (a heading style). Every other string must start with a capital
/// unless it starts with a placeable. Copy that contains a sentence terminator (`.`, `!`, `?`)
/// is held to sentence case: a capitalized word that does not start a sentence (after `.`, `!`,
/// `?`, `:`) is reported unless it is a proper noun, an allowed word, all caps, or `I`.
fn case_findings(text: &str, rules: &TextRules) -> Vec<TextFinding> {
    let text = strip_key_hints(text);
    let trimmed = text.trim();
    let list = words(trimmed);
    let Some(first) = list.first() else {
        return Vec::new();
    };
    if !trimmed.contains(char::is_whitespace)
        || all_caps(first)
        || list.iter().all(|w| !w.chars().any(char::is_lowercase))
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let leads_with_text = trimmed
        .chars()
        .find(|c| c.is_alphanumeric() || *c == PLACEABLE)
        .is_some_and(char::is_alphabetic);
    if leads_with_text && !capitalized(first) && !rules.accepted(first) {
        out.push(TextFinding {
            check: Check::Case,
            word: (*first).to_string(),
            suggestion: Some(match_case("X", first)),
            message: format!("starts with lowercase {first:?}"),
        });
    }
    if !trimmed.contains(['.', '!', '?']) {
        return out;
    }
    // Walk the words in order, tracking whether each one starts a sentence.
    let mut sentence_start = true;
    let mut cursor = 0;
    for word in list {
        let Some(offset) = trimmed[cursor..].find(word) else {
            continue;
        };
        let before = &trimmed[cursor..cursor + offset];
        if before.contains(['.', '!', '?', ':', '\n']) {
            sentence_start = true;
        }
        cursor += offset + word.len();
        let starts = std::mem::replace(&mut sentence_start, false);
        if starts
            || !capitalized(word)
            || all_caps(word)
            || word == "I"
            || word.starts_with("I'")
            || word.chars().count() == 1
            || rules.accepted(word)
        {
            continue;
        }
        out.push(TextFinding {
            check: Check::Case,
            word: word.to_string(),
            suggestion: Some(word.to_lowercase()),
            message: format!(
                "{word:?} is capitalized mid-sentence (add it as a proper noun if it is a name)"
            ),
        });
    }
    out
}

/// Every finding of one player-facing string.
pub fn lint_text(text: &str, rules: &TextRules) -> Vec<TextFinding> {
    let mut out = Vec::new();
    if !rules.skip.contains(&Check::Spelling) {
        for word in words(text) {
            let lower = word.to_lowercase();
            if rules.accepted(word) {
                continue;
            }
            if let Some(us) = rules.us_spelling(&lower) {
                let suggestion = match_case(word, &us);
                out.push(TextFinding {
                    check: Check::Spelling,
                    word: word.to_string(),
                    message: format!("UK spelling {word:?}; US {suggestion:?}"),
                    suggestion: Some(suggestion),
                });
            }
        }
    }
    if !rules.skip.contains(&Check::Emoji) {
        let mut seen = BTreeSet::new();
        for c in text.chars() {
            if is_emoji(c) && !rules.allow_chars.contains(&c) && seen.insert(c) {
                out.push(TextFinding {
                    check: Check::Emoji,
                    word: c.to_string(),
                    suggestion: None,
                    message: format!("emoji U+{:04X} in player text", u32::from(c)),
                });
            }
        }
    }
    if !rules.skip.contains(&Check::Case) {
        out.extend(case_findings(text, rules));
    }
    out
}

/// Replaces each `{ … }` placeable with [`PLACEABLE`]; an unclosed placeable drops the rest.
pub fn strip_placeables(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '{' => {
                if depth == 0 {
                    out.push(PLACEABLE);
                }
                depth += 1;
            }
            '}' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    if depth > 0 {
        // The selector opening (`{ $n ->`) is not text; drop its marker too.
        if let Some(at) = out.rfind(PLACEABLE) {
            out.truncate(at);
        }
    }
    out
}

/// One Fluent string: the message id (`id`, `id.attr`, `id[variant]`), its 1-based line and
/// its text with placeables stripped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FtlString {
    /// Message or term id, with `.attribute` or `[variant]` appended.
    pub id: String,
    /// Line of the first text of the string.
    pub line: usize,
    /// The text, placeables replaced by [`PLACEABLE`].
    pub text: String,
}

fn is_identifier(text: &str) -> bool {
    let text = text.strip_prefix('-').unwrap_or(text);
    text.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The text strings of a Fluent file: message values, attributes and select variants, each with
/// the line it starts on. Comments, blank lines and the closing `}` of a selector end a string.
pub fn ftl_strings(source: &str) -> Vec<FtlString> {
    struct Open {
        id: String,
        line: Option<usize>,
        text: String,
    }
    let mut out = Vec::new();
    let mut entry: Option<String> = None;
    let mut open: Option<Open> = None;
    let flush = |open: &mut Option<Open>, out: &mut Vec<FtlString>| {
        if let Some(o) = open.take() {
            let text = strip_placeables(o.text.trim());
            if let Some(line) = o.line
                && text.chars().any(char::is_alphabetic)
            {
                out.push(FtlString {
                    id: o.id,
                    line,
                    text: text.trim().to_string(),
                });
            }
        }
    };
    let start = |id: String, line: usize, value: &str| Open {
        id,
        line: (!value.trim().is_empty()).then_some(line),
        text: value.trim().to_string(),
    };
    for (index, raw) in source.lines().enumerate() {
        let line = index + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || (trimmed.starts_with('#') && !raw.starts_with([' ', '\t'])) {
            flush(&mut open, &mut out);
            if !trimmed.is_empty() {
                entry = None;
            }
            continue;
        }
        if !raw.starts_with([' ', '\t']) {
            flush(&mut open, &mut out);
            entry = None;
            if let Some((id, value)) = raw.split_once('=')
                && is_identifier(id.trim())
            {
                entry = Some(id.trim().to_string());
                open = Some(start(id.trim().to_string(), line, value));
            }
            continue;
        }
        let Some(id) = entry.clone() else {
            continue;
        };
        if let Some(attr) = trimmed.strip_prefix('.')
            && let Some((name, value)) = attr.split_once('=')
            && is_identifier(name.trim())
        {
            flush(&mut open, &mut out);
            open = Some(start(format!("{id}.{}", name.trim()), line, value));
            continue;
        }
        let variant = trimmed.strip_prefix('*').unwrap_or(trimmed);
        if variant.starts_with('[')
            && let Some(close) = variant.find(']')
        {
            flush(&mut open, &mut out);
            let key = variant[1..close].trim();
            open = Some(start(format!("{id}[{key}]"), line, &variant[close + 1..]));
            continue;
        }
        if trimmed.starts_with('}') {
            flush(&mut open, &mut out);
            continue;
        }
        if let Some(o) = open.as_mut() {
            if o.line.is_none() {
                o.line = Some(line);
            }
            if !o.text.is_empty() {
                o.text.push(' ');
            }
            o.text.push_str(trimmed);
        }
    }
    flush(&mut open, &mut out);
    out
}

/// Line prefixes and calls whose string arguments are for developers, not players.
const DEV_CALLS: &[&str] = &[
    "assert",
    "debug_assert",
    "panic!",
    "unreachable!",
    "todo!",
    "unimplemented!",
    "println!",
    "eprintln!",
    "print!",
    "eprint!",
    "dbg!",
    ".expect(",
    "tracing::",
    "log::",
    "info!",
    "warn!",
    "error!",
    "debug!",
    "trace!",
    "anyhow!",
    "bail!",
    "ensure!",
    ".context(",
    ".with_context(",
    "loc!(",
    "include_str!",
    "include_bytes!",
    "env!",
    "concat!",
    "Error(",
];

/// Whether a Rust string literal reads as player text rather than an identifier, path, key or
/// format string.
pub fn is_player_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().count() < 2
        || !trimmed.chars().any(char::is_alphabetic)
        || trimmed.contains(['{', '}'])
        || trimmed.contains("::")
    {
        return false;
    }
    if !trimmed.contains(char::is_whitespace) {
        // One word: an identifier, path, key or file name unless it is a capitalized label.
        if trimmed.contains(['_', '/', '\\', '.', '#', '@', ':', '=', '-']) {
            return false;
        }
        if !trimmed.chars().any(char::is_uppercase) {
            return false;
        }
    }
    true
}

/// Decodes the common escapes of a Rust string literal body.
fn unescape(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n' | 't' | 'r') => out.push(' '),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// The player-text string literals of a Rust source file with their 1-based lines.
///
/// Lines are read one by one: comment and attribute lines, `mod tests` blocks, and lines that
/// call a developer macro or method (assertions, panics, logging, `expect`, `loc!` keys) are
/// skipped, and only literals [`is_player_text`] accepts are returned. A literal whose call
/// starts on an earlier line is read as an ordinary literal.
pub fn rust_player_strings(source: &str, pattern: &regex::Regex) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut test_depth: Option<i64> = None;
    for (index, raw) in source.lines().enumerate() {
        let trimmed = raw.trim_start();
        let opens = raw.matches('{').count() as i64;
        let closes = raw.matches('}').count() as i64;
        if let Some(depth) = test_depth.as_mut() {
            *depth += opens - closes;
            if *depth <= 0 {
                test_depth = None;
            }
            continue;
        }
        if trimmed.starts_with("mod tests") || trimmed.starts_with("pub mod tests") {
            let depth = opens - closes;
            if depth > 0 {
                test_depth = Some(depth);
            }
            continue;
        }
        if trimmed.starts_with("//") || trimmed.starts_with("#[") || trimmed.starts_with("#![") {
            continue;
        }
        if DEV_CALLS.iter().any(|call| raw.contains(call)) {
            continue;
        }
        let code = raw.replace("'\"'", "' '").replace("'\\\"'", "' '");
        let code = code.split(" //").next().unwrap_or_default();
        for capture in pattern.captures_iter(code) {
            let Some(body) = capture.get(1) else {
                continue;
            };
            let text = unescape(body.as_str());
            if is_player_text(&text) {
                out.push((index + 1, text));
            }
        }
    }
    out
}

/// The literal pattern [`rust_player_strings`] scans with.
///
/// # Errors
/// Never in practice: the pattern is a constant.
pub fn literal_pattern() -> Result<regex::Regex, regex::Error> {
    regex::Regex::new(r#""((?:[^"\\]|\\.)*)""#)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(findings: &[TextFinding]) -> Vec<(&'static str, String)> {
        findings
            .iter()
            .map(|f| (f.check.code(), f.word.clone()))
            .collect()
    }

    #[test]
    fn spelling_table_and_suffix_rules() {
        let rules = TextRules::new(true);
        let found = lint_text("Organising the Colours of the armoury centres.", &rules);
        let spelling: Vec<_> = found
            .iter()
            .filter(|f| f.check == Check::Spelling)
            .map(|f| (f.word.as_str(), f.suggestion.as_deref().unwrap_or_default()))
            .collect();
        assert_eq!(
            spelling,
            [
                ("Organising", "Organizing"),
                ("Colours", "Colors"),
                ("armoury", "armory"),
                ("centres", "centers")
            ]
        );
        // US spellings and words outside the table are left alone.
        assert!(lint_text("Organize the colors at the center.", &rules).is_empty());
        assert!(lint_text("The dialogue and the program.", &rules).is_empty());
        assert!(
            lint_text("Two analyses.", &rules).is_empty(),
            "a correct US plural"
        );
        assert_eq!(
            codes(&lint_text("GREY", &rules)),
            [("spelling", "GREY".to_string())]
        );
        assert!(lint_text("Colour", &TextRules::new(false)).is_empty());
    }

    #[test]
    fn spelling_exceptions_do_not_exempt_case() {
        let rules = TextRules::new(true);
        assert!(lint_text("Two analyses.", &rules).is_empty());
        // A `!word` line only stops the suffix rule; the word is still held to sentence case.
        assert_eq!(
            codes(&lint_text("Run the Analyses now.", &rules)),
            [("case", "Analyses".to_string())]
        );
        assert_eq!(
            codes(&lint_text("analyses are done", &rules)),
            [("case", "analyses".to_string())]
        );
    }

    #[test]
    fn emoji_and_case_checks() {
        let rules = TextRules::new(true);
        assert_eq!(
            codes(&lint_text("Well done 🎉", &rules)),
            [("emoji", "🎉".to_string())]
        );
        assert!(lint_text("Saved ✓", &rules).is_empty());
        assert_eq!(
            codes(&lint_text("Press the Fire button to start.", &rules)),
            [("case", "Fire".to_string())]
        );
        assert_eq!(
            codes(&lint_text("press start", &rules)),
            [("case", "press".to_string())]
        );
        // Labels, headings, acronyms, sentence starts and placeables are exempt.
        for ok in [
            "Load Game",
            "SETTINGS",
            "HUD scale",
            "Connected. Waiting for players.",
            "Saved on Monday.",
            "Use the HUD to aim.",
            "Press [E] to open.",
            "\u{FFFC} players joined.",
            "Warning: Low health",
        ] {
            assert!(
                lint_text(ok, &rules).is_empty(),
                "{ok}: {:?}",
                lint_text(ok, &rules)
            );
        }
    }

    #[test]
    fn project_file_directives() {
        let mut rules = TextRules::new(true);
        rules
            .apply_file(
                "# notes\nallow colour\nproper-noun Iron Gate\nacronym Ops\nspelling hiccough hiccup\n",
            )
            .expect("valid file");
        assert!(lint_text("Pick a colour at the Iron Gate.", &rules).is_empty());
        assert!(lint_text("Ask Ops for help.", &rules).is_empty());
        assert_eq!(
            codes(&lint_text("A hiccough.", &rules)),
            [("spelling", "hiccough".to_string())]
        );
        assert_eq!(
            rules.apply_file("allow x\nignore y\n"),
            Err((2, "ignore y".to_string()))
        );
        assert_eq!(
            rules.apply_file("spelling one\n"),
            Err((1, "spelling one".to_string()))
        );
    }

    #[test]
    fn ftl_strings_lines_and_ids() {
        let source = "\
# Comment
menu-title = Main Menu
hint =
    Press { $key } to
    open the door.
item-count = { $n ->
    [one] One item
   *[other] { $n } items
}
-brand = Example
button = Go
    .tooltip = Start the round
";
        let strings: Vec<(String, usize, String)> = ftl_strings(source)
            .into_iter()
            .map(|s| (s.id, s.line, s.text))
            .collect();
        assert_eq!(
            strings,
            [
                ("menu-title".to_string(), 2, "Main Menu".to_string()),
                (
                    "hint".to_string(),
                    4,
                    "Press \u{FFFC} to open the door.".to_string()
                ),
                ("item-count[one]".to_string(), 7, "One item".to_string()),
                ("item-count[other]".to_string(), 8, "\u{FFFC} items".to_string()),
                ("-brand".to_string(), 10, "Example".to_string()),
                ("button".to_string(), 11, "Go".to_string()),
                ("button.tooltip".to_string(), 12, "Start the round".to_string()),
            ]
        );
    }
}
