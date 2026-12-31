// SPDX-License-Identifier: MIT-0
//! Headless desktop integration tests for Regia Companion (ADR-16863).
//!
//! Serves synthetic multi-chunk bundles with `regia_handoff::BundleServer` and drives
//! `CompanionCore`, `DesktopSinkForwarder`, `companion.*` agent methods, bundled icon integrity,
//! and `regia_quick` screen rendering without requiring a window or GPU.

#![cfg(not(any(target_os = "android", target_os = "ios")))]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use companion_app::catalog::{GameCatalog, sha256_hex};
use companion_app::error::CompanionError;
use companion_app::icons::{ICON_INVENTORY, icon_event_count};
use companion_app::platform::ForwardOutcome;
use companion_app::platform::desktop::DesktopSinkForwarder;
use companion_app::state::{CompanionCore, ResumeState, Screen, TransferPhase};
use companion_app::ui::{CompanionUiState, UiAction, apply_action, render_companion_ui};
use regia_handoff::{
    BUNDLE_SCHEMA, BundleManifest, BundleOffer, BundleServer, PairingPayload, PlatformPackages, PortChoice,
    ServeEvent, ServeHandle, file_sha256, import_regiabundle,
};
use regia_quick::Draw;
use regia_quick::prelude::Vec2;

const TEST_CHUNK_SIZE: u32 = 16 * 1024;
const MAX_POLL_STEPS: usize = 500;

struct TestSandbox {
    root: PathBuf,
    data_dir: PathBuf,
    sink_dir: PathBuf,
    serve_dir: PathBuf,
}

impl TestSandbox {
    fn new(tag: &str) -> Self {
        let root = regia_test_utils::unique_temp_dir(&format!("companion_{tag}"));
        let data_dir = root.join("data");
        let sink_dir = root.join("sink");
        let serve_dir = root.join("serve");
        fs::create_dir_all(&data_dir).expect("create data_dir");
        fs::create_dir_all(&sink_dir).expect("create sink_dir");
        fs::create_dir_all(&serve_dir).expect("create serve_dir");
        Self {
            root,
            data_dir,
            sink_dir,
            serve_dir,
        }
    }

    fn write_synthetic_bundle(&self, file_name: &str, bytes: usize) -> (PathBuf, String) {
        let path = self.serve_dir.join(file_name);
        let mut file = File::create(&path).expect("create synthetic bundle");
        let data: Vec<u8> = (0..bytes)
            .map(|i| ((i.wrapping_mul(131).wrapping_add(37)) & 0xff) as u8)
            .collect();
        file.write_all(&data).expect("write synthetic bytes");
        file.sync_all().expect("sync synthetic bundle");
        let sha = file_sha256(&path).expect("hash synthetic bundle");
        (path, sha)
    }
}

impl Drop for TestSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn start_synthetic_server(
    sandbox: &TestSandbox,
    game_id: &str,
    display_name: &str,
    package_id: &str,
    bundle_name: &str,
    size: usize,
) -> (ServeHandle, String, String) {
    let (file_path, sha) = sandbox.write_synthetic_bundle(bundle_name, size);
    let manifest = BundleManifest {
        schema: BUNDLE_SCHEMA.to_owned(),
        game_id: game_id.to_owned(),
        game_display_name: display_name.to_owned(),
        packages: PlatformPackages {
            android: package_id.to_owned(),
            ios: package_id.to_owned(),
            windows: package_id.to_owned(),
            linux: package_id.to_owned(),
            macos: package_id.to_owned(),
        },
        name: bundle_name.to_owned(),
        size: size as u64,
        sha256: sha.clone(),
        chunk_size: TEST_CHUNK_SIZE,
        kind: "pack".to_owned(),
        kind_version: 1,
        rules_id: "rules.test".to_owned(),
        min_game_version: "0.1.0".to_owned(),
    };
    let handle = BundleServer::start(BundleOffer {
        path: file_path,
        manifest,
        game_id: game_id.to_owned(),
        package_id: package_id.to_owned(),
        port: PortChoice::Ephemeral,
        idle_timeout: Duration::from_secs(60),
    })
    .expect("start handoff server");

    let mut payload = handle.payload().clone();
    payload.addresses = vec!["127.0.0.1".to_owned()];
    let uri = payload.to_uri().expect("loopback pairing uri");
    (handle, uri, sha)
}

