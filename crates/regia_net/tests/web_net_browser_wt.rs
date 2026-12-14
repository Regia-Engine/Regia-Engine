// SPDX-License-Identifier: MPL-2.0
//! The WebTransport browser half of `web_net_native_interop` (spec 141 § 7, ADR-11350): headless
//! Chrome runs `examples/web_net_browser.rs` built with the `browser-webtransport` feature, opens
//! a real HTTP/3 WebTransport session to [`regia_net::web::WtEndpoint`] in this process, sends the
//! hello on the first bidirectional stream and carries the sealed session as QUIC datagrams through
//! the gateway to a native server.
//!
//! Needs a browser (`REGIA_WEB_NET_CHROME` with optional `REGIA_WEB_NET_CHROME_LIBS`, or
//! `REGIA_WEB_NET_FIREFOX` with optional `REGIA_WEB_NET_FIREFOX_LIBS` and `REGIA_WEB_NET_CERTUTIL`)
//! and `REGIA_WEB_NET_PKG_WT` (the wasm-bindgen `--target web` output of the probe built with
//! `browser-webtransport`). Without them the test fails under `REGIA_WEB_GAMES_REQUIRE_BROWSER=1`
//! and otherwise prints that it did not run. Chrome trusts exactly the test key
//! (`--ignore-certificate-errors-spki-list`), Firefox a throwaway test CA, each in a throwaway
//! profile (tests/common/web_page.rs); validation is never switched off. Real time paces the loop (a browser and a
//! real UDP path); the outcome is decided by what arrived, never by how long it took.

mod common;
#[path = "common/web_page.rs"]
mod web_page;
#[path = "common/web_vector.rs"]
mod web_vector;

use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use common::{Duel, DuelMsg};
use regia_net::crypto::ServerIdentity;
use regia_net::prelude::*;
use regia_net::web::{
    AdmissionConfig, HubAdmission, HubSecret, JoinGrant, RouteConfig, WebGateway, WebGatewayLimits, WebHello,
    WebLinkCaps, WebTransportKind, WtEndpoint, WtEndpointConfig,
};
use regia_net::{LoopbackNet, LoopbackSocket};
use web_page::{Browser, hex, page_host};

const ROUTE: &str = "arena";
const CONTENT: [u8; 32] = [0xC7; 32];

const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><title>regia web_net webtransport probe</title>
<script type="module">
import init from './web_net_browser.js';
let sent = false;
const done = (t) => { if (!sent) { sent = true; fetch('/result?' + encodeURIComponent(t)); } };
window.addEventListener('error', (e) => done('error trap ' + e.message));
window.addEventListener('unhandledrejection', (e) => done('error trap ' + e.reason));
globalThis.REGIA_PROBE = { gw: '__GW__', key: '__KEY__', hello: '__HELLO__', transport: 'wt' };
const poll = setInterval(() => { if (globalThis.REGIA_PROBE_RESULT) { clearInterval(poll); done(globalThis.REGIA_PROBE_RESULT); } }, 20);
try { await init(); } catch (e) { done('error trap ' + e); }
</script>
"#;

