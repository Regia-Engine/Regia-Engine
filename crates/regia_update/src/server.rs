// SPDX-License-Identifier: MPL-2.0
//! Opt-in self-install for a dedicated server, run at start before the server opens a port.
//!
//! [`at_start`] finishes or undoes an earlier update, then installs a newer signed release into the server's own
//! release install and asks the caller to start again from the new files with the game's "fresh start" variable
//! set. The new server keeps the update once it has run for [`CONFIRM_AFTER`] ([`confirm_later`]); a server that
//! stops before that (a crash at start, which a supervisor such as systemd restarts) finds the update still on
//! probation at its next start, puts the old version back and starts that. The rolled-back version is not
//! installed again.
//!
//! Every line goes to the caller's `say` as one player-facing sentence that names the product, with the
//! diagnostic detail (an error's cause, the release owner's halt message) beside it.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use semver::Version;

use crate::fetch::{FetchError, Http, ReleaseSource};
use crate::install::{CONFIRM_LOCK_WAIT, Install, InstallLayout, Mode, Phase, mode};
use crate::manifest::{Decision, Trust, decide, platform_key, verify};

/// How long a new server runs before the update is kept, unless the game passes its own time to
/// [`confirm_later`].
pub const CONFIRM_AFTER: Duration = Duration::from_secs(30);

/// The release install a server executable at `exe` belongs to: `<root>/<bin_dir>/<server>` or `<root>/<server>`,
/// where `<root>` holds the layout's version file.
#[must_use]
pub fn install_root(exe: &Path, layout: &InstallLayout) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let in_bin = layout
        .bin_dir
        .as_ref()
        .is_some_and(|bin| dir.file_name().is_some_and(|name| name == bin.as_str()));
    let root = if in_bin { dir.parent()? } else { dir };
    root.join(&layout.version_file)
        .is_file()
        .then(|| root.to_path_buf())
}

/// What the server does after [`at_start`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// Run as usual (nothing to do, or a line already said why not).
    Serve,
    /// Run, and keep the update once this server has run for a while ([`confirm_later`]).
    ServeOnProbation,
    /// Start the executable again from the same path: the new version (`fresh`: set the game's fresh-start
    /// variable) or, after a rollback, the old one.
    Restart {
        /// The new version's first start.
        fresh: bool,
    },
}

/// What [`at_start`] needs. Every name comes from the game.
pub struct Start<'a> {
    /// The HTTP side ([`crate::Checker::http`]).
    pub http: &'a Http,
    /// Where the signed manifest and its archives live.
    pub source: &'a dyn ReleaseSource,
    /// The keys and signing context the game trusts.
    pub trust: &'a Trust,
    /// The install's names.
    pub layout: &'a InstallLayout,
    /// The server executable's name without the platform suffix; a release without it is not installed.
    pub server: &'a str,
    /// This server's version.
    pub current: &'a Version,
    /// The release install ([`install_root`]).
    pub root: &'a Path,
    /// The environment variable the caller sets on a [`Next::Restart`] with `fresh`: the new version's first
    /// start, whose probation is not a crash to roll back.
    pub fresh_env: &'a str,
    /// Environment lookup (the fresh-start variable and the [`mode`] rules).
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
}

impl std::fmt::Debug for Start<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Start")
            .field("server", &self.server)
            .field("current", &self.current)
            .field("root", &self.root)
            .field("fresh_env", &self.fresh_env)
            .finish_non_exhaustive()
    }
}

/// One line for the server log: a player-facing sentence, and the diagnostic detail when there is one.
pub type Say<'a> = dyn FnMut(&str, Option<&str>) + 'a;

/// The opt-in start: finishes or undoes an update, else installs a newer release. A start that undid a cut-off
/// update asks for a restart, because the running program may be the version it just moved away; a start whose
/// recovery failed serves and installs nothing, so the files that lead back stay. Holds the install's update lock
/// ([`Install::lock`]) throughout, so a second server started from the same install waits, saying so once.
pub fn at_start(start: &Start<'_>, say: &mut Say<'_>) -> Next {
    let product = &start.layout.product;
    let install = Install::new(start.root, start.layout);
    // Held until this returns: two servers started from one install at once would otherwise download into one
    // file, and one's swap would clear the `previous/` folder the other's swap is filling.
    let _lock = install.lock(&mut || {
        say(
            &format!(
                "Another {product} server is updating this install, so this one waits for it to finish."
            ),
            None,
        );
    });
    match install.recover() {
        // The journal is gone (`recover` reports one that stays as an error), so the next start does not come here.
        Some(Ok(journal)) => {
            say(
                &format!(
                    "The {product} {} update was cut off, so {product} {} is back in place.",
                    journal.to, journal.from
                ),
                None,
            );
            return Next::Restart { fresh: false };
        }
        Some(Err(err)) => {
            say(err.message(), Some(err.detail()));
            return Next::Serve;
        }
        None => {}
    }
    if let Some(journal) = install.journal()
        && journal.phase == Phase::Probation
    {
        let fresh = (start.env)(start.fresh_env).is_some_and(|value| !value.is_empty());
        if fresh {
            return Next::ServeOnProbation;
        }
        return match install.roll_back() {
            Ok(journal) => {
                say(
                    &format!(
                        "{product} {} stopped before it was up, so the server went back to {product} {}.",
                        journal.to, journal.from
                    ),
                    None,
                );
                Next::Restart { fresh: false }
            }
            Err(err) => {
                say(err.message(), Some(err.detail()));
                Next::Serve
            }
        };
    }
    install.tidy(None);
    if install_newer(start, &install, say) {
        Next::Restart { fresh: true }
    } else {
        Next::Serve
    }
}

