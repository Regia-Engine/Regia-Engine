// SPDX-License-Identifier: MPL-2.0
//! Animation curve adapter for the shared curve widget.

use regia_animation::curve::{Curve, CurveKey, CurveKeyKind};
use regia_animation::curve_tangents::{
    CurveKeyHandles, TangentMode, euler_filter_curve, infer_handle, infer_handles, resolved_kind,
    sanitize_weight,
};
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
    /// Set key `index`'s tangent mode. Automatic modes recompute the slopes.
    SetMode(usize, TangentMode),
    /// Set key `index`'s handle weights. Non-finite weights become the unweighted default.
    SetWeights {
        /// Key index.
        index: usize,
        /// Incoming weight.
        left: f32,
        /// Outgoing weight.
        right: f32,
    },
    /// Write slopes and a mode. Aligned copies `left` onto both sides.
    SetTangents {
        /// Key index.
        index: usize,
        /// Tangent mode to store.
        mode: TangentMode,
        /// Incoming slope, or the shared slope when `mode` is aligned.
        left: f32,
        /// Outgoing slope. Ignored for automatic and aligned modes.
        right: f32,
    },
    /// Unwrap rotation values by `period` (degrees use 360).
    EulerFilter(f32),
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
        Action::Edit(KeyEdit::Tangent { index, tangent }) => match tangent {
            TangentEdit::Auto => CurveAction::SetMode(index, TangentMode::Auto),
            TangentEdit::Linear => CurveAction::SetMode(index, TangentMode::Linear),
            TangentEdit::Flat => CurveAction::SetTangents {
                index,
                mode: TangentMode::Aligned,
                left: 0.0,
                right: 0.0,
            },
            TangentEdit::Aligned(slope) => CurveAction::SetTangents {
                index,
                mode: TangentMode::Aligned,
                left: slope,
                right: slope,
            },
            TangentEdit::Broken(left, right) => CurveAction::SetTangents {
                index,
                mode: TangentMode::Broken,
                left,
                right,
            },
        },
        Action::Edit(KeyEdit::Weights { index, weights }) => {
            let (left, right) = weights.unwrap_or((
                regia_animation::curve_tangents::UNWEIGHTED_TANGENT_WEIGHT,
                regia_animation::curve_tangents::UNWEIGHTED_TANGENT_WEIGHT,
            ));
            CurveAction::SetWeights { index, left, right }
        }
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

/// Snaps `value` to a multiple of `step`. A non-positive or non-finite step leaves `value` as it is.
#[must_use]
pub fn snap_scalar(value: f32, step: f32) -> f32 {
    if !value.is_finite() || !step.is_finite() || step <= 0.0 {
        return value;
    }
    (value / step).round() * step
}

/// Snaps a move or an add. Other actions pass through.
#[must_use]
pub fn snap_action(action: CurveAction, snap_time: f32, snap_value: f32) -> CurveAction {
    match action {
        CurveAction::Move(index, time, value) => CurveAction::Move(
            index,
            snap_scalar(time, snap_time),
            snap_scalar(value, snap_value),
        ),
        CurveAction::Add(time, value) => {
            CurveAction::Add(snap_scalar(time, snap_time), snap_scalar(value, snap_value))
        }
        other => other,
    }
}

/// Key indices whose screen position lies inside `rect`.
#[must_use]
pub fn keys_in_screen_rect(curve: &Curve, view: &View2d, rect: egui::Rect) -> Vec<usize> {
    curve
        .keys
        .iter()
        .enumerate()
        .filter_map(|(index, key)| {
            let point = view.to_screen(egui::vec2(key.location, key.value));
            rect.contains(point).then_some(index)
        })
        .collect()
}

fn handles_aligned(curve: &Curve, handles: &[CurveKeyHandles]) -> bool {
    !handles.is_empty() && handles.len() == curve.keys.len()
}

fn repair_handles(curve: &Curve, handles: &mut Vec<CurveKeyHandles>) {
    if handles.is_empty() {
        return;
    }
    if handles.len() != curve.keys.len() {
        *handles = infer_handles(curve);
    }
}

