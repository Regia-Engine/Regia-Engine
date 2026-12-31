// SPDX-License-Identifier: MPL-2.0
//! glTF animations as keys a USD time sample can hold.
//!
//! USD interpolates every sample linearly (a quaternion spherically). A glTF step keeps its value
//! with one more key just before the jump, and a cubic spline is sampled.

use std::collections::BTreeMap;

use gltf::animation::{Interpolation, Property};

use super::UsdaError;
use super::accessor;
use super::notes::{Notes, label};

/// Samples each second of a cubic spline.
const SPLINE_RATE: f32 = 30.0;
/// The most samples one spline track becomes, however long it runs.
const MAX_SPLINE_KEYS: usize = 100_000;

/// The keys of one animated value, in time order. Never empty.
pub(super) struct Track {
    rotation: bool,
    pub(super) keys: Vec<(f32, Vec<f32>)>,
}

/// What one clip animates on one node.
#[derive(Default)]
pub(super) struct NodeTracks {
    pub(super) translation: Option<Track>,
    pub(super) rotation: Option<Track>,
    pub(super) scale: Option<Track>,
    pub(super) weights: Option<Track>,
}

/// One glTF animation.
pub(super) struct Clip {
    pub(super) name: String,
    pub(super) fallback: String,
    pub(super) label: String,
    /// By glTF node number.
    pub(super) tracks: BTreeMap<usize, NodeTracks>,
    /// The last key's time in seconds.
    pub(super) end: f32,
}

impl NodeTracks {
    /// The tracks of the node's transform.
    pub(super) fn transform(&self) -> impl Iterator<Item = &Track> {
        [&self.translation, &self.rotation, &self.scale]
            .into_iter()
            .flatten()
    }
}

impl Track {
    /// The value at `time`. It holds the first key's value before it and the last one's after it.
    pub(super) fn at(&self, time: f32) -> Vec<f32> {
        let next = self.keys.partition_point(|(key, _)| *key < time);
        let Some((end, after)) = self.keys.get(next) else {
            return self
                .keys
                .last()
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
        };
        let before = next.checked_sub(1).and_then(|index| self.keys.get(index));
        match before {
            Some((start, before)) if *end > time => {
                let t = (f64::from(time) - f64::from(*start)) / (f64::from(*end) - f64::from(*start));
                mix(before, after, t, self.rotation)
            }
            _ => after.clone(),
        }
    }
}

/// Linear interpolation, or the shorter arc between two rotations.
fn mix(a: &[f32], b: &[f32], t: f64, rotation: bool) -> Vec<f32> {
    let (mut wa, mut wb) = (1.0 - t, t);
    if rotation {
        let dot: f64 = a.iter().zip(b).map(|(a, b)| f64::from(*a) * f64::from(*b)).sum();
        let angle = dot.abs().min(1.0).acos();
        // Close rotations: the arc is a line to within rounding, and its sine is no divisor.
        if angle > 1e-6 {
            wa = (wa * angle).sin() / angle.sin();
            wb = (wb * angle).sin() / angle.sin();
        }
        if dot < 0.0 {
            wb = -wb;
        }
    }
    a.iter()
        .zip(b)
        .map(|(a, b)| (f64::from(*a) * wa + f64::from(*b) * wb) as f32)
        .collect()
}

/// Every animation that moves something. What it cannot take is named in the notes.
pub(super) fn read_clips(
    document: &gltf::Document,
    buffers: &[gltf::buffer::Data],
    notes: &mut Notes,
) -> Result<Vec<Clip>, UsdaError> {
    let mut clips = Vec::new();
    for animation in document.animations() {
        let subject = label("animation", animation.name(), animation.index());
        let mut clip = Clip {
            name: animation.name().unwrap_or("").to_string(),
            fallback: format!("Animation{}", animation.index()),
            label: subject,
            tracks: BTreeMap::new(),
            end: 0.0,
        };
        for channel in animation.channels() {
            read_channel(&channel, buffers, &mut clip, notes)?;
        }
        if clip.tracks.is_empty() {
            notes.add(&clip.label, "not written: it animates nothing");
        } else {
            clips.push(clip);
        }
    }
    Ok(clips)
}

fn read_channel(
    channel: &gltf::animation::Channel<'_>,
    buffers: &[gltf::buffer::Data],
    clip: &mut Clip,
    notes: &mut Notes,
) -> Result<(), UsdaError> {
    let (sampler, target) = (channel.sampler(), channel.target());
    let node = target.node();
    let property = target.property();
    let (what, output) = ("an animation value", sampler.output());
    let values: Vec<Vec<f32>> = match property {
        Property::Translation | Property::Scale => accessor::floats::<3>(&output, buffers, what)?
            .into_iter()
            .map(Vec::from)
            .collect(),
        Property::Rotation => accessor::floats::<4>(&output, buffers, what)?
            .into_iter()
            .map(Vec::from)
            .collect(),
        Property::MorphTargetWeights => {
            let targets = node.mesh().map_or(0, |mesh| target_count(&mesh));
            if targets == 0 {
                notes.add(
                    &clip.label,
                    &format!(
                        "the weights of {} are not written: it has no morph targets",
                        label("node", node.name(), node.index())
                    ),
                );
                return Ok(());
            }
            let values = accessor::floats::<1>(&output, buffers, what)?;
            if !values.len().is_multiple_of(targets) {
                return Err(invalid(
                    "a weight animation does not have one value per morph target",
                ));
            }
            values.as_flattened().chunks(targets).map(Vec::from).collect()
        }
    };
    let times: Vec<f32> = accessor::floats::<1>(&sampler.input(), buffers, "an animation time")?
        .into_iter()
        .flatten()
        .collect();
    let rotation = property == Property::Rotation;
    let track = bake(&times, values, sampler.interpolation(), rotation)?;
    if sampler.interpolation() == Interpolation::CubicSpline {
        notes.add(
            &clip.label,
            "its cubic splines are written as samples, 30 for each second",
        );
    }

    let slot = clip.tracks.entry(node.index()).or_default();
    let slot = match property {
        Property::Translation => &mut slot.translation,
        Property::Rotation => &mut slot.rotation,
        Property::Scale => &mut slot.scale,
        Property::MorphTargetWeights => &mut slot.weights,
    };
    if slot.is_some() {
        notes.add(
            &clip.label,
            &format!(
                "a second {property:?} channel of {} is not written",
                label("node", node.name(), node.index())
            ),
        );
        return Ok(());
    }
    clip.end = track
        .keys
        .last()
        .map_or(clip.end, |(time, _)| clip.end.max(*time));
    *slot = Some(track);
    Ok(())
}

