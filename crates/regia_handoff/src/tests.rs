// SPDX-License-Identifier: MPL-2.0
//! Loopback transfers, refusal cases, and pairing parse checks.
//! Temp directories use the process id plus a counter. This crate does not depend on the engine
//! facade, so it does not use the shared temp helper.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::crypto::{self, sha256_bytes};
use crate::mdns::txt_matches;
use crate::payload::PairingPayload;
use crate::qr::QrModules;
use crate::receiver::prefer_address;
use crate::{
    BUNDLE_SCHEMA, BundleManifest, BundleOffer, BundleReceiver, BundleServer, DEFAULT_CHUNK_SIZE,
    HandoffError, PlatformPackages, PortChoice, ReceiveEvent, ReceiveRequest, ServeEvent, file_sha256,
};

pub(crate) const STEPS_FAST: u32 = 20_000_000;
pub(crate) const STEPS_BIG: u32 = 20_000_000;

pub(crate) struct Scratch {
    pub(crate) path: PathBuf,
}

impl Scratch {
    pub(crate) fn new() -> Result<Self, HandoffError> {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("regia-handoff-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn inbox(&self) -> Result<PathBuf, HandoffError> {
        let path = self.path.join("inbox");
        std::fs::create_dir(&path)?;
        Ok(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn synth_byte(offset: u64) -> u8 {
    u8::try_from(offset.wrapping_mul(131).wrapping_add(17) & 0xff).unwrap_or(0)
}

pub(crate) fn write_synth(path: &Path, size: u64) -> Result<(), HandoffError> {
    let mut file = std::fs::File::create(path)?;
    let mut buf = [0u8; 64 * 1024];
    let mut offset = 0u64;
    let cap = u64::try_from(buf.len()).map_err(|_| HandoffError::Protocol("buffer".to_string()))?;
    while offset < size {
        let n = usize::try_from((size - offset).min(cap))
            .map_err(|_| HandoffError::Protocol("buffer".to_string()))?;
        for (i, slot) in buf[..n].iter_mut().enumerate() {
            let at = offset + u64::try_from(i).unwrap_or(0);
            *slot = synth_byte(at);
        }
        std::io::Write::write_all(&mut file, &buf[..n])?;
        offset += u64::try_from(n).unwrap_or(0);
    }
    file.sync_all()?;
    Ok(())
}

pub(crate) fn manifest_for(name: &str, size: u64, chunk_size: u32, sha: &str) -> BundleManifest {
    BundleManifest {
        schema: BUNDLE_SCHEMA.to_string(),
        game_id: "sample.game".to_string(),
        game_display_name: "Sample".to_string(),
        packages: PlatformPackages {
            android: "org.example.sample".to_string(),
            ios: String::new(),
            windows: String::new(),
            linux: String::new(),
            macos: String::new(),
        },
        name: name.to_string(),
        size,
        sha256: sha.to_string(),
        chunk_size,
        kind: "save".to_string(),
        kind_version: 1,
        rules_id: "rules.1".to_string(),
        min_game_version: "1".to_string(),
    }
}

pub(crate) fn offer(path: &Path, manifest: BundleManifest, idle: Duration) -> BundleOffer {
    BundleOffer {
        path: path.to_path_buf(),
        game_id: manifest.game_id.clone(),
        package_id: "org.example.sample".to_string(),
        port: PortChoice::Ephemeral,
        idle_timeout: idle,
        manifest,
    }
}

pub(crate) fn on_loopback(payload: &PairingPayload) -> PairingPayload {
    let mut copy = payload.clone();
    copy.addresses = vec!["127.0.0.1".to_string()];
    copy
}

fn serve_terminal(events: &[ServeEvent]) -> bool {
    events.iter().any(|ev| {
        matches!(
            ev,
            ServeEvent::Completed | ServeEvent::Cancelled | ServeEvent::TimedOut | ServeEvent::Error { .. }
        )
    })
}

pub(crate) fn recv_terminal(events: &[ReceiveEvent]) -> bool {
    events
        .iter()
        .any(|ev| matches!(ev, ReceiveEvent::Verified { .. } | ReceiveEvent::Failed { .. }))
}

pub(crate) fn drive(
    serve: &crate::ServeHandle,
    recv: &crate::ReceiveHandle,
    steps: u32,
    wait_serve: bool,
) -> (Vec<ServeEvent>, Vec<ReceiveEvent>) {
    let mut serve_events = Vec::new();
    let mut recv_events = Vec::new();
    for _ in 0..steps {
        serve_events.extend(serve.poll());
        recv_events.extend(recv.poll());
        let recv_done = recv_terminal(&recv_events);
        let serve_done = serve_terminal(&serve_events);
        if recv_done && (!wait_serve || serve_done) {
            break;
        }
        std::thread::yield_now();
    }
    (serve_events, recv_events)
}

pub(crate) fn failed(events: &[ReceiveEvent], reason: &str) -> bool {
    events
        .iter()
        .any(|ev| matches!(ev, ReceiveEvent::Failed { reason: got } if got == reason))
}

pub(crate) fn verified(events: &[ReceiveEvent]) -> bool {
    events
        .iter()
        .any(|ev| matches!(ev, ReceiveEvent::Verified { .. }))
}

pub(crate) fn poll_serve(serve: &crate::ServeHandle, steps: u32) -> Vec<ServeEvent> {
    let mut events = Vec::new();
    for _ in 0..steps {
        events.extend(serve.poll());
        if serve_terminal(&events) {
            break;
        }
        std::thread::yield_now();
    }
    events
}

#[test]
fn pairing_uri_roundtrips() -> Result<(), HandoffError> {
    let payload = PairingPayload {
        version: 1,
        game_id: "sample.game".to_string(),
        package_id: "org.example.sample".to_string(),
        addresses: vec!["192.0.2.10".to_string(), "127.0.0.1".to_string()],
        port: 9,
        key: [0xab; 32],
        expiry_unix: 1_700_000_000,
        manifest_path: "/manifest".to_string(),
    };
    let uri = payload.to_uri()?;
    let parsed = PairingPayload::parse(&uri)?;
    assert_eq!(parsed, payload);
    assert_eq!(parsed.short_code().len(), 8);
    assert!(PairingPayload::parse(&format!("{uri}&z=1")).is_err());
    assert!(PairingPayload::parse("regia-companion:1?v=1&v=1").is_err());
    assert!(
        PairingPayload::parse("regia-companion:1?v=1&g=a&p=b&a=127.0.0.1&port=1&k=00&e=1&m=/../x").is_err()
    );
    Ok(())
}

#[test]
fn pairing_parse_does_not_panic() {
    let nasty = [
        "",
        "regia-companion:1",
        "regia-companion:1?",
        "regia-companion:1?v=1&g=a&p=b&a=&port=1&k=&e=1&m=",
        "%",
        "%zz",
        "regia-companion:1?v=2&g=a&p=b&a=127.0.0.1&port=1&k=ab&e=1&m=/manifest",
        "http://127.0.0.1/manifest",
    ];
    for item in nasty {
        let _ = PairingPayload::parse(item);
    }
    let mut bytes = [0u8; 48];
    for seed in 0u16..256 {
        for (i, slot) in bytes.iter_mut().enumerate() {
            let mixed = (i ^ usize::from(seed)) & 0xff;
            *slot = u8::try_from(mixed).unwrap_or(0);
        }
        let text = String::from_utf8_lossy(&bytes);
        let _ = PairingPayload::parse(&text);
    }
}

#[test]
fn manifest_json_roundtrips() -> Result<(), HandoffError> {
    let manifest = manifest_for("bundle.bin", 12, 4, &sha256_bytes(b"abcdefghijkl"));
    let text = manifest.to_json()?;
    let parsed = BundleManifest::from_json(&text)?;
    assert_eq!(parsed, manifest);
    assert!(BundleManifest::from_json(r#"{"schema":"nope"}"#).is_err());
    let mut bad = manifest.clone();
    bad.name = "..".to_string();
    assert!(bad.validate().is_err());
    Ok(())
}

#[test]
fn seal_open_and_wrong_nonce() -> Result<(), HandoffError> {
    let key = [9u8; 32];
    let sealed = crypto::seal(&key, 3, b"hello")?;
    let mut buf = sealed.clone();
    let plain = crypto::open(&key, 3, &mut buf)?;
    assert_eq!(plain, b"hello");
    let mut wrong = sealed;
    assert!(crypto::open(&key, 4, &mut wrong).is_err());
    Ok(())
}

#[test]
fn qr_finder_is_dark_and_quiet_zone_is_white() -> Result<(), HandoffError> {
    let modules = QrModules::encode("regia-handoff")?;
    assert!(modules.is_dark(0, 0));
    assert!(modules.to_rgba(0, 0).is_err());
    let image = modules.to_rgba(2, 1)?;
    assert_eq!(&image.rgba[..4], &[255, 255, 255, 255]);
    let side = u32::try_from(modules.size).unwrap_or(0);
    assert!(image.width > side);
    Ok(())
}

#[test]
fn txt_record_match_requires_both_fields() {
    assert!(txt_matches(
        Some("sample.game"),
        Some("/manifest"),
        "sample.game",
        "/manifest"
    ));
    assert!(!txt_matches(None, Some("/manifest"), "sample.game", "/manifest"));
    assert!(!txt_matches(
        Some("sample.game"),
        Some("/other"),
        "sample.game",
        "/manifest"
    ));
}

#[test]
fn round_trip_small_bundle() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    let size = 20u64;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", size, 8, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    assert_ne!(serve.port(), 0);
    let qr = serve.qr_modules()?;
    assert!(qr.is_dark(0, 0));
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_FAST, true);
    assert!(verified(&recv_ev), "receiver did not verify");
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(serve.chunk_requests(), 3);
    let got = std::fs::read(inbox.join("bundle.bin"))?;
    assert_eq!(got.len(), 20);
    for (i, byte) in got.iter().enumerate() {
        assert_eq!(*byte, synth_byte(u64::try_from(i).unwrap_or(0)));
    }
    Ok(())
}

#[test]
fn round_trip_64_mib() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    let size = 64 * 1024 * 1024;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", size, DEFAULT_CHUNK_SIZE, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_BIG, true);
    assert!(verified(&recv_ev), "64 MiB receiver did not verify");
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(file_sha256(&inbox.join("bundle.bin"))?, sha);
    assert_eq!(serve.chunk_requests(), 64);
    Ok(())
}

#[test]
fn resume_does_not_rerequest_committed_chunks() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    let size = 4 * 64 * 1024;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", size, 64 * 1024, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    let payload = on_loopback(serve.payload());
    let inbox = scratch.inbox()?;
    let first = BundleReceiver::start_request(
        payload.clone(),
        ReceiveRequest {
            dest_dir: inbox.clone(),
            stop_after_new_chunks: Some(2),
        },
    )?;
    let (_, recv_ev) = drive(&serve, &first, STEPS_FAST, false);
    assert!(failed(&recv_ev, "paused"), "receiver did not pause");
    assert_eq!(serve.chunk_requests(), 2);
    drop(first);
    let second = BundleReceiver::start(payload, &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &second, STEPS_FAST, true);
    assert!(verified(&recv_ev), "resume did not verify");
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(serve.chunk_requests(), 4);
    assert_eq!(file_sha256(&inbox.join("bundle.bin"))?, sha);
    Ok(())
}

#[test]
fn bad_bitmap_restarts_the_partial() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    write_synth(&src, 8)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", 8, 8, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    let inbox = scratch.inbox()?;
    std::fs::write(inbox.join("bundle.bin.regia-bits"), b"nope")?;
    std::fs::write(inbox.join("bundle.bin.regia-part"), b"junkjunk")?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (_, recv_ev) = drive(&serve, &recv, STEPS_FAST, true);
    assert!(verified(&recv_ev), "restart did not verify");
    assert_eq!(std::fs::read(inbox.join("bundle.bin"))?, std::fs::read(&src)?);
    Ok(())
}

#[test]
fn wrong_key_is_refused_without_reading_the_bundle() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let manifest = manifest_for("bundle.bin", 4, 4, &sha256_bytes(&[1, 2, 3, 4]));
    let missing = scratch.path.join("missing.bin");
    let serve = BundleServer::start(offer(&missing, manifest, Duration::from_secs(600)))?;
    let mut bad = on_loopback(serve.payload());
    bad.key[0] ^= 0xff;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(bad, &inbox)?;
    let (_, recv_ev) = drive(&serve, &recv, STEPS_FAST, false);
    assert!(failed(&recv_ev, "refused"));
    drop(recv);
    let good = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (_, recv_ev) = drive(&serve, &good, STEPS_FAST, false);
    assert!(failed(&recv_ev, "io"));
    assert!(!missing.exists());
    Ok(())
}

