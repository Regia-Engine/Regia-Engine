// SPDX-License-Identifier: MPL-2.0
//! Regressions for editor target size, named chrome, rotation names, floating rename,
//! undo feedback and curve extrapolation pickers.

use std::path::Path;

use regia_ecs::prelude::*;

fn screen(events: Vec<egui::Event>) -> egui::RawInput {
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 1400.0),
        )),
        events,
        ..Default::default()
    }
}

fn texts(update: &egui::accesskit::TreeUpdate) -> Vec<String> {
    update
        .nodes
        .iter()
        .flat_map(|(_, node)| [node.label(), node.value()])
        .flatten()
        .map(str::to_owned)
        .collect()
}

fn node_center(update: &egui::accesskit::TreeUpdate, label: &str) -> Option<egui::Pos2> {
    update.nodes.iter().find_map(|(_, node)| {
        let text = node.label().or_else(|| node.value())?;
        if text != label {
            return None;
        }
        let bounds = node.bounds()?;
        Some(egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        ))
    })
}

fn node_height(update: &egui::accesskit::TreeUpdate, label: &str) -> Option<f32> {
    update.nodes.iter().find_map(|(_, node)| {
        let text = node.label().or_else(|| node.value())?;
        if text != label {
            return None;
        }
        let bounds = node.bounds()?;
        Some((bounds.y1 - bounds.y0) as f32)
    })
}

