// SPDX-License-Identifier: MPL-2.0
//! A keyboard walk through the editor shell as a screen-reader user makes it (ADR-13109,
//! KI-AU-011): Tab from the window's first stop until focus comes back around, reading what the
//! reader says at every stop from the speech log (`a11y_reader::ReaderLog`).

use super::*;
use crate::a11y_reader::{ReaderLog, ReaderStop, role_words};

/// The most Tab presses a walk takes before it reports that focus never came back around.
const WALK_CAP: usize = 600;

/// One Tab (Shift+Tab with `back`), pressed and released in the same frame: egui keeps a pressed
/// key down until its release arrives.
fn tab(back: bool) -> Vec<egui::Event> {
    let modifiers = if back {
        egui::Modifiers::SHIFT
    } else {
        egui::Modifiers::NONE
    };
    [true, false]
        .into_iter()
        .map(|pressed| egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        })
        .collect()
}

/// The stop focus is on now.
fn current(h: &Harness) -> Option<ReaderStop> {
    h.app
        .world()
        .get_resource::<ReaderLog>()
        .and_then(ReaderLog::current)
        .cloned()
}

/// The walk: the stops from the first Tab until focus returns to the first stop (or the cap).
struct Walk {
    stops: Vec<ReaderStop>,
    wrapped: bool,
    stuck: Vec<String>,
}

fn walk(h: &mut Harness, back: bool) -> Walk {
    let mut stops: Vec<ReaderStop> = Vec::new();
    let mut stuck = Vec::new();
    let mut wrapped = false;
    for _ in 0..WALK_CAP {
        let before = current(h).map(|s| s.seq);
        h.frame_with(tab(back));
        h.frame();
        let Some(stop) = current(h) else { continue };
        if Some(stop.seq) == before {
            stuck.push(format!("Tab did not move focus off {:?}", stop.says));
            if stuck.len() > 3 {
                break;
            }
            continue;
        }
        if stops.first().is_some_and(|first| first.node == stop.node) {
            wrapped = true;
            break;
        }
        stops.push(stop);
    }
    Walk {
        stops,
        wrapped,
        stuck,
    }
}

/// What a reader user would report about `walk`'s stops: a stop with no spoken name, a role the
/// reader does not voice, a stop outside every named pane or toolbar, two stops that sound the
/// same in one place.
fn findings(walk: &Walk) -> Vec<String> {
    let mut out = walk.stuck.clone();
    if !walk.wrapped {
        out.push(format!("focus did not come back around within {WALK_CAP} Tabs"));
    }
    let mut heard: std::collections::HashMap<(Vec<String>, String), usize> = Default::default();
    for stop in &walk.stops {
        if !spoken(&stop.name) {
            out.push(format!(
                "stop {} ({}) has no spoken name: {:?}",
                stop.seq, stop.role, stop.says
            ));
        }
        let role = role_from_debug(&stop.role);
        if role.is_some_and(|r| role_words(r).is_none()) {
            out.push(format!(
                "stop {} has a role a reader does not voice ({}): {:?}",
                stop.seq, stop.role, stop.says
            ));
        }
        let says = stop.says.rsplit(". ").next().unwrap_or_default().to_owned();
        *heard.entry((stop.within.clone(), says)).or_default() += 1;
    }
    for ((place, says), count) in heard {
        if count > 1 && spoken(&says) {
            out.push(format!("{count} stops in {place:?} sound the same: {says:?}"));
        }
    }
    out.sort();
    out
}

/// The AccessKit role whose Debug name is `name` (the roles a focus stop can have).
fn role_from_debug(name: &str) -> Option<Role> {
    [
        Role::Unknown,
        Role::GenericContainer,
        Role::Label,
        Role::Button,
        Role::CheckBox,
        Role::TextInput,
        Role::SpinButton,
        Role::Slider,
        Role::ComboBox,
        Role::Tab,
        Role::MenuItem,
        Role::Canvas,
        Role::ListItem,
        Role::Image,
    ]
    .into_iter()
    .find(|r| format!("{r:?}") == name)
}

fn print(walk: &Walk) {
    for stop in &walk.stops {
        eprintln!(
            "{:>4} {:<14} [{}] {}",
            stop.seq,
            stop.role,
            stop.within.join(" > "),
            stop.says
        );
    }
}

