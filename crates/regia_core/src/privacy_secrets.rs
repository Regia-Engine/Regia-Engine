// SPDX-License-Identifier: MPL-2.0
//! Secrets a game registers at run time and the text that must never leave the machine with them:
//! a process-wide registry of values ([`add_secret`]), the words a game prints before an invite
//! code ([`set_code_prefixes`]), long hex keys, platform account ids and the user's account name
//! as a folder ([`hide_account_folders`]).
//!
//! Two scrubbers share one pipeline. [`scrub_crash`] runs inside a panic hook, so it never waits
//! on the registry for longer than [`SNAPSHOT_WAIT`]: when another thread (or the panicking
//! thread itself) holds the registry, it fails closed and hides every word that could be a
//! secret. [`scrub_log`] is for ordinary logs and waits for the registry.
//!
//! [`scrub_args`] and [`scrub_settings`] hide the values of secret command-line flags and of
//! secret keys in a TOML or RON settings file before the same pipeline runs.

use std::fmt::Write as _;
use std::sync::{OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::time::Duration;

use super::{REDACTED, home_forms, home_spellings, scrub_report_with, scrub_with, settings_secret_key};

/// What stands in for the user's account name in a folder outside the home folder
/// (`/mnt/<name>/Games`, `D:\Users\<name>\Library`).
pub const REDACTED_USER: &str = "[user]";

/// What stands in for a platform account id (a 17-digit id starting `7656119`).
pub const REDACTED_ACCOUNT_ID: &str = "[account-id]";

/// The line [`scrub_crash`] adds when the registry stayed locked: the text was scrubbed without
/// the registered secrets, with every word that could be one hidden instead.
pub const REGISTRY_BUSY: &str = "[registry busy]";

/// How long a crash report waits for another thread to finish with the registry.
const SNAPSHOT_WAIT: Duration = Duration::from_millis(50);

/// The fewest characters a registered secret needs: shorter values are ordinary words and numbers
/// that hiding everywhere would strip from every report.
const MIN_SECRET_CHARS: usize = 4;

/// The fewest characters a word needs before it reads as a code: an invite code after one of the
/// registered prefixes, or any word with a digit when the registry was busy.
const MIN_CODE_CHARS: usize = 12;

/// The fewest hex digits in a run that reads as a key (a 256-bit key printed in hex).
const MIN_KEY_HEX_DIGITS: usize = 64;

/// Folder names too common to be anyone's account name: hiding them would hide the path.
const COMMON_FOLDERS: [&str; 24] = [
    "bin", "lib", "lib64", "usr", "home", "users", "user", "root", "tmp", "var", "opt", "share", "local",
    "data", "games", "steam", "media", "mnt", "run", "default", "public", "etc", "srv", "logs",
];

/// The registered secrets and code prefixes, behind one lock so one snapshot carries both. Readers
/// share the lock, so two threads writing crash reports at once never wait on each other.
#[derive(Clone, Default)]
struct Registry {
    /// Values hidden wherever they appear, longest first.
    secrets: Vec<String>,
    /// Words printed before an invite code (`"join code "`).
    code_prefixes: Vec<String>,
}

impl Registry {
    const fn new() -> Self {
        Self {
            secrets: Vec::new(),
            code_prefixes: Vec::new(),
        }
    }
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry::new());

fn read(registry: &RwLock<Registry>) -> RwLockReadGuard<'_, Registry> {
    registry.read().unwrap_or_else(PoisonError::into_inner)
}

fn write(registry: &RwLock<Registry>) -> RwLockWriteGuard<'_, Registry> {
    registry.write().unwrap_or_else(PoisonError::into_inner)
}

/// Hide `value` (surrounding whitespace trimmed) in every later crash report, log scrub and
/// feedback bundle: a game password, a session token, a relay key. Values shorter than four
/// characters are ignored, so a short value can never strip ordinary words from every report.
/// The value is also hidden as `{:?}` and JSON print it (quotes, backslashes and line breaks
/// escaped), each form is kept once, and every match is found before any is replaced, so a
/// secret that contains or overlaps another is hidden whole.
pub fn add_secret(value: &str) {
    let value = value.trim();
    if value.chars().count() < MIN_SECRET_CHARS {
        return;
    }
    let forms = secret_forms(value);
    let mut registry = write(&REGISTRY);
    let before = registry.secrets.len();
    for form in forms {
        if !registry.secrets.contains(&form) {
            registry.secrets.push(form);
        }
    }
    if registry.secrets.len() != before {
        registry
            .secrets
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    }
}

/// `value` and the forms it takes once printed escaped: the body of its `{:?}` string and of its
/// JSON string. A value without quotes, backslashes or control characters has one form.
fn secret_forms(value: &str) -> Vec<String> {
    let mut forms = vec![value.to_owned()];
    let debug = format!("{value:?}");
    let debug = debug
        .strip_prefix('"')
        .and_then(|d| d.strip_suffix('"'))
        .unwrap_or(&debug)
        .to_owned();
    for form in [debug, json_escaped(value)] {
        if !forms.contains(&form) {
            forms.push(form);
        }
    }
    forms
}

/// The body of `value` as a JSON string (RFC 8259 § 7): `"` and `\` escaped, the short escapes
/// for line breaks, tab, backspace and form feed, `\u00XX` for other control characters.
fn json_escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 8);
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

/// The words a game prints right before an invite or join code (`"join code "`, `"room code
/// "`). The word after each prefix is hidden when it reads as a code: twelve characters or more
/// with a digit in it, so `joining public room 7` stays. Replaces the previous list; empty by
/// default.
pub fn set_code_prefixes(prefixes: &[&str]) {
    let mut registry = write(&REGISTRY);
    registry.code_prefixes = prefixes
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| (*p).to_owned())
        .collect();
}

/// A copy of the registered secrets and their escaped forms, longest first: for scrubbers outside
/// this module (the crash relay's upload scrubber) that hide the same values.
#[must_use]
pub fn registered_secrets() -> Vec<String> {
    read(&REGISTRY).secrets.clone()
}

