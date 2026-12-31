// SPDX-License-Identifier: MPL-2.0
//! UI colors: linear RGBA with sRGB hex parsing, from [`regia_style::color`] (themes and `.ui.ron`
//! author in sRGB; the renderer works in linear space and the sRGB surface encodes on write).

pub use regia_style::color::UiColor;
pub(crate) use regia_style::color::{linear_to_srgb8, srgb_to_linear};
