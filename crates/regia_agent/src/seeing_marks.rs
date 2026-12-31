// SPDX-License-Identifier: MPL-2.0
//! The runtime `selection` and `labels` overlays of `seeing.screenshot`
//! (`docs/specs/23-agent-native.md` § 3.4, ADR-9461): a selection outline around chosen entities
//! and the entity names drawn at their origins, CPU-drawn over the captured picture after the
//! display calibration (so the colors are exact) and without a depth test.
//!
//! A running game has no editor selection, so the runtime selection is [`SeeingSelection`] (set by
//! game code) or the call's `selection` parameter (entity bits or names), which wins. The outline
//! is the screen rectangle around the entity's world bounds (its mesh's vertices through its
//! `GlobalTransform`, else a 0.5 m cube at its origin), two pixels wide. Labels are the `Name` of
//! every named entity with a `GlobalTransform`, in the built-in 5×7 pixel font
//! (`regia_render::boot::font_5x7_rows`) on a dark backing box, centered above the origin.
//!
//! The module stands alone and wraps the screenshot method instead of editing it: `screenshot`
//! takes `selection` and `labels` out of `overlays`, plans them through the extracted frame's
//! primary view, runs the plain `seeing.screenshot` with the other names, and draws the marks over
//! its PNG (for a window capture, when the deferred answer arrives). So the other overlays
//! (`grid`, `colliders`, …, drawn by the screenshot itself) and these compose in either order.

use crossbeam_channel::Sender;
use regia_app::prelude::*;
use regia_core::math::{Mat4, Vec3, Vec4};
use regia_scene::GlobalTransform;
use serde_json::{Value, json};

use crate::protocol::{Response, RpcError};
use crate::seeing::Outcome;

/// The overlay names this module draws.
pub const MARK_OVERLAYS: &[&str] = &["selection", "labels"];

/// Selection outline color (straight RGBA8).
pub const SELECTION_COLOR: [u8; 4] = [255, 64, 200, 255];
/// Label text color.
pub const LABEL_COLOR: [u8; 4] = [255, 255, 255, 255];
/// Label backing box color.
pub const LABEL_BACKING: [u8; 4] = [16, 16, 16, 255];
/// Most labels one capture draws (by entity order); the rest are left out.
pub const MAX_LABELS: usize = 256;
/// Most characters of one label.
pub const MAX_LABEL_CHARS: usize = 32;
/// Most selected entities one capture outlines.
pub const MAX_SELECTION: usize = 1024;

/// Half size of the cube outlined for a selected entity without a mesh, meters.
const MARKER_HALF: f32 = 0.25;

/// The runtime selection the `selection` overlay outlines when a call names none (game code sets
/// it; the editor has its own).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct SeeingSelection(pub Vec<Entity>);

/// The camera the marks are projected through (the extracted frame's primary view).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarkView {
    /// Eye, world space.
    pub eye: [f32; 3],
    /// Look-at point, world space.
    pub target: [f32; 3],
    /// Up direction of the picture (+Y without roll).
    pub up: [f32; 3],
    /// Vertical field of view, radians.
    pub fov_y: f32,
    /// Near plane, meters.
    pub near: f32,
    /// Far plane, meters.
    pub far: f32,
}

impl MarkView {
    /// The view of an extracted camera.
    #[must_use]
    pub fn of(camera: &regia_render::runtime::ExtractedCamera) -> Self {
        Self {
            eye: camera.eye,
            target: camera.target,
            up: camera.up,
            fov_y: camera.fov_y,
            near: camera.near,
            far: camera.far,
        }
    }

    /// The primary view of the frame extracted last, if any.
    #[must_use]
    pub fn primary(world: &World) -> Option<Self> {
        world
            .get_resource::<regia_render::runtime::ExtractedFrame>()
            .and_then(regia_render::runtime::ExtractedFrame::primary_view)
            .map(|view| Self::of(&view.camera))
    }