/// Forget every registered secret and code prefix. For tests that need an empty registry; a test
/// binary shares the registry across its tests.
#[doc(hidden)]
pub fn clear_secrets_for_test() {
    *write(&REGISTRY) = Registry::new();
}

/// Hold the registry's write lock until the returned guard drops, so a test can check that
/// [`scrub_crash`] returns while another thread holds it.
#[doc(hidden)]
#[must_use = "the registry is released when the guard drops"]
pub fn hold_registry_for_test() -> impl Sized {
    write(&REGISTRY)
}

/// One copy of the registry for a whole crash report ([`crash_snapshot`]): one bounded wait per
/// report rather than one per field.
#[derive(Clone)]
pub struct CrashSnapshot {
    /// `None` when the registry stayed locked past the wait.
    registry: Option<Registry>,
}

impl CrashSnapshot {
    /// Whether the snapshot holds the registered secrets. When it does not, [`Self::scrub`] fails
    /// closed and the report should carry a [`REGISTRY_BUSY`] line.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.registry.is_some()
    }

    /// `text` as [`scrub_crash`] keeps it, without the [`REGISTRY_BUSY`] line.
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        pipeline(text, self.registry.as_ref(), home_forms(), account_names())
    }

    /// `text` with only the registered secrets (and their escaped forms) as `[redacted]`: for text
    /// the player wrote or the game supplied (a feedback note, a match id), where the other passes
    /// would hide more than a secret. When the snapshot is incomplete, every word of twelve or
    /// more characters with a digit in it is hidden instead.
    #[must_use]
    pub fn hide_secrets(&self, text: &str) -> String {
        match &self.registry {
            Some(r) => hide_values(text, &r.secrets, REDACTED),
            None => hide_digit_words(text),
        }
    }

    /// [`scrub_settings`] with this snapshot's secrets, so a crash bundle never waits on the
    /// registry for its settings file.
    #[must_use]
    pub fn scrub_settings(&self, text: &str, home: Option<&str>) -> String {
        let hidden = hide_settings_secrets(text);
        let hidden = match home {
            Some(home) => scrub_with(&hidden, &home_spellings(home)).into_owned(),
            None => hidden,
        };
        self.scrub(&hidden)
    }
}

/// A copy of the registry taken with a bounded wait (50 ms), for a crash report that
/// scrubs many fields. Never blocks for longer than the wait, even when the calling thread holds
/// the registry; a lock poisoned by a panic is read as it stands.
#[must_use]
pub fn crash_snapshot() -> CrashSnapshot {
    CrashSnapshot {
        registry: snapshot_with(&REGISTRY, SNAPSHOT_WAIT),
    }
}

/// A complete copy of the registry for scrubbing many log lines with one read (a feedback
/// bundle's log tail): waits for the registry, so it is not for a panic hook, which may run while
/// its own thread holds the registry.
#[must_use]
pub fn log_snapshot() -> CrashSnapshot {
    CrashSnapshot {
        registry: Some(read(&REGISTRY).clone()),
    }
}

/// A copy of `registry`, retried until `wait` runs out: another thread adding a secret holds the
/// lock only for a moment, and a single try would fail the whole report closed.
fn snapshot_with(registry: &RwLock<Registry>, wait: Duration) -> Option<Registry> {
    with_registry(registry, wait, |r| r.cloned())
}

/// `f` over the registry read with a bounded wait (`None` when it stayed locked past `wait`). The
/// read lock is held while `f` runs; `f` must not log or touch the registry's write side.
fn with_registry<R>(
    registry: &RwLock<Registry>,
    wait: Duration,
    f: impl FnOnce(Option<&Registry>) -> R,
) -> R {
    let deadline = crate::clock::Instant::now() + wait;
    loop {
        match registry.try_read() {
            Ok(guard) => return f(Some(&*guard)),
            Err(TryLockError::Poisoned(p)) => return f(Some(&*p.into_inner())),
            Err(TryLockError::WouldBlock) if crate::clock::Instant::now() < deadline => {
                std::thread::yield_now();
            }
            Err(TryLockError::WouldBlock) => return f(None),
        }
    }
}

/// `text` with the registered secrets (and their escaped forms) as `[redacted]` and nothing else
/// changed, for scrubbers that run their own passes after it ([`scrub_report`](super::scrub_report)).
/// Waits at most 50 ms for the registry, as a crash report does: when it stays locked, every word
/// of twelve or more characters with a digit in it is hidden instead.
#[must_use]
pub fn hide_registered_secrets(text: &str) -> String {
    with_registry(&REGISTRY, SNAPSHOT_WAIT, |registry| match registry {
        Some(r) => hide_values(text, &r.secrets, REDACTED),
        None => hide_digit_words(text),
    })
}

