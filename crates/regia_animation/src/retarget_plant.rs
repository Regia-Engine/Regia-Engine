// SPDX-License-Identifier: MPL-2.0
//! Foot planting on a retargeted pose ([`crate::retarget::RetargetOptions::foot_plant`]).
//!
//! The planter of [`crate::foot_ik::plant`] holds each foot where it lands while the source's foot
//! is on the ground, and eases it back to the motion when it lifts. This pass gives it the feet of
//! a retargeted pose and puts its answer back with two-bone IK. It changes the feet along the
//! ground only: heights stay the motion's, and a leg that is neither held nor easing back is not
//! touched at all.

use regia_core::math::{Mat4, Quat, Vec3};

use crate::foot_ik::plant::{FootPlant, FootPlantInput, FootPlantLeg, FootPlantSettings, FootPlanter};
use crate::ik::IkChain;
use crate::pose::Pose;
use crate::retarget::{HumanoidBone, IkGoalMode, Retargeter, position_of};
use crate::retarget_goals::{CONTACT_HOLD_MAX_TRAVEL, solve_keeping_end};
use crate::retarget_solve::{LEG_ROLES, role_chain};
use crate::skeleton::Skeleton;

/// A leg to plant: its chain on the target and the source joint whose contact decides.
#[derive(Clone, Debug)]
pub(crate) struct PlantedLeg {
    pub(crate) chain: IkChain,
    pub(crate) source_end: u32,
    length: f32,
    /// The held foot has been pulled too far; it stays free until the source's foot lifts.
    let_go: bool,
}

/// The legs of `rt`: the humanoid ones, and the chains of `Contacts` goals (a walker's legs).
pub(crate) fn planted_legs(rt: &Retargeter) -> Vec<PlantedLeg> {
    let humanoid = LEG_ROLES
        .iter()
        .filter_map(|&roles: &[HumanoidBone; 3]| role_chain(rt, roles));
    let goals = rt
        .goals
        .iter()
        .filter_map(|g| g.active())
        .filter(|g| g.mode == IkGoalMode::Contacts)
        .map(|g| g.target);
    let mut legs: Vec<PlantedLeg> = Vec::new();
    for chain in humanoid.chain(goals) {
        if legs.iter().any(|l| l.chain.tip == chain.tip) {
            continue;
        }
        let at = |j: u32| rt.target_bind.get(j as usize).map(|m| position_of(*m));
        if let (Some(source_end), Some(a), Some(b), Some(c)) = (
            rt.source_of.get(chain.tip as usize).copied().flatten(),
            at(chain.root),
            at(chain.mid),
            at(chain.tip),
        ) {
            legs.push(PlantedLeg {
                chain,
                source_end,
                length: (b - a).length() + (c - b).length(),
                let_go: false,
            });
        }
    }
    legs
}

/// The planter of one retarget, with its state between frames.
#[derive(Clone, Debug)]
pub(crate) struct PlantPass {
    pub(crate) legs: Vec<PlantedLeg>,
    planter: FootPlanter,
    /// How far a held foot may end up from the motion before it is let go, meters.
    max_drift: f32,
    inputs: Vec<FootPlantLeg>,
    plan: FootPlant,
    globals: Vec<Mat4>,
}

impl PlantPass {
    /// The planter of `rt`, or `None` when it has no leg.
    pub(crate) fn new(rt: &Retargeter) -> Option<Self> {
        let legs = planted_legs(rt);
        if legs.is_empty() {
            return None;
        }
        let scale = rt.scale().abs();
        let defaults = FootPlantSettings::default();
        let settings = FootPlantSettings {
            // Every frame plants: there is no character to fade the planter in on.
            blend_in_per_s: 1.0e6,
            // The solver owns the body's height, so the planter must not lower it.
            max_pelvis_drop: 0.0,
            // `max_drift` below decides when a foot is let go.
            lock_max_drift: f32::INFINITY,
            lock_max_speed: defaults.lock_max_speed * scale.max(1.0),
            ..defaults
        };
        Some(PlantPass {
            // The source's stance ends a frame or two into its swing, so the foot leaves its hold
            // at the swing's speed; the offset must not start to fade in that same frame.
            planter: FootPlanter::new(settings).holding_on_lift(),
            max_drift: CONTACT_HOLD_MAX_TRAVEL * scale,
            inputs: Vec::with_capacity(legs.len()),
            plan: FootPlant::default(),
            globals: Vec::with_capacity(rt.target().len()),
            legs,
        })
    }

    /// Forget the previous frames.
    pub(crate) fn reset(&mut self) {
        self.planter.reset();
        for leg in &mut self.legs {
            leg.let_go = false;
        }
    }

    /// Plant the feet of `pose`; `contact(k)` says whether the source's foot of leg `k` is down.
    pub(crate) fn frame(
        &mut self,
        skeleton: &Skeleton,
        pose: &mut Pose,
        dt: f32,
        contact: impl Fn(usize) -> bool,
    ) {
        let _span = tracing::trace_span!("retarget_foot_plant").entered();
        skeleton.globals_into(pose, None, &mut self.globals);
        self.inputs.clear();
        for (k, leg) in self.legs.iter_mut().enumerate() {
            let at = |j: u32| {
                self.globals
                    .get(j as usize)
                    .map(|m| position_of(*m))
                    .filter(|p| p.is_finite())
                    .unwrap_or(Vec3::ZERO)
            };
            let foot = at(leg.chain.tip);
            let down = contact(k);
            if !down {
                leg.let_go = false;
            } else if let Some(pin) = self.planter.pin(k) {
                let drift = Vec3::new(pin.x - foot.x, 0.0, pin.z - foot.z).length();
                leg.let_go |= drift > self.max_drift;
            }
            let mut input = FootPlantLeg::new(at(leg.chain.root), foot, leg.length, 0.0);
            input.contact = Some(if down && !leg.let_go { 1.0 } else { 0.0 });
            self.inputs.push(input);
        }
        let input = FootPlantInput {
            rig_translation: Vec3::ZERO,
            rig_rotation: Quat::IDENTITY,
            legs: &self.inputs,
            active: true,
            dt,
        };
        self.planter.plan_into(&input, &mut self.plan);
        for ((leg, input), out) in self.legs.iter().zip(&self.inputs).zip(&self.plan.legs) {
            let target = Vec3::new(out.target.x, input.foot.y, out.target.z);
            if out.lock > 0.0 && target.is_finite() {
                solve_keeping_end(skeleton, pose, &leg.chain, target, 1.0, &mut self.globals);
            }
        }
    }
}
