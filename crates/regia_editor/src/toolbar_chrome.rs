// SPDX-License-Identifier: MPL-2.0
//! The main toolbar's chrome (ADR-16180): ghost tool buttons with a line icon and a Geist label
//! at one height, outlined clusters that group them, the transform cluster (tool, space, snap),
//! and the layout plan that centers the play cluster and moves the secondary controls into an
//! overflow menu, their tail first, when the toolbar is too narrow for one row.
//!
//! Registry labels keep their leading symbol (`▶ Play`) because the action registry, the agent
//! protocol and the screen-reader name use them; the toolbar shows the line icon in its place and
//! keeps the full label as the accessible name.

use egui::{Color32, Response, RichText, Ui};
use regia_ecs::prelude::World;

use crate::controls::{ButtonKind, styled_button};
use crate::icons::Icon;

/// `label` without its leading symbol: the characters before the first letter or digit and the
/// space after them (`"▶ Play"` → `"Play"`, `"⏭ Step"` → `"Step"`). A label with no letter or
/// digit comes back whole.
#[must_use]
pub fn strip_glyph(label: &str) -> &str {
    match label.char_indices().find(|(_, c)| c.is_alphanumeric()) {
        Some((at, _)) => &label[at..],
        None => label,
    }
}

/// The height of every control in the main toolbar: the theme's compact target, at least the
/// egui interact height.
#[must_use]
pub fn control_height(ui: &Ui) -> f32 {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    tokens.metrics.target_compact.max(ui.spacing().interact_size.y)
}

/// The height of one toolbar row: a [`cluster`] of [`control_height`] buttons with its margin
/// and outline.
#[must_use]
pub fn row_height(ui: &Ui) -> f32 {
    control_height(ui) + 2.0 * (f32::from(CLUSTER_MARGIN) + 1.0)
}

/// The margin inside a [`cluster`]'s outline, in points.
const CLUSTER_MARGIN: i8 = 2;

/// How a [`tool_button`] shows its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    /// The icon, then the label.
    IconAndLabel,
    /// The icon alone; the label is the tooltip.
    IconOnly,
}

/// Adds a ghost toolbar button: `icon` and, for [`Show::IconAndLabel`], `label` (its leading
/// symbol dropped), at [`control_height`], drawn selected when `selected` is `Some(true)`. `name`
/// is the accessible name: the registry label, so screen readers and the agent tree find the
/// button as before. `selected` is `None` for a plain action and `Some(_)` for a toggle, which
/// screen readers then announce as on or off. An icon-only button needs a tooltip from the
/// caller.
pub fn tool_button(
    ui: &mut Ui,
    enabled: bool,
    icon: Icon,
    label: &str,
    show: Show,
    selected: Option<bool>,
    name: &str,
) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = crate::icons::row_icon_size(ui);
    let height = control_height(ui);
    let visible = strip_glyph(label);
    let image = crate::icons::image(ui.ctx(), icon, size, Color32::WHITE);
    let button = match (image, show) {
        (Some(image), Show::IconAndLabel) => {
            styled_button(ButtonKind::Ghost, (image, RichText::new(visible)), &tokens)
        }
        (Some(image), Show::IconOnly) => styled_button(ButtonKind::Ghost, image, &tokens),
        (None, _) => styled_button(ButtonKind::Ghost, RichText::new(visible), &tokens),
    };
    let is_selected = selected.unwrap_or(false);
    // An icon-only button is square, so a row of them lines up as one strip.
    let min_width = if show == Show::IconOnly { height } else { 0.0 };
    let response = ui.add_enabled(
        enabled,
        button
            .selected(is_selected)
            .min_size(egui::vec2(min_width, height)),
    );
    // Borrowed, not copied: the info is only built when a screen reader or test asks for it.
    response.widget_info(|| match selected {
        Some(on) => egui::WidgetInfo::selected(egui::WidgetType::Button, enabled, on, name),
        None => egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, name),
    });
    response
}

