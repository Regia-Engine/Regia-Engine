// SPDX-License-Identifier: MPL-2.0
//! The Sessions panel (`Panel::Sessions`, ADR-15242): four groups of live and lost game
//! instances, opt-in LAN discovery, manual addresses, and the Tracy hand-off.
//!
//! Session state is view state. Nothing here is pushed onto the undo stack. The per-frame pump
//! only polls a nonblocking socket, advances the explicit monotonic clock, and sends at most one
//! LAN ping per two seconds.

use std::net::SocketAddr;
use std::time::Instant;

use regia_ecs::prelude::*;

use crate::agent_parity::{self, EditorAction};
use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::remote_sessions::{
    AdbForwardedAgent, DiscoveryMessage, DiscoverySocket, InstanceOrigin, InstanceReport, InstanceState,
    LAN_DISCOVERY_PREF, ProfilingMode, RemoteSessions, SessionGroup, ToolKind, fan_out_console_command,
    merge_instance_logs, parse_instance_socket_addr, tracy_path_from_world,
};

/// How many discovery datagrams one frame drains. A burst cannot scan the network inside the frame.
const RECV_BATCH: usize = 8;

/// Merged remote log lines drawn in one frame. Older lines stay in the feed for the next pass.
const LOG_DRAW_CAP: usize = 256;

/// Draft address and the panel clock. View state, not an undo command.
#[derive(Resource, Clone, Debug, Default)]
pub struct SessionPanelUi {
    /// The `host:port` field.
    pub address: String,
    /// Monotonic milliseconds the pump last applied.
    pub now_ms: u64,
    /// The last hand-off notice, shown under the Tracy control.
    pub notice: String,
}

/// One remote log record waiting to be merged into the Output Log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstanceLogRecord {
    /// Originating instance id.
    pub instance_id: String,
    /// Display name used in the `[instance]` tag.
    pub instance_name: String,
    /// Process uptime on that instance, in milliseconds.
    pub uptime_ms: u64,
    /// Log level word.
    pub level: String,
    /// Log target.
    pub target: String,
    /// Message text.
    pub message: String,
}

/// Remote log lines collected for the Output Log. Empty until a worker appends records.
#[derive(Resource, Clone, Debug, Default)]
pub struct InstanceLogFeed {
    /// Records in arrival order. The panel sorts a copy by uptime.
    pub records: Vec<InstanceLogRecord>,
}

/// In-memory console replies for selected instances. Production leaves this empty and reports
/// `console_remote_unreachable` instead of opening a socket on the editor thread.
#[derive(Resource, Clone, Debug, Default)]
pub struct ConsoleReplyOverride {
    /// Instance id to a prepared reply or an error string.
    pub by_instance: std::collections::BTreeMap<String, Result<serde_json::Value, String>>,
}

/// Replies from the last console fan-out, one per effective console target.
#[derive(Resource, Clone, Debug, Default)]
pub struct ConsoleFanout {
    /// Separate answers. The local console line is not replaced by these.
    pub replies: Vec<crate::remote_sessions::ConsoleInstanceReply>,
}

/// Counts discovery pings the pump built. Tests read this instead of a wall clock.
#[derive(Resource, Default)]
pub struct DiscoveryPump {
    /// Pings whose rate-limit slot was taken, including a ping with no peers to send to.
    pub pings_built: u64,
    socket: Option<DiscoverySocket>,
}

#[derive(Resource)]
struct PumpClock {
    start: Instant,
}

/// Advances discovery, claims, and launched-process rows. Called once from the editor frame.
pub fn pump(world: &mut World) {
    let start = world
        .get_resource_or_insert_with(|| PumpClock {
            start: Instant::now(),
        })
        .start;
    let now_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    pump_at(world, now_ms);
}

/// [`pump`] at an explicit monotonic `now_ms` so tests do not sleep.
pub fn pump_at(world: &mut World, now_ms: u64) {
    let _span = tracing::info_span!("sessions_discovery_pump").entered();
    world.get_resource_or_insert_with(SessionPanelUi::default).now_ms = now_ms;
    apply_stored_discovery_pref(world);
    sync_pie_and_adb(world, now_ms);
    {
        let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
        sessions.tick(now_ms);
        sessions.heartbeat_own_claims(now_ms);
    }
    discovery_step(world, now_ms);
}

