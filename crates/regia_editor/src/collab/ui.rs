// SPDX-License-Identifier: MPL-2.0
//! Keyboard-operable Collaboration window; effects run once per cumulative egui frame.

use super::*;
use crate::agent_parity;
use coedit::{CoeditSession, frame::Capability};
use serde_json::json;

#[derive(Resource)]
pub(super) struct PanelState {
    pub(super) open: bool,
    pub(super) address: String,
    pub(super) name: String,
    error: Option<String>,
    last_action_frame: Option<u64>,
    /// Session-log author filter; `None` shows every author.
    pub(super) log_author: Option<u64>,
}

impl Default for PanelState {
    fn default() -> Self {
        Self {
            open: false,
            address: "127.0.0.1:48100".into(),
            name: "Editor".into(),
            error: None,
            last_action_frame: None,
            log_author: None,
        }
    }
}

/// Toggles the Collaboration window (the command palette's keyboard entry).
pub fn toggle_window(world: &mut World) {
    let mut panel = world.get_resource_or_insert_with(PanelState::default);
    panel.open = !panel.open;
}

/// Draws the Collaboration window when opened from the command palette.
/// Window dimensions are egui points and inherit the editor's appearance scale.
pub fn show_window(ctx: &egui::Context, world: &mut World) {
    if !world.get_resource::<PanelState>().is_some_and(|p| p.open) {
        return;
    }
    let mut open = true;
    egui::Window::new(tr!("ed-collab-collaboration", "Collaboration"))
        .open(&mut open)
        .default_width(380.0)
        .vscroll(true)
        .show(ctx, |ui| {
            panel(ui, world);
        });
    if !open {
        world.get_resource_or_insert_with(PanelState::default).open = false;
    }
    if world
        .get_resource::<Session>()
        .is_some_and(|s| s.transport.is_some())
    {
        ctx.request_repaint_after(INTERVAL);
    }
}

