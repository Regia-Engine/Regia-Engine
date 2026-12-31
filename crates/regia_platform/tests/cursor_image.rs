// SPDX-License-Identifier: MPL-2.0
//! `CursorImage`: what `CursorImage::new` accepts and refuses, and how images compare.

use regia_platform::{CursorImage, CursorImageError, MAX_CURSOR_IMAGE_SIZE, Window};

fn pixels(w: u32, h: u32) -> Vec<u8> {
    vec![255; (w * h * 4) as usize]
}

#[test]
fn a_32x32_image_with_its_hotspot_inside_is_accepted() {
    let image = CursorImage::new(pixels(32, 32), (32, 32), (15, 15)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(image.size(), (32, 32));
    assert_eq!(image.hotspot(), (15, 15));
    assert_eq!(image.rgba().len(), 32 * 32 * 4);
    let mut window = Window::default();
    assert_eq!(window.cursor_image, None, "the default arrow by default");
    window.cursor_image = Some(image);
    assert!(window.cursor_image.is_some());
}

#[test]
fn bad_sizes_lengths_and_hotspots_are_refused_with_stable_codes() {
    let too_big = MAX_CURSOR_IMAGE_SIZE + 1;
    let cases = [
        (
            CursorImage::new(Vec::new(), (0, 8), (0, 0)),
            "cursor_image_bad_size",
        ),
        (
            CursorImage::new(pixels(too_big, 1), (too_big, 1), (0, 0)),
            "cursor_image_bad_size",
        ),
        (
            CursorImage::new(pixels(8, 7), (8, 8), (0, 0)),
            "cursor_image_bad_length",
        ),
        (
            CursorImage::new(pixels(8, 8), (8, 8), (8, 0)),
            "cursor_image_hotspot_outside",
        ),
        (
            CursorImage::new(pixels(8, 8), (8, 8), (0, 8)),
            "cursor_image_hotspot_outside",
        ),
    ];
    for (result, code) in cases {
        let err = result.err().unwrap_or_else(|| panic!("{code} accepted"));
        assert_eq!(err.code(), code);
        assert!(err.to_string().starts_with(code), "{err}");
    }
    assert_eq!(
        CursorImage::new(pixels(8, 7), (8, 8), (0, 0)).err(),
        Some(CursorImageError::BadLength {
            expected: 256,
            actual: 224
        })
    );
}

#[test]
fn the_largest_image_and_the_far_corner_hotspot_are_accepted() {
    let side = MAX_CURSOR_IMAGE_SIZE;
    assert!(CursorImage::new(pixels(side, side), (side, side), (side - 1, side - 1)).is_ok());
    assert!(CursorImage::new(pixels(1, 1), (1, 1), (0, 0)).is_ok());
}

#[test]
fn images_compare_by_content_and_debug_leaves_out_the_pixels() {
    let a = CursorImage::new(pixels(4, 4), (4, 4), (1, 1)).unwrap_or_else(|e| panic!("{e}"));
    let b = CursorImage::new(pixels(4, 4), (4, 4), (1, 1)).unwrap_or_else(|e| panic!("{e}"));
    let moved = CursorImage::new(pixels(4, 4), (4, 4), (2, 1)).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(a, b, "separate allocations, same image");
    assert_eq!(a, a.clone());
    assert_ne!(a, moved, "the hotspot is part of the image");
    let debug = format!("{a:?}");
    assert!(debug.contains("size") && !debug.contains("255"), "{debug}");
}
