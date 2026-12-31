// SPDX-License-Identifier: MPL-2.0
//! The injected browser IO seam of the web content loader (ADR-11329).

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::task::{Context, Poll, Waker};

use serde::{Deserialize, Serialize};

/// Identifies one started [`WebIoOp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WebIoId(pub u64);

/// A Cache API entry: game id + origin + generation + build hash + chunk file name. Entries of
/// different generations never share a key, even when a newer generation reuses the build string,
/// so staging a generation never touches the playable one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WebCacheKey {
    /// Game id.
    pub game_id: String,
    /// Page origin (`https://host:port`).
    pub origin: String,
    /// Generation number the entry belongs to.
    pub generation: u64,
    /// Build hash of the generation the entry belongs to.
    pub build: String,
    /// Chunk file name ([`super::WebChunkIndex::chunk_file_name`]).
    pub path: String,
}

impl WebCacheKey {
    /// The request path the browser host stores the entry under in its Cache API bucket
    /// (`regia-web/<game>/<generation>/<build>/<path>`; the bucket itself is per origin).
    #[must_use]
    pub fn request_path(&self) -> String {
        format!(
            "regia-web/{}/{}/{}/{}",
            self.game_id, self.generation, self.build, self.path
        )
    }
}

/// The installed generation of a game on one origin: the pointer the browser host keeps next to
/// the cache. Moving it is the commit of an install.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPointer {
    /// Monotonic generation number from the package manifest.
    pub generation: u64,
    /// Build hash.
    pub build: String,
}

impl WebPointer {
    /// The path a browser host stores the pointer of `game_id` under, next to the cache entries.
    /// No [`WebCacheKey::request_path`] equals it.
    #[must_use]
    pub fn request_path(game_id: &str) -> String {
        format!("regia-web/{game_id}/installed.json")
    }

    /// Reads a stored pointer. Damaged bytes are no pointer: the next install then writes a good one.
    #[must_use]
    pub fn from_stored(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }

    /// The compare half of [`WebIoOp::SwapPointer`]: the bytes to store when the `stored` pointer is
    /// still `expected`.
    ///
    /// # Errors
    ///
    /// The pointer that is there instead ([`WebIoEvent::Conflict`]).
    pub fn swap(&self, stored: Option<&[u8]>, expected: Option<&Self>) -> Result<Vec<u8>, Option<Self>> {
        let current = stored.and_then(Self::from_stored);
        if current.as_ref() != expected {
            return Err(current);
        }
        serde_json::to_vec(self).map_err(|_| current)
    }
}

/// Parses `Content-Range: bytes <start>-<end>/<total>` into `(start, end exclusive, total)`. `None`
/// for an unknown total or a malformed or inverted range.
#[must_use]
pub fn parse_content_range(header: &str) -> Option<(u64, u64, u64)> {
    let (range, total) = header.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let (first, last): (u64, u64) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
    let total: u64 = total.trim().parse().ok()?;
    (first <= last && last < total).then(|| (first, last + 1, total))
}

/// One asynchronous browser operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebIoOp {
    /// HTTP GET of `url` (same origin or allowlisted), optionally with a `Range` header. The host
    /// must stop reading once `max_bytes` arrived and report the rest as more `Data`.
    Fetch {
        /// Request URL.
        url: String,
        /// Byte range for a `Range: bytes=start-(end-1)` header.
        range: Option<Range<u64>>,
        /// Cap the loader enforces; a host may also pass it to its stream reader.
        max_bytes: u64,
    },
    /// Cache API match.
    CacheGet {
        /// Entry key.
        key: WebCacheKey,
    },
    /// Cache API put.
    CachePut {
        /// Entry key.
        key: WebCacheKey,
        /// Verified bytes.
        bytes: Vec<u8>,
    },
    /// Cache API delete (a damaged entry, or an old generation's entry after a commit).
    CacheDelete {
        /// Entry key.
        key: WebCacheKey,
    },
    /// Reads the installed generation pointer.
    ReadPointer {
        /// Game id.
        game_id: String,
        /// Page origin.
        origin: String,
    },
    /// Moves the pointer to `new` only if it is still `expected` (compare and swap; the host
    /// serializes it across tabs, e.g. with a Web Lock).
    SwapPointer {
        /// Game id.
        game_id: String,
        /// Page origin.
        origin: String,
        /// The pointer the install started from.
        expected: Option<WebPointer>,
        /// The new pointer.
        new: WebPointer,
    },
}

/// What polling a started operation returns. One event per poll; terminal events are `Done`,
/// `Miss`, `Pointer`, `Conflict` and `Failed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebIoEvent {
    /// Nothing new yet.
    Pending,
    /// HTTP response head.
    Head {
        /// HTTP status.
        status: u16,
        /// `Content-Length`, when the server sent one.
        content_length: Option<u64>,
        /// Parsed `Content-Range: bytes start-end/total` as `(start, end exclusive, total)`.
        content_range: Option<(u64, u64, u64)>,
    },
    /// The next body bytes (fetch or cache get).
    Data(Vec<u8>),
    /// The body ended, or a put/delete/swap completed.
    Done,
    /// The cache has no such entry.
    Miss,
    /// Result of [`WebIoOp::ReadPointer`].
    Pointer(Option<WebPointer>),
    /// [`WebIoOp::SwapPointer`] refused: the pointer is not the expected one any more.
    Conflict(Option<WebPointer>),
    /// The operation failed. `offline` is the browser's offline signal (`navigator.onLine` false
    /// or a network error while offline), which turns a cache miss into an explicit offline miss.
    Failed {
        /// The browser reports no network.
        offline: bool,
        /// Reason text.
        reason: String,
    },
}

