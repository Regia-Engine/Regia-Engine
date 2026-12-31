// SPDX-License-Identifier: MPL-2.0
//! The CPU path: the same integer arithmetic as `texture-effect.wgsl` and `texture-pack.wgsl`.

use std::sync::LazyLock;

use super::effects::{Pass, PassKind};
use super::uploads::Conversion;
use super::{PackSlot, SourceImage, TextureEncoding};

/// One texel: four unorm16 channels.
pub(super) type Texel = [u16; 4];

/// The unorm16 linear value of each sRGB byte.
static SRGB_TO_LINEAR: LazyLock<[u16; 256]> = LazyLock::new(|| {
    std::array::from_fn(|byte| {
        let v = byte as f64 / 255.0;
        let linear = if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        };
        (linear * 65535.0).round() as u16
    })
});

/// Element `i`: the smallest linear unorm16 value whose sRGB byte is at least `i`.
pub(super) static SRGB_THRESHOLDS: LazyLock<[u32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|byte| {
        if byte == 0 {
            return 0;
        }
        // The linear value half a byte step below `byte`.
        let v = (byte as f64 - 0.5) / 255.0;
        let linear = if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        };
        (linear * 65535.0).ceil() as u32
    })
});

/// The working texels of a decoded source.
pub(super) fn convert(source: &SourceImage, conversion: Conversion) -> Vec<Texel> {
    let wide = |v: u8| u16::from(v) * 257;
    let texels = source.rgba8().as_chunks::<4>().0.iter();
    match conversion {
        Conversion::Linear => texels.map(|px| px.map(wide)).collect(),
        Conversion::Srgb => {
            let table = &*SRGB_TO_LINEAR;
            texels
                .map(|&[r, g, b, a]| {
                    [
                        table[usize::from(r)],
                        table[usize::from(g)],
                        table[usize::from(b)],
                        wide(a),
                    ]
                })
                .collect()
        }
        Conversion::Luma => texels
            .map(|px| [wide(crate::texture_pack::luma(px)); 4])
            .collect(),
    }
}

fn level(value: u32, [in_black, in_white, out_black, out_white]: [u32; 4]) -> u32 {
    let range = in_white - in_black;
    let offset = value.clamp(in_black, in_white) - in_black;
    if out_white >= out_black {
        out_black + (offset * (out_white - out_black) + range / 2) / range
    } else {
        out_black - (offset * (out_black - out_white) + range / 2) / range
    }
}

/// The coordinate of blur tap `position + step`, with the edge rule applied.
fn neighbor(position: i64, length: usize, wrap: bool) -> usize {
    let length = length as i64;
    let moved = if wrap {
        position.rem_euclid(length)
    } else {
        position.clamp(0, length - 1)
    };
    moved as usize
}

/// One line of a box blur with a running sum; `at` maps a position on the line to a texel index.
fn blur_line(src: &[Texel], out: &mut [Texel], length: usize, at: impl Fn(usize) -> usize, pass: &Pass) {
    let radius = i64::from(pass.radius);
    let wrap = pass.select[0] == 1;
    let taps = 2 * pass.radius + 1;
    let read = |position: i64| src[at(neighbor(position, length, wrap))].map(u32::from);
    let mut sum = [0u32; 4];
    for step in -radius..=radius {
        let texel = read(step);
        for c in 0..4 {
            sum[c] += texel[c];
        }
    }
    for i in 0..length {
        out[at(i)] = sum.map(|s| ((s + taps / 2) / taps) as u16);
        let (enter, leave) = (read(i as i64 + radius + 1), read(i as i64 - radius));
        for c in 0..4 {
            sum[c] = sum[c] + enter[c] - leave[c];
        }
    }
}

/// `pass` over a `width` by `height` image.
pub(super) fn run_pass(src: &[Texel], width: u32, height: u32, pass: &Pass) -> Vec<Texel> {
    let (w, h) = (width as usize, height as usize);
    let masked = |f: &dyn Fn(u32) -> u32| -> Vec<Texel> {
        src.iter()
            .map(|px| {
                std::array::from_fn(|c| {
                    if pass.select[c] == 1 {
                        f(u32::from(px[c])) as u16
                    } else {
                        px[c]
                    }
                })
            })
            .collect()
    };
    match pass.kind {
        PassKind::Invert => masked(&|v| 65535 - v),
        PassKind::Levels => masked(&|v| level(v, pass.values)),
        PassKind::Channels => src
            .iter()
            .map(|px| {
                let [r, g, b, _] = px.map(u32::from);
                std::array::from_fn(|c| match pass.select[c] {
                    i @ 0..=3 => px[i as usize],
                    4 => ((2126 * r + 7152 * g + 722 * b + 5000) / 10000) as u16,
                    _ => pass.values[c] as u16,
                })
            })
            .collect(),
        PassKind::BlurX => {
            let mut out = vec![[0; 4]; src.len()];
            for y in 0..h {
                blur_line(src, &mut out, w, |x| y * w + x, pass);
            }
            out
        }
        PassKind::BlurY => {
            let mut out = vec![[0; 4]; src.len()];
            for x in 0..w {
                blur_line(src, &mut out, h, |y| y * w + x, pass);
            }
            out
        }
    }
}

/// The packed RGBA8 of `texels` texels read from `images`.
pub(super) fn pack(
    images: &[&[Texel]],
    texels: usize,
    slots: &[PackSlot; 4],
    encoding: TextureEncoding,
) -> Vec<u8> {
    let mut rgba8 = vec![0u8; texels * 4];
    let thresholds = &*SRGB_THRESHOLDS;
    for (out_channel, slot) in slots.iter().enumerate() {
        let out = rgba8.as_chunks_mut::<4>().0.iter_mut();
        match *slot {
            PackSlot::Constant(value) => out.for_each(|px| px[out_channel] = value),
            PackSlot::Image {
                image,
                channel,
                invert,
            } => {
                let curve = encoding == TextureEncoding::Srgb && out_channel < 3;
                for (px, source) in out.zip(images[image]) {
                    let value = u32::from(source[channel]);
                    let byte = if curve {
                        (thresholds.partition_point(|&t| t <= value) - 1) as u8
                    } else {
                        ((value + 128) / 257) as u8
                    };
                    px[out_channel] = if invert { 255 - byte } else { byte };
                }
            }
        }
    }
    rgba8
}
