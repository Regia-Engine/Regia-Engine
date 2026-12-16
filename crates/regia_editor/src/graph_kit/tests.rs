// SPDX-License-Identifier: MPL-2.0
//! The graph toolkit's own suite (P-186): each shared piece on its own, headless, with the
//! keyboard path of the search list.

use egui::accesskit::Role;
use egui::{Key, Modifiers, pos2, vec2};
use egui_snarl::ui::{PinInfo, SnarlPin, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, OutPin, Snarl};

use super::badges::{self, Severity};
use super::search::{self, SearchList, fuzzy_score, rank};
use super::{canvas, frames, preview, reroute};
use crate::canvas_keys::test_input::{focused_name, frame, key, labels_of, tab_to, text};

const SIZE: [f32; 2] = [800.0, 600.0];

const KINDS: [&str; 5] = ["Add", "Multiply", "Lerp", "Sample", "Saturate"];

const LIST: SearchList<'static> = SearchList {
    hint: "search nodes…",
    spoken: "Search nodes",
    max_hits: 12,
    max_height: 240.0,
    empty: Some("no kind matches"),
    width: None,
};

fn kinds(query: &str) -> Vec<&'static str> {
    rank(KINDS, query, |_| true, |k| vec![(*k).to_string()])
}

/// One frame of the search list in a central panel; a pick is pushed to `picked`.
fn list_frame(
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    query: &mut String,
    picked: &mut Vec<&'static str>,
) -> egui::accesskit::TreeUpdate {
    frame(ctx, SIZE, events, |ui| {
        if let Some(hit) = LIST.show(ui, query, kinds, |k| (*k).to_string()) {
            picked.push(hit);
        }
    })
}

#[test]
fn fuzzy_score_prefers_prefixes_and_runs_and_refuses_non_subsequences() {
    assert_eq!(fuzzy_score("", "Anything"), Some(0));
    assert_eq!(fuzzy_score("xyz", "Multiply"), None);
    let prefix = fuzzy_score("sa", "Sample").expect("subsequence");
    let inner = fuzzy_score("sa", "Saturate").expect("subsequence");
    let gap = fuzzy_score("sa", "Subtract Add").expect("subsequence");
    assert!(prefix > gap, "a run beats letters far apart: {prefix} vs {gap}");
    assert!(prefix > inner, "the shorter name wins a tie: {prefix} vs {inner}");
    assert!(
        fuzzy_score("Add", "Add") > fuzzy_score("Add", "AddScaled"),
        "an exact match wins"
    );
}

#[test]
fn rank_orders_best_first_keeps_ties_in_order_and_applies_the_pin_filter() {
    assert_eq!(kinds(""), KINDS.to_vec(), "an empty query keeps the given order");
    assert_eq!(kinds("mul"), vec!["Multiply"]);
    let s = kinds("sa");
    assert_eq!(s.first(), Some(&"Sample"));
    assert!(s.contains(&"Saturate"));
    // A dragged pin that only some kinds can take.
    let wired = rank(KINDS, "", |k| *k != "Sample", |k| vec![(*k).to_string()]);
    assert!(!wired.contains(&"Sample"), "{wired:?}");
    // The best of several texts counts ("group label").
    let grouped = rank(
        [("Events", "On start"), ("Actions", "Spawn")],
        "actsp",
        |_| true,
        |(g, l)| vec![(*l).to_string(), format!("{g} {l}")],
    );
    assert_eq!(grouped, vec![("Actions", "Spawn")]);
}

#[test]
fn the_search_list_takes_the_focus_when_it_opens_and_enter_picks_the_best_hit() {
    let ctx = egui::Context::default();
    let (mut query, mut picked) = (String::new(), Vec::new());
    list_frame(&ctx, vec![], &mut query, &mut picked);
    let update = list_frame(&ctx, vec![], &mut query, &mut picked);
    assert_eq!(focused_name(&update).as_deref(), Some("Search nodes"));
    list_frame(&ctx, vec![text("mul")], &mut query, &mut picked);
    assert_eq!(query, "mul");
    list_frame(
        &ctx,
        vec![key(Key::Enter, Modifiers::NONE)],
        &mut query,
        &mut picked,
    );
    assert_eq!(picked, vec!["Multiply"]);
    assert!(query.is_empty(), "a pick clears the query");
}

