// SPDX-License-Identifier: MPL-2.0
use super::*;

/// The attributes every icon's root element carries in the house style.
const STYLE: [&str; 6] = [
    r#"viewBox="0 0 24 24""#,
    r#"fill="none""#,
    r#"stroke="currentColor""#,
    r#"stroke-width="1.5""#,
    r#"stroke-linecap="round""#,
    r#"stroke-linejoin="round""#,
];

#[test]
fn every_icon_follows_the_house_style() {
    for icon in Icon::ALL {
        let svg = icon.svg();
        let root_end = svg.find('>').unwrap_or(svg.len());
        let root = &svg[..root_end];
        for attr in STYLE {
            assert!(root.contains(attr), "{}: root lacks {attr}", icon.name());
        }
        // No fixed colors, embedded images, text, styles or scripts: the tint is the only color.
        for banned in ["#", "<image", "<text", "style", "<script", "href", "rgb("] {
            assert!(!svg.contains(banned), "{} contains {banned}", icon.name());
        }
    }
}

#[test]
fn names_are_unique_and_match_their_files() {
    let mut names = std::collections::BTreeSet::new();
    for icon in Icon::ALL {
        assert!(names.insert(icon.name()), "duplicate {}", icon.name());
        let file = format!("{}/{}.svg", icon.origin().name(), icon.name());
        assert_eq!(icon.path(), file);
        assert_eq!(Icon::from_name(icon.name()), Some(*icon));
        assert!(
            icon.name().bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
            "{}",
            icon.name()
        );
    }
    assert_eq!(Icon::from_name("no-such-icon"), None);
}

#[test]
fn the_house_set_is_complete_and_the_editor_additions_cover_the_brief() {
    let house = Icon::ALL
        .iter()
        .filter(|i| i.origin() == IconOrigin::House)
        .count();
    assert_eq!(house, 80);
    for name in [
        "mesh",
        "light",
        "camera",
        "audio",
        "physics-body",
        "collider",
        "particle",
        "script",
        "scene",
        "prefab",
        "move",
        "rotate",
        "scale",
        "snap",
        "local",
        "global",
        "play",
        "stop",
        "step",
        "project",
        "import",
        "scan",
        "sort",
        "star",
        "warning-badge",
    ] {
        assert!(Icon::from_name(name).is_some(), "missing {name}");
    }
}

#[test]
fn the_bundled_files_are_all_embedded() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
    let mut on_disk = Vec::new();
    for origin in ["house", "editor"] {
        let entries = match std::fs::read_dir(dir.join(origin)) {
            Ok(entries) => entries,
            Err(err) => panic!("{origin}: {err}"),
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".svg") {
                on_disk.push(format!("{origin}/{stem}.svg"));
            }
        }
    }
    on_disk.sort();
    let mut embedded: Vec<String> = Icon::ALL.iter().map(|i| i.path().to_owned()).collect();
    embedded.sort();
    assert_eq!(on_disk, embedded);
}

#[test]
fn every_icon_rasterizes_with_ink_inside_the_square() {
    for icon in Icon::ALL {
        let Some(image) = rasterize(*icon, 24, Color32::WHITE) else {
            panic!("{} did not rasterize", icon.name());
        };
        assert_eq!(image.size, [24, 24]);
        let inked = image.pixels.iter().filter(|p| p.a() > 0).count();
        assert!(inked > 8, "{} has {inked} inked pixels", icon.name());
        assert!(inked < 24 * 24, "{} fills the whole square", icon.name());
    }
}

#[test]
fn the_tint_colors_the_strokes_and_its_alpha_scales_them() {
    let red = Color32::from_rgb(0xe0, 0x30, 0x30);
    let Some(image) = rasterize(Icon::Folder, 48, red) else {
        panic!("folder did not rasterize");
    };
    let solid = image
        .pixels
        .iter()
        .max_by_key(|p| p.a())
        .copied()
        .unwrap_or_default();
    assert_eq!(solid.a(), 255);
    assert_eq!(solid.to_srgba_unmultiplied(), [0xe0, 0x30, 0x30, 255]);

    let half = Color32::from_rgba_unmultiplied(255, 255, 255, 128);
    let Some(image) = rasterize(Icon::Folder, 48, half) else {
        panic!("folder did not rasterize");
    };
    let max = image.pixels.iter().map(|p| p.a()).max().unwrap_or(0);
    assert_eq!(max, 128);
}

#[test]
fn rasterize_refuses_zero_and_oversized_squares() {
    assert!(rasterize(Icon::Plus, 0, Color32::WHITE).is_none());
    assert!(rasterize(Icon::Plus, MAX_ICON_PIXELS + 1, Color32::WHITE).is_none());
    assert!(rasterize(Icon::Plus, MAX_ICON_PIXELS, Color32::WHITE).is_some());
}

#[test]
fn textures_are_cached_per_icon_pixel_size_and_color() {
    let ctx = egui::Context::default();
    assert_eq!(cached_count(&ctx), 0);
    let a = texture(&ctx, Icon::Search, 16.0, Color32::WHITE);
    let b = texture(&ctx, Icon::Search, 16.0, Color32::WHITE);
    assert_eq!(a.map(|t| t.id()), b.map(|t| t.id()));
    assert_eq!(cached_count(&ctx), 1);
    assert!(texture(&ctx, Icon::Search, 16.0, Color32::RED).is_some());
    assert_eq!(cached_count(&ctx), 2);
    // A higher pixel density draws a new, sharper raster for the same point size. The density
    // takes effect at the next pass; the pass's texture uploads have no renderer to go to.
    ctx.set_pixels_per_point(1.5);
    let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
    out.textures_delta.clear();
    assert_eq!(ctx.pixels_per_point(), 1.5);
    assert!(texture(&ctx, Icon::Search, 16.0, Color32::WHITE).is_some());
    assert_eq!(cached_count(&ctx), 3);
    assert!(texture(&ctx, Icon::Search, 0.0, Color32::WHITE).is_none());
    assert_eq!(cached_count(&ctx), 3);
}

#[test]
fn icon_helpers_draw_inside_a_frame() {
    let ctx = egui::Context::default();
    let mut clicked = Vec::new();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        // egui may run the closure more than once per frame.
        clicked.clear();
        let r = icon(ui, Icon::Folder, 16.0);
        assert_eq!(r.rect.size(), egui::Vec2::splat(16.0));
        for kind in ButtonKind::ALL {
            clicked.push(icon_button(ui, kind, Icon::Plus, "New").clicked());
        }
        let r = icon_only_button(ui, ButtonKind::Ghost, Icon::Settings, "Settings");
        assert!(r.rect.width() > 0.0);
    });
    // No renderer here: drop the icon and font atlas uploads.
    out.textures_delta.clear();
    assert_eq!(clicked, vec![false; 4]);
    assert!(cached_count(&ctx) >= 3);
}

#[test]
fn the_agent_report_lists_every_icon() {
    let report = report();
    assert_eq!(report["count"], Icon::ALL.len());
    assert_eq!(report["house"], 80);
    assert_eq!(report["editor"], Icon::ALL.len() - 80);
    let icons = report["icons"].as_array().map_or(0, Vec::len);
    assert_eq!(icons, Icon::ALL.len());
    assert_eq!(report["icons"][0]["origin"], "house");
    let names: Vec<_> = methods().iter().map(|(schema, _)| schema.name).collect();
    assert_eq!(names, ["editor.icons"]);
}
