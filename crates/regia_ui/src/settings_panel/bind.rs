// SPDX-License-Identifier: MPL-2.0
//! Read and write [`regia_render::RenderSettings`] and [`regia_render::TimeOfDay`].
//!
//! Quality is applied first. Graphics overlays are written after it, so a later light edit does
//! not wipe a scale or anti-aliasing the player set. Fields that are still `None` are not written.

use regia_render::{AntiAliasing, GiLook, QualityTier, RenderSettings, SsaoMode, TimeOfDay};

use super::model::{FrameCap, GraphicsFields, LightFields, SettingsDocument};

/// Copies unset document fields from the live renderer and clock.
pub fn pull_unset(doc: &mut SettingsDocument, settings: &RenderSettings, time: &TimeOfDay) {
    if doc.quality_tier.is_none()
        && let Some(preset) = settings.preset()
    {
        doc.quality_tier = Some(QualityTier::of_preset(preset).name().to_owned());
    }
    pull_graphics(&mut doc.graphics, settings);
    pull_light(&mut doc.light, settings, time);
}

fn pull_graphics(fields: &mut GraphicsFields, settings: &RenderSettings) {
    if fields.render_scale.is_none() {
        fields.render_scale = Some(settings.profile.render_scale);
    }
    if fields.bloom.is_none() {
        fields.bloom = Some(settings.post.bloom);
    }
    if fields.anti_aliasing.is_none() {
        fields.anti_aliasing = Some(aa_name(settings.profile.anti_aliasing).to_owned());
    }
    if fields.ssao.is_none() {
        fields.ssao = Some(ssao_name(settings.profile.ssao).to_owned());
    }
    if fields.auto_exposure.is_none() {
        fields.auto_exposure = Some(settings.post.auto_exposure);
    }
    if fields.volumetric_fog.is_none() {
        fields.volumetric_fog = Some(settings.profile.volumetric_fog);
    }
    if fields.gi_look.is_none() {
        fields.gi_look = Some(match settings.gi_look {
            Some(look) => gi_name(look).to_owned(),
            None => "profile".to_owned(),
        });
    }
    if fields.exposure_ev.is_none() {
        fields.exposure_ev = Some(settings.post.exposure_ev);
    }
}

fn pull_light(fields: &mut LightFields, settings: &RenderSettings, time: &TimeOfDay) {
    if fields.hour.is_none() {
        fields.hour = Some(time.hour);
    }
    if fields.day_of_year.is_none() {
        fields.day_of_year = Some(time.day_of_year);
    }
    if fields.latitude_deg.is_none() {
        fields.latitude_deg = Some(time.latitude_deg);
    }
    if fields.fog_enabled.is_none() {
        fields.fog_enabled = Some(settings.fog.enabled);
    }
    if fields.fog_density.is_none() {
        fields.fog_density = Some(settings.fog.density);
    }
    if fields.fog_color.is_none() {
        fields.fog_color = Some(settings.fog.color);
    }
    if fields.white_balance_kelvin.is_none() {
        fields.white_balance_kelvin = Some(settings.post.grade.white_balance_kelvin);
    }
    if fields.tint.is_none() {
        fields.tint = Some(settings.post.grade.tint);
    }
}

/// Writes the document onto `settings` and `time`.
///
/// Inserts nothing. Callers that want a clock create [`TimeOfDay`] before calling.
pub fn apply_document(doc: &SettingsDocument, settings: &mut RenderSettings, time: &mut TimeOfDay) {
    if let Some(name) = doc.quality_tier.as_deref()
        && let Some(tier) = QualityTier::from_name(name)
    {
        tier.apply(settings);
    }
    apply_graphics(&doc.graphics, settings);
    apply_light(&doc.light, settings, time);
}

/// A stored number the renderer can use. The panel refuses non-finite edits; a file can hold them.
fn finite(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite())
}

fn apply_graphics(fields: &GraphicsFields, settings: &mut RenderSettings) {
    if let Some(scale) = finite(fields.render_scale) {
        settings.profile.render_scale = scale.clamp(0.25, 1.0);
    }
    if let Some(bloom) = fields.bloom {
        settings.post.bloom = bloom;
        settings.profile.bloom = bloom;
    }
    if let Some(name) = fields.anti_aliasing.as_deref()
        && let Some(mode) = parse_aa(name)
    {
        settings.profile.anti_aliasing = mode;
        settings.post.fxaa = matches!(mode, AntiAliasing::Fxaa);
        settings.post.taa = matches!(mode, AntiAliasing::Taa);
    }
    if let Some(name) = fields.ssao.as_deref()
        && let Some(mode) = parse_ssao(name)
    {
        settings.profile.ssao = mode;
    }
    if let Some(enabled) = fields.auto_exposure {
        settings.post.auto_exposure = enabled;
        settings.profile.auto_exposure = enabled;
    }
    if let Some(enabled) = fields.volumetric_fog {
        settings.profile.volumetric_fog = enabled;
    }
    if let Some(name) = fields.gi_look.as_deref() {
        settings.gi_look = parse_gi(name);
    }
    if let Some(ev) = finite(fields.exposure_ev) {
        settings.post.exposure_ev = ev;
    }
}