#[test]
fn tab_leaves_the_search_field_and_a_focused_hit_is_picked_from_the_keyboard() {
    let ctx = egui::Context::default();
    let (mut query, mut picked) = (String::new(), Vec::new());
    list_frame(&ctx, vec![], &mut query, &mut picked);
    // The field does not take the focus back after the frame it opened (review 3616 L5).
    let mut draw = |ui: &mut egui::Ui| {
        if let Some(hit) = LIST.show(ui, &mut query, kinds, |k| (*k).to_string()) {
            picked.push(hit);
        }
    };
    tab_to(&ctx, SIZE, "Lerp", false, 8, &mut draw);
    frame(&ctx, SIZE, vec![key(Key::Enter, Modifiers::NONE)], &mut draw);
    assert_eq!(picked, vec!["Lerp"], "the focused hit, not the first");
}

#[test]
fn the_search_list_says_when_nothing_matches() {
    let ctx = egui::Context::default();
    let (mut query, mut picked) = ("zzz".to_string(), Vec::new());
    let update = list_frame(&ctx, vec![], &mut query, &mut picked);
    assert!(
        crate::a11y_audit::label_names(&update)
            .iter()
            .any(|l| l == "no kind matches"),
        "{:?}",
        crate::a11y_audit::label_names(&update)
    );
    assert!(labels_of(&update, Role::Button).is_empty());
}

#[test]
fn opened_this_frame_is_true_once_per_opening_and_stable_across_passes() {
    let ctx = egui::Context::default();
    let id = egui::Id::new("graph-kit-test-menu");
    let mut seen = Vec::new();
    for shown in [true, true, false, true] {
        // egui may run a frame's UI twice (a discarded first pass): keep the last pass's answer.
        let mut answer = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            if shown {
                let first = search::opened_this_frame(ui.ctx(), id);
                // A second draw in the same pass answers the same.
                assert_eq!(search::opened_this_frame(ui.ctx(), id), first);
                answer = Some(first);
            }
        });
        out.textures_delta.clear();
        seen.extend(answer);
    }
    assert_eq!(seen, vec![true, false, true], "reopened after a frame unseen");
}

#[test]
fn the_popup_reports_escape() {
    let ctx = egui::Context::default();
    let id = egui::Id::new("graph-kit-test-popup");
    let mut answers = Vec::new();
    for events in [vec![], vec![key(Key::Escape, Modifiers::NONE)]] {
        // A new area's first frame may run twice (its sizing pass); the second pass sees no
        // input, so a frame's answer is "drawn in its last pass, Escape seen in any pass".
        let (mut drawn, mut escape) = (false, false);
        frame(&ctx, SIZE, events, |ui| {
            let (shown, esc) = search::popup(ui.ctx(), id, pos2(40.0, 40.0), |ui| {
                ui.label("x").rect.width() > 0.0
            });
            drawn = shown;
            escape |= esc;
        });
        answers.push((drawn, escape));
    }
    assert_eq!(answers, vec![(true, false), (true, true)]);
}

#[test]
fn a_comment_frame_carries_the_nodes_inside_it() {
    let (min, max) = ([0.0, 0.0], [200.0, 100.0]);
    let positions = [
        ("in", [10.0, 10.0]),
        ("edge", [200.0, 100.0]),
        ("out", [210.0, 50.0]),
    ];
    let inside = frames::nodes_inside(min, max, positions);
    assert_eq!(inside, vec!["in", "edge"]);
    let held: Vec<(&str, [f32; 2])> = positions
        .iter()
        .filter(|(n, _)| inside.contains(n))
        .copied()
        .collect();
    let travel = vec2(30.0, -5.0);
    let (lo, hi) = frames::drag_frame(min, max, frames::FrameGrip::Move, travel);
    let moved = frames::carry(&held, travel);
    assert_eq!(moved, vec![("in", [40.0, 5.0]), ("edge", [230.0, 95.0])]);
    for (_, at) in &moved {
        assert!(
            frames::holds(lo, hi, *at),
            "a carried node stays inside the moved frame"
        );
    }
}

