// SPDX-License-Identifier: MPL-2.0
//! What the CLI, the editor and the agent call (spec 28 § 10.5, § 10.7): the status, turning
//! sharing on and off, building and sending one report, and the editor's next-launch check.

use std::io;
use std::path::PathBuf;

use super::Reason;
use super::bundle::{self, Bundle, BundleInput};
use super::consent::{self, Answer, Consent};
use super::multipart::{self, RelayManifest};
use super::outbox::{self, FlushSummary, Outbox, Outcome, QueuedReport, RelayPoster};
use super::scrub::Scrubber;

/// The places log sharing uses. [`LogSharing::detect`] finds the real ones; tests build their own.
#[derive(Debug, Clone)]
pub struct LogSharing {
    /// The consent file.
    pub consent_path: PathBuf,
    /// The outbox's parent folder (also holds `sent.txt`).
    pub relay_dir: PathBuf,
    /// The log folders a report reads.
    pub log_dirs: Vec<PathBuf>,
}

/// Why log sharing cannot be used here.
#[derive(Debug, thiserror::Error)]
pub enum SharingError {
    /// Android, iOS and other platforms: not offered.
    #[error("log sharing is not offered on this platform (Linux, Windows and macOS only)")]
    Unsupported,
    /// No user config or data folder is known.
    #[error("no user config folder is known (set HOME, or APPDATA on Windows)")]
    NoConfigDir,
    /// A file could not be read or written.
    #[error("log sharing could not write its files: {0}")]
    Io(#[from] io::Error),
}

impl SharingError {
    /// The stable error code (`book/agents/log-sharing.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unsupported => "logs_unsupported_platform",
            Self::NoConfigDir => "logs_no_config_dir",
            Self::Io(_) => "logs_io",
        }
    }
}

/// The current setting and what waits to be sent.
#[derive(Debug, Clone)]
pub struct Status {
    /// Whether this platform offers sharing.
    pub supported: bool,
    /// The stored consent.
    pub consent: Consent,
    /// The consent file.
    pub consent_path: PathBuf,
    /// Queued reports.
    pub outbox: Vec<QueuedReport>,
}

impl Status {
    /// `on`, `off` or `not_answered` (which is off) for people and agents.
    #[must_use]
    pub fn setting(&self) -> &'static str {
        if !self.supported {
            return "unsupported";
        }
        match self.consent.answer {
            Answer::Yes => "on",
            Answer::No => "off",
            Answer::NotAnswered => "not_answered",
        }
    }

    /// One line for `regia doctor` and the status text.
    #[must_use]
    pub fn line(&self) -> String {
        match self.setting() {
            "on" => format!(
                "on: crash and error logs are sent to the Regia team (install {}); `regia logs off` stops it",
                self.consent.install_short().unwrap_or("-")
            ),
            "off" => "off: nothing is sent; `regia logs on` to share crash and error logs".to_owned(),
            "unsupported" => "not offered on this platform; nothing is sent".to_owned(),
            _ => {
                "off (never asked; the default is no): nothing is sent; `regia logs ask` to choose".to_owned()
            }
        }
    }
}

/// A report ready to show and send.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The relay manifest.
    pub manifest: RelayManifest,
    /// The ZIP and its file list.
    pub bundle: Bundle,
}

/// What [`LogSharing::send`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendResult {
    /// The relay took it (202).
    Sent,
    /// The relay refused it for good (400, 413, …); nothing is kept.
    Dropped {
        /// The HTTP status.
        status: u16,
    },
    /// Not sent now; queued in the outbox for a later try.
    Queued {
        /// The outbox id.
        id: String,
        /// Why it was not sent now.
        why: String,
    },
}

impl LogSharing {
    /// The real locations for this user. `Unsupported` off Linux, Windows and macOS.
    ///
    /// # Errors
    /// [`SharingError::Unsupported`] or [`SharingError::NoConfigDir`].
    pub fn detect() -> Result<Self, SharingError> {
        if !super::supported() {
            return Err(SharingError::Unsupported);
        }
        let consent_path = consent::default_path().ok_or(SharingError::NoConfigDir)?;
        let relay_dir = super::paths::relay_dir().ok_or(SharingError::NoConfigDir)?;
        Ok(Self {
            consent_path,
            relay_dir,
            log_dirs: super::paths::log_dirs(),
        })
    }

