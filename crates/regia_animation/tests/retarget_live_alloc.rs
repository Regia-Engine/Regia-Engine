// SPDX-License-Identifier: MPL-2.0
//! Live retargeting asks the allocator for nothing once its buffers are warm.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "fixtures/retarget_rigs.rs"]
mod rigs;

use regia_animation::retarget::{
    IkGoalMode, IkGoalSpec, RetargetOptions, RetargetProfile, RetargetSolver, Retargeter,
};
use regia_animation::retarget_live::{LivePose, LiveRetargetSettings, LiveRetargeter};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

#[test]
fn live_retarget_does_not_allocate() {
    let (source, target) = (rigs::rig(&rigs::SOURCE), rigs::rig(&rigs::TARGET));
    let poses: Vec<_> = (0..240)
        .map(|k| rigs::stepping_pose(&rigs::SOURCE, &source, k as f32 / rigs::RATE, 0.05))
        .collect();
    for solver in [RetargetSolver::Transfer, RetargetSolver::WholeBody] {
        let options = RetargetOptions {
            solver,
            foot_plant: true,
            ik_goals: vec![IkGoalSpec::new(
                ["leftUpperArm", "leftLowerArm", "leftHand"],
                IkGoalMode::ScaledWorld,
            )],
            ..RetargetOptions::default()
        };
        let rt = Retargeter::with_options(
            &source,
            &RetargetProfile::guess_humanoid(&source),
            &target,
            &RetargetProfile::guess_humanoid(&target),
            &options,
        )
        .expect("pairs");
        let mut live = LiveRetargeter::new(rt, LiveRetargetSettings::default());
        let mut out = target.bind_pose_pose();
        let mut valid = vec![true; source.len()];
        valid[7] = false;
        let mut push = |range: std::ops::Range<usize>| {
            let mut frames = 0u64;
            for k in range {
                let input = LivePose {
                    pose: &poses[k],
                    valid: k.is_multiple_of(7).then_some(valid.as_slice()),
                    dt: 1.0 / rigs::RATE,
                };
                frames += u64::from(live.push(&input, &mut out).frame.is_some());
            }
            frames
        };
        push(0..10);
        let (frames, stats) = alloc_counter::measure(|| push(10..240));
        assert_eq!(frames, 230);
        assert_eq!(
            stats.allocs, 0,
            "{solver:?}: {} allocations ({} bytes) after warm-up",
            stats.allocs, stats.bytes
        );
    }
}
