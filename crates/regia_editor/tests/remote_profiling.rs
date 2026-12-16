// SPDX-License-Identifier: MPL-2.0
//! PRF-06 part a tests: remote and separate-process sessions, LAN discovery, multi-instance tool
//! selection, Tracy hand-off, shared device claims, and ADR-10212 process-source plumbing
//! (Spec Addendum 2 `remote-profiling-connect.md`, ADR-14889).

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use regia_editor::editor_prefs::{EditorPreferences, PrefValue};
use regia_editor::remote_sessions::{
    BuildKind, CLAIM_LAPSE_MS, DISCOVERY_MIN_INTERVAL_MS, DiscoveryMessage, InstanceOrigin, InstanceReport,
    InstanceState, LOST_AFTER_MS, MAX_INSTANCES, ProfilingMode, REMOVE_AFTER_LOST_MS, RemoteSessions,
    SessionGroup, SessionState, ToolKind, allocate_tracy_port, build_launch_profiling_plan, codes,
    fan_out_console_command, is_lan_ip, merge_instance_logs,
};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    if !world.contains_resource::<AgentExtension>() {
        regia_editor::agent_ext::install(world);
    }
    let handler = {
        let ext = world.resource::<AgentExtension>();
        ext.method(method)
            .map(|(_, h)| h)
            .unwrap_or_else(|| panic!("method {method} is registered"))
    };
    handler(world, &params)
}

fn sample_report(
    instance_id: &str,
    session_id: &str,
    name: &str,
    user: &str,
    device: &str,
    address: &str,
    origin: InstanceOrigin,
) -> InstanceReport {
    InstanceReport {
        instance_id: instance_id.to_owned(),
        session_id: session_id.to_owned(),
        name: name.to_owned(),
        project_name: "demo-game".to_owned(),
        build_kind: BuildKind::Dev,
        platform: "linux".to_owned(),
        device_name: device.to_owned(),
        host_user: user.to_owned(),
        level: "assets/levels/main.level.ron".to_owned(),
        uptime_ms: 1_000,
        tracy: false,
        tracy_port: None,
        address: address.to_owned(),
        token: None,
        origin,
    }
}

#[test]
fn prf06_ac1_session_groups_three_instances_and_lost_then_removed() {
    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    let sid = "launch-1";
    sessions.register_local_session(sid, "Multiplayer Profile");

    let srv = sample_report(
        "inst-srv",
        sid,
        "Server",
        "alice",
        "workstation",
        "ws://127.0.0.1:4100",
        InstanceOrigin::Launched,
    );
    let c1 = sample_report(
        "inst-c1",
        sid,
        "Client 1",
        "alice",
        "workstation",
        "ws://127.0.0.1:4101",
        InstanceOrigin::Launched,
    );
    let c2 = sample_report(
        "inst-c2",
        sid,
        "Client 2",
        "alice",
        "workstation",
        "ws://127.0.0.1:4102",
        InstanceOrigin::Launched,
    );

    sessions.record_instance(srv.clone(), 100);
    sessions.record_instance(c1.clone(), 100);
    sessions.record_instance(c2, 100);

    let grouped = sessions.sessions_in_group(SessionGroup::ThisEditor);
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].session_id, sid);
    assert_eq!(grouped[0].instance_ids.len(), 3);
    assert_eq!(grouped[0].state, SessionState::Active);

    // Server and Client 1 keep answering; Client 2 stops at t=100.
    let t_lost = 100 + LOST_AFTER_MS;
    sessions.record_instance(srv.clone(), t_lost);
    sessions.record_instance(c1.clone(), t_lost);
    sessions.tick(t_lost);
    assert_eq!(
        sessions.instance("inst-c2").map(|i| i.state),
        Some(InstanceState::Lost)
    );
    assert_eq!(
        sessions.instance("inst-srv").map(|i| i.state),
        Some(InstanceState::Live)
    );

    // After 60 s lost, Client 2 is removed while the session remains active.
    let t_remove = t_lost + REMOVE_AFTER_LOST_MS;
    sessions.record_instance(srv, t_remove);
    sessions.record_instance(c1, t_remove);
    sessions.tick(t_remove);
    assert!(sessions.instance("inst-c2").is_none());
    assert_eq!(sessions.session(sid).map(|s| s.instance_ids.len()), Some(2));
    assert_eq!(sessions.session(sid).map(|s| s.state), Some(SessionState::Active));

    // When all instances stop answering, the session transitions to Ended.
    sessions.tick(t_remove + LOST_AFTER_MS);
    assert_eq!(sessions.session(sid).map(|s| s.state), Some(SessionState::Ended));
}

