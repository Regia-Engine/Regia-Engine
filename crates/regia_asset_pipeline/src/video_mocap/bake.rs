// SPDX-License-Identifier: MPL-2.0
//! From smooth motion to a clip: turned to face −z, started at the origin, with the walk itself on
//! the root joint and a contact curve per foot.

use regia_animation::AnimationClip;
use regia_animation::clip::{JointTrack, NamedCurve, RootMotionMode, RootMotionTrack, TrackCurve};
use regia_animation::foot_ik::contact::{contact_curve, contact_curve_name};
use regia_core::glam::{DQuat, DVec3};
use regia_core::math::{Quat, Vec3};

use super::body::{Body, FOOT_NAMES, joint, parent};
use super::linalg::{Penalty, Smoother, lambda_for_cutoff};
use super::refine::Section;
use super::torso::near;

/// How long the performer's first heading is averaged, seconds.
const FACING_TIME: f64 = 0.5;
/// What the root joint carries: motion slower than this many hertz. Sway and bob stay in the hips.
const ROOT_HZ: f64 = 1.0;

/// Bakes one stretch.
#[must_use]
pub fn bake(body: &Body, section: &Section) -> AnimationClip {
    let rate = section.rate;
    let count = section.pelvis.len();
    let opening = ((FACING_TIME * rate) as usize).clamp(1, count.max(1));
    let forward: DVec3 = section
        .rotations
        .iter()
        .take(opening)
        .map(|r| r[joint::HIPS] * DVec3::NEG_Z)
        .sum();
    let turn = DQuat::from_rotation_y((-forward.x).atan2(-forward.z)).inverse();
    let origin = section
        .pelvis
        .first()
        .map_or(DVec3::ZERO, |p| DVec3::new(p.x, 0.0, p.z));

    let mut channels = [
        section.pelvis.iter().map(|p| p.x).collect::<Vec<f64>>(),
        section.pelvis.iter().map(|p| p.z).collect(),
    ];
    let smoother = Smoother::new(
        &vec![1.0; count],
        lambda_for_cutoff(ROOT_HZ, rate),
        Penalty::Second,
    );
    for channel in &mut channels {
        smoother.apply(channel);
    }
    let times: Vec<f32> = (0..count).map(|i| (i as f64 / rate) as f32).collect();
    let mut translations = [Vec::with_capacity(count), Vec::with_capacity(count)];
    let mut rotations: Vec<Vec<Quat>> = (0..joint::COUNT).map(|_| Vec::with_capacity(count)).collect();
    let [root_x, root_z] = &channels;
    let frames = section.rotations.iter().zip(&section.pelvis);
    for ((object, pelvis), (x, z)) in frames.zip(root_x.iter().zip(root_z)) {
        let root = turn * (DVec3::new(*x, 0.0, *z) - origin);
        let pelvis = turn * (*pelvis - origin);
        let hips = pelvis + turn * object[joint::HIPS] * (body.rest[joint::HIPS] - body.pelvis());
        translations[0].push(root.as_vec3());
        translations[1].push((hips - root).as_vec3());
        for (j, out) in rotations.iter_mut().enumerate() {
            let local = match parent(j) {
                None => DQuat::IDENTITY,
                Some(joint::ROOT) => turn * object[j],
                Some(p) => object[p].inverse() * object[j],
            }
            .normalize();
            let before = out.last().map_or(DQuat::IDENTITY, |q: &Quat| q.as_dquat());
            out.push(near(before, local).as_quat());
        }
    }
    let [root, hips] = translations;
    let mut clip = AnimationClip::empty("capture", times.last().copied().unwrap_or(0.0));
    clip.sample_rate = rate as f32;
    let mut moves = [Some(root), Some(hips)];
    clip.tracks = rotations
        .into_iter()
        .enumerate()
        .map(|(j, turns)| JointTrack {
            joint: j as u32,
            translations: match moves.get_mut(j).and_then(Option::take) {
                Some(values) => keys(&times, values),
                None => TrackCurve::Static(body.offset(j).as_vec3()),
            },
            rotations: if j == joint::ROOT {
                TrackCurve::Static(Quat::IDENTITY)
            } else {
                keys(&times, turns)
            },
            scales: TrackCurve::Static(Vec3::ONE),
        })
        .collect();
    clip.curves = FOOT_NAMES
        .iter()
        .zip(&section.contacts)
        .map(|(foot, on)| NamedCurve {
            name: contact_curve_name(foot),
            curve: contact_curve(&times, on),
            pre: Default::default(),
            post: Default::default(),
        })
        .collect();
    clip.root_motion = Some(RootMotionTrack {
        joint: joint::ROOT as u32,
        mode: RootMotionMode::XZ,
    });
    clip
}

fn keys<T: Copy>(times: &[f32], values: Vec<T>) -> TrackCurve<T> {
    TrackCurve::Animated {
        times: times.to_vec(),
        values,
        exact_rotation: false,
    }
}
