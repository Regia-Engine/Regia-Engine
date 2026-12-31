// SPDX-License-Identifier: MPL-2.0
//! Picking, dab sampling and document commits shared by mesh brushes.

use std::fmt;

use regia_agent::protocol::RpcError;
use regia_core::math::{Affine3A, Vec2, Vec3};
use regia_ecs::prelude::{Entity, World};
use regia_pick::FaceCull;
use serde_json::Value;

use crate::command::{EditorCommand, UndoStack};
use crate::picking::PickHit;
use crate::views::ViewCamera;

/// Radial falloff shared with sphere edits on cloth maps.
pub use regia::physics::cloth::maps::Falloff;

/// Maximum number of input points in one stroke.
pub const MAX_STROKE_POINTS: usize = 4096;
/// Maximum number of dabs in one stroke, including interpolated dabs.
pub const MAX_STROKE_DABS: usize = 16_384;

/// A valid world-space brush ray, with a unit direction.
#[derive(Clone, Copy, Debug)]
pub struct BrushRay {
    origin: Vec3,
    direction: Vec3,
}

impl BrushRay {
    /// Creates a ray from a finite origin and a nonzero direction.
    #[must_use]
    pub fn new(origin: Vec3, direction: Vec3) -> Option<Self> {
        if !origin.is_finite() {
            return None;
        }
        Some(Self {
            origin,
            direction: direction.try_normalize()?,
        })
    }

    /// Creates a ray through a finite pane-local pixel inside the pane.
    #[must_use]
    pub fn at_pixel(view: &ViewCamera, size: Vec2, pixel: Vec2) -> Option<Self> {
        if !size.is_finite() || !pixel.cmpge(Vec2::ZERO).all() || !pixel.cmplt(size).all() {
            return None;
        }
        let (origin, direction) = view.ray(pixel, size);
        Self::new(origin, direction)
    }

    /// Returns the world-space near-plane point and direction.
    #[must_use]
    pub fn parts(self) -> (Vec3, Vec3) {
        (self.origin, self.direction)
    }

    /// Picks the nearest drawn mesh that passes `filter`, using the viewport's mesh transforms
    /// and skinning. `filter` receives each candidate mesh entity.
    #[must_use]
    pub fn pick_drawn(
        self,
        world: &World,
        cull: FaceCull,
        filter: &dyn Fn(Entity) -> bool,
    ) -> Option<PickHit> {
        let _span = tracing::info_span!(target: "regia_editor", "mesh_brush_pick_drawn").entered();
        crate::picking::raycast_world(world, self.origin, self.direction, cull, &|entity| {
            filter(entity) && crate::picking::draws_in_viewport(world, entity)
        })
    }

    /// Picks an indexed mesh supplied in model space. The returned hit remains in that space.
    /// Singular transforms and triangles with missing vertices are skipped.
    #[must_use]
    pub fn pick_indexed(
        self,
        model: Affine3A,
        positions: &[Vec3],
        triangles: &[[u32; 3]],
    ) -> Option<IndexedBrushHit> {
        let _span = tracing::info_span!(target: "regia_editor", "mesh_brush_pick_indexed").entered();
        let determinant = model.matrix3.determinant();
        if determinant == 0.0 || !determinant.is_finite() {
            return None;
        }
        let inverse = model.inverse();
        let origin = inverse.transform_point3(self.origin);
        let direction = inverse.transform_vector3(self.direction);
        if !origin.is_finite() || !direction.is_finite() {
            return None;
        }
        let mut nearest = None;
        let mut distance = f32::INFINITY;
        for &indices in triangles {
            let [Some(&a), Some(&b), Some(&c)] = indices.map(|i| positions.get(i as usize)) else {
                continue;
            };
            if let Some(hit) = regia_pick::ray_triangle(origin, direction, a, b, c, FaceCull::None)
                && hit.t < distance
            {
                distance = hit.t;
                nearest = Some(IndexedBrushHit {
                    position: origin + direction * hit.t,
                    indices,
                });
            }
        }
        nearest.filter(|hit| hit.position.is_finite())
    }
}

