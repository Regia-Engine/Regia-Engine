// SPDX-License-Identifier: MPL-2.0
//! `seeing.hdr_check`: is the frame's linear HDR colour finite? (book `agents/hdr-check.md`,
//! guide topic `hdr_check`, ADR-10908).
//!
//! Renders the extracted frame offscreen on the app's runtime renderer with the HDR capture armed
//! (`FrameRenderer::request_hdr_capture`, then `take_hdr_capture`) and answers the count of NaN or
//! infinite colour components of the post stack's input, before exposure and the tonemap, with the
//! first such pixel and the frame's finite range. An RGBA8 screenshot cannot prove this: the unorm
//! conversion hides a NaN as black or white. The values are the target's raw floats (no NaN is
//! replaced), so the count is the evidence.

use regia_app::prelude::*;
use regia_render::RenderDevice;
use regia_render::runtime::RuntimeRenderer;
use serde_json::{Map, Value, json};

use crate::protocol::{INTERNAL_ERROR, NOT_FOUND, RpcError, UNSUPPORTED};

/// Largest capture edge.
const MAX_EDGE: u64 = 4096;

fn edge(map: &Map<String, Value>, name: &str, default: u32) -> Result<u32, RpcError> {
    match map.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| (16..=MAX_EDGE).contains(n))
            .map(|n| n as u32)
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`{name}` must be an integer from 16 to {MAX_EDGE}"))
            }),
    }
}

/// `(width, height)` from the params (640 x 360 by default).
fn parse(params: &Value) -> Result<(u32, u32), RpcError> {
    let empty = Map::new();
    let map = match params {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => return Err(RpcError::invalid_params("params must be an object")),
    };
    Ok((edge(map, "width", 640)?, edge(map, "height", 360)?))
}

/// The answer for one capture: counts, the first non-finite pixel and the finite range.
pub(crate) fn summary(capture: &regia_render::HdrCapture) -> Value {
    let mut max = [f32::NEG_INFINITY; 3];
    let mut min = [f32::INFINITY; 3];
    let mut luminance_sum = 0.0f64;
    let mut finite = 0usize;
    for texel in &capture.rgb {
        if texel.iter().all(|v| v.is_finite()) {
            for c in 0..3 {
                max[c] = max[c].max(texel[c]);
                min[c] = min[c].min(texel[c]);
            }
            luminance_sum += f64::from(0.2126 * texel[0] + 0.7152 * texel[1] + 0.0722 * texel[2]);
            finite += 1;
        }
    }
    if finite == 0 {
        max = [0.0; 3];
        min = [0.0; 3];
    }
    json!({
        "width": capture.width,
        "height": capture.height,
        "pixels": capture.rgb.len(),
        "non_finite_components": capture.non_finite_components(),
        "non_finite_pixels": capture.non_finite_pixels(),
        "first_non_finite": capture.first_non_finite().map(|(x, y)| [x, y]),
        "finite": capture.non_finite_components() == 0,
        "min": min,
        "max": max,
        "mean_luminance": if finite > 0 { luminance_sum / finite as f64 } else { 0.0 },
    })
}

