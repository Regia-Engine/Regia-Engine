// SPDX-License-Identifier: MPL-2.0
//! `render.lights`: the directional lights and ambient volumes the frame draws (book/agents/
//! render-lights.md, ADR-7211).

use regia_app::prelude::*;
use regia_render::ExtractedFrame;
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn direction_row(l: &regia_render::DirectionalLightUniform) -> Value {
    json!({
        "direction": l.direction,
        "color": l.color,
        "illuminance": l.illuminance,
    })
}

/// `render.lights`: the sun (with its cascaded shadow map), the extra directional lights, the
/// ambient volumes, what the last extraction refused past the caps, and the forward shader's
/// debug view code.
#[doc(hidden)]
pub fn lights(world: &mut World) -> Result<Value, RpcError> {
    let frame = world.get_resource::<ExtractedFrame>().ok_or_else(|| {
        RpcError::not_found("no extracted frame in this app", "add regia_render::RenderPlugin")
    })?;
    let views = &frame.lights_views;
    let sun = frame.directional.as_ref().map(|l| {
        let mut row = direction_row(l);
        row["shadows"] = json!(frame.directional_shadows);
        row
    });
    // Shadows of the extra lights (ADR-10214): `shadows` = the component casts, `shadowed` = the
    // active profile's tier cap gives it a cascade set.
    let quality = world
        .get_resource::<regia_render::RenderSettings>()
        .map(|settings| regia_render::FrameQuality::from_profile(&settings.profile));
    let cap = quality.as_ref().map(|q| q.extra_directional_shadows);
    let shadowed = regia_render::extra_dir_shadows::shadowed_extra_slots(
        &views.extra_shadows,
        views.extra_directional.len(),
        cap.unwrap_or(0),
    );
    let extra: Vec<Value> = views
        .extra_directional
        .iter()
        .enumerate()
        .map(|(slot, l)| {
            let mut row = direction_row(l);
            row["shadows"] = json!(views.extra_shadows.get(slot).copied().unwrap_or(false));
            row["shadowed"] = json!(shadowed.get(slot).copied().unwrap_or(false));
            row
        })
        .collect();
    let volumes: Vec<Value> = views
        .ambient_volumes
        .iter()
        .map(|v| {
            json!({
                "center": v.center,
                "half_extents": v.half_extents,
                "irradiance": v.irradiance,
                "blend_distance": v.blend_distance,
                "rotation": v.rotation,
            })
        })
        .collect();
    // On Adreno the visibility-buffer resolve has no extra directional lights (ADR-10754); the
    // forward path composes them per frame (ADR-10767).
    let (extra_paths, sun_only_paths) = regia_render::lights_views::directional_paths_for(
        regia_render::shader_workarounds::sun_shadow_pcf_only(),
        regia_render::forward_variants::per_frame(),
    );
    Ok(json!({
        "sun": sun,
        "extra_directional": extra,
        "refused_directional": views.refused_directional,
        "extra_shadow_cap": cap,
        "extra_shadow_cascades": regia_render::EXTRA_DIRECTIONAL_SHADOW_CASCADES,
        "extra_shadow_tile": regia_render::EXTRA_DIRECTIONAL_SHADOW_TILE,
        "max_directional": regia_render::MAX_DIRECTIONAL_LIGHTS,
        "ambient_volumes": volumes,
        "refused_ambient_volumes": views.refused_ambient_volumes,
        "max_ambient_volumes": regia_render::MAX_AMBIENT_VOLUMES,
        "debug_view_code": regia_render::lights_views::shading_view_code(views.shading_view),
        "extra_directional_paths": extra_paths,
        "sun_only_paths": sun_only_paths,
        "night_light": night_light(
            &frame.outdoor,
            frame.directional.as_ref(),
            quality.is_some_and(|q| q.physical_atmosphere),
        ),
    }))
}