#[test]
fn a_rerouted_wire_passes_through_its_points() {
    let points = [pos2(100.0, -50.0)];
    let path = reroute::reroute_path(pos2(0.0, 0.0), &points, pos2(200.0, 0.0));
    assert_eq!(path[reroute::REROUTE_SAMPLES], points[0]);
    assert_eq!(path.len(), 2 * reroute::REROUTE_SAMPLES + 1);
}

#[test]
fn badges_are_spoken_as_their_message_in_theme_colors() {
    let ctx = egui::Context::default();
    let tokens = crate::theme::ui_tokens(&ctx);
    assert_eq!(Severity::Error.color(&tokens), tokens.error);
    assert_eq!(Severity::Warning.color(&tokens), tokens.warn);
    let mut zero = None;
    let update = frame(&ctx, SIZE, vec![], |ui| {
        badges::badge(ui, Severity::Error, "logic_unknown_task: no task `jump`");
        badges::count_badge(ui, Severity::Warning, 3, "3 warnings in the last run");
        zero = Some(badges::count_badge(ui, Severity::Warning, 0, "none").is_none());
    });
    let labels = crate::a11y_audit::label_names(&update);
    assert!(
        labels.iter().any(|l| l == "logic_unknown_task: no task `jump`"),
        "{labels:?}"
    );
    assert!(
        labels.iter().any(|l| l == "3 warnings in the last run"),
        "{labels:?}"
    );
    assert!(
        !labels.iter().any(|l| l.contains('\u{26a0}')),
        "no bare glyph is spoken: {labels:?}"
    );
    assert_eq!(zero, Some(true), "a zero count draws nothing");
    assert_eq!(badges::count_text(3), "\u{26a0}3");
}

#[test]
fn the_preview_slot_shows_a_swatch_or_why_there_is_none() {
    let ctx = egui::Context::default();
    let mut drawn = Vec::new();
    let update = frame(&ctx, SIZE, vec![], |ui| {
        let texture = ui.ctx().load_texture(
            "graph-kit-test-swatch",
            egui::ColorImage::filled([2, 2], egui::Color32::BLACK),
            egui::TextureOptions::LINEAR,
        );
        let side = preview::NODE_SWATCH_SIDE;
        drawn.push(preview::show(ui, preview::Slot::Ready(&texture), side).map(|r| r.rect.size()));
        drawn.push(preview::show(ui, preview::Slot::Failed("compile error"), side).map(|_| vec2(0.0, 0.0)));
        drawn.push(preview::show(ui, preview::Slot::Empty, side).map(|_| vec2(0.0, 0.0)));
    });
    assert_eq!(drawn[0], Some(vec2(48.0, 48.0)));
    assert!(drawn[1].is_some() && drawn[2].is_none());
    assert!(
        crate::a11y_audit::label_names(&update)
            .iter()
            .any(|l| l == "no preview")
    );
}

/// A canvas of plain numbered nodes, one input and one output each.
struct Numbers;

impl SnarlViewer<u32> for Numbers {
    fn title(&mut self, node: &u32) -> String {
        format!("node {node}")
    }

    fn inputs(&mut self, _node: &u32) -> usize {
        1
    }

    fn outputs(&mut self, _node: &u32) -> usize {
        1
    }

    fn show_input(
        &mut self,
        _pin: &InPin,
        _ui: &mut egui::Ui,
        _snarl: &mut Snarl<u32>,
    ) -> impl SnarlPin + 'static {
        PinInfo::circle()
    }

    fn show_output(
        &mut self,
        _pin: &OutPin,
        _ui: &mut egui::Ui,
        _snarl: &mut Snarl<u32>,
    ) -> impl SnarlPin + 'static {
        PinInfo::circle()
    }
}

