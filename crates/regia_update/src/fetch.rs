// SPDX-License-Identifier: MPL-2.0
//! The network half of self-update: checking a release source on a thread of its own, and downloading an
//! artifact with resume and a SHA-256 check.
//!
//! Every request goes through [`regia_asset::content::HttpClient`] (the engine's one HTTP stack: `std::net` for
//! loopback `http://`, `ureq` with rustls and the `ring` provider for `https://`). Nothing here points anywhere:
//! the game names every location, product string and credential.
//!
//! - [`Checker::check`] starts the manifest request on a named thread and returns a [`CheckHandle`]; the frame
//!   thread calls [`CheckHandle::poll`], which never blocks. Past the check budget the thread is abandoned and
//!   `poll` reports [`FetchError::TimedOut`], so a slow name lookup or a host that never answers cannot hold the
//!   game.
//! - [`ReleaseSource`] says where the signed manifest and the artifacts live: [`StaticUrl`] for a plain file host,
//!   `GitHubReleases` (feature `github`) for the releases of a GitHub repository.
//! - [`Http::download`] fetches an [`Artifact`] into a folder, resuming a cut transfer, and renames it into place
//!   only after its SHA-256 matches the signed manifest.
//! - [`Credential`] is an access token for one origin. It is sent to that origin only (never to a redirect target
//!   on another host) and is never printed.
//!
//! A proxy from the environment is off unless the game calls [`Checker::with_proxy_from_env`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use regia_asset::content::{DownloadError, GetOptions, HttpClient, HttpUrl};

use crate::hex;
use crate::manifest::{Artifact, MAX_ARCHIVE, MAX_ENVELOPE, url_acceptable};

/// How many redirects a request follows (an API asset redirects once, to its storage host).
const REDIRECTS: u8 = 4;

/// The `User-Agent` when the game sets none.
pub const DEFAULT_USER_AGENT: &str = "regia-update";

/// The check thread's name when the game sets none.
pub const DEFAULT_THREAD_NAME: &str = "regia-update-check";

/// Why a check or a download did not finish. [`std::fmt::Display`] is player-facing US English that names the
/// next step and never a URL, a host or a credential; the `String` details are for logs.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FetchError {
    /// The game's settings were refused (a malformed repository name, URL or token); the text says which.
    Refused(String),
    /// The host could not be reached, or the connection closed early.
    Offline(String),
    /// The host answered with this HTTP status.
    Status(u16),
    /// The host answered with a web page instead of the file (a captive portal or a login page).
    WebPage,
    /// The file is larger than allowed, or not the size the manifest names.
    Size,
    /// The downloaded file does not match the SHA-256 the manifest names.
    Hash,
    /// The download could not be written.
    Disk(String),
    /// The download was cancelled.
    Cancelled,
    /// The check took longer than its budget and was abandoned.
    TimedOut,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Refused(_) => "The update settings are not valid. Reinstall the game or contact its developer.",
            Self::Offline(_) => "Could not reach the update server. Check your connection and try again.",
            Self::Status(401 | 403 | 404) => {
                "The update server did not offer this game's updates. Check your access and try again."
            }
            Self::Status(_) => "The update server had a problem. Try again later.",
            Self::WebPage => {
                "The network answered with a web page. Sign in to the network in your browser, then try again."
            }
            Self::Size | Self::Hash => "The update download was damaged. Try again.",
            Self::Disk(_) => "Could not save the update. Free some disk space and try again.",
            Self::Cancelled => "The update was cancelled.",
            Self::TimedOut => "The update server took too long to answer. Try again later.",
        })
    }
}

impl std::error::Error for FetchError {}

impl From<DownloadError> for FetchError {
    fn from(err: DownloadError) -> Self {
        match err {
            DownloadError::Status(code) => Self::Status(code),
            DownloadError::WebPage => Self::WebPage,
            DownloadError::Size => Self::Size,
            DownloadError::Hash => Self::Hash,
            DownloadError::Disk(why) => Self::Disk(why),
            DownloadError::Cancelled => Self::Cancelled,
            DownloadError::BadPartPath => Self::Refused("partial download path".into()),
            other => Self::Offline(other.to_string()),
        }
    }
}

