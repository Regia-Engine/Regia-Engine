// SPDX-License-Identifier: MPL-2.0
//! [`MemoryWebIo`]: a deterministic in-memory [`WebIo`] for tests of the web content loader and
//! of browser hosts that embed it. It models the server behaviors spec 141 § 2.3 names (range
//! support, a server that ignores `Range`, a host without range support that serves chunk files),
//! offline, damaged cache entries, a full quota and responses longer than announced.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::io::{WebCacheKey, WebIo, WebIoEvent, WebIoId, WebIoOp, WebPointer};

/// How the in-memory server answers a `Range` request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryServerMode {
    /// `206 Partial Content` with `Content-Range`.
    #[default]
    Ranges,
    /// Ignores `Range`: `200 OK` with the whole file (a CDN without range support).
    IgnoresRange,
}

/// Deterministic in-memory browser: an HTTP server, a Cache API bucket and a pointer store.
#[derive(Debug, Default)]
pub struct MemoryWebIo {
    /// Served files by URL.
    pub files: BTreeMap<String, Vec<u8>>,
    /// Range behavior of the server.
    pub mode: MemoryServerMode,
    /// Every fetch fails with the offline signal.
    pub offline: bool,
    /// Body bytes per `Data` event (0 = the whole body in one event).
    pub piece: usize,
    /// Cache puts fail (quota exceeded).
    pub fail_puts: bool,
    /// Fetches stay `Pending` until [`Self::release`] (to observe in-flight cancellation).
    pub hold_fetches: bool,
    /// Omit `Content-Length` (a chunked response).
    pub no_content_length: bool,
    /// Cache entries by [`WebCacheKey::request_path`].
    pub cache: BTreeMap<String, Vec<u8>>,
    /// The installed generation per (game, origin).
    pub pointers: BTreeMap<(String, String), WebPointer>,
    /// Per-URL count of upcoming fetches whose body gets one byte flipped.
    pub corrupt_fetches: BTreeMap<String, u32>,
    /// Per-URL extra bytes appended to the body without being announced in `Content-Length`.
    pub trailing_garbage: BTreeMap<String, usize>,
    /// Cache matches answer with a `Head { status: 200 }` before the body (a host that forwards
    /// the cached Response's status).
    pub cache_heads: bool,
    /// Cache request paths whose next match fails with a storage read error (not a miss).
    pub cache_read_errors: BTreeSet<String>,
    /// Deterministic log of started operations (`fetch <url> <range>`, `get <key>`, ...).
    pub log: Vec<String>,
    /// Body bytes the server emitted (aborted transfers stop counting at the abort).
    pub bytes_served: u64,
    /// Number of aborted operations.
    pub aborted: u64,
    next: u64,
    ops: BTreeMap<u64, VecDeque<WebIoEvent>>,
    held: BTreeMap<u64, bool>,
}

impl MemoryWebIo {
    /// An empty browser with the given server mode.
    #[must_use]
    pub fn new(mode: MemoryServerMode) -> Self {
        Self {
            mode,
            ..Self::default()
        }
    }

    /// Serves `bytes` at `url`.
    pub fn serve(&mut self, url: impl Into<String>, bytes: Vec<u8>) {
        self.files.insert(url.into(), bytes);
    }

    /// Releases every held fetch.
    pub fn release(&mut self) {
        self.held.clear();
    }

    /// Flips one byte of the cached entry stored under `request_path` (a damaged Cache API
    /// entry). Returns whether the entry existed.
    pub fn damage_cache_entry(&mut self, request_path: &str) -> bool {
        match self.cache.get_mut(request_path) {
            Some(bytes) if !bytes.is_empty() => {
                let mid = bytes.len() / 2;
                bytes[mid] ^= 0x5a;
                true
            }
            _ => false,
        }
    }

    /// Number of operations started and not yet finished or aborted.
    #[must_use]
    pub fn open_ops(&self) -> usize {
        self.ops.len()
    }

    fn body_events(&mut self, body: Vec<u8>) -> VecDeque<WebIoEvent> {
        let mut out = VecDeque::new();
        if self.piece == 0 || body.len() <= self.piece {
            if !body.is_empty() {
                out.push_back(WebIoEvent::Data(body));
            }
        } else {
            for c in body.chunks(self.piece) {
                out.push_back(WebIoEvent::Data(c.to_vec()));
            }
        }
        out.push_back(WebIoEvent::Done);
        out
    }

