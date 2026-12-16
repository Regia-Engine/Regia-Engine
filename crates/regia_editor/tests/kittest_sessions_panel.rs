// SPDX-License-Identifier: MPL-2.0
//! Sessions panel through AccessKit (`egui_kittest`, ADR-15242).
//!
//! Draws the panel at 100 % and 200 % interface scale, finds each control by the name a screen
//! reader speaks, and checks the four groups, a refused address, and a disabled Tracy hand-off.

use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use regia_ecs::prelude::*;
use regia_editor::remote_sessions::{
    BuildKind, InstanceOrigin, InstanceReport, InstanceState, LOST_AFTER_MS, RemoteSessions, SessionGroup,
};
use regia_editor::sessions_panel;

struct PanelState {
    world: World,
}

fn report(id: &str, session: &str, name: &str, user: &str, origin: InstanceOrigin) -> InstanceReport {
    InstanceReport {
        instance_id: id.to_owned(),
        session_id: session.to_owned(),
        name: name.to_owned(),
        project_name: String::new(),
        build_kind: BuildKind::Dev,
        platform: "linux".into(),
        device_name: "desk".into(),
        host_user: user.to_owned(),
        level: String::new(),
        uptime_ms: 1,
        tracy: false,
        tracy_port: None,
        address: format!("127.0.0.1:{id}"),
        token: None,
        origin,
    }
}

fn seeded() -> World {
    let mut world = World::new();
    let mut sessions = RemoteSessions::default();
    let local = sessions.local_user().to_owned();
    sessions.add_manual_address("8.8.8.8:1", None, Some("Bad address".into()), 0);
    sessions.record_instance(
        report(
            "stale-1",
            "stale-1",
            "Stale play",
            &local,
            InstanceOrigin::Launched,
        ),
        0,
    );
    sessions.record_instance(
        report("desk-1", "desk-1", "Desk play", &local, InstanceOrigin::Launched),
        LOST_AFTER_MS,
    );
    sessions.record_instance(
        report(
            "mine-1",
            "mine-session",
            "My remote",
            &local,
            InstanceOrigin::Discovered,
        ),
        LOST_AFTER_MS,
    );
    sessions.record_instance(
        report(
            "other-1",
            "other-session",
            "Other remote",
            "other-user",
            InstanceOrigin::Discovered,
        ),
        LOST_AFTER_MS,
    );
    sessions.tick(LOST_AFTER_MS);
    assert_eq!(
        sessions.instance("stale-1").map(|row| row.state),
        Some(InstanceState::Lost)
    );
    assert_eq!(
        sessions.instance("desk-1").map(|row| row.state),
        Some(InstanceState::Live)
    );
    assert!(!sessions.sessions_in_group(SessionGroup::ThisEditor).is_empty());
    assert!(
        !sessions
            .sessions_in_group(SessionGroup::MyOtherLaunches)
            .is_empty()
    );
    assert!(!sessions.sessions_in_group(SessionGroup::OtherUsers).is_empty());
    assert!(!sessions.sessions_in_group(SessionGroup::Standalone).is_empty());
    world.insert_resource(sessions);
    world
}

fn harness(scale: f32) -> Harness<'static, PanelState> {
    Harness::builder().with_pixels_per_point(scale).build_ui_state(
        |ui, state: &mut PanelState| {
            sessions_panel::show(ui, &mut state.world);
        },
        PanelState { world: seeded() },
    )
}

fn sessions_panel_names_groups_keeps_a_bad_address_and_disables_tracy(scale: f32) {
    let mut harness = harness(scale);
    for label in [
        "This editor",
        "My other launches",
        "Other users",
        "Standalone",
        "LAN discovery",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "missing {label} at {scale}"
        );
    }
    assert!(harness.query_by_label("Desk play").is_some());
    assert!(harness.query_by_label("Stale play").is_some());
    assert!(harness.query_by_label("My remote").is_some());
    assert!(harness.query_by_label("Other remote").is_some());
    assert!(harness.query_by_label("Bad address").is_some());
    assert!(
        harness
            .query_by_label("`8.8.8.8:1` is not a private LAN or loopback address")
            .is_some(),
        "the refused address stays listed"
    );
    let open = harness.get_by_label("Open in Tracy");
    assert!(open.accesskit_node().is_disabled(), "Tracy is off for these rows");
    assert!(
        harness
            .query_by_label("build without Tracy; relaunch with Profiling: Tracy")
            .is_some()
    );

    harness.get_by_label("Desk play").click();
    harness.run();
    let selected = harness
        .state()
        .world
        .resource::<RemoteSessions>()
        .selected_ids()
        .to_vec();
    assert_eq!(selected, vec!["desk-1".to_owned()]);
    assert!(
        harness
            .get_by_label("Open in Tracy")
            .accesskit_node()
            .is_disabled(),
        "a build without Tracy stays disabled after selection"
    );
}

#[test]
fn sessions_panel_at_100_percent() {
    sessions_panel_names_groups_keeps_a_bad_address_and_disables_tracy(1.0);
}

#[test]
fn sessions_panel_at_200_percent() {
    sessions_panel_names_groups_keeps_a_bad_address_and_disables_tracy(2.0);
}
