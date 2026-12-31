// SPDX-License-Identifier: MPL-2.0
//! Asynchronous same-origin bounded fetch, before installing a synchronous VFS mount.

use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{ReadableStreamDefaultReader, Response, Url};

use crate::vfs::PreloadedMount;

/// A refused browser preload. No partial mount is returned.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct WebFetchError {
    /// Stable lowercase diagnostic code.
    pub code: &'static str,
    /// Detail without fetched body bytes.
    pub message: String,
}

fn error(code: &'static str, message: impl std::fmt::Display) -> WebFetchError {
    WebFetchError {
        code,
        message: message.to_string(),
    }
}

fn same_origin_dir(window: &web_sys::Window, base: &str) -> Result<Url, WebFetchError> {
    let location = window
        .location()
        .href()
        .map_err(|_| error("web_fetch_unavailable", "location inaccessible"))?;
    let origin = Url::new(&location)
        .map_err(|_| error("web_fetch_url", "invalid location"))?
        .origin();
    let base = Url::new_with_base(base, &location).map_err(|_| error("web_fetch_url", "invalid base URL"))?;
    if base.origin() != origin
        || !matches!(base.protocol().as_str(), "http:" | "https:")
        || !base.username().is_empty()
        || !base.password().is_empty()
        || !base.search().is_empty()
        || !base.hash().is_empty()
        || !base.pathname().ends_with('/')
    {
        return Err(error("web_fetch_url", "base must be a same-origin directory URL"));
    }
    Ok(base)
}

/// Resolves `base` against the page's address: the absolute URL of a same-origin directory, ending in
/// `/`.
///
/// # Errors
/// `web_fetch_url` for another origin or a URL with credentials, a query, a fragment or no trailing `/`.
pub fn web_same_origin_dir(base: &str) -> Result<String, WebFetchError> {
    let window = web_sys::window().ok_or_else(|| error("web_fetch_unavailable", "no browser window"))?;
    Ok(same_origin_dir(&window, base)?.href())
}

/// Fetches a declared set of normalized relative files into one read-only mount.
/// `base` must be a same-origin directory URL without credentials, query or fragment.
/// The aggregate decoded body budget is `1..=256 MiB`; at most 4096 files are accepted.
/// Redirects are refused. Responses are consumed sequentially and chunked. A failure discards all loaded bytes.
/// This is explicit preloading, not a synchronous network-backed VFS or persistent storage.
#[tracing::instrument(skip_all, fields(file_count = files.len(), max_bytes))]
pub async fn preload_web_assets(
    base: &str,
    files: &[String],
    max_bytes: usize,
) -> Result<PreloadedMount, WebFetchError> {
    if !(1..=256 * 1024 * 1024).contains(&max_bytes) || files.len() > 4096 {
        return Err(error("web_fetch_limit", "invalid preload budget or file count"));
    }
    // Validate every name and collision before the first network request.
    PreloadedMount::new(files.iter().map(|name| (name.clone(), Vec::new())))
        .map_err(|e| error("web_fetch_path", e))?;
    let window = web_sys::window().ok_or_else(|| error("web_fetch_unavailable", "no browser window"))?;
    let base = same_origin_dir(&window, base)?;
    let origin = base.origin();
    let mut loaded = Vec::with_capacity(files.len());
    let mut total = 0usize;
    for name in files {
        let relative = name
            .split('/')
            .map(|segment| String::from(js_sys::encode_uri_component(segment)))
            .collect::<Vec<_>>()
            .join("/");
        let url = Url::new_with_base(&relative, &base.href())
            .map_err(|_| error("web_fetch_url", "invalid asset URL"))?;
        let request = web_sys::RequestInit::new();
        request.set_mode(web_sys::RequestMode::SameOrigin);
        request.set_redirect(web_sys::RequestRedirect::Error);
        let response = JsFuture::from(window.fetch_with_str_and_init(&url.href(), &request))
            .await
            .map_err(|_| error("web_fetch_failed", "network request failed"))?;
        let response: Response = response
            .dyn_into()
            .map_err(|_| error("web_fetch_failed", "invalid response"))?;
        if !response.ok() {
            return Err(error("web_fetch_http", format!("HTTP {}", response.status())));
        }
        if Url::new(&response.url())
            .map_err(|_| error("web_fetch_url", "invalid response URL"))?
            .origin()
            != origin
        {
            return Err(error("web_fetch_url", "cross-origin redirect refused"));
        }
        let mut bytes = Vec::new();
        if let Some(body) = response.body() {
            let reader: ReadableStreamDefaultReader = body
                .get_reader()
                .dyn_into()
                .map_err(|_| error("web_fetch_failed", "body reader unavailable"))?;
            loop {
                let chunk = JsFuture::from(reader.read())
                    .await
                    .map_err(|_| error("web_fetch_failed", "body read failed"))?;
                if js_sys::Reflect::get(&chunk, &JsValue::from_str("done"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    == Some(true)
                {
                    break;
                }
                let value = js_sys::Reflect::get(&chunk, &JsValue::from_str("value"))
                    .map_err(|_| error("web_fetch_failed", "invalid body chunk"))?;
                let chunk = js_sys::Uint8Array::new(&value);
                let length = chunk.length() as usize;
                if length > max_bytes.saturating_sub(total) {
                    let _cancelled = JsFuture::from(reader.cancel()).await;
                    return Err(error("web_fetch_limit", "decoded body budget exceeded"));
                }
                total += length;
                bytes.extend(chunk.to_vec());
            }
        }
        loaded.push((name.clone(), bytes));
    }
    PreloadedMount::new(loaded).map_err(|e| error("web_fetch_path", e))
}
