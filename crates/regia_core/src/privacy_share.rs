// SPDX-License-Identifier: MPL-2.0
//! The strict scrub for text a user copies to other people (ADR-16852): a system-information
//! block, a bug report.
//!
//! A log that stays on the machine keeps its paths, because they help to find a problem. Text that
//! is made to be shared does not need them: [`ShareNames`] hides every absolute path, not only the
//! home folder, and the account, computer and project names wherever they stand as words.

use std::path::Path;

use super::{REDACTED_USER, home_spellings, scrub_log, scrub_with};

/// What stands in for an absolute path.
pub const HIDDEN_PATH: &str = "[path]";
/// What stands in for this computer's name.
pub const HIDDEN_HOST: &str = "[host]";
/// What stands in for the open project's name.
pub const HIDDEN_PROJECT: &str = "[project]";

/// Every mark [`ShareNames::hide`] writes: a name equal to a mark's word must not split it.
const MARKS: [&str; 4] = [HIDDEN_PATH, HIDDEN_HOST, HIDDEN_PROJECT, REDACTED_USER];

/// The fewest bytes a name needs to be hidden as a word of its own. A shorter one is hidden only
/// right after a path separator.
const MIN_WORD_BYTES: usize = 3;

/// How many words after a space still belong to a path when one of them holds a separator
/// (`/srv/My New Game/a.png`).
const MAX_SPACED_WORDS: usize = 3;

/// Names that are ordinary words, so hiding them everywhere would damage the text and tell nobody
/// anything. They are hidden only right after a path separator.
const COMMON_WORDS: [&str; 33] = [
    "admin",
    "administrator",
    "agent",
    "build",
    "builder",
    "ci",
    "desktop",
    "dev",
    "docker",
    "editor",
    "guest",
    "home",
    "host",
    "laptop",
    "linux",
    "local",
    "localhost",
    "mac",
    "nobody",
    "owner",
    "pc",
    "project",
    "regia",
    "root",
    "runner",
    "scene",
    "server",
    "system",
    "test",
    "tester",
    "user",
    "users",
    "windows",
];

/// The names [`Self::hide`] and [`Self::hide_log_line`] take out of a text, besides every absolute
/// path.
#[derive(Clone, Default)]
pub struct ShareNames {
    /// Folders replaced before the general path search, so a folder name with spaces goes whole:
    /// the home and project folders in every spelling, longest first.
    folders: Vec<String>,
    /// `(name, mark)`, longest name first.
    names: Vec<(String, &'static str)>,
}

/// Counts only: the names themselves are what must not reach a log.
impl std::fmt::Debug for ShareNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShareNames")
            .field("folders", &self.folders.len())
            .field("names", &self.names.len())
            .finish()
    }
}

impl ShareNames {
    /// No names: only absolute paths are hidden.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The home folder, account names and computer names of this machine, read from the
    /// environment and the system files that hold them.
    #[must_use]
    pub fn of_machine() -> Self {
        let mut names = Self::new();
        for var in ["HOME", "USERPROFILE"] {
            if let Ok(home) = crate::brand::env_var(var) {
                names = names.with_home(&home);
            }
        }
        for var in ["USER", "USERNAME", "LOGNAME"] {
            if let Ok(name) = crate::brand::env_var(var) {
                names = names.with_user(&name);
            }
        }
        for name in host_names() {
            names = names.with_host(&name);
        }
        names
    }

    /// Also hides the home folder `home` and its last folder name, which is the account name on
    /// most systems.
    #[must_use]
    pub fn with_home(mut self, home: &str) -> Self {
        self.add_folder(home);
        if let Some(name) = home.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next() {
            self.add_name(name, REDACTED_USER);
        }
        self
    }

    /// Also hides the account name `name`.
    #[must_use]
    pub fn with_user(mut self, name: &str) -> Self {
        self.add_name(name, REDACTED_USER);
        self
    }

    /// Also hides the computer name `name`, whole and up to its first dot.
    #[must_use]
    pub fn with_host(mut self, name: &str) -> Self {
        self.add_name(name, HIDDEN_HOST);
        if let Some((short, _)) = name.split_once('.') {
            self.add_name(short, HIDDEN_HOST);
        }
        self
    }

