// SPDX-License-Identifier: MPL-2.0
//! Peers that lie, stall or vanish, and leftovers from earlier transfers.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::bits::Bits;
use crate::crypto::{manifest_proof, sha256_bytes};
use crate::limit::Limit;
use crate::payload::PairingPayload;
use crate::tests::{
    STEPS_BIG, Scratch, drive, failed, manifest_for, offer, on_loopback, recv_terminal, verified, write_synth,
};
use crate::{
    BundleReceiver, BundleServer, HandoffError, ReceiveEvent, ReceiveHandle, ReceiveRequest, ServeEvent,
};

/// A loopback listener that hands every accepted socket to `serve`. Drop stops and joins it.
struct FakePeer {
    port: u16,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FakePeer {
    fn start(mut serve: impl FnMut(TcpStream) + Send + 'static) -> Result<Self, HandoffError> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let join = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        serve(stream);
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        });
        Ok(Self {
            port,
            stop,
            join: Some(join),
        })
    }
}

impl Drop for FakePeer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Reads up to the blank line that ends the request headers.
fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).ok() == Some(1) {
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

fn payload_at(port: u16) -> PairingPayload {
    PairingPayload {
        version: 1,
        game_id: "sample.game".to_string(),
        package_id: "org.example.sample".to_string(),
        addresses: vec!["127.0.0.1".to_string()],
        port,
        key: [0x5a; 32],
        expiry_unix: 4_102_444_800,
        manifest_path: "/manifest".to_string(),
    }
}

fn wait_receive(recv: &ReceiveHandle) -> Vec<ReceiveEvent> {
    let mut events = Vec::new();
    for _ in 0..STEPS_BIG {
        events.extend(recv.poll());
        if recv_terminal(&events) {
            break;
        }
        std::thread::yield_now();
    }
    events
}

/// A peer that answers every request with `body` and the extra header lines in `extra`.
fn answering_peer(extra: String, body: Vec<u8>) -> Result<FakePeer, HandoffError> {
    FakePeer::start(move |mut stream| {
        let _ = read_head(&mut stream);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{extra}\r\n", body.len());
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
    })
}

#[test]
fn manifest_from_a_peer_without_the_key_never_reaches_the_inbox() -> Result<(), HandoffError> {
    // Size 0 needs no chunk; size 6 has the chunk count of the paused transfer but not its bytes.
    for size in [0u64, 6] {
        let scratch = Scratch::new()?;
        let inbox = scratch.inbox()?;
        std::fs::write(inbox.join("existing.bin"), b"important-data")?;
        if size > 0 {
            std::fs::write(inbox.join("existing.bin.regia-part"), b"paused")?;
        }
        let before = std::fs::read_dir(&inbox)?.count();
        let json = manifest_for("existing.bin", size, 1024, &sha256_bytes(b"")).to_json()?;
        let peer = answering_peer(String::new(), json.into_bytes())?;
        let recv = BundleReceiver::start(payload_at(peer.port), &inbox)?;
        let events = wait_receive(&recv);
        assert!(!verified(&events), "size {size}: {events:?}");
        assert!(failed(&events, "manifest_unproven"), "size {size}: {events:?}");
        assert_eq!(std::fs::read(inbox.join("existing.bin"))?, b"important-data");
        assert_eq!(std::fs::read_dir(&inbox)?.count(), before, "size {size}");
        if size > 0 {
            assert_eq!(std::fs::read(inbox.join("existing.bin.regia-part"))?, b"paused");
        }
    }
    Ok(())
}

#[test]
fn manifest_proof_covers_the_manifest_the_request_and_the_key() -> Result<(), HandoffError> {
    let sent = manifest_for("bundle.bin", 0, 1024, &sha256_bytes(b""))
        .to_json()?
        .into_bytes();
    let renamed = manifest_for("renamed.bin", 0, 1024, &sha256_bytes(b""))
        .to_json()?
        .into_bytes();
    let payload = payload_at(1);
    let good = manifest_proof(&payload.key, "sample.game", "/manifest", &sent);
    let hex = good.split_once(' ').map_or("", |(_, hex)| hex).to_string();
    let cases = [
        ("the sender's own proof", good.clone(), &sent, None),
        ("another manifest", good.clone(), &renamed, Some("tampered")),
        (
            "another path",
            manifest_proof(&payload.key, "sample.game", "/other", &sent),
            &sent,
            Some("tampered"),
        ),
        (
            "another key",
            manifest_proof(&[0; 32], "sample.game", "/manifest", &sent),
            &sent,
            Some("tampered"),
        ),
        (
            "the token of the request",
            format!("2 {}", payload.token()),
            &sent,
            Some("tampered"),
        ),
        (
            "another version",
            format!("1 {hex}"),
            &sent,
            Some("manifest_unproven"),
        ),
        ("no hex", "2 zz".to_string(), &sent, Some("manifest_unproven")),
    ];
    for (what, proof, body, want) in cases {
        let scratch = Scratch::new()?;
        let inbox = scratch.inbox()?;
        let peer = answering_peer(format!("Regia-Manifest-Proof: {proof}\r\n"), body.clone())?;
        let recv = BundleReceiver::start(payload_at(peer.port), &inbox)?;
        let events = wait_receive(&recv);
        match want {
            None => assert!(verified(&events), "{what}: {events:?}"),
            Some(reason) => {
                assert!(failed(&events, reason), "{what}: {events:?}");
                assert_eq!(std::fs::read_dir(&inbox)?.count(), 0, "{what}");
            }
        }
    }
    Ok(())
}

#[test]
fn an_empty_bundle_never_replaces_a_file() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let kept = inbox.join("existing.bin");
    std::fs::write(&kept, b"important-data")?;
    let manifest = manifest_for("existing.bin", 0, 1024, &sha256_bytes(b""));
    let json = manifest.to_json()?;

    // A sender that holds the key.
    let payload = payload_at(1);
    let proof = manifest_proof(&payload.key, "sample.game", "/manifest", json.as_bytes());
    let peer = answering_peer(
        format!("Regia-Manifest-Proof: {proof}\r\n"),
        json.clone().into_bytes(),
    )?;
    let recv = BundleReceiver::start(payload_at(peer.port), &inbox)?;
    let events = wait_receive(&recv);
    assert!(failed(&events, "protocol"), "{events:?}");
    assert_eq!(std::fs::read(&kept)?, b"important-data");

    // A granted stream.
    let request = crate::ImportRequest {
        expected_game_id: "sample.game",
        manifest_json: Some(&json),
        dest_dir: &inbox,
    };
    let stream = crate::import_bundle_stream(std::io::empty(), &request);
    assert!(matches!(stream, Err(HandoffError::BadManifest(_))), "{stream:?}");
    assert_eq!(std::fs::read(&kept)?, b"important-data");

    // A container file.
    let empty = scratch.path.join("empty.bin");
    std::fs::write(&empty, b"")?;
    let container = scratch.path.join("empty.regiabundle");
    crate::write_regiabundle(&manifest, &empty, &container)?;
    let import = crate::import_regiabundle(&container, "sample.game", &inbox);
    assert!(matches!(import, Err(HandoffError::BadManifest(_))), "{import:?}");
    assert_eq!(std::fs::read(&kept)?, b"important-data");
    assert_eq!(std::fs::read_dir(&inbox)?.count(), 1);
    Ok(())
}

