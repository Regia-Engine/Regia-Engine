// SPDX-License-Identifier: MPL-2.0
//! Errors from pairing, sealing, serving and receiving a bundle.

use std::fmt;

/// A handoff failure the caller can report or retry.
#[derive(Debug)]
pub enum HandoffError {
    /// A manifest field is missing, inconsistent, or not this schema.
    BadManifest(String),
    /// The pairing URI cannot be read. Parsing does not panic on hostile input.
    BadPayload(String),
    /// The pairing key is past its expiry.
    Expired,
    /// The request did not prove the pairing key.
    Refused,
    /// A sealed chunk or the manifest proof failed authentication.
    Tampered,
    /// The whole-file digest does not match the manifest.
    HashMismatch,
    /// The transfer was cancelled.
    Cancelled,
    /// A serve or receive is already running.
    Busy,
    /// No serve or receive is running.
    NotRunning,
    /// The pairing URI does not fit in a QR symbol.
    Qr(String),
    /// The peer spoke something other than the handoff HTTP subset.
    Protocol(String),
    /// No listed address answered, and discovery found none.
    NoAddress,
    /// Filesystem or socket IO.
    Io(std::io::Error),
}

impl fmt::Display for HandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadManifest(msg) => write!(f, "bad manifest: {msg}"),
            Self::BadPayload(msg) => write!(f, "bad pairing payload: {msg}"),
            Self::Expired => write!(f, "pairing key expired"),
            Self::Refused => write!(f, "pairing proof refused"),
            Self::Tampered => write!(f, "data from the sender failed authentication"),
            Self::HashMismatch => write!(f, "bundle digest does not match the manifest"),
            Self::Cancelled => write!(f, "handoff cancelled"),
            Self::Busy => write!(f, "a handoff is already running"),
            Self::NotRunning => write!(f, "no handoff is running"),
            Self::Qr(msg) => write!(f, "QR encode failed: {msg}"),
            Self::Protocol(msg) => write!(f, "handoff protocol: {msg}"),
            Self::NoAddress => write!(f, "no pairing address answered"),
            Self::Io(err) => write!(f, "handoff io: {err}"),
        }
    }
}

impl std::error::Error for HandoffError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for HandoffError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Lock `mutex`, keeping the guard if a previous holder panicked.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