#[test]
fn the_canvas_hookup_names_the_canvas_and_frames_one_node() {
    let ctx = egui::Context::default();
    let mut snarl = Snarl::new();
    let first = snarl.insert_node(pos2(0.0, 0.0), 1u32);
    snarl.insert_node(pos2(400.0, 0.0), 2u32);
    for framed in [None, Some(first)] {
        let update = frame(&ctx, SIZE, vec![], |ui| {
            let widget = SnarlWidget::new().id_salt(("graph-kit-test-canvas", framed.is_some()));
            canvas::show(
                ui,
                &widget,
                &mut snarl,
                &mut Numbers,
                framed,
                "Test graph canvas, 2 nodes",
            );
        });
        let named = labels_of(&update, Role::Canvas);
        assert!(
            named.iter().any(|l| l == "Test graph canvas, 2 nodes"),
            "{named:?}"
        );
    }
    assert_eq!(
        snarl.nodes().count(),
        2,
        "framing draws a copy, the graph keeps its nodes"
    );
}

#[test]
fn the_nodes_list_focus_follows_its_node_when_rows_move() {
    let mut keys = crate::canvas_keys::GraphKeys::default();
    keys.list.current = Some(1);
    let before = ["a", "b", "c"];
    let anchor = canvas::anchor_of(&keys, &before);
    assert_eq!(anchor, Some("b"));
    // A node was added before it: its row is now 2.
    let after = ["z", "a", "b", "c"];
    canvas::follow_anchor(&mut keys, anchor.as_ref(), &after);
    assert_eq!(keys.list.current, Some(2));
    // Its node was removed: the focus stays where it was.
    canvas::follow_anchor(&mut keys, Some(&"gone"), &after);
    assert_eq!(keys.list.current, Some(2));
}

#[test]
fn log_01_tree_box_select_uses_the_visible_node_bounds_on_release() {
    use std::collections::{BTreeMap, BTreeSet};

    use super::clipboard;

    let ctx = egui::Context::default();
    let positions = BTreeMap::from([(1, [14.0, 18.0]), (2, [65.0, 39.0]), (3, [250.0, 18.0])]);
    let draw = |events| {
        let mut result = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 600.0))),
                events: std::iter::once(egui::Event::ModifiersChanged(Modifiers::SHIFT))
                    .chain(events)
                    .collect(),
                ..Default::default()
            },
            |ui| {
                let (response, painter, rects, xform) =
                    clipboard::tree_canvas(ui, &positions, vec2(30.0, 20.0));
                let picked = clipboard::marquee(ui, &response, &painter, &rects);
                result = Some((xform, picked));
            },
        );
        output.textures_delta.clear();
        result.expect("canvas drawn")
    };

    let (transform, initial) = draw(Vec::new());
    assert_eq!(initial, None);
    let start = transform * pos2(0.0, 0.0);
    let end = transform * pos2(72.0, 47.0);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::SHIFT,
    };
    assert_eq!(
        draw(vec![egui::Event::PointerMoved(start), button(start, true)]).1,
        None
    );
    assert_eq!(draw(vec![egui::Event::PointerMoved(end)]).1, None);
    assert_eq!(draw(vec![button(end, false)]).1, Some(BTreeSet::from([1, 2])));
}

#[test]
fn log_01_paste_uses_the_cursor_on_a_transformed_canvas() {
    use super::clipboard::{Action, cursor, shortcut};

    let ctx = egui::Context::default();
    let transform = egui::emath::TSTransform::from_translation(vec2(400.0, 230.0));
    let draw = |events| {
        let mut output = None;
        let _ = frame(&ctx, SIZE, events, |ui| {
            ctx.set_transform_layer(ui.layer_id(), transform);
            let response = ui.allocate_response(vec2(200.0, 120.0), egui::Sense::click());
            let center = response.rect.center();
            let at = cursor(&response, transform);
            output = Some((center, at.and_then(|at| shortcut(&response, at))));
        });
        output.expect("canvas drawn")
    };
    let (center, _) = draw(Vec::new());
    let (_, action) = draw(vec![
        egui::Event::PointerMoved(transform * center),
        egui::Event::Paste("fragment".into()),
    ]);
    assert!(matches!(
        action,
        Some(Action::Paste { text: Some(text), at })
            if text == "fragment" && at == [center.x, center.y]
    ));
}