    /// Also hides the project folder `root` (as given and with its links resolved) and its folder
    /// name.
    #[must_use]
    pub fn with_project_root(mut self, root: &Path) -> Self {
        let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        for folder in [root, resolved.as_path()] {
            // Not `is_absolute`: on Windows that needs a drive, and `\srv\game` is a full folder too.
            if folder.has_root() {
                let text = folder.to_string_lossy();
                self.add_folder(text.strip_prefix(r"\\?\").unwrap_or(&text));
            }
            if let Some(name) = folder.file_name() {
                self.add_name(&name.to_string_lossy(), HIDDEN_PROJECT);
            }
        }
        self
    }

    /// Also hides the project name `name` (the one its manifest gives it).
    #[must_use]
    pub fn with_project_name(mut self, name: &str) -> Self {
        self.add_name(name, HIDDEN_PROJECT);
        self
    }

    fn add_folder(&mut self, folder: &str) {
        self.folders.extend(home_spellings(folder));
        self.folders
            .sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        self.folders.dedup();
    }

    fn add_name(&mut self, name: &str, mark: &'static str) {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || name.contains(['/', '\\']) || self.names.iter().any(|(n, _)| *n == name) {
            return;
        }
        self.names.push((name, mark));
        self.names.sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    }

    /// `text` with every absolute path replaced by [`HIDDEN_PATH`] and every known name, as a whole
    /// word in any ASCII case, by its mark. A path relative to the project stays, and so does a web
    /// address.
    #[must_use]
    pub fn hide(&self, text: &str) -> String {
        let shortened = scrub_with(text, &self.folders);
        // A `~` of the text's own can mean "about"; one the step above wrote is a folder.
        let lone_tilde = matches!(shortened, std::borrow::Cow::Owned(_));
        let mut out = hide_paths(&shortened, lone_tilde);
        for (name, mark) in &self.names {
            out = hide_name(&out, name, mark);
        }
        out
    }

    /// [`Self::hide`] for a log line: first the scrub every shared log gets ([`scrub_log`]:
    /// registered secrets, keys, tokens, email addresses, local network addresses).
    #[must_use]
    pub fn hide_log_line(&self, line: &str) -> String {
        self.hide(&scrub_log(line))
    }
}

/// The names this computer goes by.
fn host_names() -> Vec<String> {
    let mut names: Vec<String> = ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .filter_map(|var| crate::brand::env_var(var).ok())
        .collect();
    #[cfg(any(target_os = "linux", target_os = "android"))]
    names.extend(
        ["/proc/sys/kernel/hostname", "/etc/hostname"]
            .iter()
            .filter_map(|file| std::fs::read_to_string(file).ok()),
    );
    // Neither exports the name in a variable or a file.
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    names.extend(
        std::process::Command::new("/bin/hostname")
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned()),
    );
    for name in &mut names {
        *name = name.trim().to_owned();
    }
    names.retain(|name| !name.is_empty());
    names
}

/// Whether `c` continues a word.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || !c.is_ascii()
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

/// `text` with every whole word `name` (lower case) replaced by `mark`.
fn hide_name(text: &str, name: &str, mark: &str) -> String {
    // ASCII lower-casing keeps every byte offset.
    let lower = text.to_ascii_lowercase();
    let after_separator_only = name.len() < MIN_WORD_BYTES || COMMON_WORDS.contains(&name);
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut from) = (0, 0);
    while let Some(at) = lower.get(from..).and_then(|rest| rest.find(name)) {
        let (start, end) = (from + at, from + at + name.len());
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        let starts = if after_separator_only {
            before.is_some_and(is_separator)
        } else {
            !before.is_some_and(is_word)
        };
        // A mark written before stays whole.
        let in_mark = start > 0
            && lower
                .get(start - 1..end + 1)
                .is_some_and(|around| MARKS.contains(&around));
        if starts && !after.is_some_and(is_word) && !in_mark {
            out.push_str(&text[copied..start]);
            out.push_str(mark);
            copied = end;
        }
        from = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// `text` with every absolute path replaced by [`HIDDEN_PATH`]. `lone_tilde`: a `~` that stands
/// alone is a folder too.
fn hide_paths(text: &str, lone_tilde: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let before = text[..at].chars().next_back();
        if let Some(end) = web_address_end(text, at) {
            out.push_str(&text[at..end]);
            at = end;
        } else if starts_path(before, &text[at..], lone_tilde) {
            out.push_str(HIDDEN_PATH);
            at = path_end(text, at, before);
        } else {
            out.push(c);
            at += c.len_utf8();
        }
    }
    out
}

