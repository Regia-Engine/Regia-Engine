// SPDX-License-Identifier: MPL-2.0
//! Tests of the motion rules. Every time is a frame counter times a fixed step (`FRAME`), never
//! the wall clock.

use super::*;

/// One frame of the counter-driven clock, seconds (a 60 Hz display).
const FRAME: f64 = 1.0 / 60.0;

fn at(frame: u32) -> f64 {
    f64::from(frame) * FRAME
}

fn layer(order: egui::Order, name: &str) -> egui::LayerId {
    egui::LayerId::new(order, egui::Id::new(name))
}

fn click() -> egui::Event {
    egui::Event::PointerButton {
        pos: egui::pos2(10.0, 10.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn key() -> egui::Event {
    egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// The spinner is invisible for the first 300 ms, then steps through the braille cycle one frame
/// every 80 ms (no easing, no other glyph), and wraps after ten frames.
#[test]
fn the_spinner_waits_300_ms_then_steps_every_80_ms() {
    for ms in 0..300u32 {
        assert_eq!(spinner_glyph(f64::from(ms) / 1000.0, false), None, "{ms} ms");
    }
    for ms in 300..2000u32 {
        let want = SPINNER_FRAMES[(((ms - 300) / 80) % 10) as usize];
        assert_eq!(
            spinner_glyph(f64::from(ms) / 1000.0, false),
            Some(want),
            "{ms} ms"
        );
    }
    // Driven by the 60 Hz frame counter: at most one step per 80 ms, so a glyph shows for 4-5 frames.
    let mut changes = 0;
    let mut last = None;
    for frame in 0..600 {
        let glyph = spinner_glyph(at(frame), false);
        if glyph.is_some() && glyph != last {
            changes += 1;
        }
        last = glyph;
    }
    // 10 s - 0.3 s at 80 ms a frame.
    assert_eq!(changes, (9_700 / 80) + 1);
    assert_eq!(spinner_glyph(f64::NAN, false), None);
    assert_eq!(spinner_glyph(-1.0, false), None);
}

/// Under reduced motion both loops stop: the spinner is a static ellipsis (still only after
/// 300 ms) and the progress block is parked on its first step.
#[test]
fn reduced_motion_stops_both_loops() {
    assert_eq!(spinner_glyph(0.2, true), None);
    for frame in 18..600 {
        assert_eq!(spinner_glyph(at(frame), true), Some('…'), "frame {frame}");
        assert_eq!(progress_step(at(frame), true), 0);
    }
}

/// The indeterminate block steps across in four jumps of 300 ms (a 1.2 s cycle) and never moves
/// between them.
#[test]
fn the_progress_block_steps_in_four_jumps() {
    let steps: Vec<u64> = (0..=2400u32)
        .step_by(100)
        .map(|ms| progress_step(f64::from(ms) / 1000.0, false))
        .collect();
    assert_eq!(
        steps,
        [
            0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 0
        ]
    );
}

/// An overlay opened by a click fades in linearly over 100 ms: six 60 Hz frames from 0 to 1, in
/// equal steps, then stays opaque.
#[test]
fn a_pointer_opened_overlay_fades_in_linearly_over_100_ms() {
    let menu = layer(egui::Order::Foreground, "menu");
    let mut fades = OverlayFades::default();
    // A first pass with nothing open; the click lands in frame 1, the menu draws from frame 2.
    fades.step(at(0), &[], false, &[], true);
    fades.step(at(1), &[click()], false, &[], false);
    let mut seen = Vec::new();
    for frame in 2..12 {
        let out = fades.step(at(frame), &[], false, &[menu], false);
        assert_eq!(out.len(), 1);
        seen.push(out[0].1);
    }
    for (i, opacity) in seen.iter().enumerate() {
        let want = ((i as f64 * FRAME) / OVERLAY_FADE_SECS).min(1.0) as f32;
        assert!((opacity - want).abs() < 1e-4, "frame {i}: {opacity} vs {want}");
    }
    assert_eq!(seen[0], 0.0);
    assert!(seen[1] > 0.0 && seen[1] < 1.0);
    assert!(seen[6..].iter().all(|o| *o == 1.0), "{seen:?}");
    assert_eq!(fades.fading(at(20)), 0);
}

/// An overlay opened from the keyboard, by a program (no pointer press just before it), at
/// start-up, or under reduced motion appears at full opacity in its first frame.
#[test]
fn keyboard_programmatic_startup_and_reduced_motion_overlays_never_fade() {
    let dialog = layer(egui::Order::Middle, "dialog");
    // Keyboard: a click long ago, then Enter opens it.
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[click()], false, &[], false);
    fades.step(at(1), &[key()], false, &[dialog], false);
    assert_eq!(fades.modality(), Modality::Keyboard);
    assert_eq!(fades.step(at(2), &[], false, &[dialog], false), [(dialog, 1.0)]);
    // Programmatic: the pointer moved, but no press or release within POINTER_OPEN_SECS.
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[click()], false, &[], false);
    let late = at(0) + POINTER_OPEN_SECS + FRAME;
    let moved = egui::Event::PointerMoved(egui::pos2(1.0, 1.0));
    assert_eq!(
        fades.step(late, &[moved], false, &[dialog], false),
        [(dialog, 1.0)]
    );
    // Start-up: open in the editor's first pass.
    let mut fades = OverlayFades::default();
    assert_eq!(
        fades.step(at(0), &[click()], false, &[dialog], true),
        [(dialog, 1.0)]
    );
    // Reduced motion.
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[click()], true, &[], false);
    assert_eq!(fades.step(at(1), &[], true, &[dialog], false), [(dialog, 1.0)]);
    assert_eq!(fades.fading(at(1)), 0);
}

/// A tooltip that follows the pointer fades; a neighbour shown within 400 ms of the last one
/// closing shows at once; after the warm-up the next one fades again.
#[test]
fn tooltips_warm_up_and_neighbours_show_at_once() {
    let first = layer(egui::Order::Tooltip, "tip-a");
    let next = layer(egui::Order::Tooltip, "tip-b");
    let moved = egui::Event::PointerMoved(egui::pos2(1.0, 1.0));
    let mut fades = OverlayFades::default();
    fades.step(at(0), std::slice::from_ref(&moved), false, &[], true);
    assert_eq!(fades.step(at(30), &[], false, &[first], false), [(first, 0.0)]);
    fades.step(at(40), &[], false, &[], false); // closes
    assert_eq!(
        fades.step(at(50), std::slice::from_ref(&moved), false, &[next], false),
        [(next, 1.0)]
    );
    fades.step(at(60), &[], false, &[], false); // closes
    // 400 ms later the warm-up is over.
    let cold = at(60) + TOOLTIP_WARM_SECS + FRAME;
    assert_eq!(fades.step(cold, &[], false, &[first], false), [(first, 0.0)]);
}

/// Reopening fades again from 0 (the open time restarts).
#[test]
fn a_reopened_overlay_fades_from_the_start() {
    let menu = layer(egui::Order::Foreground, "menu");
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[], false, &[], true);
    fades.step(at(1), &[click()], false, &[menu], false);
    assert_eq!(fades.step(at(20), &[], false, &[menu], false), [(menu, 1.0)]);
    fades.step(at(21), &[click()], false, &[], false);
    assert_eq!(
        fades.step(at(22), &[click()], false, &[menu], false),
        [(menu, 0.0)]
    );
    // Background layers (panels, the dock) are never overlays.
    assert!(!is_overlay(layer(egui::Order::Background, "dock")));
    assert!(is_overlay(layer(egui::Order::Tooltip, "tip")));
}