impl WebIoEvent {
    /// True for the last event of an operation.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Done | Self::Miss | Self::Pointer(_) | Self::Conflict(_) | Self::Failed { .. }
        )
    }
}

/// The started operations of a browser host and the events their callbacks delivered. The callback
/// side pushes, [`WebIo::poll`] takes, and a callback that arrives after its operation was aborted is
/// refused.
#[derive(Debug, Default)]
pub struct WebIoTable {
    last: u64,
    ops: BTreeMap<u64, VecDeque<WebIoEvent>>,
    waker: Option<Waker>,
}

impl WebIoTable {
    /// Registers a new operation.
    pub fn open(&mut self) -> WebIoId {
        self.last += 1;
        self.ops.insert(self.last, VecDeque::new());
        WebIoId(self.last)
    }

    /// Queues an event of `id` and wakes [`Self::poll_ready`]. False when the operation is gone or
    /// already ended: the callback should stop.
    pub fn push(&mut self, id: WebIoId, event: WebIoEvent) -> bool {
        let Some(queue) = self.ops.get_mut(&id.0) else {
            return false;
        };
        if queue.back().is_some_and(WebIoEvent::is_terminal) {
            return false;
        }
        queue.push_back(event);
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
        true
    }

    /// The next event of `id` ([`WebIo::poll`]); the last one also forgets the operation.
    pub fn poll(&mut self, id: WebIoId) -> WebIoEvent {
        let Some(queue) = self.ops.get_mut(&id.0) else {
            return WebIoEvent::Failed {
                offline: false,
                reason: "unknown operation".to_owned(),
            };
        };
        let event = queue.pop_front().unwrap_or(WebIoEvent::Pending);
        if event.is_terminal() {
            self.ops.remove(&id.0);
        }
        event
    }

    /// Forgets `id` and its events. Returns whether it was open.
    pub fn close(&mut self, id: WebIoId) -> bool {
        self.ops.remove(&id.0).is_some()
    }

    /// Number of operations that have not ended or been closed.
    #[must_use]
    pub fn open_ops(&self) -> usize {
        self.ops.len()
    }

    /// Ready while an operation has an event to take, or when none is open. One task waits at a time:
    /// a later caller replaces the waker.
    pub fn poll_ready(&mut self, cx: &Context<'_>) -> Poll<()> {
        if self.ops.is_empty() || self.ops.values().any(|q| !q.is_empty()) {
            return Poll::Ready(());
        }
        self.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// The browser seam: start an operation, poll it, abort it. The browser host implements it over
/// `fetch` + `AbortController`, `caches` and its pointer store, completing promises into a table
/// that `poll` drains; [`super::testing::MemoryWebIo`] is the deterministic double.
pub trait WebIo {
    /// Starts `op`.
    fn start(&mut self, op: WebIoOp) -> WebIoId;
    /// Next event of `id`. Polling a finished or unknown id returns `Failed`.
    fn poll(&mut self, id: WebIoId) -> WebIoEvent;
    /// Aborts `id` (an `AbortController.abort()` for a fetch); later polls are not made.
    fn abort(&mut self, id: WebIoId);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_hands_out_events_in_order_and_refuses_late_callbacks() {
        let mut table = WebIoTable::default();
        let (a, b) = (table.open(), table.open());
        assert_eq!(table.poll(a), WebIoEvent::Pending);
        assert!(table.push(a, WebIoEvent::Data(vec![1])));
        assert!(table.push(a, WebIoEvent::Done));
        assert!(!table.push(a, WebIoEvent::Data(vec![2])), "a has ended");
        assert!(table.close(b));
        assert!(!table.push(b, WebIoEvent::Done), "b was aborted");
        assert!(!table.close(b));
        assert_eq!(table.poll(a), WebIoEvent::Data(vec![1]));
        assert_eq!(table.poll(a), WebIoEvent::Done);
        assert!(matches!(table.poll(a), WebIoEvent::Failed { offline: false, .. }));
        assert_eq!(table.open_ops(), 0);
    }

    #[test]
    fn waiting_ends_with_the_next_event() {
        struct Count(std::sync::atomic::AtomicU32);
        impl std::task::Wake for Count {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let count = std::sync::Arc::new(Count(0.into()));
        let waker = Waker::from(count.clone());
        let cx = Context::from_waker(&waker);
        let mut table = WebIoTable::default();
        assert_eq!(table.poll_ready(&cx), Poll::Ready(()), "nothing to wait for");
        let id = table.open();
        assert_eq!(table.poll_ready(&cx), Poll::Pending);
        table.push(id, WebIoEvent::Miss);
        assert_eq!(count.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(table.poll_ready(&cx), Poll::Ready(()));
    }

    #[test]
    fn a_pointer_moves_only_from_the_expected_one() {
        let pointer = |generation| WebPointer {
            generation,
            build: format!("b{generation}"),
        };
        let (one, two) = (pointer(1), pointer(2));
        let stored = one.swap(None, None).expect("a first install");
        assert_eq!(WebPointer::from_stored(&stored), Some(one.clone()));
        assert_eq!(two.swap(Some(&stored), None), Err(Some(one.clone())));
        assert!(two.swap(Some(&stored), Some(&one)).is_ok());
        // Damaged storage reads as no pointer, so it cannot block every later install.
        assert!(two.swap(Some(b"{\"gener"), None).is_ok());
        assert_eq!(two.swap(None, Some(&one)), Err(None));
    }

    #[test]
    fn content_ranges_parse() {
        assert_eq!(parse_content_range("bytes 0-99/200"), Some((0, 100, 200)));
        for bad in [
            "bytes 0-99/*",
            "bytes */200",
            "bytes 5-4/200",
            "bytes 0-200/200",
            "bytes 0-18446744073709551615/18446744073709551615",
            "items 0-9/10",
            "",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
    }
}
