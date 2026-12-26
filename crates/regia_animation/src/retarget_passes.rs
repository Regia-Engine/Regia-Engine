// SPDX-License-Identifier: MPL-2.0
//! The passes of a baked frame, in order: pose transfer, whole-body solve, IK goals, foot
//! planting. The bake and the quality report run the same ones, so a report describes the clip
//! the bake writes. [`Retargeter::compare_solvers`] measures both solvers on one clip.

use regia_core::math::Vec3;
use serde::Serialize;

use crate::clip::AnimationClip;
use crate::pose::Pose;
use crate::retarget::{HumanoidBone, RetargetSolver, Retargeter, TransferScratch, position_of};
use crate::retarget_goals::{CONTACT_HOLD_MAX_TRAVEL, GoalFrames, GoalScratch, runs};
use crate::retarget_plant::{PlantPass, planted_legs};
use crate::retarget_solve::{BodySolver, limb_scale, ranged_joints, target_joint};

/// A joint counts as past its range from this far on, radians (half a degree).
const LIMIT_HIT: f32 = 0.5 * std::f32::consts::PI / 180.0;

/// State and buffers of the passes over one clip.
pub(crate) struct ClipPasses {
    transfer: TransferScratch,
    joint_scale: Option<(usize, f32)>,
    solver: Option<BodySolver>,
    pub(crate) goal_frames: Option<GoalFrames>,
    goal_scratch: GoalScratch,
    /// Each IK goal's distance from its goal after the last frame's solve.
    pub(crate) residuals: Vec<f32>,
    /// The planter and, per leg, the frames its foot is down.
    plant: Option<(PlantPass, Vec<Vec<bool>>)>,
    dt: f32,
}

impl ClipPasses {
    /// The passes `rt` runs over `clip` at `times`. `joint_scale` is the root-motion joint and its
    /// factor when that differs from the translation scale.
    pub(crate) fn new(
        rt: &Retargeter,
        clip: &AnimationClip,
        times: &[f32],
        joint_scale: Option<(usize, f32)>,
    ) -> Self {
        let plant = rt.foot_plant.then(|| PlantPass::new(rt)).flatten().map(|pass| {
            let ends: Vec<u32> = pass.legs.iter().map(|l| l.source_end).collect();
            let labels = source_contacts(rt, clip, times, &ends);
            (pass, labels)
        });
        ClipPasses {
            transfer: TransferScratch::default(),
            joint_scale,
            solver: (rt.solver == RetargetSolver::WholeBody)
                .then(|| BodySolver::new(rt))
                .flatten(),
            // Goals take the whole clip: contacts need every frame.
            goal_frames: rt
                .has_active_goals()
                .then(|| rt.goal_frames(clip, times, joint_scale)),
            goal_scratch: GoalScratch::default(),
            residuals: Vec::new(),
            plant,
            dt: match times {
                [a, b, ..] => b - a,
                _ => 0.0,
            },
        }
    }

    /// Retarget frame `frame`, whose source pose is `source_pose`, into `out`. Frames run in order.
    pub(crate) fn frame(&mut self, rt: &Retargeter, frame: usize, source_pose: &Pose, out: &mut Pose) {
        rt.retarget_pose_scaled(source_pose, out, self.joint_scale, &mut self.transfer);
        if let Some(solver) = &mut self.solver {
            solver.solve(rt.target(), &self.transfer.source_globals, out);
        }
        if let Some(goals) = &self.goal_frames {
            rt.apply_goals(goals, frame, out, &mut self.goal_scratch, &mut self.residuals);
        }
        if let Some((pass, labels)) = &mut self.plant {
            pass.frame(rt.target(), out, self.dt, |k| {
                labels.get(k).and_then(|l| l.get(frame)).copied().unwrap_or(false)
            });
        }
    }
}

/// The frames each of the source joints `ends` is planted. A run over which the joint travels
/// farther than [`CONTACT_HOLD_MAX_TRAVEL`] is not planted: the clip plays in place and its ground
/// moves.
fn source_contacts(rt: &Retargeter, clip: &AnimationClip, times: &[f32], ends: &[u32]) -> Vec<Vec<bool>> {
    let tracks = joint_tracks(rt.source(), clip, times, ends);
    ends.iter()
        .zip(&tracks)
        .map(|(&end, track)| {
            let mut labels = rt.source_labels(clip, times, end, track);
            for run in runs(&labels) {
                if ground_drift(track, &run) > CONTACT_HOLD_MAX_TRAVEL {
                    labels[run].fill(false);
                }
            }
            labels
        })
        .collect()
}

/// Object-space positions of `joints` in `clip` at `times`, per joint. Values that are not finite
/// read as the origin.
fn joint_tracks(
    skeleton: &crate::skeleton::Skeleton,
    clip: &AnimationClip,
    times: &[f32],
    joints: &[u32],
) -> Vec<Vec<Vec3>> {
    let bind = skeleton.bind_pose_pose();
    let mut pose = bind.clone();
    let mut globals = Vec::new();
    let mut tracks: Vec<Vec<Vec3>> = joints.iter().map(|_| Vec::with_capacity(times.len())).collect();
    for &time in times {
        pose.copy_from(&bind);
        clip.sample_pose(time, &mut pose);
        skeleton.globals_into(&pose, None, &mut globals);
        for (track, &j) in tracks.iter_mut().zip(joints) {
            let p = globals.get(j as usize).map_or(Vec3::ZERO, |m| position_of(*m));
            track.push(if p.is_finite() { p } else { Vec3::ZERO });
        }
    }
    tracks
}