#[test]
fn tampered_chunk_is_refused() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    write_synth(&src, 16)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", 16, 16, &sha);
    let expiry = SystemTime::now()
        .checked_add(Duration::from_secs(600))
        .ok_or_else(|| HandoffError::Protocol("expiry".to_string()))?;
    let serve = crate::server::start_with(offer(&src, manifest, Duration::from_secs(600)), expiry, true)?;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (_, recv_ev) = drive(&serve, &recv, STEPS_FAST, false);
    assert!(failed(&recv_ev, "tampered"));
    assert!(!inbox.join("bundle.bin").exists());
    Ok(())
}

#[test]
fn hash_mismatch_leaves_the_partial() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    write_synth(&src, 16)?;
    let manifest = manifest_for("bundle.bin", 16, 16, &sha256_bytes(b"not-the-file"));
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (_, recv_ev) = drive(&serve, &recv, STEPS_FAST, false);
    assert!(failed(&recv_ev, "hash_mismatch"));
    assert!(inbox.join("bundle.bin.regia-part").is_file());
    assert!(!inbox.join("bundle.bin").exists());
    Ok(())
}

#[test]
fn expired_key_is_refused() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let manifest = manifest_for("bundle.bin", 4, 4, &sha256_bytes(&[1, 2, 3, 4]));
    let serve = BundleServer::start_expiring(
        offer(
            &scratch.path.join("missing.bin"),
            manifest,
            Duration::from_secs(600),
        ),
        SystemTime::UNIX_EPOCH,
    )?;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_FAST, true);
    assert!(failed(&recv_ev, "expired"));
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::TimedOut)));
    Ok(())
}