/// Copies running separate-process children into the session list.
///
/// `running` is `(display name, pid)`. The address is `pie:<pid>` and carries no agent token,
/// so the profiler does not open a worker for it from this row alone.
pub fn sync_running_processes(sessions: &mut RemoteSessions, running: &[(String, u32)], now_ms: u64) {
    for (name, pid) in running {
        let id = format!("pie-{pid}");
        let report = InstanceReport {
            instance_id: id.clone(),
            session_id: id,
            name: name.clone(),
            project_name: String::new(),
            build_kind: crate::remote_sessions::BuildKind::Dev,
            platform: String::new(),
            device_name: sessions.local_host().to_owned(),
            host_user: sessions.local_user().to_owned(),
            level: String::new(),
            uptime_ms: 0,
            tracy: false,
            tracy_port: None,
            address: format!("pie:{pid}"),
            token: None,
            origin: InstanceOrigin::Launched,
        };
        sessions.record_instance(report, now_ms);
    }
}

/// Draws the Sessions panel.
pub fn show(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("sessions_panel").entered();
    let mut draft = world
        .get_resource::<SessionPanelUi>()
        .cloned()
        .unwrap_or_default();
    let now_ms = draft.now_ms;

    let mut discovery_on = world
        .get_resource::<RemoteSessions>()
        .is_some_and(|sessions| sessions.discovery_enabled());
    if agent_parity::action_toggle(ui, &agent_parity::SESSIONS_DISCOVERY, &mut discovery_on).changed() {
        world
            .get_resource_or_insert_with(RemoteSessions::default)
            .set_discovery_enabled(discovery_on);
        if let Some(mut prefs) = world.get_resource_mut::<EditorPreferences>() {
            let _ = prefs.set(LAN_DISCOVERY_PREF, &PrefValue::Bool(discovery_on));
        }
    }

    ui.horizontal(|ui| {
        let address_edit = crate::controls::floor_singleline(ui, &mut draft.address);
        let width = ui.spacing().interact_size.x * 8.0;
        ui.add(
            address_edit
                .hint_text(tr!("ed-sessions-panel-host-port", "host:port"))
                .desired_width(width),
        );
        if agent_parity::action_button(ui, &agent_parity::SESSIONS_ADD).clicked() {
            let added = world
                .get_resource_or_insert_with(RemoteSessions::default)
                .add_manual_address(&draft.address, None, None, now_ms);
            draft.notice = added.error.clone().unwrap_or_default();
            if added.error.is_none() {
                draft.address.clear();
            }
        }
    });

    draw_groups(ui, world, now_ms);
    draw_tracy_and_claims(ui, world, &mut draft);

    if !draft.notice.is_empty() {
        ui.weak(&draft.notice);
    }
    world.insert_resource(draft);
}

/// Pin control and merged remote lines for the Output Log.
pub fn log_pin_and_merged(ui: &mut egui::Ui, world: &mut World) {
    tool_pin(ui, world, ToolKind::Log, &agent_parity::SESSIONS_PIN_LOG);
    let records = world
        .get_resource::<InstanceLogFeed>()
        .map(|feed| feed.records.clone())
        .unwrap_or_default();
    let selected = world
        .get_resource::<RemoteSessions>()
        .map(|sessions| sessions.effective_target_ids(ToolKind::Log))
        .unwrap_or_default();
    let tuples: Vec<(&str, &str, u64, &str, &str, &str)> = records
        .iter()
        .map(|row| {
            (
                row.instance_id.as_str(),
                row.instance_name.as_str(),
                row.uptime_ms,
                row.level.as_str(),
                row.target.as_str(),
                row.message.as_str(),
            )
        })
        .collect();
    let merged = merge_instance_logs(&tuples, &selected);
    let start = merged.len().saturating_sub(LOG_DRAW_CAP);
    for line in merged.iter().skip(start) {
        ui.label(line.tagged_line());
    }
}

/// Pin control shared by the console line.
pub fn console_pin(ui: &mut egui::Ui, world: &mut World) {
    tool_pin(ui, world, ToolKind::Console, &agent_parity::SESSIONS_PIN_CONSOLE);
}

/// Pin control for the Tests panel.
pub fn tests_pin(ui: &mut egui::Ui, world: &mut World) {
    tool_pin(ui, world, ToolKind::Tests, &agent_parity::SESSIONS_PIN_TESTS);
}