    /// The outbox.
    #[must_use]
    pub fn outbox(&self) -> Outbox {
        Outbox::in_relay_dir(&self.relay_dir)
    }

    /// The stored consent.
    #[must_use]
    pub fn consent(&self) -> Consent {
        consent::load(&self.consent_path)
    }

    /// The setting and the outbox.
    #[must_use]
    pub fn status(&self) -> Status {
        Status {
            supported: super::supported(),
            consent: self.consent(),
            consent_path: self.consent_path.clone(),
            outbox: self.outbox().list(),
        }
    }

    /// Turns sharing on (`regia logs on`).
    ///
    /// # Errors
    /// Unsupported platform or a write failure.
    pub fn turn_on(&self, tester: Option<&str>) -> Result<Consent, SharingError> {
        if !super::supported() {
            return Err(SharingError::Unsupported);
        }
        Ok(consent::turn_on(&self.consent_path, tester, super::now_unix())?)
    }

    /// Turns sharing off (`regia logs off`): the answer "no", and the install id, `sent.txt` and
    /// the whole outbox deleted, so nothing queued earlier leaves.
    ///
    /// # Errors
    /// A write or delete failure (the answer is saved first).
    pub fn turn_off(&self) -> Result<Consent, SharingError> {
        let consent = consent::turn_off(&self.consent_path, super::now_unix())?;
        self.outbox().clear()?;
        match std::fs::remove_file(self.relay_dir.join(outbox::SENT_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        Ok(consent)
    }

    /// Builds one report (nothing is sent). `extras` may hold `doctor.txt`.
    ///
    /// # Errors
    /// Unsupported platform.
    pub fn prepare(
        &self,
        reason: Reason,
        summary: Option<&str>,
        extras: &[(String, String)],
        scrubber: &Scrubber,
    ) -> Result<Prepared, SharingError> {
        let consent = self.consent();
        let install = consent.install.clone().filter(|_| consent.enabled());
        // Spec 28 § 10.3: the tester login goes through the same scrubber as the summary; a real
        // GitHub login comes out as given.
        let tester = consent
            .tester
            .as_deref()
            .filter(|_| consent.enabled())
            .map(|t| scrubber.scrub_line(&multipart::one_line(t)));
        let summary = summary.map(|s| scrubber.scrub_line(&multipart::one_line(s)));
        let manifest = RelayManifest::new(reason, install, tester, summary.as_deref())
            .ok_or(SharingError::Unsupported)?;
        let bundle = bundle::build(&BundleInput {
            log_dirs: &self.log_dirs,
            extras,
            reason,
            max_bytes: super::MAX_ZIP_BYTES,
            scrubber,
        });
        Ok(Prepared { manifest, bundle })
    }

    /// Sends `prepared` now. A 429, 5xx or network failure queues it in the outbox.
    ///
    /// # Errors
    /// The outbox cannot be written for a report that has to wait.
    pub fn send(&self, prepared: &Prepared, poster: &dyn RelayPoster) -> Result<SendResult, SharingError> {
        let request = multipart::build(&prepared.manifest, &prepared.bundle.zip, "regia-logs.zip");
        match outbox::classify(&poster.post(&request.body, &request.content_type)) {
            Outcome::Sent => Ok(SendResult::Sent),
            Outcome::Dropped { status } => {
                tracing::warn!(target: "regia_crash::relay", status, "log report refused by the relay");
                Ok(SendResult::Dropped { status })
            }
            Outcome::Kept { why, .. } => {
                let id =
                    self.outbox()
                        .enqueue(&prepared.manifest, &prepared.bundle.zip, super::now_unix())?;
                Ok(SendResult::Queued { id, why })
            }
        }
    }

    /// Queues `prepared` without sending (the agent's `logs.send` flushes on a background thread).
    ///
    /// # Errors
    /// The outbox cannot be written.
    pub fn enqueue(&self, prepared: &Prepared) -> Result<String, SharingError> {
        Ok(self
            .outbox()
            .enqueue(&prepared.manifest, &prepared.bundle.zip, super::now_unix())?)
    }

    /// Sends what waits in the outbox and is due. Automatic reports (`crash`, `stall`, `unclean`,
    /// …) leave only while the consent file reads yes; a `manual` report (the user ran
    /// `regia logs send` and saw it) leaves whatever the setting (spec 28 § 10.5). A held report
    /// stays queued: `regia logs off` is what deletes the outbox.
    #[must_use]
    pub fn flush(&self, poster: &dyn RelayPoster) -> FlushSummary {
        let sharing_on = self.consent().enabled();
        self.outbox().flush_where(poster, super::now_unix(), |queued| {
            may_leave(queued.reason, sharing_on)
        })
    }

    /// The editor's next-launch check (spec 28 § 10.5). With sharing on: one report for crash
    /// reports not sent before (`crash`, or `stall` when every new one is a hang report), else one
    /// `unclean` report when the previous run did not finish. Then the outbox is flushed through
    /// [`Self::flush`], which re-reads the consent, so an automatic report queued while sharing was
    /// on stays put once the file reads no. Returns what was queued and what the flush did.
    pub fn on_launch(
        &self,
        previous_unclean: bool,
        scrubber: &Scrubber,
        poster: &dyn RelayPoster,
    ) -> LaunchSummary {
        let mut summary = LaunchSummary::default();
        let consent = self.consent();
        if consent.enabled() {
            let sent = outbox::load_sent(&self.relay_dir);
            let new = bundle::new_reports(&self.log_dirs, &sent);
            let reason = if new.is_empty() {
                previous_unclean.then_some(Reason::Unclean)
            } else if new.iter().all(|r| r.reason == Reason::Stall) {
                Some(Reason::Stall)
            } else {
                Some(Reason::Crash)
            };
            if let Some(reason) = reason {
                let line = match reason {
                    Reason::Unclean => "the previous editor run did not finish".to_owned(),
                    _ => format!("{} new report(s) since the last launch", new.len()),
                };
                match self
                    .prepare(reason, Some(&line), &[], scrubber)
                    .and_then(|p| self.enqueue(&p))
                {
                    Ok(id) => {
                        let keys: Vec<String> = new.iter().map(|r| r.key.clone()).collect();
                        if let Err(error) = outbox::record_sent(&self.relay_dir, &keys) {
                            tracing::warn!(target: "regia_crash::relay", %error, "could not record sent crash reports");
                        }
                        summary.queued = Some((id, reason));
                    }
                    Err(error) => {
                        tracing::warn!(target: "regia_crash::relay", %error, "could not queue the launch report");
                    }
                }
            }
        }
        if !self.outbox().list().is_empty() {
            summary.flush = self.flush(poster);
        }
        summary
    }
}

/// Whether a queued report of `reason` may be posted: automatic ones only while sharing is on,
/// a `manual` one always (the user asked for that one report).
fn may_leave(reason: Reason, sharing_on: bool) -> bool {
    sharing_on || reason == Reason::Manual
}

/// What [`LogSharing::on_launch`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchSummary {
    /// The report queued this launch, if any.
    pub queued: Option<(String, Reason)>,
    /// The flush.
    pub flush: FlushSummary,
}

/// Runs [`LogSharing::on_launch`] on a background thread with the real locations and relay, so the
/// caller's first frame never waits for the network. Does nothing off Linux, Windows and macOS.
pub fn spawn_launch_check(previous_unclean: bool) {
    let Ok(sharing) = LogSharing::detect() else {
        return;
    };
    // Cheap check first: no thread at all when sharing is off and no report the user sent by hand
    // waits (automatic reports never leave while sharing is off).
    if !sharing.consent().enabled() && !sharing.outbox().list().iter().any(|q| may_leave(q.reason, false)) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("regia-log-relay".into())
        .spawn(move || {
            let summary = sharing.on_launch(
                previous_unclean,
                &Scrubber::detect(),
                &outbox::HttpRelay::from_env(),
            );
            tracing::debug!(target: "regia_crash::relay", ?summary, "launch log-sharing check done");
        });
    if let Err(error) = spawned {
        tracing::warn!(target: "regia_crash::relay", %error, "could not start the log-sharing thread");
    }
}