#[test]
fn idle_zero_times_out() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let manifest = manifest_for("bundle.bin", 1, 1, &sha256_bytes(&[9]));
    let serve = BundleServer::start(offer(&scratch.path.join("missing.bin"), manifest, Duration::ZERO))?;
    let events = poll_serve(&serve, STEPS_FAST);
    assert!(events.iter().any(|ev| matches!(ev, ServeEvent::TimedOut)));
    Ok(())
}

#[test]
fn cancel_stops_the_server() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let manifest = manifest_for("bundle.bin", 1, 1, &sha256_bytes(&[9]));
    let serve = BundleServer::start(offer(
        &scratch.path.join("missing.bin"),
        manifest,
        Duration::from_secs(600),
    ))?;
    serve.cancel();
    let events = poll_serve(&serve, STEPS_FAST);
    assert!(events.iter().any(|ev| matches!(ev, ServeEvent::Cancelled)));
    Ok(())
}

#[test]
fn empty_bundle_completes_after_the_manifest() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let manifest = manifest_for("bundle.bin", 0, 1024, &sha256_bytes(b""));
    let serve = BundleServer::start(offer(
        &scratch.path.join("missing.bin"),
        manifest,
        Duration::from_secs(600),
    ))?;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start(on_loopback(serve.payload()), &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_FAST, true);
    assert!(verified(&recv_ev));
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(serve.chunk_requests(), 0);
    assert_eq!(std::fs::read(inbox.join("bundle.bin"))?.len(), 0);
    Ok(())
}

#[test]
fn a_working_address_is_tried_first() {
    let addrs = vec![
        "10.0.0.1".to_owned(),
        "192.168.1.2".to_owned(),
        "127.0.0.1".to_owned(),
    ];
    assert_eq!(
        prefer_address(&addrs, Some("192.168.1.2")),
        ["192.168.1.2", "10.0.0.1", "127.0.0.1"]
    );
    assert_eq!(
        prefer_address(&addrs, None),
        ["10.0.0.1", "192.168.1.2", "127.0.0.1"]
    );
    assert_eq!(
        prefer_address(&addrs, Some("9.9.9.9")),
        ["10.0.0.1", "192.168.1.2", "127.0.0.1"]
    );
}

#[test]
#[ignore = "4 GiB soak: pauses the receiver twice and resumes; needs about 8 GiB free"]
fn soak_four_gib_two_pauses() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    let size = 4 * 1024 * 1024 * 1024;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bundle.bin", size, DEFAULT_CHUNK_SIZE, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(2 * 60 * 60)))?;
    let payload = on_loopback(serve.payload());
    let inbox = scratch.inbox()?;
    let pauses = [1000u32, 1000];
    for (phase, stop) in pauses.iter().enumerate() {
        let recv = BundleReceiver::start_request(
            payload.clone(),
            ReceiveRequest {
                dest_dir: inbox.clone(),
                stop_after_new_chunks: Some(*stop),
            },
        )?;
        let (_, recv_ev) = drive(&serve, &recv, STEPS_BIG, false);
        assert!(failed(&recv_ev, "paused"), "soak pause {phase} did not stop");
        drop(recv);
    }
    let recv = BundleReceiver::start(payload, &inbox)?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_BIG, true);
    assert!(verified(&recv_ev), "soak did not verify");
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(file_sha256(&inbox.join("bundle.bin"))?, sha);
    Ok(())
}

