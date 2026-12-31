// SPDX-License-Identifier: MPL-2.0
//! The denoiser's debug grid: every stage of one frame as tiles of one image, four per row.
//!
//! In order: the raw input, the input after the division by the reflectance (the raw input again
//! when the signal is not demodulated), the history length, the variance estimate, each à-trous
//! pass, and the output; with history confidence on ([`GiDenoiseSettings::confidence`]) one more
//! tile, the confidence, follows the output. Each tile is the whole frame at a quarter of its
//! size, point-sampled so noise is shown as it is.
//!
//! - **Light tiles** hold linear RGB and want an exposure to be displayed ([`GridPixel::light`]).
//! - **History** runs from red (one frame) to green ([`GiDenoiseSettings::max_history`] frames); no
//!   surface is black.
//! - **Variance** is the relative standard deviation `√variance / luminance`, black (no noise) to
//!   white (100 % or more).
//! - **Confidence** is the history confidence of the previous frame's screen, cell by cell, from
//!   red (0: the history restarts) to green (1: the history is kept). A frame that retraced
//!   nothing is all green.

use super::{GiDenoiseSettings, luminance};

/// Tiles per row, and the factor each tile shrinks the frame by.
pub const GRID_COLUMNS: u32 = 4;

/// What a tile shows. The value is the shader's (`shaders/gi_denoise_grid.wgsl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum TileKind {
    /// Linear light as stored: a filter pass or the output.
    Light = 0,
    /// The input divided by the reflectance packed beside it.
    Demodulated = 1,
    /// The history length, from the temporal buffer.
    History = 2,
    /// The relative standard deviation, from a color + variance buffer.
    Variance = 3,
    /// The input, with values that are not finite or negative replaced.
    Raw = 4,
    /// The history confidence, from the denoiser's cell buffer.
    Confidence = 5,
}

/// One tile's name and place in the grid, pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GridTile {
    /// `raw`, `demodulated`, `history`, `variance`, `pass_1` … `pass_n`, `output` or `confidence`.
    pub label: String,
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// One pixel of the grid image.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridPixel {
    /// Linear RGB: light, or a display value in `[0, 1]`.
    pub rgb: [f32; 3],
    /// Whether [`Self::rgb`] is light, to be exposed before it is shown.
    pub light: bool,
}

/// The grid image: the size of the frame it shows, or slightly larger for a frame of a few pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GiDenoiseGrid {
    /// Image width.
    pub width: u32,
    /// Image height.
    pub height: u32,
    /// The tiles, in the order the stages run.
    pub tiles: Vec<GridTile>,
    /// Row-major pixels. Pixels outside every tile are black.
    pub pixels: Vec<GridPixel>,
}

/// Where the tiles of a `width × height` frame filtered with `iterations` à-trous passes go:
/// the grid's size and the tiles in stage order. A tile keeps the frame's shape and is at least one
/// pixel; the rows are centered in the image.
#[must_use]
pub fn grid_layout(width: u32, height: u32, iterations: u32) -> ((u32, u32), Vec<GridTile>) {
    grid_layout_with(width, height, iterations, false)
}

/// [`grid_layout`], with the `confidence` tile after the output when `confidence` is set.
#[must_use]
pub fn grid_layout_with(
    width: u32,
    height: u32,
    iterations: u32,
    confidence: bool,
) -> ((u32, u32), Vec<GridTile>) {
    let mut labels: Vec<String> = ["raw", "demodulated", "history", "variance"]
        .map(String::from)
        .into();
    labels.extend((1..=iterations).map(|k| format!("pass_{k}")));
    labels.push("output".into());
    if confidence {
        labels.push("confidence".into());
    }
    let (tw, th) = ((width / GRID_COLUMNS).max(1), (height / GRID_COLUMNS).max(1));
    let rows = (labels.len() as u32).div_ceil(GRID_COLUMNS);
    let size = (width.max(tw * GRID_COLUMNS), height.max(th * rows));
    let top = (size.1 - th * rows) / 2;
    let tiles = labels
        .into_iter()
        .zip(0u32..)
        .map(|(label, i)| GridTile {
            label,
            x: i % GRID_COLUMNS * tw,
            y: top + i / GRID_COLUMNS * th,
            width: tw,
            height: th,
        })
        .collect();
    (size, tiles)
}

