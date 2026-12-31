// SPDX-License-Identifier: MPL-2.0
//! Non-color design tokens as plain numbers: radii, spacing, target sizes, border widths and the
//! type scale (ADR-15346, ADR-16115).

use serde_json::{Value, json};

use crate::design_tokens::ResolvedMode;

/// Non-color design token metrics (radii, spacing, target heights, border widths and type sizes)
/// resolved from a [`DesignTokenFile`](crate::design_tokens::DesignTokenFile).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeMetrics {
    /// Corner radius of interactive controls in flat looks (`radius.control`, points).
    pub control_radius: u8,
    /// Corner radius of windows, menus and popups in flat looks (`radius.container`, points).
    pub container_radius: u8,
    /// Keyboard focus ring stroke width (`border.focus_width`, points).
    pub focus_ring_width: f32,
    /// Minimum text size at text scale 1 (`type.min`, points).
    pub min_text_points: f32,
    /// Compact density control target height (`size.target_compact`, points).
    pub target_compact: f32,
    /// Comfortable density control target height (`size.target_comfortable`, points).
    pub target_comfortable: f32,
    /// Indeterminate progress track height (`size.progress_height`, points).
    pub progress_height: f32,
    /// Backdrop blur sigma behind frosted overlays (`effect.backdrop_blur`, points).
    pub backdrop_blur_points: f32,
    /// Frosted overlay opacity 0..=255 (`effect.frosted_alpha`).
    pub frosted_alpha: u8,
    /// Extra-small spacing step (`spacing.xs`, points).
    pub spacing_xs: f32,
    /// Small spacing step (`spacing.sm`, points).
    pub spacing_sm: f32,
    /// Medium spacing step (`spacing.md`, points).
    pub spacing_md: f32,
    /// Large spacing step (`spacing.lg`, points).
    pub spacing_lg: f32,
    /// Extra-large spacing step (`spacing.xl`, points).
    pub spacing_xl: f32,
    /// Horizontal item spacing (`spacing.item_x`, points; egui default `8.0`).
    pub item_spacing_x: f32,
    /// Vertical item spacing (`spacing.item_y`, points; egui default `3.0`).
    pub item_spacing_y: f32,
    /// Horizontal button padding (`spacing.button_pad_x`, points; egui default `4.0`).
    pub button_padding_x: f32,
    /// Vertical button padding (`spacing.button_pad_y`, points; egui default `1.0`).
    pub button_padding_y: f32,
    /// Window inner margin (`spacing.window_margin`, points; egui default `6`).
    pub window_margin: i8,
    /// Caption text size at scale 1 (`type.caption`, alias `type.small`, points): egui's `Small`
    /// style and the named `caption` style.
    pub type_small: f32,
    /// Body text size at scale 1 (`type.body`, points): egui's `Body` style.
    pub type_body: f32,
    /// Label text size at scale 1 (`type.label`, alias `type.button`, points): egui's `Button`
    /// style and the named `label` style (buttons, menus, tabs, field labels).
    pub type_button: f32,
    /// Monospace text size at scale 1 (`type.monospace`, points): values, code, paths, logs.
    pub type_monospace: f32,
    /// Heading text size at scale 1 (`type.heading`, points): egui's `Heading` style.
    pub type_heading: f32,
    /// Title text size at scale 1 (`type.title`, points): the named `title` style (screen titles).
    pub type_title: f32,
}

impl Default for ThemeMetrics {
    fn default() -> Self {
        Self::brand_default()
    }
}

impl ThemeMetrics {
    /// The brand default metrics (the `regia-brand.tokens.ron` primitives): the spacing scale and
    /// the type scale (ADR-16115).
    #[must_use]
    pub const fn brand_default() -> Self {
        Self {
            control_radius: 4,
            container_radius: 6,
            focus_ring_width: 2.0,
            min_text_points: 12.0,
            target_compact: 24.0,
            target_comfortable: 44.0,
            progress_height: 4.0,
            backdrop_blur_points: 8.0,
            frosted_alpha: 204,
            spacing_xs: 2.0,
            spacing_sm: 4.0,
            spacing_md: 8.0,
            spacing_lg: 12.0,
            spacing_xl: 16.0,
            item_spacing_x: 8.0,
            item_spacing_y: 5.0,
            button_padding_x: 8.0,
            button_padding_y: 3.0,
            window_margin: 10,
            type_small: 12.0,
            type_body: 13.0,
            type_button: 13.0,
            type_monospace: 12.5,
            type_heading: 16.0,
            type_title: 22.0,
        }
    }

