// SPDX-License-Identifier: MPL-2.0
//! Transactional conflict choices, scoped persistence and deterministic group controls.
use regia_input::{
    ActionKind, BindPolicy, Binding, ConflictChoice, InputConfig, InputOverrides, InputSource, RebindSlot,
    apply_planned_bind, plan_bind,
};

fn config() -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .action("Duck", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space")))
        .binding(Binding::new("Duck", InputSource::key("KeyC")))
}
fn planned(c: &InputConfig, policy: &BindPolicy) -> regia_input::BindPlan {
    plan_bind(
        c,
        "Gameplay",
        "Jump",
        RebindSlot::KeyboardMouse,
        vec![Binding::new("Jump", InputSource::key("KeyC"))],
        policy,
    )
    .expect("plan")
}
#[test]
fn cancel_is_noop_swap_and_replace_persist() {
    for choice in [
        ConflictChoice::Cancel,
        ConflictChoice::Swap,
        ConflictChoice::Replace,
    ] {
        let mut c = config();
        let original = c.clone();
        let mut overrides = InputOverrides::default();
        let p = planned(&c, &BindPolicy::default());
        assert_eq!(p.conflicts(), &["Duck".to_string()]);
        assert!(p.can_swap());
        apply_planned_bind(&mut c, &mut overrides, &p, choice).expect("apply");
        if choice == ConflictChoice::Cancel {
            assert_eq!(c, original);
            assert_eq!(overrides, InputOverrides::default());
            continue;
        }
        let ctx = &c.contexts["Gameplay"];
        assert!(
            ctx.bindings
                .iter()
                .any(|b| b.action == "Jump" && b.input == InputSource::key("KeyC"))
        );
        assert_eq!(
            ctx.bindings.iter().filter(|b| b.action == "Duck").count(),
            usize::from(choice == ConflictChoice::Swap)
        );
        if choice == ConflictChoice::Swap {
            assert!(
                ctx.bindings
                    .iter()
                    .any(|b| b.action == "Duck" && b.input == InputSource::key("Space"))
            );
        }
        let mut reload = original;
        reload.merge_overrides(&InputOverrides::from_ron(&overrides.to_ron()).expect("roundtrip"));
        assert_eq!(reload, c);
    }
}
#[test]
fn allowed_pairs_are_symmetric_and_stale_plans_do_not_mutate() {
    let mut c = config();
    let mut policy = BindPolicy::default();
    policy.allow_overlap("Gameplay", "Duck", "Jump");
    assert!(planned(&c, &policy).conflicts().is_empty());
    let p = planned(&c, &BindPolicy::default());
    c.contexts.get_mut("Gameplay").expect("context").bindings.pop();
    let before = c.clone();
    let mut overrides = InputOverrides::default();
    assert!(apply_planned_bind(&mut c, &mut overrides, &p, ConflictChoice::Replace).is_err());
    assert_eq!(c, before);
    assert_eq!(overrides, InputOverrides::default());
}