#[test]
fn regiabundle_roundtrip_and_refusals() -> Result<(), HandoffError> {
    use crate::container::{
        REGIABUNDLE_MAGIC, REGIABUNDLE_VERSION, import_regiabundle, inspect_regiabundle, write_regiabundle,
    };

    let scratch = Scratch::new()?;
    let payload_path = scratch.path.join("payload.bin");
    let body = b"regiabundle-payload-0123456789abcdef";
    std::fs::write(&payload_path, body)?;
    let sha = file_sha256(&payload_path)?;
    let manifest = manifest_for(
        "maps.tar",
        u64::try_from(body.len()).unwrap_or(0),
        DEFAULT_CHUNK_SIZE,
        &sha,
    );

    let container_path = scratch.path.join("maps.regiabundle");
    write_regiabundle(&manifest, &payload_path, &container_path)?;
    assert_eq!(inspect_regiabundle(&container_path)?, manifest);

    // Valid import copies the payload into the inbox and returns Verified metadata.
    let inbox = scratch.inbox()?;
    let (final_path, imported) = import_regiabundle(&container_path, "sample.game", &inbox)?;
    assert_eq!(final_path, inbox.join("maps.tar"));
    assert_eq!(imported, manifest);
    assert_eq!(std::fs::read(&final_path)?, body);

    // Mismatched game id is refused before touching the inbox.
    let inbox_mismatch = scratch.path.join("inbox-mismatch");
    std::fs::create_dir(&inbox_mismatch)?;
    let err = import_regiabundle(&container_path, "other.game", &inbox_mismatch)
        .expect_err("wrong game id must be refused");
    assert!(matches!(err, HandoffError::BadManifest(_)), "got {err:?}");
    assert_eq!(std::fs::read_dir(&inbox_mismatch)?.count(), 0);

    // Raw file without a manifest header is refused.
    let raw_file = scratch.path.join("raw.bin");
    std::fs::write(&raw_file, b"just raw payload bytes without header")?;
    let err = import_regiabundle(&raw_file, "sample.game", &inbox_mismatch)
        .expect_err("raw file without manifest must be refused");
    assert!(matches!(err, HandoffError::BadManifest(_)), "got {err:?}");
    assert_eq!(std::fs::read_dir(&inbox_mismatch)?.count(), 0);

    // Truncated header (< 16 bytes) is refused.
    let short_file = scratch.path.join("short.regiabundle");
    std::fs::write(&short_file, b"RGBNDL")?;
    let err = import_regiabundle(&short_file, "sample.game", &inbox_mismatch)
        .expect_err("short header must be refused");
    assert!(matches!(err, HandoffError::BadManifest(_)), "got {err:?}");

    // Unknown container version is refused.
    let mut bad_ver = std::fs::read(&container_path)?;
    bad_ver[8..12].copy_from_slice(&(REGIABUNDLE_VERSION + 1).to_le_bytes());
    let bad_ver_path = scratch.path.join("v2.regiabundle");
    std::fs::write(&bad_ver_path, &bad_ver)?;
    let err = import_regiabundle(&bad_ver_path, "sample.game", &inbox_mismatch)
        .expect_err("future version must be refused");
    assert!(matches!(err, HandoffError::BadManifest(_)), "got {err:?}");

    // Zero manifest length is refused.
    let mut zero_len = Vec::new();
    zero_len.extend_from_slice(REGIABUNDLE_MAGIC);
    zero_len.extend_from_slice(&REGIABUNDLE_VERSION.to_le_bytes());
    zero_len.extend_from_slice(&0u32.to_le_bytes());
    let zero_path = scratch.path.join("zero.regiabundle");
    std::fs::write(&zero_path, &zero_len)?;
    let err = import_regiabundle(&zero_path, "sample.game", &inbox_mismatch)
        .expect_err("zero manifest len must be refused");
    assert!(matches!(err, HandoffError::BadManifest(_)), "got {err:?}");

    // Tampered payload byte fails SHA-256 and leaves no temporary file in the inbox.
    let mut tampered = std::fs::read(&container_path)?;
    if let Some(last) = tampered.last_mut() {
        *last ^= 0xff;
    }
    let tampered_path = scratch.path.join("tampered.regiabundle");
    std::fs::write(&tampered_path, &tampered)?;
    let err = import_regiabundle(&tampered_path, "sample.game", &inbox_mismatch)
        .expect_err("tampered payload must fail sha256");
    assert!(matches!(err, HandoffError::HashMismatch), "got {err:?}");
    assert_eq!(std::fs::read_dir(&inbox_mismatch)?.count(), 0);

    // Trailing garbage byte past manifest.size is refused.
    let mut trailing = std::fs::read(&container_path)?;
    trailing.push(0x42);
    let trailing_path = scratch.path.join("trailing.regiabundle");
    std::fs::write(&trailing_path, &trailing)?;
    let err = import_regiabundle(&trailing_path, "sample.game", &inbox_mismatch)
        .expect_err("trailing bytes must be refused");
    assert!(matches!(err, HandoffError::HashMismatch), "got {err:?}");

    // Truncated payload is refused.
    let mut truncated = std::fs::read(&container_path)?;
    truncated.pop();
    let trunc_path = scratch.path.join("trunc.regiabundle");
    std::fs::write(&trunc_path, &truncated)?;
    let err = import_regiabundle(&trunc_path, "sample.game", &inbox_mismatch)
        .expect_err("truncated payload must be refused");
    assert!(matches!(err, HandoffError::HashMismatch), "got {err:?}");

    // Empty (0-byte) payload is accepted when its manifest matches.
    let empty_src = scratch.path.join("empty.bin");
    std::fs::write(&empty_src, b"")?;
    let empty_sha = file_sha256(&empty_src)?;
    let empty_manifest = manifest_for("empty.tar", 0, DEFAULT_CHUNK_SIZE, &empty_sha);
    let empty_container = scratch.path.join("empty.regiabundle");
    write_regiabundle(&empty_manifest, &empty_src, &empty_container)?;
    let (empty_out, _) = import_regiabundle(&empty_container, "sample.game", &inbox_mismatch)?;
    assert_eq!(std::fs::read(&empty_out)?, b"");

    Ok(())
}

/// The frozen version-1 container of the format corpus (`docs/formats/regiabundle.md`).
fn corpus_regiabundle() -> Result<Vec<u8>, HandoffError> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../regia_agent/tests/fixtures/format-corpus/regiabundle/v1.bin");
    Ok(std::fs::read(path)?)
}

#[test]
fn regiabundle_corpus_v1_imports_and_rewrites_the_same_bytes() -> Result<(), HandoffError> {
    use crate::container::{
        REGIABUNDLE_VERSION, import_regiabundle, inspect_regiabundle, regiabundle_migration_sources,
        regiabundle_schema_fingerprint, write_regiabundle,
    };

    // A version step adds a fixture and a migration; version 1 has neither before it.
    assert_eq!(REGIABUNDLE_VERSION, 1);
    assert!(regiabundle_migration_sources().is_empty());
    let shape = regiabundle_schema_fingerprint();
    for needle in [
        "magic:RGBNDL",
        "game_id:string",
        "macos:string",
        "min_game_version:string",
    ] {
        assert!(shape.contains(needle), "fingerprint lacks {needle}: {shape}");
    }

    let bytes = corpus_regiabundle()?;
    let scratch = Scratch::new()?;
    let source = scratch.path.join("v1.regiabundle");
    std::fs::write(&source, &bytes)?;
    let manifest = inspect_regiabundle(&source)?;
    assert_eq!(manifest.game_id, "sample.game");
    assert_eq!(manifest.packages.ios, "org.example.sample.ios");
    assert_eq!(manifest.kind_version, 3);

    let inbox = scratch.inbox()?;
    let (payload, imported) = import_regiabundle(&source, "sample.game", &inbox)?;
    assert_eq!(imported, manifest);
    assert_eq!(std::fs::read(&payload)?, b"regiabundle corpus payload\n");

    let rewritten = scratch.path.join("again.regiabundle");
    write_regiabundle(&manifest, &payload, &rewritten)?;
    assert_eq!(
        std::fs::read(&rewritten)?,
        bytes,
        "the writer reproduces version 1"
    );
    Ok(())
}