    /// egui's stock layout measurements and type sizes (with the 12-point text floor), for a look
    /// that leaves egui's spacing and text styles as they are.
    #[must_use]
    pub const fn egui_stock() -> Self {
        Self {
            control_radius: 2,
            container_radius: 4,
            focus_ring_width: 2.0,
            min_text_points: 12.0,
            target_compact: 24.0,
            target_comfortable: 44.0,
            progress_height: 4.0,
            backdrop_blur_points: 8.0,
            frosted_alpha: 204,
            spacing_xs: 2.0,
            spacing_sm: 4.0,
            spacing_md: 8.0,
            spacing_lg: 12.0,
            spacing_xl: 16.0,
            item_spacing_x: 8.0,
            item_spacing_y: 3.0,
            button_padding_x: 4.0,
            button_padding_y: 1.0,
            window_margin: 6,
            type_small: 12.0,
            type_body: 13.0,
            type_button: 13.0,
            type_monospace: 13.0,
            type_heading: 18.0,
            type_title: 18.0,
        }
    }

    /// Reads metric tokens from `resolved`, keeping `self`'s defaults for any key left unset.
    #[must_use]
    pub fn from_resolved(resolved: &ResolvedMode, fallback: Self) -> Self {
        let num = |k: &str, d: f32| {
            resolved
                .number(k)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(d)
        };
        // The type scale's names first, then the older keys they replace.
        let num_or = |keys: [&str; 2], d: f32| num(keys[0], num(keys[1], d));
        let u8_tok = |k: &str, d: u8| {
            resolved
                .number(k)
                .filter(|v| v.is_finite())
                .map_or(d, |v| v.round().clamp(0.0, 255.0) as u8)
        };
        let i8_tok = |k: &str, d: i8| {
            resolved
                .number(k)
                .filter(|v| v.is_finite())
                .map_or(d, |v| v.round().clamp(0.0, 127.0) as i8)
        };
        Self {
            control_radius: u8_tok("radius.control", fallback.control_radius),
            container_radius: u8_tok("radius.container", fallback.container_radius),
            focus_ring_width: num("border.focus_width", fallback.focus_ring_width),
            min_text_points: num("type.min", fallback.min_text_points),
            target_compact: num("size.target_compact", fallback.target_compact),
            target_comfortable: num("size.target_comfortable", fallback.target_comfortable),
            progress_height: num("size.progress_height", fallback.progress_height),
            backdrop_blur_points: num("effect.backdrop_blur", fallback.backdrop_blur_points),
            frosted_alpha: u8_tok("effect.frosted_alpha", fallback.frosted_alpha),
            spacing_xs: num("spacing.xs", fallback.spacing_xs),
            spacing_sm: num("spacing.sm", fallback.spacing_sm),
            spacing_md: num("spacing.md", fallback.spacing_md),
            spacing_lg: num("spacing.lg", fallback.spacing_lg),
            spacing_xl: num("spacing.xl", fallback.spacing_xl),
            item_spacing_x: num("spacing.item_x", fallback.item_spacing_x),
            item_spacing_y: num("spacing.item_y", fallback.item_spacing_y),
            button_padding_x: num("spacing.button_pad_x", fallback.button_padding_x),
            button_padding_y: num("spacing.button_pad_y", fallback.button_padding_y),
            window_margin: i8_tok("spacing.window_margin", fallback.window_margin),
            type_small: num_or(["type.caption", "type.small"], fallback.type_small),
            type_body: num("type.body", fallback.type_body),
            type_button: num_or(["type.label", "type.button"], fallback.type_button),
            type_monospace: num("type.monospace", fallback.type_monospace),
            type_heading: num("type.heading", fallback.type_heading),
            type_title: num("type.title", fallback.type_title),
        }
    }