/// Picks each pane pixel in order, retaining misses so a brush can break the segment between hits.
pub fn pick_path<'a, T>(
    view: &'a ViewCamera,
    size: Vec2,
    pixels: &'a [[f32; 2]],
    mut intersect: impl FnMut(BrushRay) -> Option<T> + 'a,
) -> impl Iterator<Item = Option<T>> + 'a {
    pixels
        .iter()
        .map(move |&pixel| BrushRay::at_pixel(view, size, Vec2::from_array(pixel)).and_then(&mut intersect))
}

/// An indexed brush mesh's nearest triangle hit, in the mesh's model space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexedBrushHit {
    /// The brush center before any spacing interpolation.
    pub position: Vec3,
    /// The three vertices of the hit face.
    pub indices: [u32; 3],
}

/// The validated shape and strength used to generate a stroke's dabs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Brush {
    radius: f32,
    falloff: Falloff,
    spacing: f32,
    strength: f32,
}

impl Brush {
    /// Constructs a brush in the caller's paint space. `None` spacing means one quarter of
    /// `radius`. Zero spacing emits exactly the supplied points.
    ///
    /// # Errors
    /// Rejects a nonpositive radius, negative spacing, strength outside `0..=1`, or non-finite input.
    pub fn new(
        radius: f32,
        falloff: Falloff,
        spacing: Option<f32>,
        strength: f32,
    ) -> Result<Self, StrokeError> {
        if !radius.is_finite() || radius <= 0.0 {
            return Err(StrokeError::Radius);
        }
        let spacing = spacing.unwrap_or(radius * 0.25);
        if !spacing.is_finite() || spacing < 0.0 {
            return Err(StrokeError::Spacing);
        }
        if !(0.0..=1.0).contains(&strength) {
            return Err(StrokeError::Strength);
        }
        Ok(Self {
            radius,
            falloff,
            spacing,
            strength,
        })
    }

    fn dab(self, position: Vec3, pressure: f32) -> Dab {
        Dab {
            position,
            radius: self.radius,
            falloff: self.falloff,
            strength: self.strength * pressure,
        }
    }
}

/// An application of the brush at one point, with pressure included in its strength.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dab {
    /// Brush center in the input point's coordinate space.
    pub position: Vec3,
    /// Footprint radius in the same units as the position.
    pub radius: f32,
    /// Radial falloff inside the footprint.
    pub falloff: Falloff,
    /// Brush strength scaled by this dab's pressure.
    pub strength: f32,
}

impl Dab {
    /// Returns the blend weight at `distance` from the center.
    #[must_use]
    pub fn weight(self, distance: f32) -> f32 {
        self.falloff.weight(distance / self.radius) * self.strength
    }
}

/// An invalid or overlong brush stroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeError {
    /// No points were captured.
    Empty,
    /// A point has a non-finite position.
    Position,
    /// Pressure is outside `0..=1`.
    Pressure,
    /// The radius is non-finite or nonpositive.
    Radius,
    /// Spacing is non-finite or negative.
    Spacing,
    /// Strength is outside `0..=1`.
    Strength,
    /// The input point limit was reached.
    PointLimit,
    /// The expanded dab limit was reached.
    DabLimit,
}

impl fmt::Display for StrokeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("a stroke needs at least one point"),
            Self::Position => f.write_str("stroke points must be finite"),
            Self::Pressure => f.write_str("stroke pressure must be in 0..=1"),
            Self::Radius => f.write_str("`radius` must be finite and positive"),
            Self::Spacing => f.write_str("`spacing` must be finite and nonnegative"),
            Self::Strength => f.write_str("`strength` must be in 0..=1"),
            Self::PointLimit => write!(f, "a stroke has at most {MAX_STROKE_POINTS} points"),
            Self::DabLimit => write!(f, "a stroke expands to at most {MAX_STROKE_DABS} dabs"),
        }
    }
}

impl std::error::Error for StrokeError {}