/// Runs one headless pass of `ctx` at frame `frame`.
fn pass(ctx: &egui::Context, frame: u32, events: Vec<egui::Event>, ui: impl FnMut(&mut egui::Ui)) {
    let input = egui::RawInput {
        time: Some(at(frame)),
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, ui);
    out.textures_delta.clear();
}

/// The style rules on a real egui context: no state-change animation, every control at least
/// 24 points tall (44 comfortable), no text style under 12 points (egui's own `Small` is 9), the
/// kit's tooltip timing, and no scroll animation under reduced motion.
#[test]
fn the_style_is_still_compact_and_readable() {
    let ctx = egui::Context::default();
    assert!(
        ctx.global_style().animation_time > 0.0,
        "egui animates by default"
    );
    apply_style(&ctx, MotionSettings::default());
    let style = ctx.global_style();
    assert_eq!(style.animation_time, 0.0);
    assert_eq!(style.spacing.interact_size.y, MIN_TARGET_POINTS);
    for (text_style, font) in &style.text_styles {
        assert!(font.size >= MIN_TEXT_POINTS, "{text_style:?} is {}", font.size);
    }
    assert_eq!(style.interaction.tooltip_delay, 0.5);
    assert_eq!(style.interaction.tooltip_grace_time, 0.4);
    assert_eq!(settings(&ctx), MotionSettings::default());
    let mut sizes = Vec::new();
    pass(&ctx, 0, Vec::new(), |ui| {
        let mut on = false;
        let mut choice = 0;
        let mut value = 1.0_f32;
        sizes.push(("button", ui.button("Save").rect.height()));
        sizes.push(("checkbox", ui.checkbox(&mut on, "Grid").rect.height()));
        sizes.push(("radio", ui.radio_value(&mut choice, 1, "One").rect.height()));
        sizes.push(("selectable", ui.selectable_label(false, "Row").rect.height()));
        sizes.push((
            "drag value",
            ui.add(egui::DragValue::new(&mut value)).rect.height(),
        ));
        sizes.push((
            "combo",
            egui::ComboBox::from_id_salt("c")
                .selected_text("A")
                .show_ui(ui, |_| {})
                .response
                .rect
                .height(),
        ));
        sizes.push((
            "collapsing",
            ui.collapsing("Section", |_| {}).header_response.rect.height(),
        ));
    });
    for (what, height) in &sizes {
        assert!(*height >= MIN_TARGET_POINTS, "{what} is {height} points tall");
    }
    apply_style(
        &ctx,
        MotionSettings {
            reduced_motion: true,
            density: Density::Comfortable,
            text_scale: 1.0,
            tooltip_delay: TooltipDelay::Normal,
            overlay_blur: false,
        },
    );
    let style = ctx.global_style();
    assert_eq!(style.spacing.interact_size.y, 44.0);
    assert_eq!(style.scroll_animation, egui::style::ScrollAnimation::none());
}

