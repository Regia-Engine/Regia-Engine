// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions ported from egui-snarl (https://github.com/zakarumych/egui-snarl, commit 23e7489b51b56e9f51e756bae8efdabc49f12fec), MIT OR Apache-2.0.
// src/ui/wire.rs `adjust_frame_size` and `wire_bezier_5`. Copyright (c) 2023 Zakarum.
// See docs/ported-sources.toml.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Control points of the quintic wire egui-snarl draws, and the distance from a pointer to that curve.
//!
//! `SnarlStyle::new` leaves the wire style unset, so a canvas draws `egui_snarl::ui::WireStyle::Bezier5`.
//! The frame size is `pin_size * 3`, and the pin size is `interact_size.y * 0.6`, then shrunk so it is at
//! most one sixth of the pin-to-pin length (downscale on, upscale off). Sampling uses de Casteljau on those
//! six points, so a hit test follows the same controls the canvas strokes.

use egui::{Pos2, pos2};

use super::wire_gestures::point_segment_distance;

/// egui 0.36 `Style::default` interact height, in points. Snarl reads this when `pin_size` is unset.
pub const DEFAULT_INTERACT_Y: f32 = 18.0;

/// How many samples a hit polyline takes along the quintic. Chord error stays under the hover reach.
const SAMPLES: usize = 32;

/// The frame size a default snarl style uses for a wire from `from` to `to`.
#[must_use]
pub fn default_frame_size(from: Pos2, to: Pos2) -> f32 {
    let pin = DEFAULT_INTERACT_Y * 0.6;
    let frame = pin * 3.0;
    let length = (from - to).length();
    if length > 0.0 {
        frame.min(length / 6.0)
    } else {
        0.0
    }
}