#[derive(Clone, Copy, Debug)]
struct StrokePoint {
    position: Vec3,
    pressure: f32,
    starts_segment: bool,
}

/// Bounded buffer of brush hits for one gesture. Tools can split a gesture at misses or at target
/// changes while retaining one undo entry for the gesture.
#[derive(Debug, Default)]
pub struct Stroke {
    points: Vec<StrokePoint>,
    start_segment: bool,
}

impl Stroke {
    /// Returns the number of accepted points.
    #[must_use]
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// Returns whether the gesture has no hits yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Prevents interpolation between the last point and the next point.
    pub fn break_segment(&mut self) {
        self.start_segment = true;
    }

    pub(crate) fn repeats_last_hit(&self, position: Vec3, pressure: f32) -> bool {
        !self.start_segment
            && self
                .points
                .last()
                .is_some_and(|last| last.position == position && last.pressure == pressure)
    }

    /// Appends a hit with normalized pressure. A pointer with no pressure reading uses `1.0`.
    ///
    /// # Errors
    /// Rejects non-finite positions, pressure outside `0..=1`, and points beyond the input cap.
    pub fn push(&mut self, position: Vec3, pressure: f32) -> Result<(), StrokeError> {
        if self.points.len() == MAX_STROKE_POINTS {
            return Err(StrokeError::PointLimit);
        }
        if !position.is_finite() {
            return Err(StrokeError::Position);
        }
        if !(0.0..=1.0).contains(&pressure) {
            return Err(StrokeError::Pressure);
        }
        self.points.push(StrokePoint {
            position,
            pressure,
            starts_segment: std::mem::take(&mut self.start_segment),
        });
        Ok(())
    }

    /// Emits each supplied hit and the equally spaced intermediate dabs. Spacing is a maximum
    /// interval along a linear segment. A tool that requires centers on individual triangles
    /// can reproject the intermediate centers onto its target before applying the dabs.
    ///
    /// # Errors
    /// An empty stroke or a stroke that would exceed the dab cap.
    pub fn dabs(&self, brush: Brush) -> Result<Vec<Dab>, StrokeError> {
        self.dabs_with(brush, crate::brush_stroke::StrokeSettings::default())
    }

    /// [`Self::dabs`] with the shared stroke settings.
    ///
    /// Default settings keep the previous placement. Any other settings resample through the
    /// shared stroke engine. Pressure can then change a dab's radius as well as its strength.
    ///
    /// # Errors
    /// An empty stroke or a stroke that would exceed the dab cap.
    pub fn dabs_with(
        &self,
        brush: Brush,
        settings: crate::brush_stroke::StrokeSettings,
    ) -> Result<Vec<Dab>, StrokeError> {
        let _span = tracing::debug_span!("mesh_brush_dabs", points = self.len()).entered();
        if self.points.is_empty() {
            return Err(StrokeError::Empty);
        }
        let points: Vec<crate::brush_stroke::InputPoint> = self
            .points
            .iter()
            .map(|point| crate::brush_stroke::InputPoint {
                position: point.position,
                pressure: point.pressure,
                starts_segment: point.starts_segment,
            })
            .collect();
        if settings.is_passthrough() {
            return crate::brush_stroke::expand_legacy(&points, brush.spacing, MAX_STROKE_DABS)
                .map_err(expand_error)
                .map(|samples| {
                    samples
                        .into_iter()
                        .map(|(position, pressure)| brush.dab(position, pressure))
                        .collect()
                });
        }
        crate::brush_stroke::expand_dabs(
            &points,
            brush.radius,
            brush.strength,
            brush.spacing,
            settings,
            MAX_STROKE_DABS,
        )
        .map_err(expand_error)
        .map(|samples| {
            samples
                .into_iter()
                .map(|sample| Dab {
                    position: sample.position,
                    radius: sample.radius,
                    falloff: brush.falloff,
                    strength: sample.strength,
                })
                .collect()
        })
    }
}

