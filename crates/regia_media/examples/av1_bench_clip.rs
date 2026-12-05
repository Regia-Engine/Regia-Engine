// SPDX-License-Identifier: MPL-2.0
//! Writes an AV1 WebM for `decode_bench` (ADR-10232): `av1_bench_clip <out.webm> [width] [height] [frames]`
//! (default 1920x1080, 120 frames, 30 fps). The picture is a value-noise texture panned by a fraction of
//! a pixel per frame, so inter frames use sub-pixel motion compensation (the 8-tap filters whose arm64
//! kernels differ by CPU feature) rather than the flat pattern of `PatternClip`. Deterministic: the same
//! arguments write the same pictures (`threads: 1` makes the bitstream repeatable too).

use regia_media::encode::EncodeSettings;
use regia_media::encode::webm::WebmEncoder;

/// A hash-based lattice value in 0..=255.
fn lattice(x: i64, y: i64) -> f32 {
    let mut h =
        (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h ^= h >> 29;
    h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    h ^= h >> 32;
    (h & 0xFF) as f32
}

/// Bilinear value noise with an 8-pixel lattice, sampled at a fractional position.
fn noise(x: f32, y: f32) -> f32 {
    let (gx, gy) = (x / 8.0, y / 8.0);
    let (x0, y0) = (gx.floor(), gy.floor());
    let (fx, fy) = (gx - x0, gy - y0);
    let (x0, y0) = (x0 as i64, y0 as i64);
    let top = lattice(x0, y0) * (1.0 - fx) + lattice(x0 + 1, y0) * fx;
    let bottom = lattice(x0, y0 + 1) * (1.0 - fx) + lattice(x0 + 1, y0 + 1) * fx;
    top * (1.0 - fy) + bottom * fy
}

fn frame(width: u32, height: u32, k: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut yuv = Vec::with_capacity(w * h + 2 * cw * ch);
    // Pan 1.37 px right and 0.61 px down per frame: never a whole-pixel shift.
    let (dx, dy) = (1.37 * k as f32, 0.61 * k as f32);
    for y in 0..h {
        for x in 0..w {
            let v = 0.7 * noise(x as f32 + dx, y as f32 + dy)
                + 0.3 * noise(x as f32 * 3.1 + dx, y as f32 * 3.1 + dy);
            yuv.push(v.clamp(16.0, 235.0) as u8);
        }
    }
    for plane in 0..2u32 {
        let shift = 37.0 * plane as f32;
        for y in 0..ch {
            for x in 0..cw {
                let v = 128.0 + 0.25 * (noise(x as f32 * 2.0 + dx + shift, y as f32 * 2.0 + dy) - 128.0);
                yuv.push(v.clamp(16.0, 240.0) as u8);
            }
        }
    }
    yuv
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(out) = args.next() else {
        eprintln!("usage: av1_bench_clip <out.webm> [width] [height] [frames]");
        std::process::exit(2);
    };
    let mut num = |default: u32| args.next().and_then(|s| s.parse().ok()).unwrap_or(default);
    let (width, height, frames) = (num(1920), num(1080), num(120));
    let settings = EncodeSettings {
        speed: 8,
        keyframe_interval: 60,
        threads: 1,
        ..EncodeSettings::default()
    };
    let path = std::path::Path::new(&out);
    let mut enc = match WebmEncoder::create(path, width, height, 30, 1, &settings) {
        Ok(enc) => enc,
        Err(e) => {
            eprintln!("av1_bench_clip: {} ({e})", e.code());
            std::process::exit(1);
        }
    };
    for k in 0..frames {
        if let Err(e) = enc.push_i420(&frame(width, height, k)) {
            eprintln!("av1_bench_clip: {} ({e})", e.code());
            std::process::exit(1);
        }
    }
    match enc.finish(None) {
        Ok(report) => println!("{report:?}"),
        Err(e) => {
            eprintln!("av1_bench_clip: {} ({e})", e.code());
            std::process::exit(1);
        }
    }
}