#[test]
fn debug_text_never_holds_the_pairing_key() -> Result<(), HandoffError> {
    let payload = payload_at(9);
    let uri = payload.to_uri()?;
    let key_hex = "5a".repeat(32);
    assert!(uri.contains(&key_hex));
    let shown = [
        format!("{payload:?}"),
        format!("{:?}", crate::platform::ScanOutcome::ScannedUri(uri.clone())),
        format!("{:#?}", Some((&payload, 1))),
    ];
    for text in shown {
        assert!(!text.contains(&key_hex), "{text}");
        assert!(!text.contains("90, 90") && !text.contains("90,\n"), "{text}");
    }
    Ok(())
}

#[test]
fn a_url_is_logged_by_its_kind_only() -> Result<(), HandoffError> {
    use crate::platform::url_kind;
    assert_eq!(url_kind(&payload_at(9).to_uri()?), "pairing");
    assert_eq!(url_kind("REGIA-COMPANION:2?k=5a"), "pairing");
    assert_eq!(url_kind("file:///private/var/a.regiabundle"), "file");
    assert_eq!(url_kind("https://example.org/?k=5a"), "other");
    Ok(())
}

/// The game id is this file's own: a receiver in `tests.rs` that falls back to mDNS must not find
/// these servers.
fn small_offer(scratch: &Scratch, name: &str) -> Result<crate::BundleOffer, HandoffError> {
    let src = scratch.path.join("src.bin");
    write_synth(&src, 64)?;
    let sha = crate::file_sha256(&src)?;
    let mut manifest = manifest_for(name, 64, 32, &sha);
    manifest.game_id = "hardening.game".to_string();
    Ok(offer(&src, manifest, Duration::from_secs(600)))
}