/// Every truncation, every single-byte change and hostile length words: the reader returns, and
/// what it accepts matches its own manifest. Nothing but the accepted payload stays in the inbox.
#[test]
fn regiabundle_reader_never_panics() -> Result<(), HandoffError> {
    use crate::container::{import_regiabundle, inspect_regiabundle};

    let bytes = corpus_regiabundle()?;
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let source = scratch.path.join("mutant.regiabundle");
    let check = |mutant: &[u8], what: &str| -> Result<bool, HandoffError> {
        std::fs::write(&source, mutant)?;
        let inspected = inspect_regiabundle(&source);
        let accepted = match import_regiabundle(&source, "sample.game", &inbox) {
            Ok((path, manifest)) => {
                assert_eq!(inspected.ok().as_ref(), Some(&manifest), "{what}");
                assert_eq!(path, inbox.join(&manifest.name), "{what}");
                assert_eq!(
                    file_sha256(&path)?,
                    manifest.sha256.to_ascii_lowercase(),
                    "{what}"
                );
                std::fs::remove_file(&path)?;
                true
            }
            Err(_) => false,
        };
        assert_eq!(std::fs::read_dir(&inbox)?.count(), 0, "{what}: file left behind");
        Ok(accepted)
    };

    assert!(check(&bytes, "unchanged")?);
    for cut in 0..bytes.len() {
        assert!(
            !check(&bytes[..cut], &format!("cut at {cut}"))?,
            "cut at {cut} accepted"
        );
    }
    let manifest_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let payload_at = 16 + usize::try_from(manifest_len).unwrap_or(usize::MAX);
    for at in 0..bytes.len() {
        for mask in [0x01u8, 0x20, 0x80] {
            let mut mutant = bytes.clone();
            mutant[at] ^= mask;
            let accepted = check(&mutant, &format!("byte {at} ^ {mask:#04x}"))?;
            // A letter of a display string may change unnoticed; the header and payload may not.
            assert!(
                !accepted || (16..payload_at).contains(&at),
                "byte {at} ^ {mask:#04x} accepted"
            );
        }
    }
    for len in [0, 1, manifest_len - 1, manifest_len + 1, 65_536, 65_537, u32::MAX] {
        let mut mutant = bytes.clone();
        mutant[12..16].copy_from_slice(&len.to_le_bytes());
        assert!(!check(&mutant, &format!("manifest length {len}"))?);
    }
    Ok(())
}

#[test]
fn inbound_open_url_pipeline_verifies_and_refuses() -> Result<(), HandoffError> {
    use crate::container::write_regiabundle;
    use crate::platform::{
        drain_staging_inbox, handle_inbound_pairing_uri, install_open_url_handler, poll_inbound_events,
        poll_inbound_pairing_uris,
    };

    let scratch = Scratch::new()?;
    let staging = scratch.path.join("Documents").join("Inbox");
    std::fs::create_dir_all(&staging)?;
    let inbox = scratch.inbox()?;

    let payload = scratch.path.join("p.bin");
    std::fs::write(&payload, b"hello ios share sheet")?;
    let sha = file_sha256(&payload)?;
    let good_manifest = manifest_for("good.bin", 21, DEFAULT_CHUNK_SIZE, &sha);
    let good_file = staging.join("a-good.regiabundle");
    write_regiabundle(&good_manifest, &payload, &good_file)?;

    let mut wrong_manifest = good_manifest.clone();
    wrong_manifest.game_id = "other.game".to_string();
    let wrong_file = staging.join("b-wrong.regiabundle");
    write_regiabundle(&wrong_manifest, &payload, &wrong_file)?;

    // Also place a non-regiabundle file that must be ignored by staging drain.
    let ignored = staging.join("notes.txt");
    std::fs::write(&ignored, b"ignore me")?;

    let _ = poll_inbound_events();
    install_open_url_handler("sample.game".to_string(), inbox.clone(), None)?;
    let events = drain_staging_inbox(&staging);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        ReceiveEvent::Verified { path, manifest }
            if path == &inbox.join("good.bin") && manifest.game_id == "sample.game"
    ));
    assert!(matches!(
        &events[1],
        ReceiveEvent::Failed { reason } if reason == "bad_manifest"
    ));
    assert!(!good_file.exists(), "processed staging file removed");
    assert!(!wrong_file.exists(), "refused staging file removed");
    assert!(ignored.exists(), "non-regiabundle file untouched");

    let drained = poll_inbound_events();
    assert_eq!(drained.len(), 2);
    assert!(poll_inbound_events().is_empty());

    // Pairing URI open-URL roundtrip.
    let uri = "regia-companion:1?v=1&g=sample.game&p=org.example.sample&a=127.0.0.1&port=9999&k=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef&e=4102444800&m=%2Fmanifest";
    let _ = poll_inbound_pairing_uris();
    let parsed = handle_inbound_pairing_uri(uri)?;
    assert_eq!(parsed.game_id, "sample.game");
    assert_eq!(poll_inbound_pairing_uris().len(), 1);
    Ok(())
}