pub(super) fn panel(ui: &mut egui::Ui, world: &mut World) -> Vec<(String, egui::Id)> {
    let _span = tracing::info_span!(target: "regia_editor", "collab_panel").entered();
    let mut state = world.remove_resource::<PanelState>().unwrap_or_default();
    let frame = ui.ctx().cumulative_frame_nr();
    let status = agent::status(world);
    let running = status["state"] != "off";
    let mut controls = vec![];
    let mut request: Option<(&str, serde_json::Value)> = None;
    ui.label(tr!(
        "ed-collab-lan-presence-only-each-join",
        "LAN presence only. Each join needs host acceptance."
    ));
    ui.label(tr!(
        "ed-collab-use-a-trusted-lan-names",
        "Use a trusted LAN; names are not verified and traffic is unencrypted."
    ));
    if !running {
        ui.horizontal(|ui| {
            let label = ui.label(tr!("ed-collab-name", "Name"));
            let response = ui
                .add(crate::controls::floor_text_line(ui, &mut state.name))
                .labelled_by(label.id);
            controls.push(("Name".into(), response.id));
        });
        ui.horizontal(|ui| {
            let label = ui.label(tr!("ed-collab-address", "Address"));
            let response = ui
                .add(crate::controls::floor_text_line(ui, &mut state.address))
                .labelled_by(label.id);
            controls.push(("Address".into(), response.id));
        });
        ui.horizontal(|ui| {
            let response = agent_parity::action_button(ui, &agent_parity::COLLAB_HOST);
            controls.push(("Host".into(), response.id));
            if response.clicked() {
                request = Some((
                    "editor.collab_host",
                    json!({"address":state.address,"name":state.name}),
                ));
            }
            let response = agent_parity::action_button(ui, &agent_parity::COLLAB_JOIN);
            controls.push(("Join".into(), response.id));
            if response.clicked() {
                request = Some((
                    "editor.collab_join",
                    json!({"address":state.address,"name":state.name}),
                ));
            }
        });
    } else {
        ui.label(tr!(
            "ed-collab-state",
            "State: { $n }",
            n = status["state"].as_str().unwrap_or("off")
        ));
        if let Some(address) = status["address"].as_str() {
            ui.label(tr!(
                "ed-collab-local-address",
                "Local address: { $address }",
                address = address
            ));
        }
        let response = agent_parity::action_button(ui, &agent_parity::COLLAB_LEAVE);
        controls.push(("Leave".into(), response.id));
        if response.clicked() {
            request = Some(("editor.collab_leave", json!({})));
        }
        if crate::agent_presence::is_following(world) {
            let response = agent_parity::action_button(ui, &agent_parity::VIEW_STOP_FOLLOWING);
            controls.push(("Stop following".into(), response.id));
            if response.clicked() {
                request = Some(("editor.collab_follow", json!({"stop": true})));
            }
        }
        let participants = world
            .get_resource::<Session>()
            .map(Session::participants)
            .unwrap_or_default();
        let self_id = world.get_resource::<Session>().and_then(Session::self_id);
        ui.separator();
        ui.heading(tr!("ed-collab-participants", "Participants"));
        for participant in participants {
            ui.push_id(participant.id, |ui| {
                ui.horizontal(|ui| {
                    ui.colored_label(
                        indicators::participant_color(world, &participant),
                        format!("● {} ({})", participant.name, participant.id),
                    );
                    if Some(participant.id) != self_id {
                        let response = agent_parity::action_button_text(
                            ui,
                            &agent_parity::COLLAB_JUMP,
                            tr!(
                                "ed-collab-jump-to",
                                "Jump to { $name } ({ $id })",
                                name = participant.name,
                                id = participant.id
                            ),
                        );
                        controls.push((format!("Jump to {}", participant.id), response.id));
                        if response.clicked() {
                            request = Some(("editor.collab_jump", json!({"participant":participant.id})));
                        }
                        let response = agent_parity::action_button_text(
                            ui,
                            &agent_parity::VIEW_FOLLOW,
                            tr!("ed-collab-follow", "Follow { $name }", name = participant.name),
                        );
                        controls.push((format!("Follow {}", participant.id), response.id));
                        if response.clicked() {
                            request = Some(("editor.collab_follow", json!({"participant": participant.id})));
                        }
                    } else {
                        ui.label(tr!("ed-collab-you", "You"));
                    }
                });
                scope_for_member(
                    ui,
                    world,
                    participant.id,
                    &participant.name,
                    self_id,
                    &mut controls,
                    &mut request,
                );
            });
        }
        let pending = world
            .get_resource::<Session>()
            .map(Session::pending)
            .unwrap_or_default();
        if !pending.is_empty() {
            ui.heading(tr!("ed-collab-waiting-for-acceptance", "Waiting for acceptance"));
        }
        for participant in pending {
            let Some(id) = participant["id"].as_u64() else {
                continue;
            };
            let name = participant["name"].as_str().unwrap_or("").to_owned();
            ui.push_id(("pending", id), |ui| {
                ui.label(format!(
                    "{name} ({id}) — {}",
                    participant["address"].as_str().unwrap_or("")
                ));
                let caps = peer_scope(world, id).unwrap_or_else(|| vec![Capability::Observe]);
                // The joiner is not admitted yet. The checkbox still stages the scope acceptance grants.
                scope_toggles(ui, id, &name, caps, &mut controls, &mut request);
                ui.horizontal(|ui| {
                    let response = agent_parity::action_button_text(
                        ui,
                        &agent_parity::COLLAB_ACCEPT,
                        tr!("ed-collab-accept", "Accept { $id }", id = id),
                    );
                    controls.push((format!("Accept {id}"), response.id));
                    if response.clicked() {
                        request = Some(("editor.collab_host", json!({"action":"accept","participant":id})));
                    }
                    let response = agent_parity::action_button_text(
                        ui,
                        &agent_parity::COLLAB_REJECT,
                        tr!("ed-collab-reject", "Reject { $id }", id = id),
                    );
                    controls.push((format!("Reject {id}"), response.id));
                    if response.clicked() {
                        request = Some(("editor.collab_host", json!({"action":"reject","participant":id})));
                    }
                });
            });
        }
        edit_section(ui, world, &status, &mut state, &mut controls, &mut request);
    }
    let transport_error = status["error"].as_str().map(|code| match code {
        "collab_rejected" => "The host declined your join request.",
        "collab_timeout" => "The host stopped responding. Check the connection before joining again.",
        "collab_host_left" => "The host ended this collaboration session.",
        _ => "Presence traffic failed. Check the connection and restart the session.",
    });
    if let Some(error) = state.error.as_deref().or(transport_error) {
        ui.colored_label(crate::theme::tokens(world).error, error);
    }
    if let Some((method, params)) = request
        && state.last_action_frame != Some(frame)
    {
        state.last_action_frame = Some(frame);
        let handler = match method {
            "editor.collab_host" => agent::host,
            "editor.collab_join" => agent::join,
            "editor.collab_leave" => agent::leave,
            "editor.collab_jump" => agent::jump,
            "editor.collab_follow" => crate::agent_presence::collab_follow,
            "editor.collab_export_log" => coedit::agent::export_log,
            "editor.collab_edit_scope" => coedit::agent::edit_scope,
            _ => agent::jump,
        };
        state.error = handler(world, &params).err().map(|e| e.message);
    }
    world.insert_resource(state);
    controls
}