    /// Projects a world point to pixel coordinates of a `width`×`height` image (y down), or `None`
    /// behind the near plane. The renderer's guarded look-at and projection inputs
    /// (`regia_render::view_math`).
    #[must_use]
    pub fn project(&self, point: [f32; 3], width: u32, height: u32) -> Option<(f32, f32)> {
        let view = regia_render::view_math::look_at_view(
            Vec3::from_array(self.eye),
            Vec3::from_array(self.target),
            Vec3::from_array(self.up),
        );
        let (fov_y, near, far) = regia_render::view_math::usable_projection(self.fov_y, self.near, self.far);
        let aspect = width.max(1) as f32 / height.max(1) as f32;
        let projection: Mat4 =
            regia_core::glam::camera::rh::proj::directx::perspective(fov_y, aspect, near, far);
        let clip = projection * view * Vec4::from((Vec3::from_array(point), 1.0));
        if !clip.is_finite() || clip.w < near {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        Some((
            (ndc.x * 0.5 + 0.5) * width as f32,
            (0.5 - ndc.y * 0.5) * height as f32,
        ))
    }
}

/// One mark in world space.
#[derive(Debug, Clone, PartialEq)]
pub enum Mark {
    /// A selection outline around these world-space corners.
    Outline {
        /// The entity.
        entity: Entity,
        /// The eight corners of its world bounds.
        corners: [[f32; 3]; 8],
    },
    /// A name label at a world point.
    Label {
        /// The entity.
        entity: Entity,
        /// The entity's origin, world space.
        at: [f32; 3],
        /// The text (at most [`MAX_LABEL_CHARS`] characters).
        text: String,
    },
}

/// What one capture draws: the view and the marks.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkPlan {
    /// The view the marks are projected through.
    pub view: MarkView,
    /// The marks, outlines first.
    pub marks: Vec<Mark>,
}

/// What [`draw`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MarkCounts {
    /// Pixels written (a pixel two marks overlap counts twice).
    pub pixels: u64,
    /// Outlines drawn (at least partly on the image).
    pub outlines: u32,
    /// Labels drawn (at least partly on the image).
    pub labels: u32,
}

/// The refusal for marks when no camera view was extracted yet (`F0003`, reason
/// `screenshot_no_view`).
#[must_use]
pub fn no_view_error() -> RpcError {
    crate::jobs::reason_error(
        crate::protocol::NOT_FOUND,
        "F0003",
        "screenshot_no_view",
        "overlays need a camera view to project through, and no camera was extracted yet: \
         spawn a Camera and step one frame (play.step)",
    )
}

/// Plans the marks of a screenshot call through the primary view (`None` for no names).
///
/// # Errors
/// [`no_view_error`] without a view; as [`selection_of`].
pub fn plan_for_call(
    world: &mut World,
    names: &[&str],
    params: &Value,
) -> Result<Option<MarkPlan>, RpcError> {
    if names.is_empty() {
        return Ok(None);
    }
    let view = MarkView::primary(world).ok_or_else(no_view_error)?;
    plan(world, names, params, view).map(Some)
}

/// Splits a screenshot's `overlays` into the names this module draws and the others.
#[must_use]
pub fn split_overlays(names: &[Value]) -> (Vec<&'static str>, Vec<Value>) {
    let mut marks = Vec::new();
    let mut others = Vec::new();
    for name in names {
        match name
            .as_str()
            .and_then(|n| MARK_OVERLAYS.iter().find(|known| **known == n))
        {
            Some(known) => {
                if !marks.contains(known) {
                    marks.push(*known);
                }
            }
            None => others.push(name.clone()),
        }
    }
    (marks, others)
}

/// The entities the `selection` overlay outlines: the call's `selection` (entity bits or names)
/// when present, else [`SeeingSelection`]. A name matches every entity with that `Name`.
///
/// # Errors
/// `F0002` for a `selection` that is not an array of numbers and strings, `F0003` for entity bits
/// that name no live entity or a name no entity carries.
pub fn selection_of(world: &mut World, params: &Value) -> Result<Vec<Entity>, RpcError> {
    let Some(list) = crate::params::opt_array(params, "selection")? else {
        return Ok(world
            .get_resource::<SeeingSelection>()
            .map(|s| s.0.clone())
            .unwrap_or_default());
    };
    let mut out = Vec::new();
    for item in list {
        match item {
            Value::Number(n) => {
                let entity = n
                    .as_u64()
                    .and_then(Entity::try_from_bits)
                    .filter(|e| world.get_entity(*e).is_ok())
                    .ok_or_else(|| {
                        RpcError::not_found(
                            format!("selection: {n} is not a live entity"),
                            "take entity bits from scene.find or the scene tree",
                        )
                    })?;
                out.push(entity);
            }
            Value::String(name) => {
                let mut query = world.query::<(Entity, &regia_scene::components::Name)>();
                let mut found: Vec<Entity> = query
                    .iter(world)
                    .filter(|(_, n)| n.as_str() == name)
                    .map(|(e, _)| e)
                    .collect();
                if found.is_empty() {
                    return Err(RpcError::not_found(
                        format!("selection: no entity is named {name:?}"),
                        "name entities with regia_scene::components::Name, or pass entity bits",
                    ));
                }
                found.sort_by_key(|e| e.to_bits());
                out.extend(found);
            }
            _ => {
                return Err(RpcError::invalid_params(
                    "`selection` must be an array of entity bits (numbers) or names (strings)",
                ));
            }
        }
    }
    out.dedup();
    out.truncate(MAX_SELECTION);
    Ok(out)
}

