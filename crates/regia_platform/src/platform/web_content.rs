// SPDX-License-Identifier: MPL-2.0
//! Streaming same-origin fetch and the Cache API store behind browser game content (spec 141 § 5,
//! ADR-17446). Each call starts one browser operation and reports through a callback, so a caller
//! polls its own table and never waits on a promise. What the bytes mean, and whether they are the
//! right ones, is the caller's concern: `regia_asset::web` verifies every chunk.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};
use web_sys::{AbortController, AbortSignal, Cache, ReadableStreamDefaultReader, Response};

/// Why a browser content operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebContentFailure {
    /// `navigator.onLine` was false when it failed.
    pub offline: bool,
    /// The browser's reason text.
    pub reason: String,
}

/// What a started read reports, in order. `Done`, `Miss` and `Failed` are the last event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebContentEvent {
    /// HTTP response head (fetches only).
    Head {
        /// HTTP status.
        status: u16,
        /// `Content-Length` of an unencoded body. A `Content-Encoding` makes the header count bytes
        /// the page never sees, so it is left out then.
        content_length: Option<u64>,
        /// The raw `Content-Range` header.
        content_range: Option<String>,
    },
    /// The next body bytes.
    Data(Vec<u8>),
    /// The body ended.
    Done,
    /// The store has no such entry.
    Miss,
    /// The operation failed.
    Failed(WebContentFailure),
}

/// Receives the events of one read. Returning false stops the read.
pub type WebContentSink = Box<dyn FnMut(WebContentEvent) -> bool>;

/// Aborts one fetch.
#[derive(Clone, Debug)]
pub struct WebFetchAbort(AbortController);

impl WebFetchAbort {
    /// Aborts the request and its body; harmless once it ended.
    pub fn abort(&self) {
        self.0.abort();
    }
}

fn reason(error: &JsValue) -> String {
    match error.dyn_ref::<js_sys::Error>() {
        Some(e) => format!("{}: {}", String::from(e.name()), String::from(e.message())),
        None => error.as_string().unwrap_or_else(|| format!("{error:?}")),
    }
}

fn failure(error: &JsValue) -> WebContentFailure {
    WebContentFailure {
        offline: web_sys::window().is_some_and(|w| !w.navigator().on_line()),
        reason: reason(error),
    }
}

fn unavailable(what: &str) -> JsValue {
    JsValue::from_str(&format!(
        "{what} is unavailable (browser content needs HTTPS or localhost)"
    ))
}

/// The page's serialized origin (`https://host:port`).
#[must_use]
pub fn web_page_origin() -> Option<String> {
    web_sys::window()?.location().origin().ok()
}

/// Feeds a response body to `sink` until it ends, `limit` is passed or the sink stops. The bytes that
/// pass the limit are still delivered, so the caller sees the body is too long.
async fn stream_body(
    response: &Response,
    limit: Option<u64>,
    sink: &mut WebContentSink,
) -> Result<(), JsValue> {
    if let Some(body) = response.body() {
        let reader: ReadableStreamDefaultReader = body.get_reader().dyn_into()?;
        let mut total = 0u64;
        loop {
            let step = JsFuture::from(reader.read()).await?;
            if js_sys::Reflect::get(&step, &JsValue::from_str("done"))?.is_truthy() {
                break;
            }
            let value = js_sys::Reflect::get(&step, &JsValue::from_str("value"))?;
            let bytes = js_sys::Uint8Array::new(&value).to_vec();
            total += bytes.len() as u64;
            let wanted = sink(WebContentEvent::Data(bytes));
            if !wanted || limit.is_some_and(|limit| total > limit) {
                // The connection is released either way; a refused cancel changes nothing.
                let _ = JsFuture::from(reader.cancel()).await;
                break;
            }
        }
    }
    sink(WebContentEvent::Done);
    Ok(())
}

