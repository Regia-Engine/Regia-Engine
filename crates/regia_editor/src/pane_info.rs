// SPDX-License-Identifier: MPL-2.0
//! The per-pane information overlay (VPD-08, ADR-14912): the pane camera's position and
//! rotation, the render resolution and the view mode, drawn in the pane's lower-left corner when
//! the pane's `info` show flag is on.
//!
//! The text is a selectable label (drag to select, the platform copy shortcut copies the
//! selection) with a Copy button beside it that puts the whole block on the clipboard. The
//! overlay is view state: toggling it never goes on the undo stack. `editor.viewport_info`
//! returns the same fields and text for agents.

use regia_agent::protocol::RpcError;
use regia_ecs::prelude::{Resource, World, bevy_ecs};
use serde_json::{Value, json};

use crate::views::{ViewCamera, ViewKind, ViewportLayout};

/// What the information overlay of one pane shows.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneInfoText {
    /// The pane's view kind name (`perspective`, `top`, ...).
    pub view: &'static str,
    /// World-space camera position, meters.
    pub position: [f32; 3],
    /// Camera yaw around +Y, degrees: the orbit angle of the eye around the look-at point
    /// (the same angle `editor.set_viewport` navigation reports).
    pub yaw_deg: f32,
    /// Camera pitch, degrees: positive when the eye is above the look-at point (looking down).
    pub pitch_deg: f32,
    /// The pane's internal render resolution in pixels, once the pane has been drawn.
    pub render_size: Option<[u32; 2]>,
    /// The pane's screen percentage (internal render scale).
    pub screen_percentage: u16,
    /// The pane's view mode name (`lit`, `wireframe_only`, a buffer view, ...).
    pub view_mode: &'static str,
}

impl PaneInfoText {
    /// The overlay fields of a pane rendered from `view`.
    #[must_use]
    pub fn new(
        kind: ViewKind,
        view: &ViewCamera,
        render_size: Option<[u32; 2]>,
        screen_percentage: u16,
        view_mode: &'static str,
    ) -> Self {
        let (yaw_deg, pitch_deg) = orbit_angles_deg(view);
        Self {
            view: kind.name(),
            position: view.eye.to_array(),
            yaw_deg,
            pitch_deg,
            render_size,
            screen_percentage,
            view_mode,
        }
    }

    /// The overlay's lines, translated, in display order.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let [x, y, z] = self.position;
        let resolution = match self.render_size {
            Some([w, h]) => format!("{w} x {h} ({}%)", self.screen_percentage),
            None => format!("- ({}%)", self.screen_percentage),
        };
        vec![
            tr!(
                "ed-pane-info-position",
                "Position { $x }, { $y }, { $z } m",
                x = format!("{x:.2}"),
                y = format!("{y:.2}"),
                z = format!("{z:.2}")
            ),
            tr!(
                "ed-pane-info-rotation",
                "Yaw { $yaw }°  Pitch { $pitch }°",
                yaw = format!("{:.1}", self.yaw_deg),
                pitch = format!("{:.1}", self.pitch_deg)
            ),
            tr!(
                "ed-pane-info-resolution",
                "Resolution { $size }",
                size = resolution
            ),
            tr!(
                "ed-pane-info-view-mode",
                "View { $view } · { $mode }",
                view = self.view,
                mode = self.view_mode
            ),
        ]
    }

    /// The overlay text as one block (what Copy puts on the clipboard).
    #[must_use]
    pub fn text(&self) -> String {
        self.lines().join("\n")
    }

    /// The fields as JSON (the `editor.viewport_info` result body).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "view": self.view,
            "position": self.position,
            "yaw_deg": self.yaw_deg,
            "pitch_deg": self.pitch_deg,
            "render_size": self.render_size,
            "screen_percentage": self.screen_percentage,
            "view_mode": self.view_mode,
            "text": self.text(),
        })
    }
}