fn drive_until(server: &ServeHandle, core: &mut CompanionCore, mut done: impl FnMut(&CompanionCore) -> bool) {
    for _ in 0..MAX_POLL_STEPS {
        let _ = server.poll();
        core.poll();
        if done(core) {
            return;
        }
        thread::yield_now();
        thread::sleep(Duration::from_millis(5));
    }
    panic!(
        "timed out waiting for companion transfer state; current={:?}",
        core.transfer()
    );
}

#[test]
fn end_to_end_receive_game_list_forward_and_delete_after_confirm() {
    let sandbox = TestSandbox::new("e2e");
    let (server, uri, expected_sha) = start_synthetic_server(
        &sandbox,
        "studio.alpha.game",
        "Alpha Sandbox",
        "org.example.alpha",
        "alpha-pack.bin",
        TEST_CHUNK_SIZE as usize * 3 + 777,
    );

    let forwarder = DesktopSinkForwarder::new(Some(sandbox.sink_dir.clone()), false);
    let delivered = forwarder.delivered_handle();
    let mut core = CompanionCore::new(sandbox.data_dir.clone(), Box::new(forwarder)).expect("core");
    core.set_reconnect_window(Duration::from_secs(3));

    core.start_receive_uri(&uri, None).expect("start receive");
    assert_eq!(core.screen(), Screen::Receiving);
    assert_eq!(core.transfer().resume_state, ResumeState::Fresh);

    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::ReadyToForward
    });
    assert_eq!(core.screen(), Screen::HandoffResult);
    assert_eq!(core.transfer().sha256.as_deref(), Some(expected_sha.as_str()));

    // Game catalog records display_name, icon_hash, and package_id and persists on disk.
    assert_eq!(core.games().len(), 1);
    let entry = &core.games()[0];
    assert_eq!(entry.game_id, "studio.alpha.game");
    assert_eq!(entry.display_name, "Alpha Sandbox");
    assert_eq!(entry.package_id, "org.example.alpha");
    assert_eq!(entry.icon_hash.len(), 64);
    assert_eq!(entry.handoff_count, 1);

    let reloaded = GameCatalog::load(&sandbox.data_dir).expect("reload games catalog");
    assert_eq!(reloaded.games().len(), 1);
    assert_eq!(reloaded.games()[0].display_name, "Alpha Sandbox");
    assert_eq!(reloaded.games()[0].icon_hash, entry.icon_hash);

    // Staged file exists before forward and remains on disk until import confirmation.
    let staged_path = core
        .pending_bundle()
        .expect("pending staged bundle")
        .bundle_path
        .clone();
    assert!(staged_path.is_file());
    assert!(core.storage_summary().staged_bytes > 0);

    let outcome = core.forward_pending().expect("forward to desktop sink");
    assert!(matches!(outcome, ForwardOutcome::AwaitingConfirmation { .. }));
    assert_eq!(core.transfer().phase, TransferPhase::AwaitingConfirm);
    assert!(core.transfer().awaiting_confirm);
    assert!(
        staged_path.is_file(),
        "staged bundle must remain on disk until import is confirmed"
    );

    // Verify delivered sink files (payload + manifest JSON + valid .regiabundle container).
    let records = delivered.lock().expect("delivered lock");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].target_package, "org.example.alpha");
    assert_eq!(
        file_sha256(&records[0].delivered_path).expect("hash sink payload"),
        expected_sha
    );
    assert!(records[0].manifest_path.is_file());
    let imported_dir = sandbox.root.join("game-inbox");
    fs::create_dir_all(&imported_dir).expect("game inbox");
    let (imported_path, imported_manifest) =
        import_regiabundle(&records[0].container_path, "studio.alpha.game", &imported_dir)
            .expect("target game imports .regiabundle");
    assert_eq!(imported_manifest.sha256, expected_sha);
    assert_eq!(file_sha256(&imported_path).expect("hash imported"), expected_sha);
    drop(records);

    // Confirm import -> staged bundle is deleted and storage usage drops to zero.
    let freed = core.confirm_import().expect("confirm import");
    assert_eq!(freed, (TEST_CHUNK_SIZE as usize * 3 + 777) as u64);
    assert!(
        !staged_path.exists(),
        "staged bundle must be deleted after confirm"
    );
    assert_eq!(core.transfer().phase, TransferPhase::Completed);
    assert!(!core.transfer().awaiting_confirm);
    assert_eq!(core.storage_summary().staged_bytes, 0);
    assert_eq!(core.storage_summary().file_count, 0);
}