/// Draws `add` inside an outlined cluster: the theme's line color, the control radius, a narrow
/// margin and tight spacing, so the buttons of one task read as one group.
pub fn cluster<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> egui::InnerResponse<R> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, tokens.line))
        .corner_radius(egui::CornerRadius::same(
            tokens.metrics.control_radius.saturating_add(2),
        ))
        .inner_margin(egui::Margin::same(CLUSTER_MARGIN))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = tokens.metrics.spacing_xs;
            ui.horizontal(add).inner
        })
}

/// The overflow menu's button: the More icon at [`control_height`], named and tooltipped
/// `name`, opening `content` in a popup.
pub fn overflow_menu<R>(ui: &mut Ui, name: &str, content: impl FnOnce(&mut Ui) -> R) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = crate::icons::row_icon_size(ui);
    let height = control_height(ui);
    let button = match crate::icons::image(ui.ctx(), Icon::More, size, Color32::WHITE) {
        Some(image) => styled_button(ButtonKind::Ghost, image, &tokens),
        None => styled_button(ButtonKind::Ghost, RichText::new(name), &tokens),
    };
    let (response, _) =
        egui::containers::menu::MenuButton::from_button(button.min_size(egui::vec2(height, height)))
            .ui(ui, content);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, name));
    response.on_hover_text(name)
}

/// Sets the menu bar's spacing: menu titles at [`control_height`], the theme's small padding
/// around each title and a narrow gap between them, so the titles read as one even row.
pub fn menu_bar_spacing(ui: &mut Ui) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let height = control_height(ui);
    let spacing = ui.spacing_mut();
    spacing.interact_size.y = height;
    spacing.button_padding.x = tokens.metrics.spacing_sm.max(spacing.button_padding.x);
    spacing.item_spacing.x = tokens.metrics.spacing_xs;
}

/// The brand mark before the product name in the menu bar: the project icon in the signal
/// color.
pub fn brand_mark(ui: &mut Ui) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = crate::icons::row_icon_size(ui);
    crate::icons::icon_tinted(ui, Icon::Project, size, tokens.signal)
}

/// A panel's title at the start of its header row: `icon` in the muted color, then `title` in the
/// strong color, so every panel header reads the same way.
pub fn panel_title(ui: &mut Ui, icon: Icon, title: &str) -> Response {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let size = crate::icons::row_icon_size(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = tokens.metrics.spacing_xs;
        crate::icons::icon_tinted(ui, icon, size, tokens.muted);
        ui.strong(title)
    })
    .inner
}

/// The widths of the toolbar's parts, measured on the last pass and kept in the context's
/// temporary data, so the next pass can center the play cluster and pick the overflow.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Widths {
    /// The transform cluster at the row's start.
    pub tools: f32,
    /// The play cluster.
    pub play: f32,
    /// The play state text and the compile cluster after the play cluster.
    pub status: f32,
    /// The head of the secondary controls drawn in the row (0 until they were drawn there once).
    pub secondary: f32,
    /// The tail of the secondary controls drawn in the row (0 until they were drawn there once).
    pub tail: f32,
    /// The overflow menu's button.
    pub more: f32,
    /// The workspace switcher at the row's end.
    pub switcher: f32,
}

/// Where the toolbar's parts go on one pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// The tail of the secondary controls goes into the overflow menu.
    pub overflow_tail: bool,
    /// All the secondary controls go into the overflow menu (the tail's too).
    pub overflow: bool,
    /// The space before the play cluster that centers it in the row (0: not centered, the row
    /// would not fit).
    pub center_pad: f32,
}