/// The eye's orbit yaw and pitch around the look-at point, degrees. Inverts
/// `EditorCamera::eye` (offset = (cos p · sin y, sin p, cos p · cos y)), so a perspective pane
/// reports its camera's own yaw and pitch.
fn orbit_angles_deg(view: &ViewCamera) -> (f32, f32) {
    let offset = (view.eye - view.target).normalize_or_zero();
    if offset == glam::Vec3::ZERO {
        return (0.0, 0.0);
    }
    let yaw = offset.x.atan2(offset.z).to_degrees();
    let pitch = offset.y.clamp(-1.0, 1.0).asin().to_degrees();
    (yaw, pitch)
}

/// The last render resolution each pane was drawn at (the live viewport fills it each frame),
/// so `editor.viewport_info` can report it without a frame of its own.
#[derive(Resource, Debug, Default, Clone)]
pub struct PaneRenderSizes {
    /// Pane index → internal render size, pixels.
    pub panes: [Option<[u32; 2]>; 4],
}

/// The overlay fields of pane `index` from the layout and the last drawn render size.
#[must_use]
pub fn pane_info_text(world: &World, layout: &ViewportLayout, index: usize) -> PaneInfoText {
    let index = index.min(3);
    let (kind, camera) = layout.pane_camera(world, index);
    let display = layout.display(index);
    let render_size = world
        .get_resource::<PaneRenderSizes>()
        .and_then(|sizes| sizes.panes[index]);
    PaneInfoText::new(
        kind,
        &ViewCamera::of(kind, &camera),
        render_size,
        display.screen_percentage(),
        display.view_mode.name(),
    )
}

/// Draws the information overlay in the lower-left corner of `pane_rect`: a selectable,
/// monospace text block and a Copy button that copies it.
pub fn paint(ui: &mut egui::Ui, world: &World, pane_rect: egui::Rect, index: usize, info: &PaneInfoText) {
    let _span = tracing::trace_span!("pane_info_overlay").entered();
    let tokens = crate::theme::tokens(world);
    let (text_color, shade) = (tokens.text, tokens.shade);
    let text = info.text();
    let font = egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS);
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), font.clone(), text_color);
    let copy_label = tr!("ed-pane-info-copy", "Copy");
    let button_width = ui
        .painter()
        .layout_no_wrap(
            copy_label.clone(),
            egui::TextStyle::Button.resolve(ui.style()),
            text_color,
        )
        .size()
        .x
        + ui.spacing().button_padding.x * 2.0;
    let inner = egui::vec2(
        galley.size().x + ui.spacing().item_spacing.x + button_width,
        galley.size().y.max(ui.spacing().interact_size.y),
    );
    let size = inner + egui::vec2(8.0, 6.0);
    let min = egui::pos2(pane_rect.left() + 4.0, pane_rect.bottom() - 4.0 - size.y);
    let chip = egui::Rect::from_min_size(min, size).intersect(pane_rect);
    if !chip.is_positive() {
        return;
    }
    ui.painter().rect_filled(chip, 3.0, shade.gamma_multiply(0.85));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(chip.shrink2(egui::vec2(4.0, 3.0)))
            .id_salt(("pane_info", index))
            .layout(egui::Layout::left_to_right(egui::Align::Min)),
    );
    child.add(
        egui::Label::new(egui::RichText::new(text.clone()).font(font).color(text_color)).selectable(true),
    );
    let copy = child
        .add(crate::controls::floor_button(&child, copy_label))
        .on_hover_text(tr!(
            "ed-pane-info-copy-hint",
            "Copy the pane information to the clipboard"
        ));
    if copy.clicked() {
        child.ctx().copy_text(text);
    }
}

/// `editor.viewport_info { pane? }`: the information overlay's fields and text for a pane
/// (default the active pane), and whether its `info` show flag is on. Read only.
///
/// # Errors
///
/// Invalid params when `pane` is not an integer in 0..=3.
pub fn viewport_info(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let pane = match params.get("pane") {
        None | Some(Value::Null) => layout.active_pane(),
        Some(value) => value
            .as_u64()
            .filter(|pane| *pane <= 3)
            .map(|pane| pane as usize)
            .ok_or_else(|| RpcError::invalid_params("`pane` must be an integer in 0..=3"))?,
    };
    let info = pane_info_text(world, &layout, pane);
    let mut out = info.to_json();
    if let Value::Object(fields) = &mut out {
        fields.insert("pane".into(), json!(pane));
        fields.insert("shown".into(), json!(layout.display(pane).show.info));
    }
    Ok(out)
}