fn press(pos: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

fn key_down(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// Code outside comments, string literals and char literals, split on `;`.
fn code_statements(source: &str) -> Vec<String> {
    let chars: Vec<char> = source.chars().collect();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        if c == 'r' && matches!(next, Some('#') | Some('"')) {
            let mut hashes = 0;
            let mut j = i + 1;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                j += 1;
                while j < chars.len() {
                    if chars[j] == '"' {
                        let mut k = 0;
                        while k < hashes && chars.get(j + 1 + k) == Some(&'#') {
                            k += 1;
                        }
                        if k == hashes {
                            j += 1 + hashes;
                            break;
                        }
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
        }
        // A quote inside `'"'` is a char, not the start of a string. Lifetimes (`'static`) do not match.
        if c == '\'' || (c == 'b' && next == Some('\'')) {
            let mut k = if c == '\'' { i + 1 } else { i + 2 };
            if chars.get(k) == Some(&'\\') {
                k += 2;
                if chars.get(k - 1) == Some(&'u') {
                    while chars.get(k).is_some_and(|ch| *ch != '}') {
                        k += 1;
                    }
                    k += 1;
                }
            } else if chars.get(k).is_some() {
                k += 1;
            }
            if chars.get(k) == Some(&'\'') {
                i = k + 1;
                continue;
            }
        }
        if c == '"' || (c == 'b' && next == Some('"')) {
            if c == 'b' {
                i += 1;
            }
            i += 1;
            while i < chars.len() {
                match chars[i] {
                    '\\' => i += 2,
                    '"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        if c == ';' {
            out.push(std::mem::take(&mut buf));
            i += 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    if !buf.trim().is_empty() {
        out.push(buf);
    }
    out
}

fn short_controls_in(source: &str) -> Vec<String> {
    let mut hits = Vec::new();
    for statement in code_statements(source) {
        let compact: String = statement.split_whitespace().collect::<Vec<_>>().join(" ");
        if compact.contains(".small_button(") {
            hits.push(format!("small_button: {compact}"));
        }
        if compact.contains("text_edit_singleline(") {
            hits.push(format!("text_edit_singleline: {compact}"));
        }
        if compact.contains("TextEdit::singleline(") && !compact.contains(".min_size(") {
            hits.push(format!("TextEdit::singleline without min_size: {compact}"));
        }
        let tone = compact.contains("theme::tone(") || compact.contains("crate::theme::tone(");
        if compact.contains("colored_label(") && tone {
            hits.push(format!("status colored_label without a tone glyph: {compact}"));
        }
    }
    hits
}

fn editor_sources() -> Vec<std::path::PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => panic!("read {}: {err}", dir.display()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => panic!("dir entry: {err}"),
            };
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    out.sort();
    out
}

fn target_floor(ui: &egui::Ui) -> f32 {
    ui.spacing()
        .interact_size
        .y
        .max(crate::brand_motion::MIN_TARGET_POINTS)
}

#[test]
fn kib_editor_accessible_controls_scanner_sees_a_short_call() {
    let hit = short_controls_in("fn f(ui: &mut egui::Ui) { ui.small_button(\"x\"); }");
    assert_eq!(hit.len(), 1, "{hit:?}");
    let quoted = short_controls_in("fn f() { let _ = \".small_button(\"; }");
    assert!(quoted.is_empty(), "{quoted:?}");
    let char_quote = short_controls_in("fn f(ui: &mut egui::Ui) { let _ = ['\"']; ui.small_button(\"x\"); }");
    assert_eq!(char_quote.len(), 1, "{char_quote:?}");
    let bare = short_controls_in("fn f(text: &mut String) { TextEdit::singleline(text); }");
    assert_eq!(bare.len(), 1, "{bare:?}");
    let floored = short_controls_in(
        "fn f(text: &mut String) { TextEdit::singleline(text).min_size(egui::Vec2::ZERO); }",
    );
    assert!(floored.is_empty(), "{floored:?}");
    let tone = short_controls_in(
        "fn f(ui: &mut egui::Ui) { ui.colored_label(theme::tone(ui.ctx(), tone, legacy), \"Saved\"); }",
    );
    assert_eq!(tone.len(), 1, "{tone:?}");
}

#[test]
fn kib_editor_accessible_controls_source_inventory_has_no_short_controls() {
    let mut hits = Vec::new();
    for path in editor_sources() {
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(err) => panic!("read {}: {err}", path.display()),
        };
        let relative = path
            .strip_prefix(Path::new(env!("CARGO_MANIFEST_DIR")).join("src"))
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| path.display().to_string());
        for hit in short_controls_in(&source) {
            hits.push(format!("{relative}: {hit}"));
        }
    }
    assert!(
        hits.is_empty(),
        "{} editor controls still miss the target height or a tone glyph; first: {:?}",
        hits.len(),
        hits.iter().take(8).collect::<Vec<_>>()
    );
}

fn widget_height(
    density: crate::brand_motion::Density,
    draw: impl FnOnce(&mut egui::Ui) -> f32,
) -> (f32, f32) {
    let ctx = egui::Context::default();
    let settings = crate::brand_motion::MotionSettings {
        density,
        ..crate::brand_motion::MotionSettings::default()
    };
    crate::brand_motion::apply_style(&ctx, settings);
    let mut height = 0.0;
    let mut floor = 0.0;
    // `run_ui` is `FnMut`, so the one-shot probe is taken from a cell inside the pass.
    let slot = std::cell::RefCell::new(Some(draw));
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| {
        floor = target_floor(ui);
        ui.allocate_ui_with_layout(
            egui::vec2(40.0, 200.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(40.0);
                let draw = slot.borrow_mut().take().expect("the height probe draws once");
                height = draw(ui);
            },
        );
    });
    output.textures_delta.clear();
    (height, floor)
}

#[test]
fn kib_editor_accessible_controls_glyph_button_keeps_the_target_height_when_narrow() {
    for density in [
        crate::brand_motion::Density::Compact,
        crate::brand_motion::Density::Comfortable,
    ] {
        let (height, floor) = widget_height(density, |ui| {
            crate::a11y_audit::glyph_button(ui, "x", "Close").rect.height()
        });
        assert!(
            height + 0.5 >= floor,
            "{density:?}: glyph button height {height} is under the {floor} point floor on a 40-point row"
        );
    }
}

#[test]
fn kib_editor_accessible_controls_name_field_keeps_the_target_height_when_narrow() {
    let mut world = World::new();
    let entity = world.spawn(regia_scene::prelude::Name::new("Lamp")).id();
    let ctx = egui::Context::default();
    crate::brand_motion::apply_style(&ctx, crate::brand_motion::MotionSettings::default());
    ctx.enable_accesskit();
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| {
        ui.set_max_width(40.0);
        egui::Window::new("Pinned")
            .fixed_pos(egui::pos2(8.0, 8.0))
            .show(ui.ctx(), |ui| {
                ui.set_max_width(40.0);
                crate::inspector::rename::name_field(ui, &mut world, entity, true);
            });
    });
    output.textures_delta.clear();
    let tree = output
        .platform_output
        .accesskit_update
        .unwrap_or_else(|| panic!("accesskit is on"));
    let height = node_height(&tree, "Entity name").unwrap_or(0.0);
    let floor = crate::brand_motion::MIN_TARGET_POINTS;
    assert!(
        height + 0.5 >= floor,
        "name field height {height} is under {floor}; labels {:?}",
        texts(&tree)
    );
}

#[test]
fn kib_editor_accessible_controls_floating_inspector_f2_focuses_and_selects_the_name() {
    let mut world = World::new();
    let entity = world.spawn(regia_scene::prelude::Name::new("Lamp")).id();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let draw = |ui: &mut egui::Ui, world: &mut World| {
        egui::Window::new("Pinned Inspector")
            .fixed_pos(egui::pos2(40.0, 40.0))
            .show(ui.ctx(), |ui| {
                crate::inspector::rename::name_field(ui, world, entity, true);
            });
    };
    let mut first = ctx.run_ui(screen(Vec::new()), |ui| draw(ui, &mut world));
    first.textures_delta.clear();
    let tree = first
        .platform_output
        .accesskit_update
        .unwrap_or_else(|| panic!("accesskit is on"));
    let at = node_center(&tree, "Entity name")
        .unwrap_or_else(|| panic!("no Entity name field: {:?}", texts(&tree)));
    let id = crate::inspector::rename::field_id(&world, entity, true);
    // A window's first frame is egui's sizing pass, and hit testing skips the window until the next
    // frame ends. The pointer moves in a frame of its own, so F2 meets a window that can be hit.
    let away = egui::pos2(890.0, 1390.0);
    for (pointer, focuses) in [(away, false), (at, true)] {
        for events in [
            vec![egui::Event::PointerMoved(pointer)],
            vec![key_down(egui::Key::F2)],
        ] {
            let mut output = ctx.run_ui(screen(events), |ui| draw(ui, &mut world));
            output.textures_delta.clear();
        }
        if !focuses {
            assert!(
                !ctx.memory(|memory| memory.has_focus(id)),
                "F2 with the pointer outside the floating Inspector must leave its name field alone"
            );
        }
    }
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "F2 on a focused floating Inspector must focus the name field"
    );
    let state = egui::text_edit::TextEditState::load(&ctx, id)
        .unwrap_or_else(|| panic!("the name field has no edit state"));
    let range = state
        .cursor
        .char_range()
        .unwrap_or_else(|| panic!("F2 must select the name"));
    let (start, end) = (range.primary.index.0, range.secondary.index.0);
    let (lo, hi) = (start.min(end), start.max(end));
    assert_eq!((lo, hi), (0, "Lamp".chars().count()));
}

fn rotation_labels(display: crate::inspector::options::QuatDisplay) -> Vec<String> {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let registry = regia_ecs::reflect::TypeRegistry::new();
    let mut context = crate::inspector::InspectorContext::new("rotation");
    let mut value = glam::Quat::IDENTITY;
    let options = crate::inspector::options::QuatOptions { display };
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| {
        let env = crate::inspector::InspectorUi::new(&registry, &mut context);
        let _ = crate::inspector::impls::quat_ui(&mut value, ui, &options, ui.id(), env);
    });
    output.textures_delta.clear();
    let tree = output
        .platform_output
        .accesskit_update
        .unwrap_or_else(|| panic!("accesskit is on"));
    texts(&tree)
}