async fn fetch(
    url: &str,
    range: Option<Range<u64>>,
    max_bytes: u64,
    signal: &AbortSignal,
    sink: &mut WebContentSink,
) -> Result<(), JsValue> {
    let window = web_sys::window().ok_or_else(|| unavailable("the browser window"))?;
    let request = web_sys::RequestInit::new();
    request.set_mode(web_sys::RequestMode::SameOrigin);
    request.set_redirect(web_sys::RequestRedirect::Error);
    // Verified bytes go to the Cache API. Keeping them out of the HTTP cache avoids a second copy,
    // and a retry after a damaged body reaches the server instead of the same damaged entry.
    request.set_cache(web_sys::RequestCache::NoStore);
    request.set_signal(Some(signal));
    if let Some(range) = range {
        let headers = web_sys::Headers::new()?;
        headers.set(
            "Range",
            &format!("bytes={}-{}", range.start, range.end.saturating_sub(1)),
        )?;
        request.set_headers_headers(&headers);
    }
    let response: Response = JsFuture::from(window.fetch_with_str_and_init(url, &request))
        .await?
        .dyn_into()?;
    let headers = response.headers();
    let encoded = headers
        .get("content-encoding")?
        .is_some_and(|e| !e.eq_ignore_ascii_case("identity"));
    let content_length = headers
        .get("content-length")?
        .filter(|_| !encoded)
        .and_then(|n| n.trim().parse().ok());
    let head = WebContentEvent::Head {
        status: response.status(),
        content_length,
        content_range: headers.get("content-range")?,
    };
    if !sink(head) {
        return Ok(());
    }
    stream_body(&response, Some(max_bytes), sink).await
}

/// Starts a same-origin GET of `url` and streams it to `sink`. Redirects are refused, and reading stops
/// once more than `max_bytes` arrived. `None` when the browser has no `AbortController`; the sink then
/// already got the failure.
pub fn web_fetch_content(
    url: String,
    range: Option<Range<u64>>,
    max_bytes: u64,
    mut sink: WebContentSink,
) -> Option<WebFetchAbort> {
    let controller = match AbortController::new() {
        Ok(controller) => controller,
        Err(error) => {
            sink(WebContentEvent::Failed(failure(&error)));
            return None;
        }
    };
    let signal = controller.signal();
    spawn_local(async move {
        if let Err(error) = fetch(&url, range, max_bytes, &signal, &mut sink).await {
            sink(WebContentEvent::Failed(failure(&error)));
        }
    });
    Some(WebFetchAbort(controller))
}

/// One named Cache API bucket of the page's origin. Entries are bytes under an origin-relative path.
/// Writes and deletes of one store run in the order they were started.
#[derive(Clone, Debug)]
pub struct WebContentStore {
    bucket: Rc<str>,
    last_write: Rc<RefCell<Option<js_sys::Promise>>>,
}

impl WebContentStore {
    /// The bucket called `bucket`. Nothing is opened yet.
    #[must_use]
    pub fn new(bucket: &str) -> Self {
        Self {
            bucket: bucket.into(),
            last_write: Rc::default(),
        }
    }

    async fn open(&self) -> Result<Cache, JsValue> {
        let window = web_sys::window().ok_or_else(|| unavailable("the browser window"))?;
        let caches = window.caches()?;
        // An insecure page has no `caches` at all.
        if AsRef::<JsValue>::as_ref(&caches).is_undefined() {
            return Err(unavailable("the Cache API"));
        }
        JsFuture::from(caches.open(&self.bucket)).await?.dyn_into()
    }

    async fn find(&self, path: &str) -> Result<Option<Response>, JsValue> {
        let found = JsFuture::from(self.open().await?.match_with_str(&entry_url(path)?)).await?;
        if found.is_undefined() {
            return Ok(None);
        }
        found.dyn_into().map(Some)
    }

    async fn write(&self, path: &str, bytes: &[u8]) -> Result<(), JsValue> {
        let body = js_sys::Uint8Array::from(bytes);
        let response = Response::new_with_opt_buffer_source(Some(body.unchecked_ref()))?;
        JsFuture::from(self.open().await?.put_with_str(&entry_url(path)?, &response)).await?;
        Ok(())
    }

    async fn remove(&self, path: &str) -> Result<(), JsValue> {
        JsFuture::from(self.open().await?.delete_with_str(&entry_url(path)?)).await?;
        Ok(())
    }

