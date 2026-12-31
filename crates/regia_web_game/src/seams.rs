// SPDX-License-Identifier: MPL-2.0
//! Asynchronous byte-source and save-storage seams for the later browser lanes (spec 141 §§ 5, 8,
//! ADR-11334).
//!
//! These are interfaces, not implementations: P2 `v09-web-assets` implements [`ByteSource`] over HTTP
//! fetch and the Cache API, and P2 `v09-web-storage-lifecycle` implements [`SaveStorage`] over OPFS and
//! IndexedDB. Both return local (non-`Send`) futures that a host runs on its
//! [`crate::tasks::TaskQueue`]; neither blocks. The in-memory implementations here
//! ([`MemorySource`], [`MemoryStorage`]) are the injected test doubles with failure injection, so
//! failure paths (quota, offline, integrity) are testable without a browser. Nothing here claims a
//! browser source or store exists yet.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

/// A local boxed future (browser promises are not `Send`).
pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

/// One byte request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRequest {
    /// Package-relative path (no scheme, no `..`).
    pub path: String,
    /// Refuse a response larger than this many bytes.
    pub max_bytes: u64,
}

/// Why a [`ByteSource`] request failed. [`SourceError::code`] is the agent-protocol error code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceError {
    /// The path does not exist.
    NotFound(String),
    /// The response would exceed the request's byte limit.
    TooLarge {
        /// The requested path.
        path: String,
        /// The request's limit.
        max_bytes: u64,
    },
    /// The bytes failed verification.
    Integrity(String),
    /// Offline and not cached.
    Offline(String),
    /// The path is not allowed (traversal, scheme, origin).
    Denied(String),
}

impl SourceError {
    /// The lowercase agent error code (`book/agents/web-games.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "web_asset_missing",
            Self::TooLarge { .. } => "web_asset_too_large",
            Self::Integrity(_) => "web_asset_integrity",
            Self::Offline(_) => "web_asset_offline",
            Self::Denied(_) => "web_asset_denied",
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(path) => write!(f, "{path}: not found"),
            Self::TooLarge { path, max_bytes } => write!(f, "{path}: larger than {max_bytes} bytes"),
            Self::Integrity(path) => write!(f, "{path}: failed verification"),
            Self::Offline(path) => write!(f, "{path}: offline and not cached"),
            Self::Denied(path) => write!(f, "{path}: not allowed"),
        }
    }
}

impl std::error::Error for SourceError {}

/// Asynchronous read-only bytes (packages, chunks).
pub trait ByteSource {
    /// Fetches `request`. Dropping the future cancels the request.
    fn fetch(&self, request: SourceRequest) -> LocalFuture<Result<Vec<u8>, SourceError>>;
}

/// Checks a package-relative path: non-empty, relative, no `..`, no backslash, no scheme or query.
///
/// Also refused, because a browser's URL parser rewrites them and could turn a checked path into one
/// that leaves the package: `%` (`%2e%2e` is parsed as `..`), ASCII control characters (tab and newline
/// are removed wherever they are) and a space at either end (it is trimmed).
pub fn check_path(path: &str) -> Result<(), SourceError> {
    let bad = path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains(':')
        || path.contains('?')
        || path.contains('#')
        || path.contains('%')
        || path.contains(|c: char| c.is_ascii_control())
        || path.starts_with(' ')
        || path.ends_with(' ')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if bad {
        Err(SourceError::Denied(path.to_owned()))
    } else {
        Ok(())
    }
}

/// An in-memory [`ByteSource`] with an offline switch, for tests and the native fixture.
#[derive(Clone, Debug, Default)]
pub struct MemorySource {
    files: Rc<RefCell<BTreeMap<String, Vec<u8>>>>,
    offline: Rc<RefCell<bool>>,
}

impl MemorySource {
    /// An empty source.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces a file.
    pub fn insert(&self, path: &str, bytes: Vec<u8>) {
        self.files.borrow_mut().insert(path.to_owned(), bytes);
    }

    /// Makes every fetch fail as offline (`true`) or work again (`false`).
    pub fn set_offline(&self, offline: bool) {
        *self.offline.borrow_mut() = offline;
    }
}

impl ByteSource for MemorySource {
    fn fetch(&self, request: SourceRequest) -> LocalFuture<Result<Vec<u8>, SourceError>> {
        let result = check_path(&request.path).and_then(|()| {
            if *self.offline.borrow() {
                return Err(SourceError::Offline(request.path.clone()));
            }
            let files = self.files.borrow();
            let bytes = files
                .get(&request.path)
                .ok_or_else(|| SourceError::NotFound(request.path.clone()))?;
            if bytes.len() as u64 > request.max_bytes {
                return Err(SourceError::TooLarge {
                    path: request.path.clone(),
                    max_bytes: request.max_bytes,
                });
            }
            Ok(bytes.clone())
        });
        Box::pin(std::future::ready(result))
    }
}

/// A stable save slot id: lowercase ascii letters, digits, `_` and `-`, 1..=64 bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SaveSlot(String);