/// The spinner widget: nothing but a reserved cell for 300 ms (the row keeps its size), then the
/// glyph and its text; the work start restarts after a gap.
#[test]
fn the_working_indicator_keeps_its_cell_and_waits() {
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    let mut shown = Vec::new();
    let mut widths = Vec::new();
    for frame in 0..30 {
        pass(&ctx, frame, Vec::new(), |ui| {
            let row = ui.horizontal(|ui| working(ui, "job", None));
            shown.push(row.inner);
            widths.push(row.response.rect.width());
        });
    }
    // 300 ms = 18 frames at 60 Hz.
    assert!(shown[..18].iter().all(|s| !s), "{shown:?}");
    assert!(shown[18..].iter().all(|s| *s), "{shown:?}");
    assert!(
        widths.windows(2).all(|w| w[0] == w[1]),
        "the cell is reserved: {widths:?}"
    );
    // Work that stopped and started again waits again.
    pass(&ctx, 40, Vec::new(), |_| {});
    pass(&ctx, 41, Vec::new(), |_| {});
    let mut again = false;
    pass(&ctx, 42, Vec::new(), |ui| again = working(ui, "job", None));
    assert!(!again);
}

/// A locked button ignores clicks while its action is pending, so it cannot be sent twice.
#[test]
fn a_pending_action_cannot_be_sent_twice() {
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    let mut rect = egui::Rect::NOTHING;
    pass(&ctx, 0, Vec::new(), |ui| {
        rect = ui.add(egui::Button::new("Import")).rect;
    });
    let press = |pressed| egui::Event::PointerButton {
        pos: rect.center(),
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let mut clicks = Vec::new();
    for (frame, pending) in [(1, false), (3, true), (5, true)] {
        pass(
            &ctx,
            frame,
            vec![egui::Event::PointerMoved(rect.center()), press(true)],
            |ui| {
                locked_button(ui, "import", pending, egui::Button::new("Import"));
            },
        );
        let mut clicked = false;
        pass(&ctx, frame + 1, vec![press(false)], |ui| {
            clicked = locked_button(ui, "import", pending, egui::Button::new("Import"));
        });
        clicks.push(clicked);
    }
    assert_eq!(clicks, [true, false, false]);
}

/// The overlay fade on a real egui context: a popup opened by a click spends its first frame in
/// egui's invisible sizing pass (which starts the fade clock), then shows at 1/6, 2/6 ... of its
/// opacity in equal 60 Hz steps and is opaque 100 ms after it appeared; one opened from the
/// keyboard is opaque in its first visible frame.
#[test]
fn fade_overlays_dims_a_clicked_popup_only_while_it_fades() {
    fn popup_alpha(ctx: &egui::Context, frame: u32, events: Vec<egui::Event>, open: bool) -> Option<u8> {
        let mut alpha = None;
        let input = egui::RawInput {
            time: Some(at(frame)),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            if open {
                egui::Area::new(egui::Id::new("popup"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(egui::pos2(20.0, 20.0))
                    .show(ui.ctx(), |ui| {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 0.0, egui::Color32::WHITE);
                    });
            }
            fade_overlays(ui.ctx());
        });
        out.textures_delta.clear();
        for clipped in &out.shapes {
            if let egui::Shape::Rect(rect) = &clipped.shape
                && rect.rect.width() == 40.0
            {
                alpha = Some(rect.fill.a());
            }
        }
        alpha
    }
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    popup_alpha(&ctx, 0, Vec::new(), false);
    let pointer_up = egui::Event::PointerButton {
        pos: egui::pos2(5.0, 5.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    };
    popup_alpha(&ctx, 1, vec![pointer_up], false);
    let alphas: Vec<Option<u8>> = (2..10).map(|f| popup_alpha(&ctx, f, Vec::new(), true)).collect();
    assert_eq!(
        alphas,
        [
            None,
            Some(43),
            Some(85),
            Some(128),
            Some(170),
            Some(213),
            Some(255),
            Some(255)
        ]
    );
    // Closed, then reopened from the keyboard: opaque in its first frame.
    popup_alpha(&ctx, 20, Vec::new(), false);
    assert_eq!(popup_alpha(&ctx, 21, vec![key()], true), Some(255));
}

/// Status text is a glyph and words: the kit's tone glyphs, and a blank text falls back to the
/// tone's name, so a functional color never stands alone.
#[test]
fn every_tone_draws_its_glyph_and_words() {
    let glyphs: Vec<char> = Tone::ALL.iter().map(|t| t.glyph()).collect();
    assert_eq!(glyphs, ['✓', '✓', '→', '✦', '⚠', '✗']);
    assert_eq!(tone_text(Tone::Error, "Bake failed"), "✗ Bake failed");
    assert_eq!(tone_text(Tone::Warn, "  "), "⚠ warning");
    for tone in Tone::ALL {
        let text = tone_text(tone, "");
        assert!(text.starts_with(tone.glyph()) && text.len() > tone.glyph().len_utf8() + 1);
    }
    let tokens = crate::theme::ThemeTokens::regia_default();
    assert_ne!(Tone::Error.color(&tokens), Tone::Ok.color(&tokens));
}

/// The preferences reach the settings: reduced motion, density and the text-scale floor.
#[test]
fn the_preferences_drive_the_settings() {
    let mut prefs = EditorPreferences::default();
    assert_eq!(MotionSettings::from_prefs(&prefs), MotionSettings::default());
    prefs
        .set(REDUCED_MOTION_PREF, &crate::editor_prefs::PrefValue::Bool(true))
        .expect("reduced motion is a bool");
    prefs
        .set(
            DENSITY_PREF,
            &crate::editor_prefs::PrefValue::Text("comfortable".into()),
        )
        .expect("comfortable is a density");
    prefs
        .set(
            crate::editor_prefs::TEXT_SCALE_PREF,
            &crate::editor_prefs::PrefValue::Float(1.5),
        )
        .expect("1.5 is a text scale");
    let s = MotionSettings::from_prefs(&prefs);
    assert!(s.reduced_motion);
    assert_eq!(s.density, Density::Comfortable);
    assert_eq!(s.min_text_points(), 18.0);
    assert!(
        prefs
            .set(DENSITY_PREF, &crate::editor_prefs::PrefValue::Text("tiny".into()))
            .is_err()
    );
    let mut world = World::new();
    world.insert_resource(prefs);
    let ctx = egui::Context::default();
    sync(&ctx, &mut world);
    assert_eq!(world.resource::<MotionSettings>(), &s);
    assert_eq!(settings(&ctx), s);
    assert_eq!(ctx.global_style().spacing.interact_size.y, 44.0);
}

/// Hovers a button from frame `start` (the pointer comes from an empty spot, so the hover is a
/// fresh one) and returns how many frames after the pointer reached the button its tooltip
/// showed; `None` when it did not show within `limit` frames.
fn frames_until_tooltip(ctx: &egui::Context, start: u32, limit: u32) -> Option<u32> {
    let mut rect = egui::Rect::NOTHING;
    pass(
        ctx,
        start,
        vec![egui::Event::PointerMoved(egui::pos2(700.0, 500.0))],
        |ui| rect = ui.button("Save").rect,
    );
    for step in 1..=limit {
        let events = if step == 1 {
            vec![egui::Event::PointerMoved(rect.center())]
        } else {
            Vec::new()
        };
        let mut shown = false;
        pass(ctx, start + step, events, |ui| {
            ui.button("Save").on_hover_ui(|ui| {
                shown = true;
                ui.label("Saves the level");
            });
        });
        if shown {
            return Some(step - 1);
        }
    }
    None
}

/// The tooltip delay is the preference `appearance.tooltip_delay`: `short` 0.25 s, `normal`
/// 0.5 s (the default), `long` 1.5 s and `off` (no hover tooltip at all, however long the
/// pointer rests), each delay counted from the moment egui sees the pointer at rest on the
/// button. A change applies to the running editor on the next pass, and an unknown value
/// is refused without changing anything.
#[test]
fn the_tooltip_delay_preference_applies_live() {
    const KEY: &str = "appearance.tooltip_delay";
    let mut world = World::new();
    world.insert_resource(EditorPreferences::default());
    let ctx = egui::Context::default();
    sync(&ctx, &mut world);
    assert_eq!(ctx.global_style().interaction.tooltip_delay, 0.5);
    // egui counts the pointer as moving while its 0.1 s position history still holds the jump
    // onto the button, so the delay starts up to 6 frames (at 60 per second) after the move.
    let normal = frames_until_tooltip(&ctx, 0, 600).expect("the default delay shows the tooltip");
    assert!((30..=37).contains(&normal), "normal showed after {normal} frames");
    // The other delays are measured against `normal`, which cancels that fixed offset:
    // `long` is 1 s (60 frames) later and `short` 0.25 s (15 frames) earlier, one frame either way.
    let cases: [(&str, Option<std::ops::RangeInclusive<u32>>); 4] = [
        ("long", Some(normal + 59..=normal + 61)),
        ("off", None),
        ("short", Some(normal - 16..=normal - 14)),
        ("normal", Some(normal..=normal)),
    ];
    for (round, (value, want)) in cases.into_iter().enumerate() {
        world
            .resource_mut::<EditorPreferences>()
            .set(KEY, &crate::editor_prefs::PrefValue::Text(value.into()))
            .unwrap_or_else(|e| panic!("{value} is a tooltip delay: {e:?}"));
        // The same context, no restart: the next sync applies the preference.
        sync(&ctx, &mut world);
        let start = 1000 * (round as u32 + 1);
        let shown = frames_until_tooltip(&ctx, start, 600);
        match want {
            Some(range) => {
                let frames = shown.unwrap_or_else(|| panic!("{value}: no tooltip"));
                assert!(range.contains(&frames), "{value} showed after {frames} frames");
            }
            None => {
                assert_eq!(shown, None, "{value} still showed a tooltip");
                assert_eq!(ctx.global_style().interaction.tooltip_grace_time, 0.0);
            }
        }
    }
    assert!(
        world
            .resource_mut::<EditorPreferences>()
            .set(KEY, &crate::editor_prefs::PrefValue::Text("forever".into()))
            .is_err()
    );
    sync(&ctx, &mut world);
    assert_eq!(ctx.global_style().interaction.tooltip_delay, 0.5);
}

/// Source guard: no egui spinner or animated progress bar is left in the editor (they loop
/// continuously, ignore the 300 ms delay and reduced motion), and no literal text size under
/// 12 points.
#[test]
fn the_editor_source_uses_only_the_house_loops_and_readable_sizes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("src is readable").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    let banned = [
        ["ui.", "spinner()"].concat(),
        ["egui::", "Spinner::new"].concat(),
        [".animate(", "true)"].concat(),
        [".animate(", "task"].concat(),
    ];
    let mut found = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).expect("source is UTF-8");
        for (n, line) in text.lines().enumerate() {
            for pattern in &banned {
                if line.contains(pattern.as_str()) {
                    found.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
                }
            }
            for ctor in ["FontId::proportional(", "FontId::monospace(", "FontId::new("] {
                if let Some(at) = line.find(ctor) {
                    let rest = &line[at + ctor.len()..];
                    let digits: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_digit() || *c == '.')
                        .collect();
                    if let Ok(size) = digits.parse::<f32>()
                        && size < MIN_TEXT_POINTS
                    {
                        found.push(format!("{}:{}: {}", file.display(), n + 1, line.trim()));
                    }
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "replace with brand_motion:\n{}",
        found.join("\n")
    );
}

/// The stepping block reads at 3:1 or more against what is behind it in every built-in look: the
/// filled track, or the panel inside an outlined track (high contrast's yellow signal on its white
/// line is 1.07:1, so its track is an outline).
#[test]
fn the_progress_block_reads_in_every_built_in_look() {
    use crate::a11y_audit::contrast_ratio;
    for choice in ["default", "amoled-night", "paper", "high-contrast"] {
        let (tokens, _) =
            crate::theme::builtin_editor_theme(choice).unwrap_or_else(|e| panic!("{choice}: {e}"));
        let behind = match progress_track(&tokens) {
            ProgressTrack::Filled(color) => color,
            ProgressTrack::Outlined(_) => tokens.panel,
        };
        let ratio = contrast_ratio(tokens.signal, behind);
        assert!(
            ratio >= 3.0,
            "{choice}: block {:?} on {behind:?} is {ratio:.2}:1",
            tokens.signal
        );
        // The spinner and tone words draw in text and accent colors already checked by the
        // theme's contrast test; the spinner uses the body text color on the panel.
        assert!(
            contrast_ratio(tokens.text, tokens.panel) >= 4.5,
            "{choice}: spinner text"
        );
    }
    let (high, _) = crate::theme::builtin_editor_theme("high-contrast").expect("built in");
    assert!(matches!(progress_track(&high), ProgressTrack::Outlined(_)));
}

/// A menu opened by a click and closed by a later click fades out over 100 ms: full opacity in
/// the pass it disappears, then down in equal 60 Hz steps to nothing six frames later, when its
/// fading copy is dropped.
#[test]
fn a_pointer_closed_menu_fades_out_linearly_over_100_ms() {
    let menu = layer(egui::Order::Foreground, "menu");
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[], false, &[], true);
    fades.step(at(1), &[click()], false, &[menu], false);
    fades.step(at(20), &[], false, &[menu], false);
    // The click on an item lands while the menu still draws; it is gone the next pass.
    fades.step(at(30), &[click()], false, &[menu], false);
    let mut seen = Vec::new();
    for frame in 31..40 {
        let open = fades.step(at(frame), &[], false, &[], false);
        assert!(open.is_empty());
        seen.push(fades.closing_opacities(at(frame)));
    }
    for (i, closing) in seen.iter().enumerate() {
        let want = 1.0 - (i as f64 * FRAME / OVERLAY_FADE_SECS) as f32;
        if i < 6 {
            assert_eq!(closing.len(), 1, "frame {i}: {closing:?}");
            assert_eq!(closing[0].0, menu);
            assert!(
                (closing[0].1 - want).abs() < 1e-4,
                "frame {i}: {closing:?} vs {want}"
            );
        } else {
            assert!(closing.is_empty(), "frame {i}: {closing:?}");
        }
    }
    assert_eq!(seen[0][0].1, 1.0);
    assert!(fades.closing.is_empty(), "the copy is dropped once invisible");
    assert_eq!(fade_out_opacity(0.0), 1.0);
    assert_eq!(fade_out_opacity(OVERLAY_FADE_SECS), 0.0);
    assert_eq!(fade_out_opacity(f64::NAN), 0.0);
}

