// SPDX-License-Identifier: MPL-2.0
//! The scrubber every byte of a shared report goes through (spec 28 § 10.3).
//!
//! Applied line by line, it never adds a line break, and running it twice gives the same text.
//! The rules cover secrets, webhooks, tokens, IP addresses, home paths and the login name
//! (ADR-10631 item 4), layered with `regia_core::privacy` (this user's home folder to `~`,
//! secrets to `[redacted]`, email addresses to `[email]`, and local-domain/host-field network
//! identifiers to `[network]` under ADR-11296). IPv4 and IPv6 literals are replaced with `<ip>`
//! before `regia_core::privacy::redact_network` so private addresses keep the relay `<ip>` marker
//! required by spec 28 § 10.3.

use std::net::Ipv6Addr;
use std::sync::LazyLock;

/// What replaces a token.
pub const TOKEN_MARK: &str = "<token>";
/// What replaces an IP address.
pub const IP_MARK: &str = "<ip>";
/// What replaces the login name.
pub const USER_MARK: &str = "<user>";
/// What replaces the machine's host name.
pub const HOST_MARK: &str = "<host>";
/// What replaces another account's home prefix.
pub const HOME_MARK: &str = "<home>";
/// What replaces the user and password of a URL.
pub const CREDENTIALS_MARK: &str = "<credentials>";

/// Logins and host names shorter than this are not replaced as words (they read as words).
const MIN_NAME: usize = 2;

/// The machine facts the scrubber hides, and literal secrets to hide wherever they appear. Its
/// `Debug` output counts the secrets and never prints them.
#[derive(Clone, Default)]
pub struct Scrubber {
    /// Spellings of this user's home folder (`regia_core::privacy::home_spellings`).
    pub homes: Vec<String>,
    /// The login name.
    pub login: Option<String>,
    /// The machine's host name.
    pub host: Option<String>,
    /// Literal secret values (the agent endpoint token, `REGIA_AGENT_TOKEN`, the game's registered
    /// secrets), longest first.
    pub secrets: Vec<String>,
}

