// SPDX-License-Identifier: MPL-2.0
//! Inspector chrome (ADR-16181): collapsing section headers with a chevron icon, a component-type
//! icon and the title on a full-width band, colored axis tags on vector lanes, and the scrub track that marks
//! a number field as draggable.
//!
//! The header title keeps its plain text: the icon is painted into room the title's layout leaves
//! before it, so the header's spoken name and every test that finds a section by name are
//! unchanged.

use egui::{Color32, Ui};

use crate::icons::{self, Icon};

/// Width of a vector lane's axis tag, in points.
pub const AXIS_TAG_WIDTH: f32 = 3.0;

/// Gap between a header's component icon and its title, in points.
const ICON_GAP: f32 = 6.0;

/// Opacity of an idle scrub track (over the theme's line color).
const TRACK_ALPHA: f32 = 0.6;

/// The line icon for a component whose short type name is `short`. Name parts are matched in
/// order, so an audio emitter is audio and a particle emitter is a particle system; a component no
/// part names takes the settings icon.
#[must_use]
pub fn component_icon(short: &str) -> Icon {
    let name = short.to_ascii_lowercase();
    const PARTS: &[(&str, Icon)] = &[
        ("transform", Icon::Move),
        ("prefab", Icon::Prefab),
        ("particle", Icon::Particle),
        ("vfx", Icon::Particle),
        ("audio", Icon::Audio),
        ("sound", Icon::Audio),
        ("listener", Icon::Audio),
        ("reverb", Icon::Audio),
        ("camera", Icon::Camera),
        ("sun", Icon::Sun),
        ("light", Icon::Light),
        ("collider", Icon::Collider),
        ("rigidbody", Icon::PhysicsBody),
        ("body", Icon::PhysicsBody),
        ("joint", Icon::PhysicsBody),
        ("character", Icon::PhysicsBody),
        ("script", Icon::Script),
        ("behavior", Icon::Script),
        ("mesh", Icon::Mesh),
        ("model", Icon::Mesh),
        ("material", Icon::Image),
        ("decal", Icon::Image),
        ("sprite", Icon::Image),
        ("anim", Icon::Play),
        ("name", Icon::Info),
    ];
    PARTS
        .iter()
        .find(|(part, _)| name.contains(part))
        .map_or(Icon::Settings, |(_, icon)| *icon)
}

/// The edge of a header's component icon: the height of the button text.
#[must_use]
pub fn header_icon_side(ui: &Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Button).max(12.0)
}

/// Leading space [`header_title`] inserts before the title, so a caller that shortens the title
/// to the clip can leave this much of the width for the component icon.
#[must_use]
pub fn header_title_lead(ui: &Ui) -> f32 {
    header_icon_side(ui) + ICON_GAP
}

/// A header title that leaves room before its text for the component icon
/// ([`paint_header_icon`] draws it). The text takes the header's own state color.
#[must_use]
pub fn header_title(ui: &Ui, text: &str) -> egui::WidgetText {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        header_icon_side(ui) + ICON_GAP,
        egui::TextFormat {
            font_id: font,
            color: Color32::PLACEHOLDER,
            ..Default::default()
        },
    );
    egui::WidgetText::LayoutJob(job.into())
}

/// Paints the open or closed chevron of a section header into the icon square egui gives it.
pub fn paint_chevron(ui: &mut Ui, openness: f32, response: &egui::Response) {
    let icon = if openness > 0.5 {
        Icon::ChevronDown
    } else {
        Icon::ChevronRight
    };
    let color = ui.style().interact(response).fg_stroke.color;
    paint_icon(ui, icon, response.rect, color);
}

/// Paints `icon` before the title of the header whose response is `header` (the title starts one
/// indent in from the header's left edge; [`header_title`] left the room).
pub fn paint_header_icon(ui: &Ui, header: &egui::Response, icon: Icon) {
    let side = header_icon_side(ui);
    let left = header.rect.left() + ui.spacing().indent;
    let rect = egui::Rect::from_min_size(
        egui::pos2(left, header.rect.center().y - side / 2.0),
        egui::Vec2::splat(side),
    );
    let color = ui.style().interact(header).fg_stroke.color;
    paint_icon(ui, icon, rect, color);
}