/// The farthest `track` gets along the ground from where it is at the start of `run`.
fn ground_drift(track: &[Vec3], run: &std::ops::Range<usize>) -> f32 {
    let Some(run) = track.get(run.clone()) else {
        return 0.0;
    };
    let start = run.first().copied().unwrap_or(Vec3::ZERO);
    run.iter()
        .map(|p| Vec3::new(p.x - start.x, 0.0, p.z - start.z).length())
        .fold(0.0, f32::max)
}

/// How one solver did on a clip ([`Retargeter::compare_solvers`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SolverQuality {
    /// The farthest a foot gets along the ground from where it landed, over the frames the
    /// source's foot is planted, meters.
    pub foot_slide: f32,
    /// Frames times joints more than half a degree past the joint's range.
    pub joint_limit_hits: u32,
    /// The largest distance of a hand from the source's hand, scaled to the target, meters.
    pub hand_reach_error_max: f32,
    /// The mean of that distance over both hands and all frames, meters.
    pub hand_reach_error_mean: f32,
    /// Frames times feet the source's foot is planted.
    pub planted_frames: u32,
}

/// Both solvers on the same clip ([`Retargeter::compare_solvers`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SolverComparison {
    /// The plain pose transfer.
    pub transfer: SolverQuality,
    /// The whole-body solver.
    pub whole_body: SolverQuality,
}

impl Retargeter {
    /// Bake `clip` with each solver, every other option unchanged, and measure foot slide, joints
    /// past their range and how far the hands end up from the source's.
    #[must_use]
    pub fn compare_solvers(&self, clip: &AnimationClip) -> SolverComparison {
        let _span = tracing::trace_span!("retarget_compare_solvers").entered();
        let quality = |solver| {
            let mut rt = self.clone();
            rt.solver = solver;
            rt.solver_quality(clip)
        };
        SolverComparison {
            transfer: quality(RetargetSolver::Transfer),
            whole_body: quality(RetargetSolver::WholeBody),
        }
    }

    fn solver_quality(&self, clip: &AnimationClip) -> SolverQuality {
        let mut out = SolverQuality::default();
        let baked = self.retarget_clip(clip);
        let step = 1.0 / baked.sample_rate.max(1.0);
        let frames = ((baked.duration / step).round() as usize + 1).min(crate::retarget::MAX_BAKE_FRAMES);
        let times: Vec<f32> = (0..frames)
            .map(|k| (k as f32 * step).min(baked.duration))
            .collect();

        // Feet, over the runs the source's foot is down and still.
        let legs = planted_legs(self);
        let ends: Vec<u32> = legs.iter().map(|l| l.source_end).collect();
        let tips: Vec<u32> = legs.iter().map(|l| l.chain.tip).collect();
        let labels = source_contacts(self, clip, &times, &ends);
        let feet = joint_tracks(self.target(), &baked, &times, &tips);
        for (labels, track) in labels.iter().zip(&feet) {
            for run in runs(labels) {
                out.planted_frames += run.len() as u32;
                out.foot_slide = out.foot_slide.max(ground_drift(track, &run));
            }
        }

        // Hands, as offsets from the hips.
        let hips = target_joint(self, HumanoidBone::Hips);
        let source_joint = |t: usize| self.source_of(t as u32);
        let scale = limb_scale(self);
        let mut samples = 0u32;
        let mut sum = 0.0f64;
        for role in [HumanoidBone::LeftHand, HumanoidBone::RightHand] {
            let (Some(hand), Some(hips)) = (target_joint(self, role), hips) else {
                continue;
            };
            let (Some(source_hand), Some(source_hips)) = (source_joint(hand), source_joint(hips)) else {
                continue;
            };
            let source = joint_tracks(self.source(), clip, &times, &[source_hand, source_hips]);
            let target = joint_tracks(self.target(), &baked, &times, &[hand as u32]);
            // The transfer places the hips the solver aims from, so both solvers share one goal.
            let origin = self.transferred_track(clip, &times, hips);
            for k in 0..times.len() {
                let goal = origin[k] + self.facing * ((source[0][k] - source[1][k]) * scale);
                let error = (target[0][k] - goal).length();
                out.hand_reach_error_max = out.hand_reach_error_max.max(error);
                sum += f64::from(error);
                samples += 1;
            }
        }
        if samples > 0 {
            out.hand_reach_error_mean = (sum / f64::from(samples)) as f32;
        }

        let ranges = ranged_joints(self);
        let bind = self.target().bind_pose_pose();
        let mut pose = bind.clone();
        for &time in &times {
            pose.copy_from(&bind);
            baked.sample_pose(time, &mut pose);
            for j in &ranges {
                let past = pose.rotations.get(j.joint).map_or(0.0, |q| j.excess(*q).length());
                out.joint_limit_hits += u32::from(past > LIMIT_HIT);
            }
        }
        out
    }

    /// Object-space positions of target joint `joint` after the pose transfer alone.
    fn transferred_track(&self, clip: &AnimationClip, times: &[f32], joint: usize) -> Vec<Vec3> {
        let bind = self.source().bind_pose_pose();
        let mut source = bind.clone();
        let mut out = self.target().bind_pose_pose();
        let mut scratch = TransferScratch::default();
        let mut globals = Vec::new();
        let joint_scale = self.clip_joint_scale(clip);
        times
            .iter()
            .map(|&time| {
                source.copy_from(&bind);
                clip.sample_pose(time, &mut source);
                self.retarget_pose_scaled(&source, &mut out, joint_scale, &mut scratch);
                self.target().globals_into(&out, None, &mut globals);
                globals.get(joint).map_or(Vec3::ZERO, |m| position_of(*m))
            })
            .collect()
    }
}