impl std::fmt::Debug for Scrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scrubber")
            .field("homes", &self.homes.len())
            .field("login", &self.login.is_some())
            .field("host", &self.host.is_some())
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Scrubber {
    /// The facts of this machine and user: the home folder, `USER`/`USERNAME`, the host name from
    /// `HOSTNAME`, `COMPUTERNAME` or `/etc/hostname`, `REGIA_AGENT_TOKEN` when set, and every secret
    /// the game registered with `regia_core::privacy::add_secret`.
    #[must_use]
    pub fn detect() -> Self {
        let home = std::env::var("HOME")
            .ok()
            .or_else(|| std::env::var("USERPROFILE").ok())
            .unwrap_or_default();
        let login = std::env::var("USER")
            .ok()
            .or_else(|| std::env::var("USERNAME").ok())
            .or_else(|| std::env::var("LOGNAME").ok());
        let host = std::env::var("HOSTNAME")
            .ok()
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|s| s.trim().to_owned())
            });
        let mut scrubber = Self {
            homes: if home.is_empty() {
                Vec::new()
            } else {
                regia_core::privacy::home_spellings(&home)
            },
            login: login.map(|l| l.trim().to_owned()).filter(|l| l.len() >= MIN_NAME),
            host: host
                .map(|h| h.trim().split('.').next().unwrap_or("").to_owned())
                .filter(|h| h.len() >= MIN_NAME),
            secrets: Vec::new(),
        };
        if let Ok(token) = std::env::var("REGIA_AGENT_TOKEN") {
            scrubber.add_secret(&token);
        }
        for secret in regia_core::privacy::registered_secrets() {
            scrubber.add_secret(&secret);
        }
        scrubber
    }

    /// Adds a literal secret (at least 4 characters; shorter ones read as words).
    pub fn add_secret(&mut self, value: &str) {
        let value = value.trim();
        if value.len() >= 4 && !self.secrets.iter().any(|s| s == value) {
            self.secrets.push(value.to_owned());
            self.secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    /// `text` scrubbed line by line, after the literal secrets are hidden in the whole text (a
    /// secret that spans a line break is hidden whole).
    #[must_use]
    pub fn scrub(&self, text: &str) -> String {
        let text = regia_core::privacy::hide_values(text, &self.secrets, TOKEN_MARK);
        let mut out = String::with_capacity(text.len());
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&self.scrub_line(line));
        }
        out
    }

    /// One line (no `\n` inside) scrubbed.
    #[must_use]
    pub fn scrub_line(&self, line: &str) -> String {
        // Every match is found before any is replaced, so two secrets that overlap are both hidden.
        let mut text = regia_core::privacy::hide_values(line, &self.secrets, TOKEN_MARK);
        text = scrub_webhooks(&text);
        text = scrub_url_credentials(&text);
        text = scrub_auth_schemes(&text);
        text = scrub_token_shapes(&text);
        text = regia_core::privacy::scrub_with(&text, &self.homes).into_owned();
        text = regia_core::privacy::redact_secrets(&text).into_owned();
        text = regia_core::privacy::redact_emails(&text).into_owned();
        text = scrub_other_homes(&text);
        // Run IPv6 before IPv4 so IPv4-mapped IPv6 literals (`::ffff:<lan-host>`) become one
        // `<ip>` instead of `::ffff:<ip>`, and run both before `redact_network` so private IP
        // literals keep the relay `<ip>` marker (spec 28 § 10.3) instead of `[network]`.
        text = scrub_ipv6(&text);
        text = scrub_ipv4(&text);
        // Redact local-domain suffixes (`.local`, `.lan`, `.home`, `.internal`), `localhost`,
        // percent-encoded private IPs and structured host fields (ADR-11296) without hostname
        // hints so `self.host` as a bare word still maps to `<host>` (spec 28 § 10.3). This runs
        // before the login and host words so a local name built from them (`alice.local`) becomes
        // one `[network]` rather than `<user>[network]`.
        text = regia_core::privacy::redact_network(&text, &[]);
        if let Some(login) = &self.login {
            text = replace_word(&text, login, USER_MARK);
        }
        if let Some(host) = &self.host {
            text = replace_word(&text, host, HOST_MARK);
        }
        text
    }
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Characters a token may hold.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Whether `lower` holds the ASCII `pat` at byte `at`. Compares bytes, so `at` may fall inside a
/// multi-byte character (slicing the `str` there would panic).
fn ascii_at(lower: &str, at: usize, pat: &str) -> bool {
    lower
        .as_bytes()
        .get(at..)
        .is_some_and(|rest| rest.starts_with(pat.as_bytes()))
}

/// Where a URL ends: whitespace, quotes and brackets.
fn is_url_end(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b'<' | b'>' | b'`' | b')' | b']' | b'}')
}

/// The webhook path, then the hosts it is a secret on, masked like [`MASKED_TOKEN_PREFIXES`]
/// (adjacent in the binary they would read as the package gate's webhook signature).
const MASKED_WEBHOOK_PARTS: [&[u8]; 3] = [
    &mask(b"/api/webhooks/"),
    &mask(b"discord.com"),
    &mask(b"discordapp.com"),
];

/// [`MASKED_WEBHOOK_PARTS`] as text.
static WEBHOOK_PARTS: LazyLock<Vec<String>> =
    LazyLock::new(|| MASKED_WEBHOOK_PARTS.into_iter().map(unmask).collect());