fn expand_error(error: crate::brush_stroke::ExpandError) -> StrokeError {
    match error {
        crate::brush_stroke::ExpandError::Empty => StrokeError::Empty,
        crate::brush_stroke::ExpandError::DabLimit => StrokeError::DabLimit,
    }
}

/// Separates a live stroke from neighboring commands in the global undo stack. Live tools call
/// this at the start and end of a drag while letting their existing commands coalesce within it.
pub fn seal_stroke(world: &mut World) {
    world.get_resource_or_insert_with(UndoStack::new).seal();
}

/// Applies a prepared stroke as one command on the global undo stack. Callers omit no-op strokes.
pub fn commit_stroke(world: &mut World, mut command: impl EditorCommand + 'static) {
    command.apply_or_unwind(world);
    crate::undo_agent::push_discrete(world, Box::new(command));
}

/// Reads a pressure update at this pointer position, when the input backend supplies one.
pub(crate) fn pointer_pressure(events: &[egui::Event], pointer: egui::Pos2) -> Option<f32> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            egui::Event::Touch {
                phase: egui::TouchPhase::Start | egui::TouchPhase::Move,
                pos,
                force,
                ..
            } if *pos == pointer => force.filter(|pressure| pressure.is_finite()),
            _ => None,
        })
        .map(|pressure| pressure.clamp(0.0, 1.0))
}

/// Parses bounded, exact-length vectors for brush RPCs before they edit the world.
pub(crate) fn rpc_points<const N: usize>(
    params: &Value,
    key: &str,
    invalid_stroke: impl Fn(StrokeError) -> RpcError,
) -> Result<Vec<[f32; N]>, RpcError> {
    let points = params
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be an array of points")))?;
    if points.is_empty() {
        return Err(invalid_stroke(StrokeError::Empty));
    }
    if points.len() > MAX_STROKE_POINTS {
        return Err(invalid_stroke(StrokeError::PointLimit));
    }
    points
        .iter()
        .map(|point| {
            let bad_point =
                || RpcError::invalid_params(format!("each `{key}` point needs {N} finite numbers"));
            let values = point.as_array().filter(|p| p.len() == N).ok_or_else(bad_point)?;
            let mut coordinates = [0.0; N];
            for (coordinate, value) in coordinates.iter_mut().zip(values) {
                *coordinate = value.as_f64().ok_or_else(bad_point)? as f32;
                if !coordinate.is_finite() {
                    return Err(invalid_stroke(StrokeError::Position));
                }
            }
            Ok(coordinates)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f10_mesh_dabs_preserve_endpoints_spacing_and_falloff() {
        let mut stroke = Stroke::default();
        stroke.push(Vec3::ZERO, 0.0).expect("start");
        stroke.push(Vec3::X, 1.0).expect("end");
        stroke.break_segment();
        stroke.push(Vec3::X * 10.0, 0.5).expect("next segment");
        let brush = Brush::new(2.0, Falloff::Linear, Some(0.5), 0.5).expect("brush");
        let dabs = stroke.dabs(brush).expect("dabs");
        assert_eq!(dabs.len(), 4);
        assert_eq!(dabs[1].position, Vec3::X * 0.5);
        assert_eq!(dabs[1].weight(1.0), 0.125);
        assert_eq!(dabs[2].position, Vec3::X);
        assert_eq!(dabs[2].weight(3.0), 0.0);
        assert_eq!(dabs[3].position, Vec3::X * 10.0);
    }

    #[test]
    fn f10_mesh_dabs_refuse_an_overflow_before_allocating() {
        let mut stroke = Stroke::default();
        assert_eq!(stroke.push(Vec3::ZERO, f32::NAN), Err(StrokeError::Pressure));
        stroke.push(-Vec3::X * f32::MAX, 1.0).expect("start");
        stroke.push(Vec3::X * f32::MAX, 1.0).expect("end");
        let brush = Brush::new(1.0, Falloff::Hard, Some(0.01), 1.0).expect("brush");
        assert_eq!(stroke.dabs(brush), Err(StrokeError::DabLimit));
    }
}