/// A11-01: Tab reaches every control of the default shell, each stop has a name a reader speaks
/// and a role it voices, the panes announce themselves as focus enters them, and focus comes back
/// around to the first stop with no trap.
#[test]
fn a11y_reader_tab_walk_speaks_every_stop_of_the_shell() {
    let mut h = Harness::new("reader-walk");
    h.frames(3);
    let walk = walk(&mut h, false);
    print(&walk);
    let found = findings(&walk);
    assert!(found.is_empty(), "reader walk findings:\n{}", found.join("\n"));
    let says: Vec<&str> = walk.stops.iter().map(|s| s.says.as_str()).collect();
    for expected in [
        "Play toolbar, tool bar",
        "Outliner, pane",
        "Inspector, pane",
        "Content, pane",
        "translation x, spin button",
    ] {
        assert!(
            says.iter().any(|s| s.contains(expected)),
            "the walk never says {expected:?}; it says:\n{}",
            says.join("\n")
        );
    }
}

/// A11-01: Shift+Tab walks the same stops in reverse order.
#[test]
fn a11y_reader_shift_tab_walks_the_same_stops_backwards() {
    let mut h = Harness::new("reader-walk-back");
    h.frames(3);
    let forward = walk(&mut h, false);
    let mut h = Harness::new("reader-walk-back-2");
    h.frames(3);
    let back = walk(&mut h, true);
    let mut forward_nodes: Vec<String> = forward.stops.iter().map(|s| s.name.clone()).collect();
    let mut back_nodes: Vec<String> = back.stops.iter().map(|s| s.name.clone()).collect();
    assert!(back.wrapped, "Shift+Tab never came back around");
    forward_nodes.sort();
    back_nodes.sort();
    assert_eq!(
        forward_nodes, back_nodes,
        "Tab and Shift+Tab reach different stops"
    );
    assert!(forward.wrapped, "Tab never came back around");
    let key = |stop: &ReaderStop| (stop.within.clone(), stop.name.clone(), stop.role.clone());
    let mut reversed: Vec<_> = forward.stops.iter().map(key).rev().collect();
    let back_order: Vec<_> = back.stops.iter().map(key).collect();
    let start = reversed
        .iter()
        .position(|stop| Some(stop) == back_order.first())
        .expect("Shift+Tab starts on a stop in the forward walk");
    reversed.rotate_left(start);
    assert_eq!(reversed, back_order, "Shift+Tab must reverse the focus order");
}

/// The announcement a reader makes for each kind of node: name, role words, value, states.
#[test]
fn a11y_reader_announces_name_role_value_and_state() {
    use egui::accesskit::{Node, Toggled};
    let none = |_| None;
    let mut spin = Node::new(Role::SpinButton);
    spin.set_label("translation x");
    spin.set_numeric_value(2.5);
    assert_eq!(
        crate::a11y_reader::announce(&spin, none),
        "translation x, spin button, 2.5"
    );
    let mut check = Node::new(Role::CheckBox);
    check.set_label("on");
    check.set_toggled(Toggled::False);
    assert_eq!(
        crate::a11y_reader::announce(&check, none),
        "on, check box, not checked"
    );
    let mut field = Node::new(Role::TextInput);
    field.set_label("Search the Outliner");
    assert_eq!(
        crate::a11y_reader::announce(&field, none),
        "Search the Outliner, edit text, blank"
    );
    let mut toggle = Node::new(Role::Button);
    toggle.set_label("Snap");
    toggle.set_toggled(Toggled::True);
    toggle.set_disabled();
    assert_eq!(
        crate::a11y_reader::announce(&toggle, none),
        "Snap, button, pressed, unavailable"
    );
    let mut tab = Node::new(Role::Tab);
    tab.set_label("Inspector");
    tab.set_selected(true);
    assert_eq!(
        crate::a11y_reader::announce(&tab, none),
        "Inspector, tab, selected"
    );
    let mut label = Node::new(Role::Label);
    label.set_value("::");
    assert_eq!(crate::a11y_reader::announce(&label, none), "::");
}

/// A description set on the node is spoken after the states.
#[test]
fn a11_reader_announces_a_description_after_the_states() {
    let mut spin = egui::accesskit::Node::new(Role::SpinButton);
    spin.set_label("power");
    spin.set_numeric_value(1.0);
    spin.set_description("How strong the gadget is.");
    assert_eq!(
        crate::a11y_reader::announce(&spin, |_| None),
        "power, spin button, 1, How strong the gadget is."
    );
    let mut bare = egui::accesskit::Node::new(Role::Button);
    bare.set_label("shadows");
    bare.set_description("  ");
    assert_eq!(
        crate::a11y_reader::announce(&bare, |_| None),
        "shadows, button",
        "a blank description is not spoken"
    );
}