#[test]
fn composite_replace_preserves_pad_and_shift_is_atomic_and_reversible() {
    let mut c = config()
        .action("Move", ActionKind::Axis2D)
        .binding(Binding::new(
            "Move",
            InputSource::keys2d("KeyW", "KeyS", "KeyA", "KeyD"),
        ))
        .binding(Binding::new(
            "Move",
            InputSource::gamepad_button(regia_platform::GamepadButton::South),
        ));
    let original = c.clone();
    let actions = vec!["Move".into()];
    regia_input::shift_home_row(&mut c, "Gameplay", &actions, true).expect("shift");
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.input == InputSource::keys2d("KeyE", "KeyD", "KeyS", "KeyF"))
    );
    regia_input::shift_home_row(&mut c, "Gameplay", &actions, false).expect("inverse");
    assert_eq!(c, original);
    let mut policy = BindPolicy::default();
    policy.allow_overlap("Gameplay", "Jump", "Duck");
    let p = plan_bind(
        &c,
        "Gameplay",
        "Jump",
        RebindSlot::KeyboardMouse,
        vec![Binding::new("Jump", InputSource::key("KeyW"))],
        &policy,
    )
    .expect("plan");
    assert_eq!(p.conflicts(), &["Move".to_string()]);
    assert!(!p.can_swap());
    let mut overrides = InputOverrides::default();
    assert!(apply_planned_bind(&mut c, &mut overrides, &p, ConflictChoice::Swap).is_err());
    assert_eq!(c, original);
    apply_planned_bind(&mut c, &mut overrides, &p, ConflictChoice::Replace).expect("replace");
    assert_eq!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .filter(|b| b.action == "Move")
            .count(),
        1
    );
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == "Move" && matches!(b.input, InputSource::GamepadButton(_)))
    );
    let edge = vec!["Jump".into()];
    c.contexts
        .get_mut("Gameplay")
        .expect("ctx")
        .bindings
        .push(Binding::new("Jump", InputSource::key("KeyP")));
    let before = c.clone();
    assert!(regia_input::shift_home_row(&mut c, "Gameplay", &edge, true).is_err());
    assert_eq!(c, before);
}

#[test]
fn captured_conflict_waits_for_choice_and_group_reset_preserves_other_actions() {
    use regia_app::prelude::*;
    use regia_input::{InputPlugin, InputRebinder, RebindMode};
    use regia_platform::{ButtonState, KeyboardInput};
    let mut app = App::new();
    app.add_plugins(InputPlugin::new(config()));
    app.update();
    regia_input::start_rebind_slot(
        app.world_mut(),
        "Gameplay",
        "Jump",
        RebindMode::Single,
        RebindSlot::KeyboardMouse,
    )
    .expect("start");
    app.world_mut()
        .resource_mut::<InputRebinder>()
        .confirm_conflicts(true);
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: "KeyC".into(),
        logical_key: "c".into(),
        state: ButtonState::Pressed,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
    app.update();
    assert!(app.world().resource::<InputRebinder>().planned().is_some());
    assert_eq!(*app.world().resource::<InputConfig>(), config());
    regia_input::resolve_planned_bind(app.world_mut(), ConflictChoice::Swap).expect("swap");
    assert!(app.world().resource::<InputRebinder>().planned().is_none());
    regia_input::reset_group(app.world_mut(), "Gameplay", &["Jump".into()]).expect("reset");
    let c = app.world().resource::<InputConfig>();
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == "Jump" && b.input == InputSource::key("Space"))
    );
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == "Duck" && b.input == InputSource::key("Space"))
    );
    let before = c.clone();
    assert!(
        regia_input::reset_group(app.world_mut(), "Gameplay", &["Jump".into(), "missing".into()]).is_err()
    );
    assert_eq!(*app.world().resource::<InputConfig>(), before);
}