/// `seeing.hdr_check { width?, height? }` → `{ width, height, pixels, non_finite_components,
/// non_finite_pixels, first_non_finite, finite, min, max, mean_luminance }`.
pub(crate) fn hdr_check(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (width, height) = parse(params)?;
    if !world.contains_resource::<RenderDevice>() {
        return Err(RpcError::new(
            NOT_FOUND,
            "hdr_check_no_device",
            "this app has no render device",
            "run it in an app with regia_render::RenderPlugin",
        ));
    }
    if !world.contains_resource::<RuntimeRenderer>() {
        return Err(RpcError::new(
            UNSUPPORTED,
            "hdr_check_no_frame",
            "the app has no runtime renderer to draw the frame",
            "run it with regia_render::RenderPlugin and step one frame (play.step), then call again",
        ));
    }
    world.resource_mut::<RuntimeRenderer>().0.request_hdr_capture();
    let rendered = crate::seeing::offscreen_pixels(world, width, height, false, false);
    // Taken (and so disarmed) whatever the render did: a refused frame must not leave the request
    // armed for the next window frame.
    let taken = world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let device = world.resource::<RenderDevice>();
        runtime.0.take_hdr_capture(device)
    });
    rendered?;
    let capture = taken
        .map_err(|e| {
            RpcError::new(
                INTERNAL_ERROR,
                "hdr_check_render_failed",
                format!("the HDR readback failed: {e}"),
                "check the log for the GPU error",
            )
        })?
        .ok_or_else(|| {
            RpcError::new(
                UNSUPPORTED,
                "hdr_check_no_hdr_target",
                "this view renders without a linear HDR target (post processing off), so there is no HDR colour to read",
                "turn the post stack on (render.set_quality with post enabled) and call again",
            )
        })?;
    Ok(summary(&capture))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_parse_and_bad_sizes_are_refused() {
        assert_eq!(parse(&json!({})).expect("defaults"), (640, 360));
        assert_eq!(
            parse(&json!({ "width": 64, "height": 32 })).expect("size"),
            (64, 32)
        );
        assert!(parse(&json!({ "width": 8 })).is_err());
        assert!(parse(&json!({ "height": 5000 })).is_err());
        assert!(parse(&json!([1, 2])).is_err());
    }

    #[test]
    fn the_summary_counts_raw_non_finite_values() {
        let capture = regia_render::HdrCapture {
            width: 2,
            height: 1,
            rgb: vec![[1.0, 2.0, 4.0], [f32::NAN, 0.5, f32::INFINITY]],
        };
        let out = summary(&capture);
        assert_eq!(out["non_finite_components"], 2);
        assert_eq!(out["non_finite_pixels"], 1);
        assert_eq!(out["first_non_finite"], json!([1, 0]));
        assert_eq!(out["finite"], false);
        assert_eq!(out["max"], json!([1.0, 2.0, 4.0]));
    }

    #[test]
    fn without_a_device_the_method_names_its_error() {
        let mut world = World::new();
        let error = hdr_check(&mut world, &json!({})).expect_err("no device");
        assert_eq!(error.data.unwrap_or_default()["code"], "hdr_check_no_device");
    }

    #[test]
    fn review_a_failed_hdr_check_does_not_arm_the_next_frame() {
        use regia_render::{DirectionalLightUniform, FogSettings, FrameQuality, FrameScene, PostSettings};
        let device = RenderDevice::shared_headless().expect("lavapipe device");
        let mut world = World::new();
        world.insert_resource(device);
        world.insert_resource(RuntimeRenderer::default());
        // No ExtractedFrame: the render refuses before it consumes the HDR request.
        assert!(hdr_check(&mut world, &json!({})).is_err());
        let post = PostSettings::golden_deterministic();
        let scene = FrameScene {
            width: 16,
            height: 16,
            eye: [0.0, 3.0, 0.01],
            target: [0.0; 3],
            fov_y: 1.1,
            near: 0.05,
            far: 50.0,
            depth_prepass: false,
            directional_shadows: false,
            ibl: false,
            exposure_ev: 0.0,
            ambient_lux: 0.0,
            double_sided: true,
            post: Some(&post),
            fog: FogSettings::default(),
            directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
            local_lights: &[],
            quality: FrameQuality::LAB,
            meshes: Vec::new(),
        };
        world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
            let device = world.resource::<RenderDevice>();
            runtime
                .0
                .render_offscreen(device, &scene)
                .expect("next valid frame");
            assert!(
                runtime.0.take_hdr_capture(device).expect("readback").is_none(),
                "a refused HDR check must disarm its request, not capture an unrelated later frame"
            );
        });
    }

    #[test]
    fn review_hdr_summary_preserves_negative_finite_maxima() {
        // A before-post extension can write signed HDR values. The advertised finite range
        // must describe those raw values rather than silently widening it to include zero.
        let capture = regia_render::HdrCapture {
            width: 2,
            height: 1,
            rgb: vec![[-3.0, -2.0, -1.0], [-2.0, -4.0, -0.5]],
        };
        let out = summary(&capture);
        assert_eq!(out["finite"], true);
        assert_eq!(out["min"], json!([-3.0, -4.0, -1.0]));
        assert_eq!(out["max"], json!([-2.0, -2.0, -0.5]));
    }

    #[test]
    fn no_finite_pixels_report_zero_extrema() {
        for rgb in [Vec::new(), vec![[f32::NAN, f32::INFINITY, f32::NEG_INFINITY]]] {
            let out = summary(&regia_render::HdrCapture {
                width: rgb.len() as u32,
                height: 1,
                rgb,
            });
            assert_eq!(out["min"], json!([0.0, 0.0, 0.0]));
            assert_eq!(out["max"], json!([0.0, 0.0, 0.0]));
            assert_eq!(out["mean_luminance"], 0.0);
        }
    }
}