#[test]
fn kib_editor_accessible_controls_rotation_drags_are_named_past_their_prefix() {
    let yaw = rotation_labels(crate::inspector::options::QuatDisplay::YawPitchRoll);
    for spoken in ["rotation yaw", "rotation pitch", "rotation roll"] {
        assert!(
            yaw.iter().any(|label| label == spoken),
            "missing {spoken} in {yaw:?}"
        );
    }
    let axis = rotation_labels(crate::inspector::options::QuatDisplay::AxisAngle);
    for spoken in [
        "rotation axis x",
        "rotation axis y",
        "rotation axis z",
        "rotation angle",
    ] {
        assert!(
            axis.iter().any(|label| label == spoken),
            "missing {spoken} in {axis:?}"
        );
    }
    let previous = crate::l10n::language();
    crate::l10n::with(|state| {
        state.set_language("ar");
    });
    if crate::l10n::mirrored() {
        let mirrored = rotation_labels(crate::inspector::options::QuatDisplay::YawPitchRoll);
        assert!(
            mirrored.iter().any(|label| label == "rotation yaw"),
            "a mirrored row still names the drag: {mirrored:?}"
        );
    }
    crate::l10n::with(|state| {
        state.set_language(&previous);
    });
}

#[test]
fn kib_editor_accessible_controls_same_named_key_rows_stay_keyboard_selectable() {
    let ctx = egui::Context::default();
    let mut keys = crate::canvas_keys::ListKeys::default();
    keys.focus(0);
    let name = |_index: usize| "fade key 0 at 0.000 s".to_owned();
    let draw = |ui: &mut egui::Ui, keys: &mut crate::canvas_keys::ListKeys| {
        let _ = crate::canvas_keys::list_rows(ui, "same-name", keys, 2, 120.0, None, &name);
    };
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| draw(ui, &mut keys));
    output.textures_delta.clear();
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| draw(ui, &mut keys));
    output.textures_delta.clear();
    assert_eq!(keys.current, Some(0));
    let mut output = ctx.run_ui(screen(vec![key_down(egui::Key::ArrowDown)]), |ui| {
        draw(ui, &mut keys)
    });
    output.textures_delta.clear();
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| draw(ui, &mut keys));
    output.textures_delta.clear();
    assert_eq!(
        keys.current,
        Some(1),
        "two rows with one accessible name are still two keyboard stops"
    );
}