/// Password content and its emptiness do not enter a modeled announcement.
#[test]
fn a11y_reader_password_announcements_are_protected() {
    for value in [Some("fake-password-for-reader-test"), Some(""), None] {
        let mut node = egui::accesskit::Node::new(Role::PasswordInput);
        node.set_label("Password");
        if let Some(value) = value {
            node.set_value(value);
        }
        assert_eq!(
            crate::a11y_reader::announce(&node, |_| None),
            "Password, edit text, protected",
            "password values must stay protected"
        );
    }
}

fn password_fixture() -> World {
    use egui::accesskit::{Node, Tree};
    let mut world = World::new();
    let state = EditorA11y::default();
    let bridge = state.bridge().clone();
    world.insert_resource(state);
    let mut root = Node::new(Role::Window);
    root.set_label("Reader test");
    root.set_children(vec![NodeId(2)]);
    let mut password = Node::new(Role::PasswordInput);
    password.set_label("Password");
    password.set_value("fake-password-for-reader-test");
    password.set_numeric_value(1234.0);
    password.add_action(Action::Focus);
    bridge
        .push_update(TreeUpdate {
            nodes: vec![(NodeId(1), root), (NodeId(2), password)],
            tree: Some(Tree::new(NodeId(1))),
            tree_id: TreeId::ROOT,
            focus: NodeId(2),
        })
        .expect("valid password tree");
    crate::a11y_reader::observe(&mut world, &bridge, 1);
    world
}

/// The retained speech log and its agent response do not copy a password from the input tree.
#[test]
fn a11y_reader_password_values_never_enter_the_agent_log() {
    let mut world = password_fixture();
    let result = call(&mut world, "editor.a11y_speech", json!({})).expect("speech");
    assert!(
        !result.to_string().contains("fake-password-for-reader-test"),
        "password values must stay protected"
    );
    assert_eq!(result["focus"]["says"], json!("Password, edit text, protected"));
    let log = world.resource::<ReaderLog>();
    assert_eq!(
        log.current().expect("password stop").says,
        "Password, edit text, protected"
    );
}

/// Direct tree reads also withhold protected text and numeric values.
#[test]
fn a11y_reader_password_tree_values_are_protected() {
    let mut world = password_fixture();
    let result = call(&mut world, "editor.a11y_tree", json!({})).expect("tree");
    assert!(
        !result.to_string().contains("fake-password-for-reader-test"),
        "password values must stay protected"
    );
    let password = result["nodes"]
        .as_array()
        .expect("nodes")
        .iter()
        .find(|node| node["id"] == json!(2))
        .expect("password node");
    assert_eq!(password["value"], Value::Null);
    assert_eq!(password["numeric_value"], Value::Null);
}

/// `editor.a11y_speech` answers the stops since `since` and refuses a since that is not a whole
/// number.
#[test]
fn a11y_reader_agent_reads_the_speech_log() {
    let mut h = Harness::new("reader-speech");
    h.frames(3);
    h.frame_with(tab(false));
    h.frame();
    h.frame_with(tab(false));
    h.frame();
    let world = h.app.world_mut();
    let all = call(world, "editor.a11y_speech", json!({})).expect("speech");
    let entries = all["entries"].as_array().expect("entries");
    assert!(entries.len() >= 2, "two Tabs give two stops: {all}");
    assert_eq!(all["dropped"], json!(false));
    let next = all["next"].as_u64().expect("next");
    let none = call(world, "editor.a11y_speech", json!({ "since": next })).expect("speech");
    assert_eq!(none["entries"], json!([]), "no stop since the last answer");
    assert_eq!(none["focus"], all["focus"]);
    let err = call(world, "editor.a11y_speech", json!({ "since": -1 })).expect_err("negative since");
    assert!(err.contains("invalid_since"), "{err}");
    let err = call(world, "editor.a11y_speech", json!({ "since": "x" })).expect_err("string since");
    assert!(err.contains("invalid_since"), "{err}");
}