/// Closing without the pointer is instant: from the keyboard, by an agent or a program (no press
/// or release since it opened, even soon after the click that opened it), under reduced motion
/// (which also ends a fade-out in progress), and for windows and tooltips.
#[test]
fn keyboard_agent_reduced_motion_window_and_tooltip_closes_are_instant() {
    let menu = layer(egui::Order::Foreground, "menu");
    let open_by_click = |reduced: bool| {
        let mut fades = OverlayFades::default();
        fades.step(at(0), &[], reduced, &[], true);
        fades.step(at(1), &[click()], reduced, &[menu], false);
        fades.step(at(20), &[], reduced, &[menu], false);
        fades
    };
    // Keyboard: Escape (any key) after the last click.
    let mut fades = open_by_click(false);
    fades.step(at(30), &[click()], false, &[menu], false);
    fades.step(at(31), &[key()], false, &[menu], false);
    fades.step(at(32), &[], false, &[], false);
    assert_eq!(fades.closing_opacities(at(32)), []);
    // An agent or a program: no press or release since the menu opened.
    let mut fades = open_by_click(false);
    fades.step(at(25), &[], false, &[], false);
    assert_eq!(fades.closing_opacities(at(25)), []);
    // Reduced motion.
    let mut fades = open_by_click(true);
    fades.step(at(30), &[click()], true, &[menu], false);
    fades.step(at(31), &[], true, &[], false);
    assert_eq!(fades.closing_opacities(at(31)), []);
    // Reduced motion switched on during a fade-out ends it.
    let mut fades = open_by_click(false);
    fades.step(at(30), &[click()], false, &[menu], false);
    fades.step(at(31), &[], false, &[], false);
    assert_eq!(fades.closing_opacities(at(31)).len(), 1);
    fades.step(at(32), &[], true, &[], false);
    assert_eq!(fades.closing_opacities(at(32)), []);
    // Windows and tooltips.
    for other in [
        layer(egui::Order::Middle, "window"),
        layer(egui::Order::Tooltip, "tip"),
    ] {
        assert!(!fades_out(other));
        let mut fades = OverlayFades::default();
        fades.step(at(0), &[], false, &[], true);
        fades.step(at(1), &[click()], false, &[other], false);
        fades.step(at(30), &[click()], false, &[other], false);
        fades.step(at(31), &[], false, &[], false);
        assert_eq!(fades.closing_opacities(at(31)), [], "{other:?}");
    }
    assert!(fades_out(menu));
}