/// Sends one byte every 100 ms for 12 seconds at most, or until the other side closes.
fn trickle(mut stream: TcpStream) {
    for _ in 0..120 {
        if stream.write_all(b"G").is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn dropping_a_serve_does_not_wait_for_a_stalled_peer() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let serve = BundleServer::start(small_offer(&scratch, "bundle.bin")?)?;
    let mut silent = TcpStream::connect((Ipv4Addr::LOCALHOST, serve.port()))?;
    silent.write_all(b"G")?;
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    drop(serve);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    Ok(())
}

#[test]
fn a_peer_that_trickles_its_request_does_not_keep_others_out() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let serve = BundleServer::start(small_offer(&scratch, "bundle.bin")?)?;
    let slow = TcpStream::connect((Ipv4Addr::LOCALHOST, serve.port()))?;
    let slow = std::thread::spawn(move || trickle(slow));
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &scratch.inbox()?)?;
    let mut events = Vec::new();
    while !recv_terminal(&events) && started.elapsed() < Duration::from_secs(20) {
        events.extend(recv.poll());
        std::thread::sleep(Duration::from_millis(5));
    }
    let took = started.elapsed();
    let _ = slow.join();
    assert!(verified(&events), "{events:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    Ok(())
}

#[test]
fn dropping_a_receive_does_not_wait_for_a_stalled_sender() -> Result<(), HandoffError> {
    for sent in ["", "HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\nx"] {
        let scratch = Scratch::new()?;
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = Arc::clone(&held);
        let peer = FakePeer::start(move |mut stream| {
            let _ = read_head(&mut stream);
            let _ = stream.write_all(sent.as_bytes());
            crate::error::lock(&keep).push(stream);
        })?;
        let recv = BundleReceiver::start(payload_at(peer.port), &scratch.inbox()?)?;
        while crate::error::lock(&held).is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        drop(recv);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }
    Ok(())
}

/// 2,000 bytes with a deadline of 0.3 s plus 1.7 s for the body, and an idle limit of 1 s.
fn short_limit(cancel: &AtomicBool) -> Limit<'_> {
    Limit::new(cancel, Duration::from_millis(300), Duration::from_secs(1), 1_180)
}

#[test]
fn a_slow_body_that_keeps_moving_arrives_and_a_trickle_does_not() -> Result<(), HandoffError> {
    // Bytes per write, pause between writes, and whether the body arrives.
    for (step, pause, arrives) in [(200usize, 100u64, true), (1, 20, false)] {
        let peer = FakePeer::start(move |mut stream| {
            let _ = read_head(&mut stream);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2000\r\n\r\n");
            for _ in 0..2000 / step {
                if stream.write_all(&vec![7u8; step]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(pause));
            }
        })?;
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let got = crate::http::get("127.0.0.1", peer.port, "/", "", 4096, &mut short_limit(&cancel));
        let took = started.elapsed();
        if arrives {
            assert_eq!(got?.body.len(), 2000);
            assert!(took > Duration::from_millis(700), "not slow: {took:?}");
        } else {
            assert!(matches!(&got, Err(HandoffError::Io(err)) if err.kind() == std::io::ErrorKind::TimedOut));
            assert!(took < Duration::from_secs(4), "{took:?}");
        }
    }
    Ok(())
}

