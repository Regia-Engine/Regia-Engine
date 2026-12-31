// SPDX-License-Identifier: MPL-2.0
//! Internal resolution when a window's backing scale is above 1 (ADR-16436).
//!
//! One function decides the scale. An agent scale wins, then a user scale, then a profile
//! that set a scale below 1 or an upscale-quality mode. Otherwise a backing scale S > 1
//! renders at 1/S of the physical size and the profile's temporal anti-aliasing reconstructs
//! it. A profile whose authored scale is 1.0 is not an explicit scale.
//!
//! On a Mac with an Apple GPU the scales of the Low and Medium tiers do not count as explicit
//! either (ADR-16858): as a share of a Retina display's physical size they would draw more pixels
//! than High does at `1/S`.

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;
use regia_ecs::ecs::system::SystemParam;
use regia_platform::{PrimaryWindow, Window, WindowResized, WindowScaleFactorChanged};

use crate::profile::{AntiAliasing, FrameQuality};
use crate::quality::{LiveAppleGpu, QualityTier, retina_scale};
use crate::runtime::{ExtractedFrame, RenderSettings};

/// Why the internal resolution is the size it is (ADR-16436).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolutionReason {
    /// The profile's authored scale, at the physical size.
    #[default]
    Native,
    /// The profile set a scale below 1, or an upscale-quality mode.
    Profile,
    /// The user setting set a scale, including 1.0.
    User,
    /// The agent set a scale, including 1.0.
    Agent,
    /// The backing scale is above 1 and no explicit scale is set.
    BackingScale,
}

impl ResolutionReason {
    /// Stable token for telemetry and `render.get_profile`.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Profile => "profile",
            Self::User => "user",
            Self::Agent => "agent",
            Self::BackingScale => "backing_scale",
        }
    }
}

/// Scales the policy reads. Linear scales use 1.0 for the physical size.
#[derive(Clone, Copy, Debug)]
pub struct ResolutionInputs {
    /// Physical output width, px. 0 when no window has reported a size.
    pub output_width: u32,
    /// Physical output height, px.
    pub output_height: u32,
    /// OS backing scale. Non-finite or not above 0 is treated as 1.
    pub backing_scale: f32,
    /// Authored profile scale. 1.0 is not an explicit override.
    pub profile_scale: f32,
    /// The profile selected an upscale-quality mode.
    pub profile_upscale_mode: bool,
    /// Permille [`FrameQuality::from_profile`] already stored for the profile.
    pub profile_permille: u16,
    /// User scale. `Some` is explicit, including 1.0. Non-finite or not above 0 is unset.
    pub user_scale: Option<f32>,
    /// Agent scale. `Some` is explicit, including 1.0, and wins over `user_scale`.
    pub agent_scale: Option<f32>,
    /// The profile's anti-aliasing is temporal, so a backing-scale cut may reconstruct.
    pub temporal_aa: bool,
    /// The GPU is an Apple GPU in a Mac, so a tier's own scale yields to a smaller backing-scale
    /// cut.
    pub apple_mac: bool,
}

/// Whether `inputs` holds a quality tier's own scale that a Retina display on a Mac overrides.
/// Only the exact scales of Low and Medium count: any other value is the game's choice.
fn retina_overrides_tier_scale(inputs: &ResolutionInputs, backing: f32) -> bool {
    let scale = inputs.profile_scale;
    inputs.apple_mac
        && !inputs.profile_upscale_mode
        && [QualityTier::LOW_RENDER_SCALE, QualityTier::MEDIUM_RENDER_SCALE].contains(&scale)
        && retina_scale(scale, backing) < scale
}

/// The scale a frame should draw at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolutionDecision {
    /// Internal size in thousandths of the output (`1000` = physical).
    pub permille: u16,
    /// Why `permille` was chosen.
    pub reason: ResolutionReason,
    /// Turn temporal reconstruction on. True only for [`ResolutionReason::BackingScale`]
    /// when the profile already uses temporal anti-aliasing.
    pub reconstruct_taau: bool,
    /// Internal width, px. 0 when the output width is 0.
    pub internal_width: u32,
    /// Internal height, px. 0 when the output height is 0.
    pub internal_height: u32,
    /// Linear scale (`permille` / 1000).
    pub scale: f32,
    /// Backing scale the decision used (1 when none applied).
    pub backing_scale: f32,
}

