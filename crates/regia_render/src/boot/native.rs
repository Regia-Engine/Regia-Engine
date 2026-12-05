// SPDX-License-Identifier: MPL-2.0
//! One opaque, top-down sRGB frame for a native window.

use super::{BootSplash, image_rect, rasterize_text, text_rect};
use regia_core::math::{linear_to_srgb, srgb_to_linear};

pub(crate) type PresentResult<T> = Result<T, Box<dyn std::error::Error>>;

pub(crate) struct Frame {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Opaque ARGB words. Native presenters may ignore the high byte.
    pub(crate) pixels: Vec<u32>,
}

fn encode(v: f32) -> u8 {
    (linear_to_srgb(v.clamp(0.0, 1.0)) * 255.0).round() as u8
}

impl Frame {
    pub(crate) fn compose(splash: &BootSplash, width: u32, height: u32) -> PresentResult<Self> {
        // A one-shot bitmap may cover an 8K monitor. Bound transient startup memory on
        // oversized virtual desktops and keep native stride and coordinate conversions in range.
        let count = u64::from(width) * u64::from(height);
        if count == 0 || count > 64 * 1024 * 1024 || width > i16::MAX as u32 || height > i16::MAX as u32 {
            return Err("unsupported software splash extent".into());
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(count as usize)?;
        let [r, g, b, _] = splash.background.map(encode);
        pixels.resize(count as usize, u32::from_be_bytes([255, r, g, b]));
        let mut frame = Self {
            width,
            height,
            pixels,
        };
        let image = splash.image.as_ref().filter(|i| i.valid());
        let text = rasterize_text(&splash.text);
        let aspect = width as f32 / height as f32;
        if let Some(i) = image {
            let size = (i.width, i.height);
            frame.blit(
                &i.rgba,
                size,
                image_rect(splash.image_scale, aspect, size, text.is_some()),
                [1.0; 4],
            );
        }
        if let Some((w, h, rgba)) = text {
            let rect = text_rect(splash.text_scale, aspect, (w, h), image.is_some());
            frame.blit(&rgba, (w, h), rect, splash.text_color);
        }
        Ok(frame)
    }

    fn blit(&mut self, rgba: &[u8], (sw, sh): (u32, u32), rect: [f32; 4], tint: [f32; 4]) {
        let [x0, y0, x1, y1] = rect;
        let w = self.width as f32 * 0.5;
        let h = self.height as f32 * 0.5;
        let (left, top) = ((1.0 + x0) * w, (1.0 - y1) * h);
        let (right, bottom) = ((1.0 + x1) * w, (1.0 - y0) * h);
        // Each covered pixel center samples the corresponding top-down source texel.
        let x_start = (left - 0.5).ceil() as usize;
        let x_end = ((right - 0.5).ceil() as usize).min(self.width as usize);
        let y_start = (top - 0.5).ceil() as usize;
        let y_end = ((bottom - 0.5).ceil() as usize).min(self.height as usize);
        let sx = sw as f32 / (right - left);
        let sy = sh as f32 / (bottom - top);
        for y in y_start..y_end {
            let ty = (((y as f32 + 0.5 - top) * sy) as u32).min(sh - 1) as usize;
            let row = &mut self.pixels[y * self.width as usize..][..self.width as usize];
            for (x, pixel) in row.iter_mut().enumerate().take(x_end).skip(x_start) {
                let tx = (((x as f32 + 0.5 - left) * sx) as u32).min(sw - 1) as usize;
                let offset = (ty * sw as usize + tx) * 4;
                let src = &rgba[offset..offset + 4];
                let alpha = f32::from(src[3]) / 255.0 * tint[3].clamp(0.0, 1.0);
                if alpha == 0.0 {
                    continue;
                }
                if alpha == 1.0 && tint == [1.0; 4] {
                    *pixel = u32::from_be_bytes([255, src[0], src[1], src[2]]);
                    continue;
                }
                let dst = pixel.to_be_bytes();
                let channel = |i: usize| {
                    let fg = srgb_to_linear(f32::from(src[i]) / 255.0) * tint[i];
                    let bg = srgb_to_linear(f32::from(dst[i + 1]) / 255.0);
                    encode(fg * alpha + bg * (1.0 - alpha))
                };
                *pixel = u32::from_be_bytes([255, channel(0), channel(1), channel(2)]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SplashImage;

    #[test]
    fn pixels_fit_and_composite_in_linear_light_in_top_down_order() {
        let mut splash = BootSplash::new().with_image(SplashImage {
            width: 2,
            height: 2,
            rgba: [255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 128, 0, 255, 0, 255].into(),
        });
        splash.background = [1.0, 1.0, 1.0, 1.0];
        let frame = Frame::compose(&splash, 8, 4).expect("compose");
        assert_eq!((frame.width, frame.height), (8, 4));
        assert_eq!(
            &frame.pixels[10..14],
            &[0xffffffff, 0xffff0000, 0xffffffff, 0xffffffff]
        );
        assert_eq!(
            &frame.pixels[18..22],
            &[0xffffffff, 0xffbbbbff, 0xff00ff00, 0xffffffff]
        );
    }

    #[test]
    fn oversized_image_is_ignored_and_invalid_window_never_allocates() {
        let mut splash = BootSplash::new()
            .with_image(SplashImage {
                width: u32::MAX,
                height: u32::MAX,
                rgba: [].into(),
            })
            .with_text("A");
        splash.text_color = [1.0, 0.0, 0.0, 1.0];
        splash.text_scale = 0.2;
        let frame = Frame::compose(&splash, 50, 50).expect("text only");
        assert!(frame.pixels.contains(&0xffff0000));
        assert_eq!(frame.pixels[0], 0xff000000);
        assert!(Frame::compose(&splash, 0, 50).is_err());
        assert!(Frame::compose(&splash, u32::MAX, u32::MAX).is_err());
    }
}