/// A client that misses more than one log's worth of stops sees the loss, can resume from a kept
/// sequence number, and sees no new stop while focus stays still.
#[test]
fn a11y_reader_agent_reports_evicted_stops() {
    let mut h = Harness::new("reader-speech-eviction");
    h.frames(3);
    for _ in 0..crate::a11y_reader::LOG_CAPACITY + 8 {
        h.frame_with(tab(false));
        h.frame();
    }
    let world = h.app.world_mut();
    let all = call(world, "editor.a11y_speech", json!({})).expect("speech");
    let entries = all["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), crate::a11y_reader::LOG_CAPACITY);
    assert_eq!(all["dropped"], json!(true), "old stops were evicted");
    let oldest = entries[0]["seq"].as_u64().expect("oldest sequence");
    assert!(oldest > 0);
    for (offset, entry) in entries.iter().enumerate() {
        assert_eq!(entry["seq"], json!(oldest + offset as u64));
    }
    assert_eq!(entries.last(), Some(&all["focus"]));
    let since = entries[entries.len() / 2]["seq"]
        .as_u64()
        .expect("resume sequence");
    let resumed = call(world, "editor.a11y_speech", json!({ "since": since })).expect("speech");
    assert_eq!(resumed["dropped"], json!(false));
    assert_eq!(resumed["entries"], json!(&entries[entries.len() / 2..]));
    let next = all["next"].as_u64().expect("next sequence");
    h.frames(3);
    let idle = call(h.app.world_mut(), "editor.a11y_speech", json!({ "since": next })).expect("speech");
    assert_eq!(idle["entries"], json!([]));
    assert_eq!(idle["next"], all["next"]);
    assert_eq!(idle["focus"], all["focus"]);
}

/// A11-01: the dock's own controls are named after their tab group by where they sit, so the same
/// control of two groups sounds different; a drag-only node outside a tab bar keeps no name.
#[test]
fn a11y_reader_dock_controls_are_named_by_their_group() {
    use crate::workspaces::GroupChrome;
    use egui::accesskit::{Node, NodeId, Tree, TreeId, TreeUpdate};
    let rect =
        |x0: f32, y0: f32, x1: f32, y1: f32| egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1));
    let group = |rect: egui::Rect, name: &str| GroupChrome {
        surface: 0,
        rect,
        bar: egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 24.0)),
        name: name.to_owned(),
    };
    let groups = [
        group(rect(0.0, 0.0, 200.0, 400.0), "Outliner"),
        group(rect(202.0, 0.0, 600.0, 400.0), "Viewport"),
    ];
    // (bounds, takes clicks, the name it gets, the role it gets)
    let cases = [
        (
            rect(200.0, 0.0, 202.0, 400.0),
            true,
            Some("Resize Outliner and Viewport"),
            Role::Splitter,
        ),
        (
            rect(0.0, 2.0, 20.0, 22.0),
            true,
            Some("Collapse the Outliner tab group"),
            Role::Button,
        ),
        (
            rect(202.0, 2.0, 222.0, 22.0),
            true,
            Some("Collapse the Viewport tab group"),
            Role::Button,
        ),
        (
            rect(580.0, 2.0, 600.0, 22.0),
            true,
            Some("Close every tab in the Viewport tab group"),
            Role::Button,
        ),
        (
            rect(0.0, 24.0, 200.0, 31.5),
            true,
            Some("Scroll the Outliner tabs"),
            Role::ScrollBar,
        ),
        (
            rect(10.0, 24.0, 60.0, 31.5),
            false,
            Some("Drag to scroll the Outliner tabs"),
            Role::ScrollBar,
        ),
        (
            rect(400.0, 100.0, 402.0, 300.0),
            true,
            Some("Resize the Viewport sections"),
            Role::Splitter,
        ),
        (rect(400.0, 100.0, 402.0, 300.0), false, None, Role::Unknown),
    ];
    let nodes = cases
        .iter()
        .zip(1u64..)
        .map(|((bounds, click, _, _), id)| {
            let mut node = Node::new(Role::Unknown);
            node.add_action(Action::Focus);
            if *click {
                node.add_action(Action::Click);
            }
            node.set_bounds(egui::accesskit::Rect {
                x0: f64::from(bounds.min.x),
                y0: f64::from(bounds.min.y),
                x1: f64::from(bounds.max.x),
                y1: f64::from(bounds.max.y),
            });
            (NodeId(id), node)
        })
        .collect();
    let mut update = TreeUpdate {
        nodes,
        tree: Some(Tree::new(NodeId(1))),
        tree_id: TreeId::ROOT,
        focus: NodeId(1),
    };
    crate::a11y_bridge::bridge::name_dock_chrome(&mut update, &groups);
    for ((_, node), (_, _, name, role)) in update.nodes.iter().zip(&cases) {
        assert_eq!(node.label(), *name);
        assert_eq!(node.role(), *role, "{name:?}");
    }
}