/// A menu reopened while its copy fades out drops the copy at once and follows the fade-in rule.
#[test]
fn a_reopened_menu_drops_its_fading_copy() {
    let menu = layer(egui::Order::Foreground, "menu");
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[], false, &[], true);
    fades.step(at(1), &[click()], false, &[menu], false);
    fades.step(at(30), &[click()], false, &[menu], false);
    fades.step(at(31), &[], false, &[], false);
    assert_eq!(fades.closing_opacities(at(31)), [(menu, 1.0)]);
    assert_eq!(
        fades.step(at(32), &[click()], false, &[menu], false),
        [(menu, 0.0)]
    );
    assert_eq!(fades.closing_opacities(at(32)), []);
    assert_eq!(fades.open_opacities(at(32)), [(menu, 0.0)]);
    // The fading copy lives on its own layer of the same order, which is no area.
    let ghost = closing_layer(menu);
    assert_eq!(ghost.order, menu.order);
    assert_ne!(ghost, menu);
}

/// A menu closed by a click while it still fades in fades out from the opacity it last drew at,
/// never jumping up to full opacity, and is gone as much sooner as it was fainter.
#[test]
fn a_menu_closed_during_its_fade_in_fades_out_from_its_last_opacity() {
    let menu = layer(egui::Order::Foreground, "menu");
    let mut fades = OverlayFades::default();
    fades.step(at(0), &[], false, &[], true);
    assert_eq!(
        fades.step(at(1), &[click()], false, &[menu], false),
        [(menu, 0.0)]
    );
    fades.step(at(2), &[], false, &[menu], false);
    // The closing click lands two frames into the fade-in, at a third of full opacity.
    let shown = fades.step(at(3), &[click()], false, &[menu], false);
    assert_eq!(shown.len(), 1);
    let last = shown[0].1;
    assert!((last - 2.0 / 6.0).abs() < 1e-4, "{shown:?}");
    let mut seen = Vec::new();
    for frame in 4..8 {
        assert!(fades.step(at(frame), &[], false, &[], false).is_empty());
        seen.push(fades.closing_opacities(at(frame)));
    }
    for (i, want) in [2.0 / 6.0, 1.0 / 6.0].into_iter().enumerate() {
        assert_eq!(seen[i].len(), 1, "frame {i}: {seen:?}");
        assert_eq!(seen[i][0].0, menu);
        assert!(
            (seen[i][0].1 - want).abs() < 1e-4,
            "frame {i}: {seen:?} vs {want}"
        );
        assert!(seen[i][0].1 <= last + 1e-4, "never brighter than last drawn");
    }
    assert!(seen[2..].iter().all(Vec::is_empty), "{seen:?}");
    assert!(fades.closing.is_empty(), "the copy is dropped once invisible");
}