    /// Runs `work` once every write started before it ended.
    fn after_writes(&self, work: impl Future<Output = ()> + 'static) {
        let before = self.last_write.borrow_mut().take();
        let promise = future_to_promise(async move {
            if let Some(before) = before {
                // Never rejects: `work` reports its own failure.
                let _ = JsFuture::from(before).await;
            }
            work.await;
            Ok(JsValue::UNDEFINED)
        });
        *self.last_write.borrow_mut() = Some(promise);
    }

    /// Streams the entry at `path` to `sink`.
    pub fn get(&self, path: String, mut sink: WebContentSink) {
        let store = self.clone();
        spawn_local(async move {
            let read = async {
                match store.find(&path).await? {
                    Some(response) => stream_body(&response, None, &mut sink).await,
                    None => {
                        sink(WebContentEvent::Miss);
                        Ok(())
                    }
                }
            };
            if let Err(error) = read.await {
                sink(WebContentEvent::Failed(failure(&error)));
            }
        });
    }

    /// Stores `bytes` at `path`, replacing the entry.
    pub fn put(
        &self,
        path: String,
        bytes: Vec<u8>,
        done: impl FnOnce(Result<(), WebContentFailure>) + 'static,
    ) {
        let store = self.clone();
        self.after_writes(async move {
            done(store.write(&path, &bytes).await.map_err(|e| failure(&e)));
        });
    }

    /// Deletes the entry at `path`; a missing one is fine.
    pub fn delete(&self, path: String, done: impl FnOnce(Result<(), WebContentFailure>) + 'static) {
        let store = self.clone();
        self.after_writes(async move {
            done(store.remove(&path).await.map_err(|e| failure(&e)));
        });
    }

    /// Reads the entry at `path` and writes what `decide` returns, if anything, as one step under a
    /// Web Lock: no other tab of the origin updates the entry in between.
    pub fn update(
        &self,
        path: String,
        decide: impl FnOnce(Option<Vec<u8>>) -> Option<Vec<u8>> + 'static,
        done: impl FnOnce(Result<(), WebContentFailure>) + 'static,
    ) {
        let store = self.clone();
        spawn_local(async move {
            done(store.locked_update(path, decide).await.map_err(|e| failure(&e)));
        });
    }

    async fn locked_update(
        &self,
        path: String,
        decide: impl FnOnce(Option<Vec<u8>>) -> Option<Vec<u8>> + 'static,
    ) -> Result<(), JsValue> {
        // web-sys has the Web Locks API only behind its unstable cfg, so it is called by name.
        let window = web_sys::window().ok_or_else(|| unavailable("the browser window"))?;
        let locks = js_sys::Reflect::get(&window.navigator(), &JsValue::from_str("locks"))?;
        if locks.is_undefined() {
            return Err(unavailable("the Web Locks API"));
        }
        let request: js_sys::Function =
            js_sys::Reflect::get(&locks, &JsValue::from_str("request"))?.dyn_into()?;
        let name = JsValue::from_str(&format!("{}/{path}", self.bucket));
        let store = self.clone();
        let held = Closure::once_into_js(move |_lock: JsValue| -> js_sys::Promise {
            future_to_promise(async move {
                let current = match store.find(&path).await? {
                    Some(response) => {
                        let buffer = JsFuture::from(response.array_buffer()?).await?;
                        Some(js_sys::Uint8Array::new(&buffer).to_vec())
                    }
                    None => None,
                };
                if let Some(next) = decide(current) {
                    store.write(&path, &next).await?;
                }
                Ok(JsValue::UNDEFINED)
            })
        });
        let promise: js_sys::Promise = request.call2(&locks, &name, &held)?.dyn_into()?;
        JsFuture::from(promise).await?;
        Ok(())
    }
}

/// The absolute URL an entry is stored under: the Cache API keys by request URL.
fn entry_url(path: &str) -> Result<String, JsValue> {
    let origin = web_page_origin().ok_or_else(|| unavailable("the page origin"))?;
    Ok(format!("{origin}/{path}"))
}