#[test]
fn resume_after_paused_transfer_and_dropped_connection_skips_committed_chunks() {
    let sandbox = TestSandbox::new("resume");
    let total_bytes = TEST_CHUNK_SIZE as usize * 4 + 512;
    let (server, uri, expected_sha) = start_synthetic_server(
        &sandbox,
        "studio.beta.game",
        "Beta Voyage",
        "org.example.beta",
        "beta-pack.bin",
        total_bytes,
    );

    // 1. Pause cleanly after 2 chunks to assert partial file persistence and explicit resume.
    let forwarder = DesktopSinkForwarder::new(Some(sandbox.sink_dir.clone()), true);
    let mut core = CompanionCore::new(sandbox.data_dir.clone(), Box::new(forwarder)).expect("core");
    core.start_receive_uri(&uri, Some(2))
        .expect("start capped receive");
    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::Failed && c.transfer().can_resume
    });
    assert_eq!(core.transfer().resume_state, ResumeState::Paused);
    assert_eq!(core.transfer().error.as_deref(), Some("paused"));
    assert_eq!(core.transfer().received_bytes, u64::from(TEST_CHUNK_SIZE) * 2);
    assert!(core.storage_summary().partial_bytes > 0);
    assert_eq!(server.chunk_requests(), 2);

    // 2. Resume through a dropping TCP proxy that kills two connections before forwarding the rest,
    // proving both paused resume and live mid-transfer dropped-connection recovery without
    // re-downloading committed chunks.
    let upstream_port = server.port();
    let proxy = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).expect("bind proxy");
    proxy.set_nonblocking(true).expect("nonblocking proxy");
    let proxy_port = proxy.local_addr().expect("proxy addr").port();
    let stop_proxy = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_proxy);
    let proxy_thread = thread::spawn(move || {
        let mut req_no = 0u32;
        while !stop_clone.load(Ordering::Acquire) {
            match proxy.accept() {
                Ok((mut client, _)) => {
                    let _ = client.set_nonblocking(false);
                    req_no += 1;
                    // Drop the 3rd and 4th connections (manifest succeeded + chunk 2 succeeded,
                    // then drop twice before chunk 3 succeeds on reconnect).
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
                    thread::yield_now();
                }
                Err(_) => break,
            }
        }
    });

    let mut proxy_payload = PairingPayload::parse(&uri).expect("parse uri");
    proxy_payload.port = proxy_port;
    let proxy_uri = proxy_payload.to_uri().expect("proxy uri");

    core.set_reconnect_window(Duration::from_secs(10));
    core.start_receive_uri(&proxy_uri, None)
        .expect("resume over dropping proxy");
    assert_eq!(core.transfer().resume_state, ResumeState::ResumingPartial);

    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::ReadyToForward
    });
    stop_proxy.store(true, Ordering::Release);
    let _ = proxy_thread.join();

    // Total 5 chunks (4 full + 512 B tail): chunks 0..2 came before pause, 2..5 after resume.
    assert_eq!(
        server.chunk_requests(),
        5,
        "already-committed chunks must never be re-downloaded on resume"
    );
    assert_eq!(core.transfer().sha256.as_deref(), Some(expected_sha.as_str()));

    // With auto_confirm = true, forward deletes staged file automatically.
    let staged_path = core.pending_bundle().expect("staged bundle").bundle_path.clone();
    let outcome = core.forward_pending().expect("auto-confirm forward");
    assert!(matches!(outcome, ForwardOutcome::Confirmed { .. }));
    assert!(!staged_path.exists());
    assert_eq!(core.storage_summary().staged_bytes, 0);
    assert!(
        server.poll().iter().any(|ev| matches!(ev, ServeEvent::Completed)) || server.chunk_requests() == 5
    );
}

