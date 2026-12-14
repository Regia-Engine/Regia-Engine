// SPDX-License-Identifier: MPL-2.0
//! The injected browser IO seam of the web content loader (ADR-11329).

use std::ops::Range;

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