/// One headless pass that draws the 40-point white popup when `open` and runs the fades; returns
/// the strongest alpha of a 40-point-wide rectangle in the output (the popup or its fading copy).
fn popup_pass(ctx: &egui::Context, frame: u32, events: Vec<egui::Event>, open: bool) -> Option<u8> {
    let input = egui::RawInput {
        time: Some(at(frame)),
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(400.0, 300.0),
        )),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(input, |ui| {
        if open {
            egui::Area::new(egui::Id::new("popup"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(20.0, 20.0))
                .show(ui.ctx(), |ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 0.0, egui::Color32::WHITE);
                });
        }
        fade_overlays(ui.ctx());
    });
    out.textures_delta.clear();
    out.shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect) if rect.rect.width() == 40.0 => Some(rect.fill.a()),
            _ => None,
        })
        .max()
}

fn release() -> egui::Event {
    egui::Event::PointerButton {
        pos: egui::pos2(5.0, 5.0),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    }
}

/// Opens the test popup by a click at frame 1 and keeps it open through frame 29.
fn open_popup(ctx: &egui::Context) {
    popup_pass(ctx, 0, Vec::new(), false);
    popup_pass(ctx, 1, vec![release()], false);
    for frame in 2..30 {
        popup_pass(ctx, frame, Vec::new(), true);
    }
}

