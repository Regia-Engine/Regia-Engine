// SPDX-License-Identifier: MPL-2.0
//! Animation curve adapter for the shared curve widget.

use regia_animation::curve::{Curve, CurveKeyKind};
use regia_framework::sequencer::Ease;
use regia_framework::sequencer::edit::{KeyEdit, TangentEdit};

use super::view2d::View2d;
use crate::curve_widget::{self, Action, Hit, Options, Side};

pub use crate::curve_cleanup::{CleanupReport, CleanupTool, Retime};
pub use crate::curve_views::{CurveDisplay, CurveLayout};
pub use crate::curve_widget::{
    HANDLE_RADIUS, KEY_SIZE, KEY_TIME_STEP, MultiCurve, curve_color, curve_palette, frame_all,
    handle_position, key_points, paint_background_curve, slope_from_handle,
};

/// An edit the user made on the curve this frame.
#[derive(Clone, Debug, PartialEq)]
pub enum CurveAction {
    /// Key `index` moved to `(location, value)`.
    Move(usize, f32, f32),
    /// Add a key at `(location, value)`.
    Add(f32, f32),
    /// Remove key `index`.
    Remove(usize),
    /// Change key `index`'s interpolation.
    SetKind(usize, CurveKeyKind),
    /// Scrub the playhead to a location.
    Scrub(f32),
    /// Run a clean-up tool on keys `span` (inclusive), or on every key when `None`.
    Cleanup {
        /// The tool and its parameter.
        tool: CleanupTool,
        /// The first and last key the tool works on.
        span: Option<(usize, usize)>,
    },
    /// Retime and rescale a key range (the retime box).
    Retime(Retime),
}

/// What a pointer position hits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pick {
    /// A key.
    Key(usize),
    /// A key's left tangent handle.
    LeftTangent(usize),
    /// A key's right tangent handle.
    RightTangent(usize),
}

/// Finds what `pos` hits (keys first, then handles).
#[must_use]
pub fn pick(curve: &Curve, view: &View2d, pos: egui::Pos2) -> Option<Pick> {
    curve_widget::pick(curve, view, pos).map(|hit| match hit {
        Hit::Key(i) => Pick::Key(i),
        Hit::Tangent(i, Side::In) => Pick::LeftTangent(i),
        Hit::Tangent(i, Side::Out) => Pick::RightTangent(i),
    })
}

/// Draws the shared widget for an animation curve and returns at most one action. It offers no
/// Clean up menu or retime box, so it never returns `CurveAction::Cleanup` or `CurveAction::Retime`.
pub fn curve_editor(
    ui: &mut egui::Ui,
    id: egui::Id,
    curve: &Curve,
    view: &mut View2d,
    selected: &mut Option<usize>,
    playhead: Option<f32>,
) -> Option<CurveAction> {
    let color = crate::theme::ui_tokens(ui.ctx()).accents.select;
    curve_widget::show(
        ui,
        id,
        curve,
        view,
        selected,
        Options {
            playhead,
            background: &[],
            list: curve_widget::KeyList::Animation,
            color,
            display: None,
            // The callers of this wrapper edit through key edits only.
            cleanup: false,
        },
    )
    .action
    .and_then(action_of)
}

pub(crate) fn action_of(action: Action) -> Option<CurveAction> {
    Some(match action {
        Action::Scrub(time) => CurveAction::Scrub(time),
        Action::Edit(KeyEdit::Move { index, time, value }) => CurveAction::Move(index, time, value),
        Action::Edit(KeyEdit::Add { time, value }) => CurveAction::Add(time, value),
        Action::Edit(KeyEdit::Remove { index }) => CurveAction::Remove(index),
        Action::Edit(KeyEdit::Ease { index, ease }) => CurveAction::SetKind(
            index,
            match ease {
                Ease::Step => CurveKeyKind::Constant,
                Ease::Linear => CurveKeyKind::Linear,
                Ease::Smooth | Ease::Bezier => CurveKeyKind::cubic_from_angles(0.0, 0.0),
            },
        ),
        Action::Edit(KeyEdit::Tangent { index, tangent }) => {
            let (left_tangent, right_tangent) = match tangent {
                TangentEdit::Aligned(slope) => (slope, slope),
                TangentEdit::Broken(left, right) => (left, right),
                TangentEdit::Flat => (0.0, 0.0),
                TangentEdit::Auto | TangentEdit::Linear => return None,
            };
            CurveAction::SetKind(
                index,
                CurveKeyKind::Cubic {
                    left_tangent,
                    right_tangent,
                },
            )
        }
        Action::Edit(KeyEdit::Weights { .. }) => return None,
        Action::Cleanup { tool, span } => CurveAction::Cleanup { tool, span },
        Action::Retime(retime) => CurveAction::Retime(retime),
    })
}

/// How far Alt+Up / Alt+Down move a key's value: a twentieth of the curve's value span (at least
/// 0.01; Shift: four times).
#[must_use]
pub fn key_value_step(curve: &Curve) -> f32 {
    curve_widget::value_step(curve)
}