#[test]
fn a_capture_that_cannot_be_planned_reports_plan_error_not_persist_error() {
    use regia_app::prelude::*;
    use regia_input::{InputPlugin, InputRebinder, RebindMode};
    use regia_platform::{ButtonState, KeyboardInput};
    let press = |app: &mut App, key: &str| {
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: key.into(),
            logical_key: key.to_lowercase(),
            state: ButtonState::Pressed,
            repeat: false,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
        app.world_mut().write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: key.into(),
            logical_key: key.to_lowercase(),
            state: ButtonState::Released,
            repeat: false,
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
        app.update();
    };
    let start = |app: &mut App| {
        regia_input::start_rebind_slot(
            app.world_mut(),
            "Gameplay",
            "Jump",
            RebindMode::Single,
            RebindSlot::KeyboardMouse,
        )
        .expect("start");
        app.world_mut()
            .resource_mut::<InputRebinder>()
            .confirm_conflicts(true);
    };
    let mut app = App::new();
    app.add_plugins(InputPlugin::new(config()));
    app.update();
    start(&mut app);
    // The action stops being declared while the capture runs: the conflicting capture
    // (KeyC is Duck's) cannot be planned.
    app.world_mut()
        .resource_mut::<InputConfig>()
        .actions
        .remove("Jump");
    let undeclared = app.world().resource::<InputConfig>().clone();
    press(&mut app, "KeyC");
    let rebinder = app.world().resource::<InputRebinder>();
    assert!(rebinder.planned().is_none());
    assert_eq!(rebinder.plan_error.as_deref(), Some("rebind_unknown_action"));
    assert_eq!(
        rebinder.persist_error, None,
        "nothing was bound, so nothing failed to save"
    );
    assert_eq!(*app.world().resource::<InputConfig>(), undeclared);
    // Declared again, a later conflicting capture plans: the plan error and any earlier save
    // error are cleared.
    app.world_mut().insert_resource(config());
    app.world_mut().resource_mut::<InputRebinder>().persist_error = Some("earlier save".into());
    start(&mut app);
    assert_eq!(
        app.world().resource::<InputRebinder>().plan_error,
        None,
        "a start clears it"
    );
    app.world_mut().resource_mut::<InputRebinder>().plan_error = Some("stale".into());
    press(&mut app, "KeyC");
    let rebinder = app.world().resource::<InputRebinder>();
    assert!(rebinder.planned().is_some());
    assert_eq!(rebinder.plan_error, None);
    assert_eq!(rebinder.persist_error, None);
}

#[test]
fn keyboard_choice_keeps_future_project_gamepad_defaults() {
    use regia_platform::GamepadButton;
    let mut c = config().binding(Binding::new(
        "Jump",
        InputSource::gamepad_button(GamepadButton::South),
    ));
    let p = planned(&c, &BindPolicy::default());
    let mut overrides = InputOverrides::default();
    apply_planned_bind(&mut c, &mut overrides, &p, ConflictChoice::Swap).expect("swap");
    let saved = InputOverrides::from_ron(&overrides.to_ron()).expect("roundtrip");
    assert!(!saved.slots["Gameplay"]["Jump"].contains_key(&RebindSlot::All));
    let mut next_project = config().binding(Binding::new(
        "Jump",
        InputSource::gamepad_button(GamepadButton::East),
    ));
    next_project.merge_overrides(&saved);
    assert!(
        next_project.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == "Jump" && b.input == InputSource::gamepad_button(GamepadButton::East))
    );
}

#[test]
fn multiple_conflicts_and_chords_never_guess_a_swap() {
    let mut c = config()
        .action("Third", ActionKind::Button)
        .binding(Binding::new("Third", InputSource::key("KeyC")));
    let p = planned(&c, &BindPolicy::default());
    assert_eq!(p.conflicts(), &["Duck".to_string(), "Third".to_string()]);
    assert!(!p.can_swap());
    let mut overrides = InputOverrides::default();
    apply_planned_bind(&mut c, &mut overrides, &p, ConflictChoice::Replace).expect("replace all conflicts");
    assert_eq!(c.contexts["Gameplay"].bindings.len(), 1);
    let helper = regia_input::chord_helper("Jump");
    let mut chord = Binding::new("Jump", InputSource::key("KeyC"));
    chord.triggers.push(regia_input::Trigger::Chord(helper.clone()));
    let original = config();
    let p = plan_bind(
        &original,
        "Gameplay",
        "Jump",
        RebindSlot::All,
        vec![chord, Binding::new(helper, InputSource::key("ShiftLeft"))],
        &BindPolicy::default(),
    )
    .expect("chord plan");
    assert!(
        p.conflicts().is_empty(),
        "a modified key does not conflict with a plain one"
    );
    assert!(!p.can_swap());
}