/// The plan for a row `row` points wide with the part `widths` from the last pass and `gap`
/// points between parts. The tail of the secondary controls overflows when the whole row would
/// not fit, and the head follows it when the row would still not fit with the overflow button in
/// the tail's place; the play cluster centers when it fits between the transform cluster and the
/// parts after it.
#[must_use]
pub fn plan(row: f32, widths: Widths, gap: f32) -> Plan {
    let fixed = widths.tools + widths.play + widths.status + widths.switcher;
    let inline = fixed + widths.secondary + widths.tail + 5.0 * gap;
    let overflow_tail = widths.tail > 0.0 && inline > row;
    let with_head = fixed + widths.secondary + widths.more + 5.0 * gap;
    let overflow = overflow_tail && widths.secondary > 0.0 && with_head > row;
    let secondary = if overflow {
        widths.more
    } else if overflow_tail {
        widths.secondary + widths.more + gap
    } else {
        widths.secondary + widths.tail + gap
    };
    let after = widths.status + secondary + widths.switcher + 3.0 * gap;
    let start = (row - widths.play) / 2.0;
    let pad = start - widths.tools - gap;
    let fits = start + widths.play + after <= row;
    Plan {
        overflow_tail,
        overflow,
        center_pad: if pad > 0.0 && fits { pad } else { 0.0 },
    }
}

fn widths_id() -> egui::Id {
    egui::Id::new("toolbar-chrome-widths")
}

/// The widths the last pass measured.
#[must_use]
pub fn load_widths(ctx: &egui::Context) -> Widths {
    ctx.data(|d| d.get_temp(widths_id())).unwrap_or_default()
}

/// Keeps `widths` for the next pass.
pub fn store_widths(ctx: &egui::Context, widths: Widths) {
    ctx.data_mut(|d| d.insert_temp(widths_id(), widths));
}

/// The transform tools of the cluster, with their icons.
const TOOLS: [(crate::viewport::GizmoMode, Icon); 4] = [
    (crate::viewport::GizmoMode::Select, Icon::Select),
    (crate::viewport::GizmoMode::Translate, Icon::Move),
    (crate::viewport::GizmoMode::Rotate, Icon::Rotate),
    (crate::viewport::GizmoMode::Scale, Icon::Scale),
];