fn materialize(curve: &Curve, handles: &mut Vec<CurveKeyHandles>) {
    if handles.len() != curve.keys.len() {
        *handles = infer_handles(curve);
    }
}

fn write_mode(
    curve: &mut Curve,
    handles: &mut Vec<CurveKeyHandles>,
    index: usize,
    mode: TangentMode,
    slopes: Option<(f32, f32)>,
) -> Result<(), String> {
    if index >= curve.keys.len() {
        return Err(format!("no key {index}"));
    }
    materialize(curve, handles);
    let current = resolved_kind(&curve.keys, handles, index);
    match mode {
        TangentMode::Linear => {
            curve.keys[index].kind = CurveKeyKind::Linear;
        }
        TangentMode::Constant => {
            curve.keys[index].kind = CurveKeyKind::Constant;
        }
        TangentMode::Auto | TangentMode::AutoClamped => {
            handles[index].mode = mode;
            curve.keys[index].kind = resolved_kind(&curve.keys, handles, index);
            return Ok(());
        }
        TangentMode::Aligned => {
            let slope = slopes.map(|(left, _)| left).unwrap_or(match current {
                CurveKeyKind::Cubic { right_tangent, .. } => right_tangent,
                CurveKeyKind::Constant | CurveKeyKind::Linear => 0.0,
            });
            curve.keys[index].kind = CurveKeyKind::Cubic {
                left_tangent: slope,
                right_tangent: slope,
            };
        }
        TangentMode::Broken | TangentMode::Free => {
            let (left, right) = slopes.unwrap_or(match current {
                CurveKeyKind::Cubic {
                    left_tangent,
                    right_tangent,
                } => (left_tangent, right_tangent),
                CurveKeyKind::Constant | CurveKeyKind::Linear => (0.0, 0.0),
            });
            curve.keys[index].kind = CurveKeyKind::Cubic {
                left_tangent: left,
                right_tangent: right,
            };
        }
    }
    handles[index].mode = mode;
    Ok(())
}

/// Applies an action to a curve and its handle list.
///
/// An empty handle list stays empty for add, move, remove and clean-up. A tangent action fills
/// it from the stored slopes first. When the list already lines up with the keys, add, move and
/// remove carry that key's handle with them.
pub fn apply_authored(
    curve: &mut Curve,
    handles: &mut Vec<CurveKeyHandles>,
    action: &CurveAction,
) -> Result<(Option<usize>, Option<CleanupReport>), String> {
    if let CurveAction::Move(_, loc, val) | CurveAction::Add(loc, val) = action
        && !(loc.is_finite() && val.is_finite())
    {
        return Err(format!("a key needs a finite time and value, got ({loc}, {val})"));
    }
    match action {
        CurveAction::Move(i, loc, val) => {
            if *i >= curve.keys.len() {
                return Err(format!("no key {i}"));
            }
            let kept = if handles_aligned(curve, handles) {
                Some(handles.remove(*i))
            } else {
                None
            };
            match curve.move_key(*i, *loc, *val) {
                Some(new_index) => {
                    if let Some(handle) = kept {
                        handles.insert(new_index.min(handles.len()), handle);
                    }
                    repair_handles(curve, handles);
                    Ok((Some(new_index), None))
                }
                None => {
                    if let Some(handle) = kept {
                        handles.insert((*i).min(handles.len()), handle);
                    }
                    Err(format!("no key {i}"))
                }
            }
        }
        CurveAction::Add(loc, val) => {
            let aligned = handles_aligned(curve, handles);
            let index = curve.add_key(CurveKey::new(*loc, *val, CurveKeyKind::Linear));
            if aligned {
                handles.insert(
                    index.min(handles.len()),
                    CurveKeyHandles::new(TangentMode::Linear),
                );
            }
            repair_handles(curve, handles);
            Ok((Some(index), None))
        }
        CurveAction::Remove(i) => {
            if *i >= curve.keys.len() {
                return Err(format!("no key {i}"));
            }
            if handles_aligned(curve, handles) {
                handles.remove(*i);
            }
            curve.remove_key(*i).ok_or_else(|| format!("no key {i}"))?;
            repair_handles(curve, handles);
            Ok((None, None))
        }
        CurveAction::SetKind(i, kind) => {
            let key = curve.keys.get_mut(*i).ok_or_else(|| format!("no key {i}"))?;
            key.kind = *kind;
            if handles_aligned(curve, handles) {
                handles[*i] = infer_handle(&curve.keys, *i);
            }
            Ok((Some(*i), None))
        }
        CurveAction::Scrub(_) => Ok((None, None)),
        CurveAction::Cleanup { tool, span } => {
            let report = crate::curve_cleanup::CleanupOp::Tool {
                tool: *tool,
                span: *span,
            }
            .run_authored(curve, handles)
            .map_err(|e| e.message)?;
            Ok((Some(report.first), Some(report)))
        }
        CurveAction::Retime(retime) => {
            let report = crate::curve_cleanup::CleanupOp::Retime(*retime)
                .run_authored(curve, handles)
                .map_err(|e| e.message)?;
            Ok((Some(report.first), Some(report)))
        }
        CurveAction::SetMode(index, mode) => {
            write_mode(curve, handles, *index, *mode, None)?;
            Ok((Some(*index), None))
        }
        CurveAction::SetWeights { index, left, right } => {
            if *index >= curve.keys.len() {
                return Err(format!("no key {index}"));
            }
            materialize(curve, handles);
            handles[*index].left_weight = sanitize_weight(*left);
            handles[*index].right_weight = sanitize_weight(*right);
            Ok((Some(*index), None))
        }
        CurveAction::SetTangents {
            index,
            mode,
            left,
            right,
        } => {
            write_mode(curve, handles, *index, *mode, Some((*left, *right)))?;
            Ok((Some(*index), None))
        }
        CurveAction::EulerFilter(period) => {
            // Unwrapping changes only values. Each key keeps its mode and weights.
            euler_filter_curve(curve, *period);
            Ok((None, None))
        }
    }
}