/// User and agent scales, and a backing scale for a draw that has no window.
///
/// Absent fields are not overrides. The renderer reads this every frame.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct ResolutionScaleOverrides {
    /// User scale. `Some(1.0)` stays at the physical size on a Retina window.
    pub user: Option<f32>,
    /// Agent scale. Wins over `user`. `None` clears an earlier agent scale.
    pub agent: Option<f32>,
    /// Backing scale when the process has no window (an offscreen measurement).
    /// `Some` replaces the window's scale for the decision.
    pub backing_scale: Option<f32>,
}

/// Settled probes traced per frame (ADR-16455).
///
/// `None` uses the Apple-GPU hint on an Apple adapter and the authored cadence elsewhere.
/// `Some(0)` keeps the authored cadence on every adapter. `Some(n)` caps settled probes
/// at `n` on every adapter.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeUpdateBudget {
    /// See the struct docs.
    pub probes_per_frame: Option<u32>,
}

/// The decision from the last policy sync, for telemetry and `render.get_profile`.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct EffectiveResolution {
    /// Physical output width, px.
    pub output_width: u32,
    /// Physical output height, px.
    pub output_height: u32,
    /// Internal width, px.
    pub internal_width: u32,
    /// Internal height, px.
    pub internal_height: u32,
    /// Linear scale.
    pub scale: f32,
    /// Thousandths of the output.
    pub permille: u16,
    /// Why `permille` was chosen.
    pub reason: ResolutionReason,
    /// Backing scale used for the decision.
    pub backing_scale: f32,
    /// The frame reconstructs with temporal anti-aliasing because of the backing scale.
    pub reconstruct_taau: bool,
}

impl Default for EffectiveResolution {
    fn default() -> Self {
        Self {
            output_width: 0,
            output_height: 0,
            internal_width: 0,
            internal_height: 0,
            scale: 1.0,
            permille: 1000,
            reason: ResolutionReason::Native,
            backing_scale: 1.0,
            reconstruct_taau: false,
        }
    }
}

impl From<ResolutionDecision> for EffectiveResolution {
    fn from(decision: ResolutionDecision) -> Self {
        Self {
            output_width: 0,
            output_height: 0,
            internal_width: decision.internal_width,
            internal_height: decision.internal_height,
            scale: decision.scale,
            permille: decision.permille,
            reason: decision.reason,
            backing_scale: decision.backing_scale,
            reconstruct_taau: decision.reconstruct_taau,
        }
    }
}

/// Decides the internal scale (ADR-16436).
#[must_use]
pub fn decide(inputs: ResolutionInputs) -> ResolutionDecision {
    let (width, height) = (inputs.output_width, inputs.output_height);
    let backing = finite_positive(inputs.backing_scale).unwrap_or(1.0);
    if let Some(scale) = explicit_scale(inputs.agent_scale, 0.05) {
        return finish(width, height, scale, ResolutionReason::Agent, false, backing);
    }
    if let Some(scale) = explicit_scale(inputs.user_scale, 0.25) {
        return finish(width, height, scale, ResolutionReason::User, false, backing);
    }
    let explicit_profile =
        inputs.profile_upscale_mode || (inputs.profile_scale.is_finite() && inputs.profile_scale < 1.0);
    if explicit_profile && !retina_overrides_tier_scale(&inputs, backing) {
        let permille = inputs.profile_permille.clamp(50, 1000);
        let scale = f32::from(permille) / 1000.0;
        let (internal_width, internal_height) = internal_size(width, height, scale);
        return ResolutionDecision {
            permille,
            reason: ResolutionReason::Profile,
            reconstruct_taau: false,
            internal_width,
            internal_height,
            scale,
            backing_scale: backing,
        };
    }
    if backing > 1.0 {
        let scale = (1.0 / backing).clamp(0.05, 1.0);
        return finish(
            width,
            height,
            scale,
            ResolutionReason::BackingScale,
            inputs.temporal_aa,
            backing,
        );
    }
    let permille = inputs.profile_permille.clamp(50, 1000);
    let scale = f32::from(permille) / 1000.0;
    let (internal_width, internal_height) = internal_size(width, height, scale);
    ResolutionDecision {
        permille,
        reason: ResolutionReason::Native,
        reconstruct_taau: false,
        internal_width,
        internal_height,
        scale,
        backing_scale: backing,
    }
}