/// The module's agent methods (registered by `agent_ext`).
#[must_use]
pub fn methods() -> Vec<(regia_agent::schema::MethodSchema, crate::viewport_agent::Handler)> {
    use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
    vec![(
        MethodSchema {
            name: "editor.viewport_info",
            tool: "viewport_info",
            description: "The per-pane information overlay's fields (VPD-08, ADR-14912): camera position \
                (meters), yaw and pitch (degrees), the internal render resolution (null until the pane has \
                been drawn), screen percentage, view mode, and the overlay text. `shown` is the pane's `info` \
                show flag (editor.set_viewport { info }). Read only.",
            params: &[ParamSchema {
                name: "pane",
                kind: "integer",
                required: false,
                description: "The pane (0-3); default the active pane.",
            }],
            result: "{ pane, shown, view, position, yaw_deg, pitch_deg, render_size, screen_percentage, view_mode, text }",
            mutating: false,
            permission: Permission::Read,
        },
        viewport_info as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::EditorCamera;

    /// VPD-08: the overlay reports the pane camera's position and rotation, the render
    /// resolution and the view mode, and the copyable text carries every field.
    #[test]
    fn vpd_08_pane_info_reports_camera_resolution_and_view_mode() {
        let camera = EditorCamera {
            target: glam::Vec3::new(1.0, 2.0, 3.0),
            distance: 10.0,
            yaw: 30f32.to_radians(),
            pitch: 20f32.to_radians(),
            ..EditorCamera::default()
        };
        let view = ViewCamera::of(ViewKind::Perspective, &camera);
        let info = PaneInfoText::new(ViewKind::Perspective, &view, Some([1280, 720]), 75, "lit");
        assert!((info.yaw_deg - 30.0).abs() < 1e-3, "{}", info.yaw_deg);
        assert!((info.pitch_deg - 20.0).abs() < 1e-3, "{}", info.pitch_deg);
        let eye = camera.eye();
        assert_eq!(info.position, eye.to_array());
        let text = info.text();
        assert!(text.contains(&format!("{:.2}", eye.x)), "{text}");
        assert!(text.contains("30.0") && text.contains("20.0"), "{text}");
        assert!(text.contains("1280 x 720 (75%)"), "{text}");
        assert!(text.contains("perspective") && text.contains("lit"), "{text}");
        let json = info.to_json();
        assert_eq!(json["render_size"], json!([1280, 720]));
        assert_eq!(json["text"], text);
        let unknown = PaneInfoText::new(ViewKind::Top, &view, None, 100, "unlit");
        assert!(unknown.text().contains("- (100%)"));
    }

    /// VPD-08: `info` is a per-pane show flag, off by default, and `editor.viewport_info`
    /// reads the addressed pane.
    #[test]
    fn vpd_08_info_is_a_pane_show_flag_and_agent_readable() {
        let (_, handler) = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.viewport_info")
            .expect("editor.viewport_info registered");
        let mut world = World::new();
        let mut layout = ViewportLayout::default();
        assert!(!layout.display(0).show.info);
        assert!(crate::views::ShowFlags::NAMES.contains(&"info"));
        layout.display_mut(1).show.info = true;
        world.insert_resource(layout);
        world.insert_resource(PaneRenderSizes {
            panes: [None, Some([640, 360]), None, None],
        });
        let out = handler(&mut world, &json!({ "pane": 1 })).expect("pane 1");
        assert_eq!(out["pane"], 1);
        assert_eq!(out["shown"], true);
        assert_eq!(out["render_size"], json!([640, 360]));
        let out = handler(&mut world, &json!({ "pane": 0 })).expect("pane 0");
        assert_eq!(out["shown"], false);
        assert!(out["render_size"].is_null());
        assert!(handler(&mut world, &json!({ "pane": 4 })).is_err());
    }
}
