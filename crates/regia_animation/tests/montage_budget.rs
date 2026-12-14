// SPDX-License-Identifier: MPL-2.0
//! Spec 34 § 10 montage evaluation budget (SP-24): a 60-joint rig with 3 playing montages,
//! 2 overlapping targeted warp windows (one anchored to a bone) and 1 active scripted warp.
//!
//! - Always-on deterministic test: verifies zero steady-state heap allocations per warm frame
//!   (via `CountingAlloc`), cached bone-anchor lookups, zero warm rest-of-window root-motion
//!   re-walks, and the exact § 10 counts (`instances == 3`, `warp_windows == 2`,
//!   `anchor_hits >= 1`, `advanced_last_apply == 1`). No wall-clock assertions.
//! - Hand-run release timing (`#[ignore = "hand-run timing"]`): measures baseline (3 playing
//!   montages, no warps) vs the § 10 scene (3 playing montages + 2 warp windows + 1 scripted
//!   warp) in release mode against the 20 us/frame budget:
//!   `cargo test -p regia_animation --release --test montage_budget -- --ignored --nocapture`

use std::sync::Arc;
use std::time::{Duration, Instant};

use regia_animation::clip::{AnimationClip, JointTrack, RootMotionMode, RootMotionTrack, TrackCurve};
use regia_animation::hot_count::{self, root_motion_rest_walks};
use regia_animation::montage::{Montage, WarpWindow};
use regia_animation::montage_player::{MontageFrame, MontagePlayer, PlayOptions, RigPlacement, SlotDef};
use regia_animation::pose::Pose;
use regia_animation::skeleton::LocalBind;
use regia_animation::warp::WarpAnchor;
use regia_animation::{ClipLibrary, ScriptedWarp, ScriptedWarps, Skeleton, WarpTarget};
use regia_core::math::{Quat, Vec3};
use regia_test_utils::alloc_counter::{self, CountingAlloc};

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc::new();

const JOINTS: usize = 60;
const DT: f32 = 1.0 / 60.0;

/// A 60-joint humanoid-scale chain matching `budget_hand_run.rs`.
fn skeleton() -> Skeleton {
    let names = (0..JOINTS).map(|i| format!("j{i}")).collect();
    let parents = (0..JOINTS).map(|i| i.checked_sub(1).map(|p| p as u32)).collect();
    let binds = (0..JOINTS)
        .map(|i| LocalBind {
            translation: if i == 0 {
                Vec3::ZERO
            } else {
                Vec3::new(0.0, 0.05, 0.0)
            },
            ..LocalBind::default()
        })
        .collect();
    Skeleton::from_local_bind(names, parents, binds).expect("skeleton")
}

/// A long clip with animated root motion (-Z at 1 m/s) and animated joint curves across all 60 joints.
fn clip(name: &str, duration: f32, swing: f32) -> AnimationClip {
    let mut clip = AnimationClip::empty(name, duration);
    clip.tracks = (0..JOINTS as u32)
        .map(|joint| {
            let translations = if joint == 0 {
                TrackCurve::Animated {
                    times: vec![0.0, duration],
                    values: vec![Vec3::ZERO, Vec3::new(0.0, 0.0, -duration)],
                    exact_rotation: false,
                }
            } else {
                TrackCurve::Static(Vec3::new(0.0, 0.05, 0.0))
            };
            JointTrack {
                joint,
                translations,
                rotations: TrackCurve::Animated {
                    times: vec![0.0, duration * 0.5, duration],
                    values: vec![Quat::IDENTITY, Quat::from_rotation_z(swing), Quat::IDENTITY],
                    exact_rotation: false,
                },
                scales: TrackCurve::Static(Vec3::ONE),
            }
        })
        .collect();
    clip.root_motion = Some(RootMotionTrack {
        joint: 0,
        mode: RootMotionMode::XZ,
    });
    clip
}