impl MultiCurve {
    /// Drops an edit of a locked curve (scrubbing still works).
    #[must_use]
    pub fn filter(&self, key: &str, action: Option<CurveAction>) -> Option<CurveAction> {
        match action {
            Some(CurveAction::Scrub(t)) => Some(CurveAction::Scrub(t)),
            Some(_) if self.is_locked(key) => None,
            other => other,
        }
    }
}

/// Applies an action to a curve (the pending edit's body). Returns the moved key's new index.
pub fn apply_action(curve: &mut Curve, action: &CurveAction) -> Result<Option<usize>, String> {
    apply_action_report(curve, action).map(|(selected, _)| selected)
}

/// Applies an action to a curve and also returns the [`CleanupReport`] for clean-up and retime
/// actions so callers can rewrite the widget's picked key range.
pub(crate) fn apply_action_report(
    curve: &mut Curve,
    action: &CurveAction,
) -> Result<(Option<usize>, Option<CleanupReport>), String> {
    // A non-finite key (a NaN typed into a field, a drag that divided by zero) sorts
    // inconsistently and makes `value_at` sample NaN that bakes into the clip (audit-gameplay Low).
    if let CurveAction::Move(_, loc, val) | CurveAction::Add(loc, val) = action
        && !(loc.is_finite() && val.is_finite())
    {
        return Err(format!("a key needs a finite time and value, got ({loc}, {val})"));
    }
    match action {
        CurveAction::Move(i, loc, val) => curve
            .move_key(*i, *loc, *val)
            .map(|i| (Some(i), None))
            .ok_or_else(|| format!("no key {i}")),
        CurveAction::Add(loc, val) => Ok((
            Some(curve.add_key(regia_animation::curve::CurveKey::new(
                *loc,
                *val,
                CurveKeyKind::Linear,
            ))),
            None,
        )),
        CurveAction::Remove(i) => curve
            .remove_key(*i)
            .map(|_| (None, None))
            .ok_or_else(|| format!("no key {i}")),
        CurveAction::SetKind(i, kind) => {
            let key = curve.keys.get_mut(*i).ok_or_else(|| format!("no key {i}"))?;
            key.kind = *kind;
            Ok((Some(*i), None))
        }
        CurveAction::Scrub(_) => Ok((None, None)),
        CurveAction::Cleanup { tool, span } => crate::curve_cleanup::cleanup(curve, *tool, *span)
            .map(|report| (Some(report.first), Some(report)))
            .map_err(|e| e.message),
        CurveAction::Retime(retime) => crate::curve_cleanup::retime(curve, retime, 0)
            .map(|report| (Some(report.first), Some(report)))
            .map_err(|e| e.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_animation::curve::CurveKey;

    #[test]
    fn handles_encode_slopes_and_picking_finds_keys() {
        let mut view = View2d {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0)),
            ..View2d::default()
        };
        view.zoom_to_fit([0.0, 0.0, 2.0, 1.0], 0.0);
        let key = view.to_screen(egui::vec2(1.0, 0.5));
        for slope in [-2.0f32, 0.0, 0.7, 3.0] {
            let h = handle_position(&view, key, slope, 1.0);
            assert!((key.distance(h) - HANDLE_RADIUS).abs() < 1e-3);
            assert!(
                (slope_from_handle(&view, key, h) - slope).abs() < 1e-3,
                "slope {slope}"
            );
        }
        let curve = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 0.5, CurveKeyKind::cubic_from_angles(0.3, 0.3)),
        ]);
        assert_eq!(pick(&curve, &view, key), Some(Pick::Key(1)));
        let right = handle_position(&view, key, 0.3f32.tan(), 1.0);
        assert_eq!(pick(&curve, &view, right), Some(Pick::RightTangent(1)));
        assert_eq!(pick(&curve, &view, egui::pos2(390.0, 5.0)), None);

        let mut c = curve.clone();
        assert_eq!(
            apply_action(&mut c, &CurveAction::Add(0.5, 1.0)).expect("add"),
            Some(1)
        );
        assert_eq!(
            apply_action(&mut c, &CurveAction::Move(1, 1.5, 0.0)).expect("move"),
            Some(2)
        );
        assert!(apply_action(&mut c, &CurveAction::Remove(9)).is_err());
        let keys = c.keys.clone();
        for bad in [
            CurveAction::Add(f32::NAN, 1.0),
            CurveAction::Add(0.5, f32::INFINITY),
            CurveAction::Move(0, f32::NAN, 0.0),
        ] {
            assert!(apply_action(&mut c, &bad).is_err(), "{bad:?}");
        }
        assert_eq!(c.keys, keys, "a refused key changes nothing");
        apply_action(&mut c, &CurveAction::SetKind(0, CurveKeyKind::Constant)).expect("kind");
        assert_eq!(c.keys[0].kind, CurveKeyKind::Constant);
    }

    /// FU-5: the key list selects a key (Enter: the click's selection), moves it in time and
    /// value (Right, Alt+Up: the drag's `Move`) and removes another (Delete: the menu's `Remove`);
    /// the curve after `apply_action` equals the one the mouse's actions build.
    #[test]
    fn the_key_list_edits_by_keyboard_what_the_mouse_edits() {
        use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};
        use egui::{Key, Modifiers};
        const SIZE: [f32; 2] = [500.0, 500.0];
        let start = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 0.5, CurveKeyKind::Linear),
        ]);
        let step = key_value_step(&start);
        let mut mouse = start.clone();
        for action in [
            CurveAction::Move(1, 1.0 + KEY_TIME_STEP, 0.5),
            CurveAction::Move(1, 1.0 + KEY_TIME_STEP, 0.5 + step),
            CurveAction::Remove(0),
        ] {
            apply_action(&mut mouse, &action).expect("mouse action");
        }

        let mut curve = start.clone();
        let mut view = View2d::default();
        let mut selected = None;
        let ctx = egui::Context::default();
        let run =
            |events: Vec<egui::Event>, curve: &mut Curve, view: &mut View2d, selected: &mut Option<usize>| {
                let mut got = None;
                let update = frame(&ctx, SIZE, events, |ui| {
                    got = curve_editor(ui, egui::Id::new("curve"), curve, view, selected, None);
                });
                if let Some(action) = got.as_ref().filter(|a| !matches!(a, CurveAction::Scrub(_))) {
                    apply_action(curve, action).expect("keyboard action");
                }
                update
            };
        let first = run(vec![], &mut curve, &mut view, &mut selected);
        assert!(
            labels_of(&first, egui::accesskit::Role::Canvas).contains(&"Curve canvas, 2 keys".to_string())
        );
        tab_to(
            &ctx,
            SIZE,
            "Key 2 of 2: 1.00 s, value 0.50, linear",
            false,
            10,
            |ui| {
                let _ = curve_editor(ui, egui::Id::new("curve"), &curve, &mut view, &mut selected, None);
            },
        );
        run(
            vec![key(Key::Enter, Modifiers::NONE)],
            &mut curve,
            &mut view,
            &mut selected,
        );
        assert_eq!(selected, Some(1), "Enter selects");
        run(
            vec![key(Key::ArrowRight, Modifiers::NONE)],
            &mut curve,
            &mut view,
            &mut selected,
        );
        run(
            vec![key(Key::ArrowUp, Modifiers::ALT)],
            &mut curve,
            &mut view,
            &mut selected,
        );
        run(
            vec![key(Key::ArrowUp, Modifiers::NONE)],
            &mut curve,
            &mut view,
            &mut selected,
        );
        run(vec![], &mut curve, &mut view, &mut selected);
        run(
            vec![key(Key::Delete, Modifiers::NONE)],
            &mut curve,
            &mut view,
            &mut selected,
        );
        assert_eq!(curve.keys, mouse.keys);
    }
}

