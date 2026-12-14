// SPDX-License-Identifier: MPL-2.0
//! Component and field lifecycle status in the Inspector (`@EditorStatus`), and the component
//! header's manual link (`book/agents/inspector-attributes.md`, ADR-13553).
//!
//! A component type marked `#[reflect(@EditorStatus::Experimental)]` or `Deprecated` draws a
//! banner at the top of its section; a marked field draws a short tag beside its label. The
//! header's manual button opens the component's manual page at its own section, like
//! `editor.help_context { panel: "inspector", field: { component }, open: true }`.

use regia_ecs::attrs::{EditorAttrs, EditorStatus};
use regia_ecs::reflect::TypeInfo;

/// The status a reflected type carries at type level (`#[reflect(@EditorStatus::...)]` on the
/// type), read from its custom attributes without describing its fields.
#[must_use]
pub fn type_status(info: &TypeInfo) -> Option<EditorStatus> {
    let attrs = match info {
        TypeInfo::Struct(s) => s.custom_attributes(),
        TypeInfo::TupleStruct(s) => s.custom_attributes(),
        TypeInfo::Enum(e) => e.custom_attributes(),
        _ => return None,
    };
    EditorAttrs::from_custom(attrs).editor_status
}

/// The status of the registered component type `type_path`, if any.
#[must_use]
pub fn component_status(
    registry: &regia_ecs::reflect::TypeRegistry,
    type_path: &str,
) -> Option<EditorStatus> {
    registry
        .get_with_type_path(type_path)
        .and_then(|registration| type_status(registration.type_info()))
}

/// The wire name of a status (`experimental`, `deprecated`), as `types.describe` reports it.
#[must_use]
pub const fn status_name(status: EditorStatus) -> &'static str {
    match status {
        EditorStatus::Experimental => "experimental",
        EditorStatus::Deprecated => "deprecated",
    }
}

/// The theme color of a status: warning for experimental, error for deprecated.
fn status_color(ctx: &egui::Context, status: EditorStatus) -> egui::Color32 {
    let tokens = crate::theme::ui_tokens(ctx);
    match status {
        EditorStatus::Experimental => crate::theme::Tone::Warn.token(&tokens.accents),
        EditorStatus::Deprecated => crate::theme::Tone::Error.token(&tokens.accents),
    }
}

/// The banner text of a component's status.
#[must_use]
pub fn banner_text(status: EditorStatus, short: &str) -> String {
    match status {
        EditorStatus::Experimental => tr!(
            "ed-inspector-status-banner-experimental",
            "{ $short } is experimental: its fields and behavior may change.",
            short = short
        ),
        EditorStatus::Deprecated => tr!(
            "ed-inspector-status-banner-deprecated",
            "{ $short } is deprecated: it will be removed; see its manual page for the replacement.",
            short = short
        ),
    }
}

/// Draws a component's status banner: a framed line in the status color, named for a screen
/// reader by its text.
pub fn status_banner(ui: &mut egui::Ui, status: EditorStatus, short: &str) {
    let color = status_color(ui.ctx(), status);
    let text = banner_text(status, short);
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(1.0, color))
        .show(ui, |ui| {
            let response = ui.colored_label(color, &text);
            crate::a11y_audit::name(response, egui::WidgetType::Label, &text);
        });
}

/// The short tag a field with a status draws beside its label.
#[must_use]
pub fn tag_text(status: EditorStatus) -> String {
    match status {
        EditorStatus::Experimental => tr!("ed-inspector-status-tag-experimental", "experimental"),
        EditorStatus::Deprecated => tr!("ed-inspector-status-tag-deprecated", "deprecated"),
    }
}

/// Draws a field's status tag; its accessible name (and hover line) names the field.
pub fn status_tag(ui: &mut egui::Ui, status: EditorStatus, field: &str) {
    let color = status_color(ui.ctx(), status);
    let tag = tag_text(status);
    let response = ui.small(egui::RichText::new(&tag).color(color));
    let spoken = tr!(
        "ed-inspector-status-tag-spoken",
        "{ $field } is { $status }",
        field = field,
        status = tag.as_str()
    );
    crate::a11y_audit::name(response, egui::WidgetType::Label, &spoken);
}

/// The component header's manual button; returns whether it was clicked. Keyboard reachable
/// as a normal button; its accessible name names the component.
pub fn manual_button(ui: &mut egui::Ui, short: &str) -> bool {
    let response = crate::agent_parity::action_button_text(
        ui,
        &crate::agent_parity::INSPECTOR_OPEN_MANUAL,
        tr!("ed-inspector-open-manual", "? Manual"),
    );
    let spoken = tr!(
        "ed-inspector-open-manual-spoken",
        "Open the manual for { $short }",
        short = short
    );
    crate::a11y_audit::name(response, egui::WidgetType::Button, &spoken).clicked()
}

/// The manual item of a component header's context menu; returns whether it was clicked.
pub fn manual_menu_item(ui: &mut egui::Ui, short: &str) -> bool {
    crate::agent_parity::action_button_text(
        ui,
        &crate::agent_parity::INSPECTOR_OPEN_MANUAL,
        tr!(
            "ed-inspector-open-manual-menu",
            "Open the manual for { $short }",
            short = short
        ),
    )
    .clicked()
}
