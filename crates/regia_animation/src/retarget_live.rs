// SPDX-License-Identifier: MPL-2.0
//! Live retargeting: one source pose in, one target pose out per frame.
//!
//! [`LiveRetargeter`] runs the passes of a bake ([`crate::retarget::Retargeter::retarget_clip`]) on
//! poses that arrive one at a time, from a tracker, a network stream or a puppet: pose transfer,
//! the whole-body solve, `ScaledWorld` IK goals, foot planting.
//!
//! **Latency.** Without foot planting the pose that comes out is the pose that went in. Foot
//! planting reads a foot's speed from the frames on both sides, so it answers one frame late:
//! [`LiveRetargeter::latency_frames`] is 1, and [`LiveStatus::frame`] names the pushed frame each
//! pose belongs to.
//!
//! **Contacts.** A live pose has no foot marks, so a foot is planted when it is near its lowest
//! point of the last [`LiveRetargetSettings::look_back`] seconds and nearly still
//! ([`crate::motion_matching::contacts::next_contact`], the rule a bake uses over the whole clip).
//! `Contacts` IK goals need the whole clip and are not solved live; foot planting covers the legs
//! they name.
//!
//! **Lost joints.** A joint that is marked lost, missing or not finite holds its last good local
//! transform (its bind transform before the first one).
//!
//! After the first few frames a push allocates nothing.
//!
//! ```
//! use regia_animation::demo_rig::{DemoRig, demo_humanoid};
//! use regia_animation::retarget::Retargeter;
//! use regia_animation::retarget_live::{LivePose, LiveRetargetSettings, LiveRetargeter};
//!
//! let tracked = demo_humanoid(&DemoRig::default()).unwrap();
//! let character = tracked.clone();
//! let retargeter = Retargeter::humanoid(&tracked, &character).unwrap();
//! let mut live = LiveRetargeter::new(retargeter, LiveRetargetSettings::default());
//! let mut out = character.bind_pose_pose();
//! let status = live.push(&LivePose::new(&tracked.bind_pose_pose(), 1.0 / 60.0), &mut out);
//! assert_eq!((status.frame, status.missing), (Some(0), 0));
//! ```

use std::collections::VecDeque;

use regia_core::math::Vec3;

use crate::motion_matching::ContactSettings;
use crate::motion_matching::contacts::next_contact;
use crate::pose::Pose;
use crate::retarget::{IkGoalMode, RetargetSolver, Retargeter, TransferScratch, position_of};
use crate::retarget_goals::{GoalFrames, GoalScratch};
use crate::retarget_plant::PlantPass;
use crate::retarget_solve::BodySolver;

/// Frames per second the look-back window has room for. Faster input shortens the window.
const WINDOW_RATE: f32 = 120.0;
/// Longest look-back window, seconds.
const MAX_LOOK_BACK: f32 = 30.0;

/// Settings of a [`LiveRetargeter`].
#[derive(Clone, Debug, PartialEq)]
pub struct LiveRetargetSettings {
    /// Seconds of past frames that say where the ground is: a foot's height counts from its
    /// lowest point in this window. Two strides are enough. `0..=30`.
    pub look_back: f32,
    /// When a source foot counts as planted.
    pub contact: ContactSettings,
    /// The source joint that carries root motion, for a retarget whose
    /// [`crate::retarget::RootMotionScale`] differs from its translation scale.
    pub root_motion_joint: Option<u32>,
}

impl Default for LiveRetargetSettings {
    fn default() -> Self {
        LiveRetargetSettings {
            look_back: 2.0,
            contact: ContactSettings::default(),
            root_motion_joint: None,
        }
    }
}

/// One frame of live input.
#[derive(Clone, Copy, Debug)]
pub struct LivePose<'a> {
    /// Local transforms on the source skeleton. A pose with fewer joints leaves the rest lost.
    pub pose: &'a Pose,
    /// Which joints were tracked this frame (`None`: all). Joints past the end are lost.
    pub valid: Option<&'a [bool]>,
    /// Seconds since the previous frame.
    pub dt: f32,
}

impl<'a> LivePose<'a> {
    /// A fully tracked pose, `dt` seconds after the previous one.
    #[must_use]
    pub fn new(pose: &'a Pose, dt: f32) -> Self {
        LivePose {
            pose,
            valid: None,
            dt,
        }
    }
}

/// What a [`LiveRetargeter::push`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveStatus {
    /// The pushed frame (from 0) the written pose belongs to. `None` on the first push with foot
    /// planting: the written pose is that frame's, before planting.
    pub frame: Option<u64>,
    /// Source joints lost in the frame just pushed.
    pub missing: usize,
    /// How far the written pose lags the frame just pushed, seconds.
    pub latency: f32,
}

/// One leg's recent past.
#[derive(Clone, Debug)]
struct FootHistory {
    /// `(time, height)` of the frames in the window, oldest first.
    heights: VecDeque<(f64, f32)>,
    /// Source foot positions of the last two frames, newest last.
    recent: [Vec3; 2],
    planted: bool,
}