#[cfg(test)]
mod multi_curve_tests {
    use super::*;
    use regia_animation::curve::CurveKey;

    #[test]
    fn visibility_locks_palette_and_frame_all() {
        let mut multi = MultiCurve::default();
        assert!(multi.visible("curve:a") && !multi.is_locked("curve:a"));
        multi.set_visible("curve:a", false);
        multi.set_locked("curve:b", true);
        assert!(!multi.visible("curve:a"));
        assert!(multi.is_locked("curve:b"));
        let edit = Some(CurveAction::Move(0, 1.0, 1.0));
        assert_eq!(
            multi.filter("curve:b", edit.clone()),
            None,
            "a locked curve is not edited"
        );
        assert_eq!(
            multi.filter("curve:b", Some(CurveAction::Scrub(0.5))),
            Some(CurveAction::Scrub(0.5)),
            "a locked curve still scrubs"
        );
        assert_eq!(multi.filter("curve:a", edit.clone()), edit);
        multi.set_visible("curve:a", true);
        multi.set_locked("curve:b", false);
        assert_eq!(multi, MultiCurve::default());

        let tokens = crate::theme::ThemeTokens::regia_default();
        let palette = curve_palette(&tokens);
        assert!(palette.len() >= 8);
        assert_eq!(curve_color(&tokens, palette.len()), palette[0], "wraps");
        assert_ne!(curve_color(&tokens, 0), curve_color(&tokens, 1));

        let a = Curve::from(vec![
            CurveKey::new(0.0, -1.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 0.0, CurveKeyKind::Linear),
        ]);
        let b = Curve::from(vec![CurveKey::new(3.0, 5.0, CurveKeyKind::Linear)]);
        let (pa, pb) = (key_points(&a), key_points(&b));
        assert_eq!(frame_all([pa.as_slice(), pb.as_slice()]), [0.0, -1.0, 3.0, 5.0]);
        assert_eq!(
            frame_all(std::iter::empty::<&[(f32, f32)]>()),
            [0.0, 0.0, 1.0, 1.0]
        );
    }
}