#[test]
fn log_01_fragment_rejects_overflowing_relative_positions() {
    use std::collections::BTreeMap;

    let nodes = BTreeMap::from([(1, ()), (2, ())]);
    let positions = BTreeMap::from([(1, [f32::MIN, 0.0]), (2, [f32::MAX, 0.0])]);
    assert!(super::clipboard::Fragment::capture(nodes, &positions).is_err());
}

#[test]
fn canvas_layout_retains_valid_geometry_and_uses_stable_ids() {
    use super::layout::{CanvasLayout, CommentFrame, LayoutError};

    let mut canvas = CanvasLayout::default();
    let frame = CommentFrame {
        title: "Group".into(),
        min: [-100.0, 0.0],
        max: [80.0, 80.0],
    };
    let first = canvas.add_frame(frame.clone()).expect("valid frame");
    let second = canvas.add_frame(frame.clone()).expect("valid frame");
    let invalid = CommentFrame {
        max: [f32::NAN, 50.0],
        ..frame.clone()
    };
    assert_eq!(canvas.add_frame(invalid.clone()), Err(LayoutError::InvalidBounds));
    assert_eq!(canvas.set_frame(first, invalid), Err(LayoutError::InvalidBounds));
    assert_eq!(canvas.frame(first), Some(&frame));
    assert!(canvas.remove_frame(first));
    let third = canvas.add_frame(frame).expect("valid frame");
    assert_eq!(
        canvas.frames().map(|(id, _)| id).collect::<Vec<_>>(),
        [second, third]
    );
    assert!(third > second);

    let points = [[100.0, -2.0], [0.0, 2.0]];
    canvas
        .set_points(("out", "in"), points.to_vec())
        .expect("valid points");
    assert_eq!(canvas.points(&("out", "in")), &points);
    assert_eq!(
        canvas.set_points(("out", "in"), vec![[0.0, f32::INFINITY]]),
        Err(LayoutError::InvalidPoint)
    );
    assert_eq!(canvas.points(&("out", "in")), &points);
    canvas
        .set_points(("other", "in"), points.to_vec())
        .expect("valid points");
    canvas.retain_wires(|wire| *wire == ("out", "in"));
    assert_eq!(canvas.reroutes().count(), 1);
    canvas
        .set_points(("out", "in"), Vec::new())
        .expect("clear points");
    assert_eq!(canvas.reroutes().count(), 0);
}

#[test]
fn log_05_a_frame_fits_the_nodes_with_padding_and_header_room() {
    use super::frames::{COMMENT_HEADER, COMMENT_MIN_SIZE};
    use super::overlay::{FRAME_PAD, frame_around};

    let rects = [
        egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 50.0)),
        egui::Rect::from_min_size(pos2(200.0, 80.0), vec2(100.0, 50.0)),
    ];
    let frame = frame_around(rects, "Locomotion").expect("two rects");
    assert_eq!(frame.title, "Locomotion");
    assert_eq!(frame.min, [-FRAME_PAD, -FRAME_PAD - COMMENT_HEADER]);
    assert_eq!(frame.max, [300.0 + FRAME_PAD, 130.0 + FRAME_PAD]);
    assert!(frame_around(std::iter::empty(), "none").is_none());
    // A point-sized node still gets a frame the layout accepts.
    let tiny =
        frame_around([egui::Rect::from_min_size(pos2(5.0, 5.0), vec2(0.0, 0.0))], "t").expect("one rect");
    assert!(tiny.max[0] - tiny.min[0] >= COMMENT_MIN_SIZE);
    assert!(tiny.max[1] - tiny.min[1] >= COMMENT_MIN_SIZE);
    let mut layout = super::layout::CanvasLayout::<u8>::default();
    assert!(layout.add_frame(tiny).is_ok());
}

