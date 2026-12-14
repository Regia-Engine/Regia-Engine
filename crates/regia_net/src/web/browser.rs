// SPDX-License-Identifier: MPL-2.0
//! The browser's WebSocket binding (wasm32-unknown-unknown only): moves binary messages between a
//! page `WebSocket` and a [`WebDatagramSocket`].
//!
//! Event handlers push received records into the link's bounded inbound queue; [`BrowserWebSocket::pump`]
//! (once per frame) sends queued records while the socket's `bufferedAmount` is under a cap. The
//! first message on open is the [`WebHello`]. Only `wss://` URLs are accepted: TLS validation is the
//! browser's and is never bypassed.
//!
//! This module holds the WebSocket binding; WebTransport is bound separately in `browser_wt`
//! (feature `browser-webtransport`) through `js-sys`.

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{ArrayBuffer, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

use super::{WebDatagramSocket, WebHello, WebNetError};

/// Where a [`BrowserWebSocket`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserLinkState {
    /// The upgrade is in flight.
    Connecting,
    /// Open; the hello was sent.
    Open,
    /// It failed before opening (error event, refused upgrade, blocked network).
    Failed,
    /// It closed after opening.
    Closed,
}

#[derive(Debug)]
struct Shared {
    state: BrowserLinkState,
    hello: Option<Vec<u8>>,
    text_refused: u64,
}

/// A page WebSocket feeding a [`WebDatagramSocket`]. Dropping it detaches the handlers and closes
/// the socket.
pub struct BrowserWebSocket {
    ws: WebSocket,
    link: WebDatagramSocket,
    shared: Rc<RefCell<Shared>>,
    max_buffered: usize,
    _on_open: Closure<dyn FnMut(Event)>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_error: Closure<dyn FnMut(Event)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

impl std::fmt::Debug for BrowserWebSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserWebSocket")
            .field("state", &self.state())
            .field("max_buffered", &self.max_buffered)
            .finish_non_exhaustive()
    }
}

impl BrowserWebSocket {
    /// Opens `url` (`wss://gateway/regia/<route>`), sends `hello` first on open, and feeds `link`.
    /// `max_buffered` caps the socket's `bufferedAmount` before [`Self::pump`] stops sending.
    pub fn open(
        url: &str,
        hello: &WebHello,
        link: WebDatagramSocket,
        max_buffered: usize,
    ) -> Result<Self, WebNetError> {
        if !url.starts_with("wss://") {
            return Err(WebNetError::InsecureUrl);
        }
        let hello = hello.encode().ok_or(WebNetError::GrantInvalid)?;
        let ws = WebSocket::new(url).map_err(|_| WebNetError::NoTransport)?;
        ws.set_binary_type(BinaryType::Arraybuffer);
        let shared = Rc::new(RefCell::new(Shared {
            state: BrowserLinkState::Connecting,
            hello: Some(hello),
            text_refused: 0,
        }));
        let on_open = {
            let (ws, shared) = (ws.clone(), shared.clone());
            Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                let mut s = shared.borrow_mut();
                let sent = s.hello.take().is_some_and(|h| ws.send_with_u8_array(&h).is_ok());
                s.state = if sent {
                    BrowserLinkState::Open
                } else {
                    BrowserLinkState::Failed
                };
            })
        };
        let on_message = {
            let (link, shared) = (link.clone(), shared.clone());
            Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                match event.data().dyn_into::<ArrayBuffer>() {
                    // A full or oversize queue drops the record and counts it; the session sees loss.
                    Ok(buffer) => {
                        let _ = link.push_inbound(&Uint8Array::new(&buffer).to_vec());
                    }
                    Err(_) => shared.borrow_mut().text_refused += 1,
                }
            })
        };
        let on_error = {
            let shared = shared.clone();
            Closure::<dyn FnMut(Event)>::new(move |_: Event| {
                let mut s = shared.borrow_mut();
                if s.state == BrowserLinkState::Connecting {
                    s.state = BrowserLinkState::Failed;
                }
            })
        };
        let on_close = {
            let (link, shared) = (link.clone(), shared.clone());
            Closure::<dyn FnMut(CloseEvent)>::new(move |_: CloseEvent| {
                let mut s = shared.borrow_mut();
                s.state = match s.state {
                    BrowserLinkState::Open | BrowserLinkState::Closed => BrowserLinkState::Closed,
                    BrowserLinkState::Connecting | BrowserLinkState::Failed => BrowserLinkState::Failed,
                };
                link.close();
            })
        };
        ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        Ok(Self {
            ws,
            link,
            shared,
            max_buffered,
            _on_open: on_open,
            _on_message: on_message,
            _on_error: on_error,
            _on_close: on_close,
        })
    }

    /// The state.
    pub fn state(&self) -> BrowserLinkState {
        self.shared.borrow().state
    }

    /// The socket's `bufferedAmount`.
    pub fn buffered_amount(&self) -> usize {
        self.ws.buffered_amount() as usize
    }

    /// Text messages refused (a gateway only sends binary records).
    pub fn text_refused(&self) -> u64 {
        self.shared.borrow().text_refused
    }

    /// Sends queued records while `bufferedAmount` is under the cap; returns how many. Records the
    /// cap holds back stay queued in the link (bounded; the endpoint sees `WouldBlock` when full).
    pub fn pump(&self) -> usize {
        let _span = tracing::trace_span!("web_browser_ws_pump").entered();
        if self.state() != BrowserLinkState::Open {
            return 0;
        }
        let mut sent = 0;
        while self.buffered_amount() < self.max_buffered {
            let Some(record) = self.link.pop_outbound() else {
                break;
            };
            if self.ws.send_with_u8_array(&record).is_err() {
                self.shared.borrow_mut().state = BrowserLinkState::Closed;
                break;
            }
            sent += 1;
        }
        sent
    }
}

impl Drop for BrowserWebSocket {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onerror(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
        self.link.close();
    }
}