/// The fade-out on a real egui context: a popup closed by a click keeps drawing from its last
/// pass's copy at 255, 213, 170, 128, 85 and 43 alpha in 60 Hz steps, then is gone; the copy is
/// on a layer that takes no pointer input, and the status reports it closing with its region.
/// Under reduced motion, or closed from the keyboard, it is gone at once.
#[test]
fn fade_overlays_fades_a_click_closed_popup_out_on_a_paint_only_layer() {
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    open_popup(&ctx);
    assert_eq!(popup_pass(&ctx, 30, vec![release()], true), Some(255));
    let mut alphas = Vec::new();
    for frame in 31..39 {
        alphas.push(popup_pass(&ctx, frame, Vec::new(), false));
        if frame == 33 {
            let status = overlay_status(&ctx);
            assert!(status.open.is_empty(), "{status:?}");
            assert_eq!(status.closing.len(), 1, "{status:?}");
            assert_eq!(status.closing[0].kind, "popup");
            assert!(status.closing[0].fading);
            assert_eq!(status.backdrops.len(), 1, "{status:?}");
            assert_eq!(status.backdrops[0].rect, [20.0, 20.0, 60.0, 60.0]);
            assert_eq!(status.backdrops[0].blur_points, BACKDROP_BLUR_POINTS);
            // The fading copy is drawn but is no area: the pointer over it reaches no overlay.
            let under = ctx.layer_id_at(egui::pos2(40.0, 40.0));
            assert!(
                under.is_none_or(|l| l.order != egui::Order::Foreground),
                "{under:?}"
            );
        }
    }
    assert_eq!(
        alphas,
        [
            Some(255),
            Some(213),
            Some(170),
            Some(128),
            Some(85),
            Some(43),
            None,
            None
        ]
    );
    assert!(overlay_status(&ctx).closing.is_empty());

    // Closed from the keyboard: gone at once.
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    open_popup(&ctx);
    popup_pass(&ctx, 30, vec![key()], true);
    assert_eq!(popup_pass(&ctx, 31, Vec::new(), false), None);

    // Reduced motion: gone at once.
    let ctx = egui::Context::default();
    apply_style(
        &ctx,
        MotionSettings {
            reduced_motion: true,
            ..MotionSettings::default()
        },
    );
    open_popup(&ctx);
    popup_pass(&ctx, 30, vec![release()], true);
    assert_eq!(popup_pass(&ctx, 31, Vec::new(), false), None);
    let status = overlay_status(&ctx);
    assert!(status.reduced_motion);
    assert!(status.closing.is_empty(), "{status:?}");
}

