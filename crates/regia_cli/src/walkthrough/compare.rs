// SPDX-License-Identifier: MPL-2.0
//! Two recordings of one tutorial, compared step by step in the region a step points at.
//!
//! Compressed video never repeats a picture bit for bit, so the pictures are compared in cells of
//! [`CELL`] × [`CELL`] pixels: a cell differs when its pixels differ by more than [`CELL_LIMIT`] on
//! average, so noise of the encoder spread over a cell does not count and a changed letter does. The
//! difference of two pictures is the share of their cells that differ.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use regia_media::codec::{self, DecodedPicture, VideoDecoder};
use regia_media::container::{Demuxer, MkvDemuxer};
use regia_media::reference::picture_to_rgba8;
use serde::Serialize;

use super::record::Region;

/// The side of a cell in pixels: about the size of a small letter.
pub const CELL: u32 = 8;
/// The mean difference of a cell's pixels, of 255, above which the cell differs.
pub const CELL_LIMIT: f64 = 16.0;
/// The share of differing cells above which a step's picture is changed, when the manifest states
/// none.
pub const DEFAULT_LIMIT: f64 = 0.05;

/// The comparison of one step's picture with the published one.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PictureReport {
    /// The region the published step points at, in the picture's pixels.
    pub region: Region,
    /// The share of the region's cells that differ; `null` when the pictures were not compared.
    pub difference: Option<f64>,
    /// The share above which the step is `changed`.
    pub limit: f64,
    /// The published frame, a file name in the report folder. Only for a changed picture.
    pub recorded: Option<String>,
    /// The frame of this run.
    pub rerun: Option<String>,
    /// Why the pictures were not compared.
    pub reason: Option<String>,
}

impl PictureReport {
    /// Whether the picture differs by more than the limit.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.difference.is_some_and(|share| share > self.limit)
    }

    /// The result as one line of text.
    #[must_use]
    pub fn line(&self) -> String {
        let limit = self.limit * 100.0;
        match (self.difference, &self.reason) {
            (Some(share), _) => format!(
                "picture: {:.1} % of the region differs (limit {limit:.1} %)",
                share * 100.0
            ),
            (None, reason) => format!(
                "picture not compared: {}",
                reason.as_deref().unwrap_or("no reason given")
            ),
        }
    }
}

/// A picture as tightly packed RGBA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// Pixels across.
    pub width: u32,
    /// Pixels down.
    pub height: u32,
    /// Four bytes per pixel, row by row from the top.
    pub rgba: Vec<u8>,
}