/// `text` with every occurrence of each of `values` replaced by `mark`. All matches are found in
/// the original text first, and matches that overlap or touch become one `mark`: two secrets that
/// overlap are both hidden whole. A match that lies inside a `mark` the text already holds (a
/// line scrubbed before) is left alone, so a value that occurs inside `mark` never splits one.
/// Empty values are skipped.
#[must_use]
pub fn hide_values(text: &str, values: &[String], mark: &str) -> String {
    let marks: Vec<(usize, usize)> = if mark.is_empty() {
        Vec::new()
    } else {
        text.match_indices(mark)
            .map(|(at, m)| (at, at + m.len()))
            .collect()
    };
    let in_mark = |start: usize, end: usize| marks.iter().any(|&(s, e)| s <= start && end <= e);
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for value in values.iter().filter(|v| !v.is_empty()) {
        let mut from = 0;
        while let Some(at) = text.get(from..).and_then(|rest| rest.find(value.as_str())) {
            let start = from + at;
            let end = start + value.len();
            if !in_mark(start, end) {
                spans.push((start, end));
            }
            // One character on, so a value that overlaps itself (`aaaa` in `aaaaa`) is found again.
            from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    if spans.is_empty() {
        return text.to_owned();
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut kept = 0;
    for (start, end) in merged {
        out.push_str(&text[kept..start]);
        out.push_str(mark);
        kept = end;
    }
    out.push_str(&text[kept..]);
    out
}

/// `text` as a crash report keeps it: registered secrets, runs of 64 or more hex digits, codes
/// after the registered prefixes and platform account ids become `[redacted]` and
/// [`REDACTED_ACCOUNT_ID`]; then everything [`scrub_report`](super::scrub_report) hides (home
/// folder, `password=` values, emails, local network ids) and the account name as a folder
/// ([`hide_account_folders`]).
///
/// Waits at most 50 ms for the registry. When it stays locked, every word of twelve or more
/// characters with a digit in it is hidden too, and a [`REGISTRY_BUSY`] line is added.
#[must_use]
pub fn scrub_crash(text: &str) -> String {
    let snapshot = crash_snapshot();
    let mut out = snapshot.scrub(text);
    if !snapshot.is_complete() {
        push_busy_line(&mut out);
    }
    out
}

fn push_busy_line(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(REGISTRY_BUSY);
}

/// [`scrub_crash`] for ordinary log text: waits for the registry rather than failing closed. Not
/// for a panic hook, which may run while its own thread holds the registry.
#[must_use]
pub fn scrub_log(text: &str) -> String {
    log_snapshot().scrub(text)
}

/// The scrub both [`scrub_crash`] and [`scrub_log`] run. `registry` is `None` when the crash
/// snapshot failed: every word that could be a secret goes instead.
fn pipeline(text: &str, registry: Option<&Registry>, homes: &[String], names: &[String]) -> String {
    let mut out = match registry {
        Some(r) => hide_codes(
            &hide_long_hex(&hide_values(text, &r.secrets, REDACTED)),
            &r.code_prefixes,
        ),
        None => hide_long_hex(&hide_digit_words(text)),
    };
    out = hide_account_ids(&out);
    hide_account_folders(&scrub_report_with(&out, homes), names)
}

/// The word after each of `prefixes` hidden when it reads as a code: [`MIN_CODE_CHARS`] or more
/// with a digit in it.
fn hide_codes(text: &str, prefixes: &[String]) -> String {
    let mut out = text.to_owned();
    for prefix in prefixes {
        let mut from = 0;
        while let Some(at) = out.get(from..).and_then(|rest| rest.find(prefix.as_str())) {
            let start = from + at + prefix.len();
            let end = out[start..]
                .find(char::is_whitespace)
                .map_or(out.len(), |n| start + n);
            if looks_like_code(&out[start..end]) {
                out.replace_range(start..end, REDACTED);
                from = start + REDACTED.len();
            } else {
                from = start;
            }
        }
    }
    out
}

fn looks_like_code(word: &str) -> bool {
    word.chars().count() >= MIN_CODE_CHARS && word.bytes().any(|b| b.is_ascii_digit())
}

/// Every whitespace-separated word that [`looks_like_code`] hidden: what a crash report keeps when
/// the registered secrets could not be read.
fn hide_digit_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word_start = None;
    for (i, c) in text.char_indices() {
        if c.is_whitespace() {
            if let Some(start) = word_start.take() {
                push_word(&mut out, &text[start..i]);
            }
            out.push(c);
        } else if word_start.is_none() {
            word_start = Some(i);
        }
    }
    if let Some(start) = word_start {
        push_word(&mut out, &text[start..]);
    }
    out
}

fn push_word(out: &mut String, word: &str) {
    out.push_str(if looks_like_code(word) { REDACTED } else { word });
}

/// Runs of [`MIN_KEY_HEX_DIGITS`] or more hex digits hidden: keys printed in hex.
fn hide_long_hex(text: &str) -> String {
    replace_runs(
        text,
        |c| c.is_ascii_hexdigit(),
        |run| (run.len() >= MIN_KEY_HEX_DIGITS).then_some(REDACTED),
    )
}

/// Platform account ids hidden: a run of exactly 17 digits starting `7656119`.
fn hide_account_ids(text: &str) -> String {
    replace_runs(
        text,
        |c| c.is_ascii_digit(),
        |run| (run.len() == 17 && run.starts_with("7656119")).then_some(REDACTED_ACCOUNT_ID),
    )
}

/// `text` with each maximal run of chars matching `member` replaced by what `replace` gives for
/// it (or kept).
fn replace_runs(
    text: &str,
    member: impl Fn(char) -> bool,
    replace: impl Fn(&str) -> Option<&'static str>,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run_start = None;
    for (i, c) in text.char_indices() {
        if member(c) {
            run_start.get_or_insert(i);
        } else {
            if let Some(start) = run_start.take() {
                let run = &text[start..i];
                out.push_str(replace(run).unwrap_or(run));
            }
            out.push(c);
        }
    }
    if let Some(start) = run_start {
        let run = &text[start..];
        out.push_str(replace(run).unwrap_or(run));
    }
    out
}

/// The account names of this user: the login name (`USER`, `USERNAME`, `LOGNAME`) and the last
/// folder of the home folder (`HOME`, `USERPROFILE`), read once. Names shorter than two
/// characters and common folder names (`home`, `users`, `data`, ...) are left out, so hiding them
/// never hides an ordinary path. Call it once at start-up so a crash never reads the environment.
#[must_use]
pub fn account_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = Vec::new();
        for var in ["USER", "USERNAME", "LOGNAME"] {
            if let Ok(name) = crate::brand::env_var(var) {
                names.push(name);
            }
        }
        for var in ["HOME", "USERPROFILE"] {
            if let Ok(home) = crate::brand::env_var(var)
                && let Some(last) = home.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()
            {
                names.push(last.to_owned());
            }
        }
        account_name_list(names)
    })
}