/// How many morph targets a mesh has. glTF gives every primitive of a mesh the same number.
pub(super) fn target_count(mesh: &gltf::Mesh<'_>) -> usize {
    mesh.primitives()
        .map(|primitive| primitive.morph_targets().count())
        .max()
        .unwrap_or(0)
}

fn bake(
    times: &[f32],
    values: Vec<Vec<f32>>,
    interpolation: Interpolation,
    rotation: bool,
) -> Result<Track, UsdaError> {
    let starts = times.first().is_some_and(|first| *first >= 0.0);
    if !starts || !times.is_sorted_by(|a, b| a < b) {
        return Err(invalid("animation times must start at 0 or later and increase"));
    }
    let per_key = if interpolation == Interpolation::CubicSpline {
        3
    } else {
        1
    };
    if times.len().checked_mul(per_key) != Some(values.len()) {
        return Err(invalid("an animation does not have one value per key"));
    }
    // A spline's tangents may be zero. The values themselves must be rotations.
    let mut keyed = values.iter().skip(per_key / 2).step_by(per_key);
    if rotation && keyed.any(|value| length(value) < 1e-6) {
        return Err(invalid("a rotation key has no length"));
    }
    let keys = match interpolation {
        Interpolation::Linear => times.iter().copied().zip(values).collect(),
        Interpolation::Step => step_keys(times, values),
        Interpolation::CubicSpline => spline_keys(times, &values, rotation),
    };
    Ok(Track { rotation, keys })
}

fn step_keys(times: &[f32], values: Vec<Vec<f32>>) -> Vec<(f32, Vec<f32>)> {
    let mut keys: Vec<(f32, Vec<f32>)> = Vec::with_capacity(values.len() * 2);
    for (time, value) in times.iter().copied().zip(values) {
        if let Some((last, held)) = keys.last().filter(|(_, held)| *held != value) {
            let hold = time.next_down();
            if hold > *last {
                keys.push((hold, held.clone()));
            }
        }
        keys.push((time, value));
    }
    keys
}

/// `values` holds three rows for each key: the tangent in, the value, the tangent out.
fn spline_keys(times: &[f32], values: &[Vec<f32>], rotation: bool) -> Vec<(f32, Vec<f32>)> {
    let (rows, _) = values.as_chunks::<3>();
    let most = (MAX_SPLINE_KEYS / times.len().max(1)).max(1);
    let mut keys: Vec<(f32, Vec<f32>)> = Vec::new();
    for (pair, ends) in rows.windows(2).zip(times.windows(2)) {
        let ([_, from, leave], [arrive, to, _]) = (&pair[0], &pair[1]);
        let (start, span) = (f64::from(ends[0]), f64::from(ends[1]) - f64::from(ends[0]));
        let steps = ((span * f64::from(SPLINE_RATE)).ceil() as usize).clamp(1, most);
        keys.push((ends[0], from.clone()));
        for step in 1..steps {
            let t = step as f64 / steps as f64;
            let (t2, t3) = (t * t, t * t * t);
            // The Hermite basis the glTF specification gives, with tangents per second.
            let weights = [
                2.0 * t3 - 3.0 * t2 + 1.0,
                span * (t3 - 2.0 * t2 + t),
                3.0 * t2 - 2.0 * t3,
                span * (t3 - t2),
            ];
            let mut value: Vec<f32> = (0..from.len())
                .map(|at| {
                    let points = [from[at], leave[at], to[at], arrive[at]];
                    let sum: f64 = points.iter().zip(weights).map(|(p, w)| f64::from(*p) * w).sum();
                    sum as f32
                })
                .collect();
            if rotation {
                let length = length(&value);
                if length < 1e-6 {
                    continue;
                }
                for component in &mut value {
                    *component /= length;
                }
            }
            let time = (start + span * t) as f32;
            let after_last = keys.last().is_none_or(|(last, _)| time > *last);
            if after_last && time < ends[1] && value.iter().all(|component| component.is_finite()) {
                keys.push((time, value));
            }
        }
    }
    if let (Some(time), Some([_, value, _])) = (times.last(), rows.last()) {
        keys.push((*time, value.clone()));
    }
    keys
}

fn length(value: &[f32]) -> f32 {
    value
        .iter()
        .map(|component| component * component)
        .sum::<f32>()
        .sqrt()
}

fn invalid(detail: &str) -> UsdaError {
    UsdaError::new("usda_glb_invalid", detail)
}