/// Session rows in the Profiler source picker. A choice with no token does not start a worker.
pub fn profiler_session_sources(ui: &mut egui::Ui, world: &mut World) {
    tool_pin(
        ui,
        world,
        ToolKind::Profiler,
        &agent_parity::SESSIONS_PIN_PROFILER,
    );
    let choices: Vec<(String, String, bool)> = world
        .get_resource::<RemoteSessions>()
        .map(|sessions| {
            // Copy the selection first. The picker returns borrows of the same registry.
            let selected = sessions.selected_ids().to_vec();
            sessions
                .profiler_picker_choices()
                .into_iter()
                .map(|inst| {
                    let id = inst.report.instance_id.clone();
                    let on = selected.iter().any(|sel| sel == &id);
                    (id, inst.report.name.clone(), on)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut picked = None;
    for (id, name, selected) in &choices {
        if agent_parity::action_selectable(ui, &agent_parity::SESSIONS_PICK_PROFILER, name, *selected)
            .clicked()
        {
            picked = Some(id.clone());
        }
    }
    if let Some(id) = picked {
        let pinned = world
            .get_resource::<RemoteSessions>()
            .is_some_and(|sessions| sessions.is_tool_pinned(ToolKind::Profiler));
        if !pinned {
            let mut ids = world
                .get_resource::<RemoteSessions>()
                .map(|sessions| sessions.selected_ids().to_vec())
                .unwrap_or_default();
            if !ids.contains(&id) {
                ids.push(id);
            }
            if let Some(mut sessions) = world.get_resource_mut::<RemoteSessions>() {
                let _ = sessions.select_instances(&ids);
            }
            let _ = crate::remote_sessions::sync_profiler_source_for_selection(world);
        }
    }
}

/// Profiling mode for a launch profile name. Stored on [`RemoteSessions`], not in the profile file.
pub fn set_profile_mode(world: &mut World, profile_name: &str, mode: ProfilingMode) {
    world
        .get_resource_or_insert_with(RemoteSessions::default)
        .set_profile_profiling_mode(profile_name, mode);
}

/// Fan-out of one console line. Never dials: a missing override is `console_remote_unreachable`.
pub fn fan_out_console_line(
    world: &mut World,
    line: &str,
) -> Vec<crate::remote_sessions::ConsoleInstanceReply> {
    let overrides = world
        .get_resource::<ConsoleReplyOverride>()
        .map(|over| over.by_instance.clone())
        .unwrap_or_default();
    let Some(sessions) = world.get_resource::<RemoteSessions>() else {
        return Vec::new();
    };
    fan_out_console_command(sessions, line, |inst, _line| {
        overrides
            .get(&inst.report.instance_id)
            .cloned()
            .unwrap_or_else(|| Err("console_remote_unreachable".into()))
    })
}

fn apply_stored_discovery_pref(world: &mut World) {
    let stored = world
        .get_resource::<EditorPreferences>()
        .is_some_and(|prefs| !prefs.is_default(LAN_DISCOVERY_PREF));
    if !stored {
        return;
    }
    let on = world
        .get_resource::<EditorPreferences>()
        .is_some_and(|prefs| prefs.bool(LAN_DISCOVERY_PREF));
    world
        .get_resource_or_insert_with(RemoteSessions::default)
        .set_discovery_enabled(on);
}

fn sync_pie_and_adb(world: &mut World, now_ms: u64) {
    let running: Vec<(String, u32)> = world
        .get_resource::<crate::pie_process::PieProcesses>()
        .map(|procs| {
            procs
                .processes()
                .iter()
                .filter(|entry| entry.exit.is_none())
                .map(|entry| (entry.role.title(), entry.pid))
                .collect()
        })
        .unwrap_or_default();
    let adb = world
        .get_resource::<crate::launch::Launcher>()
        .and_then(|launcher| {
            let status = launcher.status()?;
            if status.state != crate::launch::LaunchState::Running {
                return None;
            }
            let device = status.device.clone()?;
            let agent = status.agent.clone()?;
            let port = parse_instance_socket_addr(&agent).ok()?.port();
            Some((device, port))
        });
    if running.is_empty() && adb.is_none() {
        return;
    }
    let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    if !running.is_empty() {
        sync_running_processes(&mut sessions, &running, now_ms);
    }
    if let Some((device, port)) = adb {
        sessions.record_adb_forwarded_instance(
            &device,
            port,
            "adb",
            "",
            AdbForwardedAgent {
                token: None,
                tracy: false,
                tracy_port: None,
            },
            now_ms,
        );
    }
}

fn discovery_step(world: &mut World, now_ms: u64) {
    let enabled = world
        .get_resource::<RemoteSessions>()
        .is_some_and(|sessions| sessions.discovery_enabled());
    if !enabled {
        if let Some(mut pump) = world.get_resource_mut::<DiscoveryPump>() {
            pump.socket = None;
        }
        return;
    }
    let mut incoming = Vec::new();
    {
        let mut pump = world.get_resource_or_insert_with(DiscoveryPump::default);
        if pump.socket.is_none() {
            match DiscoverySocket::bind(SocketAddr::from(([0, 0, 0, 0], 0))) {
                Ok(socket) => pump.socket = Some(socket),
                Err(err) => {
                    tracing::debug!(target: "regia_editor::sessions", "discovery bind failed: {err}");
                }
            }
        }
        if let Some(socket) = pump.socket.as_ref() {
            for _ in 0..RECV_BATCH {
                match socket.try_recv() {
                    Ok(Some(packet)) => incoming.push(packet),
                    _ => break,
                }
            }
        }
    }
    for (msg, from) in incoming {
        let _ = world
            .get_resource_or_insert_with(RemoteSessions::default)
            .handle_discovery_message(msg, from.ip(), now_ms);
    }
    let ping: Option<DiscoveryMessage> = world
        .get_resource_mut::<RemoteSessions>()
        .and_then(|mut sessions| sessions.try_build_ping(now_ms, ""));
    let Some(ping) = ping else {
        return;
    };
    world
        .get_resource_or_insert_with(DiscoveryPump::default)
        .pings_built += 1;
    let peers = world
        .get_resource::<RemoteSessions>()
        .map(|sessions| sessions.lan_peer_sockets())
        .unwrap_or_default();
    if let Some(pump) = world.get_resource::<DiscoveryPump>()
        && let Some(socket) = pump.socket.as_ref()
    {
        for peer in peers {
            let _ = socket.send(&ping, peer);
        }
    }
}

fn draw_groups(ui: &mut egui::Ui, world: &mut World, now_ms: u64) {
    let groups = [
        (
            SessionGroup::ThisEditor,
            tr!("ed-sessions-panel-group-this-editor", "This editor"),
        ),
        (
            SessionGroup::MyOtherLaunches,
            tr!("ed-sessions-panel-group-my-other-launches", "My other launches"),
        ),
        (
            SessionGroup::OtherUsers,
            tr!("ed-sessions-panel-group-other-users", "Other users"),
        ),
        (
            SessionGroup::Standalone,
            tr!("ed-sessions-panel-group-standalone", "Standalone"),
        ),
    ];
    let weak = ui.visuals().weak_text_color();
    for (group, heading) in groups {
        ui.label(heading);
        let rows: Vec<(String, String, InstanceState, Option<String>)> = world
            .get_resource::<RemoteSessions>()
            .map(|sessions| {
                // Drop the session borrows before looking up each instance.
                let ids: Vec<String> = sessions
                    .sessions_in_group(group)
                    .into_iter()
                    .flat_map(|session| session.instance_ids.clone())
                    .collect();
                ids.into_iter()
                    .filter_map(|id| {
                        let inst = sessions.instance(&id)?;
                        Some((
                            inst.report.instance_id.clone(),
                            inst.report.name.clone(),
                            inst.state,
                            inst.error.clone(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (id, name, state, error) in rows {
            let selected = world
                .get_resource::<RemoteSessions>()
                .is_some_and(|sessions| sessions.selected_ids().iter().any(|sel| sel == &id));
            let lost = state != InstanceState::Live;
            let previous = ui.visuals().override_text_color;
            if lost {
                ui.visuals_mut().override_text_color = Some(weak);
            }
            let clicked =
                agent_parity::action_selectable(ui, &agent_parity::SESSIONS_SELECT, &name, selected)
                    .clicked();
            if lost {
                ui.visuals_mut().override_text_color = previous;
                if let Some(error) = error {
                    ui.weak(error);
                }
            }
            if clicked {
                toggle_selection(world, &id, now_ms);
            }
        }
    }
}

fn toggle_selection(world: &mut World, id: &str, _now_ms: u64) {
    let mut ids = world
        .get_resource::<RemoteSessions>()
        .map(|sessions| sessions.selected_ids().to_vec())
        .unwrap_or_default();
    if let Some(pos) = ids.iter().position(|sel| sel == id) {
        ids.remove(pos);
    } else {
        ids.push(id.to_owned());
    }
    if let Some(mut sessions) = world.get_resource_mut::<RemoteSessions>() {
        let _ = sessions.select_instances(&ids);
    }
    if !world
        .get_resource::<RemoteSessions>()
        .is_some_and(|sessions| sessions.is_tool_pinned(ToolKind::Profiler))
    {
        let _ = crate::remote_sessions::sync_profiler_source_for_selection(world);
    }
}

fn draw_tracy_and_claims(ui: &mut egui::Ui, world: &mut World, draft: &mut SessionPanelUi) {
    let selected = world
        .get_resource::<RemoteSessions>()
        .and_then(|sessions| sessions.selected_ids().first().cloned());
    let tracy_ok = selected.as_ref().is_some_and(|id| {
        world
            .get_resource::<RemoteSessions>()
            .and_then(|sessions| sessions.instance(id))
            .is_some_and(|inst| inst.report.tracy)
    });
    let has_selection = selected.is_some();
    if agent_parity::action_enabled(ui, tracy_ok, &agent_parity::SESSIONS_OPEN_TRACY, None).clicked()
        && let Some(id) = selected.clone()
    {
        open_tracy(world, &id, draft);
    }
    if !tracy_ok {
        ui.weak(tr!(
            "ed-sessions-panel-tracy-missing",
            "build without Tracy; relaunch with Profiling: Tracy"
        ));
    }
    ui.horizontal(|ui| {
        if agent_parity::action_enabled(ui, has_selection, &agent_parity::SESSIONS_CLAIM, None).clicked() {
            claim_selected(world, draft, true);
        }
        if agent_parity::action_enabled(ui, has_selection, &agent_parity::SESSIONS_RELEASE, None).clicked() {
            claim_selected(world, draft, false);
        }
    });
}

fn open_tracy(world: &mut World, id: &str, draft: &mut SessionPanelUi) {
    let path = tracy_path_from_world(world);
    let before = world
        .get_resource::<RemoteSessions>()
        .map(|sessions| sessions.selected_ids().to_vec())
        .unwrap_or_default();
    let result = world
        .get_resource_mut::<RemoteSessions>()
        .and_then(|mut sessions| sessions.open_in_tracy(id, &path).err());
    if let Some(err) = result {
        draft.notice = err.message.clone();
        world
            .get_resource_or_insert_with(crate::notifications::Notifications::default)
            .warning("sessions", &err.message);
    }
    if let Some(mut sessions) = world.get_resource_mut::<RemoteSessions>() {
        let _ = sessions.select_instances(&before);
    }
}

fn claim_selected(world: &mut World, draft: &mut SessionPanelUi, claim: bool) {
    let now_ms = draft.now_ms;
    let device = {
        let Some(sessions) = world.get_resource::<RemoteSessions>() else {
            return;
        };
        let Some(id) = sessions.selected_ids().first().cloned() else {
            return;
        };
        sessions
            .instance(&id)
            .map(|inst| inst.report.device_name.clone())
            .unwrap_or_default()
    };
    if device.is_empty() {
        draft.notice = "the selected instance has no device name".to_owned();
        return;
    }
    let mut sessions = world.get_resource_or_insert_with(RemoteSessions::default);
    let user = sessions.local_user().to_owned();
    let host = sessions.local_host().to_owned();
    let result = if claim {
        sessions.claim_device(&device, &user, &host, now_ms).map(|_| ())
    } else {
        sessions.release_device(&device, &user, now_ms)
    };
    if let Err(message) = result {
        draft.notice = message;
    }
}

fn tool_pin(ui: &mut egui::Ui, world: &mut World, tool: ToolKind, action: &EditorAction) {
    let mut pinned = world
        .get_resource::<RemoteSessions>()
        .is_some_and(|sessions| sessions.is_tool_pinned(tool));
    if agent_parity::action_toggle(ui, action, &mut pinned).changed()
        && let Some(mut sessions) = world.get_resource_mut::<RemoteSessions>()
    {
        sessions.set_tool_pin(tool, pinned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_sessions::{DISCOVERY_MIN_INTERVAL_MS, LOST_AFTER_MS};

    fn bad_manual(world: &mut World) {
        world
            .get_resource_or_insert_with(RemoteSessions::default)
            .add_manual_address("8.8.8.8:1", None, None, 0);
    }

    #[test]
    fn discovery_pump_builds_one_ping_per_two_seconds() {
        let mut world = World::new();
        world
            .get_resource_or_insert_with(RemoteSessions::default)
            .set_discovery_enabled(true);
        pump_at(&mut world, 0);
        assert_eq!(world.resource::<DiscoveryPump>().pings_built, 1);
        pump_at(&mut world, 1_000);
        assert_eq!(world.resource::<DiscoveryPump>().pings_built, 1);
        pump_at(&mut world, DISCOVERY_MIN_INTERVAL_MS);
        assert_eq!(world.resource::<DiscoveryPump>().pings_built, 2);
    }

    #[test]
    fn sessions_panel_lists_groups_and_keeps_a_bad_address() {
        let mut world = World::new();
        bad_manual(&mut world);
        let sessions = world.resource::<RemoteSessions>();
        assert_eq!(SessionGroup::ThisEditor.as_str(), "this_editor");
        assert_eq!(SessionGroup::MyOtherLaunches.as_str(), "my_other_launches");
        assert_eq!(SessionGroup::OtherUsers.as_str(), "other_users");
        assert_eq!(SessionGroup::Standalone.as_str(), "standalone");
        let listed = sessions.sessions_in_group(SessionGroup::Standalone);
        assert_eq!(listed.len(), 1);
        let inst = sessions.instance(&listed[0].instance_ids[0]).expect("manual");
        assert_eq!(inst.state, InstanceState::Lost);
        assert!(inst.error.as_ref().is_some_and(|err| err.contains("8.8.8.8:1")));
        let mut sessions = world.resource_mut::<RemoteSessions>();
        let user = sessions.local_user().to_owned();
        sessions.record_instance(
            InstanceReport {
                instance_id: "live-1".into(),
                session_id: "live-1".into(),
                name: "Editor play".into(),
                project_name: String::new(),
                build_kind: crate::remote_sessions::BuildKind::Dev,
                platform: "linux".into(),
                device_name: "desk".into(),
                host_user: user,
                level: String::new(),
                uptime_ms: 1,
                tracy: false,
                tracy_port: None,
                address: "in-process:pie".into(),
                token: None,
                origin: InstanceOrigin::Launched,
            },
            0,
        );
        sessions.tick(LOST_AFTER_MS);
        let inst = sessions.instance("live-1").expect("still listed");
        assert_eq!(inst.state, InstanceState::Lost);
    }

    #[test]
    fn console_fanout_uses_the_override_and_does_not_dial() {
        let mut world = World::new();
        let mut sessions = RemoteSessions::default();
        sessions.add_manual_address("127.0.0.1:9", None, Some("Local".into()), 0);
        let id = sessions.sessions_in_group(SessionGroup::Standalone)[0].instance_ids[0].clone();
        sessions
            .select_instances(std::slice::from_ref(&id))
            .expect("select");
        world.insert_resource(sessions);
        world.insert_resource(ConsoleReplyOverride {
            by_instance: [(id.clone(), Ok(serde_json::json!({"ok": true})))].into(),
        });
        let replies = fan_out_console_line(&mut world, "stat fps");
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].instance_id, id);
        assert_eq!(replies[0].result, Ok(serde_json::json!({"ok": true})));
        world.resource_mut::<ConsoleReplyOverride>().by_instance.clear();
        let replies = fan_out_console_line(&mut world, "stat fps");
        assert_eq!(replies[0].result, Err("console_remote_unreachable".into()));
    }

    #[test]
    fn open_in_tracy_failure_keeps_the_selection() {
        let mut world = World::new();
        let mut sessions = RemoteSessions::default();
        let added = sessions.add_manual_address("127.0.0.1:9", None, Some("Local".into()), 0);
        let id = added.report.instance_id.clone();
        sessions
            .select_instances(std::slice::from_ref(&id))
            .expect("select");
        // The manual row is not a Tracy build. Opening it must not clear the selection.
        let err = sessions
            .open_in_tracy(&id, "/tmp/no-such-tracy")
            .expect_err("refused");
        assert!(err.message.contains(crate::remote_sessions::TRACY_MISSING_REASON));
        assert_eq!(sessions.selected_ids(), std::slice::from_ref(&id));
        world.insert_resource(sessions);
        let mut draft = SessionPanelUi::default();
        open_tracy(&mut world, &id, &mut draft);
        assert_eq!(
            world.resource::<RemoteSessions>().selected_ids(),
            std::slice::from_ref(&id)
        );
        assert!(
            draft
                .notice
                .contains(crate::remote_sessions::TRACY_MISSING_REASON)
        );
    }
}