fn finish(
    width: u32,
    height: u32,
    scale: f32,
    reason: ResolutionReason,
    reconstruct_taau: bool,
    backing: f32,
) -> ResolutionDecision {
    let permille = permille_of(scale);
    let scale = f32::from(permille) / 1000.0;
    let (internal_width, internal_height) = internal_size(width, height, scale);
    ResolutionDecision {
        permille,
        reason,
        reconstruct_taau,
        internal_width,
        internal_height,
        scale,
        backing_scale: backing,
    }
}

fn permille_of(scale: f32) -> u16 {
    let clamped = scale.clamp(0.05, 1.0);
    let permille = (clamped * 1000.0).round();
    u16::try_from(permille as u32).unwrap_or(1000).clamp(50, 1000)
}

fn explicit_scale(scale: Option<f32>, min: f32) -> Option<f32> {
    scale
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(|value| value.clamp(min, 1.0))
}

fn finite_positive(scale: f32) -> Option<f32> {
    (scale.is_finite() && scale > 0.0).then_some(scale)
}

fn internal_size(width: u32, height: u32, scale: f32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let w = ((width as f32) * scale).round().max(1.0) as u32;
    let h = ((height as f32) * scale).round().max(1.0) as u32;
    (w, h)
}

/// Writes `decision` onto `quality`.
///
/// Every reason stores its permille, so a frame that returns to the physical size
/// replaces an earlier backing-scale cut. Temporal reconstruction turns on only when
/// `reconstruct_taau` is set.
pub fn apply_decision(quality: &mut FrameQuality, decision: &ResolutionDecision) {
    quality.render_scale_permille = decision.permille;
    if decision.reconstruct_taau {
        quality.taau = true;
    }
}