struct BudgetRig {
    skeleton: Skeleton,
    player: MontagePlayer,
    warps: ScriptedWarps,
    pose: Pose,
    placement: RigPlacement,
    notifies: Vec<regia_animation::clip::Notify>,
}

impl BudgetRig {
    fn new(duration: f32, with_warps: bool) -> Self {
        let skeleton = skeleton();
        let mut clips = ClipLibrary::new();
        clips.insert(clip("lunge", duration, 0.35));
        clips.insert(clip("reach", duration, 0.25));
        clips.insert(clip("guard", duration, 0.15));

        let slots = vec![
            SlotDef::full_body("full_body", "body"),
            SlotDef::masked("upper", "upper", &["j20"]),
            SlotDef::masked("overlay", "overlay", &["j40"]),
        ];
        let mut player = MontagePlayer::new(slots, clips);

        let make_montage = |name: &str, slot: &str, clip_name: &str, warp: Option<WarpWindow>| {
            let mut m = Montage::single(name, slot, clip_name);
            m.blend_in.time = 0.0;
            m.blend_out.time = 0.0;
            if let Some(w) = warp {
                m.warps = vec![w];
            }
            m
        };

        let warp_a = with_warps.then(|| WarpWindow {
            target: "enemy".into(),
            start: 0.0,
            end: duration,
            translation: true,
            vertical: false,
            rotation: true,
            anchor: WarpAnchor::Root,
            ..WarpWindow::new("", 0.0, 0.0)
        });
        let warp_b = with_warps.then(|| WarpWindow {
            target: "enemy".into(),
            start: 0.0,
            end: duration,
            translation: true,
            vertical: false,
            rotation: false,
            anchor: WarpAnchor::Bone("j30".into()),
            ..WarpWindow::new("", 0.0, 0.0)
        });

        player.play(
            Arc::new(make_montage("m_lunge", "full_body", "lunge", warp_a)),
            PlayOptions::default(),
        );
        player.play(
            Arc::new(make_montage("m_reach", "upper", "reach", warp_b)),
            PlayOptions::default(),
        );
        player.play(
            Arc::new(make_montage("m_guard", "overlay", "guard", None)),
            PlayOptions::default(),
        );

        let mut warps = ScriptedWarps::new();
        if with_warps {
            player.set_warp_target("enemy", WarpTarget::at(Vec3::new(0.5, 0.0, -duration * 1.5)));
            warps.set_target("mark", WarpTarget::at(Vec3::new(0.25, 0.0, -duration * 1.6)));
            warps
                .add(ScriptedWarp::new("bend", "mark", duration))
                .expect("scripted warp");
        }

        let pose = Pose::from_identity(skeleton.len());
        Self {
            skeleton,
            player,
            warps,
            pose,
            placement: RigPlacement::default(),
            notifies: Vec::with_capacity(8),
        }
    }

    fn step(&mut self) -> (Vec3, Quat) {
        self.notifies.clear();
        let mut root = (Vec3::ZERO, Quat::IDENTITY);
        let frame = MontageFrame {
            skeleton: &self.skeleton,
            graph_clips: None,
            delta: DT,
            rig: self.placement,
        };
        self.player
            .evaluate(&frame, &mut self.pose, &mut root, &mut self.notifies);
        if self.warps.is_active() {
            root = self.warps.apply(DT, self.placement, root, &|_| None);
        }
        self.placement.position += self.placement.rotation * root.0;
        self.placement.rotation = (self.placement.rotation * root.1).normalize();
        root
    }
}