#[test]
fn prf06_ac2_lan_discovery_on_off_rate_limit_and_public_ip_guard() {
    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    assert!(
        !sessions.discovery_enabled(),
        "LAN discovery must be off by default"
    );

    let lan_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)), 4200);
    let public_peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 4200);
    assert!(is_lan_ip(lan_peer.ip()));
    assert!(!is_lan_ip(public_peer.ip()));

    let standalone = sample_report(
        "remote-1",
        "remote-1",
        "Standalone Game",
        "bob",
        "test-pc",
        "ws://192.168.1.50:4200",
        InstanceOrigin::Discovered,
    );
    let reply = DiscoveryMessage::reply(standalone.clone());

    // Discovery off: ping refused and incoming reply ignored.
    assert!(sessions.try_build_ping(1_000, "demo-game").is_none());
    assert!(!sessions.handle_discovery_message(reply.clone(), lan_peer.ip(), 1_000));
    assert!(sessions.instance("remote-1").is_none());

    // Discovery on: ping rate-limited to 2 s; LAN reply accepted; public IP rejected.
    sessions.set_discovery_enabled(true);
    let ping = sessions.try_build_ping(1_000, "demo-game");
    assert!(ping.is_some());
    assert!(
        sessions
            .try_build_ping(1_000 + DISCOVERY_MIN_INTERVAL_MS - 1, "demo-game")
            .is_none()
    );
    assert!(
        sessions
            .try_build_ping(1_000 + DISCOVERY_MIN_INTERVAL_MS, "demo-game")
            .is_some()
    );

    assert!(!sessions.handle_discovery_message(reply.clone(), public_peer.ip(), 1_500));
    assert!(sessions.instance("remote-1").is_none());

    assert!(sessions.handle_discovery_message(reply, lan_peer.ip(), 1_500));
    assert_eq!(sessions.sessions_in_group(SessionGroup::Standalone).len(), 1);
    assert_eq!(
        sessions.instance("remote-1").map(|i| i.state),
        Some(InstanceState::Live)
    );

    // Instance cap (64) is strictly enforced.
    for idx in 0..80 {
        let id = format!("cap-{idx}");
        let r = sample_report(
            &id,
            &id,
            &id,
            "bob",
            "test-pc",
            &format!("ws://192.168.1.50:{}", 5000 + idx),
            InstanceOrigin::Discovered,
        );
        sessions.record_instance(r, 2_000);
    }
    assert!(sessions.live_and_lost_count() <= MAX_INSTANCES);
}

