// SPDX-License-Identifier: MPL-2.0
//! The browser's WebTransport binding (wasm32-unknown-unknown, feature `browser-webtransport`):
//! moves datagrams between a page `WebTransport` session and a [`WebDatagramSocket`].
//!
//! `web-sys` exposes `WebTransport` only under `--cfg=web_sys_unstable_apis`, which would change
//! the whole build, so this binding reaches the W3C WebTransport API through `js-sys` reflection:
//! `new WebTransport(url, options)`, `ready`, `closed`, `createBidirectionalStream()` (the hello,
//! written and closed), `datagrams.readable` (a read loop feeding the link) and
//! `datagrams.writable` (one writer; [`BrowserWebTransport::pump`] writes while the writer's
//! `desiredSize` is positive and closes the link when it is null, an errored writable). Only
//! `https://` URLs are accepted; certificate validation is the browser's. `serverCertificateHashes`
//! is passed when the caller gives hashes (short-lived test or LAN certificates, W3C WebTransport
//! § 6.2); otherwise the browser's normal trust applies.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};

use super::socket::{WriterGate, writer_gate};
use super::{BrowserLinkState, WebDatagramSocket, WebHello, WebLinkCaps, WebNetError, WebTransportKind};

fn get(target: &JsValue, key: &str) -> Option<JsValue> {
    Reflect::get(target, &JsValue::from_str(key))
        .ok()
        .filter(|v| !v.is_undefined() && !v.is_null())
}

fn call0(target: &JsValue, method: &str) -> Option<JsValue> {
    get(target, method)?
        .dyn_into::<Function>()
        .ok()?
        .call0(target)
        .ok()
}

fn call1(target: &JsValue, method: &str, arg: &JsValue) -> Option<JsValue> {
    get(target, method)?
        .dyn_into::<Function>()
        .ok()?
        .call1(target, arg)
        .ok()
}

/// True when the page has a `WebTransport` constructor (what [`super::TransportSelector::new`]
/// asks).
pub fn webtransport_available() -> bool {
    get(&js_sys::global(), "WebTransport").is_some_and(|c| c.is_function())
}

#[derive(Debug)]
struct Shared {
    state: BrowserLinkState,
    writer: Option<JsValue>,
}

type Callback = Closure<dyn FnMut(JsValue)>;

/// A page WebTransport session feeding a [`WebDatagramSocket`]. Dropping it closes the session.
pub struct BrowserWebTransport {
    transport: JsValue,
    link: WebDatagramSocket,
    shared: Rc<RefCell<Shared>>,
    // The promise callbacks live as long as the session (and past it: see `Drop`); the read loop
    // keeps its own.
    callbacks: Vec<Callback>,
    read_loop: Rc<RefCell<Option<Callback>>>,
}

impl std::fmt::Debug for BrowserWebTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserWebTransport")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