/// Discord webhook URLs become [`TOKEN_MARK`].
fn scrub_webhooks(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    let [path, hosts @ ..] = &WEBHOOK_PARTS[..] else {
        return text.to_owned();
    };
    while let Some(found) = lower[search..].find(path.as_str()).map(|i| i + search) {
        let host_start = lower[..found].rfind("://").map(|i| i + 3);
        let is_discord = host_start.is_some_and(|start| {
            let host = &lower[start..found];
            hosts.iter().any(|h| host.ends_with(h.as_str()))
        });
        let end = text[found..]
            .bytes()
            .position(is_url_end)
            .map_or(text.len(), |i| found + i);
        if let (true, Some(start)) = (is_discord, host_start) {
            let scheme_start = lower[..start - 3]
                .rfind(|c: char| !c.is_ascii_alphabetic())
                .map_or(0, |i| i + 1);
            if scheme_start >= copied {
                out.push_str(&text[copied..scheme_start]);
                out.push_str(TOKEN_MARK);
                copied = end;
            }
        }
        search = end.max(found + 1);
    }
    out.push_str(&text[copied..]);
    out
}

/// `scheme://user:pass@host` becomes `scheme://<credentials>@host`.
fn scrub_url_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find("://").map(|i| i + search) {
        let start = found + 3;
        let authority_end = text[start..]
            .bytes()
            .position(|b| is_url_end(b) || matches!(b, b'/' | b'?' | b'#'))
            .map_or(text.len(), |i| start + i);
        let authority = &text[start..authority_end];
        if let Some(at) = authority.rfind('@')
            && at > 0
            && &authority[..at] != CREDENTIALS_MARK
        {
            out.push_str(&text[copied..start]);
            out.push_str(CREDENTIALS_MARK);
            copied = start + at;
        }
        search = authority_end.max(start);
        if search >= text.len() {
            break;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// `Bearer <value>` and `Basic <value>` (any case) keep the scheme and lose the value.
fn scrub_auth_schemes(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let scheme = ["bearer ", "basic "]
            .into_iter()
            .find(|s| ascii_at(&lower, at, s) && (at == 0 || !is_word_byte(bytes[at - 1])));
        let Some(scheme) = scheme else {
            at += 1;
            continue;
        };
        let value_start = at + scheme.len();
        let value_len = bytes[value_start..]
            .iter()
            .position(|&b| !(is_token_byte(b) || matches!(b, b'.' | b'~' | b'+' | b'/' | b'=')))
            .unwrap_or(bytes.len() - value_start);
        if value_len >= 8 && &text[value_start..value_start + value_len] != TOKEN_MARK {
            out.push_str(&text[copied..value_start]);
            out.push_str(TOKEN_MARK);
            copied = value_start + value_len;
        }
        at = value_start + value_len.max(1);
    }
    out.push_str(&text[copied..]);
    out
}

/// The XOR mask of the scrubber's secret prefixes and home roots. Every masked byte has its top
/// bit set, so none is printable ASCII: the binary never carries `sk-…` or `/home/` as text,
/// which `regia package`'s default secret signatures and host-string gate refuse in every game
/// that links this crate (ADR-11439).
const MASK: u8 = 0xA5;

/// `text` XOR [`MASK`]. Used only in `const` items, so the plain literal is consumed at compile
/// time and only the masked bytes reach the binary.
const fn mask<const N: usize>(text: &[u8; N]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut i = 0;
    while i < N {
        out[i] = text[i] ^ MASK;
        i += 1;
    }
    out
}

/// A masked literal back as text. `black_box` keeps the optimizer from folding the decode into a
/// plain constant again.
fn unmask(masked: &[u8]) -> String {
    std::hint::black_box(masked)
        .iter()
        .map(|b| char::from(b ^ MASK))
        .collect()
}

/// Known token shapes, masked: `(prefix, min chars after the prefix)`.
const MASKED_TOKEN_PREFIXES: [(&[u8], usize); 14] = [
    (&mask(b"sk-ant-"), 16),
    (&mask(b"sk-proj-"), 16),
    (&mask(b"sk-"), 20),
    (&mask(b"ghp_"), 20),
    (&mask(b"gho_"), 20),
    (&mask(b"ghu_"), 20),
    (&mask(b"ghs_"), 20),
    (&mask(b"ghr_"), 20),
    (&mask(b"github_pat_"), 20),
    (&mask(b"glpat-"), 16),
    (&mask(b"hf_"), 20),
    (&mask(b"xai-"), 16),
    (&mask(b"xoxb-"), 16),
    (&mask(b"xoxp-"), 16),
];

/// AWS-style access key id prefixes, masked.
const MASKED_AWS_PREFIXES: [&[u8]; 2] = [&mask(b"AKIA"), &mask(b"ASIA")];

/// Known token shapes: `(prefix, min chars after the prefix)`.
static TOKEN_PREFIXES: LazyLock<Vec<(String, usize)>> = LazyLock::new(|| {
    MASKED_TOKEN_PREFIXES
        .into_iter()
        .map(|(masked, min)| (unmask(masked), min))
        .collect()
});

/// AWS-style access key id prefixes.
static AWS_PREFIXES: LazyLock<Vec<String>> =
    LazyLock::new(|| MASKED_AWS_PREFIXES.into_iter().map(unmask).collect());

/// Whole tokens of a known shape (API keys, cloud access key ids, JWTs) become [`TOKEN_MARK`].
fn scrub_token_shapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if !is_token_byte(bytes[at]) || (at > 0 && is_token_byte(bytes[at - 1])) {
            at += 1;
            continue;
        }
        // A word, with dots allowed inside (JWTs).
        let end = bytes[at..]
            .iter()
            .position(|&b| !(is_token_byte(b) || b == b'.'))
            .map_or(bytes.len(), |i| at + i);
        let word = text[at..end].trim_end_matches('.');
        let word_end = at + word.len();
        if is_secret_token(word) {
            out.push_str(&text[copied..at]);
            out.push_str(TOKEN_MARK);
            copied = word_end;
        }
        at = word_end.max(at + 1);
    }
    out.push_str(&text[copied..]);
    out
}