#[test]
fn prf06_ac3_selection_drives_profiler_log_console_and_tool_pins() {
    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    sessions.register_local_session("s1", "Multi");
    let a = sample_report(
        "inst-a",
        "s1",
        "Server",
        "alice",
        "workstation",
        "ws://127.0.0.1:4100",
        InstanceOrigin::Launched,
    );
    let b = sample_report(
        "inst-b",
        "s1",
        "Client 1",
        "alice",
        "workstation",
        "ws://127.0.0.1:4101",
        InstanceOrigin::Launched,
    );
    let c = sample_report(
        "inst-c",
        "s1",
        "Client 2",
        "alice",
        "workstation",
        "ws://127.0.0.1:4102",
        InstanceOrigin::Launched,
    );
    sessions.record_instance(a, 100);
    sessions.record_instance(b, 100);
    sessions.record_instance(c, 100);

    sessions
        .select_instances(&["inst-a".to_owned(), "inst-b".to_owned()])
        .expect("select two");

    let picker: Vec<String> = sessions
        .profiler_picker_choices()
        .into_iter()
        .map(|i| i.report.instance_id.clone())
        .collect();
    assert_eq!(picker, vec!["inst-a", "inst-b"]);

    // Pinning Profiler preserves its choice when selection changes; Console follows selection.
    sessions.set_tool_pin(ToolKind::Profiler, true);
    sessions
        .select_instances(&["inst-c".to_owned()])
        .expect("select third");
    assert_eq!(
        sessions
            .effective_targets(ToolKind::Profiler)
            .into_iter()
            .map(|i| i.report.instance_id.as_str())
            .collect::<Vec<_>>(),
        vec!["inst-a", "inst-b"]
    );
    assert_eq!(
        sessions
            .effective_targets(ToolKind::Console)
            .into_iter()
            .map(|i| i.report.instance_id.as_str())
            .collect::<Vec<_>>(),
        vec!["inst-c"]
    );

    // Unpin and re-select both for log merge and console fan-out.
    sessions.set_tool_pin(ToolKind::Profiler, false);
    sessions
        .select_instances(&["inst-a".to_owned(), "inst-b".to_owned()])
        .expect("select both");

    let merged = merge_instance_logs(
        &[
            ("inst-a", "Server", 250, "INFO", "game", "tick 2"),
            ("inst-a", "Server", 100, "INFO", "game", "tick 1"),
            ("inst-b", "Client 1", 50, "WARN", "net", "joined"),
            ("inst-c", "Client 2", 10, "INFO", "net", "unselected"),
        ],
        &sessions.effective_target_ids(ToolKind::Log),
    );
    assert_eq!(merged.len(), 3, "unselected instance lines are excluded");
    assert!(merged[0].tagged_line().starts_with("[Client 1]"));
    assert!(
        merged
            .iter()
            .any(|l| l.instance_name == "Server" && l.uptime_ms == 100)
    );
    // Within each instance, lines are strictly ordered by uptime_ms.
    let server_uptimes: Vec<u64> = merged
        .iter()
        .filter(|l| l.instance_id == "inst-a")
        .map(|l| l.uptime_ms)
        .collect();
    assert_eq!(server_uptimes, vec![100, 250]);

    let replies = fan_out_console_command(&sessions, "stat.fps", |inst, line| {
        Ok(json!({ "from": inst.report.name, "echo": line }))
    });
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0].instance_id, "inst-a");
    assert_eq!(replies[1].instance_id, "inst-b");
    assert!(replies.iter().all(|r| r.result.is_ok()));
}