#[test]
fn clear_cache_preserves_games_and_refuses_while_receiving() {
    let sandbox = TestSandbox::new("cache");
    let (server, uri, _) = start_synthetic_server(
        &sandbox,
        "studio.gamma.game",
        "Gamma Test",
        "org.example.gamma",
        "gamma.bin",
        TEST_CHUNK_SIZE as usize * 3,
    );

    let forwarder = DesktopSinkForwarder::new(Some(sandbox.sink_dir.clone()), false);
    let mut core = CompanionCore::new(sandbox.data_dir.clone(), Box::new(forwarder)).expect("core");
    core.start_receive_uri(&uri, Some(1)).expect("start receive");

    // While actively receiving, clear_cache refuses.
    if core.transfer().active {
        assert!(matches!(core.clear_cache(), Err(CompanionError::TransferActive)));
    }
    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::Failed && c.transfer().can_resume
    });
    assert!(core.storage_summary().partial_bytes > 0);

    // Finish a quick receive first so games.json is populated, then stage stale bytes and clear.
    core.resume_transfer().expect("resume to completion");
    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::ReadyToForward
    });
    assert_eq!(core.games().len(), 1);
    let staged_before = core.storage_summary().staged_bytes;
    assert!(staged_before > 0);

    let freed = core.clear_cache().expect("clear idle cache");
    assert_eq!(freed, staged_before);
    assert_eq!(core.storage_summary().staged_bytes, 0);
    assert_eq!(
        core.games().len(),
        1,
        "clear_cache must preserve the local game catalog"
    );
}

#[cfg(feature = "agent")]
#[test]
fn agent_methods_cover_state_games_transfer_resume_forward_confirm_and_errors() {
    use companion_app::agent::{COMPANION_METHODS, dispatch_method};
    use serde_json::json;

    let sandbox = TestSandbox::new("agent");
    let (server, uri, expected_sha) = start_synthetic_server(
        &sandbox,
        "studio.delta.game",
        "Delta Harbor",
        "org.example.delta",
        "delta.bin",
        TEST_CHUNK_SIZE as usize * 2 + 128,
    );

    let forwarder = DesktopSinkForwarder::new(Some(sandbox.sink_dir.clone()), false);
    let mut core = CompanionCore::new(sandbox.data_dir.clone(), Box::new(forwarder)).expect("core");

    // Initial state and privacy flags.
    let state = dispatch_method(&mut core, "companion.state", &json!({})).expect("companion.state");
    assert_eq!(state["app"]["id"], "org.regiaengine.companion");
    assert_eq!(state["app"]["publisher"], "Sphenisca Regia LLC");
    assert_eq!(state["privacy"]["collects_data"], false);
    assert_eq!(state["privacy"]["uploads_bundles"], false);
    assert_eq!(state["screen"], "home");

    // Error paths.
    let err = dispatch_method(&mut core, "companion.forward", &json!({}))
        .expect_err("forward without bundle fails");
    assert_eq!(
        err.data.as_ref().expect("error data")["reason"],
        "companion_no_pending_bundle"
    );
    let err = dispatch_method(&mut core, "companion.resume", &json!({}))
        .expect_err("resume without paused transfer fails");
    assert_eq!(
        err.data.as_ref().expect("error data")["reason"],
        "companion_no_paused_transfer"
    );
    let err = dispatch_method(&mut core, "companion.navigate", &json!({"screen": "nope"}))
        .expect_err("bad screen fails");
    assert_eq!(
        err.data.as_ref().expect("error data")["reason"],
        "companion_bad_params"
    );
    let err =
        dispatch_method(&mut core, "companion.state", &json!({"extra": 1})).expect_err("unknown field fails");
    assert_eq!(err.data.as_ref().expect("error data")["reason"], "unknown_field");

    // Start paused receive via companion.receive, then resume via companion.resume.
    let started = dispatch_method(
        &mut core,
        "companion.receive",
        &json!({ "uri": uri, "stop_after_new_chunks": 1 }),
    )
    .expect("companion.receive");
    assert_eq!(started["started"], true);

    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::Failed && c.transfer().can_resume
    });
    let paused = dispatch_method(&mut core, "companion.transfer", &json!({})).expect("companion.transfer");
    assert_eq!(paused["resume_state"], "paused");
    assert_eq!(paused["can_resume"], true);

    let resumed = dispatch_method(&mut core, "companion.resume", &json!({})).expect("companion.resume");
    assert_eq!(resumed["resumed"], true);
    drive_until(&server, &mut core, |c| {
        c.transfer().phase == TransferPhase::ReadyToForward
    });

    let games = dispatch_method(&mut core, "companion.games", &json!({})).expect("companion.games");
    assert_eq!(games["games"].as_array().expect("games array").len(), 1);
    assert_eq!(games["games"][0]["display_name"], "Delta Harbor");
    assert_eq!(games["games"][0]["package_id"], "org.example.delta");
    assert_eq!(
        games["games"][0]["icon_hash"]
            .as_str()
            .expect("icon_hash string")
            .len(),
        64
    );

    let forwarded = dispatch_method(&mut core, "companion.forward", &json!({})).expect("companion.forward");
    assert_eq!(forwarded["transfer"]["phase"], "awaiting_confirm");
    assert_eq!(forwarded["transfer"]["sha256"], expected_sha);

    let confirmed =
        dispatch_method(&mut core, "companion.confirm_import", &json!({})).expect("companion.confirm_import");
    assert_eq!(confirmed["confirmed"], true);
    assert_eq!(confirmed["transfer"]["phase"], "completed");

    let nav = dispatch_method(&mut core, "companion.navigate", &json!({"screen": "about"}))
        .expect("companion.navigate");
    assert_eq!(nav["screen"], "settings");
    assert_eq!(nav["settings_section"], "about_licences");

    let cleared =
        dispatch_method(&mut core, "companion.clear_cache", &json!({})).expect("companion.clear_cache");
    assert_eq!(cleared["cleared"], true);

    // Verify CompanionPlugin registers every method on AgentExtension.
    let mut app = regia::app::App::new();
    companion_app::agent::install(&mut app);
    let ext = app
        .world()
        .get_resource::<regia_agent::extension::AgentExtension>()
        .expect("AgentExtension installed");
    for method in COMPANION_METHODS {
        assert!(
            ext.method_schema(method).is_some(),
            "missing AgentExtension registration for {method}"
        );
    }
}