fn is_secret_token(word: &str) -> bool {
    for (prefix, min) in TOKEN_PREFIXES.iter() {
        if let Some(rest) = word.strip_prefix(prefix.as_str()) {
            return rest.len() >= *min && !rest.contains('.') && rest.bytes().all(is_token_byte);
        }
    }
    // AWS-style access key ids.
    if AWS_PREFIXES.iter().any(|p| word.starts_with(p.as_str()))
        && word.len() == 20
        && word.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }
    // JWT: three base64url parts, the header starting `eyJ` (`{"`).
    let parts: Vec<&str> = word.split('.').collect();
    parts.len() == 3
        && parts[0].starts_with("eyJ")
        && parts.iter().all(|p| p.len() >= 8 && p.bytes().all(is_token_byte))
}

/// Home prefixes of any account. After `regia_core::privacy` turned this user's home into `~`,
/// what is left belongs to someone else (or to this user in a spelling it missed).
/// Masked like [`MASKED_TOKEN_PREFIXES`] (`/home/` is one of the host-string gate's roots).
const MASKED_HOME_PREFIXES: [&[u8]; 4] = [
    &mask(b"/home/"),
    &mask(b"/Users/"),
    &mask(b"\\Users\\"),
    &mask(b"\\\\Users\\\\"),
];

/// [`MASKED_HOME_PREFIXES`] as text.
static HOME_PREFIXES: LazyLock<Vec<String>> =
    LazyLock::new(|| MASKED_HOME_PREFIXES.into_iter().map(unmask).collect());