/// The transform cluster: Select, Move, Rotate and Scale (the same choice as the viewport's
/// Tools menu and `editor.set_tool`), the World or Local space toggle and the Snap toggle (the
/// viewport's Snap). Writes [`crate::viewport::GizmoState`].
pub fn transform_cluster(ui: &mut Ui, world: &mut World) -> Response {
    let gizmo = world
        .get_resource_or_insert_with(crate::viewport::GizmoState::default)
        .clone();
    let mut mode = gizmo.mode;
    let mut space = gizmo.space;
    let mut snap = gizmo.snap;
    let mut picked = None;
    let response = cluster(ui, |ui| {
        for (tool, icon) in TOOLS {
            let label = crate::viewport::tool_label(tool);
            let name = tr!(
                "ed-toolbar-chrome-tool-name",
                "{ $tool } tool",
                tool = label.as_str()
            );
            if tool_button(
                ui,
                true,
                icon,
                &label,
                Show::IconOnly,
                Some(gizmo.mode == tool),
                &name,
            )
            .on_hover_text(&label)
            .clicked()
            {
                picked = Some(tool);
            }
        }
        ui.separator();
        // World answers the globe; any other space (Local, Parent, View) the tripod. A click
        // switches between World and Local.
        let world_space = gizmo.space == crate::viewport::GizmoSpace::World;
        let (icon, space_label) = if world_space {
            (Icon::Global, tr!("ed-toolbar-chrome-space-world", "World space"))
        } else {
            (Icon::Local, tr!("ed-toolbar-chrome-space-local", "Local space"))
        };
        let name = tr!(
            "ed-toolbar-chrome-space-name",
            "Transform space: { $space }",
            space = space_label.as_str()
        );
        if tool_button(ui, true, icon, &space_label, Show::IconOnly, None, &name)
            .on_hover_text(tr!(
                "ed-toolbar-chrome-space-hint",
                "Switch the gizmo between world and local axes"
            ))
            .clicked()
        {
            space = if world_space {
                crate::viewport::GizmoSpace::Local
            } else {
                crate::viewport::GizmoSpace::World
            };
        }
        let snap_label = tr!("ed-toolbar-chrome-snapping", "Snapping");
        if tool_button(
            ui,
            true,
            Icon::Snap,
            &snap_label,
            Show::IconOnly,
            Some(gizmo.snap),
            &snap_label,
        )
        .on_hover_text(tr!(
            "ed-toolbar-chrome-snapping-hint",
            "Snap gizmo drags to the grid, angle and scale steps; hold Ctrl to invert"
        ))
        .clicked()
        {
            snap = !gizmo.snap;
        }
    })
    .response;
    if let Some(tool) = picked {
        mode = tool;
    }
    if (mode, space, snap) != (gizmo.mode, gizmo.space, gizmo.snap)
        && let Some(mut state) = world.get_resource_mut::<crate::viewport::GizmoState>()
    {
        state.mode = mode;
        state.space = space;
        state.snap = snap;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_glyph_drops_the_leading_symbol_only() {
        assert_eq!(strip_glyph("▶ Play"), "Play");
        assert_eq!(strip_glyph("⏸ Pause"), "Pause");
        assert_eq!(strip_glyph("⏭ Step"), "Step");
        assert_eq!(strip_glyph("⚙ Compile"), "Compile");
        assert_eq!(strip_glyph("Play"), "Play");
        assert_eq!(strip_glyph("▶ Über ▶"), "Über ▶");
        assert_eq!(strip_glyph("2D view"), "2D view");
        assert_eq!(strip_glyph("▶"), "▶");
        assert_eq!(strip_glyph(""), "");
    }

    fn widths() -> Widths {
        Widths {
            tools: 200.0,
            play: 240.0,
            status: 260.0,
            secondary: 300.0,
            tail: 200.0,
            more: 28.0,
            switcher: 120.0,
        }
    }

    #[test]
    fn a_wide_row_keeps_everything_inline_and_centers_play() {
        let p = plan(2400.0, widths(), 8.0);
        assert!(!p.overflow_tail && !p.overflow);
        // The play cluster's start sits at the row's middle less half its width.
        assert!((200.0 + 8.0 + p.center_pad - (2400.0 - 240.0) / 2.0).abs() < 1e-3);
    }

    #[test]
    fn a_row_short_of_the_tail_overflows_only_the_tail() {
        // Everything inline needs 1360 points; without the tail, with the More button, 1188.
        let p = plan(1300.0, widths(), 8.0);
        assert!(p.overflow_tail);
        assert!(!p.overflow, "the head stays in the row while it fits");
    }

    #[test]
    fn a_narrow_row_overflows_the_secondary_controls() {
        let p = plan(1150.0, widths(), 8.0);
        assert!(p.overflow_tail && p.overflow);
        // Without the secondary controls the centered play cluster still fits.
        assert!(p.center_pad > 0.0);
    }

    #[test]
    fn a_very_narrow_row_does_not_center() {
        let p = plan(700.0, widths(), 8.0);
        assert!(p.overflow);
        assert_eq!(p.center_pad, 0.0);
    }

    #[test]
    fn unmeasured_secondary_controls_never_overflow() {
        // The first pass draws them in the row so the next pass knows their width.
        let p = plan(
            300.0,
            Widths {
                secondary: 0.0,
                tail: 0.0,
                ..widths()
            },
            8.0,
        );
        assert!(!p.overflow_tail && !p.overflow);
        // A measured head with an unmeasured tail: the tail is drawn in the row first.
        let p = plan(
            300.0,
            Widths {
                tail: 0.0,
                ..widths()
            },
            8.0,
        );
        assert!(!p.overflow_tail && !p.overflow);
    }

    #[test]
    fn every_tool_has_a_distinct_icon() {
        let icons: std::collections::BTreeSet<_> = TOOLS.iter().map(|(_, icon)| icon.name()).collect();
        assert_eq!(icons.len(), TOOLS.len());
    }
}