impl BrowserWebTransport {
    /// Opens `url` (`https://gateway/regia/<route>`), sends `hello` as the first bidirectional
    /// stream once the session is ready, and feeds `link`. `certificate_hashes` (SHA-256 of DER
    /// certificates) become `serverCertificateHashes` when not empty. `web_no_transport` when the
    /// page has no WebTransport.
    pub fn open(
        url: &str,
        hello: &WebHello,
        link: WebDatagramSocket,
        certificate_hashes: &[[u8; 32]],
    ) -> Result<Self, WebNetError> {
        if !url.starts_with("https://") {
            return Err(WebNetError::InsecureUrl);
        }
        let hello = hello.encode().ok_or(WebNetError::GrantInvalid)?;
        let ctor: Function = get(&js_sys::global(), "WebTransport")
            .and_then(|c| c.dyn_into().ok())
            .ok_or(WebNetError::NoTransport)?;
        let options = Object::new();
        if !certificate_hashes.is_empty() {
            let list = Array::new();
            for hash in certificate_hashes {
                let entry = Object::new();
                Reflect::set(&entry, &"algorithm".into(), &"sha-256".into())
                    .map_err(|_| WebNetError::NoTransport)?;
                Reflect::set(&entry, &"value".into(), &Uint8Array::from(&hash[..]).into())
                    .map_err(|_| WebNetError::NoTransport)?;
                list.push(&entry);
            }
            Reflect::set(&options, &"serverCertificateHashes".into(), &list)
                .map_err(|_| WebNetError::NoTransport)?;
        }
        let transport = Reflect::construct(&ctor, &Array::of2(&url.into(), &options))
            .map_err(|_| WebNetError::NoTransport)?;
        let shared = Rc::new(RefCell::new(Shared {
            state: BrowserLinkState::Connecting,
            writer: None,
        }));
        let read_loop: Rc<RefCell<Option<Callback>>> = Rc::new(RefCell::new(None));
        // The rejection handler of every `read()` and of the hello stream: a read or stream that
        // fails because the session closed is the end of the loop, never an unhandled rejection.
        let ignore: Rc<Callback> = Rc::new(Closure::<dyn FnMut(JsValue)>::new(|_: JsValue| {}));

        // The datagram read loop: each `read()` result pushes one record and asks for the next.
        let reader = get(&transport, "datagrams")
            .and_then(|d| get(&d, "readable"))
            .and_then(|r| call0(&r, "getReader"))
            .ok_or(WebNetError::NoTransport)?;
        {
            let (reader, link, again, ignore) =
                (reader.clone(), link.clone(), read_loop.clone(), ignore.clone());
            *read_loop.borrow_mut() = Some(Closure::<dyn FnMut(JsValue)>::new(move |result: JsValue| {
                if get(&result, "done").is_some_and(|d| d.is_truthy()) {
                    return;
                }
                if let Some(value) = get(&result, "value").and_then(|v| v.dyn_into::<Uint8Array>().ok()) {
                    // A full or oversize queue drops the record and counts it; the session sees loss.
                    let _ = link.push_inbound(&value.to_vec());
                }
                // No closure left (`Drop` took it): the loop ends without a `read()` nobody handles.
                if let Some(cb) = again.borrow().as_ref()
                    && let Some(next) = call0(&reader, "read").and_then(|p| p.dyn_into::<Promise>().ok())
                {
                    let _ = next.then2(cb, &ignore);
                }
            }));
        }

        let on_ready = {
            let (transport, shared, link, hello, read_loop, reader, ignore) = (
                transport.clone(),
                shared.clone(),
                link.clone(),
                hello,
                read_loop.clone(),
                reader,
                ignore.clone(),
            );
            Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
                let mut s = shared.borrow_mut();
                if s.state != BrowserLinkState::Connecting {
                    return;
                }
                s.state = BrowserLinkState::Open;
                // The browser's own datagram budget.
                if let Some(size) = get(&transport, "datagrams")
                    .and_then(|d| get(&d, "maxDatagramSize"))
                    .and_then(|n| n.as_f64())
                    && let Ok(caps) = WebLinkCaps::new(WebTransportKind::WebTransport, size as usize)
                {
                    link.set_caps(caps);
                }
                s.writer = get(&transport, "datagrams")
                    .and_then(|d| get(&d, "writable"))
                    .and_then(|w| call0(&w, "getWriter"));
                // The hello: the whole first bidirectional stream.
                if let Some(opening) =
                    call0(&transport, "createBidirectionalStream").and_then(|p| p.dyn_into::<Promise>().ok())
                {
                    let hello = hello.clone();
                    let write_hello = Closure::once_into_js(move |stream: JsValue| {
                        if let Some(writer) = get(&stream, "writable").and_then(|w| call0(&w, "getWriter")) {
                            let _ = call1(&writer, "write", &Uint8Array::from(&hello[..]).into());
                            let _ = call0(&writer, "close");
                        }
                    });
                    if let Ok(cb) = write_hello.dyn_into::<Function>() {
                        let _ = Reflect::get(&opening, &"then".into())
                            .ok()
                            .and_then(|then| then.dyn_into::<Function>().ok())
                            .map(|then| then.call2(&opening, &cb, AsRef::<JsValue>::as_ref(&*ignore)));
                    }
                }
                if let Some(cb) = read_loop.borrow().as_ref()
                    && let Some(first) = call0(&reader, "read").and_then(|p| p.dyn_into::<Promise>().ok())
                {
                    let _ = first.then2(cb, &ignore);
                }
            })
        };
        let on_failed = {
            let (shared, link) = (shared.clone(), link.clone());
            Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
                let mut s = shared.borrow_mut();
                s.state = match s.state {
                    BrowserLinkState::Open | BrowserLinkState::Closed => BrowserLinkState::Closed,
                    BrowserLinkState::Connecting | BrowserLinkState::Failed => BrowserLinkState::Failed,
                };
                s.writer = None;
                link.close();
            })
        };
        let ready: Promise = get(&transport, "ready")
            .and_then(|p| p.dyn_into().ok())
            .ok_or(WebNetError::NoTransport)?;
        let _ = ready.then2(&on_ready, &on_failed);
        if let Some(closed) = get(&transport, "closed").and_then(|p| p.dyn_into::<Promise>().ok()) {
            let _ = closed.then2(&on_failed, &on_failed);
        }
        Ok(Self {
            transport,
            link,
            shared,
            callbacks: vec![on_ready, on_failed],
            read_loop,
        })
    }

    /// The state.
    pub fn state(&self) -> BrowserLinkState {
        self.shared.borrow().state
    }

    /// Writes queued records as datagrams while the writer's `desiredSize` is positive; returns
    /// how many. Records held back stay queued in the link (bounded; the endpoint sees
    /// `WouldBlock` when full). A null `desiredSize` means the writable errored: the session is
    /// gone, so the state becomes `Closed` and the link closes (as when `closed` settles) instead
    /// of records draining into a dead writer.
    pub fn pump(&self) -> usize {
        let _span = tracing::trace_span!("web_browser_wt_pump").entered();
        let writer = {
            let s = self.shared.borrow();
            let (BrowserLinkState::Open, Some(writer)) = (s.state, s.writer.as_ref()) else {
                return 0;
            };
            writer.clone()
        };
        let mut sent = 0;
        loop {
            match writer_gate(get(&writer, "desiredSize").and_then(|d| d.as_f64())) {
                WriterGate::Write => {}
                WriterGate::Hold => break,
                WriterGate::Gone => {
                    {
                        let mut s = self.shared.borrow_mut();
                        s.state = BrowserLinkState::Closed;
                        s.writer = None;
                    }
                    self.link.close();
                    break;
                }
            }
            let Some(record) = self.link.pop_outbound() else {
                break;
            };
            // A rejected write is datagram loss; the session's reliability layer covers it.
            let _ = call1(&writer, "write", &Uint8Array::from(&record[..]).into());
            sent += 1;
        }
        sent
    }
}

impl Drop for BrowserWebTransport {
    fn drop(&mut self) {
        self.shared.borrow_mut().writer = None;
        // `close()` settles `ready` / `closed` later, from the event loop, and those reactions call
        // `on_ready` / `on_failed`. A freed wasm-bindgen closure would throw there (an unhandled
        // rejection on the page), so the two small callbacks are leaked on purpose instead of freed
        // (two per dropped session; the selector makes at most two attempts per connect): an
        // abandoned attempt (the selector's watchdog) stays quiet.
        for callback in self.callbacks.drain(..) {
            callback.forget();
        }
        // The read loop's pending `read()` still holds its closure, so it is leaked the same way
        // (it was never freed: it owns an `Rc` to its own cell). Taking it out of the cell ends
        // the loop: the next result finds no closure and issues no further `read()`.
        if let Some(read_loop) = self.read_loop.borrow_mut().take() {
            read_loop.forget();
        }
        let _ = call0(&self.transport, "close");
        self.link.close();
    }
}
