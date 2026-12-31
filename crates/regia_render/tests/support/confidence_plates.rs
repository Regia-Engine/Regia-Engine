// SPDX-License-Identifier: MPL-2.0
//! Optional evidence for the card comparison. All files live outside the golden store.

use std::path::PathBuf;

use regia_test_utils::golden::{DEFAULT_SSIM_THRESHOLD, read_png_rgba8, ssim_rgba8};

/// Save the measured frame and compare with an earlier run if supplied.
pub fn capture(name: &str, width: u32, height: u32, pixels: &[u8]) {
    if let Some(reference) = regia_core::brand::env_var_os("REGIA_CONFIDENCE_COMPARE") {
        let path = PathBuf::from(reference).join(format!("{name}.png"));
        let (before, w, h) = read_png_rgba8(&path).expect("read comparison image");
        assert_eq!((w, h), (width, height));
        let score = ssim_rgba8(&before, pixels, w, h).expect("compare frames");
        let (max_diff, _) = regia_test_utils::golden::pixel_delta(pixels, &before, 0);
        eprintln!("{name}: SSIM {score:.9}, max channel delta {max_diff}");
        assert!(score >= DEFAULT_SSIM_THRESHOLD, "{name}: {score}");
    }
    if let Some(out) = regia_core::brand::env_var_os("REGIA_CONFIDENCE_PLATES") {
        std::fs::create_dir_all(&out).expect("capture directory");
        let path = PathBuf::from(out).join(format!("{name}.png"));
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("PNG header");
        writer.write_image_data(pixels).expect("PNG pixels");
        writer.finish().expect("PNG end");
        regia_test_utils::write_atomic(&path, &bytes).expect("save card image");
    }
}