    fn fetch_events(&mut self, url: &str, range: Option<&std::ops::Range<u64>>) -> VecDeque<WebIoEvent> {
        if self.offline {
            return VecDeque::from([WebIoEvent::Failed {
                offline: true,
                reason: "offline".to_owned(),
            }]);
        }
        let Some(file) = self.files.get(url).cloned() else {
            return VecDeque::from([
                WebIoEvent::Head {
                    status: 404,
                    content_length: Some(0),
                    content_range: None,
                },
                WebIoEvent::Done,
            ]);
        };
        let total = file.len() as u64;
        let (status, mut body, content_range) = match (range, self.mode) {
            (Some(r), MemoryServerMode::Ranges) if r.start < r.end && r.end <= total => (
                206,
                file[r.start as usize..r.end as usize].to_vec(),
                Some((r.start, r.end, total)),
            ),
            (Some(_), MemoryServerMode::Ranges) => (416, Vec::new(), None),
            _ => (200, file, None),
        };
        if let Some(n) = self.corrupt_fetches.get_mut(url)
            && *n > 0
        {
            *n -= 1;
            if !body.is_empty() {
                let mid = body.len() / 2;
                body[mid] ^= 0xff;
            }
        }
        let announced = body.len() as u64;
        if let Some(extra) = self.trailing_garbage.get(url) {
            body.extend(std::iter::repeat_n(0xee, *extra));
        }
        let mut events = VecDeque::from([WebIoEvent::Head {
            status,
            content_length: (!self.no_content_length).then_some(announced),
            content_range,
        }]);
        events.extend(self.body_events(body));
        events
    }
}

impl WebIo for MemoryWebIo {
    fn start(&mut self, op: WebIoOp) -> WebIoId {
        self.next += 1;
        let id = self.next;
        let events = match op {
            WebIoOp::Fetch { url, range, .. } => {
                self.log.push(match &range {
                    Some(r) => format!("fetch {url} {}-{}", r.start, r.end),
                    None => format!("fetch {url}"),
                });
                if self.hold_fetches {
                    self.held.insert(id, true);
                }
                self.fetch_events(&url, range.as_ref())
            }
            WebIoOp::CacheGet { key } => {
                let path = key.request_path();
                self.log.push(format!("get {path}"));
                if self.cache_read_errors.remove(&path) {
                    VecDeque::from([WebIoEvent::Failed {
                        offline: false,
                        reason: "UnknownError: storage read".to_owned(),
                    }])
                } else {
                    match self.cache.get(&path).cloned() {
                        Some(bytes) => {
                            let mut events = self.body_events(bytes);
                            if self.cache_heads {
                                events.push_front(WebIoEvent::Head {
                                    status: 200,
                                    content_length: None,
                                    content_range: None,
                                });
                            }
                            events
                        }
                        None => VecDeque::from([WebIoEvent::Miss]),
                    }
                }
            }
            WebIoOp::CachePut { key, bytes } => {
                let path = key.request_path();
                self.log.push(format!("put {path}"));
                if self.fail_puts {
                    VecDeque::from([WebIoEvent::Failed {
                        offline: false,
                        reason: "QuotaExceededError".to_owned(),
                    }])
                } else {
                    self.cache.insert(path, bytes);
                    VecDeque::from([WebIoEvent::Done])
                }
            }
            WebIoOp::CacheDelete { key } => {
                let path = key.request_path();
                self.log.push(format!("delete {path}"));
                self.cache.remove(&path);
                VecDeque::from([WebIoEvent::Done])
            }
            WebIoOp::ReadPointer { game_id, origin } => {
                self.log.push(format!("read-pointer {game_id}"));
                VecDeque::from([WebIoEvent::Pointer(
                    self.pointers.get(&(game_id, origin)).cloned(),
                )])
            }
            WebIoOp::SwapPointer {
                game_id,
                origin,
                expected,
                new,
            } => {
                self.log
                    .push(format!("swap-pointer {game_id} {}", new.generation));
                let slot = (game_id, origin);
                let current = self.pointers.get(&slot).cloned();
                if current == expected {
                    self.pointers.insert(slot, new);
                    VecDeque::from([WebIoEvent::Done])
                } else {
                    VecDeque::from([WebIoEvent::Conflict(current)])
                }
            }
        };
        self.ops.insert(id, events);
        WebIoId(id)
    }

    fn poll(&mut self, id: WebIoId) -> WebIoEvent {
        if self.held.contains_key(&id.0) {
            return WebIoEvent::Pending;
        }
        let Some(queue) = self.ops.get_mut(&id.0) else {
            return WebIoEvent::Failed {
                offline: false,
                reason: "unknown operation".to_owned(),
            };
        };
        let event = queue.pop_front().unwrap_or(WebIoEvent::Done);
        if let WebIoEvent::Data(d) = &event {
            self.bytes_served += d.len() as u64;
        }
        if queue.is_empty() {
            self.ops.remove(&id.0);
        }
        event
    }

    fn abort(&mut self, id: WebIoId) {
        if self.ops.remove(&id.0).is_some() {
            self.aborted += 1;
        }
        self.held.remove(&id.0);
    }
}

/// Builds the cache key a loader of `game_id`/`origin`/`generation`/`build` uses for chunk file
/// `path`.
#[must_use]
pub fn cache_key(game_id: &str, origin: &str, generation: u64, build: &str, path: &str) -> WebCacheKey {
    WebCacheKey {
        game_id: game_id.to_owned(),
        origin: origin.to_owned(),
        generation,
        build: build.to_owned(),
        path: path.to_owned(),
    }
}