/// Plans the marks for `names` (from [`MARK_OVERLAYS`]) through `view`.
///
/// # Errors
/// As [`selection_of`].
pub fn plan(world: &mut World, names: &[&str], params: &Value, view: MarkView) -> Result<MarkPlan, RpcError> {
    let mut marks = Vec::new();
    if names.contains(&"selection") {
        for entity in selection_of(world, params)? {
            if let Some(corners) = world_corners(world, entity) {
                marks.push(Mark::Outline { entity, corners });
            }
        }
    }
    if names.contains(&"labels") {
        let mut query = world.query::<(Entity, &regia_scene::components::Name, &GlobalTransform)>();
        let mut labels: Vec<(Entity, [f32; 3], String)> = query
            .iter(world)
            .filter(|(_, name, _)| !name.as_str().trim().is_empty())
            .map(|(e, name, transform)| {
                let text: String = name.as_str().chars().take(MAX_LABEL_CHARS).collect();
                (e, transform.0.translation.to_array(), text)
            })
            .collect();
        labels.sort_by_key(|(e, _, _)| e.to_bits());
        labels.truncate(MAX_LABELS);
        marks.extend(
            labels
                .into_iter()
                .map(|(entity, at, text)| Mark::Label { entity, at, text }),
        );
    }
    Ok(MarkPlan { view, marks })
}

/// The eight world-space corners of `entity`'s bounds: its mesh's vertex box through its
/// `GlobalTransform`, else a cube of [`MARKER_HALF`] around its origin. `None` without a transform.
fn world_corners(world: &World, entity: Entity) -> Option<[[f32; 3]; 8]> {
    let transform = world.get::<GlobalTransform>(entity)?.0;
    let (min, max) = world
        .get::<regia_render::MeshRenderer>(entity)
        .and_then(|renderer| {
            let mut points = renderer
                .mesh
                .vertices
                .iter()
                .map(|v| Vec3::from_array(v.position));
            let first = points.next()?;
            Some(points.fold((first, first), |(lo, hi), p| (lo.min(p), hi.max(p))))
        })
        .unwrap_or((Vec3::splat(-MARKER_HALF), Vec3::splat(MARKER_HALF)));
    let mut corners = [[0.0; 3]; 8];
    for (i, corner) in corners.iter_mut().enumerate() {
        let local = Vec3::new(
            if i & 1 == 0 { min.x } else { max.x },
            if i & 2 == 0 { min.y } else { max.y },
            if i & 4 == 0 { min.z } else { max.z },
        );
        *corner = transform.transform_point3(local).to_array();
    }
    corners
        .iter()
        .all(|c| c.iter().all(|v| v.is_finite()))
        .then_some(corners)
}

/// Draws `plan` over a tightly packed RGBA8 image.
pub fn draw(rgba: &mut [u8], width: u32, height: u32, plan: &MarkPlan) -> MarkCounts {
    let mut canvas = Canvas {
        rgba,
        width: width as i64,
        height: height as i64,
        written: 0,
    };
    if canvas.rgba.len() < (canvas.width * canvas.height * 4) as usize {
        return MarkCounts::default();
    }
    // Labels grow with the picture: one font pixel per 512 image pixels of width, at least one.
    let scale = (width / 512).clamp(1, 4) as i64;
    let mut counts = MarkCounts::default();
    for mark in &plan.marks {
        match mark {
            Mark::Outline { corners, .. } => {
                let projected: Vec<(f32, f32)> = corners
                    .iter()
                    .filter_map(|c| plan.view.project(*c, width, height))
                    .collect();
                let Some(rect) = bounding_rect(&projected) else {
                    continue;
                };
                if canvas.rect_outline(rect, 2, SELECTION_COLOR) {
                    counts.outlines += 1;
                }
            }
            Mark::Label { at, text, .. } => {
                let Some((x, y)) = plan.view.project(*at, width, height) else {
                    continue;
                };
                if canvas.label(x, y, text, scale) {
                    counts.labels += 1;
                }
            }
        }
    }
    counts.pixels = canvas.written;
    counts
}