/// Installs a newer release; `true` when one is in place and the server must start again.
fn install_newer(start: &Start<'_>, install: &Install, say: &mut Say<'_>) -> bool {
    let product = &start.layout.product;
    let current = start.current;
    let keeps = format!("{product} {current} keeps running");
    let envelope = match start.source.manifest(start.http) {
        Ok(Some(envelope)) => envelope,
        Ok(None) => return false,
        Err(err) => {
            say(
                &format!("{product} could not check for updates, so {keeps}."),
                Some(&format!("{err:?}")),
            );
            return false;
        }
    };
    let manifest = match verify(&envelope, start.trust) {
        Ok(manifest) => manifest,
        Err(err) => {
            say(
                &format!("{product} could not verify its update, so {keeps}."),
                Some(&format!("{err:?}")),
            );
            return false;
        }
    };
    let bad = install.bad_version();
    let (version, artifact) = match decide(&manifest, current, current, &platform_key(), bad.as_ref()) {
        Decision::UpToDate => return false,
        Decision::Halted(message) => {
            let detail = (!message.is_empty()).then_some(message);
            say(
                &format!("The {product} release owner paused updates, so {keeps}."),
                detail.as_deref(),
            );
            return false;
        }
        Decision::KnownBad(version) => {
            say(
                &format!(
                    "{product} {version} did not start here before, so the server stays on {product} {current}."
                ),
                None,
            );
            return false;
        }
        Decision::NoBuild(version) | Decision::LauncherTooOld(version) => {
            say(
                &format!("{product} {version} has no download this server can install, so {keeps}."),
                None,
            );
            return false;
        }
        Decision::Install(version, artifact) => (version, artifact),
    };
    if let Mode::CheckOnly(reason) = mode(start.root, start.layout, start.env) {
        say(&reason, Some(&format!("{version} is available")));
        return false;
    }
    let Some(kind) = artifact.kind() else {
        say(
            &format!("{product} {version} comes in a download this server cannot open, so {keeps}."),
            Some(&artifact.url),
        );
        return false;
    };
    say(
        &format!(
            "Downloading {product} {version} ({:.1} MB).",
            artifact.size as f64 / 1e6
        ),
        None,
    );
    let mut last_tenth = 0;
    let mut progress = |done: u64, total: u64| {
        let tenth = done.saturating_mul(10) / total.max(1);
        if tenth > last_tenth && tenth < 10 {
            last_tenth = tenth;
            say(
                &format!("Downloading {product} {version}: {}%.", tenth * 10),
                None,
            );
        }
        true
    };
    let archive = match start
        .http
        .download(start.source, &artifact, &install.downloads(), &mut progress)
    {
        Ok(archive) => archive,
        Err(err) => {
            let what = if matches!(err, FetchError::Cancelled) {
                "the download was cancelled"
            } else {
                "the download did not finish"
            };
            say(
                &format!("{product} {version} was not installed because {what}, so {keeps}."),
                Some(&format!("{err:?}")),
            );
            return false;
        }
    };
    let staged = match install.stage(kind, &archive, &version) {
        Ok(staged) => staged,
        Err(err) => {
            say(err.message(), Some(err.detail()));
            return false;
        }
    };
    let server = format!("{}{}", start.server, std::env::consts::EXE_SUFFIX);
    let in_bin = start
        .layout
        .bin_dir
        .as_ref()
        .is_some_and(|bin| staged.join(bin).join(&server).is_file());
    if !in_bin && !staged.join(&server).is_file() {
        install.tidy(None);
        say(
            &format!("The {product} {version} download has no server program, so {keeps}."),
            Some(&server),
        );
        return false;
    }
    if let Err(err) = install.swap(current, &version) {
        say(err.message(), Some(err.detail()));
        return false;
    }
    install.tidy(Some(&archive));
    say(
        &format!("{product} {current} was updated to {version}, and the server is starting it."),
        None,
    );
    true
}

/// Keeps the update once this server has run for `after` ([`CONFIRM_AFTER`] unless the game picks its own): a
/// thread that waits, then confirms. Joining the handle waits for the confirmation.
///
/// Only the update that is on probation now is confirmed, and only under the update lock: when another start of
/// this install rolled it back or began another update in the meantime, nothing changes. When another process holds
/// the lock for more than five seconds the update stays on probation, and the next start without the fresh-start
/// variable rolls it back.
///
/// # Errors
/// The thread could not be started.
pub fn confirm_later(
    root: &Path,
    layout: &InstallLayout,
    after: Duration,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let install = Install::new(root, layout);
    let expected = install
        .journal()
        .filter(|journal| journal.phase == Phase::Probation);
    std::thread::Builder::new()
        .name("update-confirm".into())
        .spawn(move || {
            std::thread::sleep(after);
            if let Some(expected) = expected
                && !install.confirm_expected(&expected, CONFIRM_LOCK_WAIT)
            {
                tracing::warn!(
                    "the update to {} stays on probation: another process holds the update lock",
                    expected.to
                );
            }
        })
}