/// Reserves the paint slot of a section header's band before the header draws, so the band
/// [`paint_header_band`] fills in later sits under the header's chevron and title.
#[must_use]
pub fn reserve_header_band(ui: &Ui) -> egui::layers::ShapeIdx {
    ui.painter().add(egui::Shape::Noop)
}

/// Fills the reserved `slot` with the header's band: the full width of the pane over the header's
/// height, in the faint background color, or the hovered widget fill while the pointer is on it.
pub fn paint_header_band(ui: &Ui, slot: egui::layers::ShapeIdx, header: &egui::Response) {
    let visuals = ui.visuals();
    let fill = if header.hovered() {
        visuals.widgets.hovered.weak_bg_fill
    } else {
        visuals.faint_bg_color
    };
    let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), header.rect.y_range());
    let radius = visuals.widgets.inactive.corner_radius;
    ui.painter()
        .set(slot, egui::Shape::rect_filled(rect, radius, fill));
}

/// Paints the white texture of `icon` into `rect`, tinted `color`.
fn paint_icon(ui: &Ui, icon: Icon, rect: egui::Rect, color: Color32) {
    let side = rect.width().min(rect.height());
    if let Some(texture) = icons::texture(ui.ctx(), icon, side, Color32::WHITE) {
        let square = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(side));
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        ui.painter().image(texture.id(), square, uv, color);
    }
}

/// The width every Inspector field grid gives its label column at least, so labels of different
/// components line up: a third of the pane, kept between the interaction width and 140 points,
/// while reserving room for a three-lane vector row alongside the link toggle so default-width
/// panes keep vector lanes on one line.
/// A grid's minimum applies to every column, and a mirrored row puts its value cell first and its
/// label last, so a wide floor there would push the value lanes past the pane's leading edge: under
/// a right-to-left language the floor stays egui's own, the interaction width.
#[must_use]
pub fn label_column_width(ui: &Ui) -> f32 {
    let floor = ui.spacing().interact_size.x;
    if crate::l10n::mirrored() {
        return floor;
    }
    let available = ui.available_width();
    let max_with_lanes = (available - VECTOR_ROW_RESERVE).max(floor);
    (available / 3.0)
        .min(max_with_lanes)
        .clamp(floor, LABEL_COLUMN_MAX.max(floor))
}

/// The widest label column [`label_column_width`] asks for, in points.
const LABEL_COLUMN_MAX: f32 = 140.0;

/// Width reserved for the grid column gap, optional link toggle and three vector lanes so
/// [`label_column_width`] does not push a default-width Inspector row into stacked lanes.
const VECTOR_ROW_RESERVE: f32 = 210.0;

/// The axis tag color of vector lane `lane` (`x`, `y`, `z`, `w`): the viewport gizmo's axis colors,
/// so a field reads like the handle that moves it, and the muted text color for `w`. `None` for a
/// lane that is not an axis.
#[must_use]
pub fn axis_color(ui: &Ui, lane: &str) -> Option<Color32> {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    match lane {
        "x" => Some(tokens.overlay.gizmo_x),
        "y" => Some(tokens.overlay.gizmo_y),
        "z" => Some(tokens.overlay.gizmo_z),
        "w" => Some(tokens.muted),
        _ => None,
    }
}

/// The memory slot a vector row leaves its lane's axis tag color in for the number field it is
/// about to draw ([`take_axis_tag`] reads it).
fn axis_tag_id() -> egui::Id {
    egui::Id::new("regia_inspector_axis_tag")
}

/// Leaves `color` for the next number field this `ui` draws to wear as its axis tag.
pub fn set_axis_tag(ui: &Ui, color: Option<Color32>) {
    ui.data_mut(|data| {
        if let Some(color) = color {
            data.insert_temp(axis_tag_id(), color);
        } else {
            data.remove::<Color32>(axis_tag_id());
        }
    });
}

/// Takes the axis tag color a vector row left for this field, if any.
#[must_use]
pub fn take_axis_tag(ui: &Ui) -> Option<Color32> {
    ui.data_mut(|data| data.remove_temp::<Color32>(axis_tag_id()))
}