/// Every stage of one filtered frame, full size ([`super::GiDenoiser::denoise_stages`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GiDenoiseStages {
    /// Frame width.
    pub width: u32,
    /// Frame height.
    pub height: u32,
    /// The input as given, with values that are not finite or negative replaced.
    pub raw: Vec<[f32; 3]>,
    /// The input the filter saw: divided by the reflectance, or [`Self::raw`] without one.
    pub demodulated: Vec<[f32; 3]>,
    /// Frames of history per pixel.
    pub history_len: Vec<f32>,
    /// The signal that enters the first à-trous pass and its variance estimate.
    pub estimate: (Vec<[f32; 3]>, Vec<f32>),
    /// The signal after each à-trous pass.
    pub passes: Vec<Vec<[f32; 3]>>,
    /// The output, multiplied by the reflectance again.
    pub output: Vec<[f32; 3]>,
    /// The history confidence of every pixel of the previous frame's screen, with
    /// [`GiDenoiseSettings::confidence`] on: 1 everywhere on a frame that retraced nothing.
    /// `None` with the switch off.
    pub confidence: Option<Vec<f32>>,
}

impl GiDenoiseStages {
    /// The stages as one image; `settings` gives the longest history.
    #[must_use]
    pub fn grid(&self, settings: &GiDenoiseSettings) -> GiDenoiseGrid {
        let passes = self.passes.len();
        let (size, tiles) =
            grid_layout_with(self.width, self.height, passes as u32, self.confidence.is_some());
        let mut pixels = vec![GridPixel::default(); size.0 as usize * size.1 as usize];
        let light = |rgb: [f32; 3]| GridPixel { rgb, light: true };
        let data = |rgb: [f32; 3]| GridPixel { rgb, light: false };
        let output = 4 + passes;
        for (index, tile) in tiles.iter().enumerate() {
            for y in 0..tile.height {
                for x in 0..tile.width {
                    let sx = sample_position(x, tile.width, self.width);
                    let sy = sample_position(y, tile.height, self.height);
                    let i = (sy * self.width + sx) as usize;
                    let pixel = match index {
                        0 => light(self.raw[i]),
                        1 => light(self.demodulated[i]),
                        2 => data(history_color(self.history_len[i], settings.max_history)),
                        3 => data([relative_deviation(self.estimate.0[i], self.estimate.1[i]); 3]),
                        k if k == output => light(self.output[i]),
                        k if k > output => {
                            data(confidence_color(self.confidence.as_ref().map_or(1.0, |c| c[i])))
                        }
                        k => light(self.passes[k - 4][i]),
                    };
                    pixels[((tile.y + y) * size.0 + tile.x + x) as usize] = pixel;
                }
            }
        }
        GiDenoiseGrid {
            width: size.0,
            height: size.1,
            tiles,
            pixels,
        }
    }
}

/// The frame position under the center of tile pixel `t` of `tile`.
fn sample_position(t: u32, tile: u32, frame: u32) -> u32 {
    ((2 * t + 1) * frame / (2 * tile)).min(frame - 1)
}

fn history_color(len: f32, max_history: f32) -> [f32; 3] {
    if len <= 0.0 {
        return [0.0; 3];
    }
    let t = ((len - 1.0) / (max_history - 1.0).max(1.0)).clamp(0.0, 1.0);
    [1.0 - t, t, 0.0]
}

fn confidence_color(trust: f32) -> [f32; 3] {
    let t = trust.clamp(0.0, 1.0);
    [1.0 - t, t, 0.0]
}