/// Foot planting with one frame of delay.
#[derive(Clone, Debug)]
struct LivePlant {
    pass: PlantPass,
    feet: Vec<FootHistory>,
    capacity: usize,
    /// The newest frame, waiting for its successor.
    pending: Pose,
    /// Time step of the pending frame, and the number of frames seen.
    pending_dt: f32,
    seen: u64,
}

/// Retargets poses as they arrive (see the [module documentation](self)).
#[derive(Clone, Debug)]
pub struct LiveRetargeter {
    retargeter: Retargeter,
    settings: LiveRetargetSettings,
    joint_scale: Option<(usize, f32)>,
    /// The source pose with lost joints held.
    held: Pose,
    transfer: TransferScratch,
    solver: Option<BodySolver>,
    /// One-frame goals of the `ScaledWorld` IK goals.
    goals: Option<GoalFrames>,
    goal_scratch: GoalScratch,
    residuals: Vec<f32>,
    plant: Option<LivePlant>,
    clock: f64,
    pushed: u64,
}

impl LiveRetargeter {
    /// A live retargeter with the solver, IK goals and foot planting of `retargeter`.
    #[must_use]
    pub fn new(retargeter: Retargeter, mut settings: LiveRetargetSettings) -> Self {
        settings.look_back = crate::num::finite_or(settings.look_back, 2.0).clamp(0.0, MAX_LOOK_BACK);
        let capacity = (settings.look_back * WINDOW_RATE).ceil() as usize + 2;
        let plant = retargeter
            .foot_plant()
            .then(|| PlantPass::new(&retargeter))
            .flatten()
            .map(|pass| LivePlant {
                feet: pass
                    .legs
                    .iter()
                    .map(|_| FootHistory {
                        heights: VecDeque::with_capacity(capacity),
                        recent: [Vec3::ZERO; 2],
                        planted: false,
                    })
                    .collect(),
                capacity,
                pass,
                pending: retargeter.target().bind_pose_pose(),
                pending_dt: 0.0,
                seen: 0,
            });
        let live_goal = |g: &crate::retarget_goals::ResolvedGoal| {
            g.active().is_some_and(|c| c.mode == IkGoalMode::ScaledWorld)
        };
        let goals = retargeter.goals.iter().any(live_goal).then(|| GoalFrames {
            positions: retargeter
                .goals
                .iter()
                .map(|g| {
                    if live_goal(g) {
                        vec![Vec3::ZERO]
                    } else {
                        Vec::new()
                    }
                })
                .collect(),
            planted: Vec::new(),
        });
        LiveRetargeter {
            joint_scale: settings
                .root_motion_joint
                .and_then(|j| retargeter.joint_scale_of(j)),
            held: retargeter.source().bind_pose_pose(),
            transfer: TransferScratch::default(),
            solver: (retargeter.solver() == RetargetSolver::WholeBody)
                .then(|| BodySolver::new(&retargeter))
                .flatten(),
            goals,
            goal_scratch: GoalScratch::default(),
            residuals: Vec::new(),
            plant,
            clock: 0.0,
            pushed: 0,
            settings,
            retargeter,
        }
    }

    /// The retargeter this one runs.
    #[must_use]
    pub fn retargeter(&self) -> &Retargeter {
        &self.retargeter
    }

    /// Frames between a pushed pose and the pose that comes out: 1 with foot planting, else 0.
    #[must_use]
    pub fn latency_frames(&self) -> u32 {
        u32::from(self.plant.is_some())
    }

    /// Forget every frame, as if newly made (a new performer, a cut).
    pub fn reset(&mut self) {
        let bind = &self.retargeter.source().bind_pose;
        for (j, t) in bind.iter().enumerate().take(self.held.len()) {
            self.held.translations[j] = t.translation;
            self.held.rotations[j] = t.rotation;
            self.held.scales[j] = t.scale;
        }
        if let Some(solver) = &mut self.solver {
            solver.reset();
        }
        if let Some(plant) = &mut self.plant {
            plant.pass.reset();
            plant.seen = 0;
            for foot in &mut plant.feet {
                foot.heights.clear();
                foot.planted = false;
            }
        }
        self.clock = 0.0;
        self.pushed = 0;
    }