/// Applies an action to a curve and also returns the [`CleanupReport`] for clean-up and retime
/// actions so callers can rewrite the widget's picked key range.
///
/// Handle weights are not stored on the curve. Call [`apply_authored`] when the edit must keep them.
pub(crate) fn apply_action_report(
    curve: &mut Curve,
    action: &CurveAction,
) -> Result<(Option<usize>, Option<CleanupReport>), String> {
    let mut discarded = Vec::new();
    apply_authored(curve, &mut discarded, action)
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

    #[test]
    fn retime_and_bake_operate_on_the_weighted_curve() {
        use regia_animation::curve_tangents::value_at_authored;
        let kind = CurveKeyKind::Cubic {
            left_tangent: 2.0,
            right_tangent: 2.0,
        };
        let mut curve = Curve::from(vec![CurveKey::new(0.0, 0.0, kind), CurveKey::new(1.0, 1.0, kind)]);
        let mut handles = vec![CurveKeyHandles::new(TangentMode::Broken); 2];
        handles[0].right_weight = 0.7;
        handles[1].left_weight = 0.1;
        let mid = value_at_authored(&curve, &handles, 0.5);
        assert!((mid - curve.value_at(0.5)).abs() > 0.01);
        let original = handles.clone();
        let retime = CurveAction::Retime(Retime {
            first: 0,
            last: 1,
            start: 0.0,
            end: 2.0,
            values: None,
        });
        apply_authored(&mut curve, &mut handles, &retime).expect("retime");
        assert_eq!(handles, original);
        assert!((value_at_authored(&curve, &handles, 1.0) - mid).abs() < 1e-5);

        let bake = CurveAction::Cleanup {
            tool: CleanupTool::Bake { rate: 2.0 },
            span: None,
        };
        apply_authored(&mut curve, &mut handles, &bake).expect("bake");
        assert_eq!(curve.keys.len(), 5);
        assert_eq!(handles.len(), curve.keys.len());
        assert!((curve.keys[2].value - mid).abs() < 1e-5);
    }

    #[test]
    fn euler_filter_keeps_authored_modes_and_weights() {
        let mut rotation = Curve::from(vec![
            CurveKey::new(0.0, 10.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 350.0, CurveKeyKind::Linear),
        ]);
        let mut handles = vec![
            CurveKeyHandles::new(TangentMode::AutoClamped),
            CurveKeyHandles::new(TangentMode::Free),
        ];
        handles[0].right_weight = 0.7;
        handles[1].left_weight = 0.2;
        let original = handles.clone();
        apply_authored(&mut rotation, &mut handles, &CurveAction::EulerFilter(360.0)).expect("unwrap");
        assert_eq!(rotation.keys[1].value, -10.0);
        assert_eq!(handles, original);
    }

    #[test]
    fn box_select_snap_and_tangent_edits_keep_handles_with_their_keys() {
        use crate::curve_widget::Action;
        use regia_framework::sequencer::edit::{KeyEdit, TangentEdit};
        let mut view = View2d {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0)),
            ..View2d::default()
        };
        view.zoom_to_fit([0.0, 0.0, 2.0, 1.0], 0.0);
        let curve = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 0.5, CurveKeyKind::Linear),
            CurveKey::new(2.0, 1.0, CurveKeyKind::Linear),
        ]);
        let left = view.to_screen(egui::vec2(0.0, 0.0));
        let mid = view.to_screen(egui::vec2(1.0, 0.5));
        let rect = egui::Rect::from_two_pos(left, mid).expand(2.0);
        let hit = keys_in_screen_rect(&curve, &view, rect);
        assert!(hit.contains(&0) && hit.contains(&1), "{hit:?}");
        assert!(!hit.contains(&2), "{hit:?}");
        assert_eq!(snap_scalar(1.2, 0.5), 1.0);
        assert_eq!(snap_scalar(1.2, 0.0), 1.2);
        // NaN is not equal to NaN, so the non-finite passthrough is checked with is_nan.
        assert!(snap_scalar(f32::NAN, 0.5).is_nan());

        let auto = action_of(Action::Edit(KeyEdit::Tangent {
            index: 1,
            tangent: TangentEdit::Auto,
        }));
        assert!(matches!(auto, Some(CurveAction::SetMode(1, TangentMode::Auto))));
        let weights = action_of(Action::Edit(KeyEdit::Weights {
            index: 1,
            weights: Some((0.5, 0.25)),
        }));
        assert!(matches!(
            weights,
            Some(CurveAction::SetWeights {
                index: 1,
                left: 0.5,
                right: 0.25
            })
        ));

        let mut edited = curve.clone();
        let mut handles = Vec::new();
        apply_authored(
            &mut edited,
            &mut handles,
            &CurveAction::SetMode(1, TangentMode::Auto),
        )
        .expect("mode");
        assert_eq!(handles[1].mode, TangentMode::Auto);
        apply_authored(
            &mut edited,
            &mut handles,
            &CurveAction::SetWeights {
                index: 1,
                left: 0.5,
                right: 0.25,
            },
        )
        .expect("weights");
        apply_authored(&mut edited, &mut handles, &CurveAction::Add(0.25, 0.1)).expect("add");
        assert_eq!(handles.len(), edited.keys.len());
        assert!(
            handles
                .iter()
                .any(|h| h.left_weight == 0.5 && h.right_weight == 0.25)
        );

        let mut rotation = Curve::from(vec![
            CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(1.0, 10.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 350.0, CurveKeyKind::Linear),
            CurveKey::new(3.0, 340.0, CurveKeyKind::Linear),
        ]);
        let mut rotation_handles = Vec::new();
        apply_authored(
            &mut rotation,
            &mut rotation_handles,
            &CurveAction::EulerFilter(360.0),
        )
        .expect("euler");
        assert_eq!(
            rotation.keys.iter().map(|k| k.value).collect::<Vec<_>>(),
            vec![0.0, 10.0, -10.0, -20.0]
        );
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
        multi.set_visible("curve:a", false);
        multi.set_solo("curve:a", true);
        assert!(multi.visible("curve:a"), "solo draws a hidden curve");
        assert!(!multi.visible("curve:b"), "solo hides every other curve");
        multi.set_solo("curve:a", false);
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
