// SPDX-License-Identifier: MPL-2.0
//! Reports waiting to be sent (spec 28 § 10.6): one `<id>.zip`, `<id>.json` (the relay manifest)
//! and `<id>.try` (`attempts next_due_unix`) each, written through a temporary name and a rename.
//! A 202 removes a report; 429, 408, a 5xx and network errors keep it with backoff 1, 5, 30
//! minutes, then hourly; every other status (400, 413, and also 200, 201 or 204, which a proxy or a
//! captive portal may answer) drops it and logs why.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use super::Reason;
use super::multipart::{self, RelayManifest};
use crate::transport::{TransportError, TransportTimeouts};

/// Most reports the outbox keeps.
pub const MAX_REPORTS: usize = 16;

/// Most bytes the outbox keeps.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;

/// The file of crash-report keys already sent, beside the outbox.
pub const SENT_FILE: &str = "sent.txt";

/// Most keys `sent.txt` keeps (the newest).
const MAX_SENT_KEYS: usize = 512;

/// Seconds to wait before attempt `attempts + 1` after `attempts` failures: 1, 5, 30 minutes, then
/// hourly.
#[must_use]
pub fn backoff_secs(attempts: u32) -> u64 {
    match attempts {
        0 => 0,
        1 => 60,
        2 => 5 * 60,
        3 => 30 * 60,
        _ => 60 * 60,
    }
}

/// What happened to one post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 202: the relay took it.
    Sent,
    /// 400, 413 or any other status that is not 202 and not retried (200, 201 and 204 too: only
    /// the relay's 202 proves it took the report, spec 28 § 10.4).
    Dropped {
        /// The HTTP status.
        status: u16,
    },
    /// 429, a 5xx, or no network: try again later.
    Kept {
        /// The HTTP status, or `None` for a transport error.
        status: Option<u16>,
        /// A short reason, for the log.
        why: String,
    },
}

/// How a post result is handled.
#[must_use]
pub fn classify(result: &Result<u16, TransportError>) -> Outcome {
    match result {
        Ok(202) => Outcome::Sent,
        Ok(status @ (429 | 408)) => Outcome::Kept {
            status: Some(*status),
            why: format!("HTTP {status}"),
        },
        Ok(status) if (500..600).contains(status) => Outcome::Kept {
            status: Some(*status),
            why: format!("HTTP {status}"),
        },
        Ok(status) => Outcome::Dropped { status: *status },
        // No network, a timeout, or (kept too) an unusable URL or a missing TLS backend: a later
        // launch or build may send it.
        Err(error) => Outcome::Kept {
            status: None,
            why: error.to_string(),
        },
    }
}

/// Sends one relay request.
pub trait RelayPoster {
    /// POSTs `body` and returns the HTTP status.
    ///
    /// # Errors
    /// The request could not be made or answered.
    fn post(&self, body: &[u8], content_type: &str) -> Result<u16, TransportError>;
}

/// The real relay over HTTPS (or `http://` to a loopback host, for the tests' mock server).
#[derive(Debug, Clone)]
pub struct HttpRelay {
    /// The relay URL ([`super::relay_url`]).
    pub url: String,
    /// Timeouts per attempt.
    pub timeouts: TransportTimeouts,
}

impl HttpRelay {
    /// The relay at [`super::relay_url`].
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            url: super::relay_url(),
            timeouts: TransportTimeouts::default(),
        }
    }
}

impl RelayPoster for HttpRelay {
    fn post(&self, body: &[u8], content_type: &str) -> Result<u16, TransportError> {
        if crate::transport::is_remote_cleartext(&self.url) {
            return Err(TransportError::RemoteCleartext);
        }
        crate::transport::post_with_user_agent(
            &self.url,
            body,
            content_type,
            &super::user_agent(),
            self.timeouts,
        )
    }
}

/// One queued report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedReport {
    /// Its id (file stem).
    pub id: String,
    /// Why it was made.
    pub reason: Reason,
    /// ZIP bytes.
    pub bytes: u64,
    /// Failed attempts so far.
    pub attempts: u32,
    /// Not before this Unix second.
    pub next_due_unix: u64,
}