    /// Retarget the next frame. `out` (resized to the target skeleton) gets the newest pose that
    /// is ready; the status says which frame that is.
    pub fn push(&mut self, input: &LivePose<'_>, out: &mut Pose) -> LiveStatus {
        let _span = tracing::trace_span!("retarget_live_push").entered();
        let dt = crate::num::finite_or(input.dt, 0.0).max(0.0);
        self.clock += f64::from(dt);
        let missing = self.hold_lost_joints(input);
        let index = self.pushed;
        self.pushed += 1;

        let rt = &self.retargeter;
        rt.retarget_pose_scaled(&self.held, out, self.joint_scale, &mut self.transfer);
        if let Some(solver) = &mut self.solver {
            solver.solve(rt.target(), &self.transfer.source_globals, out);
        }
        if let Some(goals) = &mut self.goals {
            let globals = &self.transfer.source_globals;
            for (goal, slot) in rt.goals.iter().zip(&mut goals.positions) {
                if let (Some(chain), Some(slot)) = (goal.active(), slot.first_mut()) {
                    *slot = rt.free_goal(chain, globals, self.joint_scale);
                }
            }
            rt.apply_goals(goals, 0, out, &mut self.goal_scratch, &mut self.residuals);
        }
        let Some(plant) = &mut self.plant else {
            return LiveStatus {
                frame: Some(index),
                missing,
                latency: 0.0,
            };
        };

        // Swap the new pose in; the one before it now has frames on both sides.
        std::mem::swap(&mut plant.pending, out);
        let elapsed = plant.pending_dt;
        for (foot, leg) in plant.feet.iter_mut().zip(&plant.pass.legs) {
            let now = self
                .transfer
                .source_globals
                .get(leg.source_end as usize)
                .map(|m| position_of(*m))
                .filter(|p| p.is_finite())
                .unwrap_or(foot.recent[1]);
            // Drop frames that left the window, and the oldest when it is full.
            while foot.heights.len() >= plant.capacity
                || foot
                    .heights
                    .front()
                    .is_some_and(|(t, _)| self.clock - t > f64::from(self.settings.look_back))
            {
                if foot.heights.pop_front().is_none() {
                    break;
                }
            }
            foot.heights.push_back((self.clock, now.y));
            if plant.seen > 0 {
                // The first frame has no predecessor: its speed is the step to the second.
                let (from, span) = if plant.seen == 1 {
                    (foot.recent[1], dt)
                } else {
                    (foot.recent[0], elapsed + dt)
                };
                foot.update(
                    foot.recent[1].y,
                    (now - from).length(),
                    span,
                    &self.settings.contact,
                );
            }
            foot.recent = [foot.recent[1], now];
        }
        plant.pending_dt = dt;
        plant.seen += 1;
        if plant.seen == 1 {
            out.copy_from(&plant.pending);
            return LiveStatus {
                frame: None,
                missing,
                latency: 0.0,
            };
        }
        let feet = &plant.feet;
        plant.pass.frame(rt.target(), out, elapsed, |k| feet[k].planted);
        LiveStatus {
            frame: Some(index - 1),
            missing,
            latency: dt,
        }
    }

    /// Plant and write the frame still waiting for its successor, at the end of a take. `None`
    /// when nothing waits (always without foot planting). The next push starts over.
    pub fn finish(&mut self, out: &mut Pose) -> Option<LiveStatus> {
        let last = self.pushed.checked_sub(1);
        let status = match (&mut self.plant, last) {
            (Some(plant), Some(last)) if plant.seen > 0 => {
                out.copy_from(&plant.pending);
                let dt = plant.pending_dt;
                for foot in &mut plant.feet {
                    let [before, now] = foot.recent;
                    let moved = if plant.seen > 1 {
                        (now - before).length()
                    } else {
                        0.0
                    };
                    foot.update(now.y, moved, dt, &self.settings.contact);
                }
                let feet = &plant.feet;
                plant
                    .pass
                    .frame(self.retargeter.target(), out, dt, |k| feet[k].planted);
                Some(LiveStatus {
                    frame: Some(last),
                    missing: 0,
                    latency: 0.0,
                })
            }
            _ => None,
        };
        self.reset();
        status
    }

    /// Copy the tracked joints of `input` over the held pose; returns how many are lost.
    fn hold_lost_joints(&mut self, input: &LivePose<'_>) -> usize {
        let mut missing = 0;
        for j in 0..self.held.len() {
            let tracked = input.valid.is_none_or(|v| v.get(j).copied().unwrap_or(false));
            let local = (
                input.pose.translations.get(j),
                input.pose.rotations.get(j),
                input.pose.scales.get(j),
            );
            match local {
                (Some(&t), Some(&r), Some(&s))
                    if tracked
                        && t.is_finite()
                        && r.is_finite()
                        && s.is_finite()
                        && r.length_squared() > 1e-6 =>
                {
                    self.held.translations[j] = t;
                    self.held.rotations[j] = r;
                    self.held.scales[j] = s;
                }
                _ => missing += 1,
            }
        }
        missing
    }
}

impl FootHistory {
    /// Decide whether the foot is planted at height `y`, having moved `moved` meters in `span`
    /// seconds.
    fn update(&mut self, y: f32, moved: f32, span: f32, settings: &ContactSettings) {
        let lowest = self.heights.iter().fold(f32::INFINITY, |m, (_, h)| m.min(*h));
        let speed = if span > 0.0 { moved / span } else { 0.0 };
        self.planted = next_contact(self.planted, y - lowest, speed, settings);
    }
}