fn chrome_ring(draw: impl Fn(&mut egui::Ui) -> egui::Response) -> crate::focus_visible::FocusRing {
    let ctx = egui::Context::default();
    crate::brand_motion::apply_style(&ctx, crate::brand_motion::MotionSettings::default());
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| {
        draw(ui).request_focus();
    });
    output.textures_delta.clear();
    let mut ring = crate::focus_visible::FocusRing::default();
    let mut output = ctx.run_ui(screen(Vec::new()), |ui| {
        let _ = draw(ui);
        ring = crate::focus_visible::paint(ui.ctx());
    });
    output.textures_delta.clear();
    ring
}

#[test]
fn kib_editor_accessible_controls_named_chrome_shows_a_keyboard_focus_ring() {
    let icon = crate::icons::Icon::ALL[0];
    let tool = chrome_ring(|ui| {
        crate::toolbar_chrome::tool_button(
            ui,
            true,
            icon,
            "Play",
            crate::toolbar_chrome::Show::IconAndLabel,
            None,
            "Play",
        )
    });
    assert!(tool.visible, "a keyboard-focused toolbar button shows the ring");
    let tool_ring = tool
        .ring
        .unwrap_or_else(|| panic!("toolbar button has no ring: {tool:?}"));
    assert_eq!(Some(tool_ring.rect), tool.focused.map(|focused| focused.rect));
    assert!(tool_ring.rect.height() + 0.5 >= crate::brand_motion::MIN_TARGET_POINTS);

    let menu = chrome_ring(|ui| {
        crate::toolbar_chrome::overflow_menu(ui, "More toolbar actions", |ui| {
            ui.label("Play");
        })
    });
    assert!(
        menu.visible && menu.ring.is_some(),
        "the overflow menu button shows the ring: {menu:?}"
    );

    let glyph = chrome_ring(|ui| crate::a11y_audit::glyph_button(ui, "x", "Close"));
    assert!(
        glyph.visible && glyph.ring.is_some(),
        "a named glyph button shows the ring: {glyph:?}"
    );
}

