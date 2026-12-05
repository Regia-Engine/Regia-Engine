// SPDX-License-Identifier: MPL-2.0
//! The user's answer to "Send crash and error logs to the Regia team? (default: no)"
//! (spec 28 § 10.1).
//!
//! Stored as `<user config>/regia/log-sharing.txt`, a few `key = value` lines. Reading is
//! fail-closed: only an exact `send_logs = yes` turns sharing on. A missing, unreadable or damaged
//! file is "not answered", which is "no". It is user settings bookkeeping, not a project format.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// The consent file's name inside the user config folder.
pub const FILE_NAME: &str = "log-sharing.txt";

/// The question, word for word.
pub const QUESTION: &str = "Send crash and error logs to the Regia team? (default: no)";

/// The `version` this code writes.
pub const VERSION: u32 = 1;

/// What the user answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Never asked, or the file is missing or damaged. Sharing is off.
    NotAnswered,
    /// The user said no. Sharing is off.
    No,
    /// The user said yes. Sharing is on.
    Yes,
}

impl Answer {
    /// `not_answered`, `no` or `yes`: the token `regia logs status --json` and the agent use.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotAnswered => "not_answered",
            Self::No => "no",
            Self::Yes => "yes",
        }
    }
}

/// The stored consent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consent {
    /// The answer.
    pub answer: Answer,
    /// The install id (a v4-layout UUID) made when sharing was turned on; `None` when off.
    pub install: Option<String>,
    /// The GitHub login the user chose to give, if any.
    pub tester: Option<String>,
    /// When the answer was saved, in Unix seconds (0 when unknown).
    pub answered_unix: u64,
}

impl Default for Consent {
    fn default() -> Self {
        Self {
            answer: Answer::NotAnswered,
            install: None,
            tester: None,
            answered_unix: 0,
        }
    }
}

impl Consent {
    /// Whether reports may be sent automatically.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.answer == Answer::Yes && super::supported()
    }

    /// The first 8 characters of the install id (what the relay shows), if any.
    #[must_use]
    pub fn install_short(&self) -> Option<&str> {
        self.install.as_deref().map(|id| id.get(..8).unwrap_or(id))
    }

    /// Parses the file text. Unknown keys are ignored; anything that is not exactly
    /// `send_logs = yes` or `send_logs = no` leaves the answer "not answered".
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut consent = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match key.trim() {
                "send_logs" => {
                    consent.answer = match value {
                        "yes" => Answer::Yes,
                        "no" => Answer::No,
                        _ => Answer::NotAnswered,
                    }
                }
                "install" if is_install_id(value) => consent.install = Some(value.to_owned()),
                "tester" if !value.is_empty() => {
                    consent.tester = Some(value.chars().take(super::MAX_TESTER_CHARS).collect());
                }
                "answered_unix" => consent.answered_unix = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        if consent.answer != Answer::Yes {
            consent.install = None;
        }
        consent
    }

    /// The file text.
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::new();
        let _ = writeln!(
            text,
            "# Regia log sharing: {QUESTION}\n# Change it with `regia logs on` or `regia logs off`."
        );
        let _ = writeln!(text, "version = {VERSION}");
        let answer = match self.answer {
            Answer::Yes => "yes",
            Answer::No | Answer::NotAnswered => "no",
        };
        let _ = writeln!(text, "send_logs = {answer}");
        if self.answer == Answer::Yes
            && let Some(install) = &self.install
        {
            let _ = writeln!(text, "install = {install}");
        }
        if let Some(tester) = &self.tester {
            let _ = writeln!(text, "tester = {tester}");
        }
        let _ = writeln!(text, "answered_unix = {}", self.answered_unix);
        text
    }
}

/// The consent file path in `config_dir`.
#[must_use]
pub fn path_in(config_dir: &Path) -> PathBuf {
    config_dir.join(FILE_NAME)
}

/// The consent file path in the user's config folder, if one is known.
#[must_use]
pub fn default_path() -> Option<PathBuf> {
    super::paths::config_dir().map(|dir| path_in(&dir))
}

/// Reads the consent at `path`. Any read failure is "not answered".
#[must_use]
pub fn load(path: &Path) -> Consent {
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= 64 * 1024 => Consent::parse(&String::from_utf8_lossy(&bytes)),
        _ => Consent::default(),
    }
}

/// Reads the user's consent (default location). "Not answered" when no config folder is known.
#[must_use]
pub fn load_default() -> Consent {
    default_path().map_or_else(Consent::default, |path| load(&path))
}

/// Writes `consent` to `path` atomically (temporary file, then rename).
///
/// # Errors
/// The folder cannot be created or the file cannot be written.
pub fn save(path: &Path, consent: &Consent) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("txt.{}.tmp", std::process::id()));
    std::fs::write(&tmp, consent.render())?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Turns sharing on: keeps an existing install id or makes a new one, records `tester` when given.
///
/// # Errors
/// [`io::ErrorKind::Unsupported`] on a platform where sharing is not offered; a write failure.
pub fn turn_on(path: &Path, tester: Option<&str>, now_unix: u64) -> io::Result<Consent> {
    if !super::supported() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "log sharing is not offered on this platform",
        ));
    }
    let old = load(path);
    let consent = Consent {
        answer: Answer::Yes,
        install: old
            .install
            .filter(|_| old.answer == Answer::Yes)
            .or_else(|| Some(new_install_id())),
        tester: tester
            .map(|t| t.trim().chars().take(super::MAX_TESTER_CHARS).collect::<String>())
            .filter(|t| !t.is_empty() && is_tester_login(t))
            .or(old.tester),
        answered_unix: now_unix,
    };
    save(path, &consent)?;
    Ok(consent)
}

/// Turns sharing off: answer "no", the install id and tester login removed.
///
/// # Errors
/// A write failure.
pub fn turn_off(path: &Path, now_unix: u64) -> io::Result<Consent> {
    let consent = Consent {
        answer: Answer::No,
        install: None,
        tester: None,
        answered_unix: now_unix,
    };
    save(path, &consent)?;
    Ok(consent)
}

/// Whether `value` looks like an install id this code made: 36 characters, lowercase hex and
/// hyphens in the 8-4-4-4-12 layout.
#[must_use]
pub fn is_install_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

/// Whether `login` is a plausible GitHub login: ASCII letters, digits and hyphens.
#[must_use]
pub fn is_tester_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= super::MAX_TESTER_CHARS
        && login.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// 128 random bits laid out as a v4 UUID (ADR-10631 item 7): the standard library's per-process
/// random hash keys (seeded by the OS), mixed with the time, the process id and a counter.
#[must_use]
pub fn new_install_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let half = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.write_u32(std::process::id());
        hasher.write_u64(count);
        hasher.write_u64(salt);
        hasher.finish()
    };
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&half(0x5eed_0001).to_le_bytes());
    bytes[8..].copy_from_slice(&half(0x5eed_0002).to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