/// The end of the web address whose `//` starts at `at`: up to white space, a quote or its query,
/// where a path can be a value. `None` when no address starts here; `file://` is a path.
fn web_address_end(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    if !rest.starts_with("//") {
        return None;
    }
    let head = text[..at].strip_suffix(':')?;
    let scheme = head
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .map_or(head, |i| &head[i..])
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    if scheme.len() < 2 || scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '?' | '#'))
        .unwrap_or(rest.len());
    Some(at + end)
}

/// Whether an absolute path starts at the start of `rest`, after the character `before`.
fn starts_path(before: Option<char>, rest: &str, lone_tilde: bool) -> bool {
    let bytes = rest.as_bytes();
    let encoded = |b: &[u8]| {
        b.len() >= 3
            && b[0] == b'%'
            && (b[1..3].eq_ignore_ascii_case(b"2f") || b[1..3].eq_ignore_ascii_case(b"5c"))
    };
    if encoded(bytes) {
        return true;
    }
    if before.is_some_and(is_word) {
        return false;
    }
    // `C:\x`, `C:/x`, and `C%3A%5Cx` in an address.
    if bytes[0].is_ascii_alphabetic() {
        let drive = bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\');
        let drive_encoded =
            bytes.len() >= 7 && bytes[1..4].eq_ignore_ascii_case(b"%3a") && encoded(&bytes[4..]);
        return drive || drive_encoded;
    }
    // Inside a path that is relative (`./x`, `[user]/x`) or a closing tag (`</b>`).
    if before.is_some_and(|c| matches!(c, '.' | ')' | ']' | '}' | '~' | '*' | '/' | '\\' | '-')) {
        return false;
    }
    let first_of_name = |b: Option<&u8>| {
        b.is_some_and(|b| b.is_ascii_alphanumeric() || b"._~-$@%[{(+".contains(b) || *b >= 0x80)
    };
    match bytes[0] {
        b'~' => match bytes.get(1) {
            Some(b'/' | b'\\') => true,
            _ => lone_tilde && !first_of_name(bytes.get(1)),
        },
        b'/' => {
            let name = rest.trim_start_matches('/');
            let closing_tag = before == Some('<')
                && name
                    .find('>')
                    .is_some_and(|end| !name[..end].contains(['/', ' ']));
            first_of_name(name.as_bytes().first()) && !closing_tag
        }
        b'\\' => {
            // One backslash alone is an escape (`\n`); a path has another separator.
            let name = rest.trim_start_matches(['\\', '/']);
            let word = name.split(char::is_whitespace).next().unwrap_or("");
            first_of_name(name.as_bytes().first()) && (rest.starts_with(r"\\") || word.contains(is_separator))
        }
        _ => false,
    }
}