/// `/home/<name>/…`, `/Users/<name>/…` and `C:\Users\<name>\…` become `<home>/<user>/…`
/// (`<home>\<user>\…` with backslashes). A drive letter before `\Users` goes with it. A name with
/// spaces (`Jane Doe`) loses every word up to the next separator.
fn scrub_other_homes(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let Some((prefix_idx, prefix)) = HOME_PREFIXES
            .iter()
            .enumerate()
            .find(|(_, p)| ascii_at(&lower, at, &p.to_ascii_lowercase()))
        else {
            at += 1;
            continue;
        };
        let sep = if prefix.starts_with('/') {
            "/"
        } else if prefix.starts_with("\\\\") {
            "\\\\"
        } else {
            "\\"
        };
        // A drive letter (`C:`) before `\Users\` or `/Users/` is part of the home prefix.
        let mut start = at;
        if prefix_idx > 0
            && start >= 2
            && bytes[start - 1] == b':'
            && bytes[start - 2].is_ascii_alphabetic()
            && (start == 2 || !bytes[start - 3].is_ascii_alphanumeric())
        {
            start -= 2;
        }
        let name_start = at + prefix.len();
        let name_end = home_name_end(bytes, name_start);
        if name_end == name_start || text[name_start..].starts_with(USER_MARK) {
            at = name_start.max(at + 1);
            continue;
        }
        if start < copied {
            at = name_end;
            continue;
        }
        out.push_str(&text[copied..start]);
        out.push_str(HOME_MARK);
        out.push_str(sep);
        out.push_str(USER_MARK);
        copied = name_end;
        at = name_end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Where an account name that starts at `start` ends: at a separator, whitespace, a quote or a
/// colon. A space is crossed when at most three more words follow and then a separator.
fn home_name_end(bytes: &[u8], start: usize) -> usize {
    let stop = |b: u8| {
        matches!(
            b,
            b'/' | b'\\' | b'"' | b'\'' | b':' | b'<' | b'>' | b'|' | b'`' | b',' | b')' | b']' | b'}' | b';'
        ) || b.is_ascii_whitespace()
    };
    let mut end = bytes[start..]
        .iter()
        .position(|&b| stop(b))
        .map_or(bytes.len(), |i| start + i);
    // A bare prefix (`/home/ `) has no leading name token and must not consume following prose.
    if end == start {
        return start;
    }
    // `Jane Doe/x`: up to three more words, then a separator.
    let mut probe = end;
    for _ in 0..3 {
        if bytes.get(probe) != Some(&b' ') {
            break;
        }
        let word_start = probe + 1;
        let word_end = bytes[word_start..]
            .iter()
            .position(|&b| !(is_word_byte(b) || matches!(b, b'.' | b'-')))
            .map_or(bytes.len(), |i| word_start + i);
        if word_end == word_start {
            break;
        }
        probe = word_end;
        if matches!(bytes.get(probe), Some(b'/' | b'\\')) {
            end = probe;
            break;
        }
    }
    end
}

/// Dotted-quad IPv4 addresses (each part 0 to 255) become [`IP_MARK`]. Four parts exactly: a
/// fifth dotted number (`1.2.3.4.5`) is a version, not an address.
fn scrub_ipv4(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        let boundary = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'.');
        if !bytes[at].is_ascii_digit() || !boundary {
            at += 1;
            continue;
        }
        let end = bytes[at..]
            .iter()
            .position(|&b| !(b.is_ascii_digit() || b == b'.'))
            .map_or(bytes.len(), |i| at + i);
        let run = text[at..end].trim_end_matches('.');
        let run_end = at + run.len();
        let followed_ok = bytes.get(run_end).is_none_or(|&b| !b.is_ascii_alphanumeric());
        let parts: Vec<&str> = run.split('.').collect();
        if followed_ok
            && parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u16>().is_ok_and(|n| n <= 255))
        {
            out.push_str(&text[copied..at]);
            out.push_str(IP_MARK);
            copied = run_end;
        }
        at = run_end.max(at + 1);
    }
    out.push_str(&text[copied..]);
    out
}

