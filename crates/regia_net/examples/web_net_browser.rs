// SPDX-License-Identifier: MPL-2.0
//! Browser half of `web_net_native_interop_in_browser` and `web_net_crypto_fail_closed_in_browser`
//! (tests/web_net.rs, spec 141 § 7, ADR-11350): a sealed `NetClient` over a page `WebSocket`
//! ([`regia_net::web::BrowserWebSocket`]) through the TLS gateway to a native server, pinning the
//! server's static key.
//!
//! Built for `wasm32-unknown-unknown` and bound with `wasm-bindgen --target web`; the harness page
//! sets `globalThis.REGIA_PROBE = { gw, wt, key, hello, transport }` (gateway URL, WebTransport URL
//! for `auto`, server key hex, hello hex, and `ws`, `wt` or `auto`; `wt` and `auto` need the
//! `browser-webtransport` feature to try WebTransport) before it loads this module, and reads
//! `globalThis.REGIA_PROBE_RESULT` back: `ok sealed=true vector=<hex>` once a pong from the native
//! server arrived (with the sealed-record vector computed in wasm; `auto` appends
//! ` transport=<ws|wt> fallbacks=<n> generation=<n> last=<code|none>` from the
//! [`regia_net::web::TransportSelector`] that picked the transport), `error <code>` otherwise. In
//! `auto` mode each attempt gets a fresh link and a fresh `NetClient` (`web_net_fallback_fresh_session_in_browser`).
//! `flood` mode (`web_net_wss_backpressure_in_browser`) runs WSS and, once connected, fills the link with marked
//! raw records (they start with `RFLD`, never the `RGN1` packet magic) until the page `WebSocket` stays at its
//! `bufferedAmount` cap; only then it sends the ping, and the result appends
//! ` flood_records=<n> flood_bytes=<n> flood_refused=<n> max_buffered=<n> cap=<n> record=<n> outbound_full=<n>
//! peak_outbound_bytes=<n> outbound_bytes_limit=<n>`.
//! On native targets `main` only says where it runs.

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn main() {
    eprintln!("web_net_browser runs in a browser (wasm32-unknown-unknown); see tests/web_net.rs");
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn main() {
    browser::run();
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "../tests/common/mod.rs"]
mod common;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[path = "../tests/common/web_vector.rs"]
mod web_vector;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod browser {
    use std::cell::RefCell;
    use std::rc::Rc;

    use js_sys::{Function, Reflect};
    use regia_net::ServerKey;
    use regia_net::prelude::*;
    use regia_net::web::{
        BrowserLinkState, BrowserWebSocket, FallbackPolicy, SelectorAction, SelectorConfig,
        TransportSelector, WEB_SERVER_TOKEN, WebDatagramSocket, WebHello, WebLinkCaps, WebQueueLimits,
        WebQueueStats, WebTransportKind,
    };
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::{JsCast, JsValue};

    use super::common::{Duel, DuelMsg, Team};

    /// Interval callbacks before the probe gives up (about 30 s at 10 ms).
    const MAX_TICKS: u32 = 3000;
    /// `bufferedAmount` cap of the probe's socket.
    const MAX_BUFFERED: usize = 64 * 1024;
    /// First bytes of a `'flood'` record: not the `RGN1` packet magic, so no endpoint takes it for a
    /// packet; the harness drops these before its gateway.
    const FLOOD_MARK: [u8; 4] = *b"RFLD";
    /// Size of one `'flood'` record.
    const FLOOD_RECORD_BYTES: usize = 1024;
    /// Consecutive ticks the page socket must start at its cap (nothing drained in the 10 ms since
    /// the last pump) before the `'flood'` probe calls the link backed up and stops flooding.
    const FLOOD_SUSTAIN_TICKS: u32 = 50;
    /// Interval callbacks an `'auto'` WebTransport attempt may take to open before the watchdog
    /// moves to WSS (about 3 s at 10 ms; a blocked UDP path never errors on its own).
    const AUTO_OPEN_TIMEOUT_TICKS: u32 = 300;

    fn report(text: &str) {
        let _ = Reflect::set(&js_sys::global(), &"REGIA_PROBE_RESULT".into(), &text.into());
    }

    fn config(name: &str) -> Option<String> {
        let probe = Reflect::get(&js_sys::global(), &"REGIA_PROBE".into()).ok()?;
        Reflect::get(&probe, &name.into()).ok()?.as_string()
    }

    fn unhex(text: &str) -> Option<Vec<u8>> {
        if !text.len().is_multiple_of(2) {
            return None;
        }
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
            .collect()
    }

    /// The page transport the probe runs on: WSS, or WebTransport when the probe is built with the
    /// `browser-webtransport` feature and the page asks for `transport: 'wt'` (or `'auto'`).
    enum Link {
        Ws(BrowserWebSocket),
        #[cfg(feature = "browser-webtransport")]
        Wt(regia_net::web::BrowserWebTransport),
    }

    impl Link {
        fn pump(&self) {
            match self {
                Link::Ws(ws) => {
                    ws.pump();
                }
                #[cfg(feature = "browser-webtransport")]
                Link::Wt(wt) => {
                    wt.pump();
                }
            }
        }

        fn state(&self) -> BrowserLinkState {
            match self {
                Link::Ws(ws) => ws.state(),
                #[cfg(feature = "browser-webtransport")]
                Link::Wt(wt) => wt.state(),
            }
        }

        /// The page socket's `bufferedAmount` (`'flood'` runs on WSS only).
        fn buffered_amount(&self) -> usize {
            match self {
                Link::Ws(ws) => ws.buffered_amount(),
                #[cfg(feature = "browser-webtransport")]
                Link::Wt(_) => 0,
            }
        }
    }

    /// The `'flood'` mode's counters.
    #[derive(Debug, Default)]
    struct Flood {
        /// Marked records the link queued.
        records: u64,
        /// Their bytes.
        bytes: u64,
        /// Marked records the full link refused (`WouldBlock`).
        refused: u64,
        /// Highest `bufferedAmount` seen right after a pump (it only grows inside `send`).
        max_buffered: usize,
        /// Ticks in a row that started with the socket at its cap.
        full_streak: u32,
        /// The socket stayed at its cap for [`FLOOD_SUSTAIN_TICKS`]: flooding stopped.
        backed_up: bool,
    }

    impl Flood {
        /// One tick before the pump: checks whether the socket drained since the last pump, and
        /// fills the link with marked records until it refuses one.
        fn fill(&mut self, link: &Link, socket: &mut WebDatagramSocket) {
            if self.backed_up {
                return;
            }
            if link.buffered_amount() >= MAX_BUFFERED {
                self.full_streak += 1;
            } else {
                self.full_streak = 0;
            }
            if self.full_streak >= FLOOD_SUSTAIN_TICKS {
                self.backed_up = true;
                return;
            }
            let mut record = vec![0u8; FLOOD_RECORD_BYTES];
            record[..4].copy_from_slice(&FLOOD_MARK);
            loop {
                record[4..12].copy_from_slice(&self.records.to_le_bytes());
                match socket.send_to(&record, WEB_SERVER_TOKEN) {
                    Ok(()) => {
                        self.records += 1;
                        self.bytes += record.len() as u64;
                    }
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::WouldBlock {
                            self.refused += 1;
                        }
                        break;
                    }
                }
            }
        }
    }

    #[cfg(feature = "browser-webtransport")]
    fn open_wt(url: &str, hello: &WebHello, link: WebDatagramSocket) -> Result<Link, String> {
        regia_net::web::BrowserWebTransport::open(url, hello, link, &[])
            .map(Link::Wt)
            .map_err(|e| e.code().to_owned())
    }

    #[cfg(not(feature = "browser-webtransport"))]
    fn open_wt(_url: &str, _hello: &WebHello, _link: WebDatagramSocket) -> Result<Link, String> {
        Err("web_no_transport (probe built without browser-webtransport)".into())
    }

    #[cfg(feature = "browser-webtransport")]
    fn webtransport_available() -> bool {
        regia_net::web::webtransport_available()
    }

    #[cfg(not(feature = "browser-webtransport"))]
    fn webtransport_available() -> bool {
        false
    }

    /// What the page configured.
    struct Setup {
        /// `wss://` gateway URL.
        ws_url: String,
        /// `https://` WebTransport gateway URL (`'wt'` and `'auto'` modes).
        wt_url: String,
        key: [u8; 32],
        hello: WebHello,
    }

    /// One connection attempt and the fresh session on it: a new link, a new `NetClient` (new
    /// handshake, keys and counters). Nothing is carried from an earlier attempt.
    struct Session {
        link: Link,
        /// Another handle to the link the client runs on (the `'flood'` writer, the counters).
        socket: WebDatagramSocket,
        client: NetClient<Duel, WebDatagramSocket>,
        kind: WebTransportKind,
        generation: u64,
        /// The selector was told this attempt opened.
        opened: bool,
        sent: bool,
    }

    fn open_session(setup: &Setup, kind: WebTransportKind, generation: u64) -> Result<Session, String> {
        // WebTransport starts at the QUIC minimum and takes the browser's `maxDatagramSize` on ready.
        let limit = match kind {
            WebTransportKind::WebTransport => 1200,
            WebTransportKind::WebSocket => 2048,
        };
        let caps = WebLinkCaps::new(kind, limit).map_err(|e| e.code().to_owned())?;
        let socket = WebDatagramSocket::browser_client(caps, WebQueueLimits::default());
        let link = match kind {
            WebTransportKind::WebTransport => open_wt(&setup.wt_url, &setup.hello, socket.clone())?,
            WebTransportKind::WebSocket => Link::Ws(
                BrowserWebSocket::open(&setup.ws_url, &setup.hello, socket.clone(), MAX_BUFFERED)
                    .map_err(|e| e.code().to_owned())?,
            ),
        };
        let client = NetClient::connect(
            socket.clone(),
            WEB_SERVER_TOKEN,
            ClientConfig {
                server_key: Some(ServerKey(setup.key)),
                ..ClientConfig::default()
            },
            &Team(1),
        )
        .map_err(|e| e.to_string())?;
        Ok(Session {
            link,
            socket,
            client,
            kind,
            generation,
            opened: false,
            sent: false,
        })
    }

    struct Probe {
        setup: Setup,
        session: Option<Session>,
        /// `Some` in `'auto'` mode: the connection watchdog picks the transport.
        selector: Option<TransportSelector>,
        /// `Some` in `'flood'` mode.
        flood: Option<Flood>,
        ticks: u32,
        done: bool,
    }

    impl Probe {
        fn finish(&mut self, text: &str) {
            report(text);
            self.done = true;
        }

        /// Carries out one selector action.
        fn act(&mut self, action: SelectorAction) {
            match action {
                SelectorAction::Open { kind, generation } => {
                    // The old attempt (if any) is dropped first: its link closes.
                    self.session = None;
                    match open_session(&self.setup, kind, generation) {
                        Ok(session) => self.session = Some(session),
                        Err(e) => {
                            let next = self.selector.as_mut().and_then(|s| s.errored(generation));
                            match next {
                                Some(next) => self.act(next),
                                None => self.finish(&format!("error {e}")),
                            }
                        }
                    }
                }
                SelectorAction::Abandon { generation } => {
                    if self.session.as_ref().is_some_and(|s| s.generation == generation) {
                        self.session = None;
                    }
                }
                SelectorAction::Fail(e) => self.finish(&format!("error {}", e.code())),
            }
        }

        fn report_ok(&mut self, sealed: bool, kind: WebTransportKind, generation: u64, link: WebQueueStats) {
            // The sealed-record vector, computed here in wasm, for the harness to compare with the
            // native one.
            let vector = super::web_vector::digest(&super::web_vector::records());
            let mut text = format!("ok sealed={sealed} vector={vector}");
            if let Some(selector) = &self.selector {
                let transport = match kind {
                    WebTransportKind::WebTransport => "wt",
                    WebTransportKind::WebSocket => "ws",
                };
                let last = selector.last_error().map_or("none", |e| e.code());
                text.push_str(&format!(
                    " transport={transport} fallbacks={} generation={generation} last={last}",
                    selector.fallbacks()
                ));
            }
            if let Some(flood) = &self.flood {
                text.push_str(&format!(
                    " flood_records={} flood_bytes={} flood_refused={} max_buffered={} cap={MAX_BUFFERED} \
                     record={FLOOD_RECORD_BYTES} outbound_full={} peak_outbound_bytes={} outbound_bytes_limit={}",
                    flood.records,
                    flood.bytes,
                    flood.refused,
                    flood.max_buffered,
                    link.outbound_full,
                    link.peak_outbound_bytes,
                    WebQueueLimits::default().outbound_bytes,
                ));
            }
            self.finish(&text);
        }

        fn tick(&mut self) {
            if self.done {
                return;
            }
            self.ticks += 1;
            if let Some(selector) = self.selector.as_mut() {
                for action in selector.step() {
                    self.act(action);
                    if self.done {
                        return;
                    }
                }
            }
            let now = js_sys::Date::now() as u64;
            let Some(session) = self.session.as_mut() else {
                if self.ticks > MAX_TICKS {
                    self.finish("error web_open_timeout");
                }
                return;
            };
            session.client.update(now);
            let mut ended = None;
            let mut pong = false;
            while let Some(event) = session.client.poll_event() {
                match event {
                    ClientEvent::Message {
                        message: DuelMsg::Chat(text),
                        ..
                    } if text == "pong" => pong = true,
                    ClientEvent::Ended(end) => ended = Some(end.as_str().to_owned()),
                    _ => {}
                }
            }
            if pong {
                let (sealed, kind, generation, link) = (
                    session.client.is_sealed(),
                    session.kind,
                    session.generation,
                    session.socket.stats(),
                );
                self.report_ok(sealed, kind, generation, link);
                return;
            }
            if let Some(end) = ended {
                // In `auto` mode a session that ends (its connect timeout) before its transport
                // opened is a failed attempt: the selector decides what comes next.
                let generation = session.generation;
                let next = match self.selector.as_mut() {
                    Some(selector) if !session.opened => Some(selector.errored(generation)),
                    _ => None,
                };
                match next {
                    Some(Some(action)) => self.act(action),
                    // A stale generation: the selector already moved on.
                    Some(None) => {}
                    None => self.finish(&format!("error {end}")),
                }
                return;
            }
            if let Some(flood) = self.flood.as_mut()
                && session.client.is_connected()
            {
                flood.fill(&session.link, &mut session.socket);
            }
            // A `'flood'` probe pings only once its socket is backed up.
            let ready = self.flood.as_ref().is_none_or(|f| f.backed_up);
            if ready && !session.sent && session.client.is_connected() {
                session.sent = session
                    .client
                    .send(Channel::GAME_RPC, &DuelMsg::Chat("ping".into()))
                    .is_ok();
            }
            session.link.pump();
            if let Some(flood) = self.flood.as_mut() {
                flood.max_buffered = flood.max_buffered.max(session.link.buffered_amount());
            }
            let (state, generation, opened) = (session.link.state(), session.generation, session.opened);
            match state {
                BrowserLinkState::Open if !opened => {
                    session.opened = true;
                    if let Some(action) = self.selector.as_mut().and_then(|s| s.opened(generation)) {
                        self.act(action);
                    }
                }
                BrowserLinkState::Failed => match self.selector.as_mut().map(|s| s.errored(generation)) {
                    Some(Some(action)) => self.act(action),
                    // A stale generation: the selector already moved on.
                    Some(None) => {}
                    None => self.finish("error web_transport_failed"),
                },
                // Closed after it opened: the gateway refused the hello or dropped the session.
                BrowserLinkState::Closed => self.finish("error web_connection_lost"),
                _ => {}
            }
            if !self.done && self.ticks > MAX_TICKS {
                self.finish("error web_open_timeout");
            }
        }
    }

    fn start() -> Result<(), String> {
        let setup = Setup {
            ws_url: config("gw").ok_or("no gateway url")?,
            wt_url: config("wt").or_else(|| config("gw")).unwrap_or_default(),
            key: unhex(&config("key").ok_or("no key")?)
                .and_then(|k| k.try_into().ok())
                .ok_or("bad key")?,
            hello: WebHello::decode(&unhex(&config("hello").ok_or("no hello")?).ok_or("bad hello")?)
                .map_err(|e| e.code().to_owned())?,
        };
        let mut probe = Probe {
            setup,
            session: None,
            selector: None,
            flood: None,
            ticks: 0,
            done: false,
        };
        match config("transport").as_deref() {
            Some("auto") => {
                let mut selector = TransportSelector::new(
                    SelectorConfig {
                        open_timeout_steps: AUTO_OPEN_TIMEOUT_TICKS,
                        policy: FallbackPolicy::AllowWebSocket,
                    },
                    webtransport_available(),
                );
                let first = selector.start();
                probe.selector = Some(selector);
                probe.act(first);
            }
            Some("wt") => {
                // `gw` is the WebTransport URL in this mode.
                probe.setup.wt_url = probe.setup.ws_url.clone();
                probe.session = Some(open_session(&probe.setup, WebTransportKind::WebTransport, 1)?);
            }
            Some("flood") => {
                probe.flood = Some(Flood::default());
                probe.session = Some(open_session(&probe.setup, WebTransportKind::WebSocket, 1)?);
            }
            _ => probe.session = Some(open_session(&probe.setup, WebTransportKind::WebSocket, 1)?),
        }
        let probe = Rc::new(RefCell::new(probe));
        let tick = Closure::<dyn FnMut()>::new(move || probe.borrow_mut().tick());
        let set_interval: Function = Reflect::get(&js_sys::global(), &"setInterval".into())
            .map_err(|_| "no setInterval")?
            .dyn_into()
            .map_err(|_| "setInterval is not a function")?;
        set_interval
            .call2(&js_sys::global(), tick.as_ref(), &JsValue::from(10))
            .map_err(|_| "setInterval failed")?;
        // The page lives for one probe run: the interval keeps the closure for its whole life.
        tick.forget();
        Ok(())
    }

    pub fn run() {
        if let Err(e) = start() {
            report(&format!("error {e}"));
        }
    }
}