/// Paints the axis tag (a bar of `color` down the field's left edge) over `field`.
pub fn paint_axis_tag(ui: &Ui, field: egui::Rect, color: Color32) {
    let radius = ui.visuals().widgets.inactive.corner_radius;
    let tag = egui::Rect::from_min_max(
        field.min,
        egui::pos2(field.left() + AXIS_TAG_WIDTH.min(field.width()), field.bottom()),
    );
    let corners = egui::CornerRadius {
        nw: radius.nw,
        sw: radius.sw,
        ne: 0,
        se: 0,
    };
    ui.painter().rect_filled(tag, corners, color);
}

/// Paints the scrub track along the bottom of number field `response`: a faint line that marks
/// the field as draggable, in the signal color while the pointer is over it or dragging it.
pub fn paint_scrub_track(ui: &Ui, response: &egui::Response) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let active = response.hovered() || response.dragged();
    if response.has_focus() && !response.dragged() {
        // Typing in the field: the text cursor is the affordance.
        return;
    }
    let color = if active {
        tokens.signal
    } else {
        tokens.line.gamma_multiply(TRACK_ALPHA)
    };
    let rect = response.rect;
    let inset = f32::from(ui.visuals().widgets.inactive.corner_radius.sw).max(2.0) + AXIS_TAG_WIDTH;
    if rect.width() <= inset * 2.0 {
        return;
    }
    let y = rect.bottom() - 1.0;
    ui.painter().hline(
        (rect.left() + inset)..=(rect.right() - inset),
        y,
        egui::Stroke::new(1.0, color),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_icons_follow_name_parts_in_order() {
        assert_eq!(component_icon("Transform"), Icon::Move);
        assert_eq!(component_icon("GlobalTransform"), Icon::Move);
        assert_eq!(component_icon("AudioEmitter"), Icon::Audio);
        assert_eq!(component_icon("ParticleEmitter"), Icon::Particle);
        assert_eq!(component_icon("PointLight"), Icon::Light);
        assert_eq!(component_icon("DirectionalLight"), Icon::Light);
        assert_eq!(component_icon("Camera"), Icon::Camera);
        assert_eq!(component_icon("RigidBody"), Icon::PhysicsBody);
        assert_eq!(component_icon("Collider"), Icon::Collider);
        assert_eq!(component_icon("MeshRenderer"), Icon::Mesh);
        assert_eq!(component_icon("PrefabInstance"), Icon::Prefab);
        assert_eq!(component_icon("Unheard"), Icon::Settings);
    }

    #[test]
    fn header_title_keeps_its_text_and_reserves_the_icon() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let title = header_title(ui, "Transform");
            assert_eq!(title.text(), "Transform");
            let egui::WidgetText::LayoutJob(job) = &title else {
                panic!("the title is a layout job");
            };
            let leading = job.sections.first().map_or(0.0, |section| section.leading_space);
            assert!(leading >= header_icon_side(ui) + ICON_GAP - f32::EPSILON);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn axis_colors_match_the_gizmo() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let tokens = crate::theme::ui_tokens(ui.ctx());
            assert_eq!(axis_color(ui, "x"), Some(tokens.overlay.gizmo_x));
            assert_eq!(axis_color(ui, "y"), Some(tokens.overlay.gizmo_y));
            assert_eq!(axis_color(ui, "z"), Some(tokens.overlay.gizmo_z));
            assert_eq!(axis_color(ui, "w"), Some(tokens.muted));
            assert_eq!(axis_color(ui, "r"), None);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn label_column_is_a_clamped_third_of_the_pane() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let width = label_column_width(ui);
            let floor = ui.spacing().interact_size.x;
            assert!(width >= floor);
            assert!(width <= LABEL_COLUMN_MAX.max(floor));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn an_axis_tag_is_taken_once() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            set_axis_tag(ui, Some(Color32::RED));
            assert_eq!(take_axis_tag(ui), Some(Color32::RED));
            assert_eq!(take_axis_tag(ui), None);
        });
        output.textures_delta.clear();
    }
}