#[test]
fn log_05_a_nudge_moves_both_corners_and_keeps_the_title() {
    use super::layout::CommentFrame;
    use super::overlay::{midpoint, mix, nudged};

    let frame = CommentFrame {
        title: "Aim".into(),
        min: [10.0, 20.0],
        max: [110.0, 120.0],
    };
    let moved = nudged(&frame, [5.0, -20.0]);
    assert_eq!(moved.title, "Aim");
    assert_eq!((moved.min, moved.max), ([15.0, 0.0], [115.0, 100.0]));
    assert_eq!(midpoint(pos2(0.0, 0.0), pos2(100.0, 40.0)), [50.0, 20.0]);
    assert_eq!(
        mix(
            egui::Color32::from_rgb(200, 0, 100),
            egui::Color32::from_rgb(0, 100, 100)
        ),
        egui::Color32::from_rgb(100, 50, 100)
    );
}

#[test]
fn log_05_rerouted_wires_are_drawn_through_their_points_between_found_pins() {
    use super::layout::CanvasLayout;
    use super::overlay::{WireEnds, draw_rerouted};

    let mut layout = CanvasLayout::<u8>::default();
    layout.set_points(1, vec![[50.0, 80.0]]).expect("finite point");
    layout.set_points(2, vec![[10.0, 10.0]]).expect("finite point");
    let (from, to) = (pos2(0.0, 0.0), pos2(100.0, 0.0));
    let red = egui::Color32::RED;
    // Wire 2's pins were not drawn this frame (scrolled away): it is skipped, never drawn wrong.
    let ends = |wire: &u8| -> Option<WireEnds> { (*wire == 1).then_some((from, red, to, red)) };
    let drawn = draw_rerouted(None, &layout, ends, 2.0);
    assert_eq!(drawn.len(), 1);
    let (wire, path) = &drawn[0];
    assert_eq!(**wire, 1);
    assert_eq!(*path, reroute::reroute_path(from, &[pos2(50.0, 80.0)], to));
    assert!(path.contains(&pos2(50.0, 80.0)));
    assert_eq!((path.first(), path.last()), (Some(&from), Some(&to)));
}

#[test]
fn log_05_recorded_pins_note_their_center_and_wire_color() {
    use super::overlay::{PinKey, RecordedPin, SharedPins, lock};
    use egui_snarl::ui::SnarlStyle;
    use egui_snarl::{InPinId, NodeId, OutPinId};

    let ctx = egui::Context::default();
    let pins = SharedPins::default();
    let input = InPinId {
        node: NodeId(3),
        input: 1,
    };
    let output = OutPinId {
        node: NodeId(4),
        output: 0,
    };
    let _ = frame(&ctx, SIZE, Vec::new(), |ui| {
        let painter = ui.painter().clone();
        let style = SnarlStyle::new();
        let at = egui::Rect::from_center_size(pos2(40.0, 60.0), vec2(10.0, 10.0));
        let info = || PinInfo::circle().with_wire_color(egui::Color32::GOLD);
        let _ =
            RecordedPin::new(info(), PinKey::In(input), pins.clone()).draw(&style, ui.style(), at, &painter);
        let other = at.translate(vec2(100.0, 0.0));
        let _ = RecordedPin::new(info(), PinKey::Out(output), pins.clone()).draw(
            &style,
            ui.style(),
            other,
            &painter,
        );
    });
    let map = lock(&pins);
    assert_eq!(map.input(input), Some((pos2(40.0, 60.0), egui::Color32::GOLD)));
    assert_eq!(map.output(output), Some((pos2(140.0, 60.0), egui::Color32::GOLD)));
    assert_eq!(
        map.input(InPinId {
            node: NodeId(9),
            input: 0
        }),
        None
    );
}

