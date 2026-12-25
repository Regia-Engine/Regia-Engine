// SPDX-License-Identifier: MPL-2.0
//! The editor's line icons (ADR-16115): the owner's house set (`assets/icons/house`, 80 icons) and
//! the editor additions drawn in the same style (`assets/icons/editor`). Every icon is an SVG on a
//! 24-unit grid with a 1.5-unit round-capped `currentColor` stroke and no fill of its own.
//!
//! [`icon`] and the button helpers rasterize an icon with resvg at the size it is drawn in
//! physical pixels, with `currentColor` replaced by the tint, and keep the texture in the egui
//! context keyed by (icon, pixel size, color), so an icon is rasterized once per size and tint and
//! stays sharp at every UI scale. Button icons are rasterized white and tinted by egui with the
//! button's text color, so they follow its hover and disabled colors.
//!
//! Agent surface: `editor.icons` (`book/agents/editor-icons.md`).

use std::collections::HashMap;
use std::sync::Arc;

use egui::{Color32, Response, RichText, Ui};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::controls::{ButtonKind, button_colors, styled_button};
use crate::viewport_agent::Handler;

/// Where an icon's drawing comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconOrigin {
    /// The owner's house icon set, copied unmodified (`assets/icons/house`).
    House,
    /// Drawn for the editor in the house style (`assets/icons/editor`).
    Editor,
}

impl IconOrigin {
    /// `house` or `editor`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::House => "house",
            Self::Editor => "editor",
        }
    }
}

macro_rules! icons {
    ($($variant:ident: $origin:ident, $name:literal, $path:literal;)*) => {
        /// An editor line icon. [`Icon::name`] is its file name without `.svg`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Icon {
            $(
                #[doc = concat!("`", $name, "` (`assets/icons/", $path, "`).")]
                $variant,
            )*
        }

        impl Icon {
            /// Every icon: the house set first, then the editor additions, each by name.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// The icon's name: its SVG file name without the extension.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Where the drawing comes from.
            #[must_use]
            pub const fn origin(self) -> IconOrigin {
                match self {
                    $(Self::$variant => IconOrigin::$origin,)*
                }
            }

            /// The SVG file's path under `crates/regia_editor/assets/icons`.
            #[must_use]
            pub const fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => $path,)*
                }
            }

            /// The SVG source, compiled into the editor.
            #[must_use]
            pub const fn svg(self) -> &'static str {
                match self {
                    $(Self::$variant => include_str!(concat!("../assets/icons/", $path)),)*
                }
            }
        }
    };
}

icons! {
    ArrowDown: House, "arrow-down", "house/arrow-down.svg";
    ArrowLeft: House, "arrow-left", "house/arrow-left.svg";
    ArrowRight: House, "arrow-right", "house/arrow-right.svg";
    ArrowUp: House, "arrow-up", "house/arrow-up.svg";
    Attach: House, "attach", "house/attach.svg";
    Battery: House, "battery", "house/battery.svg";
    Bell: House, "bell", "house/bell.svg";
    Calendar: House, "calendar", "house/calendar.svg";
    Camera: House, "camera", "house/camera.svg";
    Chat: House, "chat", "house/chat.svg";
    Check: House, "check", "house/check.svg";
    ChevronDown: House, "chevron-down", "house/chevron-down.svg";
    ChevronLeft: House, "chevron-left", "house/chevron-left.svg";
    ChevronRight: House, "chevron-right", "house/chevron-right.svg";
    ChevronUp: House, "chevron-up", "house/chevron-up.svg";
    Clock: House, "clock", "house/clock.svg";
    Close: House, "close", "house/close.svg";
    Code: House, "code", "house/code.svg";
    Copy: House, "copy", "house/copy.svg";
    Download: House, "download", "house/download.svg";
    Drag: House, "drag", "house/drag.svg";
    Edit: House, "edit", "house/edit.svg";
    Error: House, "error", "house/error.svg";
    Expand: House, "expand", "house/expand.svg";
    External: House, "external", "house/external.svg";
    Eye: House, "eye", "house/eye.svg";
    EyeOff: House, "eye-off", "house/eye-off.svg";
    File: House, "file", "house/file.svg";
    Filter: House, "filter", "house/filter.svg";
    Folder: House, "folder", "house/folder.svg";
    Grid: House, "grid", "house/grid.svg";
    Home: House, "home", "house/home.svg";
    Image: House, "image", "house/image.svg";
    Info: House, "info", "house/info.svg";
    Key: House, "key", "house/key.svg";
    Link: House, "link", "house/link.svg";
    List: House, "list", "house/list.svg";
    Lock: House, "lock", "house/lock.svg";
    Logout: House, "logout", "house/logout.svg";
    Mail: House, "mail", "house/mail.svg";
    MapPin: House, "map-pin", "house/map-pin.svg";
    Menu: House, "menu", "house/menu.svg";
    Mic: House, "mic", "house/mic.svg";
    Minus: House, "minus", "house/minus.svg";
    Moon: House, "moon", "house/moon.svg";
    More: House, "more", "house/more.svg";
    MoreVertical: House, "more-vertical", "house/more-vertical.svg";
    Mute: House, "mute", "house/mute.svg";
    Next: House, "next", "house/next.svg";
    Ok: House, "ok", "house/ok.svg";
    Pause: House, "pause", "house/pause.svg";
    Phone: House, "phone", "house/phone.svg";
    Pin: House, "pin", "house/pin.svg";
    Play: House, "play", "house/play.svg";
    Plus: House, "plus", "house/plus.svg";
    Power: House, "power", "house/power.svg";
    Previous: House, "previous", "house/previous.svg";
    Redo: House, "redo", "house/redo.svg";
    Refresh: House, "refresh", "house/refresh.svg";
    Search: House, "search", "house/search.svg";
    Send: House, "send", "house/send.svg";
    Server: House, "server", "house/server.svg";
    Settings: House, "settings", "house/settings.svg";
    Share: House, "share", "house/share.svg";
    Shield: House, "shield", "house/shield.svg";
    Sidebar: House, "sidebar", "house/sidebar.svg";
    Sort: House, "sort", "house/sort.svg";
    Stop: House, "stop", "house/stop.svg";
    Sun: House, "sun", "house/sun.svg";
    Sync: House, "sync", "house/sync.svg";
    Terminal: House, "terminal", "house/terminal.svg";
    Trash: House, "trash", "house/trash.svg";
    Undo: House, "undo", "house/undo.svg";
    Unlock: House, "unlock", "house/unlock.svg";
    Upload: House, "upload", "house/upload.svg";
    User: House, "user", "house/user.svg";
    Users: House, "users", "house/users.svg";
    Volume: House, "volume", "house/volume.svg";
    Warn: House, "warn", "house/warn.svg";
    Wifi: House, "wifi", "house/wifi.svg";
    Audio: Editor, "audio", "editor/audio.svg";
    Collider: Editor, "collider", "editor/collider.svg";
    Global: Editor, "global", "editor/global.svg";
    Import: Editor, "import", "editor/import.svg";
    Light: Editor, "light", "editor/light.svg";
    Local: Editor, "local", "editor/local.svg";
    Mesh: Editor, "mesh", "editor/mesh.svg";
    Move: Editor, "move", "editor/move.svg";
    Particle: Editor, "particle", "editor/particle.svg";
    PhysicsBody: Editor, "physics-body", "editor/physics-body.svg";
    Prefab: Editor, "prefab", "editor/prefab.svg";
    Project: Editor, "project", "editor/project.svg";
    Rotate: Editor, "rotate", "editor/rotate.svg";
    Scale: Editor, "scale", "editor/scale.svg";
    Scan: Editor, "scan", "editor/scan.svg";
    Scene: Editor, "scene", "editor/scene.svg";
    Script: Editor, "script", "editor/script.svg";
    Select: Editor, "select", "editor/select.svg";
    Snap: Editor, "snap", "editor/snap.svg";
    Star: Editor, "star", "editor/star.svg";
    StarFilled: Editor, "star-filled", "editor/star-filled.svg";
    Step: Editor, "step", "editor/step.svg";
    WarningBadge: Editor, "warning-badge", "editor/warning-badge.svg";
}