#[test]
fn web_net_native_interop_in_browser_over_webtransport() {
    let (Some(browser), Some(pkg)) = (Browser::from_env(), std::env::var_os("REGIA_WEB_NET_PKG_WT")) else {
        if std::env::var("REGIA_WEB_GAMES_REQUIRE_BROWSER").as_deref() == Ok("1") {
            panic!(
                "web_net_native_interop (WebTransport): REGIA_WEB_GAMES_REQUIRE_BROWSER=1, but no browser \
                 (REGIA_WEB_NET_CHROME or REGIA_WEB_NET_FIREFOX) or no REGIA_WEB_NET_PKG_WT (the probe built with \
                 browser-webtransport) is set"
            );
        }
        eprintln!(
            "web_net_native_interop_in_browser_over_webtransport: NOT RUN (no browser runner configured)"
        );
        return;
    };
    let pkg = PathBuf::from(pkg);

    // Native server behind the gateway, on a loopback hop.
    let net = LoopbackNet::new();
    let server_addr = SocketAddr::from(([127, 0, 0, 1], 7777));
    let identity = ServerIdentity::generate().expect("os entropy");
    let key = identity.public();
    let mut server: NetServer<Duel, LoopbackSocket> = NetServer::new(
        net.bind(server_addr).expect("bind"),
        ServerConfig {
            identity: Some(identity),
            ..ServerConfig::default()
        },
    );
    let page_listener = TcpListener::bind("127.0.0.1:0").expect("bind page host");
    let page_origin = format!("http://{}", page_listener.local_addr().expect("addr"));
    let mut hub = HubAdmission::new(
        AdmissionConfig {
            allowed_origins: vec![page_origin.clone()],
            routes: vec![RouteConfig {
                name: ROUTE.into(),
                content_hash: CONTENT,
                server_key: key,
                max_sessions: 1,
            }],
            ..AdmissionConfig::default()
        },
        HubSecret::from_bytes([11; 32]),
    );
    let hello = WebHello {
        content_hash: CONTENT,
        grant: hub
            .mint(&JoinGrant {
                route: ROUTE.into(),
                origin: page_origin.clone(),
                content_hash: CONTENT,
                server_key: key,
                not_after_s: 100,
                grant_id: 1,
            })
            .expect("grant"),
    }
    .encode()
    .expect("hello");

    // The gateway's HTTP/3 endpoint with a test certificate the browser trusts (Chrome by its key
    // only, Firefox by a throwaway test CA).
    let certificate = browser.test_certificate();
    let endpoint = WtEndpoint::start(WtEndpointConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        allowed_origins: vec![page_origin.clone()],
        certificate_chain_der: certificate.chain_der.clone(),
        private_key_pkcs8_der: certificate.key_pkcs8_der.clone(),
        queue_records: 256,
        pending_sessions: 2,
        hello_timeout_s: 10,
    })
    .expect("endpoint starts");
    let port = endpoint.local_addr().port();
    let gw_url = format!("https://127.0.0.1:{port}/regia/{ROUTE}");

    let page = PAGE
        .replace("__GW__", &gw_url)
        .replace("__KEY__", &hex(&key.0))
        .replace("__HELLO__", &hex(&hello));
    let result = Arc::new(Mutex::new(None));
    let stop = Arc::new(AtomicBool::new(false));
    let host = {
        let (result, stop, pkg) = (result.clone(), stop.clone(), pkg.clone());
        std::thread::spawn(move || page_host(page_listener, page, pkg, result, stop))
    };
    let profile = regia_test_utils::unique_temp_dir("web_net_browser_wt");
    let mut command = browser
        .command(
            &certificate,
            &profile,
            &[format!("--origin-to-force-quic-on=127.0.0.1:{port}")],
            &format!("{page_origin}/"),
        )
        .expect("browser profile");
    let mut child = command.spawn().expect("start browser");

    let mut gateway = WebGateway::new(server_addr, WebGatewayLimits::default());
    let mut session = None;
    let (mut admitted, mut joined, mut got_ping) = (false, false, false);
    // 8,000 steps of 5 ms bound the run, past the page's own 3,000-tick give-up.
    for step in 1..=8_000u64 {
        if session.is_none()
            && let Some((peer, up)) = endpoint.try_accept()
            && let Ok(ticket) =
                WebHello::admit(&mut hub, up.peer.ip(), &up.origin, &up.route, peer.hello(), 10)
        {
            admitted = true;
            let caps =
                WebLinkCaps::new(WebTransportKind::WebTransport, peer.max_datagram_size()).expect("caps");
            let id = gateway
                .open(
                    ticket,
                    caps,
                    net.bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind"),
                )
                .expect("open");
            session = Some((id, peer));
        }
        if let Some((id, peer)) = session.as_mut() {
            while let Ok(Some(r)) = peer.read_record() {
                let _ = gateway.from_browser(*id, &r);
            }
        }
        server.update(step * 5);
        while let Some(event) = server.poll_event() {
            match event {
                ServerEvent::PeerJoined { .. } => joined = true,
                ServerEvent::Message {
                    peer,
                    message: DuelMsg::Chat(t),
                    ..
                } if t == "ping" => {
                    got_ping = true;
                    let _ = server.send(peer, Channel::GAME_RPC, &DuelMsg::Chat("pong".into()));
                }
                _ => {}
            }
        }
        gateway.pump();
        if let Some((id, peer)) = session.as_mut() {
            while let Some(r) = gateway.pop_to_browser(*id) {
                let _ = peer.send_record(&r);
            }
        }
        if result.lock().unwrap_or_else(PoisonError::into_inner).is_some() {
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = child.kill();
    let _ = child.wait();
    stop.store(true, Ordering::Relaxed);
    let _ = host.join();
    let _ = std::fs::remove_dir_all(&profile);
    let result = result.lock().unwrap_or_else(PoisonError::into_inner).take();
    eprintln!(
        "web_net_native_interop_in_browser_over_webtransport [{}]: result={result:?} admitted={admitted} \
         joined={joined} got_ping={got_ping} gateway={:?} endpoint={:?}",
        browser.name(),
        gateway.stats(),
        endpoint.stats()
    );
    let expected = format!(
        "ok sealed=true vector={}",
        web_vector::digest(&web_vector::records())
    );
    assert_eq!(
        result.as_deref(),
        Some(expected.as_str()),
        "the browser client sealed a session over WebTransport datagrams, got the native pong and computed the native vector"
    );
    assert!(admitted && joined && got_ping);
    assert_eq!(gateway.stats().plain_refused, 0);
}