/// Leases and session-log rows the panel lists at most; the agent pages the full log.
const PANEL_ROWS: usize = 20;
/// How far back the panel looks for rows matching the author filter.
const LOG_LOOKBACK: u64 = 256;

/// The co-editing part of the panel: host key and pin lines, the edit sequence, the export toggle,
/// the lease view and the session log, each also readable through `editor.collab_participants`,
/// `editor.collab_locks` and `editor.collab_log`.
fn edit_section(
    ui: &mut egui::Ui,
    world: &World,
    status: &serde_json::Value,
    state: &mut PanelState,
    controls: &mut Vec<(String, egui::Id)>,
    request: &mut Option<(&str, serde_json::Value)>,
) {
    let participants = world
        .get_resource::<Session>()
        .map(Session::participants)
        .unwrap_or_default();
    let who = |id: u64| {
        participants
            .iter()
            .find(|p| p.id == id)
            .map_or_else(|| format!("#{id}"), |p| format!("{} ({id})", p.name))
    };
    let tint = |id: u64| {
        participants.iter().find(|p| p.id == id).map_or_else(
            || crate::theme::tokens(world).muted,
            |p| indicators::participant_color(world, p),
        )
    };
    ui.separator();
    ui.heading(tr!("ed-collab-co-editing", "Co-editing"));
    if let Some(fingerprint) = status["host_fingerprint"].as_str() {
        ui.label(tr!(
            "ed-collab-host-fingerprint",
            "Host key fingerprint: { $fingerprint }",
            fingerprint = fingerprint
        ));
    }
    if let Some(error) = status["host_key_error"].as_str() {
        ui.colored_label(
            crate::theme::tokens(world).error,
            tr!(
                "ed-collab-host-key-error",
                "Host key unavailable: { $error }",
                error = error
            ),
        );
    }
    if let Some(pin) = status["pin_state"].as_str() {
        ui.label(tr!(
            "ed-collab-pin-state",
            "Host key pin: { $state }",
            state = pin
        ));
    }
    let Some(session) = world.get_resource::<CoeditSession>() else {
        return;
    };
    let (manifest_counter, manifest_rows, export_on) = session.assets_summary();
    let (holds, step) = session.leases();
    let lease_rows: Vec<_> = holds
        .iter()
        .map(|(key, lease)| {
            let target = match key {
                coedit::leases::LeaseKey::Entity(guid) => guid.to_string(),
                coedit::leases::LeaseKey::Path(path) => path.clone(),
            };
            (target, lease.holder, lease.expires.saturating_sub(step))
        })
        .collect();
    let (epoch, seq, syncing, is_host, log_rows): (_, _, _, _, Vec<_>) = match session {
        CoeditSession::Host { host, .. } => (
            host.epoch(),
            host.sequence(),
            false,
            true,
            host.log().rev().take(LOG_LOOKBACK as usize).collect(),
        ),
        CoeditSession::Client { client, .. } => (
            client.epoch(),
            client.sequence(),
            client.syncing(),
            false,
            client.log().rev().take(LOG_LOOKBACK as usize).collect(),
        ),
    };
    ui.label(tr!(
        "ed-collab-edit-sequence",
        "Epoch { $epoch }, sequence { $seq }",
        epoch = epoch,
        seq = seq
    ));
    if syncing {
        ui.colored_label(
            crate::theme::tokens(world).warn,
            tr!("ed-collab-syncing", "Syncing with host..."),
        );
    }
    ui.label(tr!(
        "ed-collab-assets-summary",
        "Asset manifest v{ $counter } ({ $rows } files)",
        counter = manifest_counter,
        rows = manifest_rows
    ));
    if is_host {
        let mut export = export_on;
        let response = agent_parity::action_toggle(ui, &agent_parity::COLLAB_EXPORT_LOG, &mut export);
        controls.push(("Export session log".into(), response.id));
        if response.clicked() {
            *request = Some(("editor.collab_export_log", json!({ "enabled": export })));
        }
    }

    ui.label(egui::RichText::new(tr!("ed-collab-leases", "Leases ({ $n })", n = lease_rows.len())).strong());
    if lease_rows.is_empty() {
        ui.label(tr!("ed-collab-no-leases", "Nobody holds a lease."));
    }
    for (target, holder, steps) in lease_rows.iter().take(PANEL_ROWS) {
        ui.colored_label(
            tint(*holder),
            tr!(
                "ed-collab-lease-row",
                "● { $target }: { $holder }, { $steps } steps left",
                target = target,
                holder = who(*holder),
                steps = steps
            ),
        );
    }
    if lease_rows.len() > PANEL_ROWS {
        ui.label(tr!(
            "ed-collab-more-leases",
            "{ $n } more leases are not shown here.",
            n = lease_rows.len() - PANEL_ROWS
        ));
    }

    ui.label(egui::RichText::new(tr!("ed-collab-session-log", "Session log")).strong());
    let mut authors: Vec<u64> = participants.iter().map(|p| p.id).collect();
    if let Some(author) = state.log_author
        && !authors.contains(&author)
    {
        authors.push(author);
    }
    ui.horizontal_wrapped(|ui| {
        let all = tr!("ed-collab-log-all-authors", "All authors");
        let response = agent_parity::action_selectable(
            ui,
            &agent_parity::COLLAB_LOG_AUTHOR,
            &all,
            state.log_author.is_none(),
        );
        controls.push(("Log author all".into(), response.id));
        if response.clicked() {
            state.log_author = None;
        }
        for author in authors {
            let text = who(author);
            let response = agent_parity::action_selectable(
                ui,
                &agent_parity::COLLAB_LOG_AUTHOR,
                &text,
                state.log_author == Some(author),
            );
            controls.push((format!("Log author {author}"), response.id));
            if response.clicked() {
                state.log_author = Some(author);
            }
        }
    });
    let rows: Vec<_> = log_rows
        .into_iter()
        .filter(|row| state.log_author.is_none_or(|author| row.author == author))
        .collect();
    if rows.is_empty() {
        ui.label(tr!("ed-collab-log-empty", "No commits to show."));
    }
    for row in rows.iter().rev().take(PANEL_ROWS) {
        ui.colored_label(
            tint(row.author),
            tr!(
                "ed-collab-log-row",
                "#{ $seq } { $author }: { $method } ({ $outcome }, { $n } entities)",
                seq = row.seq,
                author = who(row.author),
                method = row.method,
                outcome = row.outcome,
                n = row.affected.len()
            ),
        );
    }
}