    /// The metrics as a JSON object with `radii`, `spacing` and `typography`, the shape
    /// [`Self::merge_json`] reads.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "radii": {
                "control": self.control_radius,
                "container": self.container_radius,
            },
            "spacing": {
                "xs": self.spacing_xs,
                "sm": self.spacing_sm,
                "md": self.spacing_md,
                "lg": self.spacing_lg,
                "xl": self.spacing_xl,
                "item_x": self.item_spacing_x,
                "item_y": self.item_spacing_y,
                "button_pad_x": self.button_padding_x,
                "button_pad_y": self.button_padding_y,
                "window_margin": self.window_margin,
                "target_compact": self.target_compact,
                "target_comfortable": self.target_comfortable,
                "progress_height": self.progress_height,
                "focus_ring_width": self.focus_ring_width,
                "backdrop_blur_points": self.backdrop_blur_points,
                "frosted_alpha": self.frosted_alpha,
            },
            "typography": {
                "min": self.min_text_points,
                "small": self.type_small,
                "body": self.type_body,
                "button": self.type_button,
                "monospace": self.type_monospace,
                "heading": self.type_heading,
                "title": self.type_title,
            },
        })
    }

    /// Merges optional `radii`, `spacing` and `typography` objects over `self`.
    ///
    /// # Errors
    /// When a known field has a non-numeric or out-of-range value.
    pub fn merge_json(&mut self, object: &serde_json::Map<String, Value>) -> Result<(), String> {
        let mut next = *self;
        let read_f32 =
            |map: &serde_json::Map<String, Value>, key: &str, slot: &mut f32| -> Result<(), String> {
                if let Some(v) = map.get(key) {
                    let n = v
                        .as_f64()
                        .ok_or_else(|| format!("theme metric `{key}`: expected a number"))?
                        as f32;
                    if !n.is_finite() || n < 0.0 {
                        return Err(format!("theme metric `{key}`: must be finite and >= 0"));
                    }
                    *slot = n;
                }
                Ok(())
            };
        let read_u8 =
            |map: &serde_json::Map<String, Value>, key: &str, slot: &mut u8| -> Result<(), String> {
                if let Some(v) = map.get(key) {
                    let n = v
                        .as_f64()
                        .ok_or_else(|| format!("theme metric `{key}`: expected a number"))?;
                    if !n.is_finite() || !(0.0..=255.0).contains(&n) {
                        return Err(format!("theme metric `{key}`: must be 0..=255"));
                    }
                    *slot = n.round() as u8;
                }
                Ok(())
            };
        let read_i8 =
            |map: &serde_json::Map<String, Value>, key: &str, slot: &mut i8| -> Result<(), String> {
                if let Some(v) = map.get(key) {
                    let n = v
                        .as_f64()
                        .ok_or_else(|| format!("theme metric `{key}`: expected a number"))?;
                    if !n.is_finite() || !(0.0..=127.0).contains(&n) {
                        return Err(format!("theme metric `{key}`: must be 0..=127"));
                    }
                    *slot = n.round() as i8;
                }
                Ok(())
            };

        if let Some(radii) = object.get("radii") {
            let map = radii
                .as_object()
                .ok_or_else(|| "theme key `radii`: expected an object".to_owned())?;
            read_u8(map, "control", &mut next.control_radius)?;
            read_u8(map, "container", &mut next.container_radius)?;
        }
        if let Some(spacing) = object.get("spacing") {
            let map = spacing
                .as_object()
                .ok_or_else(|| "theme key `spacing`: expected an object".to_owned())?;
            read_f32(map, "xs", &mut next.spacing_xs)?;
            read_f32(map, "sm", &mut next.spacing_sm)?;
            read_f32(map, "md", &mut next.spacing_md)?;
            read_f32(map, "lg", &mut next.spacing_lg)?;
            read_f32(map, "xl", &mut next.spacing_xl)?;
            read_f32(map, "item_x", &mut next.item_spacing_x)?;
            read_f32(map, "item_y", &mut next.item_spacing_y)?;
            read_f32(map, "button_pad_x", &mut next.button_padding_x)?;
            read_f32(map, "button_pad_y", &mut next.button_padding_y)?;
            read_i8(map, "window_margin", &mut next.window_margin)?;
            read_f32(map, "target_compact", &mut next.target_compact)?;
            read_f32(map, "target_comfortable", &mut next.target_comfortable)?;
            read_f32(map, "progress_height", &mut next.progress_height)?;
            read_f32(map, "focus_ring_width", &mut next.focus_ring_width)?;
            read_f32(map, "backdrop_blur_points", &mut next.backdrop_blur_points)?;
            read_u8(map, "frosted_alpha", &mut next.frosted_alpha)?;
        }
        if let Some(typography) = object.get("typography") {
            let map = typography
                .as_object()
                .ok_or_else(|| "theme key `typography`: expected an object".to_owned())?;
            read_f32(map, "min", &mut next.min_text_points)?;
            read_f32(map, "small", &mut next.type_small)?;
            read_f32(map, "body", &mut next.type_body)?;
            read_f32(map, "button", &mut next.type_button)?;
            read_f32(map, "monospace", &mut next.type_monospace)?;
            read_f32(map, "heading", &mut next.type_heading)?;
            read_f32(map, "title", &mut next.type_title)?;
        }
        *self = next;
        Ok(())
    }
}