#[test]
fn log_05_a_point_grip_drag_moves_only_the_layout() {
    use super::layout::CanvasLayout;
    use super::overlay::{GripCanvas, LayoutDrag, layout_grips};

    let ctx = egui::Context::default();
    let mut layout = CanvasLayout::<u8>::default();
    layout
        .set_points(7, vec![[200.0, 200.0], [300.0, 200.0]])
        .expect("finite points");
    let mut drag: Option<LayoutDrag<u8>> = None;
    let mut draw = |events: Vec<egui::Event>| {
        let _ = frame(&ctx, SIZE, events, |ui| {
            let painter = ui.painter().clone();
            let canvas = GripCanvas {
                painter: &painter,
                to_global: egui::emath::TSTransform::IDENTITY,
                salt: egui::Id::new("log-05-grips"),
                read_only: false,
                point_hint: "Drag to move",
                point_color: egui::Color32::WHITE,
            };
            let events = layout_grips(canvas, &mut layout, &mut drag, |_| true);
            assert!(events.is_empty(), "point grips report no frame events");
        });
    };
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let (start, end) = (pos2(200.0, 200.0), pos2(230.0, 250.0));
    draw(Vec::new());
    draw(vec![egui::Event::PointerMoved(start), button(start, true)]);
    draw(vec![egui::Event::PointerMoved(pos2(215.0, 225.0))]);
    draw(vec![egui::Event::PointerMoved(end)]);
    draw(vec![button(end, false)]);
    draw(Vec::new());
    assert_eq!(layout.points(&7), &[[230.0, 250.0], [300.0, 200.0]]);
    assert!(drag.is_none(), "the release ends the drag");
}

#[test]
fn log_05_read_only_layout_grips_ignores_frame_drags() {
    use super::layout::{CanvasLayout, CommentFrame};
    use super::overlay::{GripCanvas, LayoutDrag, layout_grips};

    let ctx = egui::Context::default();
    let mut layout = CanvasLayout::<u8>::default();
    let original = CommentFrame {
        title: "Locked".into(),
        min: [100.0, 100.0],
        max: [300.0, 200.0],
    };
    let id = layout.add_frame(original.clone()).expect("frame");
    let mut drag: Option<LayoutDrag<u8>> = None;
    let mut draw = |events: Vec<egui::Event>| {
        let _ = frame(&ctx, SIZE, events, |ui| {
            let painter = ui.painter().clone();
            let canvas = GripCanvas {
                painter: &painter,
                to_global: egui::emath::TSTransform::IDENTITY,
                salt: egui::Id::new("log-05-read-only-grips"),
                read_only: true,
                point_hint: "Drag to move",
                point_color: egui::Color32::WHITE,
            };
            let events = layout_grips(canvas, &mut layout, &mut drag, |_| true);
            assert!(events.is_empty(), "read-only grips emit no events");
        });
    };
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    let (start, end) = (pos2(150.0, 114.0), pos2(210.0, 154.0));
    draw(Vec::new());
    draw(vec![egui::Event::PointerMoved(start), button(start, true)]);
    draw(vec![egui::Event::PointerMoved(end)]);
    draw(vec![button(end, false)]);
    assert_eq!(layout.frame(id), Some(&original));
    assert!(drag.is_none());
}