/// Where the path that starts at `at` ends. In quotes it runs to the closing quote. Otherwise it
/// ends at white space, unless one of the next words holds a separator: then the path has a folder
/// name with spaces in it. Closing punctuation is not part of the path.
fn path_end(text: &str, at: usize, before: Option<char>) -> usize {
    let line_end = text[at..].find(['\n', '\r']).map_or(text.len(), |n| at + n);
    let line = &text[at..line_end];
    let quote = match before {
        Some(c @ ('"' | '\'' | '`')) => Some(c),
        Some('\u{201c}') => Some('\u{201d}'),
        Some('\u{2018}') => Some('\u{2019}'),
        _ => None,
    };
    if let Some(end) = quote.and_then(|quote| line.find(quote)) {
        return at + end;
    }
    let word_end = |from: usize| {
        line[from..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '`' | '<' | '>' | '|'))
            .map_or(line.len(), |n| from + n)
    };
    let mut end = word_end(0);
    'extend: while line[end..].starts_with(' ') && !line[..end].ends_with([':', ';', ',', ')', '.']) {
        let mut word_start = end + 1;
        for _ in 0..MAX_SPACED_WORDS {
            let next = word_end(word_start);
            let word = &line[word_start..next];
            // A word that starts a path or an address of its own is found by itself.
            if word.is_empty() || word.contains("://") || starts_path(Some(' '), word, false) {
                break 'extend;
            }
            if word.contains(is_separator) {
                end = next;
                continue 'extend;
            }
            if !line[next..].starts_with(' ') {
                break 'extend;
            }
            word_start = next + 1;
        }
        break;
    }
    let path = &line[..end];
    let trimmed = path.trim_end_matches(['.', ',', ':', ';', '!', '?', ')', ']', '}', '\'']);
    // A path that is only a mark (`/[user]`) keeps its closing bracket inside.
    at + if trimmed.is_empty() { end } else { trimmed.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> ShareNames {
        ShareNames::new()
            .with_home("/data/people/annabel")
            .with_user("ann")
            .with_user("root")
            .with_host("quartz-9.example.lan")
            .with_project_name("Night Harbor")
            .with_project_root(Path::new("/srv/My New Game"))
    }

    #[test]
    fn absolute_paths_of_every_spelling_are_hidden() {
        for (text, expected) in [
            ("open /opt/x/y.png", "open [path]"),
            ("open /opt/x/y.png: not found", "open [path]: not found"),
            ("(/opt/x), then", "([path]), then"),
            ("file:///opt/x/y failed", "file:[path] failed"),
            (r"at C:\Users\bob\x.txt.", "at [path]."),
            (r"at d:/work/x", "at [path]"),
            (r#"{"p":"C:\\Users\\bob\\a b"}"#, r#"{"p":"[path]"}"#),
            (r"\\nas\share\x gone", "[path] gone"),
            (r"\Users\bob\x", "[path]"),
            ("path=/opt/x", "path=[path]"),
            ("?dir=%2Fopt%2Fx", "?dir=[path]"),
            ("?dir=C%3A%5Cx", "?dir=[path]"),
            ("~/x/y and more", "[path] and more"),
            (r#""/opt/a b/c d" x"#, r#""[path]" x"#),
            ("/opt/My Own Game/assets/a.png is missing", "[path] is missing"),
            ("/data/people/annabel", "[path]"),
            ("in /srv/My New Game", "in [path]"),
            ("/srv/My New Game/assets/a.png x", "[path] x"),
            ("two /opt/a /opt/b", "two [path] [path]"),
        ] {
            assert_eq!(names().hide(text), expected, "{text}");
        }
    }

    #[test]
    fn ordinary_text_stays() {
        for text in [
            "",
            "NVIDIA 610.43.02 (vulkan)",
            "Mesa 26.3.1 / LLVM 21",
            "3/4 done, 16:9, 1/2",
            "see https://example.com/docs/a?b=1 now",
            "shaders/pbr.wgsl:12: unused",
            "./x and ../y",
            "<b>bold</b>",
            r"line one\nline two",
            "about ~5 ms",
            "a // comment",
            "annabelle and rooted",
            "root cause",
        ] {
            assert_eq!(names().hide(text), text, "{text}");
        }
    }

    #[test]
    fn names_are_hidden_as_whole_words() {
        for (text, expected) in [
            ("by Annabel, ANN and ann.", "by [user], [user] and [user]."),
            ("on quartz-9", "on [host]"),
            ("on Quartz-9.example.lan:80", "on [host]:80"),
            ("save night harbor 2", "save [project] 2"),
            ("x My New Game y", "x [project] y"),
            ("users/root/x", "users/[user]/x"),
        ] {
            assert_eq!(names().hide(text), expected, "{text}");
        }
    }

    #[test]
    fn a_name_that_is_a_mark_does_not_split_marks() {
        let names = ShareNames::new().with_user("path").with_host("ann-pc");
        assert_eq!(names.hide("/opt/x on ann-pc"), "[path] on [host]");
        assert_eq!(names.hide("[ann-pc] ready"), "[[host]] ready");
    }

    #[test]
    fn a_log_line_also_loses_secrets_and_addresses() {
        let line = names().hide_log_line("password=hunter2 ann@example.com 192.168.1.4 /opt/x");
        for leak in ["hunter2", "example.com", "192.168", "/opt"] {
            assert!(!line.contains(leak), "{line}");
        }
    }

    #[test]
    fn debug_shows_no_name() {
        let text = format!("{:?}", names());
        assert!(!text.contains("annabel") && !text.contains("quartz"), "{text}");
    }

    #[test]
    fn this_machine_is_hidden() {
        let canary = regia_test_utils::no_path_canary::Canary::from_env();
        let machine = ShareNames::of_machine();
        let mut text = String::new();
        for var in [
            "HOME",
            "USERPROFILE",
            "USER",
            "USERNAME",
            "HOSTNAME",
            "COMPUTERNAME",
        ] {
            if let Ok(value) = std::env::var(var) {
                text.push_str(&format!("a {value} b\n"));
            }
        }
        // Common words (a user called `root`) stay by design; the canary has the same rule.
        canary.assert_clean("hidden text", machine.hide(&text));
    }
}