#[test]
fn a_reply_reaches_a_slow_reader_and_gives_up_on_one_that_stopped() -> Result<(), HandoffError> {
    // Larger than the buffers of a loopback socket, so the writer depends on the reader.
    let body = vec![7u8; 24 * 1024 * 1024];
    let reply = crate::http::HttpReply {
        status: 200,
        reason: "OK",
        content_type: "application/octet-stream",
        body: &body,
        manifest_proof: None,
    };
    for reads in [true, false] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut far = TcpStream::connect(listener.local_addr()?)?;
        let (mut near, _) = listener.accept()?;
        near.set_nonblocking(true)?;
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let join = std::thread::spawn(move || {
            let mut buf = vec![0u8; 1024 * 1024];
            while reads && far.read(&mut buf).is_ok_and(|n| n > 0) {
                std::thread::sleep(Duration::from_millis(10));
            }
            while !reads && !stop.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let cancel = AtomicBool::new(false);
        let idle = Duration::from_millis(700);
        let mut limit = Limit::new(&cancel, Duration::from_millis(1), idle, 1024 * 1024);
        let wrote = crate::http::write_response(&mut near, &reply, &mut limit);
        done.store(true, Ordering::Release);
        drop(near);
        let _ = join.join();
        assert_eq!(wrote.is_ok(), reads, "{wrote:?}");
    }
    Ok(())
}

/// A client that takes the headers of the last reply and then breaks the connection.
#[test]
fn a_last_reply_that_never_arrived_does_not_complete_the_serve() -> Result<(), HandoffError> {
    for size in [0u64, 64 * 1024] {
        let scratch = Scratch::new()?;
        let src = scratch.path.join("src.bin");
        write_synth(&src, size)?;
        let sha = crate::file_sha256(&src)?;
        let mut manifest = manifest_for("last.bin", size, 1024 * 1024, &sha);
        manifest.game_id = "hardening.game".to_string();
        let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
        let payload = on_loopback(serve.payload());
        let paths: &[&str] = if size == 0 {
            &["/manifest"]
        } else {
            &["/manifest", "/chunk/0"]
        };
        for path in paths {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, payload.port))?;
            let token = payload.token();
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nAuthorization: Regia-HMAC {token}\r\n\r\n"
            )?;
            assert!(read_head(&mut stream).starts_with("HTTP/1.1 200"));
            // Unread bytes make the close a reset, as for a phone that left the network.
            let mut one = [0u8; 1];
            stream.read_exact(&mut one)?;
        }
        std::thread::sleep(Duration::from_millis(200));
        let early = serve.poll();
        assert!(
            !early.iter().any(|ev| matches!(ev, ServeEvent::Completed)),
            "size {size}: {early:?}"
        );
        let recv = BundleReceiver::start(payload, &scratch.inbox()?)?;
        let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_BIG, true);
        assert!(verified(&recv_ev), "size {size}: {recv_ev:?}");
        assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    }
    Ok(())
}

#[test]
fn a_leftover_partial_without_its_bitmap_does_not_spoil_a_transfer() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let serve = BundleServer::start(small_offer(&scratch, "bundle.bin")?)?;
    let inbox = scratch.inbox()?;
    // Longer than the bundle, so no chunk write covers its tail.
    std::fs::write(inbox.join("bundle.bin.regia-part"), vec![7u8; 300_000])?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let events = wait_receive(&recv);
    assert!(verified(&events), "{events:?}");
    Ok(())
}

#[test]
fn a_transfer_that_failed_its_digest_starts_over_on_the_next_try() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let offer = small_offer(&scratch, "bundle.bin")?;
    let size = usize::try_from(offer.manifest.size).unwrap_or(0);
    let mut bits = Bits::new(offer.manifest.chunk_count())?;
    for index in 0..bits.count() {
        bits.set(index);
    }
    let serve = BundleServer::start(offer)?;
    let inbox = scratch.inbox()?;
    // A finished partial of an older build of the bundle: same name, size and chunk count.
    std::fs::write(inbox.join("bundle.bin.regia-part"), vec![7u8; size])?;
    std::fs::write(inbox.join("bundle.bin.regia-bits"), bits.encode())?;
    let first = wait_receive(&BundleReceiver::start(on_loopback(serve.payload()), &inbox)?);
    assert!(failed(&first, "hash_mismatch"), "{first:?}");
    let second = wait_receive(&BundleReceiver::start(on_loopback(serve.payload()), &inbox)?);
    assert!(verified(&second), "{second:?}");
    Ok(())
}

#[test]
fn a_failed_import_leaves_no_bitmap_for_the_partial_it_overwrote() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let mut bits = Bits::new(1)?;
    bits.set(0);
    std::fs::write(inbox.join("bundle.bin.regia-part"), b"paused")?;
    std::fs::write(inbox.join("bundle.bin.regia-bits"), bits.encode())?;
    let json = manifest_for("bundle.bin", 6, 1024, &sha256_bytes(b"paused")).to_json()?;
    let request = crate::ImportRequest {
        expected_game_id: "sample.game",
        manifest_json: Some(&json),
        dest_dir: &inbox,
    };
    assert!(crate::import_bundle_stream(&b"other!"[..], &request).is_err());
    assert!(!inbox.join("bundle.bin.regia-part").exists());
    assert!(!inbox.join("bundle.bin.regia-bits").exists());
    Ok(())
}