/// `names` without the ones too short or too common to hide, each once (any ASCII case), longest
/// first.
fn account_name_list(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim().to_owned();
        let common = COMMON_FOLDERS.contains(&name.to_ascii_lowercase().as_str());
        if name.chars().count() >= 2
            && !common
            && !name.contains(['/', '\\', ':'])
            && !out.iter().any(|n| n.eq_ignore_ascii_case(&name))
        {
            out.push(name);
        }
    }
    out.sort_by_key(|n| std::cmp::Reverse(n.len()));
    out
}

/// `text` with every whole path folder named one of `names` replaced by [`REDACTED_USER`]: the
/// name follows a `/` or `\` and ends the path or is followed by a separator or a character that
/// cannot continue a folder name (`/mnt/ann/Games`, `D:\Users\ann\`). The name inside a longer
/// word (`malice`, `/x/annabel`, `/x/ann.bak`) stays. A Windows spelling (after a `\`, or in a
/// path that starts with a drive letter or `\\`) matches in any ASCII case, as Windows compares
/// paths; any other spelling matches the name's exact case.
#[must_use]
pub fn hide_account_folders(text: &str, names: &[String]) -> String {
    let mut out = text.to_owned();
    for name in names {
        if !name.is_empty() {
            out = hide_folder(&out, name);
        }
    }
    out
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

fn hide_folder(text: &str, name: &str) -> String {
    // ASCII lower-casing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let wanted = name.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut from) = (0, 0);
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find(&wanted)) {
        let start = from + at;
        let end = start + wanted.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let whole = before.is_some_and(is_separator)
            && after.is_none_or(|c| is_separator(c) || !(c.is_alphanumeric() || "-_.~$".contains(c)));
        let case_ok = &text[start..end] == name || windows_spelling(text, start);
        if whole && case_ok {
            out.push_str(&text[copied..start]);
            out.push_str(REDACTED_USER);
            copied = end;
        }
        from = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Whether the folder name at `at` sits in a Windows path: right after a `\`, or in a path
/// (the run of text since the last whitespace or quote) that starts with a drive letter or `\\`.
fn windows_spelling(text: &str, at: usize) -> bool {
    let head = &text[..at];
    if head.ends_with('\\') {
        return true;
    }
    let path_start = head
        .rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '[' | '<' | '='))
        .map_or(0, |i| i + 1);
    let path = &head.as_bytes()[path_start..];
    (path.len() >= 2 && path[0].is_ascii_alphabetic() && path[1] == b':') || path.starts_with(b"\\\\")
}

/// Command-line arguments as one line for a report: the value of each of `secret_flags`
/// (`--password v` and `--password=v`) becomes `[redacted]`, then the line is [`scrub_crash`]ed.
#[must_use]
pub fn scrub_args(args: &[String], secret_flags: &[&str]) -> String {
    let mut out = Vec::with_capacity(args.len());
    let mut hide_next = false;
    for arg in args {
        if hide_next {
            out.push(REDACTED.to_owned());
            hide_next = false;
        } else if let Some((flag, _)) = arg.split_once('=')
            && secret_flags.contains(&flag)
        {
            out.push(format!("{flag}={REDACTED}"));
        } else {
            hide_next = secret_flags.contains(&arg.as_str());
            out.push(arg.clone());
        }
    }
    scrub_crash(&out.join(" "))
}

/// A TOML or RON settings file for a report: the value of every key that names a secret
/// (`password`, `token`, `api_key`, `relay_key`, `signing_key_hex`, `webhook_url`, ...) becomes
/// `"[redacted]"`, whether it is written `key = value` or `key: value`, sits in an inline table or
/// a RON struct, or runs over several lines (a triple-quoted string, an array, a table, a RON
/// struct or string). Comments and every other key stay. Then `home` (when given) becomes `~`, and
/// the text is [`scrub_log`]ged.
#[must_use]
pub fn scrub_settings(text: &str, home: Option<&str>) -> String {
    log_snapshot().scrub_settings(text, home)
}

/// Where a secret value that runs past its line stands at a line end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ValueState {
    /// Open `[`, `{` and `(` inside the value.
    depth: u32,
    /// The string the value is inside, if any.
    open: Open,
}

/// A string a scan is inside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    /// Not in a string.
    None,
    /// A `"` or `'` string.
    Quote(char),
    /// A `"""` or `'''` string.
    Triple(char),
    /// A RON raw string, `r` and this many `#` before its `"`.
    Raw(usize),
}

/// How a scan of a secret value ends on a line.
enum Scan {
    /// The value ends before this char index; the rest of the line is ordinary text.
    Ended(usize),
    /// The value goes on past the line end.
    Continues(ValueState),
}

fn hide_settings_secrets(text: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut skip: Option<ValueState> = None;
    for line in text.lines() {
        let chars: Vec<char> = line.chars().collect();
        let Some(state) = skip.take() else {
            let (clean, next) = line_without_secrets(&chars, 0);
            skip = next;
            out.push(clean);
            continue;
        };
        match scan_value(&chars, 0, state) {
            Scan::Continues(next) => skip = Some(next),
            Scan::Ended(end) => {
                // What follows the value's last line (`),`, `, port = 1 }`) closes the line that
                // held its key.
                let (rest, next) = line_without_secrets(&chars, end);
                skip = next;
                if !rest.trim().is_empty() {
                    match out.last_mut() {
                        Some(last) => last.push_str(rest.trim()),
                        None => out.push(rest),
                    }
                }
            }
        }
    }
    let mut joined = out.join("\n");
    if text.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// The `#` count of a RON raw string starting at `i` (`r"`, `r#"`, `r##"`), when one starts there.
fn raw_string_at(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'r') || (i > 0 && is_word_char(chars[i - 1])) {
        return None;
    }
    let hashes = chars[i + 1..].iter().take_while(|&&c| c == '#').count();
    (chars.get(i + 1 + hashes) == Some(&'"')).then_some(hashes)
}

fn starts_with_at(chars: &[char], i: usize, pat: &str) -> bool {
    (i..).zip(pat.chars()).all(|(at, p)| chars.get(at) == Some(&p))
}

/// The first char index at or after `from` that is not whitespace.
fn skip_space(chars: &[char], from: usize) -> usize {
    let mut i = from;
    while chars.get(i).is_some_and(|c| c.is_whitespace()) {
        i += 1;
    }
    i
}

/// `chars[from..]` with every secret key's value replaced, and the state of a value that runs on
/// past the line end.
fn line_without_secrets(chars: &[char], from: usize) -> (String, Option<ValueState>) {
    let mut out = String::with_capacity(chars.len());
    let mut i = from;
    while i < chars.len() {
        let c = chars[i];
        let comment = c == '#' || (c == '/' && chars.get(i + 1) == Some(&'/'));
        if comment {
            out.extend(&chars[i..]);
            break;
        }
        if let Some(hashes) = raw_string_at(chars, i) {
            // A raw string's own `#`s are not a comment.
            let end = raw_string_end(chars, i + 2 + hashes, hashes).unwrap_or(chars.len());
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        if c == '"' || c == '\'' {
            let close = string_end(chars, i + 1, c);
            if let Some(close) = close
                && let Some(sep) = key_separator(chars, close + 1)
                && settings_secret_key(&chars[i + 1..close].iter().collect::<String>())
            {
                let (end, next) = replace_value(chars, i, sep, &mut out);
                if next.is_some() {
                    return (out, next);
                }
                i = end;
                continue;
            }
            let end = close.map_or(chars.len(), |close| close + 1);
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        if is_word_char(c) {
            let start = i;
            while i < chars.len() && (is_word_char(chars[i]) || chars[i] == '.') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            if let Some(sep) = key_separator(chars, i)
                && settings_secret_key(&word)
            {
                let (end, next) = replace_value(chars, start, sep, &mut out);
                if next.is_some() {
                    return (out, next);
                }
                i = end;
            } else {
                out.push_str(&word);
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    (out, None)
}

/// The index of the `=` or `:` that follows a key ending at `from` (spaces allowed before it).
/// A `::` path separator is not one.
fn key_separator(chars: &[char], from: usize) -> Option<usize> {
    let at = skip_space(chars, from);
    match chars.get(at) {
        Some('=') if chars.get(at + 1) != Some(&'=') => Some(at),
        Some(':') if chars.get(at + 1) != Some(&':') => Some(at),
        _ => None,
    }
}

/// Writes the key from `key_start` through its separator at `sep` and `"[redacted]"` in place of
/// its value; returns where the value ends on this line, or its state when it goes on.
fn replace_value(
    chars: &[char],
    key_start: usize,
    sep: usize,
    out: &mut String,
) -> (usize, Option<ValueState>) {
    out.extend(&chars[key_start..=sep]);
    out.push_str(" \"");
    out.push_str(REDACTED);
    out.push('"');
    let start = skip_space(chars, sep + 1);
    let state = ValueState {
        depth: 0,
        open: Open::None,
    };
    match scan_value(chars, start, state) {
        Scan::Ended(mut end) => {
            // Spaces before a comment or a `,` belong to the text after the value.
            while end > start && chars[end - 1].is_whitespace() {
                end -= 1;
            }
            (end, None)
        }
        Scan::Continues(next) => (chars.len(), Some(next)),
    }
}

/// The index of the quote that closes a `q` string whose body starts at `from` on this line.
/// A `\` escapes the next char in a `"` string.
fn string_end(chars: &[char], from: usize, q: char) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' && q == '"' {
            i += 2;
            continue;
        }
        if chars[i] == q {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The index just past the `"` and `hashes` `#`s that close a raw string whose body starts at
/// `from` on this line.
fn raw_string_end(chars: &[char], from: usize, hashes: usize) -> Option<usize> {
    (from..chars.len()).find_map(|i| {
        (chars[i] == '"' && chars[i + 1..].iter().take(hashes).filter(|&&c| c == '#').count() == hashes)
            .then_some(i + 1 + hashes)
    })
}

/// Scans a secret value from `from` in `state`: where it ends on this line (a `,` or a closing
/// bracket of the enclosing table or struct, a comment, or the line end), or its state at the line
/// end when a string or bracket is still open.
fn scan_value(chars: &[char], from: usize, mut state: ValueState) -> Scan {
    let mut i = from;
    while i < chars.len() {
        let c = chars[i];
        match state.open {
            Open::Quote(q) => {
                if c == '\\' && q == '"' {
                    i += 2;
                    continue;
                }
                if c == q {
                    state.open = Open::None;
                }
                i += 1;
            }
            Open::Triple(q) => {
                if c == '\\' && q == '"' {
                    i += 2;
                    continue;
                }
                if c == q && chars.get(i + 1) == Some(&q) && chars.get(i + 2) == Some(&q) {
                    state.open = Open::None;
                    i += 3;
                } else {
                    i += 1;
                }
            }
            Open::Raw(hashes) => match raw_string_end(chars, i, hashes) {
                Some(end) => {
                    state.open = Open::None;
                    i = end;
                }
                None => i = chars.len(),
            },
            Open::None => {
                if starts_with_at(chars, i, "\"\"\"") || starts_with_at(chars, i, "'''") {
                    state.open = Open::Triple(c);
                    i += 3;
                    continue;
                }
                if let Some(hashes) = raw_string_at(chars, i) {
                    state.open = Open::Raw(hashes);
                    i += 2 + hashes;
                    continue;
                }
                let comment = c == '#' || (c == '/' && chars.get(i + 1) == Some(&'/'));
                match c {
                    _ if comment && state.depth == 0 => return Scan::Ended(i),
                    // A comment inside an open array or struct runs to the line end.
                    _ if comment => break,
                    '"' | '\'' => state.open = Open::Quote(c),
                    '[' | '{' | '(' => state.depth += 1,
                    ']' | '}' | ')' if state.depth == 0 => return Scan::Ended(i),
                    ']' | '}' | ')' => state.depth -= 1,
                    ',' if state.depth == 0 => return Scan::Ended(i),
                    _ => {}
                }
                i += 1;
            }
        }
    }
    // A `'` string never spans lines (a TOML literal string, a RON char).
    if state.open == Open::Quote('\'') {
        state.open = Open::None;
    }
    if state.depth == 0 && state.open == Open::None {
        Scan::Ended(chars.len())
    } else {
        Scan::Continues(state)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::*;

    fn local(secrets: &[&str], prefixes: &[&str]) -> Registry {
        Registry {
            secrets: secrets.iter().map(|s| (*s).to_owned()).collect(),
            code_prefixes: prefixes.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn scrub_log_with(text: &str, registry: &RwLock<Registry>) -> String {
        let snapshot = read(registry).clone();
        pipeline(text, Some(&snapshot), &[], &[])
    }

    fn scrub_crash_with(text: &str, registry: &RwLock<Registry>) -> String {
        let snapshot = snapshot_with(registry, SNAPSHOT_WAIT);
        let mut out = pipeline(text, snapshot.as_ref(), &[], &[]);
        if snapshot.is_none() {
            push_busy_line(&mut out);
        }
        out
    }

    /// The crash scrub fails closed while this thread holds the registry; an ordinary log scrub
    /// on another thread waits for the registry, so it sees a secret added before the release.
    #[test]
    fn ordinary_logs_wait_for_secrets_while_crash_scrubbing_never_blocks() {
        let registry = RwLock::new(Registry::new());
        let started = Barrier::new(2);
        std::thread::scope(|scope| {
            let mut writer = write(&registry);
            let crash = scrub_crash_with("event pending-secret-0123456789 retained", &registry);
            assert_eq!(crash, format!("event {REDACTED} retained\n{REGISTRY_BUSY}"));
            let reader = scope.spawn(|| {
                started.wait();
                scrub_log_with("event pending-secret retained", &registry)
            });
            started.wait();
            // The reader cannot read the registry before `writer` drops, which is after the push.
            writer.secrets.push("pending-secret".into());
            drop(writer);
            let logged = reader.join().expect("reader thread");
            assert_eq!(logged, "event [redacted] retained");
        });
    }

    /// A crash scrub on one thread returns while another thread holds the registry, and once the
    /// holder is done a scrub reads every secret it added.
    #[test]
    fn a_crash_report_returns_while_another_thread_holds_the_registry() {
        let registry = Arc::new(RwLock::new(local(&["seat-token-9"], &[])));
        let held = Arc::new(Barrier::new(2));
        let checked = Arc::new(Barrier::new(2));
        let holder = {
            let (registry, held, checked) = (registry.clone(), held.clone(), checked.clone());
            std::thread::spawn(move || {
                let mut secrets = write(&registry);
                held.wait();
                checked.wait();
                secrets.secrets.push("pw-late".into());
            })
        };
        held.wait();
        let busy = scrub_crash_with("message: seat-token-9 and pw-late", &registry);
        checked.wait();
        holder.join().expect("holder thread");
        assert!(busy.ends_with(REGISTRY_BUSY), "{busy}");
        assert_eq!(
            scrub_crash_with("message: seat-token-9 and pw-late", &registry),
            "message: [redacted] and [redacted]"
        );
    }

    /// A registry poisoned by a panic while it was held is still read in full.
    #[test]
    fn a_poisoned_registry_is_still_read() {
        let registry = Arc::new(RwLock::new(local(&["poison-secret"], &[])));
        let r = registry.clone();
        let panicked = std::thread::spawn(move || {
            let _guard = r.write();
            panic!("panic while holding the registry");
        })
        .join();
        assert!(panicked.is_err());
        assert!(registry.is_poisoned());
        assert_eq!(scrub_crash_with("a poison-secret b", &registry), "a [redacted] b");
        assert_eq!(scrub_log_with("a poison-secret b", &registry), "a [redacted] b");
    }

    #[test]
    fn short_and_blank_values_are_not_secrets_and_longer_secrets_go_first() {
        add_secret("   ");
        add_secret("ab1");
        add_secret(" zq-reg-secret-long ");
        add_secret("zq-reg-secret");
        add_secret("zq-reg-secret");
        let secrets = registered_secrets();
        assert!(
            !secrets
                .iter()
                .any(|s| s.trim().chars().count() < MIN_SECRET_CHARS)
        );
        assert_eq!(secrets.iter().filter(|s| *s == "zq-reg-secret").count(), 1);
        let long = secrets.iter().position(|s| s == "zq-reg-secret-long");
        let short = secrets.iter().position(|s| s == "zq-reg-secret");
        assert!(long.is_some() && long < short, "{secrets:?}");
        assert_eq!(
            scrub_log("x zq-reg-secret-long y zq-reg-secret ab1"),
            "x [redacted] y [redacted] ab1"
        );
    }

    #[test]
    fn registered_code_prefixes_hide_the_code_after_them() {
        set_code_prefixes(&["zq-invite "]);
        assert_eq!(
            scrub_log("zq-invite QX7-93KD-22LM-0 then zq-invite short1"),
            "zq-invite [redacted] then zq-invite short1"
        );
    }

    #[test]
    fn settings_keys_passwords_and_tokens_are_hidden() {
        let text = scrub_settings(
            "[network]\nname = \"Ann\"\nrelay_key = \"abc123\"\npassword = \"pw\"\nseat_token = 77\n",
            None,
        );
        assert!(text.contains("name = \"Ann\""), "{text}");
        for hidden in ["abc123", "\"pw\"", "77"] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
        assert_eq!(text.matches(REDACTED).count(), 3, "{text}");
    }

    /// A parse error quotes the settings line it refused: the registered key in it is hidden,
    /// and the rest of the error stays.
    #[test]
    fn a_quoted_settings_error_line_loses_its_registered_secret() {
        let registry = RwLock::new(local(&["12 34 56 78"], &[]));
        let text = scrub_log_with(
            "TOML parse error\n2 | relay_key = 12 34 56 78\n  |             ^^",
            &registry,
        );
        assert_eq!(
            text,
            "TOML parse error\n2 | relay_key = [redacted]\n  |             ^^"
        );
    }

    #[test]
    fn flag_values_are_hidden() {
        let line: Vec<String> = [
            "map",
            "--relay-key",
            "k1",
            "--join=c0de",
            "--password-file",
            "/x/pw",
            "--lan",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            scrub_args(&line, &["--relay-key", "--password-file", "--join"]),
            "map --relay-key [redacted] --join=[redacted] --password-file [redacted] --lan"
        );
    }

    #[test]
    fn the_account_name_is_hidden_as_a_folder_and_nowhere_else() {
        let names = account_name_list(vec![
            "ann".into(),
            "Ann".into(),
            "home".into(),
            "x".into(),
            "deck".into(),
        ]);
        assert_eq!(names, ["deck", "ann"]);
        let text = hide_account_folders(
            "install /mnt/ann/Games/Library\nD:\\Users\\ANN\\partner-game\nmount /srv/ann\nplayer anna \
             said ann /anna/x /ann.bak /x/ann-2 /x/malice",
            &names,
        );
        assert_eq!(
            text,
            "install /mnt/[user]/Games/Library\nD:\\Users\\[user]\\partner-game\nmount /srv/[user]\nplayer \
             anna said ann /anna/x /ann.bak /x/ann-2 /x/malice"
        );
    }

    /// The whole-folder boundaries: the name needs a separator before it (a relative path from
    /// the home folder stays) and a separator, the end of the path or a word break after it;
    /// `~`, `.` or a longer folder name makes it part of another name, which stays.
    #[test]
    fn the_account_name_hides_only_as_a_whole_folder() {
        let names = account_name_list(vec!["zq".to_owned()]);
        let text = "load zq/maps and player zq\nkeep /x/zq~1 /x/zq.bak /x/annazq /xzq\nhide /mnt/zq \
                    /mnt/zq/ D:\\Users\\zq\\";
        assert_eq!(
            hide_account_folders(text, &names),
            "load zq/maps and player zq\nkeep /x/zq~1 /x/zq.bak /x/annazq /xzq\nhide /mnt/[user] \
             /mnt/[user]/ D:\\Users\\[user]\\"
        );
        let alice = account_name_list(vec!["alice".to_owned()]);
        assert_eq!(
            hide_account_folders("/x/malice /home/alice/x", &alice),
            "/x/malice /home/[user]/x"
        );
    }

    /// Windows spellings compare without ASCII case; any other path keeps the name's case.
    #[test]
    fn only_windows_spellings_ignore_case() {
        let names = account_name_list(vec!["ann".to_owned()]);
        assert_eq!(
            hide_account_folders("C:/USERS/ANN/x d:\\x\\Ann \\\\srv\\ANN\\y /mnt/ANN/z", &names),
            "C:/USERS/[user]/x d:\\x\\[user] \\\\srv\\[user]\\y /mnt/ANN/z"
        );
    }

    /// Sixty-four hex digits are a key and hide; sixty-three are one short of a key and stay.
    #[test]
    fn exactly_sixty_four_hex_digits_hide_and_sixty_three_stay() {
        let sixty_three = format!("{}c", "ab".repeat(31));
        let sixty_four = "ab".repeat(32);
        let line = format!("{sixty_three} {sixty_four}");
        assert_eq!(hide_long_hex(&line), format!("{sixty_three} {REDACTED}"));
    }

    #[test]
    fn printed_codes_and_long_hex_are_hidden() {
        let registry = RwLock::new(local(&[], &["join code ", "room code ", "joining "]));
        let hex = "ab".repeat(32);
        let text = scrub_log_with(
            &format!(
                "join code QX7-93KD-22LM relay r.example:7800\nroom code 9ZZZZZZZZZZZ1\nlistening key {hex}\nhash 00ff00ff00ff00ff\njoining public room 7"
            ),
            &registry,
        );
        for hidden in ["QX7-93KD-22LM", "9ZZZZZZZZZZZ1", hex.as_str()] {
            assert!(!text.contains(hidden), "{hidden} in {text}");
        }
        for kept in [
            "relay r.example:7800",
            "hash 00ff00ff00ff00ff",
            "joining public room 7",
        ] {
            assert!(text.contains(kept), "{kept} not in {text}");
        }
    }

    #[test]
    fn platform_account_ids_are_hidden() {
        assert_eq!(
            hide_account_ids("id 76561190000000000 n 765611900000000001 t 12345678901234567"),
            "id [account-id] n 765611900000000001 t 12345678901234567"
        );
    }

    /// With the registry unreadable, every long word with a digit goes, and so do hex keys
    /// without a digit.
    #[test]
    fn a_failed_snapshot_hides_every_word_that_could_be_a_secret() {
        let hex = "ab".repeat(32);
        let out = pipeline(
            &format!("session s3cr3t-session-abc key {hex}\nframe 12 short1"),
            None,
            &[],
            &[],
        );
        assert_eq!(out, "session [redacted] key [redacted]\nframe 12 short1");
    }

    #[test]
    fn plain_secret_lines_are_replaced_and_the_rest_kept() {
        let out = scrub_settings(
            "[network]\nname = \"Ann\"\nrelay_key = \"abc123\"\npassword = \"pw\"\nport = 7777\n",
            Some("/home/ada"),
        );
        assert!(
            out.contains("name = \"Ann\"") && out.contains("port = 7777"),
            "{out}"
        );
        for secret in ["abc123", "\"pw\""] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert_eq!(out.matches(REDACTED).count(), 2, "{out}");
    }

    #[test]
    fn inline_tables_quoted_keys_and_dotted_keys_are_covered() {
        let out = scrub_settings(
            "net = { name = \"Ann\", password = \"hunter2\", port = 1 }\n\"seat_token\" = 'sekrit'\nnetwork.api_key = \"k-1\"\n",
            Some("/home/ada"),
        );
        for secret in ["hunter2", "sekrit", "k-1"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(
            out.contains("name = \"Ann\"") && out.contains("port = 1 }"),
            "{out}"
        );
    }

    #[test]
    fn multi_line_secret_values_are_dropped_whole() {
        let out = scrub_settings(
            "token = [\n  \"one\",\n  \"two\",\n]\nsecret = \"\"\"\nline-a\nline-b\n\"\"\"\nafter = 1\n",
            Some("/home/ada"),
        );
        for secret in ["one", "two", "line-a", "line-b"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert_eq!(
            out,
            "token = \"[redacted]\"\nsecret = \"[redacted]\"\nafter = 1\n"
        );
    }

    /// A triple-quoted secret over three lines goes whole, and the key after it stays.
    #[test]
    fn a_triple_quoted_secret_over_three_lines_hides_and_the_next_key_stays() {
        let out = scrub_settings(
            "relay_key = \"\"\"first\nsecond\nthird\"\"\"\nnext_key_name = \"kept\"\n",
            None,
        );
        assert_eq!(out, "relay_key = \"[redacted]\"\nnext_key_name = \"kept\"\n");
    }

    #[test]
    fn a_secret_with_a_comment_and_look_alike_keys_are_handled() {
        let out = scrub_settings(
            "password = \"x\" # my pw\nkeyboard = \"bound\"\nmonkey = 2\n",
            Some("/home/ada"),
        );
        assert!(!out.contains("\"x\""), "{out}");
        assert!(out.contains("password = \"[redacted]\" # my pw"), "{out}");
        assert!(
            out.contains("keyboard = \"bound\"") && out.contains("monkey = 2"),
            "{out}"
        );
    }

    /// RON: `key: value`, a struct value over several lines, a raw string and a webhook.
    #[test]
    fn ron_settings_lose_their_secret_values() {
        let out = scrub_settings(
            "(\n    name: \"Ann\",\n    token: \"x\",\n    auth: (\n        api_key: Some(\"k\"),\n        nested: [1, 2],\n    ),\n    session_key: (\n        a: 1,\n    ),\n    webhook_url: r#\"https://hooks.example/#a\"#, // own\n    port: 7777,\n)\n",
            None,
        );
        assert_eq!(
            out,
            "(\n    name: \"Ann\",\n    token: \"[redacted]\",\n    auth: (\n        api_key: \"[redacted]\",\n        nested: [1, 2],\n    ),\n    session_key: \"[redacted]\",\n    webhook_url: \"[redacted]\", // own\n    port: 7777,\n)\n"
        );
    }

    #[test]
    fn signing_key_hex_and_a_bare_key_are_secrets_in_settings() {
        let out = scrub_settings("key = \"k1\"\nsigning_key_hex = \"cafe\"\nkey_count = 3\n", None);
        assert_eq!(
            out,
            "key = \"[redacted]\"\nsigning_key_hex = \"[redacted]\"\nkey_count = 3\n"
        );
    }

    #[test]
    fn the_home_folder_is_hidden_in_every_form_and_logs_lose_codes_and_keys() {
        let registry = RwLock::new(local(&[], &["join code "]));
        let hex = "ab".repeat(32);
        let text = format!(
            "cache /home/ada/.cache/x C:\\x\njoin code QX7-93KD-22LM\nkey {hex}\nmail ann@example.com password=hunter2 /home/adams\n"
        );
        let snapshot = read(&registry).clone();
        let out = pipeline(&text, Some(&snapshot), &home_spellings("/home/ada"), &[]);
        assert!(out.contains("~/.cache/x"), "{out}");
        assert!(out.contains("/home/adams"), "{out}");
        for secret in ["QX7-93KD-22LM", hex.as_str(), "ann@example.com", "hunter2"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
    }

    /// Two registered secrets that overlap in the text are both hidden whole, a secret that
    /// overlaps itself is hidden whole, and a registered value that occurs inside the
    /// `[redacted]` mark never splits a mark already written.
    #[test]
    fn overlapping_secrets_hide_whole_and_never_split_a_mark() {
        let registry = RwLock::new(local(&["token-abcd", "abcd-relay", "dact"], &[]));
        assert_eq!(
            scrub_log_with("x token-abcd-relay y", &registry),
            "x [redacted] y"
        );
        assert_eq!(
            scrub_crash_with("seen abcd-relay then token-abcd", &registry),
            "seen [redacted] then [redacted]"
        );
        let repeated = RwLock::new(local(&["zzzz"], &[]));
        assert_eq!(scrub_log_with("id zzzzz ok", &repeated), "id [redacted] ok");
    }

    /// A line scrubbed before already holds `[redacted]`; a registered value that occurs inside
    /// the mark (`dact` in `redacted`) leaves that mark whole and is still hidden elsewhere.
    #[test]
    fn a_short_secret_never_splits_a_mark_already_in_the_text() {
        let registry = RwLock::new(local(&["dact"], &[]));
        assert_eq!(
            scrub_log_with("already [redacted] then dact", &registry),
            "already [redacted] then [redacted]"
        );
    }

    /// A registered secret with a quote, a backslash, a line break and a control character is
    /// hidden as written, as `{:?}` prints it and as JSON prints it.
    #[test]
    fn escaped_forms_of_a_registered_secret_are_hidden() {
        let secret = "zq-esc\"pass\\word\nline-2\u{1}end";
        add_secret(secret);
        let json = serde_json::to_string(secret).expect("a string serializes");
        assert_eq!(scrub_log(&format!("raw {secret} end")), "raw [redacted] end");
        assert_eq!(
            scrub_log(&format!("panicked: {secret:?}")),
            "panicked: \"[redacted]\""
        );
        assert_eq!(
            scrub_crash(&format!("{{\"msg\":{json}}}")),
            "{\"msg\":\"[redacted]\"}"
        );
    }

    /// `scrub_report`, which unclean-session reports, agent log triage results and log-sharing
    /// errors go through, hides a secret the game registered.
    #[test]
    fn scrub_report_hides_registered_secrets() {
        add_secret("zq-report-secret-5");
        assert_eq!(
            crate::privacy::scrub_report("session zq-report-secret-5 dropped"),
            "session [redacted] dropped"
        );
    }
}
