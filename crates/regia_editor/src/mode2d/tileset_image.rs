// SPDX-License-Identifier: MIT
// Portions ported from Godot Engine (https://github.com/godotengine/godot, commit ed1daf0bf001b61586d9930840f2f1394092c079),
// editor/scene/2d/tiles/tile_set_atlas_source_editor.cpp (creating tiles in the atlas cells that hold
// visible pixels and finding the cells that hold none). Copyright (c) 2014-present Godot Engine
// contributors (see AUTHORS.md), Copyright (c) 2007-2014 Juan Linietsky, Ariel Manzur; MIT licence
// (see docs/ported-sources.toml).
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
//! Cutting a dropped image into a tileset: the cell grid (tile size, margin, spacing), which cells
//! hold visible pixels, and a guess of the margin and spacing from the image's transparent gutters.
//!
//! A cell at column `c`, row `r` covers `margin + c * (tile + spacing)` along each axis, `tile`
//! pixels long. It is non-empty when any pixel inside it has an alpha above the threshold. The
//! margin and spacing guess (`detect_grid`) is this module's own rule; see its docs.

use regia_2d::atlas::RgbaImage;

/// Most cells one image is cut into (the tilemap format's tile limit is far larger; this bounds
/// the scan of a dropped image).
pub const MAX_IMAGE_CELLS: u64 = 1 << 20;

/// How an image is cut into cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SliceGrid {
    /// Cell width in pixels.
    pub tile_width: u32,
    /// Cell height in pixels.
    pub tile_height: u32,
    /// Pixels before the first cell, on the left and at the top.
    pub margin: u32,
    /// Pixels between neighboring cells.
    pub spacing: u32,
}

/// Cells of `tile` pixels with `spacing` between them that fit in `extent` pixels after `margin`.
fn cells_along(extent: u32, tile: u32, margin: u32, spacing: u32) -> u32 {
    let (extent, tile, margin, spacing) = (
        u64::from(extent),
        u64::from(tile),
        u64::from(margin),
        u64::from(spacing),
    );
    if tile == 0 || extent < margin + tile {
        return 0;
    }
    // The last cell must end inside the image: margin + c * (tile + spacing) + tile <= extent.
    let fit = (extent - margin - tile) / (tile + spacing) + 1;
    u32::try_from(fit).unwrap_or(u32::MAX)
}

impl SliceGrid {
    /// `[columns, rows]` of whole cells in an image of `width` x `height` pixels.
    #[must_use]
    pub fn dims(&self, width: u32, height: u32) -> [u32; 2] {
        [
            cells_along(width, self.tile_width, self.margin, self.spacing),
            cells_along(height, self.tile_height, self.margin, self.spacing),
        ]
    }

    /// The pixel rectangle `[x, y, w, h]` of cell `column`, `row`.
    #[must_use]
    pub fn cell_rect(&self, column: u32, row: u32) -> [u32; 4] {
        let axis = |i: u32, tile: u32| {
            u64::from(self.margin) + u64::from(i) * (u64::from(tile) + u64::from(self.spacing))
        };
        [
            u32::try_from(axis(column, self.tile_width)).unwrap_or(u32::MAX),
            u32::try_from(axis(row, self.tile_height)).unwrap_or(u32::MAX),
            self.tile_width,
            self.tile_height,
        ]
    }
}

fn alpha(image: &RgbaImage, x: u32, y: u32) -> u8 {
    let index = (y as usize * image.width as usize + x as usize) * 4 + 3;
    image.rgba8.get(index).copied().unwrap_or(0)
}