impl Frame {
    /// The red, green and blue of a pixel; black outside the picture.
    fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 4;
        match self.rgba.get(at..at + 3) {
            Some(rgb) if x < self.width => [rgb[0], rgb[1], rgb[2]],
            _ => [0; 3],
        }
    }

    /// Writes the picture as a PNG file.
    ///
    /// # Errors
    ///
    /// Why the file could not be written.
    pub fn write_png(&self, path: &Path) -> Result<(), String> {
        image::save_buffer_with_format(
            path,
            &self.rgba,
            self.width,
            self.height,
            image::ExtendedColorType::Rgba8,
            image::ImageFormat::Png,
        )
        .map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// The share of the cells of `region` in which `a` and `b` differ, 0 to 1. A region with no pixel in
/// the pictures has no difference.
#[must_use]
pub fn difference(a: &Frame, b: &Frame, region: Region) -> f64 {
    let right = region.x.saturating_add(region.width).min(a.width.max(b.width));
    let bottom = region.y.saturating_add(region.height).min(a.height.max(b.height));
    let (mut cells, mut differing) = (0_u32, 0_u32);
    for top in (region.y..bottom).step_by(CELL as usize) {
        for left in (region.x..right).step_by(CELL as usize) {
            let (mut sum, mut pixels) = (0_u32, 0_u32);
            for y in top..bottom.min(top + CELL) {
                for x in left..right.min(left + CELL) {
                    let (one, other) = (a.pixel(x, y), b.pixel(x, y));
                    // The largest of the three, so that a change of color alone counts in full.
                    let apart = one.iter().zip(other).map(|(p, q)| p.abs_diff(q)).max();
                    sum += u32::from(apart.unwrap_or(0));
                    pixels += 1;
                }
            }
            cells += 1;
            differing += u32::from(f64::from(sum) > CELL_LIMIT * f64::from(pixels));
        }
    }
    if cells == 0 {
        return 0.0;
    }
    f64::from(differing) / f64::from(cells)
}

/// The pictures of a WebM file, read from its start on.
pub struct Film {
    file: MkvDemuxer<BufReader<File>>,
    track: u64,
    decoder: Box<dyn VideoDecoder>,
    ready: VecDeque<DecodedPicture>,
    /// The number of the first picture in `ready`.
    next: u64,
    ended: bool,
}

impl Film {
    /// Opens the video at `path`.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or holds no video this program decodes.
    pub fn open(path: &Path) -> Result<Self, String> {
        let named = |e: String| format!("{}: {e}", path.display());
        let file = File::open(path).map_err(|e| named(e.to_string()))?;
        let mut file = MkvDemuxer::open(BufReader::new(file)).map_err(|e| named(e.to_string()))?;
        let info = file.probe().map_err(|e| named(e.to_string()))?;
        let track = info
            .video_track()
            .ok_or_else(|| named("no video in it".to_owned()))?
            .clone();
        let decoder = codec::video_decoder_for(&track).map_err(|e| named(e.to_string()))?;
        Ok(Self {
            file,
            track: track.number,
            decoder,
            ready: VecDeque::new(),
            next: 0,
            ended: false,
        })
    }

    /// Picture `number`, from 0. The pictures before it are gone afterwards, so `number` never goes
    /// back.
    ///
    /// # Errors
    ///
    /// The file does not decode or has no such picture.
    pub fn frame(&mut self, number: u64) -> Result<Frame, String> {
        if number < self.next {
            return Err(format!("picture {number} comes before one already read"));
        }
        loop {
            while let Some(picture) = self.ready.front() {
                if self.next == number {
                    return Ok(Frame {
                        width: picture.width,
                        height: picture.height,
                        rgba: picture_to_rgba8(picture),
                    });
                }
                self.ready.pop_front();
                self.next += 1;
            }
            if self.ended {
                return Err(format!(
                    "the video has {} pictures, not {}",
                    self.next,
                    number + 1
                ));
            }
            match self.file.next_packet().map_err(|e| e.to_string())? {
                Some(packet) if packet.track == self.track => {
                    let pictures = self.decoder.decode(&packet).map_err(|e| e.to_string())?;
                    self.ready.extend(pictures);
                }
                Some(_) => {}
                None => {
                    self.ready
                        .extend(self.decoder.drain().map_err(|e| e.to_string())?);
                    self.ended = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION: Region = Region {
        x: 8,
        y: 8,
        width: 40,
        height: 16,
    };

    fn flat(value: u8) -> Frame {
        Frame {
            width: 64,
            height: 48,
            rgba: [value, value, value, 255].repeat(64 * 48),
        }
    }

    fn paint(frame: &mut Frame, region: Region, rgb: [u8; 3]) {
        for y in region.y..region.y + region.height {
            for x in region.x..region.x + region.width {
                let at = ((y * frame.width + x) * 4) as usize;
                frame.rgba[at..at + 3].copy_from_slice(&rgb);
            }
        }
    }

    #[test]
    fn noise_is_no_difference_and_a_painted_cell_is() {
        let before = flat(100);
        assert!(difference(&before, &before, REGION).abs() < f64::EPSILON);
        assert!(difference(&before, &flat(108), REGION).abs() < f64::EPSILON);
        let mut after = flat(100);
        let cell = Region {
            x: 16,
            y: 8,
            width: 8,
            height: 8,
        };
        // Blue alone: its brightness hardly changes.
        paint(&mut after, cell, [100, 100, 160]);
        assert!((difference(&before, &after, REGION) - 0.1).abs() < 1e-9);
        assert!((difference(&before, &flat(200), REGION) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn only_the_region_counts() {
        let mut after = flat(100);
        let outside = Region {
            x: 0,
            y: 32,
            width: 64,
            height: 16,
        };
        paint(&mut after, outside, [255, 0, 0]);
        assert!(difference(&flat(100), &after, REGION).abs() < f64::EPSILON);
        let off = Region {
            x: 64,
            y: 48,
            width: 8,
            height: 8,
        };
        assert!(difference(&flat(100), &after, off).abs() < f64::EPSILON);
    }
}
