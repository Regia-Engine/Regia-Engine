// SPDX-License-Identifier: MPL-2.0
//! `render.get_shadow_filter` / `render.set_shadow_filter` (ADR-10976,
//! `book/agents/stochastic-soft-shadows.md`): the shadow filter mode of the active
//! [`RenderSettings`] profile, with stochastic PCSS (mode 5,
//! [`regia_render::StochasticShadows`]) as a runtime opt-in. Mode 5 is off in every preset, and
//! turning it on keeps the preset recognized (`RenderSettings::preset`).
//!
//! Errors are `F0003` without `RenderSettings`, and `F0002` with `data.reason`:
//! `shadow_filter_mode_unknown` (not an integer in 0..=5), `shadow_filter_mode_unavailable` (a
//! mode 0-4 this tier's kernel does not draw), `shadow_taps_out_of_range` (taps not an integer in
//! 1..=16) and `shadow_taps_need_mode_5` (taps with a mode other than 5). A refused call changes
//! nothing.

use regia_app::prelude::*;
use regia_render::forward_lite::ForwardLite;
use regia_render::{
    FrameQuality, RenderProfilePreset, RenderSettings, RuntimeRenderer, ShadowFilter, StochasticShadows,
};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

/// The fields `render.set_shadow_filter` takes.
const FIELDS: [&str; 3] = ["mode", "sun_taps", "local_taps"];

fn missing() -> RpcError {
    RpcError::not_found(
        "no RenderSettings resource in this app",
        "add regia_render's RenderPlugin (it inserts RenderSettings)",
    )
}

fn reason(reason: &str, message: &str, hint: &str) -> RpcError {
    let mut r = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = r.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    r
}

/// The mode the profile's own kernel draws: 0-2 the PCF rows, 3 PCSS-lite, 4 with the angular
/// sun penumbra (stochastic PCSS left out).
fn kernel_mode(settings: &RenderSettings) -> u32 {
    let mut quality = settings.quality();
    quality.stochastic_shadows = StochasticShadows::OFF;
    quality.shadow_filter_mode()
}

/// The forward tier the frame draws for `asked` (ADR-11672, ADR-11831): with a
/// [`RuntimeRenderer`], `FrameRenderer::frame_forward_tier`, which also draws the full shader
/// when a studio feature (ground plane, reflection capture, image-light view) is on; without one,
/// the adapter and `REGIA_FORWARD_LITE` alone.
fn resolved_forward_tier(world: &World, asked: ForwardLite) -> ForwardLite {
    match world.get_resource::<RuntimeRenderer>() {
        Some(renderer) => renderer.0.frame_forward_tier(asked),
        None => regia_render::forward_lite::frame_tier(asked, None),
    }
}

/// The preset row whose tap default `render.set_shadow_filter` uses when taps are omitted:
/// [`RenderSettings::preset`], or else the row the profile matches with `anti_aliasing` masked
/// (ADR-11831). Mode 5 runs only with temporal AA, and the Mobile rows ship without it, so turning
/// TAA on must not move a handheld profile to the desktop tap budget. The mask applies to this
/// default only; `preset()` still answers `None` for such a profile.
fn tap_default_row(settings: &RenderSettings) -> Option<RenderProfilePreset> {
    settings.preset().or_else(|| {
        RenderProfilePreset::ALL.into_iter().find(|&row| {
            let mut masked = settings.clone();
            masked.profile.anti_aliasing = RenderSettings::from_profile(row).profile.anti_aliasing;
            masked.preset() == Some(row)
        })
    })
}

/// The frame's mode on `tier` with temporal AA on (`taa`) or off.
fn mode_with_taa(quality: FrameQuality, taa: bool, tier: ForwardLite) -> u32 {
    FrameQuality { taau: taa, ..quality }.shadow_filter_mode_for_tier(tier)
}