/// For every whole cell of `grid` in row-major order, whether any of its pixels has an alpha above
/// `alpha_threshold`. Empty when the image is malformed, holds no whole cell or more than
/// [`MAX_IMAGE_CELLS`].
#[must_use]
pub fn visible_cells(image: &RgbaImage, grid: &SliceGrid, alpha_threshold: u8) -> Vec<bool> {
    if image.validate().is_err() {
        return Vec::new();
    }
    let [columns, rows] = grid.dims(image.width, image.height);
    if u64::from(columns) * u64::from(rows) > MAX_IMAGE_CELLS {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(columns as usize * rows as usize);
    for row in 0..rows {
        for column in 0..columns {
            let [x0, y0, w, h] = grid.cell_rect(column, row);
            // Stops at the first visible pixel of the cell.
            let visible = (y0..y0 + h).any(|y| (x0..x0 + w).any(|x| alpha(image, x, y) > alpha_threshold));
            out.push(visible);
        }
    }
    out
}

fn column_clear(image: &RgbaImage, x: u32) -> bool {
    (0..image.height).all(|y| alpha(image, x, y) == 0)
}

fn row_clear(image: &RgbaImage, y: u32) -> bool {
    (0..image.width).all(|x| alpha(image, x, y) == 0)
}

/// Whether `extent` pixels split exactly into a margin on both sides and `n >= 1` cells of `tile`
/// with `spacing` between them, every margin and gutter line clear (`clear(i)`).
fn axis_fits(extent: u32, tile: u32, margin: u32, spacing: u32, clear: &dyn Fn(u32) -> bool) -> bool {
    let n = cells_along(extent, tile, margin, spacing);
    if n == 0 {
        return false;
    }
    let used = 2 * u64::from(margin) + u64::from(n) * u64::from(tile) + u64::from(n - 1) * u64::from(spacing);
    if used != u64::from(extent) {
        return false;
    }
    let edge = (0..margin).chain(extent - margin..extent).all(clear);
    let gutters = (0..n - 1).all(|c| {
        let start = margin + c * (tile + spacing) + tile;
        (start..start + spacing).all(clear)
    });
    edge && gutters
}

/// A guess of the margin and spacing of an image cut into `tile_width` x `tile_height` cells.
///
/// A candidate `(margin, spacing)` must split both axes exactly (the same margin on every side) and
/// leave every margin and gutter line fully transparent. Of the candidates, the one with the
/// largest `margin + spacing` wins (then the larger spacing): a gutter that is entirely clear is
/// taken to be a gutter, not the transparent border of the art. With no candidate, or an image
/// with no visible pixel, the guess is margin 0 and spacing 0. Candidates are bounded by the
/// leading clear lines (margin) and the cell size (spacing).
#[must_use]
pub fn detect_grid(image: &RgbaImage, tile_width: u32, tile_height: u32) -> SliceGrid {
    let plain = SliceGrid {
        tile_width,
        tile_height,
        margin: 0,
        spacing: 0,
    };
    if image.validate().is_err() || tile_width == 0 || tile_height == 0 {
        return plain;
    }
    // Each line is scanned once: candidates re-test the same margin and gutter lines many times.
    let clear_x: Vec<bool> = (0..image.width).map(|x| column_clear(image, x)).collect();
    let lead_x = clear_x.iter().take_while(|c| **c).count() as u32;
    if lead_x == image.width {
        return plain;
    }
    let clear_y: Vec<bool> = (0..image.height).map(|y| row_clear(image, y)).collect();
    let lead_y = clear_y.iter().take_while(|c| **c).count() as u32;
    let column = |x: u32| clear_x[x as usize];
    let row = |y: u32| clear_y[y as usize];
    let mut best: Option<(u32, u32)> = None;
    for margin in 0..=lead_x.min(lead_y) {
        for spacing in 0..=tile_width.max(tile_height) {
            if best.is_some_and(|(m, s)| (m + s, s) >= (margin + spacing, spacing)) {
                continue;
            }
            if axis_fits(image.width, tile_width, margin, spacing, &column)
                && axis_fits(image.height, tile_height, margin, spacing, &row)
            {
                best = Some((margin, spacing));
            }
        }
    }
    best.map_or(plain, |(margin, spacing)| SliceGrid {
        margin,
        spacing,
        ..plain
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An image of `columns` x `rows` cells cut by `grid`, each cell filled opaque unless listed in
    /// `empty` (row-major indices); margins and gutters stay transparent. With `inset`, each cell
    /// leaves a one-pixel transparent border inside it.
    pub(crate) fn sheet(grid: SliceGrid, columns: u32, rows: u32, empty: &[u32], inset: bool) -> RgbaImage {
        let width = 2 * grid.margin + columns * grid.tile_width + (columns - 1) * grid.spacing;
        let height = 2 * grid.margin + rows * grid.tile_height + (rows - 1) * grid.spacing;
        let mut rgba8 = vec![0u8; (width * height * 4) as usize];
        for row in 0..rows {
            for column in 0..columns {
                if empty.contains(&(row * columns + column)) {
                    continue;
                }
                let [x0, y0, w, h] = grid.cell_rect(column, row);
                let pad = u32::from(inset);
                for y in y0 + pad..y0 + h - pad {
                    for x in x0 + pad..x0 + w - pad {
                        let i = ((y * width + x) * 4) as usize;
                        rgba8[i..i + 4].copy_from_slice(&[200, 100, 50, 255]);
                    }
                }
            }
        }
        RgbaImage { width, height, rgba8 }
    }

    #[test]
    fn visible_cells_find_the_empty_ones() {
        let grid = SliceGrid {
            tile_width: 16,
            tile_height: 16,
            margin: 1,
            spacing: 2,
        };
        let image = sheet(grid, 3, 2, &[1, 5], true);
        assert_eq!(grid.dims(image.width, image.height), [3, 2]);
        assert_eq!(
            visible_cells(&image, &grid, 0),
            vec![true, false, true, true, true, false]
        );
        // A cell whose only visible pixel is faint counts as empty above that alpha.
        let mut faint = sheet(grid, 1, 1, &[0], false);
        faint.rgba8[(5 * faint.width as usize + 5) * 4 + 3] = 10;
        assert_eq!(visible_cells(&faint, &grid, 0), vec![true]);
        assert_eq!(visible_cells(&faint, &grid, 10), vec![false]);
    }

    #[test]
    fn detect_grid_finds_margin_and_spacing() {
        let spaced = SliceGrid {
            tile_width: 16,
            tile_height: 16,
            margin: 1,
            spacing: 2,
        };
        assert_eq!(detect_grid(&sheet(spaced, 3, 2, &[], false), 16, 16), spaced);
        assert_eq!(detect_grid(&sheet(spaced, 4, 3, &[2], true), 16, 16), spaced);
        let plain = SliceGrid {
            tile_width: 16,
            tile_height: 16,
            margin: 0,
            spacing: 0,
        };
        assert_eq!(detect_grid(&sheet(plain, 4, 2, &[], false), 16, 16), plain);
        // Art with a transparent border inside every cell is still a plain sheet.
        assert_eq!(detect_grid(&sheet(plain, 4, 2, &[], true), 16, 16), plain);
        let gutter = SliceGrid {
            tile_width: 8,
            tile_height: 12,
            margin: 0,
            spacing: 3,
        };
        assert_eq!(detect_grid(&sheet(gutter, 5, 2, &[], false), 8, 12), gutter);
        // A blank image guesses nothing.
        assert_eq!(
            detect_grid(&sheet(spaced, 2, 2, &[0, 1, 2, 3], false), 16, 16).margin,
            0
        );
    }
}
