// SPDX-License-Identifier: Apache-2.0
// Portions ported from subdiv-kernels (https://github.com/virtualritz/subdiv-kernels,
// commit 5499e3e4e70dbce27a9f1bc5d8461753338a180a, Apache-2.0), Copyright 2026 Moritz Moeller.
// Ported from virtualritz/subdiv-kernels @ 5499e3e4e70dbce27a9f1bc5d8461753338a180a
// (Apache-2.0), src/sharpness.rs. Modified for direct f64 point evaluation,
// uniform decay, and IEEE infinity rather than a finite sentinel.
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed under
// the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS
// OF ANY KIND, either express or implied. See the License for the specific language
// governing permissions and limitations under the License.

use super::{Point, add, mul};

pub(super) fn decay(sharpness: f64) -> f64 {
    (sharpness - 1.0).max(0.0)
}

// The transitioning parent and child classifications can differ by more than one rule.
pub(super) fn vertex_point(
    original: Point,
    smooth: Point,
    corner: f64,
    neighbors: &[Point],
    creases: &[f64],
) -> Point {
    let classify = |corner: f64, child: bool| {
        if corner > 0.0 {
            3
        } else {
            creases
                .iter()
                .filter(|&&c| if child { decay(c) > 0.0 } else { c > 0.0 })
                .count()
                .min(3)
        }
    };
    let position = |rule, child| match rule {
        3 => original,
        2 => {
            let sharp = |&&c: &&f64| if child { decay(c) > 0.0 } else { c > 0.0 };
            match (
                creases.iter().position(|c| sharp(&c)),
                creases.iter().rposition(|c| sharp(&c)),
            ) {
                (Some(a), Some(b)) if a != b => {
                    add(mul(original, 0.75), mul(add(neighbors[a], neighbors[b]), 0.125))
                }
                _ => smooth,
            }
        }
        _ => smooth,
    };
    let parent_rule = classify(corner, false);
    let child_corner = decay(corner);
    let child_rule = classify(child_corner, true);
    let parent_position = position(parent_rule, false);
    if child_rule == parent_rule {
        return parent_position;
    }
    let mut sum = 0.0;
    let mut count = 0;
    if corner > 0.0 && child_corner <= 0.0 {
        sum += corner;
        count += 1;
    }
    for &c in creases {
        if c > 0.0 && decay(c) <= 0.0 {
            sum += c;
            count += 1;
        }
    }
    let weight = if count == 0 {
        0.0
    } else {
        (sum / f64::from(count)).clamp(0.0, 1.0)
    };
    add(
        mul(position(child_rule, true), 1.0 - weight),
        mul(parent_position, weight),
    )
}