fn state(settings: &RenderSettings, forward_tier: ForwardLite) -> Value {
    let quality = settings.quality();
    let stochastic = quality.stochastic_shadows;
    let (sun_taps, local_taps) = stochastic.taps();
    let (sun_per_pixel, local_per_pixel) = quality.shadow_taps_per_pixel_for_tier(forward_tier);
    json!({
        "mode": quality.shadow_filter_mode_for_tier(forward_tier),
        "taa_mode": mode_with_taa(quality, true, forward_tier),
        "still_mode": mode_with_taa(quality, false, forward_tier),
        "kernel_mode": kernel_mode(settings),
        "stochastic": stochastic.enabled,
        // Computed from the frame's resolved forward tier (adapter, REGIA_FORWARD_LITE, renderer
        // override and studio features; ADR-11672, ADR-11831): desktop previews of Mobile presets
        // and frames with a studio feature draw `lab_forward.wgsl`, while a tile GPU or forced
        // lite tier runs `forward_mobile.wgsl`'s fixed kernels.
        "stochastic_active": quality.stochastic_active_for_tier(forward_tier),
        "sun_taps": sun_taps,
        "local_taps": local_taps,
        "taps_per_pixel": { "sun": sun_per_pixel, "local": local_per_pixel },
    })
}

/// A whole number in `lo..=hi`, or `None` for anything else.
fn whole_in(value: &Value, lo: u64, hi: u64) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|f| f.fract() == 0.0 && *f >= 0.0)
                .map(|f| f as u64)
        })
        .filter(|n| (lo..=hi).contains(n))
}

/// Parsed `render.set_shadow_filter` params: the mode and the optional tap counts.
struct Request {
    mode: u32,
    sun_taps: Option<u8>,
    local_taps: Option<u8>,
}

fn params_of(params: &Value) -> Result<Request, RpcError> {
    let empty = Map::new();
    let object = match params {
        Value::Object(object) => object,
        Value::Null => &empty,
        _ => return Err(RpcError::invalid_params("params must be an object")),
    };
    if let Some(unknown) = object.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(RpcError::invalid_params(format!(
            "unknown field `{unknown}`: the fields are mode, sun_taps and local_taps"
        )));
    }
    let mode = object
        .get("mode")
        .ok_or_else(|| RpcError::invalid_params("pass `mode` (0..=5; 5 is stochastic PCSS)"))?;
    let mode = whole_in(mode, 0, 5).ok_or_else(|| {
        reason(
            "shadow_filter_mode_unknown",
            "mode must be a whole number in 0..=5",
            "5 is stochastic PCSS; 0-4 go back to the tier's own kernel",
        )
    })? as u32;
    let taps = |name: &str| -> Result<Option<u8>, RpcError> {
        object
            .get(name)
            .map(|v| {
                whole_in(v, 1, u64::from(StochasticShadows::MAX_TAPS))
                    .map(|n| n as u8)
                    .ok_or_else(|| {
                        reason(
                            "shadow_taps_out_of_range",
                            &format!("`{name}` must be a whole number in 1..=16"),
                            "omit it for the tier's default (8 on desktop, 4 on Deck and mobile)",
                        )
                    })
            })
            .transpose()
    };
    let (sun_taps, local_taps) = (taps("sun_taps")?, taps("local_taps")?);
    if mode != 5 && (sun_taps.is_some() || local_taps.is_some()) {
        return Err(reason(
            "shadow_taps_need_mode_5",
            "sun_taps and local_taps set stochastic PCSS's tap counts",
            "pass them with mode 5",
        ));
    }
    Ok(Request {
        mode,
        sun_taps,
        local_taps,
    })
}

/// `render.get_shadow_filter`.
#[doc(hidden)]
pub fn get(world: &World) -> Result<Value, RpcError> {
    let settings = world.get_resource::<RenderSettings>().ok_or_else(missing)?;
    let forward_tier = resolved_forward_tier(world, settings.quality().forward_lite);
    Ok(state(settings, forward_tier))
}