/// An access token for one origin (scheme, host and port), sent as `Authorization: Bearer <token>`.
///
/// It goes only to requests whose origin is the configured one; a redirect to another origin drops it. `Debug`
/// shows the origin and never the token, and there is no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    origin: String,
    token: String,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// A bearer token for the origin of `origin_url`. The token is trimmed and must be 8 to 4096 characters of
    /// the RFC 6750 token alphabet (letters, digits, `-._~+/`, then `=` padding).
    ///
    /// # Errors
    /// [`FetchError::Refused`] for a URL that does not parse or a token outside that alphabet; the error never
    /// contains the token.
    pub fn bearer(origin_url: &str, token: &str) -> Result<Self, FetchError> {
        let origin = HttpUrl::parse(origin_url)
            .map_err(|_| FetchError::Refused("credential origin".into()))?
            .origin();
        let token = token.trim();
        let body = token.trim_end_matches('=');
        let ok = (8..=4096).contains(&token.len())
            && !body.is_empty()
            && body
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'+' | b'/'));
        if !ok {
            return Err(FetchError::Refused("credential token".into()));
        }
        Ok(Self {
            origin,
            token: token.to_owned(),
        })
    }

    /// The origin this credential is sent to (`https://host:443`).
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// Whether a request to `url` starts on this credential's origin.
    #[must_use]
    pub fn applies_to(&self, url: &str) -> bool {
        HttpUrl::parse(url).is_ok_and(|parsed| parsed.origin() == self.origin)
    }

    fn header(&self) -> (String, String) {
        ("Authorization".to_owned(), format!("Bearer {}", self.token))
    }
}