/// What a flush did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlushSummary {
    /// Reports the relay took.
    pub sent: Vec<String>,
    /// Reports dropped, with why.
    pub dropped: Vec<(String, String)>,
    /// Reports kept for later, with why.
    pub kept: Vec<(String, String)>,
    /// Reports not yet due.
    pub waiting: usize,
    /// Reports not posted because they may not leave now (an automatic report while sharing is
    /// off, spec 28 § 10.5); they stay queued.
    pub held: usize,
}

/// The outbox folder.
#[derive(Debug, Clone)]
pub struct Outbox {
    dir: PathBuf,
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 80 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

impl Outbox {
    /// The outbox in `relay_dir` (`<relay_dir>/outbox`).
    #[must_use]
    pub fn in_relay_dir(relay_dir: &Path) -> Self {
        Self {
            dir: relay_dir.join("outbox"),
        }
    }

    /// The folder.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Queues `zip` with `manifest`; returns its id. Older reports go first when the outbox would
    /// pass [`MAX_REPORTS`] or [`MAX_BYTES`].
    ///
    /// # Errors
    /// The folder or a file cannot be written.
    pub fn enqueue(&self, manifest: &RelayManifest, zip: &[u8], now_unix: u64) -> io::Result<String> {
        std::fs::create_dir_all(&self.dir)?;
        let mut n = 0u32;
        let id = loop {
            let id = format!("{now_unix}-{n:03}-{}", manifest.reason.as_str());
            if !self.dir.join(format!("{id}.json")).exists() && !self.dir.join(format!("{id}.zip")).exists() {
                break id;
            }
            n += 1;
            if n > 999 {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "outbox id space used up",
                ));
            }
        };
        self.prune_for(zip.len() as u64);
        write_atomic(&self.dir.join(format!("{id}.zip")), zip)?;
        write_atomic(&self.dir.join(format!("{id}.try")), b"0 0\n")?;
        // The manifest last: a report is listed only once all three files exist.
        write_atomic(
            &self.dir.join(format!("{id}.json")),
            manifest.to_json().as_bytes(),
        )?;
        Ok(id)
    }

    /// The queued reports, oldest first. A report missing a file is not listed.
    #[must_use]
    pub fn list(&self) -> Vec<QueuedReport> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut ids: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".json"))
                    .map(str::to_owned)
            })
            .filter(|id| is_id(id))
            .collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|id| {
                let manifest = std::fs::read_to_string(self.dir.join(format!("{id}.json"))).ok()?;
                let manifest = RelayManifest::from_json(&manifest)?;
                let bytes = std::fs::metadata(self.dir.join(format!("{id}.zip"))).ok()?.len();
                let (attempts, next_due_unix) = self.try_state(&id);
                Some(QueuedReport {
                    id,
                    reason: manifest.reason,
                    bytes,
                    attempts,
                    next_due_unix,
                })
            })
            .collect()
    }

    fn try_state(&self, id: &str) -> (u32, u64) {
        let text = std::fs::read_to_string(self.dir.join(format!("{id}.try"))).unwrap_or_default();
        let mut parts = text.split_whitespace();
        let attempts = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let due = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        (attempts, due)
    }

    /// Removes one report's files.
    pub fn remove(&self, id: &str) {
        if !is_id(id) {
            return;
        }
        for ext in ["json", "zip", "try"] {
            let _ = std::fs::remove_file(self.dir.join(format!("{id}.{ext}")));
        }
    }

    /// Deletes the whole outbox folder.
    ///
    /// # Errors
    /// The folder exists and cannot be removed.
    pub fn clear(&self) -> io::Result<()> {
        match std::fs::remove_dir_all(&self.dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Drops the oldest reports until one of `incoming` bytes fits both limits.
    fn prune_for(&self, incoming: u64) {
        let mut queued = self.list();
        let mut total: u64 = queued.iter().map(|q| q.bytes).sum();
        while !queued.is_empty() && (queued.len() + 1 > MAX_REPORTS || total + incoming > MAX_BYTES) {
            let oldest = queued.remove(0);
            total = total.saturating_sub(oldest.bytes);
            tracing::info!(target: "regia_crash::relay", id = %oldest.id, "outbox full: oldest report dropped");
            self.remove(&oldest.id);
        }
    }

    /// Sends every due report through `poster`.
    pub fn flush(&self, poster: &dyn RelayPoster, now_unix: u64) -> FlushSummary {
        self.flush_where(poster, now_unix, |_| true)
    }

    /// Sends every due report for which `may_send` is true; the others stay queued untouched and
    /// are counted in [`FlushSummary::held`].
    pub fn flush_where(
        &self,
        poster: &dyn RelayPoster,
        now_unix: u64,
        may_send: impl Fn(&QueuedReport) -> bool,
    ) -> FlushSummary {
        let mut summary = FlushSummary::default();
        for queued in self.list() {
            if !may_send(&queued) {
                summary.held += 1;
                continue;
            }
            if queued.next_due_unix > now_unix {
                summary.waiting += 1;
                continue;
            }
            let id = queued.id.clone();
            let zip = std::fs::read(self.dir.join(format!("{id}.zip")));
            let manifest = std::fs::read_to_string(self.dir.join(format!("{id}.json")))
                .ok()
                .and_then(|m| RelayManifest::from_json(&m));
            let (Ok(zip), Some(manifest)) = (zip, manifest) else {
                self.remove(&id);
                summary.dropped.push((id, "damaged report files".to_owned()));
                continue;
            };
            if super::bundle::report_entries(&zip).is_none() || zip.len() as u64 > super::MAX_ZIP_BYTES {
                self.remove(&id);
                summary
                    .dropped
                    .push((id, "not a report this version made".to_owned()));
                continue;
            }
            let request = multipart::build(&manifest, &zip, &format!("{id}.zip"));
            let result = poster.post(&request.body, &request.content_type);
            match classify(&result) {
                Outcome::Sent => {
                    self.remove(&id);
                    tracing::info!(target: "regia_crash::relay", %id, "log report sent");
                    summary.sent.push(id);
                }
                Outcome::Dropped { status } => {
                    self.remove(&id);
                    tracing::warn!(target: "regia_crash::relay", %id, status, "log report refused by the relay and dropped");
                    summary.dropped.push((id, format!("HTTP {status}")));
                }
                Outcome::Kept { why, .. } => {
                    let attempts = queued.attempts.saturating_add(1);
                    let due = now_unix.saturating_add(backoff_secs(attempts));
                    let _ = write_atomic(
                        &self.dir.join(format!("{id}.try")),
                        format!("{attempts} {due}\n").as_bytes(),
                    );
                    tracing::info!(target: "regia_crash::relay", %id, attempts, %why, "log report kept for a later try");
                    summary.kept.push((id, why));
                }
            }
        }
        summary
    }
}

/// The crash-report keys already sent, read from `<relay_dir>/sent.txt`.
#[must_use]
pub fn load_sent(relay_dir: &Path) -> BTreeSet<String> {
    std::fs::read_to_string(relay_dir.join(SENT_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Adds `keys` to `sent.txt` (keeping the newest `MAX_SENT_KEYS`, 512).
///
/// # Errors
/// The file cannot be written.
pub fn record_sent(relay_dir: &Path, keys: &[String]) -> io::Result<()> {
    let mut lines: Vec<String> = std::fs::read_to_string(relay_dir.join(SENT_FILE))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines.extend(keys.iter().cloned());
    let skip = lines.len().saturating_sub(MAX_SENT_KEYS);
    std::fs::create_dir_all(relay_dir)?;
    let mut text = lines[skip..].join("\n");
    text.push('\n');
    write_atomic(&relay_dir.join(SENT_FILE), text.as_bytes())
}
