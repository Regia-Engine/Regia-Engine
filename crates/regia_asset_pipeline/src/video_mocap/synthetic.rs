// SPDX-License-Identifier: MPL-2.0
//! Films a clip with a virtual camera: the keypoints a perfect detector would report.
//!
//! The motion behind such a source is known exactly, so it measures the stages without a video of
//! a person. The committed sample file is made this way too.

use regia_animation::pose::Pose;
use regia_animation::retarget::{HumanoidBone, RetargetProfile};
use regia_animation::{AnimationClip, Skeleton};
use regia_core::glam::{DQuat, DVec3};
use regia_core::math::Mat4;

use super::body::{Body, joint};
use super::source::{KEYPOINTS, Keypoint2, PersonKeypoints, PoseFrame, SourceInfo};
use super::{KeypointFile, MocapError};

/// The committed sample: three cycles of the demo humanoid's walk, filmed by [`Shot::default`].
pub const SAMPLE: &str = include_str!("sample_walk.keypoints.json");

/// Where the virtual camera stands and how it films.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shot {
    /// Picture width and height, pixels.
    pub image_size: [f64; 2],
    /// Focal length, pixels.
    pub focal: f64,
    /// Direction from the performer to the camera: 0 in front, 90 on the performer's left, degrees.
    pub around: f64,
    /// How far the camera looks down, degrees.
    pub down: f64,
    /// Distance from the middle of the performer's path, meters.
    pub distance: f64,
    /// Pictures per second.
    pub rate: f64,
    /// How long it films, seconds. A clip shorter than that repeats and travels on.
    pub seconds: f64,
}

impl Default for Shot {
    fn default() -> Self {
        Self {
            image_size: [1280.0, 720.0],
            focal: 1100.0,
            around: 65.0,
            down: 10.0,
            distance: 6.5,
            rate: 30.0,
            seconds: 3.0,
        }
    }
}

/// A clip on a humanoid that faces −z in meters, read as keypoint positions.
pub struct Performer<'a> {
    skeleton: &'a Skeleton,
    clip: &'a AnimationClip,
    body: Body,
    /// Shoulders, elbows, wrists, hips, knees, ankles, left before right; then the head.
    joints: [usize; 13],
    pose: Pose,
    globals: Vec<Mat4>,
}

impl<'a> Performer<'a> {
    /// Finds the joints by name.
    ///
    /// # Errors
    ///
    /// [`MocapError::Performer`] naming a missing joint.
    pub fn new(skeleton: &'a Skeleton, clip: &'a AnimationClip) -> Result<Self, MocapError> {
        use HumanoidBone as B;
        let roles = RetargetProfile::guess_humanoid(skeleton).roles;
        let mut joints = [0; 13];
        for (slot, bone) in joints.iter_mut().zip([
            B::LeftUpperArm,
            B::RightUpperArm,
            B::LeftLowerArm,
            B::RightLowerArm,
            B::LeftHand,
            B::RightHand,
            B::LeftUpperLeg,
            B::RightUpperLeg,
            B::LeftLowerLeg,
            B::RightLowerLeg,
            B::LeftFoot,
            B::RightFoot,
            B::Head,
        ]) {
            let found = roles.get(bone.name()).and_then(|name| skeleton.joint_index(name));
            *slot = found.ok_or_else(|| {
                MocapError::Performer(format!("the skeleton has no {:?} joint", bone.name()))
            })? as usize;
        }
        Ok(Self {
            skeleton,
            clip,
            body: Body::from_skeleton(skeleton)?,
            joints,
            pose: skeleton.bind_pose_pose(),
            globals: Vec::new(),
        })
    }

    /// The 17 points at `time`, world space. Past its end the clip repeats and its root travels on.
    pub fn points(&mut self, time: f64) -> [DVec3; KEYPOINTS] {
        let length = f64::from(self.clip.duration).max(1e-3);
        let cycle = (time / length).floor();
        let root = self.clip.root_motion.as_ref().map_or(0, |r| r.joint);
        let travel = self
            .clip
            .tracks
            .iter()
            .find(|t| t.joint == root)
            .map_or(DVec3::ZERO, |t| {
                (t.translations.sample(self.clip.duration) - t.translations.sample(0.0)).as_dvec3()
            });
        self.pose = self.skeleton.bind_pose_pose();
        self.clip
            .sample_pose((time - cycle * length) as f32, &mut self.pose);
        self.skeleton.globals_into(&self.pose, None, &mut self.globals);
        let at = |j: usize| self.globals[j].w_axis.truncate().as_dvec3() + travel * cycle;
        let head = self.joints[12];
        let turn = |m: Mat4| m.to_scale_rotation_translation().1.as_dquat();
        let bind = self.skeleton.bind_globals();
        let head_turn: DQuat = turn(self.globals[head]) * turn(bind[head]).inverse();
        let mut out = [DVec3::ZERO; KEYPOINTS];
        let (face, limbs) = out.split_at_mut(5);
        for (slot, offset) in face.iter_mut().zip(self.body.face) {
            *slot = at(head) + head_turn * offset;
        }
        for (slot, j) in limbs.iter_mut().zip(&self.joints) {
            *slot = at(*j);
        }
        out
    }

    /// Films the performer. The camera stands still and looks at the middle of the path.
    ///
    /// # Errors
    ///
    /// [`MocapError::Camera`] or the frame errors for a shot that cannot be used.
    pub fn film(&mut self, shot: &Shot) -> Result<KeypointFile, MocapError> {
        let info = SourceInfo {
            image_size: shot.image_size,
            focal: Some(shot.focal),
            frames: None,
        };
        info.validate()?;
        let camera = info.camera();
        let middle = |points: [DVec3; KEYPOINTS]| (points[11] + points[12]) * 0.5;
        let mut look = (middle(self.points(0.0)) + middle(self.points(shot.seconds))) * 0.5;
        look.y = 0.55 * self.body.rest[joint::HEAD].y;
        // The camera looks along its own -z; in front of a performer who faces -z it looks along +z.
        let turn = DQuat::from_rotation_y(std::f64::consts::PI + shot.around.to_radians())
            * DQuat::from_rotation_x(-shot.down.to_radians());
        let eye = look + turn * DVec3::Z * shot.distance;
        let count = (shot.seconds * shot.rate).round().max(1.0) as usize;
        let frames = (0..count)
            .map(|i| {
                let time = i as f64 / shot.rate;
                let mut person = PersonKeypoints {
                    id: None,
                    ..PersonKeypoints::default()
                };
                for (slot, p) in person.points.iter_mut().zip(self.points(time)) {
                    let [x, y] = camera.project(turn.inverse() * (p - eye));
                    *slot = Keypoint2 {
                        x,
                        y,
                        confidence: 1.0,
                    };
                }
                PoseFrame {
                    time,
                    people: vec![person],
                }
            })
            .collect();
        KeypointFile::new(shot.image_size, Some(shot.focal), frames)
    }
}