/// Visible name of one capability. Unknown names read as Observe, which is the scope that remains
/// when no extra capability is granted.
fn capability_label(name: &str) -> String {
    match name {
        "edit" => tr!("ed-collab-scope-edit", "Edit"),
        "assets_read" => tr!("ed-collab-scope-read-assets", "Read assets"),
        "assets_write" => tr!("ed-collab-scope-write-assets", "Write assets"),
        _ => tr!("ed-collab-scope-observe", "Observe"),
    }
}

/// One line listing the granted capabilities, Observe first.
fn scope_summary(caps: Vec<Capability>) -> String {
    let list = caps
        .into_iter()
        .map(|cap| capability_label(cap.name()))
        .collect::<Vec<_>>()
        .join(", ");
    tr!("ed-collab-scope-row", "Scope: { $caps }", caps = list)
}

/// The local guest's granted scope, when this editor has an edit channel.
fn guest_own_scope(world: &World) -> Option<Vec<Capability>> {
    let CoeditSession::Client { client, .. } = world.get_resource::<CoeditSession>()? else {
        return None;
    };
    Some(client.scope().to_vec())
}

fn peer_scope(world: &World, id: u64) -> Option<Vec<Capability>> {
    let CoeditSession::Host { host, .. } = world.get_resource::<CoeditSession>()? else {
        return None;
    };
    Some(host.staged_scope(id))
}

