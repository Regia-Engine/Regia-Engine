// SPDX-License-Identifier: MPL-2.0
//! The depth stored with each capture moves its lookup, so a feature of the plant stays in place
//! when the view lies between two captures.

use regia_render::{LabMaterial, LabVertex};
use regia_terrain::scatter::impostor_check::{
    BakedTree, CaptureShift, PlantSlotMesh, bake_plant, blend_weights, render_pair, switch_views,
};

const GRID: u32 = 8;
const CELL: u32 = 64;
const SIDE: u32 = 128;

/// A gray crown: a unit ball two metres up, with a red spot of 0.2 radians around `spot`.
fn crown(spot: [f32; 3]) -> PlantSlotMesh {
    const ROWS: u32 = 96;
    const COLUMNS: u32 = 192;
    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    for row in 0..=ROWS {
        for column in 0..=COLUMNS {
            let (t, p) = (
                row as f32 / ROWS as f32 * std::f32::consts::PI,
                column as f32 / COLUMNS as f32 * std::f32::consts::TAU,
            );
            let n = [t.sin() * p.cos(), t.cos(), t.sin() * p.sin()];
            let facing: f32 = (0..3).map(|k| n[k] * spot[k]).sum();
            let mut v = LabVertex::from_pos_normal_uv([n[0], n[1] + 2.0, n[2]], n, [0.0; 2]);
            v.color = if facing > 0.2f32.cos() {
                [0.8, 0.05, 0.05, 1.0]
            } else {
                [0.3, 0.3, 0.3, 1.0]
            };
            vertices.push(v);
            if row < ROWS && column < COLUMNS {
                let a = row * (COLUMNS + 1) + column;
                let b = a + COLUMNS + 1;
                indices.extend([a, a + 1, b, b, a + 1, b + 1]);
            }
        }
    }
    PlantSlotMesh {
        vertices,
        indices,
        material: LabMaterial {
            base_color: [1.0; 4],
            double_sided: true,
            ..LabMaterial::default()
        },
    }
}

/// Paints the spot gray in every capture but `keep`, so the picture shows where that one puts it.
fn only_capture(baked: &BakedTree, keep: [u32; 2]) -> BakedTree {
    let mut out = baked.clone();
    for (level, texels) in out.card.albedo.iter_mut().enumerate() {
        let cell = (CELL >> level).max(1);
        let side = GRID * cell;
        for (k, t) in texels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (k as u32 % side, k as u32 / side);
            if [x / cell, y / cell] != keep {
                t[0] = t[1];
            }
        }
    }
    out
}

/// Center of the red pixels.
fn spot_center(image: &[[f32; 3]]) -> [f32; 2] {
    let mut sum = [0.0f32; 3];
    for (k, c) in image.iter().enumerate() {
        let red = (c[0] - c[1]).max(0.0);
        sum[0] += red * (k as u32 % SIDE) as f32;
        sum[1] += red * (k as u32 / SIDE) as f32;
        sum[2] += red;
    }
    assert!(sum[2] > 0.0, "the spot is in the picture");
    [sum[0] / sum[2], sum[1] / sum[2]]
}

#[test]
fn depth_reduces_the_swim() {
    let view = switch_views(GRID)
        .into_iter()
        .find(|v| v.between)
        .expect("a view between captures")
        .direction;
    let baked = bake_plant(&[crown(view)], GRID, CELL, [40.0, 50.0]).expect("bakes");
    let (weights, cells) = blend_weights(view, GRID, CaptureShift::None);
    assert!(weights.iter().all(|w| *w > 0.2), "{weights:?}");
    // Pixels between the spot in the mesh and in the worst of the three captures.
    let swim = |parallax: bool| {
        cells
            .iter()
            .map(|cell| {
                let mut one = only_capture(&baked, *cell);
                one.parallax = parallax;
                let pair = render_pair(&one, view, 50.0, SIDE, CaptureShift::None);
                let (a, b) = (spot_center(&pair.mesh), spot_center(&pair.impostor));
                (a[0] - b[0]).hypot(a[1] - b[1])
            })
            .fold(0.0f32, f32::max)
    };
    let (without, with) = (swim(false), swim(true));
    assert!(without > 1.0, "the spot swims without depth: {without} px");
    assert!(
        with <= without * 0.5,
        "{with} px with depth, {without} px without"
    );
}