impl Icon {
    /// The icon named `name` (its file name without `.svg`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|icon| icon.name() == name)
    }
}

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
    egui::Id::new("regia_editor::icons::cache")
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

/// Adds a `kind` button with `icon` before `label`. The icon takes the button's text color,
/// including its hover and disabled colors.
pub fn icon_button(ui: &mut Ui, kind: ButtonKind, icon: Icon, label: &str) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = row_icon_size(ui);
    let text = label_text(kind, label, &tokens);
    match image(ui.ctx(), icon, size, Color32::WHITE) {
        Some(image) => ui.add(styled_button(kind, (image, text), &tokens)),
        None => ui.add(styled_button(kind, text, &tokens)),
    }
}

/// Adds a `kind` button showing only `icon`, with `tooltip` on hover (and as its accessible
/// label).
pub fn icon_only_button(ui: &mut Ui, kind: ButtonKind, icon: Icon, tooltip: &str) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = row_icon_size(ui);
    let response = match image(ui.ctx(), icon, size, Color32::WHITE) {
        Some(image) => ui.add(styled_button(kind, image, &tokens)),
        None => ui.add(styled_button(kind, tooltip, &tokens)),
    };
    let label = tooltip.to_owned();
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &label));
    response.on_hover_text(tooltip)
}

/// The label of a `kind` button: colored for the kinds with their own text color, plain for the
/// others so egui's hover text color still applies.
fn label_text(kind: ButtonKind, label: &str, tokens: &crate::theme::ThemeTokens) -> RichText {
    match kind {
        ButtonKind::Primary | ButtonKind::Danger => {
            RichText::new(label).color(button_colors(kind, tokens).text)
        }
        ButtonKind::Secondary | ButtonKind::Ghost => RichText::new(label),
    }
}

/// The `editor.icons` report: every icon with its origin and file path.
#[must_use]
pub fn report() -> Value {
    let icons: Vec<Value> = Icon::ALL
        .iter()
        .map(|icon| {
            json!({
                "name": icon.name(),
                "origin": icon.origin().name(),
                "path": format!("crates/regia_editor/assets/icons/{}", icon.path()),
            })
        })
        .collect();
    let house = Icon::ALL
        .iter()
        .filter(|i| i.origin() == IconOrigin::House)
        .count();
    json!({
        "count": icons.len(),
        "house": house,
        "editor": icons.len() - house,
        "grid": 24,
        "stroke_width": 1.5,
        "icons": icons,
    })
}

fn icons_method(_world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(report())
}

/// The icon agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.icons",
            tool: "icons",
            description: "The editor's line icons (the house set and the editor additions in the same style): each icon's name, origin and SVG path, for agents that check which icons a screen can use. Read-only.",
            params: &[],
            result: "{ count, house, editor, grid, stroke_width, icons: [{ name, origin, path }] }",
            mutating: false,
            permission: Permission::Read,
        },
        icons_method as Handler,
    )]
}

#[cfg(test)]
mod tests;