#[test]
fn group_shift_moves_generated_helpers_but_not_independent_chord_partners() {
    let mut c = config()
        .action("Partner", ActionKind::Button)
        .binding(Binding::new("Partner", InputSource::key("KeyW")));
    let mut main = Binding::new("Jump", InputSource::key("KeyQ"));
    main.triggers.push(regia_input::Trigger::Chord("Partner".into()));
    c.contexts.get_mut("Gameplay").expect("ctx").bindings.push(main);
    regia_input::shift_home_row(&mut c, "Gameplay", &["Jump".into()], true).expect("shift");
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == "Partner" && b.input == InputSource::key("KeyW"))
    );
    let helper = regia_input::chord_helper("Duck");
    c.actions.insert(helper.clone(), ActionKind::Button);
    let mut chord = Binding::new("Duck", InputSource::key("KeyC"));
    chord.triggers.push(regia_input::Trigger::Chord(helper.clone()));
    c.contexts
        .get_mut("Gameplay")
        .expect("ctx")
        .bindings
        .extend([chord, Binding::new(&helper, InputSource::key("KeyQ"))]);
    regia_input::shift_home_row(&mut c, "Gameplay", &["Duck".into()], true).expect("shift helper");
    assert!(
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .any(|b| b.action == helper && b.input == InputSource::key("KeyW"))
    );
}

/// Use on `KeyL` and Chat on `Semicolon` (the right edge of the home row), with Inspect on `KeyK`
/// and Map on `KeyH` making a chain toward Chat, and Talk and Ping already sharing `Space`.
fn row_with_a_kept_edge_key() -> InputConfig {
    InputConfig::new()
        .action("Use", ActionKind::Button)
        .action("Chat", ActionKind::Button)
        .action("Inspect", ActionKind::Button)
        .action("Map", ActionKind::Button)
        .action("Talk", ActionKind::Button)
        .action("Ping", ActionKind::Button)
        .binding(Binding::new("Use", InputSource::key("KeyL")))
        .binding(Binding::new("Chat", InputSource::key("Semicolon")))
        .binding(Binding::new("Inspect", InputSource::key("KeyK")))
        .binding(Binding::new("Map", InputSource::key("KeyH")))
        .binding(Binding::new("Talk", InputSource::key("Space")))
        .binding(Binding::new("Ping", InputSource::key("Space")))
}

#[test]
fn shift_onto_a_key_an_unshifted_action_keeps_is_refused_and_changes_nothing() {
    let mut c = row_with_a_kept_edge_key();
    let before = c.clone();
    let shift = |c: &mut InputConfig, actions: &[&str], right: bool| {
        let actions: Vec<String> = actions.iter().map(|a| a.to_string()).collect();
        regia_input::shift_home_row(c, "Gameplay", &actions, right)
    };
    // Use would land on Semicolon, which Chat keeps.
    assert_eq!(
        shift(&mut c, &["Use"], true).map_err(|e| e.0),
        Err("rebind_shift_clash")
    );
    assert_eq!(c, before);
    // The chain: Inspect would land on KeyL, which Use keeps; the whole chain still ends on Chat.
    for group in [&["Inspect", "Map"][..], &["Use", "Inspect", "Map"]] {
        assert_eq!(
            shift(&mut c, group, true).map_err(|e| e.0),
            Err("rebind_shift_clash"),
            "{group:?}"
        );
        assert_eq!(c, before, "{group:?}");
    }
    // Leftward, Use alone would land on KeyK, which Inspect keeps.
    assert_eq!(
        shift(&mut c, &["Use"], false).map_err(|e| e.0),
        Err("rebind_shift_clash")
    );
    assert_eq!(c, before);
    // Map lands on a free key, and an overlap the shift did not create (Talk and Ping on Space)
    // does not refuse it.
    shift(&mut c, &["Map", "Talk"], true).expect("free key");
    let key_of = |c: &InputConfig, action: &str| {
        c.contexts["Gameplay"]
            .bindings
            .iter()
            .find(|b| b.action == action)
            .map(|b| b.input.clone())
    };
    assert_eq!(key_of(&c, "Map"), Some(InputSource::key("KeyJ")));
    assert_eq!(key_of(&c, "Talk"), Some(InputSource::key("Space")));
    // Moving the whole chain together, Chat included, moves every key with no overlap.
    let mut c = before.clone();
    shift(&mut c, &["Use", "Chat", "Inspect", "Map"], false).expect("whole chain");
    for (action, key) in [
        ("Use", "KeyK"),
        ("Chat", "KeyL"),
        ("Inspect", "KeyJ"),
        ("Map", "KeyG"),
    ] {
        assert_eq!(key_of(&c, action), Some(InputSource::key(key)), "{action}");
    }
}