fn relative_deviation(color: [f32; 3], variance: f32) -> f32 {
    (variance.max(0.0).sqrt() / luminance(color).max(1e-6)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_apart(tiles: &[GridTile], size: (u32, u32)) {
        for (i, a) in tiles.iter().enumerate() {
            assert!(a.width > 0 && a.height > 0);
            assert!(
                a.x + a.width <= size.0 && a.y + a.height <= size.1,
                "{a:?} {size:?}"
            );
            for b in &tiles[i + 1..] {
                let apart = a.x + a.width <= b.x
                    || b.x + b.width <= a.x
                    || a.y + a.height <= b.y
                    || b.y + b.height <= a.y;
                assert!(apart, "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn the_tiles_fit_the_image_and_do_not_overlap() {
        for (w, h) in [(64, 48), (1920, 1080), (7, 5), (1, 1), (333, 77)] {
            for iterations in 0..=super::super::MAX_ATROUS_ITERATIONS {
                let (size, tiles) = grid_layout(w, h, iterations);
                assert_eq!(tiles.len() as u32, 5 + iterations);
                assert!(size.0 >= w && size.1 >= h);
                assert_apart(&tiles, size);
                let (with_size, with) = grid_layout_with(w, h, iterations, true);
                assert_eq!(with.len() as u32, 6 + iterations);
                assert_eq!(with.last().map(|t| t.label.as_str()), Some("confidence"));
                assert!(with_size.0 >= w && with_size.1 >= h);
                assert_apart(&with, with_size);
                // The confidence tile moves no other tile unless it opens a new row.
                if !(5 + iterations).is_multiple_of(GRID_COLUMNS) {
                    assert_eq!(with[..tiles.len()], tiles[..]);
                }
            }
        }
    }

    #[test]
    fn data_tiles_are_display_values() {
        assert_eq!(history_color(0.0, 32.0), [0.0; 3]);
        assert_eq!(history_color(1.0, 32.0), [1.0, 0.0, 0.0]);
        assert_eq!(history_color(32.0, 32.0), [0.0, 1.0, 0.0]);
        assert_eq!(relative_deviation([2.0; 3], 0.0), 0.0);
        assert!((relative_deviation([2.0; 3], 1.0) - 0.5).abs() < 1e-6);
        assert_eq!(relative_deviation([0.0; 3], 1.0), 1.0);
        assert_eq!(confidence_color(0.0), [1.0, 0.0, 0.0]);
        assert_eq!(confidence_color(1.0), [0.0, 1.0, 0.0]);
        assert_eq!(confidence_color(7.0), [0.0, 1.0, 0.0]);
    }

    #[test]
    fn the_confidence_tile_follows_the_output_only_with_the_switch_on() {
        let pixels = 8 * 4;
        let mut stages = GiDenoiseStages {
            width: 8,
            height: 4,
            raw: vec![[1.0; 3]; pixels],
            demodulated: vec![[1.0; 3]; pixels],
            history_len: vec![1.0; pixels],
            estimate: (vec![[1.0; 3]; pixels], vec![0.0; pixels]),
            passes: vec![vec![[1.0; 3]; pixels]],
            output: vec![[1.0; 3]; pixels],
            confidence: None,
        };
        let settings = GiDenoiseSettings::default();
        let off = stages.grid(&settings);
        assert_eq!(off.tiles.last().map(|t| t.label.as_str()), Some("output"));
        // The left half of the frame restarts, the right half keeps its history.
        stages.confidence = Some((0..pixels).map(|i| if i % 8 < 4 { 0.0 } else { 1.0 }).collect());
        let on = stages.grid(&settings);
        let tile = on.tiles.last().expect("a tile");
        assert_eq!(tile.label, "confidence");
        let at = |x: u32, y: u32| on.pixels[((tile.y + y) * on.width + tile.x + x) as usize];
        assert_eq!((tile.width, tile.height), (2, 1));
        assert_eq!(at(0, 0).rgb, [1.0, 0.0, 0.0]);
        assert_eq!(at(tile.width - 1, tile.height - 1).rgb, [0.0, 1.0, 0.0]);
        assert!(!at(0, 0).light);
    }
}