/// Primary window, plus resize and scale-factor messages since the last read.
///
/// One system parameter, so [`sync_resolution_policy`] stays under the argument limit.
#[derive(SystemParam)]
pub struct ResolutionWindow<'w, 's> {
    windows: Query<'w, 's, (Entity, &'static Window), With<PrimaryWindow>>,
    resized: Option<Res<'w, Messages<WindowResized>>>,
    resize_cursor: Local<'s, MessageCursor<WindowResized>>,
    scaled: Option<Res<'w, Messages<WindowScaleFactorChanged>>>,
    scale_cursor: Local<'s, MessageCursor<WindowScaleFactorChanged>>,
}

/// `Render`, before `extract_frame`: read the primary window and the overrides.
pub fn sync_resolution_policy(
    mut effective: ResMut<EffectiveResolution>,
    settings: Option<Res<RenderSettings>>,
    overrides: Option<Res<ResolutionScaleOverrides>>,
    apple: Option<Res<LiveAppleGpu>>,
    mut window: ResolutionWindow,
) {
    let settings = settings.map_or_else(RenderSettings::default, |s| s.clone());
    let quality = settings.quality();
    let overrides = overrides.map_or_else(ResolutionScaleOverrides::default, |o| *o);
    let mut output = (0u32, 0u32);
    let mut window_scale = 1.0f32;
    if let Some((entity, primary)) = window.windows.iter().next() {
        output = primary.physical_size;
        window_scale = primary.scale_factor as f32;
        if let Some(messages) = window.resized.as_deref() {
            for event in window.resize_cursor.read(messages) {
                if event.window == entity {
                    output = (event.width, event.height);
                }
            }
        }
        if let Some(messages) = window.scaled.as_deref() {
            for event in window.scale_cursor.read(messages) {
                if event.window == entity {
                    window_scale = event.scale_factor as f32;
                }
            }
        }
    }
    let backing = finite_positive(overrides.backing_scale.unwrap_or(window_scale)).unwrap_or(1.0);
    let decision = decide(ResolutionInputs {
        output_width: output.0,
        output_height: output.1,
        backing_scale: backing,
        profile_scale: settings.profile.render_scale,
        profile_upscale_mode: settings.profile.upscale_quality.is_some(),
        profile_permille: quality.render_scale_permille,
        user_scale: overrides.user,
        agent_scale: overrides.agent,
        temporal_aa: matches!(settings.profile.anti_aliasing, AntiAliasing::Taa),
        apple_mac: apple.is_some_and(|live| live.0.is_some()),
    });
    *effective = EffectiveResolution {
        output_width: output.0,
        output_height: output.1,
        ..EffectiveResolution::from(decision)
    };
}

/// `Render`, after `extract_frame` and before the dynamic-resolution governor.
pub fn apply_resolution_policy(
    effective: Option<Res<EffectiveResolution>>,
    budget: Option<Res<ProbeUpdateBudget>>,
    mut extracted: ResMut<ExtractedFrame>,
) {
    if let Some(effective) = effective.as_deref() {
        let decision = ResolutionDecision {
            permille: effective.permille,
            reason: effective.reason,
            reconstruct_taau: effective.reconstruct_taau,
            internal_width: effective.internal_width,
            internal_height: effective.internal_height,
            scale: effective.scale,
            backing_scale: effective.backing_scale,
        };
        apply_decision(&mut extracted.quality, &decision);
        extracted.resolution_reason = effective.reason;
    }
    extracted.probe_updates_per_frame = budget.and_then(|budget| budget.probes_per_frame);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RenderProfilePreset;

    fn desktop_high() -> ResolutionInputs {
        let settings = RenderSettings::from_profile(RenderProfilePreset::DesktopHigh);
        let quality = settings.quality();
        ResolutionInputs {
            output_width: 2560,
            output_height: 1440,
            backing_scale: 1.0,
            profile_scale: settings.profile.render_scale,
            profile_upscale_mode: false,
            profile_permille: quality.render_scale_permille,
            user_scale: None,
            agent_scale: None,
            temporal_aa: true,
            apple_mac: false,
        }
    }

    fn tier(tier: QualityTier) -> ResolutionInputs {
        let mut settings = RenderSettings::default();
        tier.apply(&mut settings);
        ResolutionInputs {
            backing_scale: 2.0,
            profile_scale: settings.profile.render_scale,
            profile_upscale_mode: settings.profile.upscale_quality.is_some(),
            profile_permille: settings.quality().render_scale_permille,
            temporal_aa: matches!(settings.profile.anti_aliasing, AntiAliasing::Taa),
            ..desktop_high()
        }
    }

    #[test]
    fn a_mac_retina_display_overrides_the_low_and_medium_scales() {
        for (name, permille, temporal) in [(QualityTier::Low, 750, false), (QualityTier::Medium, 670, true)] {
            let other_gpu = decide(tier(name));
            assert_eq!(other_gpu.reason, ResolutionReason::Profile, "{name}");
            assert_eq!(other_gpu.permille, permille, "{name}");

            let mac = ResolutionInputs {
                apple_mac: true,
                ..tier(name)
            };
            let retina = decide(mac);
            assert_eq!(retina.reason, ResolutionReason::BackingScale, "{name}");
            assert_eq!(retina.permille, 500, "{name}");
            assert_eq!(retina.reconstruct_taau, temporal, "{name}");

            let mut plain_display = mac;
            plain_display.backing_scale = 1.0;
            assert_eq!(decide(plain_display).permille, permille, "{name}");
            let mut user = mac;
            user.user_scale = Some(0.9);
            assert_eq!(decide(user).permille, 900, "{name}");
        }
    }

    #[test]
    fn a_mac_keeps_smaller_and_game_authored_scales() {
        let very_low = ResolutionInputs {
            apple_mac: true,
            ..tier(QualityTier::VeryLow)
        };
        assert_eq!(decide(very_low).reason, ResolutionReason::Profile);
        assert_eq!(decide(very_low).permille, 333);

        let mut game = ResolutionInputs {
            apple_mac: true,
            ..tier(QualityTier::High)
        };
        assert_eq!(decide(game).permille, 500);
        game.profile_scale = 0.8;
        game.profile_permille = 800;
        assert_eq!(decide(game).permille, 800);

        let mut mode = ResolutionInputs {
            apple_mac: true,
            ..tier(QualityTier::Medium)
        };
        mode.profile_upscale_mode = true;
        assert_eq!(decide(mode).reason, ResolutionReason::Profile);
    }

    #[test]
    fn the_named_tier_scales_are_the_ones_the_tiers_use() {
        assert_eq!(
            QualityTier::Low.profile().render_scale,
            QualityTier::LOW_RENDER_SCALE
        );
        assert_eq!(
            QualityTier::Medium.profile().render_scale,
            QualityTier::MEDIUM_RENDER_SCALE
        );
    }

    #[test]
    fn scale_one_keeps_the_physical_size() {
        let decision = decide(desktop_high());
        assert_eq!(decision.reason, ResolutionReason::Native);
        assert_eq!(decision.permille, 1000);
        assert_eq!((decision.internal_width, decision.internal_height), (2560, 1440));
        assert!(!decision.reconstruct_taau);
        assert_eq!(decision.reason.token(), "native");
    }

    #[test]
    fn returning_to_scale_one_restores_the_physical_permille() {
        let mut quality = FrameQuality::from_profile(
            &RenderSettings::from_profile(RenderProfilePreset::DesktopHigh).profile,
        );
        let mut half = desktop_high();
        half.backing_scale = 2.0;
        apply_decision(&mut quality, &decide(half));
        assert_eq!(quality.render_scale_permille, 500);
        apply_decision(&mut quality, &decide(desktop_high()));
        assert_eq!(quality.render_scale_permille, 1000);
        assert!(!decide(desktop_high()).reconstruct_taau);
    }

    #[test]
    fn scale_two_renders_half_the_physical_size() {
        let mut inputs = desktop_high();
        inputs.backing_scale = 2.0;
        let decision = decide(inputs);
        assert_eq!(decision.reason, ResolutionReason::BackingScale);
        assert_eq!(decision.permille, 500);
        assert_eq!((decision.internal_width, decision.internal_height), (1280, 720));
        assert!(decision.reconstruct_taau);
        assert_eq!(decision.reason.token(), "backing_scale");
    }

    #[test]
    fn an_explicit_profile_user_or_agent_scale_wins() {
        let mut profile = desktop_high();
        profile.backing_scale = 2.0;
        profile.profile_scale = 0.67;
        profile.profile_permille = 670;
        let decision = decide(profile);
        assert_eq!(decision.reason, ResolutionReason::Profile);
        assert_eq!(decision.permille, 670);
        assert!(!decision.reconstruct_taau);

        let mut user = desktop_high();
        user.backing_scale = 2.0;
        user.user_scale = Some(1.0);
        let decision = decide(user);
        assert_eq!(decision.reason, ResolutionReason::User);
        assert_eq!(decision.permille, 1000);
        assert_eq!((decision.internal_width, decision.internal_height), (2560, 1440));

        let mut agent = desktop_high();
        agent.backing_scale = 2.0;
        agent.user_scale = Some(0.5);
        agent.agent_scale = Some(0.8);
        let decision = decide(agent);
        assert_eq!(decision.reason, ResolutionReason::Agent);
        assert_eq!(decision.permille, 800);

        let mut mode = desktop_high();
        mode.backing_scale = 2.0;
        mode.profile_upscale_mode = true;
        mode.profile_permille = 670;
        let decision = decide(mode);
        assert_eq!(decision.reason, ResolutionReason::Profile);
        assert_eq!(decision.permille, 670);
    }

    #[test]
    fn a_non_temporal_profile_does_not_gain_taau() {
        let mut inputs = desktop_high();
        inputs.backing_scale = 2.0;
        inputs.temporal_aa = false;
        let decision = decide(inputs);
        assert_eq!(decision.permille, 500);
        assert!(!decision.reconstruct_taau);
        let mut quality = FrameQuality::from_profile(
            &RenderSettings::from_profile(RenderProfilePreset::DesktopLow).profile,
        );
        let before = quality.taau;
        apply_decision(&mut quality, &decision);
        assert_eq!(quality.render_scale_permille, 500);
        assert_eq!(quality.taau, before);
    }

    #[test]
    fn resize_and_scale_factor_events_update_the_decision() {
        let mut app = App::new();
        app.init_resource::<EffectiveResolution>()
            .init_resource::<ExtractedFrame>()
            .init_resource::<ResolutionScaleOverrides>()
            .insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh))
            .add_message::<WindowResized>()
            .add_message::<WindowScaleFactorChanged>()
            .add_systems(Render, (sync_resolution_policy, apply_resolution_policy).chain());
        let entity = app
            .world_mut()
            .spawn((
                Window {
                    physical_size: (2560, 1440),
                    scale_factor: 2.0,
                    ..Window::default()
                },
                PrimaryWindow,
            ))
            .id();
        app.world_mut().resource_mut::<ExtractedFrame>().quality = FrameQuality::from_profile(
            &RenderSettings::from_profile(RenderProfilePreset::DesktopHigh).profile,
        );
        app.update();
        let effective = *app.world().resource::<EffectiveResolution>();
        assert_eq!(effective.reason, ResolutionReason::BackingScale);
        assert_eq!(effective.permille, 500);
        assert_eq!((effective.internal_width, effective.internal_height), (1280, 720));
        assert_eq!(
            app.world()
                .resource::<ExtractedFrame>()
                .quality
                .render_scale_permille,
            500
        );
        assert!(app.world().resource::<ExtractedFrame>().quality.taau);

