// SPDX-License-Identifier: MPL-2.0
//! Line icons as egui textures (`egui` feature).
//!
//! An icon is rasterized with resvg at the size it is drawn in physical pixels, with
//! `currentColor` replaced by the tint, and its texture is kept in the egui context keyed by (icon,
//! pixel size, color). An icon is therefore rasterized once per size and tint and stays sharp at
//! every UI scale. The button helpers of [`crate::controls`] rasterize white and let egui tint with
//! the button's text color, so icons follow its hover and disabled colors.

use std::collections::HashMap;
use std::sync::Arc;

use egui::{Color32, Response, Ui};

use crate::icons::Icon;

/// The largest icon edge [`rasterize`] draws, in physical pixels.
pub const MAX_ICON_PIXELS: u32 = 512;

/// `icon` drawn `px` by `px` physical pixels with its strokes in `color` (premultiplied alpha), or
/// `None` when `px` is 0 or above [`MAX_ICON_PIXELS`] or the SVG does not parse.
#[must_use]
pub fn rasterize(icon: Icon, px: u32, color: Color32) -> Option<egui::ColorImage> {
    if px == 0 || px > MAX_ICON_PIXELS {
        return None;
    }
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let svg = icon
        .svg()
        .replace("currentColor", &format!("#{r:02x}{g:02x}{b:02x}"));
    let tree = resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).ok()?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(px, px)?;
    let size = tree.size();
    let transform =
        resvg::tiny_skia::Transform::from_scale(px as f32 / size.width(), px as f32 / size.height());
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut data = pixmap.take();
    if a < u8::MAX {
        // The SVG color carries no alpha: scale the premultiplied pixels by it instead.
        for byte in &mut data {
            *byte = ((u16::from(*byte) * u16::from(a) + 127) / 255) as u8;
        }
    }
    Some(egui::ColorImage::from_rgba_premultiplied(
        [px as usize, px as usize],
        &data,
    ))
}

/// The cache key of one rasterized icon: icon, edge in physical pixels, tint.
type IconKey = (Icon, u32, [u8; 4]);

/// Textures kept past this many are dropped all at once before the next one is added, so theme or
/// zoom changes cannot grow the cache without bound.
const MAX_CACHED_ICONS: usize = 1024;

#[derive(Clone, Default)]
struct IconCache(Arc<egui::mutex::Mutex<HashMap<IconKey, egui::TextureHandle>>>);

fn cache_key() -> egui::Id {
    egui::Id::new("regia_style::icons::cache")
}

fn cache(ctx: &egui::Context) -> IconCache {
    let found: Option<IconCache> = ctx.data(|d| d.get_temp(cache_key()));
    match found {
        Some(cache) => cache,
        None => {
            let cache = IconCache::default();
            ctx.data_mut(|d| d.insert_temp(cache_key(), cache.clone()));
            cache
        }
    }
}

/// The texture of `icon` at `size` points in `color` for `ctx`'s current pixel density,
/// rasterizing it on first use. `None` when it cannot be drawn at that size.
pub fn texture(ctx: &egui::Context, icon: Icon, size: f32, color: Color32) -> Option<egui::TextureHandle> {
    let px = (size * ctx.pixels_per_point()).round();
    if !px.is_finite() || px < 1.0 {
        return None;
    }
    let px = (px as u32).min(MAX_ICON_PIXELS);
    let key = (icon, px, color.to_array());
    let cache = cache(ctx);
    if let Some(texture) = cache.0.lock().get(&key) {
        return Some(texture.clone());
    }
    let image = rasterize(icon, px, color)?;
    let texture = ctx.load_texture(
        format!("regia_icon_{}_{px}", icon.name()),
        image,
        egui::TextureOptions::LINEAR,
    );
    let mut map = cache.0.lock();
    if map.len() >= MAX_CACHED_ICONS {
        map.clear();
    }
    map.insert(key, texture.clone());
    Some(texture)
}

/// How many rasterized icons `ctx` holds.
#[must_use]
pub fn cached_count(ctx: &egui::Context) -> usize {
    cache(ctx).0.lock().len()
}

/// An egui image of `icon` at `size` points in `color`, or `None` when it cannot be drawn.
#[must_use]
pub fn image(ctx: &egui::Context, icon: Icon, size: f32, color: Color32) -> Option<egui::Image<'static>> {
    let texture = texture(ctx, icon, size, color)?;
    Some(egui::Image::new((texture.id(), egui::Vec2::splat(size))))
}

/// Adds `icon` at `size` points in the current text color.
pub fn icon(ui: &mut Ui, icon: Icon, size: f32) -> Response {
    let color = ui.visuals().text_color();
    icon_tinted(ui, icon, size, color)
}

/// Adds `icon` at `size` points in `color`. Keeps its square of space empty when the icon cannot
/// be drawn.
pub fn icon_tinted(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    match image(ui.ctx(), icon, size, color) {
        Some(image) => ui.add(image),
        None => ui.allocate_response(egui::Vec2::splat(size), egui::Sense::hover()),
    }
}

/// The icon edge for a button or label row: the height of the body text.
#[must_use]
pub fn row_icon_size(ui: &Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Button)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
