// SPDX-License-Identifier: MPL-2.0
//! Regia's visual style for applications (ADR-16640): the design tokens, the type scale, the line
//! icons and the brand fonts as data, usable without the editor and without a UI library.
//!
//! - [`brand`]: the brand token file, with the modes `dark`, `amoled`, `light` and `high-contrast`.
//! - [`design_tokens`]: the `.tokens.ron` model, its resolver and the WCAG contrast gate.
//! - [`metrics`]: radii, spacing and the type scale as numbers.
//! - `icons` and `fonts`: the icon SVGs and the font files, compiled in. Each is behind the cargo
//!   feature of its name; both are on by default.
//! - [`accent`]: the accent roles derived from one seed token.
//! - [`color`], [`color_ops`] and [`tokens`]: the color type and the token expression grammar.
//!
//! The `egui` feature (off by default) adds `controls` (buttons, text field, banner), `icon_image`
//! (icons as textures) and `text_styles` (the type scale and brand faces in egui).
//!
//! ```
//! use regia_style::{brand::builtin_brand_tokens, metrics::ThemeMetrics};
//!
//! let dark = builtin_brand_tokens().resolve_mode(Some("dark"))?;
//! assert!(dark.srgb8("surface.panel").is_some());
//! assert_eq!(ThemeMetrics::from_resolved(&dark, ThemeMetrics::egui_stock()).type_body, 13.0);
//! # Ok::<(), regia_style::design_tokens::DesignTokenError>(())
//! ```

pub mod accent;
pub mod brand;
pub mod color;
pub mod color_ops;
pub mod design_tokens;
#[cfg(feature = "fonts")]
pub mod fonts;
#[cfg(feature = "icons")]
pub mod icons;
pub mod metrics;
pub mod tokens;

#[cfg(feature = "egui")]
pub mod controls;
#[cfg(feature = "egui")]
pub mod icon_image;
#[cfg(feature = "egui")]
pub mod text_styles;