impl SaveSlot {
    /// Validates `id`.
    pub fn new(id: &str) -> Result<Self, StorageError> {
        let ok = (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
        if ok {
            Ok(Self(id.to_owned()))
        } else {
            Err(StorageError::InvalidSlot(id.to_owned()))
        }
    }

    /// The id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a [`SaveStorage`] call failed. [`StorageError::code`] is the agent-protocol error code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StorageError {
    /// The origin's quota refused the write; the previous save is intact.
    Quota,
    /// No persistent store (private mode, API absent): play continues unsaved.
    Unavailable,
    /// The stored bytes failed their checksum.
    Corrupt(String),
    /// The slot id is invalid.
    InvalidSlot(String),
}

impl StorageError {
    /// The lowercase agent error code (`book/agents/web-games.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Quota => "web_storage_quota",
            Self::Unavailable => "web_storage_unavailable",
            Self::Corrupt(_) => "web_storage_corrupt",
            Self::InvalidSlot(_) => "web_storage_invalid_slot",
        }
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quota => f.write_str("storage quota exceeded; the previous save is kept"),
            Self::Unavailable => f.write_str("no persistent storage; the game is not saved"),
            Self::Corrupt(slot) => write!(f, "save {slot} failed its checksum"),
            Self::InvalidSlot(slot) => write!(f, "invalid save slot id {slot:?}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// Asynchronous save storage: whole-blob reads and writes per slot. A write either commits all bytes
/// or leaves the previous blob readable.
pub trait SaveStorage {
    /// Reads a slot (`None` when it was never written).
    fn read(&self, slot: &SaveSlot) -> LocalFuture<Result<Option<Vec<u8>>, StorageError>>;
    /// Writes a slot.
    fn write(&self, slot: &SaveSlot, bytes: Vec<u8>) -> LocalFuture<Result<(), StorageError>>;
}

/// An in-memory [`SaveStorage`] with a byte quota and an unavailable switch, for failure-path tests.
#[derive(Clone, Debug, Default)]
pub struct MemoryStorage {
    slots: Rc<RefCell<BTreeMap<SaveSlot, Vec<u8>>>>,
    quota: Rc<RefCell<Option<u64>>>,
    unavailable: Rc<RefCell<bool>>,
}

impl MemoryStorage {
    /// An empty store without a quota.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Limits the total stored bytes (`None`: unlimited).
    pub fn set_quota(&self, bytes: Option<u64>) {
        *self.quota.borrow_mut() = bytes;
    }

    /// Makes every call fail as unavailable (`true`) or work again (`false`).
    pub fn set_unavailable(&self, unavailable: bool) {
        *self.unavailable.borrow_mut() = unavailable;
    }
}

impl SaveStorage for MemoryStorage {
    fn read(&self, slot: &SaveSlot) -> LocalFuture<Result<Option<Vec<u8>>, StorageError>> {
        let result = if *self.unavailable.borrow() {
            Err(StorageError::Unavailable)
        } else {
            Ok(self.slots.borrow().get(slot).cloned())
        };
        Box::pin(std::future::ready(result))
    }

    fn write(&self, slot: &SaveSlot, bytes: Vec<u8>) -> LocalFuture<Result<(), StorageError>> {
        let result = if *self.unavailable.borrow() {
            Err(StorageError::Unavailable)
        } else {
            let mut slots = self.slots.borrow_mut();
            let others: u64 = slots
                .iter()
                .filter(|(key, _)| *key != slot)
                .map(|(_, blob)| blob.len() as u64)
                .sum();
            let over = self
                .quota
                .borrow()
                .is_some_and(|quota| others + bytes.len() as u64 > quota);
            if over {
                Err(StorageError::Quota)
            } else {
                slots.insert(slot.clone(), bytes);
                Ok(())
            }
        };
        Box::pin(std::future::ready(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_with_traversal_schemes_or_empty_parts_are_denied() {
        for bad in [
            "",
            "/abs",
            "a/../b",
            "./a",
            "a//b",
            "http://x/a",
            "a\\b",
            "a?b",
            "a#b",
            // A URL parser drops tabs and line breaks anywhere, and spaces and control characters
            // at the ends; it reads an escaped dot as a dot.
            "\t/x",
            ".\t./a",
            ".\n./a",
            "a\r/b",
            "\0/x",
            " /x",
            "a/.. ",
            "%2e%2e/a",
            ".%2E/a",
            "a%2fb",
        ] {
            assert!(matches!(check_path(bad), Err(SourceError::Denied(_))), "{bad:?}");
        }
        for good in ["packs/startup.pack", "packs/été 1/a+b.pack", "..a/b.."] {
            assert_eq!(check_path(good), Ok(()), "{good:?}");
        }
    }

    #[test]
    fn save_slot_ids_are_validated() {
        assert!(SaveSlot::new("slot_1-a").is_ok());
        for bad in ["", "Slot", "a b", "../x"] {
            assert_eq!(SaveSlot::new(bad), Err(StorageError::InvalidSlot(bad.to_owned())));
        }
    }
}