#[test]
fn ios_platform_helpers_and_dns_txt_parse() {
    use crate::platform::{
        CameraPermission, evaluate_scanner_availability, ios_inbox_dir, parse_dns_txt_record,
    };

    assert_eq!(
        ios_inbox_dir(Path::new("/var/mobile/Container/Documents")),
        PathBuf::from("/var/mobile/Container/Documents/inbox")
    );

    // Simulator / no camera -> typed-code fallback.
    let sim = evaluate_scanner_availability(false, CameraPermission::Unavailable);
    assert!(!sim.supported && !sim.available && sim.should_use_typed_fallback());
    assert_eq!(sim.fallback_reason.as_deref(), Some("no_camera_hardware"));

    // Real iPhone with permission denied -> typed-code fallback.
    let denied = evaluate_scanner_availability(true, CameraPermission::Denied);
    assert!(denied.supported && !denied.available && denied.should_use_typed_fallback());
    assert_eq!(
        denied.fallback_reason.as_deref(),
        Some("camera_permission_denied")
    );

    // Real iPhone authorized or promptable -> scanner available.
    let auth = evaluate_scanner_availability(true, CameraPermission::Authorized);
    assert!(auth.supported && auth.available && !auth.should_use_typed_fallback());
    assert!(auth.fallback_reason.is_none());
    let prompt = evaluate_scanner_availability(true, CameraPermission::NotDetermined);
    assert!(prompt.supported && prompt.available && !prompt.should_use_typed_fallback());

    // RFC 6763 DNS-SD TXT parsing.
    let mut raw = Vec::new();
    for entry in ["game=sample.game", "path=/manifest", "exp=4102444800", "novalue"] {
        raw.push(u8::try_from(entry.len()).unwrap_or(0));
        raw.extend_from_slice(entry.as_bytes());
    }
    let map = parse_dns_txt_record(&raw);
    assert_eq!(map.get("game").map(String::as_str), Some("sample.game"));
    assert_eq!(map.get("path").map(String::as_str), Some("/manifest"));
    assert_eq!(map.get("exp").map(String::as_str), Some("4102444800"));
    assert!(!map.contains_key("novalue"));
}

#[test]
fn background_pauses_between_chunks_and_foreground_resumes() -> Result<(), HandoffError> {
    use std::sync::Arc;

    use crate::platform::BackgroundCoordinator;

    let scratch = Scratch::new()?;
    let src = scratch.path.join("bg.bin");
    let size = 8 * 1024;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bg.bin", size, 4096, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(60)))?;
    let payload = on_loopback(serve.payload());
    let inbox = scratch.inbox()?;

    let bg = Arc::new(BackgroundCoordinator::new());
    bg.notify_background();
    assert!(bg.is_background());

    let recv = BundleReceiver::start_request_with_coordinator(
        payload,
        ReceiveRequest {
            dest_dir: inbox.clone(),
            stop_after_new_chunks: None,
        },
        Arc::clone(&bg),
    )?;

    // Wait deterministically for the receiver to hit the background pause gate.
    for _ in 0..STEPS_BIG {
        let _ = serve.poll();
        let _ = recv.poll();
        if bg.paused_count() >= 1 {
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        bg.paused_count() >= 1,
        "receiver did not pause while backgrounded"
    );
    assert!(
        !inbox.join("bg.bin").exists(),
        "file must not complete while paused"
    );

    // Foregrounding resumes the transfer and verifies the full file.
    bg.notify_foreground();
    assert!(!bg.is_background());
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_BIG, true);
    assert!(
        verified(&recv_ev),
        "foreground resume did not verify: {recv_ev:?}"
    );
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(file_sha256(&inbox.join("bg.bin"))?, sha);
    Ok(())
}

#[test]
fn cancel_unblocks_background_paused_receiver() -> Result<(), HandoffError> {
    use std::sync::Arc;

    use crate::platform::BackgroundCoordinator;

    let scratch = Scratch::new()?;
    let src = scratch.path.join("bg-cancel.bin");
    write_synth(&src, 8 * 1024)?;
    let sha = file_sha256(&src)?;
    let manifest = manifest_for("bg-cancel.bin", 8 * 1024, 4096, &sha);
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(60)))?;
    let payload = on_loopback(serve.payload());
    let inbox = scratch.inbox()?;

    let bg = Arc::new(BackgroundCoordinator::new());
    bg.notify_background();
    let recv = BundleReceiver::start_request_with_coordinator(
        payload,
        ReceiveRequest {
            dest_dir: inbox,
            stop_after_new_chunks: None,
        },
        Arc::clone(&bg),
    )?;
    for _ in 0..STEPS_BIG {
        let _ = serve.poll();
        if bg.paused_count() >= 1 {
            break;
        }
        std::thread::yield_now();
    }
    assert!(bg.paused_count() >= 1);
    recv.cancel();
    let (_, recv_ev) = drive(&serve, &recv, STEPS_BIG, false);
    assert!(
        failed(&recv_ev, "cancelled"),
        "cancel did not unblock paused receiver: {recv_ev:?}"
    );
    Ok(())
}

#[test]
fn import_refuses_missing_manifest() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    for missing in [None, Some(""), Some("   \n\t ")] {
        let err = crate::import_bundle_stream(
            std::io::Cursor::new(b"payload"),
            &crate::ImportRequest {
                expected_game_id: "sample.game",
                manifest_json: missing,
                dest_dir: &inbox,
            },
        )
        .expect_err("missing manifest must be refused");
        assert!(
            matches!(err, HandoffError::BadManifest(ref why) if why == "manifest_missing"),
            "unexpected error: {err:?}"
        );
    }
    assert!(crate::platform::list_inbox(&inbox).is_empty());
    Ok(())
}

#[test]
fn import_refuses_mismatched_game_id() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let data = b"hello companion";
    let manifest = manifest_for("pack.bin", data.len() as u64, 1024, &sha256_bytes(data));
    let json = manifest.to_json()?;
    let err = crate::import_bundle_stream(
        std::io::Cursor::new(data),
        &crate::ImportRequest {
            expected_game_id: "other.game",
            manifest_json: Some(&json),
            dest_dir: &inbox,
        },
    )
    .expect_err("mismatched game_id must be refused");
    assert!(
        matches!(err, HandoffError::BadManifest(ref why) if why == "game_id_mismatch"),
        "unexpected error: {err:?}"
    );
    assert!(!inbox.join("pack.bin").exists());
    Ok(())
}

#[test]
fn import_refuses_malformed_manifest_and_path_traversal() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let data = b"abc";
    let sha = sha256_bytes(data);
    let traversal = format!(
        r#"{{"schema":"regia-bundle/1","game_id":"sample.game","game_display_name":"Sample","packages":{{"android":"","ios":"","windows":"","linux":"","macos":""}},"name":"../escape.bin","size":3,"sha256":"{sha}","chunk_size":1024,"kind":"save","kind_version":1,"rules_id":"r","min_game_version":"1"}}"#
    );
    for bad in ["{not-json", r#"{"schema":"wrong"}"#, &traversal] {
        let err = crate::import_bundle_stream(
            std::io::Cursor::new(data),
            &crate::ImportRequest {
                expected_game_id: "sample.game",
                manifest_json: Some(bad),
                dest_dir: &inbox,
            },
        )
        .expect_err("invalid manifest must be refused");
        assert!(matches!(err, HandoffError::BadManifest(_)), "{err:?}");
    }
    Ok(())
}