/// Host: text for the host's own row, checkboxes for everyone else. Guest: text for their own row.
fn scope_for_member(
    ui: &mut egui::Ui,
    world: &World,
    id: u64,
    name: &str,
    self_id: Option<u64>,
    controls: &mut Vec<(String, egui::Id)>,
    request: &mut Option<(&str, serde_json::Value)>,
) {
    let hosting = world
        .get_resource::<Session>()
        .is_some_and(|session| matches!(session.role, Role::Host(_)));
    if hosting {
        if id == 1 {
            // The host always holds every capability, so this row is not editable.
            ui.label(scope_summary(vec![
                Capability::Observe,
                Capability::Edit,
                Capability::AssetsRead,
                Capability::AssetsWrite,
            ]));
            return;
        }
        let Some(caps) = peer_scope(world, id) else {
            return;
        };
        scope_toggles(ui, id, name, caps, controls, request);
        return;
    }
    if Some(id) == self_id
        && let Some(caps) = guest_own_scope(world)
    {
        ui.label(scope_summary(caps));
    }
}

/// Observe stays on (it is always part of a scope), so it is a label. The three checkboxes are the
/// host's live grant and each calls `editor.collab_edit_scope` with the set that click produces.
fn scope_toggles(
    ui: &mut egui::Ui,
    id: u64,
    name: &str,
    caps: Vec<Capability>,
    controls: &mut Vec<(String, egui::Id)>,
    request: &mut Option<(&str, serde_json::Value)>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-collab-scope", "Scope"));
        ui.label(tr!("ed-collab-scope-observe", "Observe"));
        for (which, word, on) in [
            ("edit", "edit", caps.contains(&Capability::Edit)),
            ("assets_read", "read", caps.contains(&Capability::AssetsRead)),
            ("assets_write", "write", caps.contains(&Capability::AssetsWrite)),
        ] {
            ui.label(capability_label(which));
            let mut checked = on;
            let spoken = match which {
                "edit" => tr!(
                    "ed-collab-scope-edit-for",
                    "Edit for { $name } ({ $id })",
                    name = name,
                    id = id
                ),
                "assets_read" => tr!(
                    "ed-collab-scope-read-assets-for",
                    "Read assets for { $name } ({ $id })",
                    name = name,
                    id = id
                ),
                _ => tr!(
                    "ed-collab-scope-write-assets-for",
                    "Write assets for { $name } ({ $id })",
                    name = name,
                    id = id
                ),
            };
            let response =
                agent_parity::action_bare_checkbox(ui, &agent_parity::COLLAB_SCOPE, &mut checked, &spoken);
            controls.push((format!("Scope {word} {id}"), response.id));
            if response.changed() {
                let cap = match which {
                    "edit" => Capability::Edit,
                    "assets_read" => Capability::AssetsRead,
                    _ => Capability::AssetsWrite,
                };
                let mut next = caps.clone();
                next.retain(|value| *value != cap);
                if checked {
                    next.push(cap);
                }
                *request = Some((
                    "editor.collab_edit_scope",
                    json!({ "participant": id, "capabilities": next }),
                ));
            }
        }
    });
}