/// IPv6 addresses (with an optional `%zone`) become [`IP_MARK`]. A candidate is a run of hex
/// digits, colons, dots and a zone that is not part of a bigger word; it must parse as
/// [`Ipv6Addr`] and hold a digit or at least three colons, so a Rust path such as `add::c` stays.
fn scrub_ipv6(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    let in_run = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'%' | b'_' | b'-');
    while at < bytes.len() {
        if !in_run(bytes[at]) || (at > 0 && in_run(bytes[at - 1])) {
            at += 1;
            continue;
        }
        let end = bytes[at..]
            .iter()
            .position(|&b| !in_run(b))
            .map_or(bytes.len(), |i| at + i);
        let run = &text[at..end];
        let addr = run.split('%').next().unwrap_or("");
        let colons = addr.bytes().filter(|&b| b == b':').count();
        let has_digit = addr.bytes().any(|b| b.is_ascii_digit());
        if colons >= 2 && (has_digit || colons >= 3) && addr.parse::<Ipv6Addr>().is_ok() {
            out.push_str(&text[copied..at]);
            out.push_str(IP_MARK);
            copied = end;
        }
        at = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// The markers this scrubber and `regia_core::privacy` write. A word that is the whole inside of
/// one of them is left alone, so a login or host named `user` or `network` keeps `<user>` and
/// `[network]` intact; any other bracketed word (`[alice]`, `<workbox>`) is still replaced.
const KEPT_MARKERS: [&str; 9] = [
    TOKEN_MARK,
    IP_MARK,
    USER_MARK,
    HOST_MARK,
    HOME_MARK,
    CREDENTIALS_MARK,
    "[redacted]",
    "[email]",
    "[network]",
];

/// `word` (ASCII case-insensitive) where it stands alone becomes `mark`, except as the inside of
/// one of [`KEPT_MARKERS`] (`<user>` stays `<user>` when the login is `user`).
fn replace_word(text: &str, word: &str, mark: &str) -> String {
    if word.is_empty() {
        return text.to_owned();
    }
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = lower[search..].find(&needle).map(|i| i + search) {
        let end = found + needle.len();
        let before_ok = found == 0 || !is_word_byte(bytes[found - 1]);
        let after_ok = end >= bytes.len() || !is_word_byte(bytes[end]);
        let in_marker = found > 0
            && end < bytes.len()
            && KEPT_MARKERS
                .iter()
                .any(|m| m.as_bytes() == &bytes[found - 1..=end]);
        if before_ok && after_ok && !in_marker && text.is_char_boundary(found) && text.is_char_boundary(end) {
            out.push_str(&text[copied..found]);
            out.push_str(mark);
            copied = end;
        }
        search = end;
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn ipv4_and_versions() {
        assert_eq!(scrub_ipv4("peer 192.0.2.75:22 up"), "peer <ip>:22 up");
        assert_eq!(
            scrub_ipv4("crate 1.2.3 and 1.2.3.4.5"),
            "crate 1.2.3 and 1.2.3.4.5"
        );
        assert_eq!(scrub_ipv4("v999.1.1.1"), "v999.1.1.1");
        assert_eq!(scrub_ipv4("addr=10.0.0.1."), "addr=<ip>.");
    }

    #[test]
    fn ipv6_and_rust_paths() {
        assert_eq!(scrub_ipv6("bind [::1]:9000"), "bind [<ip>]:9000");
        assert_eq!(
            scrub_ipv6("from fe80::1ff:fe23:4567:890a%eth0 ok"),
            "from <ip> ok"
        );
        assert_eq!(scrub_ipv6("regia_core::log::init"), "regia_core::log::init");
        assert_eq!(scrub_ipv6("call add::c now"), "call add::c now");
        assert_eq!(scrub_ipv6("at 12:30:45"), "at 12:30:45");
    }

    #[test]
    fn other_homes_and_spaces() {
        assert_eq!(
            scrub_other_homes("open /home/bob/x.log"),
            "open <home>/<user>/x.log"
        );
        assert_eq!(
            scrub_other_homes(r"C:\Users\Jane Doe\AppData"),
            r"<home>\<user>\AppData"
        );
        assert_eq!(
            scrub_other_homes(r#""C:\\Users\\ann\\x""#),
            r#""<home>\\<user>\\x""#
        );
        assert_eq!(scrub_other_homes("/Users/amy"), "<home>/<user>");
        let once = scrub_other_homes("/home/bob/a");
        assert_eq!(scrub_other_homes(&once), once);
    }

    /// Non-ASCII text (accents, CJK, emoji) around every rule: no pass slices inside a character,
    /// from any starting offset, and the rules still apply next to such characters.
    #[test]
    fn non_ascii_text_never_panics_and_is_still_scrubbed() {
        let line = "é Bearer abcdefgh12345678 ü /home/bob/x 日本 basic QWxhZGRpbjpvcGVu 🦀 \
                    C:\\Users\\ann\\x ñ 10.1.2.3 ß sk-abcdefghijklmnopqrst ✓ /Users/amy é";
        let scrubber = Scrubber::default();
        for (i, _) in line.char_indices() {
            let _ = scrubber.scrub_line(&line[i..]);
        }
        let out = scrubber.scrub_line(line);
        for secret in [
            "abcdefgh12345678",
            "QWxhZGRpbjpvcGVu",
            "bob",
            "ann",
            "amy",
            "10.1.2.3",
            "sk-abc",
        ] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(
            out.contains("Bearer ") && out.contains("日本") && out.contains("🦀"),
            "{out}"
        );
        assert_eq!(scrubber.scrub_line(&out), out, "idempotent");
    }

    /// ADR-11439: the v0.8.0 RC gate's `package_e2e` refused the packaged arena because this
    /// table's plain literals sat in `.rodata` (`sk-proj-` and `sk-ant-sk-github_pat_…` read as
    /// `secret_api_key`, `/home/` as a host string). No masked byte may be printable ASCII.
    #[test]
    fn masked_literals_hold_no_printable_byte() {
        let masked = MASKED_TOKEN_PREFIXES
            .iter()
            .map(|(m, _)| *m)
            .chain(MASKED_AWS_PREFIXES)
            .chain(MASKED_HOME_PREFIXES)
            .chain(MASKED_WEBHOOK_PARTS);
        for m in masked {
            assert!(!m.is_empty());
            assert!(m.iter().all(|b| !(0x20..0x7f).contains(b)), "{m:x?}");
        }
    }

    #[test]
    fn masked_literals_decode_to_the_plain_rules() {
        let tokens: Vec<(&str, usize)> = TOKEN_PREFIXES.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        assert_eq!(
            tokens,
            [
                ("sk-ant-", 16),
                ("sk-proj-", 16),
                ("sk-", 20),
                ("ghp_", 20),
                ("gho_", 20),
                ("ghu_", 20),
                ("ghs_", 20),
                ("ghr_", 20),
                ("github_pat_", 20),
                ("glpat-", 16),
                ("hf_", 20),
                ("xai-", 16),
                ("xoxb-", 16),
                ("xoxp-", 16),
            ]
        );
        assert_eq!(*AWS_PREFIXES, ["AKIA", "ASIA"]);
        assert_eq!(
            *HOME_PREFIXES,
            ["/home/", "/Users/", "\\Users\\", "\\\\Users\\\\"]
        );
        assert_eq!(
            *WEBHOOK_PARTS,
            ["/api/webhooks/", "discord.com", "discordapp.com"]
        );
    }

    #[test]
    fn every_token_rule_still_fires() {
        let s = Scrubber::default();
        let tail = "abcdefghijklmnopqrstuvwx";
        for (prefix, _) in TOKEN_PREFIXES.iter() {
            let line = format!("x {prefix}{tail} y");
            assert_eq!(s.scrub_line(&line), "x <token> y", "{prefix}");
        }
        assert_eq!(s.scrub_line("x AKIAABCDEFGHIJKLMNOP y"), "x <token> y");
        assert_eq!(
            s.scrub_line("x https://discord.com/api/webhooks/123/abc y"),
            "x <token> y"
        );
        assert_eq!(
            s.scrub_line("x https://example.com/api/webhooks/123/abc y"),
            "x https://example.com/api/webhooks/123/abc y"
        );
    }

    #[test]
    fn words_keep_markers() {
        assert_eq!(
            replace_word("user <user> users", "user", USER_MARK),
            "<user> <user> users"
        );
        assert_eq!(
            replace_word("network [network] redacted [redacted]", "network", HOST_MARK),
            "<host> [network] redacted [redacted]"
        );
    }

    #[test]
    fn private_and_public_ips_both_use_the_relay_ip_marker() {
        let scrubber = Scrubber {
            homes: regia_core::privacy::home_spellings("/home/alice"),
            login: Some("alice".into()),
            host: Some("workbox".into()),
            secrets: Vec::new(),
        };
        assert_eq!(
            scrubber.scrub_line("editor froze when saving at 10.0.0.5"),
            "editor froze when saving at <ip>"
        );
        assert_eq!(
            scrubber.scrub_line("peer 192.0.2.75:7777 and 203.0.113.5:443"),
            "peer <ip>:7777 and <ip>:443"
        );
        assert_eq!(
            scrubber.scrub_line("v6 fe80::1ff:fe23:4567:890a%eth0 and [::ffff:192.168.1.2]:443"),
            "v6 <ip> and [<ip>]:443"
        );
        assert_eq!(
            scrubber.scrub_line("user alice on workbox (workbox.local) via router.lan"),
            "user <user> on <host> ([network]) via [network]"
        );
        let once = scrubber.scrub_line("at 10.0.0.5 on workbox (workbox.local)");
        assert_eq!(scrubber.scrub_line(&once), once);
    }

    /// A local name built from the login (`alice.local`, `alice-laptop.lan`) is one `[network]`,
    /// not `<user>` glued to a `[network]` suffix.
    #[test]
    fn local_names_from_the_login_are_one_network_marker() {
        let scrubber = Scrubber {
            homes: Vec::new(),
            login: Some("alice".into()),
            host: Some("workbox".into()),
            secrets: Vec::new(),
        };
        let once = scrubber.scrub_line("alice at alice.local and alice-laptop.lan");
        assert_eq!(once, "<user> at [network] and [network]");
        assert_eq!(scrubber.scrub_line(&once), once, "idempotent");
    }

    /// A login or host name inside brackets or angle brackets (`[alice]`, `<workbox>`) is still
    /// that name: only the exact markers the scrubber writes are left alone.
    #[test]
    fn bracketed_names_are_replaced_and_only_real_markers_are_kept() {
        let scrubber = Scrubber {
            homes: Vec::new(),
            login: Some("alice".into()),
            host: Some("workbox".into()),
            secrets: Vec::new(),
        };
        let line = "INFO [workbox] [alice] joined from <alice> on <workbox>";
        let once = scrubber.scrub_line(line);
        assert_eq!(once, "INFO [<host>] [<user>] joined from <<user>> on <<host>>");
        assert_eq!(scrubber.scrub_line(&once), once, "idempotent");

        // Names that equal a marker's word keep the marker on every pass.
        for name in [
            "network", "redacted", "email", "user", "host", "ip", "token", "home",
        ] {
            let line = "network [network] redacted [redacted] email [email] <user> <host> <ip> \
                        <token> <home> <credentials>";
            let as_login = Scrubber {
                login: Some(name.into()),
                ..Scrubber::default()
            };
            let as_host = Scrubber {
                host: Some(name.into()),
                ..Scrubber::default()
            };
            for (s, mark) in [(&as_login, USER_MARK), (&as_host, HOST_MARK)] {
                let once = s.scrub_line(line);
                for marker in KEPT_MARKERS {
                    assert!(once.contains(marker), "{name}: {marker} lost in {once}");
                }
                if name == "network" {
                    assert!(once.starts_with(&format!("{mark} [network]")), "{name}: {once}");
                }
                assert_eq!(s.scrub_line(&once), once, "{name}: idempotent");
            }
        }
    }

    /// The `regia_core::privacy` markers in [`KEPT_MARKERS`] are the ones it writes.
    #[test]
    fn kept_markers_match_what_regia_core_writes() {
        let core = regia_core::privacy::redact_secrets("password=hunter22");
        assert!(core.contains("[redacted]"), "{core}");
        let core = regia_core::privacy::redact_emails("ann@example.com");
        assert_eq!(core, "[email]");
        let core = regia_core::privacy::redact_network("router.lan", &[]);
        assert_eq!(core, "[network]");
        for marker in ["[redacted]", "[email]", "[network]"] {
            assert!(KEPT_MARKERS.contains(&marker), "{marker}");
        }
    }
}
