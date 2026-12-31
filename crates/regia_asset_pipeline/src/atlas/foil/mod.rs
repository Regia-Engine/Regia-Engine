// SPDX-License-Identifier: MIT
// Portions ported from foil (https://github.com/codepawl/foil, commit 3a525785a230),
// crates/foil-core/src/lib.rs (order of the stages).
// Copyright (c) 2026 CodePawl.
// MIT licence (see docs/ported-sources.toml):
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

//! The `foil` backend: charts cut along creases and hidden edges, flattened with little stretch.
//!
//! It takes the welded working faces of [`super::mesh::Prepared`] and returns the same flat charts
//! as [`super::param`], so bad input, packing and output are shared with the `xatlas` backend.
//!
//! 1. `visibility` prices a cut along every edge: cheap where few rays escape, dear in the open.
//! 2. `segment` groups faces between creases and cuts every group open to disks along cheap edges.
//! 3. `parameterize` flattens the disks and cuts the distorted ones again; `slim` is the solver.
//! 4. `join` merges slivers back, `area` evens out the density inside the charts.
//!
//! A chart that still folds is handed to the flattening of the `xatlas` backend, which ends in
//! single triangles at worst.

mod area;
mod bvh;
mod join;
mod mesh;
mod parameterize;
mod segment;
mod slim;
mod visibility;

use super::mesh::Prepared;
use super::param::{self, FlatChart};
use super::{ChartKind, parallel_map};
use mesh::Surface;
use parameterize::Mapped;

/// Mapped area relative to the surface area at or below which a triangle counts as collapsed.
const COLLAPSED: f64 = 1e-6;

/// Charts and flattens the working faces. The result does not depend on `threads`.
pub(super) fn flatten(m: &Prepared, threads: usize) -> Vec<FlatChart> {
    let surface = Surface::new(m);
    let cut_costs = visibility::cut_costs(&surface, threads);
    let disks = segment::disks(&surface, &cut_costs);
    let charts = parameterize::flatten_disks(&surface, disks, &cut_costs, threads);
    let charts = join::join_small_charts(&surface, charts, &cut_costs);
    let finished = parallel_map(charts.len(), threads, |i| {
        let mut chart = charts[i].clone();
        area::balance(&mut chart);
        finish(m, &surface, chart)
    });
    finished.into_iter().flatten().collect()
}

/// The chart in the form the packer takes, or a safe flattening of its faces if it folds.
fn finish(m: &Prepared, surface: &Surface, chart: Mapped) -> Vec<FlatChart> {
    let faces: Vec<u32> = chart.disk.faces.iter().map(|&f| f as u32).collect();
    let holds = |(&face, corners): (&usize, &[usize; 3])| {
        slim::signed_area(&chart.uvs, *corners) > COLLAPSED * surface.areas[face]
    };
    if chart.defects || !chart.disk.faces.iter().zip(&chart.disk.corners).all(holds) {
        return param::flatten_faces(m, faces);
    }
    vec![FlatChart {
        local_faces: chart.disk.corners.iter().map(|t| t.map(|v| v as u32)).collect(),
        surface_area: faces.iter().map(|&f| f64::from(m.face_areas[f as usize])).sum(),
        faces,
        uvs: chart.uvs,
        kind: if chart.planar {
            ChartKind::Planar
        } else {
            ChartKind::Lscm
        },
    }]
}