#[test]
fn home_row_shift_clashes_names_each_moved_action_and_the_action_that_keeps_the_key() {
    use regia_input::{ShiftClash, home_row_shift_clashes};
    let c = row_with_a_kept_edge_key();
    let clashes = |actions: &[&str], right: bool| {
        let actions: Vec<String> = actions.iter().map(|a| a.to_string()).collect();
        home_row_shift_clashes(&c, "Gameplay", &actions, right).expect("no edge")
    };
    let pair = |moved: &str, held_by: &str| ShiftClash {
        moved: moved.into(),
        held_by: held_by.into(),
    };
    assert_eq!(clashes(&["Use"], true), [pair("Use", "Chat")]);
    assert_eq!(clashes(&["Inspect", "Map"], true), [pair("Inspect", "Use")]);
    assert_eq!(clashes(&["Use", "Inspect", "Map"], true), [pair("Use", "Chat")]);
    assert!(clashes(&["Map"], true).is_empty());
    assert!(clashes(&["Use", "Chat", "Inspect", "Map"], false).is_empty());
    // The edge error comes first and nothing is listed.
    assert_eq!(
        home_row_shift_clashes(&c, "Gameplay", &["Chat".into()], true).map_err(|e| e.0),
        Err("rebind_shift_edge")
    );
    // A chorded binding on the kept key is a different input: Use on plain Semicolon does not
    // clash with a Ctrl+Semicolon chord.
    let mut chorded = c.clone();
    let helper = regia_input::chord_helper("Chat");
    chorded.actions.insert(helper.clone(), ActionKind::Button);
    let ctx = chorded.contexts.get_mut("Gameplay").expect("ctx");
    for b in ctx.bindings.iter_mut().filter(|b| b.action == "Chat") {
        b.triggers.push(regia_input::Trigger::Chord(helper.clone()));
    }
    ctx.bindings
        .push(Binding::new(&helper, InputSource::key("ControlLeft")));
    assert!(
        home_row_shift_clashes(&chorded, "Gameplay", &["Use".into()], true)
            .expect("no edge")
            .is_empty()
    );
}

#[test]
fn context_clashes_lists_the_pairs_plan_bind_would_refuse() {
    let c = config()
        .action("Crouch", ActionKind::Button)
        .binding(Binding::new("Crouch", InputSource::key("KeyC")))
        .binding(Binding::new("Jump", InputSource::key("KeyC")));
    let clashes = regia_input::context_clashes(&c, "Gameplay", &BindPolicy::default()).expect("context");
    let pairs: Vec<(&str, &str)> = clashes
        .iter()
        .map(|x| (x.first.as_str(), x.second.as_str()))
        .collect();
    assert_eq!(pairs, [("Crouch", "Duck"), ("Crouch", "Jump"), ("Duck", "Jump")]);
    assert_eq!(clashes[0].first_input, InputSource::key("KeyC"));
    // The rebind planner reports the same partner for a KeyC bind of Jump.
    assert_eq!(
        planned(&config(), &BindPolicy::default()).conflicts(),
        &["Duck".to_string()]
    );
    let mut policy = BindPolicy::default();
    policy.allow_overlap("Gameplay", "Jump", "Duck");
    let allowed = regia_input::context_clashes(&c, "Gameplay", &policy).expect("context");
    assert_eq!(allowed.len(), 2);
    assert!(allowed.iter().all(|x| !(x.first == "Duck" && x.second == "Jump")));
    assert!(regia_input::context_clashes(&c, "Menu", &policy).is_err());
}