#[test]
fn import_refuses_hash_mismatch_truncated_and_oversized_streams() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let expected_bytes = b"0123456789abcdef";
    let manifest = manifest_for(
        "bundle.bin",
        expected_bytes.len() as u64,
        1024,
        &sha256_bytes(expected_bytes),
    );
    let json = manifest.to_json()?;

    let cases: &[&[u8]] = &[
        b"0123456789abcdeX",  // wrong content, same length
        b"0123456789",        // truncated
        b"0123456789abcdef!", // trailing extra byte
    ];
    for stream in cases {
        let err = crate::import_bundle_stream(
            std::io::Cursor::new(*stream),
            &crate::ImportRequest {
                expected_game_id: "sample.game",
                manifest_json: Some(&json),
                dest_dir: &inbox,
            },
        )
        .expect_err("corrupted or wrong-length stream must fail");
        assert!(matches!(err, HandoffError::HashMismatch), "{err:?}");
        assert!(!inbox.join("bundle.bin").exists());
        assert!(!inbox.join("bundle.bin.regia-part").exists());
    }
    Ok(())
}

#[test]
fn import_stream_verifies_and_renames_into_inbox() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let payload: Vec<u8> = (0u64..128 * 1024).map(synth_byte).collect();
    let sha = sha256_bytes(&payload);
    let manifest = manifest_for("imported.bin", payload.len() as u64, DEFAULT_CHUNK_SIZE, &sha);
    let json = manifest.to_json()?;

    let event = crate::import_bundle_stream(
        std::io::Cursor::new(payload.clone()),
        &crate::ImportRequest {
            expected_game_id: "sample.game",
            manifest_json: Some(&json),
            dest_dir: &inbox,
        },
    )?;
    match event {
        ReceiveEvent::Verified {
            path,
            manifest: verified_manifest,
        } => {
            assert_eq!(path, inbox.join("imported.bin"));
            assert_eq!(*verified_manifest, manifest);
        }
        other => panic!("expected Verified, got {other:?}"),
    }
    assert_eq!(std::fs::read(inbox.join("imported.bin"))?, payload);
    assert!(!inbox.join("imported.bin.regia-part").exists());

    let async_inbox = scratch.path.join("async_inbox");
    let handle = crate::import_bundle_async(
        std::io::Cursor::new(payload.clone()),
        "sample.game",
        Some(&json),
        async_inbox.clone(),
    )?;
    let mut events = Vec::new();
    for _ in 0..STEPS_FAST {
        events.extend(handle.poll());
        if recv_terminal(&events) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(verified(&events), "async import did not verify: {events:?}");
    assert_eq!(std::fs::read(async_inbox.join("imported.bin"))?, payload);
    Ok(())
}

#[test]
fn embeddable_receiver_import_intent_refuses_before_opening_uri() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let mut recv = crate::EmbeddableReceiver::new("sample.game", inbox.clone());
    let data = b"bundle-bytes";
    let wrong_game_manifest = BundleManifest {
        game_id: "other.game".to_string(),
        ..manifest_for("pack.bin", data.len() as u64, 1024, &sha256_bytes(data))
    }
    .to_json()?;
    let valid_manifest = manifest_for("pack.bin", data.len() as u64, 1024, &sha256_bytes(data)).to_json()?;

    let cases = [
        (
            crate::PendingImport {
                uri: "content://provider/pack.bin".to_string(),
                manifest_json: None,
            },
            "manifest_missing",
        ),
        (
            crate::PendingImport {
                uri: "content://provider/pack.bin".to_string(),
                manifest_json: Some(wrong_game_manifest),
            },
            "game_id_mismatch",
        ),
        (
            crate::PendingImport {
                uri: String::new(),
                manifest_json: Some(valid_manifest),
            },
            "uri_missing",
        ),
    ];

    for (pending, expected_reason) in cases {
        let mut opened = false;
        recv.handle_import_intent(pending, |_| {
            opened = true;
            Ok(std::io::Cursor::new(Vec::<u8>::new()))
        });
        assert!(
            !opened,
            "content URI must not be opened for refused intent ({expected_reason})"
        );
        let events = recv.poll();
        assert!(
            failed(&events, expected_reason),
            "expected `{expected_reason}`, got {events:?}"
        );
    }
    assert!(recv.inbox_entries().is_empty());
    Ok(())
}

#[test]
fn embeddable_receiver_import_and_scanned_uri_verify_into_inbox() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    let mut recv = crate::EmbeddableReceiver::new("sample.game", inbox.clone());

    // 1) IMPORT_BUNDLE intent flow
    let data = b"verified-via-intent".to_vec();
    let manifest = manifest_for("from-intent.bin", data.len() as u64, 1024, &sha256_bytes(&data));
    let json = manifest.to_json()?;
    recv.handle_import_intent(
        crate::PendingImport {
            uri: "content://org.regiaengine.companion.fileprovider/bundles/from-intent.bin".to_string(),
            manifest_json: Some(json),
        },
        |_| Ok(std::io::Cursor::new(data.clone())),
    );
    let mut events = Vec::new();
    for _ in 0..STEPS_FAST {
        events.extend(recv.poll());
        if recv_terminal(&events) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(verified(&events), "intent import did not verify: {events:?}");
    assert_eq!(recv.inbox_entries().len(), 1);
    assert_eq!(recv.inbox_entries()[0].name, "from-intent.bin");

    // 2) Scanned QR URI for wrong game_id is refused
    let wrong_uri = PairingPayload {
        version: 1,
        game_id: "other.game".to_string(),
        package_id: "org.example.other".to_string(),
        addresses: vec!["127.0.0.1".to_string()],
        port: 9,
        key: [0x11; 32],
        expiry_unix: 4_102_444_800,
        manifest_path: "/manifest".to_string(),
    }
    .to_uri()?;
    recv.handle_scanned_uri(&wrong_uri);
    let events = recv.poll();
    assert!(failed(&events, "game_id_mismatch"), "{events:?}");

    // 3) Scanned QR URI for matching game pulls over LAN into inbox
    let src = scratch.path.join("lan.bin");
    write_synth(&src, 64)?;
    let sha = file_sha256(&src)?;
    let lan_manifest = manifest_for("from-lan.bin", 64, 32, &sha);
    let serve = BundleServer::start(offer(&src, lan_manifest, Duration::from_secs(600)))?;
    let lan_uri = on_loopback(serve.payload()).to_uri()?;
    recv.handle_scanned_uri(&lan_uri);
    let mut lan_events = Vec::new();
    for _ in 0..STEPS_FAST {
        let _ = serve.poll();
        lan_events.extend(recv.poll());
        if recv_terminal(&lan_events) {
            break;
        }
        std::thread::yield_now();
    }
    assert!(
        verified(&lan_events),
        "scanned URI did not verify: {lan_events:?}"
    );
    assert_eq!(recv.inbox_entries().len(), 2);
    Ok(())
}