/// Printable ASCII and spaces, at most 80 characters; [`DEFAULT_USER_AGENT`] when nothing is left.
fn clean_user_agent(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(80)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        DEFAULT_USER_AGENT.to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// The HTTP side a [`ReleaseSource`] and a download use: the engine client, the `User-Agent` and the proxy choice
/// of the [`Checker`] that made it.
#[derive(Clone, Debug)]
pub struct Http {
    client: HttpClient,
    user_agent: String,
}

impl Http {
    fn options(&self, url: &str, headers: &[(&str, &str)], credential: Option<&Credential>) -> GetOptions {
        GetOptions {
            headers: headers
                .iter()
                .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                .collect(),
            origin_headers: credential
                .filter(|c| c.applies_to(url))
                .map(Credential::header)
                .into_iter()
                .collect(),
            user_agent: Some(self.user_agent.clone()),
            max_redirects: REDIRECTS,
        }
    }

    /// GETs a small file of at most `cap` bytes. `Ok(None)` when the host answers `404` or `410` (nothing
    /// published). `credential` is sent only if `url` is on its origin, and never past a redirect to another.
    ///
    /// # Errors
    /// [`FetchError::Offline`], [`FetchError::Status`] for any other non-`200` answer, [`FetchError::WebPage`],
    /// [`FetchError::Size`] past `cap`.
    pub fn get_small(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        credential: Option<&Credential>,
        cap: u64,
    ) -> Result<Option<Vec<u8>>, FetchError> {
        let options = self.options(url, headers, credential);
        let response = self
            .client
            .get_with(url, 0, &options)
            .map_err(FetchError::Offline)?;
        match response.status {
            200 => {}
            404 | 410 => return Ok(None),
            code => return Err(FetchError::Status(code)),
        }
        if response.is_web_page() {
            return Err(FetchError::WebPage);
        }
        if response.content_length.is_some_and(|len| len > cap) {
            return Err(FetchError::Size);
        }
        response.read_capped(cap).map(Some).map_err(|why| {
            if why.contains("longer than") {
                FetchError::Size
            } else {
                FetchError::Offline(why)
            }
        })
    }

    /// Downloads `artifact` from `source` into `dir` as `<sha256 hex>.archive` (the partial file is
    /// `<sha256 hex>.archive.part`), resuming an earlier partial file, and returns the final path once its size
    /// and SHA-256 match the manifest. A file already in place is reused. `progress(done, total)` runs after
    /// every write and returns `false` to cancel. This blocks: run it on a thread of its own.
    ///
    /// # Errors
    /// [`FetchError::Refused`] for an artifact URL outside the manifest rules or a folder that cannot be made,
    /// [`FetchError::Size`] for an artifact over the archive limit, and the download's own errors.
    pub fn download(
        &self,
        source: &dyn ReleaseSource,
        artifact: &Artifact,
        dir: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<PathBuf, FetchError> {
        if artifact.size > MAX_ARCHIVE {
            return Err(FetchError::Size);
        }
        let url = source.artifact_url(artifact);
        if !url_acceptable(&url) {
            return Err(FetchError::Refused("artifact URL".into()));
        }
        std::fs::create_dir_all(dir).map_err(|e| FetchError::Disk(e.to_string()))?;
        let headers = source.artifact_headers();
        let header_refs: Vec<(&str, &str)> = headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        let options = self.options(&url, &header_refs, source.credential());
        let part = dir.join(format!("{}.archive.part", hex::encode(&artifact.sha256)));
        self.client
            .download_to(&url, &options, &part, artifact.size, &artifact.sha256, progress)
            .map_err(FetchError::from)
    }
}

/// Where a game's signed manifest and its artifacts live.
pub trait ReleaseSource: Send + Sync {
    /// The signed manifest envelope (not yet verified: pass it to [`crate::verify`]), or `None` when the source
    /// publishes no release yet. Runs on the check thread.
    ///
    /// # Errors
    /// [`FetchError`] for a network failure or an answer the source does not accept.
    fn manifest(&self, http: &Http) -> Result<Option<Vec<u8>>, FetchError>;

    /// The URL an artifact named by the last manifest is downloaded from.
    fn artifact_url(&self, artifact: &Artifact) -> String;

    /// Extra request headers for artifact downloads.
    fn artifact_headers(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The credential for artifact downloads, sent only to its own origin.
    fn credential(&self) -> Option<&Credential> {
        None
    }
}

/// A manifest at a fixed URL; each artifact is downloaded from the URL the signed manifest gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticUrl {
    manifest_url: String,
}

impl StaticUrl {
    /// The manifest at `manifest_url` (`https://`, or `http://` to this machine for tests).
    ///
    /// # Errors
    /// [`FetchError::Refused`] for a URL that does not parse.
    pub fn new(manifest_url: &str) -> Result<Self, FetchError> {
        HttpUrl::parse(manifest_url).map_err(|_| FetchError::Refused("manifest URL".into()))?;
        Ok(Self {
            manifest_url: manifest_url.to_owned(),
        })
    }

    /// The manifest URL.
    #[must_use]
    pub fn manifest_url(&self) -> &str {
        &self.manifest_url
    }
}

impl ReleaseSource for StaticUrl {
    fn manifest(&self, http: &Http) -> Result<Option<Vec<u8>>, FetchError> {
        http.get_small(&self.manifest_url, &[], None, MAX_ENVELOPE as u64)
    }

    fn artifact_url(&self, artifact: &Artifact) -> String {
        artifact.url.clone()
    }
}

/// Starts update checks. The budget, `User-Agent` and thread name are the game's; nothing here names a host.
#[derive(Clone, Debug)]
pub struct Checker {
    manifest_budget: Duration,
    user_agent: String,
    thread_name: String,
    proxy_from_env: bool,
}

impl Checker {
    /// A checker that abandons a check after `manifest_budget`, with [`DEFAULT_USER_AGENT`],
    /// [`DEFAULT_THREAD_NAME`] and no proxy.
    #[must_use]
    pub fn new(manifest_budget: Duration) -> Self {
        Self {
            manifest_budget,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            thread_name: DEFAULT_THREAD_NAME.to_owned(),
            proxy_from_env: false,
        }
    }

    /// This checker with a `User-Agent` (printable ASCII and spaces, cut at 80 characters).
    #[must_use]
    pub fn user_agent(mut self, user_agent: &str) -> Self {
        self.user_agent = clean_user_agent(user_agent);
        self
    }

    /// This checker naming its thread `name`.
    #[must_use]
    pub fn thread_name(mut self, name: &str) -> Self {
        self.thread_name = name.to_owned();
        self
    }

    /// This checker sending `https://` requests (checks and downloads) through the proxy the environment names
    /// (`ALL_PROXY`, `HTTPS_PROXY` and their lower-case forms). Off by default: an environment variable can
    /// redirect every request, so a game opts in, for example from a player setting.
    #[must_use]
    pub fn with_proxy_from_env(mut self, proxy: bool) -> Self {
        self.proxy_from_env = proxy;
        self
    }

    /// The check budget.
    #[must_use]
    pub fn manifest_budget(&self) -> Duration {
        self.manifest_budget
    }

    /// The HTTP side for downloads and for a [`ReleaseSource`] called directly.
    #[must_use]
    pub fn http(&self) -> Http {
        Http {
            // Loopback `http://` stays open for tests and local servers; no other plain `http://` host is.
            client: HttpClient::default().proxy_from_env(self.proxy_from_env),
            user_agent: self.user_agent.clone(),
        }
    }

    /// Starts `source.manifest` on a thread of its own and returns at once.
    #[must_use]
    pub fn check(&self, source: Arc<dyn ReleaseSource>) -> CheckHandle {
        let deadline = Instant::now() + self.manifest_budget;
        let (send, receive) = mpsc::channel();
        let http = self.http();
        let spawned = std::thread::Builder::new()
            .name(self.thread_name.clone())
            .spawn(move || {
                // The receiver may be gone (the check was abandoned): nothing to report to.
                let _ = send.send(source.manifest(&http));
            });
        let state = match spawned {
            Ok(_) => State::Waiting(receive),
            Err(err) => State::Ready(Err(FetchError::Offline(format!("check thread: {err}")))),
        };
        CheckHandle { state, deadline }
    }
}

enum State {
    Waiting(Receiver<Result<Option<Vec<u8>>, FetchError>>),
    Ready(Result<Option<Vec<u8>>, FetchError>),
    Reported,
}

/// A running check. [`CheckHandle::poll`] never blocks; call it once per frame or on a timer.
pub struct CheckHandle {
    state: State,
    deadline: Instant,
}

impl std::fmt::Debug for CheckHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Waiting(_) => "waiting",
            State::Ready(_) => "ready",
            State::Reported => "reported",
        };
        f.debug_struct("CheckHandle").field("state", &state).finish()
    }
}

impl CheckHandle {
    /// `None` while the check runs; then, once, the signed envelope (`Ok(None)` when nothing is published) or why
    /// the check failed. Past the budget the thread is abandoned (it ends on its own network timeout) and the
    /// result is [`FetchError::TimedOut`]. After the result has been returned, `None` again.
    pub fn poll(&mut self) -> Option<Result<Option<Vec<u8>>, FetchError>> {
        let outcome = match &self.state {
            State::Reported => return None,
            State::Ready(result) => result.clone(),
            State::Waiting(receive) => match receive.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Disconnected) => {
                    Err(FetchError::Offline("the check thread stopped".into()))
                }
                Err(TryRecvError::Empty) if Instant::now() >= self.deadline => Err(FetchError::TimedOut),
                Err(TryRecvError::Empty) => return None,
            },
        };
        self.state = State::Reported;
        Some(outcome)
    }
}
