// SPDX-License-Identifier: MPL-2.0
//! The editor's line icons (ADR-16115): [`regia_style::icons`] drawn in the active theme.
//!
//! The icon set, the rasterizer and the texture cache come from `regia_style`. The button helpers
//! here fill in the palette of the theme [`crate::theme::apply`] last gave the context.
//!
//! Agent surface: `editor.icons` (`book/agents/editor-icons.md`).

use egui::{Response, Ui};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, Permission};
use regia_ecs::prelude::*;
pub use regia_style::icon_image::{
    MAX_ICON_PIXELS, cached_count, icon, icon_tinted, image, rasterize, row_icon_size, texture,
};
pub use regia_style::icons::{Icon, IconOrigin};
use serde_json::{Value, json};

use crate::controls::{ButtonKind, ui_palette};
use crate::viewport_agent::Handler;

/// Adds a `kind` button with `icon` before `label`. The icon takes the button's text color,
/// including its hover and disabled colors.
pub fn icon_button(ui: &mut Ui, kind: ButtonKind, icon: Icon, label: &str) -> Response {
    let palette = ui_palette(ui);
    regia_style::controls::icon_button(ui, &palette, kind, icon, label)
}

/// Adds a `kind` button showing only `icon`, with `tooltip` on hover (and as its accessible
/// label).
pub fn icon_only_button(ui: &mut Ui, kind: ButtonKind, icon: Icon, tooltip: &str) -> Response {
    let palette = ui_palette(ui);
    regia_style::controls::icon_only_button(ui, &palette, kind, icon, tooltip)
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
                "path": format!("crates/regia_style/assets/icons/{}", icon.path()),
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
mod tests {
    use super::*;

    #[test]
    fn the_agent_report_lists_every_icon() {
        let report = report();
        assert_eq!(report["count"], Icon::ALL.len());
        assert_eq!(report["house"], 80);
        assert_eq!(report["editor"], Icon::ALL.len() - 80);
        let icons = report["icons"].as_array().map_or(0, Vec::len);
        assert_eq!(icons, Icon::ALL.len());
        assert_eq!(report["icons"][0]["origin"], "house");
        // Every path names a file of the repository, so an agent can open it.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for icon in report["icons"].as_array().into_iter().flatten() {
            let path = icon["path"].as_str().unwrap_or_default();
            assert!(root.join(path).is_file(), "{path} does not exist");
        }
        let names: Vec<_> = methods().iter().map(|(schema, _)| schema.name).collect();
        assert_eq!(names, ["editor.icons"]);
    }
}