#[test]
fn prf06_ac4_and_ac5_tracy_launch_plan_and_test_double_handoff() {
    let mut used = BTreeSet::new();
    let p1 = allocate_tracy_port(&mut used);
    let p2 = allocate_tracy_port(&mut used);
    assert_ne!(p1, p2);
    assert_ne!(p1, 0);
    assert_ne!(p2, 0);

    let plan = build_launch_profiling_plan(ProfilingMode::Tracy, "sess-tracy", p1);
    assert!(plan.cargo_args.iter().any(|a| a == "--features"));
    assert!(plan.cargo_args.iter().any(|a| a.contains("tracy")));
    assert_eq!(
        plan.env.get("TRACY_PORT").map(String::as_str),
        Some(p1.to_string().as_str())
    );
    assert_eq!(
        plan.env.get("REGIA_SESSION_ID").map(String::as_str),
        Some("sess-tracy")
    );

    // Prepare a real test-double executable that records its arguments to a file.
    let tmp = regia_test_utils::unique_temp_dir("prf06-tracy-double");
    let args_out = tmp.join("captured-args.txt");
    let exe_path = tmp.join(if cfg!(windows) {
        "fake-tracy.cmd"
    } else {
        "fake-tracy.sh"
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n", args_out.display());
        std::fs::write(&exe_path, script).expect("write fake tracy");
        let mut perms = std::fs::metadata(&exe_path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exe_path, perms).expect("chmod");
    }
    #[cfg(windows)]
    {
        let script = format!(
            "@echo off\r\n(\r\nfor %%A in (%*) do echo %%A\r\n) > \"{}\"\r\n",
            args_out.display()
        );
        std::fs::write(&exe_path, script).expect("write fake tracy");
    }

    let mut world = World::new();
    let mut prefs = EditorPreferences::default();
    prefs
        .set(
            "profiling.tracy_path",
            &PrefValue::Text(exe_path.display().to_string()),
        )
        .expect("set tracy_path");
    world.insert_resource(prefs);

    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    let mut profiled = sample_report(
        "tracy-yes",
        "sess-tracy",
        "Profiled Game",
        "alice",
        "workstation",
        "ws://127.0.0.1:4150",
        InstanceOrigin::Launched,
    );
    profiled.tracy = true;
    profiled.tracy_port = Some(p1);
    sessions.record_instance(profiled, 100);
    sessions.record_instance(
        sample_report(
            "tracy-no",
            "sess-plain",
            "Plain Game",
            "alice",
            "workstation",
            "ws://127.0.0.1:4151",
            InstanceOrigin::Launched,
        ),
        100,
    );
    world.insert_resource(sessions);

    // AC 5: instance without tracy feature is refused with the exact stated reason.
    let err = call(&mut world, "editor.tracy_open", json!({ "instance": "tracy-no" }))
        .expect_err("without tracy must fail");
    assert_eq!(
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some(codes::TRACY_NOT_ENABLED)
    );
    assert!(
        err.message
            .contains("build without Tracy; relaunch with Profiling: Tracy"),
        "unexpected message: {}",
        err.message
    );

    // AC 4: instance with tracy feature spawns the test double with address and port.
    let opened = call(
        &mut world,
        "editor.tracy_open",
        json!({ "instance": "tracy-yes" }),
    )
    .expect("open in tracy");
    assert_eq!(opened["host"], "127.0.0.1");
    assert_eq!(opened["port"], p1);
    assert_eq!(
        opened["tracy_gui_version"],
        regia_core::profiling::TRACY_GUI_VERSION
    );

    // Wait deterministically for the spawned test-double child to exit before reading its output.
    world.resource_mut::<RemoteSessions>().wait_last_tracy_child();
    let captured = std::fs::read_to_string(&args_out).unwrap_or_default();
    let lines: Vec<&str> = captured.lines().collect();
    assert_eq!(lines, vec!["-a", "127.0.0.1", "-p", &p1.to_string()]);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn prf06_ac6_device_claim_refuses_other_user_releases_and_lapses() {
    let mut sessions = RemoteSessions::with_identity("alice", "workstation-a");
    sessions.set_claim_lapse_ms(1_000); // shortened clock for deterministic lapse test

    // Alice claims "pixel-9".
    sessions
        .claim_device("pixel-9", "alice", "workstation-a", 100)
        .expect("alice claims");

    // Bob's launch onto "pixel-9" is refused with Alice's name.
    let err = sessions
        .check_device_launch_allowed("pixel-9", "bob", 200)
        .expect_err("bob must be refused");
    assert!(err.contains("alice"), "refusal must name holder: {err}");

    // Alice herself may still launch.
    assert!(
        sessions
            .check_device_launch_allowed("pixel-9", "alice", 200)
            .is_ok()
    );

    // After Alice releases, Bob may launch.
    sessions.release_device("pixel-9", "alice", 300).expect("release");
    assert!(
        sessions
            .check_device_launch_allowed("pixel-9", "bob", 350)
            .is_ok()
    );

    // Re-claim by Alice, no heartbeat past lapse window -> claim lapses and Bob may launch.
    sessions
        .claim_device("pixel-9", "alice", "workstation-a", 500)
        .expect("alice re-claims");
    assert!(
        sessions
            .check_device_launch_allowed("pixel-9", "bob", 1_499)
            .is_err()
    );
    assert!(
        sessions
            .check_device_launch_allowed("pixel-9", "bob", 500 + 1_000)
            .is_ok()
    );
    assert_eq!(CLAIM_LAPSE_MS, 600_000);
}

#[test]
fn prf06_ac7_restarted_process_rejoins_session_with_new_instance_id() {
    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    sessions.register_local_session("launch-9", "Dev Launch");
    let mut first = sample_report(
        "pid-100",
        "launch-9",
        "Game",
        "alice",
        "workstation",
        "ws://127.0.0.1:4110",
        InstanceOrigin::Launched,
    );
    first.tracy = true;
    first.tracy_port = Some(8086);
    sessions.record_instance(first, 100);
    sessions.tick(100 + LOST_AFTER_MS);
    assert_eq!(
        sessions.instance("pid-100").map(|i| i.state),
        Some(InstanceState::Lost)
    );

    // Process restarts with a brand-new instance id and the same launch session_id.
    let mut restarted = sample_report(
        "pid-200",
        "launch-9",
        "Game",
        "alice",
        "workstation",
        "ws://127.0.0.1:4111",
        InstanceOrigin::Launched,
    );
    restarted.tracy = true;
    restarted.tracy_port = Some(8087);
    sessions.record_instance(restarted, 100 + LOST_AFTER_MS + 500);

    let session = sessions.session("launch-9").expect("session still exists");
    assert_eq!(session.state, SessionState::Active);
    assert!(session.instance_ids.contains(&"pid-200".to_owned()));
    assert_eq!(
        sessions.instance("pid-200").map(|i| i.state),
        Some(InstanceState::Live)
    );
}

#[test]
fn prf06_ac8_selected_process_source_surfaces_play_attribution_and_audio_mix_load() {
    use regia_app::prelude::*;
    use regia_core::profiling::FrameProfiler;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tracing_subscriber::layer::SubscriberExt;

    let tmp = regia_test_utils::unique_temp_dir("prf06-ac8-remote");
    let token = "prf06-ac8-token".to_owned();
    let server = regia_agent::server::start(token.clone()).expect("agent server");
    let addr = format!("ws://{}", server.addr);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let tmp_srv = tmp.clone();
    let srv_thread = std::thread::Builder::new()
        .name("prf06-ac8-game".into())
        .spawn(move || {
            let mut game = App::new();
            game.add_plugins(MinimalPlugins);
            game.insert_resource(regia_agent::AgentSettings {
                project_dir: Some(tmp_srv),
            });
            game.add_plugins(regia_agent::AgentPlugin);
            game.finish_plugins();
            let (forward, inbox) = crossbeam_channel::unbounded();
            game.insert_resource(regia_agent::AgentInbox(inbox));

            let profiler = FrameProfiler::new();
            profiler.set_flame_enabled(true);
            let dispatch = tracing::Dispatch::new(tracing_subscriber::registry().with(profiler.clone()));
            let mut audio = regia_audio::Audio::new(&regia_audio::AudioSettings {
                headless: true,
                ..regia_audio::AudioSettings::default()
            });
            tracing::dispatcher::with_default(&dispatch, || {
                let _play = regia_core::profiling::flame_context("pie_frame");
                audio.drain();
                let d_worker = dispatch.clone();
                let audio = std::thread::Builder::new()
                    .name("prf06-ac8-audio-cb".into())
                    .spawn(move || {
                        tracing::dispatcher::with_default(&d_worker, || {
                            audio.render_offline(800).expect("render audio block");
                        });
                        audio
                    })
                    .expect("spawn audio thread")
                    .join()
                    .expect("audio thread join");
                game.insert_resource(audio);
            });
            profiler.end_frame();
            game.insert_resource(regia::telemetry::SpanProfiler(profiler));

            while !stop_srv.load(Ordering::Relaxed) {
                let Ok(inbound) = server.inbox.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                if forward.send(inbound).is_err() {
                    break;
                }
                game.update();
            }
        })
        .expect("spawn game thread");

    let mut editor = World::new();
    let mut sessions = RemoteSessions::with_identity("alice", "workstation");
    let mut rep = sample_report(
        "proc-live",
        "launch-live",
        "Launched Game",
        "alice",
        "workstation",
        &addr,
        InstanceOrigin::Launched,
    );
    rep.token = Some(token);
    sessions.record_instance(rep, 100);
    editor.insert_resource(sessions);

    // Selecting the instance through editor.session_select wires ProfilerView to it.
    let sel = call(
        &mut editor,
        "editor.session_select",
        json!({ "instances": ["proc-live"] }),
    )
    .expect("session_select");
    assert_eq!(sel["selected"], json!(["proc-live"]));

    // Wait on the worker's condvar for enough polls to receive both profiler.frame and
    // profiler.counters (every 4th poll), with no sleep synchronization.
    let wait_step = std::time::Duration::from_secs(5);
    let mut saw_play_audio = false;
    let mut saw_mix_load = false;
    for target_poll in 1..=8u64 {
        if let Some(worker) = editor
            .resource::<regia_editor::profiler_source::ProfilerView>()
            .worker()
        {
            let _ = worker.wait_for_polls(target_poll, wait_step);
        }
        let state = call(&mut editor, "editor.profiler_state", json!({})).expect("profiler_state");
        let text = state.to_string();
        if text.contains("pie_frame") && text.contains("audio_callback") {
            saw_play_audio = true;
        }
        let mods = call(
            &mut editor,
            "editor.profiler_modules",
            json!({ "module": "audio", "metric": "mix_load" }),
        )
        .expect("profiler_modules");
        if mods["metrics"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["key"] == "mix_load" && m["summary"]["max"].as_f64().is_some())
        {
            saw_mix_load = true;
        }
        if saw_play_audio && saw_mix_load {
            break;
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = srv_thread.join();
    let _ = regia_editor::profiler_source::set_source(
        &mut editor,
        regia_editor::profiler_source::ProfilerSource::Edit,
    );
    let _ = std::fs::remove_dir_all(&tmp);

    assert!(
        saw_play_audio,
        "play-attributed audio_callback span must show over process source"
    );
    assert!(
        saw_mix_load,
        "audio mix_load metric must show over process source"
    );
}

#[test]
fn prf06_ac9_agent_dogfood_all_six_methods_and_guide_coverage() {
    let mut world = World::new();
    let s = call(&mut world, "editor.sessions", json!({})).expect("editor.sessions");
    assert_eq!(s["discovery"], false);
    assert_eq!(s["tracy_gui_version"], "0.14.1");

    let d = call(&mut world, "editor.discovery", json!({ "on": true })).expect("editor.discovery");
    assert_eq!(d["on"], true);

    // Manual add of an invalid address keeps it listed with its error.
    let bad_add = call(
        &mut world,
        "editor.session_add",
        json!({ "address": "not-a-valid-host-port" }),
    )
    .expect("manual add records invalid entry");
    assert!(bad_add["error"].as_str().is_some());

    let claim = call(
        &mut world,
        "editor.device_claim",
        json!({ "device": "dev-phone", "action": "claim", "user": "alice" }),
    )
    .expect("claim");
    assert_eq!(claim["claimed_by"], "alice");

    let rel = call(
        &mut world,
        "editor.device_claim",
        json!({ "device": "dev-phone", "action": "release", "user": "alice" }),
    )
    .expect("release");
    assert_eq!(rel["state"], "free");

    for method in [
        "editor.sessions",
        "editor.session_select",
        "editor.session_add",
        "editor.discovery",
        "editor.tracy_open",
        "editor.device_claim",
    ] {
        assert!(
            regia_agent::guide_mentions(method),
            "agent.guide must mention {method}"
        );
    }

    // All error codes follow lowercase ascii + digits + `_`.
    for code in codes::ALL {
        assert!(
            code.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
            "invalid error code format: {code}"
        );
    }
}