#[test]
fn mat_12_shared_nested_frames_carry_once_preserve_tints_and_pins() {
    use super::layout::{CanvasLayout, CommentFrame};
    let mut layout = CanvasLayout::<u32>::default();
    let parent = layout
        .add_frame(CommentFrame {
            title: "Parent".into(),
            min: [0.0; 2],
            max: [400.0; 2],
        })
        .expect("parent");
    let child = layout
        .add_frame(CommentFrame {
            title: "Child".into(),
            min: [50.0; 2],
            max: [300.0; 2],
        })
        .expect("child");
    let leaf = layout
        .add_frame(CommentFrame {
            title: "Leaf".into(),
            min: [80.0; 2],
            max: [150.0; 2],
        })
        .expect("leaf");
    let overlap = layout
        .add_frame(CommentFrame {
            title: "Overlap".into(),
            min: [350.0; 2],
            max: [500.0; 2],
        })
        .expect("overlap");
    layout.set_color(child, [12, 34, 56]).expect("color");
    for _ in 0..10 {
        layout.move_frame(parent, [10.0, 20.0]).expect("move");
    }
    assert_eq!(layout.frame(child).expect("child").min, [150.0, 250.0]);
    assert_eq!(layout.frame(leaf).expect("leaf").min, [180.0, 280.0]);
    assert_eq!(layout.frame(overlap).expect("overlap").min, [350.0; 2]);
    assert_eq!(layout.color(child), Some([12, 34, 56]));
    layout.set_pinned(parent, true).expect("pin");
    let before = layout.clone();
    layout.move_frame(parent, [900.0; 2]).expect("pinned");
    assert_eq!(layout, before);
    assert!(layout.position_is_pinned([180.0, 280.0]));
    layout.set_pinned(parent, false).expect("unpin");
    let before = layout.clone();
    assert!(layout.move_frame(parent, [f32::INFINITY, 0.0]).is_err());
    assert_eq!(layout, before);
    assert!(layout.remove_frame(child));
    assert_eq!(layout.color(child), None);
}

#[test]
fn mat_12_parent_move_carries_a_pinned_nested_frame_with_its_nodes() {
    use super::layout::{CanvasLayout, CommentFrame};
    let mut layout = CanvasLayout::<u32>::default();
    let parent = layout
        .add_frame(CommentFrame {
            title: "Parent".into(),
            min: [0.0; 2],
            max: [400.0; 2],
        })
        .expect("parent");
    let child = layout
        .add_frame(CommentFrame {
            title: "Pinned child".into(),
            min: [50.0; 2],
            max: [200.0; 2],
        })
        .expect("child");
    layout.set_pinned(child, true).expect("pin child");
    // Hosts carry every node inside the parent's bounds, the pinned child's nodes included.
    let carried = super::frames::nodes_inside([0.0; 2], [400.0; 2], [(7_u32, [80.0, 80.0])]);
    assert_eq!(carried, [7]);
    layout.move_frame(parent, [10.0, 20.0]).expect("move");
    let moved = layout.frame(child).expect("child");
    assert_eq!(
        moved.min,
        [60.0, 70.0],
        "the pinned child travels with its parent"
    );
    assert_eq!(moved.max, [210.0, 220.0]);
    assert!(layout.is_pinned(child), "carrying keeps the pin");
    let before = layout.clone();
    layout.move_frame(child, [500.0; 2]).expect("pinned drag");
    assert_eq!(layout, before, "a pinned frame refuses its own drag");
}

#[test]
fn mat_12_tint_picker_channels_have_spoken_names_and_keyboard_focus() {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut color = [12, 34, 56];
    let mut frame = |events| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 500.0))),
                events,
                ..Default::default()
            },
            |ui| {
                frames::tint_picker(ui, &mut color);
            },
        );
        output.textures_delta.clear();
        output
    };
    let output = frame(Vec::new());
    let update = output
        .platform_output
        .accesskit_update
        .expect("accessibility tree");
    let names = crate::a11y_audit::widget_names(&update);
    assert!(
        crate::a11y_audit::unnamed_widgets(&update).is_empty(),
        "{names:?}"
    );
    for want in [
        "Accent", "Success", "Warning", "Error", "Neutral", "Red", "Green", "Blue",
    ] {
        assert!(
            names.iter().any(|(_, name)| name.contains(want)),
            "{want}: {names:?}"
        );
    }
    let mut focused = std::collections::HashSet::new();
    for _ in 0..8 {
        frame(vec![egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
        if let Some(id) = ctx.memory(|memory| memory.focused()) {
            focused.insert(id);
        }
    }
    assert_eq!(
        focused.len(),
        8,
        "each palette button and channel is reachable with Tab"
    );
}