/// `render.set_shadow_filter { mode, sun_taps?, local_taps? }`: mode 5 turns stochastic PCSS on
/// (the taps default to the preset row's: 4 per stage on Deck and mobile, 8 elsewhere, with the
/// profile's anti-aliasing ignored when finding the row, ADR-11831), 3 and 4 turn
/// it off on a PCSS-lite tier (4 with the angular sun penumbra), and 0-2 turn it off on the tier
/// whose kernel that mode is. Returns the state before and after.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let request = params_of(params)?;
    let asked = world
        .get_resource::<RenderSettings>()
        .ok_or_else(missing)?
        .quality()
        .forward_lite;
    // This call changes only the shadow filter, never the profile's forward tier, so the tier
    // resolved here holds for the state after it too.
    let forward_tier = resolved_forward_tier(world, asked);
    let mut settings = world.get_resource_mut::<RenderSettings>().ok_or_else(missing)?;
    let before = state(&settings, forward_tier);
    match request.mode {
        5 => {
            let defaults = tap_default_row(&settings).map_or(
                StochasticShadows::for_preset(RenderProfilePreset::DesktopHigh),
                StochasticShadows::for_preset,
            );
            settings.profile.stochastic_shadows = StochasticShadows {
                enabled: true,
                sun_taps: request.sun_taps.unwrap_or(defaults.sun_taps),
                local_taps: request.local_taps.unwrap_or(defaults.local_taps),
            };
        }
        mode => {
            let pcss = settings.profile.shadow_filter == ShadowFilter::PcssLite;
            let available = match mode {
                3 | 4 => pcss,
                _ => {
                    let mut kernel_only = settings.profile.clone();
                    kernel_only.angular_sun_penumbra = false;
                    kernel_only.stochastic_shadows = StochasticShadows::OFF;
                    FrameQuality::from_profile(&kernel_only).shadow_filter_mode() == mode
                }
            };
            if !available {
                return Err(reason(
                    "shadow_filter_mode_unavailable",
                    &format!(
                        "this tier's kernel draws mode {}; modes 0-2 are the preset's PCF rows and 3-4 need PCSS-lite",
                        kernel_mode(&settings)
                    ),
                    "pass the tier's own mode, or 5 for stochastic PCSS on any tier",
                ));
            }
            settings.profile.stochastic_shadows = StochasticShadows::OFF;
            if pcss {
                settings.profile.angular_sun_penumbra = mode == 4;
            }
        }
    }
    let after = state(&settings, forward_tier);
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Restores the process-global `forward_lite` adapter flag after a test.
    struct RestoreAdapter(bool);

    impl Drop for RestoreAdapter {
        fn drop(&mut self) {
            let _ = regia_render::forward_lite::set_recorded_adapter(self.0);
        }
    }

    fn world(preset: RenderProfilePreset) -> World {
        let mut world = World::new();
        world.insert_resource(RenderSettings::from_profile(preset));
        world
    }

    fn reason_of(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn mode_5_is_opt_in_counts_its_taps_and_keeps_the_preset() {
        let _guard = crate::forward_lite::tests::lock_env();
        let mut world = world(RenderProfilePreset::DesktopHigh);
        let got = get(&world).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(got["mode"], 3);
        assert_eq!(got["stochastic"], false);
        assert_eq!(got["taps_per_pixel"]["sun"], 28);
        let out = set(&mut world, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 5);
        assert_eq!(out["after"]["still_mode"], 4);
        assert_eq!(out["after"]["kernel_mode"], 3);
        assert_eq!(out["after"]["stochastic_active"], true);
        assert_eq!(out["after"]["sun_taps"], 8);
        // In the 6-8 texel blend band the sun runs mode 4's 12 search + 16 filter taps plus
        // 8 + 8 stochastic taps (ADR-11322, ADR-11672): 44 at worst.
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 44);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 16);
        let settings = world.resource::<RenderSettings>();
        assert_eq!(settings.preset(), Some(RenderProfilePreset::DesktopHigh));
        let out = set(&mut world, &json!({ "mode": 5, "sun_taps": 4, "local_taps": 12 }))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 12 + 16 + 2 * 4);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 24);
        let out = set(&mut world, &json!({ "mode": 5, "sun_taps": 16 }))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 12 + 16 + 2 * 16);
        let out = set(&mut world, &json!({ "mode": 4 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 4);
        assert_eq!(out["after"]["stochastic"], false);
        let out = set(&mut world, &json!({ "mode": 3 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 3);
        assert_eq!(
            world.resource::<RenderSettings>().profile,
            RenderSettings::from_profile(RenderProfilePreset::DesktopHigh).profile
        );
    }

    #[test]
    fn mobile_stores_mode_5_but_its_lite_shader_does_not_run_it() {
        use regia_render::AntiAliasing;

        let _guard = crate::forward_lite::tests::lock_env();
        let prev_env = regia_render::forward_lite::set_recorded_env(None);
        let _restore_env = crate::forward_lite::tests::RestoreEnv(prev_env);
        let prev_adapter = regia_render::forward_lite::set_recorded_adapter(true);
        let _restore_adapter = RestoreAdapter(prev_adapter);

        // On a tile GPU adapter (`adapter_takes_lite == true`), stock Mobile High takes 4 taps
        // per stage and draws `forward_mobile.wgsl` (`FORWARD_LITE_HIGH`, mode 1: 4 sun compares,
        // 1 local compare), never mode 4 or 5 — both with stock SMAA and after enabling TAA.
        let mut mobile_high = world(RenderProfilePreset::MobileHigh);
        let out = set(&mut mobile_high, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 1);
        assert_eq!(out["after"]["taa_mode"], 1);
        assert_eq!(out["after"]["still_mode"], 1);
        assert_eq!(out["after"]["stochastic"], true);
        assert_eq!(out["after"]["sun_taps"], 4);
        assert_eq!(out["after"]["stochastic_active"], false);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 4, "local": 1 }));

        mobile_high.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
        let lite_taa = get(&mobile_high).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(lite_taa["mode"], 1);
        assert_eq!(lite_taa["taa_mode"], 1);
        assert_eq!(lite_taa["still_mode"], 1);
        assert_eq!(lite_taa["stochastic"], true);
        assert_eq!(lite_taa["sun_taps"], 4);
        assert_eq!(lite_taa["stochastic_active"], false);
        assert_eq!(lite_taa["taps_per_pixel"], json!({ "sun": 4, "local": 1 }));

        // On the same tile GPU adapter, Mobile Low with TAA on draws `FORWARD_LITE_LOW` (mode 0:
        // 1 sun compare, no local shadows).
        let mut mobile_low = world(RenderProfilePreset::MobileLow);
        mobile_low.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
        let out = set(&mut mobile_low, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 0);
        assert_eq!(out["after"]["taa_mode"], 0);
        assert_eq!(out["after"]["still_mode"], 0);
        assert_eq!(out["after"]["stochastic"], true);
        assert_eq!(out["after"]["stochastic_active"], false);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 1, "local": 0 }));

        // Switching to a desktop adapter (`adapter_takes_lite == false`) previews Mobile High on
        // `lab_forward.wgsl`, where TAA + mode 5 is active (4 sun/local taps -> 12+16+8 = 36).
        let _ = regia_render::forward_lite::set_recorded_adapter(false);
        let preview = get(&mobile_high).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(preview["mode"], 5);
        assert_eq!(preview["taa_mode"], 5);
        assert_eq!(preview["still_mode"], 4);
        assert_eq!(preview["stochastic"], true);
        assert_eq!(preview["stochastic_active"], true);
        assert_eq!(preview["taps_per_pixel"], json!({ "sun": 36, "local": 8 }));
    }

    #[test]
    fn deck_takes_four_taps_and_its_own_pcf_mode_back() {
        let _guard = crate::forward_lite::tests::lock_env();
        let mut world = world(RenderProfilePreset::Deck);
        assert_eq!(get(&world).unwrap_or_else(|error| panic!("{error:?}"))["mode"], 2);
        let out = set(&mut world, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 5);
        assert_eq!(out["after"]["sun_taps"], 4);
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 36);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 8);
        assert_eq!(
            world.resource::<RenderSettings>().preset(),
            Some(RenderProfilePreset::Deck)
        );
        let e = set(&mut world, &json!({ "mode": 3 })).expect_err("no PCSS-lite on Deck");
        assert_eq!(reason_of(&e).as_deref(), Some("shadow_filter_mode_unavailable"));
        assert_eq!(
            get(&world).unwrap_or_else(|error| panic!("{error:?}"))["mode"],
            5,
            "a refused call changes nothing"
        );
        let out = set(&mut world, &json!({ "mode": 2 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 2);
    }

    #[test]
    fn tap_boundaries_round_trip_and_refusals_preserve_custom_state() {
        let _guard = crate::forward_lite::tests::lock_env();
        let mut world = world(RenderProfilePreset::DesktopHigh);
        let out = set(
            &mut world,
            &json!({ "mode": 5.0, "sun_taps": 1.0, "local_taps": 16 }),
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["sun_taps"], 1);
        assert_eq!(out["after"]["local_taps"], 16);
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 30);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 32);
        let before = world.resource::<RenderSettings>().profile.clone();
        for bad in [
            json!({ "mode": 5, "sun_taps": 1.5 }),
            json!({ "mode": 5, "local_taps": -1 }),
            json!({ "mode": 5, "sun_taps": true }),
            json!({ "mode": 5, "local_taps": null }),
            json!({ "mode": 5, "sun_taps": 1e40 }),
            json!({ "mode": 2 }),
            json!({ "mode": 4, "local_taps": 16 }),
        ] {
            assert!(set(&mut world, &bad).is_err(), "{bad}");
            assert_eq!(world.resource::<RenderSettings>().profile, before, "{bad}");
        }
    }

    #[test]
    fn public_dispatch_round_trips_budgets_and_refuses_atomically() {
        let _guard = crate::forward_lite::tests::lock_env();
        fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
            match crate::call_local(world, method, params, Some("shadow-filter-test")) {
                crate::LocalReply::Done(result) => result,
                crate::LocalReply::Pending(_) => panic!("{method} must answer immediately"),
            }
        }
        let mut world = world(RenderProfilePreset::DesktopHigh);
        // Authored dispatcher calls stamp their in-memory provenance with this fixed frame.
        world.insert_resource(Time::default());
        let initial = call(&mut world, "render.get_shadow_filter", json!({}))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(initial["stochastic"], false);
        let changed = call(
            &mut world,
            "render.set_shadow_filter",
            json!({ "mode": 5, "sun_taps": 1, "local_taps": 16 }),
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(changed["before"], initial);
        assert_eq!(
            changed["after"]["taps_per_pixel"],
            json!({ "sun": 30, "local": 32 })
        );
        assert_eq!(changed["after"]["still_mode"], 4);
        let error = call(
            &mut world,
            "render.set_shadow_filter",
            json!({ "mode": 4, "sun_taps": 2 }),
        )
        .expect_err("tap budgets require mode 5 through the dispatcher too");
        assert_eq!(reason_of(&error).as_deref(), Some("shadow_taps_need_mode_5"));
        let after = call(&mut world, "render.get_shadow_filter", json!({}))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(after, changed["after"]);
        assert_eq!(
            world.resource::<RenderSettings>().preset(),
            Some(RenderProfilePreset::DesktopHigh)
        );
    }

    #[test]
    fn bad_params_are_refused_and_change_nothing() {
        let _guard = crate::forward_lite::tests::lock_env();
        let mut world = world(RenderProfilePreset::DesktopUltra);
        for (bad, why) in [
            (json!({ "mode": 6 }), Some("shadow_filter_mode_unknown")),
            (json!({ "mode": -1 }), Some("shadow_filter_mode_unknown")),
            (json!({ "mode": 2.5 }), Some("shadow_filter_mode_unknown")),
            (json!({ "mode": "5" }), Some("shadow_filter_mode_unknown")),
            (
                json!({ "mode": 5, "sun_taps": 0 }),
                Some("shadow_taps_out_of_range"),
            ),
            (
                json!({ "mode": 5, "local_taps": 17 }),
                Some("shadow_taps_out_of_range"),
            ),
            (
                json!({ "mode": 4, "sun_taps": 8 }),
                Some("shadow_taps_need_mode_5"),
            ),
            (json!({ "mode": 1 }), Some("shadow_filter_mode_unavailable")),
            (json!({}), None),
            (json!([5]), None),
            (json!({ "mode": 5, "radius": 2 }), None),
        ] {
            let error = set(&mut world, &bad).expect_err("refused");
            assert_eq!(error.code, INVALID_PARAMS, "{bad}");
            assert_eq!(reason_of(&error).as_deref(), why, "{bad}");
        }
        assert_eq!(
            get(&world).unwrap_or_else(|error| panic!("{error:?}"))["stochastic"],
            false
        );
        let mut empty = World::new();
        assert!(get(&empty).is_err());
        assert!(set(&mut empty, &json!({ "mode": 5 })).is_err());
    }

    #[test]
    fn sun_tap_counter_counts_the_hybrid_blend_band() {
        let _guard = crate::forward_lite::tests::lock_env();
        let mut world = world(RenderProfilePreset::DesktopHigh);
        let out = set(&mut world, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 44);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 16);

        let mut budget_world = world_with_budget(RenderProfilePreset::DesktopHigh);
        let out = set(&mut budget_world, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["taps_per_pixel"]["sun"], 30);
        assert_eq!(out["after"]["taps_per_pixel"]["local"], 16);
    }

    fn world_with_budget(preset: RenderProfilePreset) -> World {
        let mut settings = RenderSettings::from_profile(preset);
        settings.profile.render_scale = 0.67;
        settings.profile.csm_resolution = 2048;
        let mut world = World::new();
        world.insert_resource(settings);
        world
    }

    #[test]
    fn mode_and_stochastic_active_match_resolved_forward_tier() {
        use regia_render::{AntiAliasing, FrameRenderer};

        let _guard = crate::forward_lite::tests::lock_env();
        let prev_env = regia_render::forward_lite::set_recorded_env(None);
        let _restore = crate::forward_lite::tests::RestoreEnv(prev_env);
        let prev_adapter = regia_render::forward_lite::set_recorded_adapter(false);
        let _restore_adapter = RestoreAdapter(prev_adapter);

        // Desktop preview of Mobile High with TAA on: desktop adapters resolve ForwardLite::Off,
        // so `lab_forward.wgsl` runs mode 5. Turning TAA on is what makes mode 5 run on a Mobile
        // row, so it keeps the handheld 4 taps per stage (ADR-11831): sun 12+16+8 = 36, local 8.
        let mut desktop_preview = world(RenderProfilePreset::MobileHigh);
        desktop_preview.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        desktop_preview
            .resource_mut::<RenderSettings>()
            .profile
            .anti_aliasing = AntiAliasing::Taa;
        let out =
            set(&mut desktop_preview, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 5);
        assert_eq!(out["after"]["taa_mode"], 5);
        assert_eq!(out["after"]["still_mode"], 4);
        assert_eq!(out["after"]["stochastic"], true);
        assert_eq!(out["after"]["stochastic_active"], true);
        assert_eq!(out["after"]["sun_taps"], 4);
        assert_eq!(out["after"]["local_taps"], 4);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 36, "local": 8 }));

        // Desktop preview of stock Mobile High (SMAA, no TAA): `lab_forward.wgsl` falls back to
        // mode 4.
        let mut desktop_smaa = world(RenderProfilePreset::MobileHigh);
        desktop_smaa.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        let out = set(&mut desktop_smaa, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 4);
        assert_eq!(out["after"]["taa_mode"], 5);
        assert_eq!(out["after"]["still_mode"], 4);
        assert_eq!(out["after"]["stochastic"], true);
        assert_eq!(out["after"]["stochastic_active"], false);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 28, "local": 28 }));

        // Resolved ForwardLite::High (renderer override): `forward_mobile.wgsl` draws four
        // bilinear compares on the sun (mode 1) and one compare on local shadows, even with TAA
        // and mode 5 requested.
        desktop_preview
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_forward_lite(Some(ForwardLite::High));
        let lite_high = get(&desktop_preview).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(lite_high["mode"], 1);
        assert_eq!(lite_high["taa_mode"], 1);
        assert_eq!(lite_high["still_mode"], 1);
        assert_eq!(lite_high["stochastic"], true);
        assert_eq!(lite_high["stochastic_active"], false);
        assert_eq!(lite_high["taps_per_pixel"], json!({ "sun": 4, "local": 1 }));

        // Resolved ForwardLite::Low: `forward_mobile.wgsl` draws one hardware compare on the sun
        // (mode 0) and no local shadows.
        let mut lite_low = world(RenderProfilePreset::MobileLow);
        let mut renderer = FrameRenderer::new();
        renderer.set_forward_lite(Some(ForwardLite::Low));
        lite_low.insert_resource(RuntimeRenderer(renderer));
        lite_low.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
        let out = set(&mut lite_low, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 0);
        assert_eq!(out["after"]["taa_mode"], 0);
        assert_eq!(out["after"]["still_mode"], 0);
        assert_eq!(out["after"]["stochastic"], true);
        assert_eq!(out["after"]["stochastic_active"], false);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 1, "local": 0 }));

        // REGIA_FORWARD_LITE=high takes effect without a renderer override, and an explicit
        // renderer override of Off beats it.
        let _ = regia_render::forward_lite::set_recorded_env(Some(ForwardLite::High));
        desktop_preview
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_forward_lite(None);
        let env_high = get(&desktop_preview).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(env_high["mode"], 1);
        assert_eq!(env_high["stochastic_active"], false);
        assert_eq!(env_high["taps_per_pixel"], json!({ "sun": 4, "local": 1 }));

        desktop_preview
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_forward_lite(Some(ForwardLite::Off));
        let renderer_off = get(&desktop_preview).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(renderer_off["mode"], 5);
        assert_eq!(renderer_off["stochastic_active"], true);
        assert_eq!(renderer_off["taps_per_pixel"], json!({ "sun": 36, "local": 8 }));
    }

    /// ADR-11831: a Mobile or Deck row runs mode 5 only once its
    /// `anti_aliasing` is TAA, and that edit alone makes `RenderSettings::preset` answer `None`.
    /// Omitted taps must still take the handheld 4 per stage, not the desktop 8.
    #[test]
    fn mobile_tap_default_follows_the_tier_when_taa_is_set_first() {
        use regia_render::AntiAliasing;

        let _guard = crate::forward_lite::tests::lock_env();
        let prev_env = regia_render::forward_lite::set_recorded_env(None);
        let _restore_env = crate::forward_lite::tests::RestoreEnv(prev_env);
        let prev_adapter = regia_render::forward_lite::set_recorded_adapter(false);
        let _restore_adapter = RestoreAdapter(prev_adapter);

        for preset in [RenderProfilePreset::MobileHigh, RenderProfilePreset::MobileLow] {
            let mut world = world(preset);
            world.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
            assert_eq!(world.resource::<RenderSettings>().preset(), None, "{preset:?}");
            let out = set(&mut world, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(out["after"]["sun_taps"], 4, "{preset:?}");
            assert_eq!(out["after"]["local_taps"], 4, "{preset:?}");
        }

        // The desktop preview of Mobile High draws mode 5 in `lab_forward.wgsl`: the handheld
        // budget, 12 + 16 + 2 * 4 = 36 sun and 2 * 4 = 8 local taps.
        let mut mobile_high = world(RenderProfilePreset::MobileHigh);
        mobile_high.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
        let out = set(&mut mobile_high, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["stochastic_active"], true);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 36, "local": 8 }));

        // Deck with another AA keeps 4; a desktop row with another AA keeps 8.
        let mut deck = world(RenderProfilePreset::Deck);
        deck.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Smaa;
        let out = set(&mut deck, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["sun_taps"], 4);
        let mut desktop = world(RenderProfilePreset::DesktopHigh);
        desktop.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Smaa;
        let out = set(&mut desktop, &json!({ "mode": 5 })).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["sun_taps"], 8);
        // The AA edit is masked for the tap default only: the profile stays custom.
        assert_eq!(desktop.resource::<RenderSettings>().preset(), None);
    }

    /// ADR-11831: a studio feature (here the image-light debug view)
    /// makes the frame draw `lab_forward.wgsl` on any lite tier (`FrameRenderer::frame_forward_tier`),
    /// so `render.get_shadow_filter` must report that shader's mode 5, not the lite kernel.
    #[test]
    fn studio_feature_forces_the_full_shader_in_the_shadow_filter_report() {
        use regia_render::{AntiAliasing, DebugViewMode, FrameRenderer};

        let _guard = crate::forward_lite::tests::lock_env();
        let prev_env = regia_render::forward_lite::set_recorded_env(None);
        let _restore_env = crate::forward_lite::tests::RestoreEnv(prev_env);
        let prev_adapter = regia_render::forward_lite::set_recorded_adapter(true);
        let _restore_adapter = RestoreAdapter(prev_adapter);

        // A tile GPU adapter: Mobile High with TAA on draws `forward_mobile.wgsl` (mode 1).
        let mut world = world(RenderProfilePreset::MobileHigh);
        world.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        world.resource_mut::<RenderSettings>().profile.anti_aliasing = AntiAliasing::Taa;
        let out = set(&mut world, &json!({ "mode": 5, "sun_taps": 4, "local_taps": 4 }))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["after"]["mode"], 1);
        assert_eq!(out["after"]["stochastic_active"], false);
        assert_eq!(out["after"]["taps_per_pixel"], json!({ "sun": 4, "local": 1 }));

        // The image-light debug view is a studio feature: the frame draws the full shader.
        for forced in [None, Some(ForwardLite::High)] {
            {
                let mut renderer = world.resource_mut::<RuntimeRenderer>();
                renderer.0.set_forward_lite(forced);
                renderer.0.set_image_light_view(DebugViewMode::ImageLight);
            }
            let forward =
                crate::forward_lite::get_forward_lite(&world).unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(forward["tier"], "off", "{forced:?}");
            let got = get(&world).unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(got["mode"], 5, "{forced:?}");
            assert_eq!(got["taa_mode"], 5, "{forced:?}");
            assert_eq!(got["still_mode"], 4, "{forced:?}");
            assert_eq!(got["stochastic_active"], true, "{forced:?}");
            assert_eq!(
                got["taps_per_pixel"],
                json!({ "sun": 36, "local": 8 }),
                "{forced:?}"
            );
        }

        // `render.set_shadow_filter` reports the same resolved shader before and after.
        let out = set(&mut world, &json!({ "mode": 5, "sun_taps": 4, "local_taps": 4 }))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(out["before"]["mode"], 5);
        assert_eq!(out["after"]["stochastic_active"], true);

        // Turning the view off goes back to the lite kernel.
        world
            .resource_mut::<RuntimeRenderer>()
            .0
            .set_image_light_view(DebugViewMode::Lit);
        let got = get(&world).unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(got["mode"], 1);
        assert_eq!(got["stochastic_active"], false);
    }
}