/// Adds what the marks drew to a screenshot reply: `overlay_pixels` (pixels written, added to any
/// count the screenshot already reports for its own overlays) and `marks: { outlines, labels }`.
pub fn annotate(reply: &mut Value, counts: MarkCounts) {
    let before = reply["overlay_pixels"].as_u64().unwrap_or(0);
    reply["overlay_pixels"] = json!(before.saturating_add(counts.pixels));
    reply["marks"] = json!({ "outlines": counts.outlines, "labels": counts.labels });
}

/// Draws `plan` over a screenshot reply's PNG (`png_base64`) and annotates the reply.
///
/// # Errors
/// A reply without a decodable PNG (an internal error: the screenshot always sends one).
pub fn draw_over_reply(reply: &mut Value, plan: &MarkPlan) -> Result<(), RpcError> {
    draw_over_reply_as(reply, plan, crate::image::ReplyEncoding::default())
}

/// [`draw_over_reply`], then encodes the result as `encoding` asks (`format`, `max_width`,
/// ADR-16282): the marks land on the full-size capture before any downscale.
///
/// # Errors
/// A reply without a decodable PNG (an internal error: the screenshot always sends one).
pub(crate) fn draw_over_reply_as(
    reply: &mut Value,
    plan: &MarkPlan,
    encoding: crate::image::ReplyEncoding,
) -> Result<(), RpcError> {
    let png = reply["png_base64"]
        .as_str()
        .ok_or_else(|| RpcError::internal("screenshot reply without png_base64"))
        .and_then(|b64| crate::image::base64_decode(b64).map_err(RpcError::internal))?;
    let mut img = crate::image::decode_png_rgba_within(&png, u32::MAX).map_err(RpcError::internal)?;
    let counts = draw(&mut img.rgba, img.width, img.height, plan);
    let encoded = encoding.encode(&img).map_err(RpcError::internal)?;
    if let Some(object) = reply.as_object_mut()
        && let Value::Object(image) = crate::seeing::image_reply(encoded, encoding.format)
    {
        object.remove("png_base64");
        object.extend(image);
    }
    annotate(reply, counts);
    Ok(())
}

/// `seeing.screenshot` with the `selection` and `labels` overlays (ADR-9461). Without either name
/// it is the plain screenshot. Otherwise the marks are planned first (their errors answer before
/// any capture), the screenshot runs with the remaining overlay names, and the marks are drawn
/// over its PNG: at once for an immediate answer, on a small forwarding thread for a deferred one
/// (a window capture answers at the next present).
pub(crate) fn screenshot(world: &mut World, params: &Value, id: Value, reply: Sender<Response>) -> Outcome {
    let Some(Value::Array(list)) = params.get("overlays") else {
        return crate::seeing::screenshot(world, params, id, reply);
    };
    let (names, others) = split_overlays(list);
    if names.is_empty() {
        return crate::seeing::screenshot(world, params, id, reply);
    }
    let plan = match plan_for_call(world, &names, params) {
        Ok(Some(plan)) => plan,
        Ok(None) => return crate::seeing::screenshot(world, params, id, reply),
        Err(error) => return Outcome::Done(Err(error)),
    };
    // The capture answers a full-size PNG to draw on; `format` and `max_width` apply after.
    let encoding = match crate::seeing::reply_encoding(params) {
        Ok(encoding) => encoding,
        Err(error) => return Outcome::Done(Err(error)),
    };
    let mut rest = params.clone();
    rest["overlays"] = Value::Array(others);
    if let Some(object) = rest.as_object_mut() {
        object.remove("format");
        object.remove("max_width");
    }
    let (forward, answered) = crossbeam_channel::bounded::<Response>(1);
    match crate::seeing::screenshot(world, &rest, id.clone(), forward) {
        Outcome::Done(Ok(mut value)) => {
            Outcome::Done(draw_over_reply_as(&mut value, &plan, encoding).map(|()| value))
        }
        Outcome::Done(Err(error)) => Outcome::Done(Err(error)),
        Outcome::Deferred => {
            let spawned = std::thread::Builder::new()
                .name("regia-seeing-marks".into())
                .spawn(move || {
                    // Ends when the capture answers, or when its callback is dropped unanswered.
                    let Ok(mut response) = answered.recv() else {
                        return;
                    };
                    // The caller already gave up (F0006): no PNG work for nobody.
                    if crate::server::take_abandoned(&reply) {
                        return;
                    }
                    if let Some(value) = response.result.as_mut()
                        && let Err(error) = draw_over_reply_as(value, &plan, encoding)
                    {
                        response = Response::err(response.id.clone(), error);
                    }
                    let _ = reply.send(response);
                });
            match spawned {
                Ok(_) => Outcome::Deferred,
                Err(e) => {
                    // The capture is already queued; its answer goes nowhere.
                    Outcome::Done(Err(RpcError::internal(format!(
                        "cannot start the overlay thread: {e}"
                    ))))
                }
            }
        }
    }
}

