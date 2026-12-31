// SPDX-License-Identifier: MPL-2.0
//! Atlas page cap, linear-extrude warning and the cook's pack report (spec 86 § 19.3, § 19.4).

use std::path::Path;

use regia_asset_pipeline::atlas_cook::{atlas_extrude_linear_count, cook_atlas_capped};
use regia_test_utils::TempDir;

fn solid(path: &Path, rgba: [u8; 4]) {
    let image = image::RgbaImage::from_fn(3000, 3000, |_, _| image::Rgba(rgba));
    image.save(path).expect("write the sprite");
}

fn pixels_match(page: &regia_2d::RgbaImage, rect: [u32; 4], rgba: [u8; 4]) {
    let [x, y, w, h] = rect;
    assert_eq!((w, h), (3000, 3000));
    for py in 0..h {
        for px in 0..w {
            let at = (((y + py) * page.width + x + px) * 4) as usize;
            assert_eq!(
                &page.rgba8[at..at + 4],
                &rgba,
                "packed texel differs from the source"
            );
        }
    }
}

/// Two sprites that cannot share a 4096 page spill onto two pages. Pixels are not scaled.
#[test]
fn a_sheet_over_the_android_cap_spills_to_two_pages() {
    let dir = TempDir::new("atlas-page-cap");
    solid(&dir.join("a.png"), [1, 2, 3, 255]);
    solid(&dir.join("b.png"), [4, 5, 6, 255]);
    let text = r#"(
        version: 1,
        max_size: 4096,
        padding: 0,
        extrude: 0,
        sprites: [
            (name: "a", image: "a.png"),
            (name: "b", image: "b.png"),
        ],
    )"#;
    let detail = cook_atlas_capped(text, &dir, 4096).expect("cooks under the Android cap");
    assert_eq!(detail.atlas.pages.len(), 2);
    assert_eq!(detail.report.pages, 2);
    assert_eq!(detail.placements.len(), 2);
    assert!(!detail.warned_extrude);
    let a = detail.atlas.sprite("a").expect("a");
    let b = detail.atlas.sprite("b").expect("b");
    assert_ne!(a.page, b.page);
    pixels_match(&detail.atlas.pages[a.page as usize], a.rect, [1, 2, 3, 255]);
    pixels_match(&detail.atlas.pages[b.page as usize], b.rect, [4, 5, 6, 255]);
}

/// A linear atlas with extrude 0 warns, repeats one edge pixel and builds a mip chain.
#[test]
fn a_linear_atlas_with_no_extrude_warns_and_builds_mips() {
    let dir = TempDir::new("atlas-extrude-linear");
    let image = image::RgbaImage::from_fn(4, 4, |x, y| image::Rgba([x as u8, y as u8, 9, 255]));
    image.save(dir.join("dot.png")).expect("write the sprite");
    let text = r#"(
        version: 1,
        filter: linear,
        extrude: 0,
        padding: 0,
        max_size: 64,
        sprites: [(name: "dot", image: "dot.png")],
    )"#;
    let before = atlas_extrude_linear_count();
    let detail = cook_atlas_capped(text, &dir, 8192).expect("cooks");
    assert!(detail.warned_extrude);
    assert_eq!(detail.extrude, 1);
    assert!(detail.mip_levels > 1);
    assert_eq!(detail.mip_chains.len(), detail.atlas.pages.len());
    assert!(detail.mip_chains.iter().all(|chain| chain.len() > 1));
    assert_eq!(atlas_extrude_linear_count(), before + 1);
    let dot = detail.atlas.sprite("dot").expect("dot");
    assert_eq!((dot.rect[2], dot.rect[3]), (4, 4));
}