/// A real egui menu (`menu_button`) opened by a click and closed by a click outside it fades out:
/// the pass after it closes, the status lists it closing as a popup, and it is gone 100 ms later.
#[test]
fn a_real_menu_closed_by_a_click_outside_fades_out() {
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    let run_menu = |frame: u32, events: Vec<egui::Event>| {
        let mut button = egui::Rect::NOTHING;
        pass(&ctx, frame, events, |ui| {
            let response = ui.menu_button("File", |ui| {
                let _ = ui.button("Open");
                let _ = ui.button("Save");
            });
            button = response.response.rect;
            fade_overlays(ui.ctx());
        });
        (overlay_status(&ctx), button)
    };
    let run = |frame: u32, events: Vec<egui::Event>| run_menu(frame, events).0;
    let at_button = run_menu(0, Vec::new()).1.center();
    let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    run(
        1,
        vec![egui::Event::PointerMoved(at_button), press(at_button, true)],
    );
    run(2, vec![press(at_button, false)]);
    let mut opened = false;
    for frame in 3..20 {
        opened |= run(frame, Vec::new()).open.iter().any(|o| o.kind == "popup");
    }
    assert!(opened, "the menu opened");
    let outside = egui::pos2(700.0, 500.0);
    run(20, vec![egui::Event::PointerMoved(outside), press(outside, true)]);
    let mut closing_seen = false;
    let mut last = OverlayMotionStatus::default();
    for frame in 21..40 {
        let events = if frame == 21 {
            vec![press(outside, false)]
        } else {
            Vec::new()
        };
        last = run(frame, events);
        closing_seen |= last.closing.iter().any(|c| c.kind == "popup");
    }
    assert!(closing_seen, "the menu faded out");
    assert!(
        last.closing.is_empty() && last.open.iter().all(|o| o.kind != "popup"),
        "{last:?}"
    );
}

/// `editor.overlay_motion` answers through the editor's method table: with no pass published it
/// reports nothing open and the world's reduced-motion setting; after [`publish_status`] it
/// reports a fading-out popup with its region.
#[test]
fn the_overlay_motion_method_reports_open_and_closing_overlays() {
    let call = |world: &mut World| {
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.overlay_motion")
            .expect("registered");
        handler(world, &serde_json::json!({})).expect("read-only, no refusals")
    };
    let mut world = World::new();
    world.insert_resource(MotionSettings {
        reduced_motion: true,
        ..MotionSettings::default()
    });
    let empty = call(&mut world);
    assert_eq!(empty["reduced_motion"], true, "{empty}");
    assert_eq!(empty["open"], serde_json::json!([]), "{empty}");
    assert_eq!(empty["fade_ms"], 100, "{empty}");
    assert_eq!(empty["backdrop_blur_drawn"], false, "{empty}");

    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    open_popup(&ctx);
    popup_pass(&ctx, 30, vec![release()], true);
    popup_pass(&ctx, 31, Vec::new(), false);
    publish_status(&ctx, &mut world);
    let out = call(&mut world);
    assert_eq!(out["reduced_motion"], false, "{out}");
    assert_eq!(out["modality"], "pointer", "{out}");
    assert_eq!(out["closing"][0]["kind"], "popup", "{out}");
    assert_eq!(out["closing"][0]["opacity"], 1.0, "{out}");
    assert_eq!(
        out["backdrops"][0]["rect"],
        serde_json::json!([20.0, 20.0, 60.0, 60.0]),
        "{out}"
    );
    assert_eq!(out["backdrops"][0]["blur_points"], 8.0, "{out}");
}

/// The reported blur radius is the theme's, the one the backdrops are drawn with.
#[test]
fn the_overlay_status_reports_the_themes_blur_radius() {
    let ctx = egui::Context::default();
    apply_style(&ctx, MotionSettings::default());
    let mut tokens = (*crate::theme::ui_tokens(&ctx)).clone();
    tokens.metrics.backdrop_blur_points = 12.0;
    crate::theme::apply(&ctx, &tokens);
    open_popup(&ctx);
    let status = overlay_status(&ctx);
    assert_eq!(status.backdrops.len(), 1, "{status:?}");
    assert_eq!(status.backdrops[0].blur_points, 12.0);
}