/// The sky body's night light (ADR-14787): `fill_lux` = the illuminance it throws on a surface
/// facing it (lux), `night_air_cd_m2` = the horizon luminance of the air it lights (cd/m²), the
/// glow the physical sky draws; 0 on tiers without the physical atmosphere or without a body.
/// The sun direction comes from the clock when one is set, else from the directional light.
fn night_light(
    outdoor: &regia_render::OutdoorParams,
    sun: Option<&regia_render::DirectionalLightUniform>,
    physical: bool,
) -> Value {
    let to_sun = match (outdoor.time.as_ref(), sun) {
        (Some(time), _) => regia_render::sun_position(time).direction,
        (None, Some(l)) => [-l.direction[0], -l.direction[1], -l.direction[2]],
        (None, None) => [0.0, 1.0, 0.0],
    };
    let fill_lux = outdoor
        .sky_body
        .map(|body| body.fill_illuminance(outdoor.planet.sun_illuminance, to_sun))
        .filter(|lux| lux.is_finite() && *lux > 0.0)
        .unwrap_or(0.0);
    let night_air = if physical {
        regia_render::night_air_luminance(outdoor.sky_body, &outdoor.planet, to_sun)
    } else {
        0.0
    };
    json!({
        "body": outdoor.sky_body.is_some(),
        "fill_lux": fill_lux,
        "night_air_cd_m2": night_air,
        "physical_atmosphere": physical,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lights_reports_the_sun_the_extras_and_the_refusals() {
        let mut world = World::new();
        assert!(lights(&mut world).is_err(), "no frame: F0003");
        let mut frame = ExtractedFrame {
            directional: Some(regia_render::DirectionalLightUniform::new(
                [0.0, -1.0, 0.0],
                [1.0; 3],
                1e5,
            )),
            directional_shadows: true,
            ..ExtractedFrame::default()
        };
        frame.lights_views.extra_directional =
            vec![regia_render::DirectionalLightUniform::new([1.0, 0.0, 0.0], [1.0; 3], 10.0); 3];
        frame.lights_views.refused_directional = 2;
        frame.lights_views.ambient_volumes = vec![regia_render::FrameAmbientVolume::default()];
        frame.lights_views.shading_view = regia_render::DebugViewMode::Normals;
        world.insert_resource(frame);
        let got = lights(&mut world).expect("lights");
        assert_eq!(got["sun"]["shadows"], json!(true));
        assert_eq!(got["extra_directional"].as_array().map(Vec::len), Some(3));
        assert_eq!(got["refused_directional"], json!(2));
        assert_eq!(got["max_directional"], json!(4));
        assert_eq!(got["ambient_volumes"].as_array().map(Vec::len), Some(1));
        assert_eq!(got["debug_view_code"], json!(2));
        // Which paths shade the extra lights (ADR-7254).
        let paths = got["extra_directional_paths"].as_array().expect("paths");
        for name in [
            "forward",
            "terrain",
            "grass",
            // The impostors take the extra lights and their shadows (ADR-10214).
            "scatter_impostors",
            "ddgi_probes",
            "lightmap_bake_cpu",
            "path_tracer",
            // A `.bake.ron` lists its suns since format v3 (ADR-7818).
            "bake_description",
            // Its two writers from a level take the frame's suns (ADR-10204).
            "level_bake_export",
            "editor_bake_panel",
        ] {
            assert!(paths.iter().any(|p| p == name), "{name} is listed");
        }
        let sun_only = got["sun_only_paths"].as_array().expect("sun-only paths");
        assert!(sun_only.iter().any(|v| v == "water"), "water sees only the sun");
        assert!(
            !sun_only.iter().any(|v| v == "scatter_impostors"),
            "the impostors take the extra lights (ADR-10214): {sun_only:?}"
        );
        // No render settings in this world: no tier cap, nothing shadowed.
        assert_eq!(got["extra_shadow_cap"], Value::Null);
        assert_eq!(got["extra_directional"][0]["shadowed"], json!(false));
        for name in ["bake_description", "level_bake_export", "editor_bake_panel"] {
            assert!(
                !sun_only.iter().any(|v| v == name),
                "{name} takes every sun: {sun_only:?}"
            );
        }
    }

    /// Through the dispatcher: `render.lights` reads what extraction picked from five lights and
    /// `render.get_debug_view` reports a new mode the setter took.
    #[test]
    fn render_lights_through_the_dispatcher() {
        let mut app = App::new();
        app.init_resource::<ExtractedFrame>()
            .insert_resource(regia_render::DebugView::default())
            .add_systems(Render, regia_render::runtime::extract_frame);
        let mut spawned: Vec<(u64, f32)> = [100_000.0, 1.0, 2.0, 3.0, 4.0]
            .into_iter()
            .map(|lux| {
                let entity = app.world_mut().spawn(regia_render::DirectionalLight {
                    direction: [0.0, -1.0, 0.0],
                    color: [1.0; 3],
                    illuminance: lux,
                    cast_shadows: lux > 10.0,
                    static_shadow: false,
                });
                (entity.id().to_bits(), lux)
            })
            .collect();
        spawned.sort_by_key(|(bits, _)| *bits);
        app.update();
        let world = app.world_mut();
        world.insert_resource(crate::safety::AgentPermissions {
            config: crate::safety::AgentConfig::fail_closed(),
            source: None,
        });
        let got = crate::dispatch::call_in_process(world, "render.lights", json!({}))
            .expect("synchronous method")
            .expect("lights");
        // The sun is the lowest-entity light.
        assert_eq!(got["sun"]["illuminance"], json!(spawned[0].1));
        assert_eq!(got["extra_directional"].as_array().map(Vec::len), Some(3));
        assert_eq!(got["refused_directional"], json!(1));
        assert!(
            got["extra_directional_paths"]
                .as_array()
                .is_some_and(|p| p.iter().any(|v| v == "grass")),
            "{got}"
        );
        assert!(
            got["extra_directional_paths"]
                .as_array()
                .is_some_and(|p| p.iter().any(|v| v == "bake_description")),
            "a .bake.ron v3 bakes every sun (ADR-7818): {got}"
        );
        // The setter itself (the fail-closed permissions above refuse edits through the dispatcher).
        let set = crate::studio_lighting::set_debug_view(world, &json!({ "mode": "light_complexity" }))
            .expect("a new mode name parses");
        assert_eq!(set["mode"], json!("light_complexity"));
        let modes = crate::dispatch::call_in_process(world, "render.get_debug_view", json!({}))
            .expect("synchronous method")
            .expect("modes");
        assert_eq!(modes["mode"], json!("light_complexity"));
        // post05w4: a turned AmbientVolume reports its rotation and bounds along its own axes.
        let turn = regia_core::math::Quat::from_rotation_y(std::f32::consts::FRAC_PI_4);
        world.spawn((
            regia_render::AmbientVolume::default(),
            regia_scene::GlobalTransform(regia_core::math::Affine3A::from_rotation_translation(
                turn,
                regia_core::math::Vec3::ZERO,
            )),
        ));
        app.update();
        let world = app.world_mut();
        let got = crate::dispatch::call_in_process(world, "render.lights", json!({}))
            .expect("synchronous method")
            .expect("lights");
        let rotation = &got["ambient_volumes"][0]["rotation"];
        for (i, want) in turn.to_array().into_iter().enumerate() {
            let have = rotation[i].as_f64().unwrap_or(f64::NAN);
            assert!((have - f64::from(want)).abs() < 1e-6, "rotation {rotation}");
        }
        for name in ["unlit", "overdraw", "lod_color", "mip_level"] {
            assert!(
                modes["modes"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|v| v == name)),
                "{name} is listed"
            );
        }
    }

    /// ADR-10214: per extra light, whether its component casts (`shadows`) and whether the active
    /// profile's tier cap gives it a cascade set (`shadowed`): Desktop High shadows the first
    /// casting extra light, Desktop Low none.
    #[test]
    fn lights_reports_which_extra_lights_are_shadowed() {
        for (preset, cap, want) in [
            (
                regia_render::RenderProfilePreset::DesktopHigh,
                1,
                [false, true, false],
            ),
            (
                regia_render::RenderProfilePreset::DesktopLow,
                0,
                [false, false, false],
            ),
        ] {
            let mut world = World::new();
            let mut frame = ExtractedFrame::default();
            frame.lights_views.extra_directional =
                vec![regia_render::DirectionalLightUniform::new([1.0, -1.0, 0.0], [1.0; 3], 10.0); 3];
            frame.lights_views.extra_shadows = [false, true, true];
            world.insert_resource(frame);
            world.insert_resource(regia_render::RenderSettings {
                profile: regia_render::RenderProfile::from_preset(preset),
                ..regia_render::RenderSettings::default()
            });
            let got = lights(&mut world).expect("lights");
            assert_eq!(got["extra_shadow_cap"], json!(cap), "{preset:?}");
            assert_eq!(got["extra_shadow_cascades"], json!(2));
            assert_eq!(got["extra_shadow_tile"], json!(2048));
            for (slot, shadowed) in want.into_iter().enumerate() {
                let row = &got["extra_directional"][slot];
                assert_eq!(row["shadows"], json!(slot > 0), "{preset:?} slot {slot}");
                assert_eq!(row["shadowed"], json!(shadowed), "{preset:?} slot {slot}");
            }
        }
    }

    #[test]
    fn night_light_follows_the_sky_body_and_the_tier() {
        let night = regia_render::TimeOfDay {
            hour: 23.0,
            day_of_year: 80,
            latitude_deg: 46.0,
        };
        let mut outdoor = regia_render::OutdoorParams {
            time: Some(night),
            ..regia_render::OutdoorParams::default()
        };
        let got = night_light(&outdoor, None, true);
        assert_eq!(got["body"], json!(false));
        assert_eq!(got["fill_lux"], json!(0.0));
        assert_eq!(got["night_air_cd_m2"], json!(0.0));
        // Opposite the sun: a full moon, up while the sun is down.
        let to_sun = regia_render::sun_position(&night).direction;
        assert!(to_sun[1] < 0.0, "23:00 is night");
        outdoor.sky_body = Some(regia_render::SkyBody {
            direction: [-to_sun[0], -to_sun[1], -to_sun[2]],
            angular_diameter_deg: 0.52,
            tint: [0.12; 3],
            bands: 0.0,
            fill_lux: None,
        });
        let lit = night_light(&outdoor, None, true);
        let fill = lit["fill_lux"].as_f64().expect("fill");
        let air = lit["night_air_cd_m2"].as_f64().expect("air");
        assert!(
            fill > 0.01 && fill < 2.0,
            "a full moon throws under a lux: {fill}"
        );
        let want = f64::from(regia_render::NIGHT_AIR_HORIZON) * fill / std::f64::consts::PI;
        assert!((air - want).abs() < 1e-4 * want.max(1.0), "{air} vs {want}");
        let plain = night_light(&outdoor, None, false);
        assert_eq!(
            plain["fill_lux"], lit["fill_lux"],
            "the body lights both tiers' air term"
        );
        assert_eq!(plain["night_air_cd_m2"], json!(0.0), "no LUT sky, no night air");
    }
}