/// Spec 34 § 10 deterministic budget test (SP-24): on a 60-joint rig with 3 playing montages,
/// 2 overlapping targeted warp windows (one bone-anchored) and 1 scripted warp, warm steady-state
/// frames allocate zero heap blocks, hit the bone-anchor cache, and never re-walk rest root motion.
#[test]
fn montage_spec34_budget_scene_is_allocation_free_and_cached() {
    let _guard = hot_count::lock_for_test();
    let mut rig = BudgetRig::new(2.0, true);

    // Warm up two frames so clip layouts, slot masks, bone-anchor cache and warp rest-motion cache
    // are populated.
    rig.step();
    rig.step();

    let walks_before = root_motion_rest_walks();
    let pos_before = rig.placement.position;

    let ((), stats) = alloc_counter::measure(|| {
        for _ in 0..30 {
            rig.step();
        }
    });

    let walks = root_motion_rest_walks() - walks_before;
    let counts = rig.player.frame_counts();

    assert_eq!(
        counts.instances, 3,
        "three playing montages with resolved layouts"
    );
    assert_eq!(
        counts.warp_windows, 2,
        "two targeted warp windows overlap the frame"
    );
    assert!(
        counts.anchor_hits >= 1,
        "bone-anchored warp window hits the anchor cache on warm frames (got {})",
        counts.anchor_hits
    );
    assert_eq!(
        rig.warps.advanced_last_apply(),
        1,
        "one active scripted warp stepped"
    );
    assert_eq!(
        walks, 0,
        "warm frames inside a warp window must not re-walk rest root motion (got {walks})"
    );
    assert!(
        (rig.placement.position - pos_before).length() > 0.1,
        "rig moved during the measured frames (delta {:?})",
        rig.placement.position - pos_before
    );
    assert_eq!(
        stats.allocs, 0,
        "30 warm spec 34 § 10 montage frames allocated {} times ({} bytes)",
        stats.allocs, stats.bytes
    );
}

/// Hand-run release timing for spec 34 § 10 (SP-24): compares 3 playing montages without warps
/// against 3 playing montages + 2 warp windows (one bone-anchored) + 1 scripted warp on a
/// 60-joint rig over 10,000 warm frames.
///
/// Run in release mode:
/// `cargo test -p regia_animation --release --test montage_budget -- --ignored --nocapture`
#[test]
#[ignore = "hand-run timing"]
fn montage_spec34_budget_hand_run() {
    const WARMUP: usize = 60;
    const FRAMES: usize = 10_000;
    // Long enough that none of the clips or warp windows finish during the run.
    const DURATION: f32 = (WARMUP + FRAMES + 60) as f32 * DT;

    let measure_rig = |with_warps: bool| -> (f64, f64, f64) {
        let mut rig = BudgetRig::new(DURATION, with_warps);
        for _ in 0..WARMUP {
            std::hint::black_box(rig.step());
        }
        let mut samples_ns = Vec::with_capacity(FRAMES);
        let started = Instant::now();
        for _ in 0..FRAMES {
            let t0 = Instant::now();
            std::hint::black_box(rig.step());
            samples_ns.push(t0.elapsed().as_nanos() as u64);
        }
        let total: Duration = started.elapsed();
        let mean_us = total.as_secs_f64() * 1e6 / FRAMES as f64;
        samples_ns.sort_unstable();
        let p50_us = samples_ns[FRAMES / 2] as f64 / 1e3;
        let p95_us = samples_ns[(FRAMES * 95) / 100] as f64 / 1e3;
        (mean_us, p50_us, p95_us)
    };

    let (base_mean, base_p50, base_p95) = measure_rig(false);
    let (full_mean, full_p50, full_p95) = measure_rig(true);
    let delta_mean = full_mean - base_mean;

    println!(
        "SP-24 montage budget ({JOINTS} joints, {FRAMES} warm frames, release):\n\
         - baseline (3 montages, no warps):                      mean {base_mean:.3} us, p50 {base_p50:.3} us, p95 {base_p95:.3} us\n\
         - spec 34 s10 (3 montages + 2 warp windows + 1 warp):   mean {full_mean:.3} us, p50 {full_p50:.3} us, p95 {full_p95:.3} us\n\
         - added cost over montage stage:                        {delta_mean:+.3} us/frame (spec 34 s10 budget <= 20 us/frame)"
    );
}