#[test]
fn an_oversized_bitmap_is_discarded_without_reading_it() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let serve = BundleServer::start(small_offer(&scratch, "bundle.bin")?)?;
    let inbox = scratch.inbox()?;
    // Sparse, so it takes no disk space. No machine can hold it in memory.
    let bits = inbox.join("bundle.bin.regia-bits");
    let file = std::fs::File::create(&bits)?;
    if cfg!(windows) {
        // A file is sparse there only when it is marked.
        let marked = std::process::Command::new("fsutil")
            .args(["sparse", "setflag"])
            .arg(&bits)
            .output()?;
        assert!(marked.status.success(), "{marked:?}");
    }
    file.set_len(1 << 40)?;
    drop(file);
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let events = wait_receive(&recv);
    assert!(verified(&events), "{events:?}");
    Ok(())
}

/// Progress must not look at every chunk of the bundle again after each chunk. The same chunks of a small
/// bundle give the time of the transfer itself on this machine. A receiver that looks at every chunk takes
/// the whole cost of that on top and is over the bar in every attempt; a burst of other load is not.
#[test]
fn progress_of_a_bundle_with_many_chunks_stays_cheap() -> Result<(), HandoffError> {
    let mut slow = Vec::new();
    for _ in 0..3 {
        let (few, _) = receive_the_last_600_chunks_of(1_024)?;
        let (many, recount) = receive_the_last_600_chunks_of(1_048_576)?;
        if many < few + recount / 2 {
            return Ok(());
        }
        slow.push((few, many, recount));
    }
    panic!("(few chunks, many chunks, cost of counting each time) of each attempt: {slow:?}");
}

/// Receives the last 600 of `chunks` chunks. Returns the time that took, and what one look at every chunk
/// per received chunk would have cost.
fn receive_the_last_600_chunks_of(chunks: u32) -> Result<(Duration, Duration), HandoffError> {
    const FRESH: u32 = 600;
    let payload = payload_at(1);
    let manifest = manifest_for("many.bin", u64::from(chunks), 1, &sha256_bytes(b""));
    let mut bits = Bits::new(chunks)?;
    for index in FRESH..chunks {
        bits.set(index);
    }
    // What one look at every chunk per fresh chunk would cost on this machine, at this load.
    let started = Instant::now();
    let mut marked = 0u32;
    for _ in 0..FRESH / 30 {
        for index in 0..chunks {
            marked += u32::from(bits.get(index) && manifest.plain_len(index).is_some());
        }
    }
    assert_eq!(marked, (chunks - FRESH) * (FRESH / 30));
    let recount = started.elapsed() * 30;
    let part = payload.clone();
    let json = manifest.to_json()?.into_bytes();
    let peer = FakePeer::start(move |mut stream| {
        let head = read_head(&mut stream);
        let path = head.split(' ').nth(1).unwrap_or("").to_string();
        let index = path
            .strip_prefix("/chunk/")
            .and_then(|text| text.parse::<u64>().ok());
        let (proof, body) = match index {
            Some(index) => (
                String::new(),
                crate::crypto::seal(&part.key, index, b"x").unwrap_or_default(),
            ),
            None => (
                format!(
                    "Regia-Manifest-Proof: {}\r\n",
                    manifest_proof(&part.key, &part.game_id, &path, &json)
                ),
                json.clone(),
            ),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{proof}\r\n",
            body.len()
        );
        let _ = stream.write_all(&body);
    })?;
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    std::fs::write(inbox.join("many.bin.regia-bits"), bits.encode())?;
    std::fs::File::create(inbox.join("many.bin.regia-part"))?.set_len(u64::from(chunks))?;
    let request = ReceiveRequest {
        dest_dir: inbox,
        stop_after_new_chunks: Some(FRESH),
    };
    let started = Instant::now();
    let recv = BundleReceiver::start_request(payload_at(peer.port), request)?;
    let events = wait_receive(&recv);
    let took = started.elapsed();
    let received: Vec<u64> = events
        .iter()
        .filter_map(|ev| match ev {
            ReceiveEvent::Progress { received, .. } => Some(*received),
            _ => None,
        })
        .collect();
    let first = u64::from(chunks - FRESH) + 1;
    assert_eq!(
        received,
        (first..=u64::from(chunks)).collect::<Vec<_>>(),
        "{events:?}"
    );
    Ok((took, recount))
}