fn apply_light(fields: &LightFields, settings: &mut RenderSettings, time: &mut TimeOfDay) {
    if let Some(hour) = finite(fields.hour) {
        time.hour = wrap_hour(hour);
    }
    if let Some(day) = fields.day_of_year {
        time.day_of_year = day.clamp(1, 365);
    }
    if let Some(lat) = finite(fields.latitude_deg) {
        time.latitude_deg = lat.clamp(-89.0, 89.0);
    }
    if let Some(enabled) = fields.fog_enabled {
        settings.fog.enabled = enabled;
    }
    if let Some(density) = finite(fields.fog_density) {
        settings.fog.density = density.max(0.0);
    }
    if let Some(color) = fields.fog_color.filter(|c| c.iter().all(|v| v.is_finite())) {
        settings.fog.color = color;
    }
    if let Some(kelvin) = finite(fields.white_balance_kelvin) {
        settings.post.grade.white_balance_kelvin = kelvin.clamp(1667.0, 25000.0);
    }
    if let Some(tint) = finite(fields.tint) {
        settings.post.grade.tint = tint.clamp(-1.0, 1.0);
    }
}

/// Hour wrapped into `0..24`. Non-finite input stays non-finite so the caller can reject it.
pub fn wrap_hour(hour: f32) -> f32 {
    if !hour.is_finite() {
        return hour;
    }
    let wrapped = hour.rem_euclid(24.0);
    if wrapped == 24.0 { 0.0 } else { wrapped }
}

pub(crate) fn parse_aa(name: &str) -> Option<AntiAliasing> {
    match name {
        "none" => Some(AntiAliasing::None),
        "msaa4x" => Some(AntiAliasing::Msaa4x),
        "fxaa" => Some(AntiAliasing::Fxaa),
        "taa" => Some(AntiAliasing::Taa),
        "smaa" => Some(AntiAliasing::Smaa),
        _ => None,
    }
}

pub(crate) fn aa_name(mode: AntiAliasing) -> &'static str {
    match mode {
        AntiAliasing::None => "none",
        AntiAliasing::Msaa4x => "msaa4x",
        AntiAliasing::Fxaa => "fxaa",
        AntiAliasing::Taa => "taa",
        AntiAliasing::Smaa => "smaa",
    }
}

pub(crate) fn parse_ssao(name: &str) -> Option<SsaoMode> {
    match name {
        "off" => Some(SsaoMode::Off),
        "half_res" => Some(SsaoMode::HalfRes),
        "gtao_half" => Some(SsaoMode::GtaoHalfRes),
        "gtao_full" => Some(SsaoMode::GtaoFull),
        _ => None,
    }
}

fn ssao_name(mode: SsaoMode) -> &'static str {
    match mode {
        SsaoMode::Off => "off",
        SsaoMode::HalfRes => "half_res",
        SsaoMode::GtaoHalfRes => "gtao_half",
        SsaoMode::GtaoFull => "gtao_full",
    }
}

/// `profile` clears the override (`None`). Anything else must be a [`GiLook`] name.
pub(crate) fn parse_gi(name: &str) -> Option<GiLook> {
    match name {
        "profile" => None,
        "balanced" => Some(GiLook::Balanced),
        "depth" => Some(GiLook::Depth),
        "baked" => Some(GiLook::Baked),
        _ => None,
    }
}

fn gi_name(look: GiLook) -> &'static str {
    match look {
        GiLook::Balanced => "balanced",
        GiLook::Depth => "depth",
        GiLook::Baked => "baked",
    }
}

/// `true` when `name` is `profile` or a known look. Unknown names are refused by the editor.
pub(crate) fn gi_known(name: &str) -> bool {
    matches!(name, "profile" | "balanced" | "depth" | "baked")
}

/// Frame cap the display settings should store, when the panel has an opinion.
///
/// `None` means leave the engine value. `Some(None)` is uncapped. `Some(Some(n))` is a cap.
pub fn frame_cap_value(cap: FrameCap) -> Option<Option<u32>> {
    match cap {
        FrameCap::Leave => None,
        FrameCap::Uncapped => Some(None),
        FrameCap::Capped(n) => Some(Some(n)),
    }
}