        app.world_mut().write_message(WindowResized {
            window: entity,
            width: 1920,
            height: 1080,
        });
        app.world_mut().write_message(WindowScaleFactorChanged {
            window: entity,
            scale_factor: 1.0,
        });
        app.update();
        let effective = *app.world().resource::<EffectiveResolution>();
        assert_eq!(effective.reason, ResolutionReason::Native);
        assert_eq!(effective.permille, 1000);
        assert_eq!((effective.output_width, effective.output_height), (1920, 1080));
        assert_eq!(
            (effective.internal_width, effective.internal_height),
            (1920, 1080)
        );
        assert_eq!(
            app.world()
                .resource::<ExtractedFrame>()
                .quality
                .render_scale_permille,
            1000
        );

        {
            let mut window = app.world_mut().get_mut::<Window>(entity).expect("window");
            window.physical_size = (1920, 1080);
            window.scale_factor = 2.0;
        }
        app.update();
        let effective = *app.world().resource::<EffectiveResolution>();
        assert_eq!(effective.reason, ResolutionReason::BackingScale);
        assert_eq!((effective.internal_width, effective.internal_height), (960, 540));

        app.world_mut().resource_mut::<ResolutionScaleOverrides>().user = Some(1.0);
        app.update();
        let effective = *app.world().resource::<EffectiveResolution>();
        assert_eq!(effective.reason, ResolutionReason::User);
        assert_eq!(effective.permille, 1000);

        {
            let mut overrides = app.world_mut().resource_mut::<ResolutionScaleOverrides>();
            overrides.user = Some(0.5);
            overrides.agent = Some(0.8);
        }
        app.update();
        let effective = *app.world().resource::<EffectiveResolution>();
        assert_eq!(effective.reason, ResolutionReason::Agent);
        assert_eq!(effective.permille, 800);
        assert_eq!(
            app.world()
                .resource::<ExtractedFrame>()
                .quality
                .render_scale_permille,
            800
        );
    }
}