#[test]
fn an_import_intent_opens_only_content_uris() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let json = manifest_for("bundle.bin", 5, 1024, &sha256_bytes(b"hello")).to_json()?;
    for (uri, allowed) in [
        ("content://org.example.provider/bundle", true),
        ("file:///data/data/org.example.sample/files/save.bin", false),
        ("FILE:///dev/zero", false),
        ("/dev/zero", false),
        ("android.resource://org.example.sample/1", false),
        ("x-content://org.example.provider/bundle", false),
        ("cont\u{e9}nt://org.example.provider/bundle", false),
    ] {
        let mut recv = crate::EmbeddableReceiver::new("sample.game", inbox.clone());
        let mut opened = false;
        let pending = crate::PendingImport {
            uri: uri.to_string(),
            manifest_json: Some(json.clone()),
        };
        recv.handle_import_intent(pending, |_| {
            opened = true;
            Ok(&b"hello"[..])
        });
        assert_eq!(opened, allowed, "{uri}");
        assert_eq!(recv.is_running(), allowed, "{uri}");
        if !allowed {
            assert!(failed(&recv.poll(), "protocol"), "{uri}");
            assert!(matches!(
                crate::platform::open_import_stream(uri),
                Err(HandoffError::Protocol(_))
            ));
        }
    }
    Ok(())
}

#[test]
fn a_manifest_path_with_a_space_is_refused() -> Result<(), HandoffError> {
    let mut payload = payload_at(4000);
    for path in ["/my manifest", "/a HTTP/1.1", "/ ", "/tab\t"] {
        payload.manifest_path = path.to_string();
        assert!(payload.to_uri().is_err(), "{path:?}");
        assert!(!crate::payload::valid_manifest_path(path), "{path:?}");
    }
    payload.manifest_path = "/!~".to_string();
    let uri = payload.to_uri()?;
    assert_eq!(PairingPayload::parse(&uri)?.manifest_path, "/!~");
    assert!(PairingPayload::parse(&uri.replace("%2f%21~", "%2f%20~")).is_err());
    Ok(())
}

#[test]
fn a_pairing_uri_holds_at_most_32_addresses() -> Result<(), HandoffError> {
    let mut payload = payload_at(4000);
    payload.addresses = (1..=32).map(|last| format!("10.0.0.{last}")).collect();
    let uri = payload.to_uri()?;
    assert_eq!(PairingPayload::parse(&uri)?.addresses.len(), 32);
    let longer = uri.replace("10.0.0.1%2c", "10.0.0.1%2c10.0.0.33%2c");
    assert_ne!(longer, uri);
    assert!(PairingPayload::parse(&longer).is_err());
    payload.addresses.push("10.0.0.33".to_string());
    assert!(payload.to_uri().is_err());
    Ok(())
}

/// Finds its server over mDNS on this machine, so it only prints a note where that is blocked.
#[test]
fn a_typed_code_keeps_the_callers_reconnect_window() -> Result<(), HandoffError> {
    let payload = payload_at(1);
    let mut manifest = manifest_for("typed.bin", 64, 32, &sha256_bytes(b""));
    manifest.game_id = "hardening.typed".to_string();
    let json = manifest.to_json()?.into_bytes();
    let proof = manifest_proof(&payload.key, "hardening.typed", "/manifest", &json);
    // Answers for the manifest and then drops every connection, like a sender that went away.
    let peer = FakePeer::start(move |mut stream| {
        if read_head(&mut stream).starts_with("GET /manifest ") {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nRegia-Manifest-Proof: {proof}\r\n\r\n",
                json.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&json);
        }
    })?;
    let daemon = crate::mdns::announce("hardening.typed", "/manifest", peer.port, payload.expiry_unix);
    let scratch = Scratch::new()?;
    let mut recv = crate::EmbeddableReceiver::new("hardening.typed", scratch.inbox()?);
    recv.set_reconnect_window(Duration::ZERO);
    let key = crate::crypto::encode_hex(&payload.key);
    let started = (0..10).any(|_| recv.start_typed_code(&key).is_ok());
    if !started {
        eprintln!("skipped: no mDNS on this machine");
    }
    let begun = Instant::now();
    let mut events = Vec::new();
    while started && !recv_terminal(&events) && begun.elapsed() < Duration::from_secs(20) {
        events.extend(recv.poll());
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Some(daemon) = daemon {
        crate::mdns::shutdown(daemon);
    }
    assert!(!started || failed(&events, "no_address"), "{events:?}");
    Ok(())
}