#[derive(Component, Reflect, Clone, Default)]
#[reflect(Component, Default)]
struct KibCurveHost {
    fade: regia_animation::curve::Curve,
}

fn curve_host() -> KibCurveHost {
    use regia_animation::curve::{CurveKey, CurveKeyKind};
    KibCurveHost {
        fade: regia_animation::curve::Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 2.0, CurveKeyKind::Linear),
        ]),
    }
}

fn inspector_frame(
    ctx: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    ctx.enable_accesskit();
    let mut output = ctx.run_ui(screen(events), |ui| {
        crate::inspector::inspector_panel(ui, world);
    });
    output.textures_delta.clear();
    output
        .platform_output
        .accesskit_update
        .unwrap_or_else(|| panic!("accesskit is on"))
}

#[test]
fn kib_editor_accessible_controls_inspector_curve_before_after_roundtrips_and_undoes() {
    let mut app = regia_app::App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.register_type::<KibCurveHost>();
    app.init_resource::<crate::command::UndoStack>();
    let entity = app.world_mut().spawn(curve_host()).id();
    let mut selection = crate::selection::Selection::default();
    selection.select(entity, crate::selection::SelectMode::Replace);
    app.world_mut().insert_resource(selection);
    let ctx = egui::Context::default();
    // An opening section clips its rows until the animation ends, so a click aimed at a row would
    // miss it. Without animation the section is open on the frame after its header click.
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    // The component section starts closed. Open it, then look for the pickers.
    let closed = inspector_frame(&ctx, app.world_mut(), Vec::new());
    let header = node_center(&closed, "KibCurveHost")
        .unwrap_or_else(|| panic!("no KibCurveHost section header: {:?}", texts(&closed)));
    inspector_frame(
        &ctx,
        app.world_mut(),
        vec![egui::Event::PointerMoved(header), press(header, true)],
    );
    inspector_frame(&ctx, app.world_mut(), vec![press(header, false)]);
    let tree = inspector_frame(&ctx, app.world_mut(), Vec::new());
    let labels = texts(&tree);
    assert!(
        labels.iter().any(|label| label == "Before"),
        "the inspector curve field shows a Before picker: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "After"),
        "the inspector curve field shows an After picker: {labels:?}"
    );
    let at = node_center(&tree, "Extrapolation before the first key")
        .unwrap_or_else(|| panic!("no before picker: {labels:?}"));
    inspector_frame(
        &ctx,
        app.world_mut(),
        vec![egui::Event::PointerMoved(at), press(at, true)],
    );
    inspector_frame(&ctx, app.world_mut(), vec![press(at, false)]);
    let open = inspector_frame(&ctx, app.world_mut(), Vec::new());
    let linear = node_center(&open, "Linear")
        .unwrap_or_else(|| panic!("the before menu did not open: {:?}", texts(&open)));
    inspector_frame(
        &ctx,
        app.world_mut(),
        vec![egui::Event::PointerMoved(linear), press(linear, true)],
    );
    inspector_frame(&ctx, app.world_mut(), vec![press(linear, false)]);
    inspector_frame(&ctx, app.world_mut(), Vec::new());
    let edited = app
        .world()
        .get::<KibCurveHost>(entity)
        .map(|host| host.fade.clone())
        .unwrap_or_else(|| panic!("the curve component is gone"));
    assert_eq!(
        edited.pre,
        regia_animation::curve::CurveExtrapolation::Linear,
        "Before writes the curve's pre mode"
    );
    assert!(
        (edited.value_at(-1.0) + 2.0).abs() < 1e-3,
        "linear before the first key follows the slope, got {}",
        edited.value_at(-1.0)
    );
    assert!(crate::command::undo_world(app.world_mut()));
    let restored = app
        .world()
        .get::<KibCurveHost>(entity)
        .map(|host| host.fade.clone())
        .unwrap_or_else(|| panic!("undo dropped the component"));
    assert_eq!(restored.pre, regia_animation::curve::CurveExtrapolation::Hold);
    assert!(
        restored.value_at(-1.0).abs() < 1e-3,
        "undo restores the held value, got {}",
        restored.value_at(-1.0)
    );
}