/// The pixel rectangle `(x0, y0, x1, y1)` around projected points (inclusive), or `None` when there
/// are none or they are not finite.
fn bounding_rect(points: &[(f32, f32)]) -> Option<(i64, i64, i64, i64)> {
    let (first, rest) = points.split_first()?;
    let (mut lo, mut hi) = (*first, *first);
    for p in rest {
        lo = (lo.0.min(p.0), lo.1.min(p.1));
        hi = (hi.0.max(p.0), hi.1.max(p.1));
    }
    // A selection far off screen still yields a rectangle; the canvas clips it.
    let clamp = |v: f32| v.clamp(-1.0e6, 1.0e6).floor() as i64;
    (lo.0.is_finite() && lo.1.is_finite() && hi.0.is_finite() && hi.1.is_finite())
        .then(|| (clamp(lo.0), clamp(lo.1), clamp(hi.0), clamp(hi.1)))
}

/// An RGBA8 image being drawn on; every write is clipped to it.
struct Canvas<'a> {
    rgba: &'a mut [u8],
    width: i64,
    height: i64,
    written: u64,
}

impl Canvas<'_> {
    fn put(&mut self, x: i64, y: i64, color: [u8; 4]) -> bool {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return false;
        }
        let at = ((y * self.width + x) * 4) as usize;
        if self.rgba[at..at + 4] != color {
            self.rgba[at..at + 4].copy_from_slice(&color);
            self.written += 1;
        }
        true
    }

    /// A filled rectangle `x0..x1` × `y0..y1` (exclusive ends); whether any pixel was on the image.
    fn fill(&mut self, x0: i64, y0: i64, x1: i64, y1: i64, color: [u8; 4]) -> bool {
        let (x0, x1) = (x0.max(0), x1.min(self.width));
        let (y0, y1) = (y0.max(0), y1.min(self.height));
        let mut any = false;
        for y in y0..y1 {
            for x in x0..x1 {
                any |= self.put(x, y, color);
            }
        }
        any
    }

    /// The outline of the inclusive rectangle `rect`, `thickness` pixels wide, inside it.
    fn rect_outline(
        &mut self,
        (x0, y0, x1, y1): (i64, i64, i64, i64),
        thickness: i64,
        color: [u8; 4],
    ) -> bool {
        let t = thickness.max(1);
        let mut any = false;
        any |= self.fill(x0, y0, x1 + 1, y0 + t, color);
        any |= self.fill(x0, y1 + 1 - t, x1 + 1, y1 + 1, color);
        any |= self.fill(x0, y0, x0 + t, y1 + 1, color);
        any |= self.fill(x1 + 1 - t, y0, x1 + 1, y1 + 1, color);
        any
    }

    /// `text` centered above the point `(x, y)` on a backing box, at `scale` pixels per font pixel.
    /// Each pixel of the box is written once (glyph or backing).
    fn label(&mut self, x: f32, y: f32, text: &str, scale: i64) -> bool {
        let chars: Vec<char> = text.chars().collect();
        if chars.is_empty() || !x.is_finite() || !y.is_finite() {
            return false;
        }
        let rows: Vec<[u8; 7]> = chars
            .iter()
            .map(|c| regia_render::boot::font_5x7_rows(*c))
            .collect();
        // In font pixels: 5 columns + 1 gap per glyph, 7 rows, a 1-pixel margin all round.
        let cols = chars.len() as i64 * 6 + 1;
        let lines = 7 + 2;
        let left = (x.clamp(-1.0e6, 1.0e6) as i64) - cols * scale / 2;
        let top = (y.clamp(-1.0e6, 1.0e6) as i64) - (lines + 2) * scale;
        let glyph_at = |fx: i64, fy: i64| -> bool {
            let (gx, gy) = (fx - 1, fy - 1);
            if gx < 0 || !(0..7).contains(&gy) || gx % 6 == 5 {
                return false;
            }
            let Some(bits) = rows.get((gx / 6) as usize) else {
                return false;
            };
            bits[gy as usize] & (0b10000 >> (gx % 6)) != 0
        };
        let mut any = false;
        for py in top.max(0)..(top + lines * scale).min(self.height) {
            for px in left.max(0)..(left + cols * scale).min(self.width) {
                let (fx, fy) = ((px - left) / scale, (py - top) / scale);
                let color = if glyph_at(fx, fy) {
                    LABEL_COLOR
                } else {
                    LABEL_BACKING
                };
                any |= self.put(px, py, color);
            }
        }
        any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn view() -> MarkView {
        MarkView {
            eye: [0.0, 0.0, 5.0],
            target: [0.0, 0.0, 0.0],
            up: [0.0, 1.0, 0.0],
            fov_y: std::f32::consts::FRAC_PI_3,
            near: 0.1,
            far: 100.0,
        }
    }

    fn named(world: &mut World, name: &str, at: [f32; 3]) -> Entity {
        let transform = regia_scene::Transform::from_translation(Vec3::from_array(at));
        world
            .spawn((
                GlobalTransform(transform.compute_affine()),
                regia_scene::components::Name::new(name),
            ))
            .id()
    }

    fn colored(rgba: &[u8], color: [u8; 4]) -> usize {
        rgba.as_chunks::<4>().0.iter().filter(|p| **p == color).count()
    }

    /// The colors the lavapipe test (`tests/seeing_selection_labels.rs`) inlines.
    #[test]
    fn colors_match_the_library() {
        assert_eq!(SELECTION_COLOR, [255, 64, 200, 255]);
        assert_eq!(LABEL_COLOR, [255, 255, 255, 255]);
        assert_eq!(LABEL_BACKING, [16, 16, 16, 255]);
    }

    #[test]
    fn the_origin_projects_to_the_image_center_and_behind_the_eye_to_none() {
        let v = view();
        let (x, y) = v.project([0.0, 0.0, 0.0], 200, 100).expect("in front");
        assert!((x - 100.0).abs() < 1e-3 && (y - 50.0).abs() < 1e-3, "{x} {y}");
        // Up in the world is up in the picture (smaller y), right is right.
        let (rx, uy) = v.project([1.0, 1.0, 0.0], 200, 100).expect("in front");
        assert!(rx > 100.0 && uy < 50.0, "{rx} {uy}");
        assert_eq!(v.project([0.0, 0.0, 10.0], 200, 100), None);
    }

    #[test]
    fn split_keeps_mark_names_once_and_passes_the_rest_on() {
        let (marks, others) = split_overlays(&[
            json!("labels"),
            json!("grid"),
            json!("labels"),
            json!("selection"),
        ]);
        assert_eq!(marks, vec!["labels", "selection"]);
        assert_eq!(others, vec![json!("grid")]);
    }

    #[test]
    fn labels_draw_the_name_above_the_origin_and_nothing_without_names() {
        let mut world = World::new();
        let e = named(&mut world, "Crate", [0.0, 0.0, 0.0]);
        let labels = plan(&mut world, &["labels"], &json!({}), view()).expect("plan");
        assert_eq!(labels.marks.len(), 1);
        assert!(
            matches!(&labels.marks[0], Mark::Label { entity, text, .. } if *entity == e && text == "Crate")
        );
        let mut rgba = vec![0u8; 200 * 100 * 4];
        let counts = draw(&mut rgba, 200, 100, &labels);
        assert_eq!(counts.labels, 1);
        assert!(colored(&rgba, LABEL_COLOR) > 20, "the glyph pixels");
        assert!(colored(&rgba, LABEL_BACKING) > 50, "the backing box");
        // Everything drawn sits above the origin's row (y = 50).
        for (i, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
            if *px != [0, 0, 0, 0] {
                assert!(i / 200 < 50, "pixel {i} below the origin");
            }
        }
        let mut bare = World::new();
        bare.spawn(GlobalTransform::default());
        let empty = plan(&mut bare, &["labels"], &json!({}), view()).expect("plan");
        assert!(empty.marks.is_empty());
    }

    #[test]
    fn selection_outlines_the_named_entity_from_params_or_the_resource() {
        let mut world = World::new();
        let a = named(&mut world, "A", [-1.0, 0.0, 0.0]);
        let b = named(&mut world, "B", [1.0, 0.0, 0.0]);
        // By name in the call.
        let by_name = plan(&mut world, &["selection"], &json!({ "selection": ["B"] }), view()).expect("plan");
        assert!(matches!(by_name.marks.as_slice(), [Mark::Outline { entity, .. }] if *entity == b));
        let mut rgba = vec![0u8; 200 * 100 * 4];
        let counts = draw(&mut rgba, 200, 100, &by_name);
        assert_eq!(counts.outlines, 1);
        let drawn: Vec<usize> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, p)| **p == SELECTION_COLOR)
            .map(|(i, _)| i % 200)
            .collect();
        assert!(!drawn.is_empty());
        assert!(
            drawn.iter().all(|x| *x > 100),
            "B is right of the center: {drawn:?}"
        );
        // By bits, and from the resource when the call names none.
        let by_bits = plan(
            &mut world,
            &["selection"],
            &json!({ "selection": [a.to_bits()] }),
            view(),
        )
        .expect("plan");
        assert!(matches!(by_bits.marks.as_slice(), [Mark::Outline { entity, .. }] if *entity == a));
        world.insert_resource(SeeingSelection(vec![a, b]));
        let from_resource = plan(&mut world, &["selection"], &json!({}), view()).expect("plan");
        assert_eq!(from_resource.marks.len(), 2);
        // An empty selection draws nothing; it is not an error.
        world.insert_resource(SeeingSelection::default());
        assert!(
            plan(&mut world, &["selection"], &json!({}), view())
                .expect("plan")
                .marks
                .is_empty()
        );
    }

    #[test]
    fn a_bad_selection_is_refused_with_the_documented_codes() {
        let mut world = World::new();
        named(&mut world, "A", [0.0, 0.0, 0.0]);
        let code = |r: Result<MarkPlan, RpcError>| {
            r.expect_err("refused")
                .data
                .and_then(|d| d["code"].as_str().map(str::to_string))
        };
        let mut w = |p: Value| plan(&mut world, &["selection"], &p, view());
        assert_eq!(
            code(w(json!({ "selection": ["Nobody"] }))).as_deref(),
            Some("F0003")
        );
        assert_eq!(
            code(w(json!({ "selection": [123_456_789_u64] }))).as_deref(),
            Some("F0003")
        );
        assert_eq!(code(w(json!({ "selection": [true] }))).as_deref(), Some("F0002"));
        assert_eq!(code(w(json!({ "selection": "A" }))).as_deref(), Some("F0002"));
    }

    fn code_of(outcome: Outcome) -> Option<String> {
        match outcome {
            Outcome::Done(Err(err)) => err.data.and_then(|d| d["code"].as_str().map(str::to_string)),
            Outcome::Done(Ok(value)) => panic!("answered {value}"),
            Outcome::Deferred => panic!("deferred"),
        }
    }

    /// The wrapper answers the marks' errors first, passes other overlay names to the plain
    /// screenshot (which draws `grid` itself since ADR-7217: `F0011`, no renderer in a bare
    /// world) and leaves calls without marks alone.
    #[test]
    fn the_wrapper_plans_marks_first_and_passes_the_rest_on() {
        let call = |params: Value| {
            let mut world = World::new();
            let (reply, _answers) = crossbeam_channel::unbounded();
            code_of(screenshot(&mut world, &params, json!(1), reply))
        };
        assert_eq!(
            call(json!({ "overlays": ["labels"] })).as_deref(),
            Some("F0003"),
            "no view"
        );
        assert_eq!(
            call(json!({ "overlays": ["grid", "selection"] })).as_deref(),
            Some("F0003")
        );
        assert_eq!(call(json!({ "overlays": ["grid"] })).as_deref(), Some("F0011"));
        assert_eq!(
            call(json!({ "view_mode": "wireframe" })).as_deref(),
            Some("F0013")
        );
        let mut world = World::new();
        let (reply, _answers) = crossbeam_channel::unbounded();
        let Outcome::Done(Err(err)) =
            screenshot(&mut world, &json!({ "overlays": ["labels"] }), json!(1), reply)
        else {
            panic!("refused");
        };
        assert_eq!(
            err.data.as_ref().and_then(|d| d["reason"].as_str()),
            Some("screenshot_no_view"),
            "{err:?}"
        );
    }

    /// A reply's PNG gets the marks; `overlay_pixels` adds to a count already there.
    #[test]
    fn draw_over_reply_round_trips_the_png_and_adds_the_counts() {
        let mut world = World::new();
        named(&mut world, "Crate", [0.0, 0.0, 0.0]);
        let plan = plan(&mut world, &["labels"], &json!({}), view()).expect("plan");
        let img = regia_render::CapturedImage {
            width: 120,
            height: 60,
            rgba: vec![40; 120 * 60 * 4],
        };
        let b64 = crate::image::png_base64(&img).expect("png");
        let mut reply = json!({ "width": 120, "height": 60, "png_base64": b64, "overlay_pixels": 7 });
        draw_over_reply(&mut reply, &plan).expect("drawn");
        assert_eq!(reply["marks"], json!({ "outlines": 0, "labels": 1 }));
        let drawn = reply["overlay_pixels"].as_u64().expect("count");
        let png = crate::image::base64_decode(reply["png_base64"].as_str().expect("png")).expect("b64");
        let out = crate::image::decode_png_rgba_within(&png, 4096).expect("decode");
        let changed = out
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| **p != [40, 40, 40, 40])
            .count() as u64;
        assert!(changed > 50, "{changed}");
        assert_eq!(drawn, 7 + changed, "the screenshot's own count plus the marks'");
        let mut broken = json!({ "png_base64": "not base64!" });
        assert!(draw_over_reply(&mut broken, &plan).is_err());
    }

    /// ADR-16282: marks are drawn on the full-size PNG, then the reply is encoded as asked: the
    /// PNG key is replaced by `jpeg_base64`, the size is the scaled one and `scaled_from` the
    /// captured one.
    #[test]
    fn marks_are_drawn_before_the_jpeg_downscale() {
        let mut world = World::new();
        named(&mut world, "Crate", [0.0, 0.0, 0.0]);
        let plan = plan(&mut world, &["labels"], &json!({}), view()).expect("plan");
        let img = regia_render::CapturedImage {
            width: 120,
            height: 60,
            rgba: vec![40; 120 * 60 * 4],
        };
        let b64 = crate::image::png_base64(&img).expect("png");
        let mut reply = json!({ "width": 120, "height": 60, "mime": "image/png", "png_base64": b64 });
        let encoding = crate::image::ReplyEncoding {
            format: crate::image::ImageFormat::Jpeg,
            max_width: Some(64),
        };
        draw_over_reply_as(&mut reply, &plan, encoding).expect("drawn");
        assert!(reply.get("png_base64").is_none(), "{reply}");
        assert_eq!(reply["mime"], "image/jpeg");
        assert_eq!(
            (reply["width"].as_u64(), reply["height"].as_u64()),
            (Some(64), Some(32))
        );
        assert_eq!(reply["scaled_from"], json!([120, 60]));
        assert_eq!(reply["marks"], json!({ "outlines": 0, "labels": 1 }));
        assert!(
            reply["overlay_pixels"].as_u64().is_some_and(|n| n > 50),
            "counted at full size"
        );
        let bytes = crate::image::base64_decode(reply["jpeg_base64"].as_str().expect("jpeg")).expect("b64");
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
    }

    #[test]
    fn marks_off_the_image_or_behind_the_eye_draw_nothing_and_never_panic() {
        let mut world = World::new();
        named(&mut world, "Behind", [0.0, 0.0, 20.0]);
        named(&mut world, "Far left", [-1.0e9, 0.0, 0.0]);
        let plan = plan(
            &mut world,
            &["labels", "selection"],
            &json!({ "selection": ["Behind"] }),
            view(),
        )
        .expect("plan");
        let mut rgba = vec![0u8; 64 * 32 * 4];
        let counts = draw(&mut rgba, 64, 32, &plan);
        assert_eq!((counts.labels, counts.outlines), (0, 0), "{counts:?}");
        assert!(rgba.iter().all(|b| *b == 0));
        // A short buffer is left alone.
        let mut short = vec![0u8; 8];
        assert_eq!(draw(&mut short, 64, 32, &plan), MarkCounts::default());
    }
}
