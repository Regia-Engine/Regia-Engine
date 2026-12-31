// SPDX-License-Identifier: MPL-2.0
//! glTF cameras and `KHR_lights_punctual` lights as USD prims.

use gltf::camera::Projection;
use gltf::khr_lights_punctual::Kind;

use super::notes::label;
use super::text::{open_prim, push_line, write_f32, write_tuple};
use super::{Stage, UsdaError};

/// The film height every perspective camera is written with, in tenths of a stage unit (24 mm).
/// glTF has only the angle, so any height with its matching focal length gives the same picture.
const FILM_HEIGHT: f64 = 0.24;
/// Width over height for a glTF camera that leaves it to the viewport.
const DEFAULT_ASPECT: f32 = 1.5;
/// The far plane of a glTF camera that has none.
const NO_FAR_PLANE: f32 = 1_000_000.0;
/// A sphere this large shows an area of 1 square meter from every side, so its luminance (USD's
/// intensity) equals its luminous intensity in candela (glTF's intensity).
const UNIT_AREA_RADIUS: f32 = 0.564_189_6;

pub(super) fn write_camera(
    stage: &mut Stage<'_>,
    indent: usize,
    name: &str,
    camera: &gltf::Camera<'_>,
) -> Result<(), UsdaError> {
    let subject = label("camera", camera.name(), camera.index());
    let (kind, width, height, focal, near, far) = match camera.projection() {
        Projection::Perspective(lens) => {
            let angle = f64::from(lens.yfov());
            if !(angle > 0.0 && angle < std::f64::consts::PI) {
                return Err(invalid(
                    "a camera's field of view is not between 0 and 180 degrees",
                ));
            }
            let aspect = lens.aspect_ratio().unwrap_or_else(|| {
                stage.notes.add(
                    &subject,
                    "it takes its shape from the viewport; it is written 3 wide by 2 high",
                );
                DEFAULT_ASPECT
            });
            let far = lens.zfar().unwrap_or_else(|| {
                stage.notes.add(
                    &subject,
                    "it has no far plane; its clipping range ends at 1000000",
                );
                NO_FAR_PLANE
            });
            let focal = FILM_HEIGHT / (2.0 * (angle / 2.0).tan());
            let width = (FILM_HEIGHT * f64::from(aspect)) as f32;
            let height = FILM_HEIGHT as f32;
            (
                "perspective",
                width,
                height,
                Some(focal as f32),
                lens.znear(),
                far,
            )
        }
        Projection::Orthographic(lens) => {
            let (x, y) = (lens.xmag(), lens.ymag());
            if x < 0.0 || y < 0.0 {
                stage.notes.add(
                    &subject,
                    "its negative magnification mirrors the picture; it is written positive",
                );
            }
            // An aperture is in tenths of a stage unit, and glTF's magnification is half the view.
            let (width, height) = (20.0 * x.abs(), 20.0 * y.abs());
            ("orthographic", width, height, None, lens.znear(), lens.zfar())
        }
    };
    let values = [width, height, focal.unwrap_or(1.0)];
    let range_ok = near.is_finite() && far.is_finite() && near < far;
    if !range_ok || values.iter().any(|value| !value.is_finite() || *value <= 0.0) {
        return Err(invalid("a camera's size or clipping range is not usable"));
    }
    let out = &mut stage.out;
    open_prim(out, indent, "Camera", name, &[]);
    let inner = indent + 1;
    push_line(out, inner, &format!("token projection = \"{kind}\""));
    write_f32(out, inner, "float horizontalAperture", width);
    write_f32(out, inner, "float verticalAperture", height);
    if let Some(focal) = focal {
        write_f32(out, inner, "float focalLength", focal);
    }
    write_tuple(out, inner, "float2 clippingRange", &[near, far]);
    push_line(out, indent, "}");
    Ok(())
}

pub(super) fn write_light(
    stage: &mut Stage<'_>,
    indent: usize,
    name: &str,
    light: &gltf::khr_lights_punctual::Light<'_>,
) -> Result<(), UsdaError> {
    let mut values = light.color().to_vec();
    values.push(light.intensity());
    if values.iter().any(|value| !value.is_finite()) {
        return Err(invalid("a light value is not a finite number"));
    }
    if let Some(range) = light.range() {
        let subject = label("light", light.name(), light.index());
        let reason = format!("its range of {range} is not written: a USD light has no cut-off distance");
        stage.notes.add(&subject, &reason);
    }
    let out = &mut stage.out;
    let inner = indent + 1;
    match light.kind() {
        Kind::Directional => {
            open_prim(out, indent, "DistantLight", name, &[]);
            push_line(out, inner, "float inputs:angle = 0");
        }
        Kind::Point => {
            open_prim(out, indent, "SphereLight", name, &[]);
            write_point(out, inner);
        }
        Kind::Spot {
            inner_cone_angle,
            outer_cone_angle,
        } => {
            let ordered = inner_cone_angle >= 0.0 && inner_cone_angle <= outer_cone_angle;
            if !ordered || outer_cone_angle <= 0.0 || !outer_cone_angle.is_finite() {
                return Err(invalid("a spot light's cone angles are not usable"));
            }
            open_prim(out, indent, "SphereLight", name, &["ShapingAPI"]);
            write_point(out, inner);
            let decl = "float inputs:shaping:cone:angle";
            write_f32(out, inner, decl, outer_cone_angle.to_degrees());
            let decl = "float inputs:shaping:cone:softness";
            write_f32(out, inner, decl, 1.0 - inner_cone_angle / outer_cone_angle);
        }
    }
    write_tuple(out, inner, "color3f inputs:color", &light.color());
    write_f32(out, inner, "float inputs:intensity", light.intensity());
    push_line(out, indent, "}");
    Ok(())
}

fn write_point(out: &mut String, indent: usize) {
    write_f32(out, indent, "float inputs:radius", UNIT_AREA_RADIUS);
    push_line(out, indent, "bool treatAsPoint = 1");
}

fn invalid(detail: &str) -> UsdaError {
    UsdaError::new("usda_glb_invalid", detail)
}