/// The six Bézier controls snarl uses for `frame` (canvas points).
///
/// Ported from egui-snarl `wire_bezier_5`. The branches are the published control layout:
/// a short horizontal run, then a fold when the runs would cross.
#[must_use]
pub fn controls(frame_size: f32, from: Pos2, to: Pos2) -> [Pos2; 6] {
    let from_norm_x = frame_size;
    let from_2 = pos2(from.x + from_norm_x, from.y);
    let to_norm_x = -from_norm_x;
    let to_2 = pos2(to.x + to_norm_x, to.y);
    let between = (from_2 - to_2).length();

    if from_2.x <= to_2.x && between >= frame_size * 2.0 {
        let middle_1 = from_2 + (to_2 - from_2).normalized() * frame_size;
        let middle_2 = to_2 + (from_2 - to_2).normalized() * frame_size;
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if from_2.x <= to_2.x {
        let t = (between - (to_2.y - from_2.y).abs()) / frame_size.mul_add(2.0, -(to_2.y - from_2.y).abs());
        let mut middle_1 = from_2 + (to_2 - from_2).normalized() * frame_size;
        let mut middle_2 = to_2 + (from_2 - to_2).normalized() * frame_size;
        if from_2.y >= to_2.y + frame_size {
            let u = (from_2.y - to_2.y - frame_size) / frame_size;
            let t0_middle_1 = pos2(
                (1.0 - u).mul_add(frame_size, from_2.x),
                frame_size.mul_add(-u, from_2.y),
            );
            let t0_middle_2 = pos2(to_2.x, to_2.y + frame_size);
            middle_1 = t0_middle_1.lerp(middle_1, t);
            middle_2 = t0_middle_2.lerp(middle_2, t);
        } else if from_2.y >= to_2.y {
            let u = (from_2.y - to_2.y) / frame_size;
            let t0_middle_1 = pos2(
                u.mul_add(frame_size, from_2.x),
                frame_size.mul_add(1.0 - u, from_2.y),
            );
            let t0_middle_2 = pos2(to_2.x, to_2.y + frame_size);
            middle_1 = t0_middle_1.lerp(middle_1, t);
            middle_2 = t0_middle_2.lerp(middle_2, t);
        } else if to_2.y >= from_2.y + frame_size {
            let u = (to_2.y - from_2.y - frame_size) / frame_size;
            let t0_middle_1 = pos2(from_2.x, from_2.y + frame_size);
            let t0_middle_2 = pos2(
                (1.0 - u).mul_add(-frame_size, to_2.x),
                frame_size.mul_add(-u, to_2.y),
            );
            middle_1 = t0_middle_1.lerp(middle_1, t);
            middle_2 = t0_middle_2.lerp(middle_2, t);
        } else if to_2.y >= from_2.y {
            let u = (to_2.y - from_2.y) / frame_size;
            let t0_middle_1 = pos2(from_2.x, from_2.y + frame_size);
            let t0_middle_2 = pos2(
                u.mul_add(-frame_size, to_2.x),
                frame_size.mul_add(1.0 - u, to_2.y),
            );
            middle_1 = t0_middle_1.lerp(middle_1, t);
            middle_2 = t0_middle_2.lerp(middle_2, t);
        }
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if from_2.y >= frame_size.mul_add(2.0, to_2.y) {
        let middle_1 = pos2(from_2.x, from_2.y - frame_size);
        let middle_2 = pos2(to_2.x, to_2.y + frame_size);
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if from_2.y >= to_2.y + frame_size {
        let t = (from_2.y - to_2.y - frame_size) / frame_size;
        let middle_1 = pos2(
            (1.0 - t).mul_add(frame_size, from_2.x),
            frame_size.mul_add(-t, from_2.y),
        );
        let middle_2 = pos2(to_2.x, to_2.y + frame_size);
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if from_2.y >= to_2.y {
        let t = (from_2.y - to_2.y) / frame_size;
        let middle_1 = pos2(
            t.mul_add(frame_size, from_2.x),
            frame_size.mul_add(1.0 - t, from_2.y),
        );
        let middle_2 = pos2(to_2.x, to_2.y + frame_size);
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if to_2.y >= frame_size.mul_add(2.0, from_2.y) {
        let middle_1 = pos2(from_2.x, from_2.y + frame_size);
        let middle_2 = pos2(to_2.x, to_2.y - frame_size);
        [from, from_2, middle_1, middle_2, to_2, to]
    } else if to_2.y >= from_2.y + frame_size {
        let t = (to_2.y - from_2.y - frame_size) / frame_size;
        let middle_1 = pos2(from_2.x, from_2.y + frame_size);
        let middle_2 = pos2(
            (1.0 - t).mul_add(-frame_size, to_2.x),
            frame_size.mul_add(-t, to_2.y),
        );
        [from, from_2, middle_1, middle_2, to_2, to]
    } else {
        let t = (to_2.y - from_2.y) / frame_size;
        let middle_1 = pos2(from_2.x, from_2.y + frame_size);
        let middle_2 = pos2(
            t.mul_add(-frame_size, to_2.x),
            frame_size.mul_add(1.0 - t, to_2.y),
        );
        [from, from_2, middle_1, middle_2, to_2, to]
    }
}

/// Samples the quintic at `t` in `0..=1` by de Casteljau.
#[must_use]
pub fn sample(points: &[Pos2; 6], t: f32) -> Pos2 {
    let mut p = *points;
    let mut level = 1;
    while level < 6 {
        let mut i = 0;
        while i < 6 - level {
            p[i] = p[i].lerp(p[i + 1], t);
            i += 1;
        }
        level += 1;
    }
    p[0]
}

/// A polyline of the curve a default snarl style draws from `from` to `to`.
#[must_use]
pub fn polyline(from: Pos2, to: Pos2) -> Vec<Pos2> {
    let frame = default_frame_size(from, to);
    if frame.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return vec![from, to];
    }
    let controls = controls(frame, from, to);
    let mut out = Vec::with_capacity(SAMPLES);
    for i in 0..SAMPLES {
        let t = i as f32 / (SAMPLES - 1) as f32;
        out.push(sample(&controls, t));
    }
    out
}

/// Distance from `pointer` to the curve a default snarl style draws from `from` to `to`.
#[must_use]
pub fn distance(pointer: Pos2, from: Pos2, to: Pos2) -> f32 {
    let samples = polyline(from, to);
    samples
        .windows(2)
        .map(|w| point_segment_distance(pointer, w[0], w[1]))
        .fold(f32::INFINITY, f32::min)
}

/// Distance from `pointer` to the four-point run the logic hover used before it followed the curve.
#[must_use]
pub fn legacy_run_distance(pointer: Pos2, from: Pos2, to: Pos2, run: f32) -> f32 {
    let path = [from, from + egui::vec2(run, 0.0), to - egui::vec2(run, 0.0), to];
    path.windows(2)
        .map(|w| point_segment_distance(pointer, w[0], w[1]))
        .fold(f32::INFINITY, f32::min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kib_editor_graph_interaction_backward_wire_folds_off_the_run() {
        // Output pin to the right of the input, same row. The quintic folds off the row.
        // The old four-point run of 18 stays on the row, so the fold is a miss and the
        // row itself is a false hit. A vertical wire of this length does not separate
        // the two shapes by more than the hover reach.
        let from = pos2(200.0, 100.0);
        let to = pos2(0.0, 100.0);
        let on_fold = pos2(108.0, 120.0);
        let on_row = pos2(100.0, 100.0);
        let fold_curve = distance(on_fold, from, to);
        let fold_run = legacy_run_distance(on_fold, from, to, 18.0);
        let row_curve = distance(on_row, from, to);
        let row_run = legacy_run_distance(on_row, from, to, 18.0);
        assert!(fold_curve <= 6.0, "fold is off the drawn curve: {fold_curve}");
        assert!(fold_run > 6.0, "old run still reaches the fold: {fold_run}");
        assert!(
            row_curve > 6.0,
            "pin row is still on the drawn curve: {row_curve}"
        );
        assert!(row_run <= 6.0, "old run left the pin row: {row_run}");
    }
}