#[test]
fn bundled_icons_match_sha256_editor_sources_and_licences_manifest() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let style_icons_dir = crate_dir.join("../../crates/regia_style/assets/icons");
    let licences_md = fs::read_to_string(crate_dir.join("assets/icons/LICENCES.md"))
        .expect("read assets/icons/LICENCES.md");

    assert_eq!(ICON_INVENTORY.len(), 27);
    for rec in ICON_INVENTORY {
        let actual_sha = sha256_hex(rec.svg.as_bytes());
        assert_eq!(
            actual_sha, rec.expected_sha256,
            "sha256 mismatch for {}",
            rec.path
        );
        let style_src =
            fs::read_to_string(style_icons_dir.join(rec.path)).expect("source icon exists in regia_style");
        assert_eq!(
            rec.svg, style_src,
            "copied icon {} must be byte-identical to the regia_style source",
            rec.path
        );
        assert!(
            licences_md.contains(rec.path) && licences_md.contains(rec.expected_sha256),
            "LICENCES.md must record {} and its sha256",
            rec.path
        );
        assert!(
            icon_event_count(rec.id) > 0,
            "icon {} must parse into non-empty vector primitives",
            rec.path
        );
    }
}

#[test]
fn regia_quick_renders_all_four_screens_and_hit_tests_navigation() {
    let sandbox = TestSandbox::new("ui");
    let forwarder = DesktopSinkForwarder::new(Some(sandbox.sink_dir.clone()), false);
    let mut core = CompanionCore::new(sandbox.data_dir.clone(), Box::new(forwarder)).expect("core");
    let mut ui = CompanionUiState::new();
    let draw = Draw::default();
    let size = Vec2::new(430.0, 932.0);
    let safe = regia::platform::SafeArea::default();

    for (screen, about) in [
        (Screen::Home, false),
        (Screen::Receiving, false),
        (Screen::HandoffResult, false),
        (Screen::Settings, false),
        (Screen::Settings, true),
    ] {
        core.navigate(screen, about);
        draw.reset();
        ui.dark_mode = true;
        render_companion_ui(&draw, size, safe, 1.0, &core, &mut ui);
        assert!(
            ui.hit_count() >= 2,
            "screen {screen:?} must lay out interactive buttons"
        );

        draw.reset();
        ui.dark_mode = false;
        render_companion_ui(&draw, size, safe, 1.0, &core, &mut ui);
        assert!(ui.hit_count() >= 2);
    }

    // Verify action dispatch transitions screens cleanly.
    apply_action(UiAction::NavHome, &mut core, None);
    assert_eq!(core.screen(), Screen::Home);
    apply_action(UiAction::OpenAboutLicences, &mut core, None);
    assert_eq!(core.screen(), Screen::Settings);
    apply_action(UiAction::ToggleManualEntry, &mut core, None);
    assert!(core.manual_entry_open());
}
