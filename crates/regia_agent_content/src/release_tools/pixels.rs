// SPDX-License-Identifier: MPL-2.0
//! Seven-view RGB parity gate (ADR-11298), no reference goldens.
use serde_json::{Value, json};
use std::{io::BufReader, path::Path};

/// Required view names: six establishing/detail cameras and one chase view.
pub const VIEWS: [&str; 7] = [
    "camera-1", "camera-2", "camera-3", "camera-4", "camera-5", "camera-6", "chase",
];

fn read(path: &Path) -> Result<(u32, u32, Vec<u8>), &'static str> {
    let meta = std::fs::symlink_metadata(path).map_err(|_| "parity_image_missing")?;
    if !meta.is_file() || meta.len() > 128 * 1024 * 1024 {
        return Err("parity_image_invalid");
    }
    let file = regia_core::regular_file::open(path).map_err(|_| "parity_image_missing")?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_limits(png::Limits {
        bytes: 128 * 1024 * 1024,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|_| "parity_image_invalid")?;
    let rgb_bytes = u64::from(reader.info().width)
        .checked_mul(u64::from(reader.info().height))
        .and_then(|n| n.checked_mul(3))
        .ok_or("parity_image_invalid")?;
    if rgb_bytes > 128 * 1024 * 1024 {
        return Err("parity_image_invalid");
    }
    let size = reader.output_buffer_size().ok_or("parity_image_invalid")?;
    if size > 128 * 1024 * 1024 {
        return Err("parity_image_invalid");
    }
    let mut bytes = vec![0; size];
    let info = reader
        .next_frame(&mut bytes)
        .map_err(|_| "parity_image_invalid")?;
    bytes.truncate(info.buffer_size());
    let mut rgb = Vec::new();
    match info.color_type {
        png::ColorType::Rgb => rgb = bytes,
        png::ColorType::Rgba => {
            for pixel in bytes.as_chunks::<4>().0 {
                rgb.extend_from_slice(&pixel[..3]);
            }
        }
        png::ColorType::Grayscale => {
            for v in bytes {
                rgb.extend_from_slice(&[v; 3]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for pixel in bytes.as_chunks::<2>().0 {
                rgb.extend_from_slice(&[pixel[0]; 3]);
            }
        }
        _ => return Err("parity_image_invalid"),
    }
    if rgb.is_empty() {
        return Err("parity_image_invalid");
    }
    Ok((info.width, info.height, rgb))
}

/// Compare all seven PNGs by mean absolute RGB channel error / 255, inclusive threshold.
/// A package image with mean RGB below 8/255 fails even when both sides are black.
/// No file is written. Missing, invalid and differently sized images fail closed.
///
/// # Errors
/// `parity_bad_params` for a nonfinite threshold outside 0..=1; `parity_image_missing`,
/// `parity_image_invalid`, or `parity_image_size` for unusable pairs.
#[tracing::instrument(skip_all)]
pub fn compare_stills(dev: &Path, package: &Path, threshold: f64) -> Result<Value, &'static str> {
    if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
        return Err("parity_bad_params");
    }
    let mut views = Vec::new();
    for view in VIEWS {
        let (w, h, a) = read(&dev.join(format!("{view}.png")))?;
        let (pw, ph, b) = read(&package.join(format!("{view}.png")))?;
        if (w, h) != (pw, ph) || a.len() != b.len() {
            return Err("parity_image_size");
        }
        let difference: u64 = a.iter().zip(&b).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        let mean = difference as f64 / (a.len() as f64 * 255.0);
        let luma = b.iter().map(|v| u64::from(*v)).sum::<u64>() as f64 / b.len() as f64;
        views.push(json!({"view":view,"mean_rgb_error":mean,"package_mean_rgb":luma,"ok":mean <= threshold && luma >= 8.0,"width":w,"height":h}));
    }
    Ok(json!({"ok":views.iter().all(|v| v["ok"] == true),"threshold":threshold,"views":views}))
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    fn write(dir: &Path, value: u8) {
        std::fs::create_dir_all(dir).expect("dir");
        for view in VIEWS {
            let file = File::create(dir.join(format!("{view}.png"))).expect("file");
            let mut encoder = png::Encoder::new(file, 2, 2);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .expect("header")
                .write_image_data(&[value; 12])
                .expect("png");
        }
    }
    #[test]
    fn pixel_threshold_missing_and_black_are_not_false_passes() {
        let dir = regia_test_utils::unique_temp_dir("parity-pixels");
        let dev = dir.join("dev");
        let pkg = dir.join("pkg");
        write(&dev, 100);
        write(&pkg, 107);
        assert_eq!(compare_stills(&dev, &pkg, 0.03).expect("compare")["ok"], true);
        assert_eq!(
            compare_stills(&dev, &pkg, 7.0 / 255.0).expect("inclusive threshold")["ok"],
            true
        );
        let file = File::create(pkg.join("camera-1.png")).expect("size file");
        let mut encoder = png::Encoder::new(file, 3, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .expect("header")
            .write_image_data(&[100; 9])
            .expect("png");
        assert_eq!(
            compare_stills(&dev, &pkg, 0.03).expect_err("size"),
            "parity_image_size"
        );
        write(&pkg, 108);
        assert_eq!(compare_stills(&dev, &pkg, 0.03).expect("compare")["ok"], false);
        write(&dev, 0);
        write(&pkg, 0);
        assert_eq!(compare_stills(&dev, &pkg, 0.03).expect("compare")["ok"], false);
        std::fs::remove_file(pkg.join("chase.png")).expect("remove");
        assert_eq!(
            compare_stills(&dev, &pkg, 0.03).expect_err("missing"),
            "parity_image_missing"
        );
        assert_eq!(
            compare_stills(&dev, &pkg, f64::NAN).expect_err("threshold"),
            "parity_bad_params"
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[cfg(test)]
mod invalid_tests {
    use super::*;
    #[test]
    fn malformed_png_is_refused() {
        let dir = regia_test_utils::unique_temp_dir("parity-invalid-png");
        std::fs::write(dir.join("camera-1.png"), b"not a png").expect("write");
        assert_eq!(
            compare_stills(&dir, &dir, 0.03).expect_err("invalid"),
            "parity_image_invalid"
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