#[test]
fn list_inbox_skips_partial_and_bitmap_files() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let inbox = scratch.inbox()?;
    std::fs::write(inbox.join("verified.bin"), b"12345")?;
    std::fs::write(inbox.join("in_flight.bin.regia-part"), b"123")?;
    std::fs::write(inbox.join("in_flight.bin.regia-bits"), b"bits")?;
    std::fs::write(inbox.join("in_flight.bin.regia-bits.tmp"), b"tmp")?;
    let entries = crate::platform::list_inbox(&inbox);
    assert_eq!(
        entries,
        vec![crate::InboxEntry {
            name: "verified.bin".to_string(),
            size: 5,
        }]
    );
    Ok(())
}

#[test]
fn mid_file_reconnect_resumes_without_rerequesting_committed_chunks() -> Result<(), HandoffError> {
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};

    let scratch = Scratch::new()?;
    let src = scratch.path.join("src.bin");
    let size = 3 * 16 * 1024;
    write_synth(&src, size)?;
    let sha = file_sha256(&src)?;
    let mut manifest = manifest_for("drop.bin", size, 16 * 1024, &sha);
    // The drop makes the receiver look on mDNS. Its own game id keeps it from finding the server
    // of another test, which has another key and refuses it.
    manifest.game_id = "drop.game".to_string();
    let serve = BundleServer::start(offer(&src, manifest, Duration::from_secs(600)))?;
    let upstream_port = serve.port();

    // Proxy forwards manifest + chunk 0, drops the next 2 connections (simulating a Wi-Fi drop),
    // then forwards the remaining chunks to the real server.
    let proxy = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
    proxy.set_nonblocking(true)?;
    let proxy_port = proxy.local_addr()?.port();
    let stop_proxy = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_clone = std::sync::Arc::clone(&stop_proxy);
    let proxy_thread = std::thread::spawn(move || {
        let mut req_no = 0u32;
        while !stop_clone.load(Ordering::Acquire) {
            match proxy.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    req_no += 1;
                    if req_no == 3 || req_no == 4 {
                        drop(client);
                        continue;
                    }
                    let Ok(mut upstream) =
                        TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, upstream_port)))
                    else {
                        break;
                    };
                    let mut req_buf = Vec::new();
                    let mut byte = [0u8; 1];
                    while client.read(&mut byte).ok() == Some(1) {
                        req_buf.push(byte[0]);
                        if req_buf.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let _ = upstream.write_all(&req_buf);
                    let _ = std::io::copy(&mut upstream, &mut client);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(_) => break,
            }
        }
    });

    let mut payload = on_loopback(serve.payload());
    payload.port = proxy_port;
    let inbox = scratch.inbox()?;
    let recv = BundleReceiver::start_resilient(payload, &inbox, Duration::from_secs(10))?;
    let (serve_ev, recv_ev) = drive(&serve, &recv, STEPS_BIG, true);
    stop_proxy.store(true, Ordering::Release);
    let _ = proxy_thread.join();

    assert!(verified(&recv_ev), "reconnect did not verify: {recv_ev:?}");
    assert!(serve_ev.iter().any(|ev| matches!(ev, ServeEvent::Completed)));
    assert_eq!(
        serve.chunk_requests(),
        3,
        "committed chunk 0 must not be re-requested after reconnect"
    );
    assert_eq!(file_sha256(&inbox.join("drop.bin"))?, sha);
    Ok(())
}

#[test]
fn share_sheet_validates_extension_and_reports_unavailable_on_desktop() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let plain = scratch.path.join("plain.bin");
    std::fs::write(&plain, b"hello")?;
    let err =
        crate::platform::present_bundle_share_sheet(&plain, |_| {}).expect_err("non-regiabundle rejected");
    assert!(matches!(err, HandoffError::BadManifest(_)));

    let missing = scratch.path.join("absent.regiabundle");
    let err =
        crate::platform::present_bundle_share_sheet(&missing, |_| {}).expect_err("missing file rejected");
    assert!(matches!(err, HandoffError::Io(_)));

    let container = scratch.path.join("pack.regiabundle");
    std::fs::write(&container, b"placeholder")?;
    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen_clone = std::sync::Arc::clone(&seen);
    crate::platform::present_bundle_share_sheet(&container, move |outcome| {
        *seen_clone.lock().expect("lock") = Some(outcome);
    })?;
    #[cfg(not(target_os = "ios"))]
    assert!(matches!(
        seen.lock().expect("lock").as_ref(),
        Some(crate::ShareSheetOutcome::Unavailable { .. })
    ));
    Ok(())
}

#[test]
fn send_android_bundle_validates_arguments_and_reports_unavailable_on_desktop() -> Result<(), HandoffError> {
    let scratch = Scratch::new()?;
    let file = scratch.path.join("pack.bin");
    std::fs::write(&file, b"data")?;
    assert!(matches!(
        crate::platform::send_android_bundle("", &file, "{}"),
        Err(HandoffError::BadManifest(_))
    ));
    assert!(matches!(
        crate::platform::send_android_bundle("org.example.game", &scratch.path.join("missing.bin"), "{}"),
        Err(HandoffError::Io(_))
    ));
    #[cfg(not(target_os = "android"))]
    {
        assert!(matches!(
            crate::platform::send_android_bundle("org.example.game", &file, "{}"),
            Err(HandoffError::Protocol(_))
        ));
        assert_eq!(
            crate::platform::poll_android_send().state,
            crate::OutboundSendStatus::Unavailable
        );
    }
    Ok(())
}
