// SPDX-License-Identifier: MPL-2.0
//! The young-probe trace budget (ADR-7870, `DdgiSettings::young_budget`, `specs/79` § 9.13) on the runtime frame
//! path, on lavapipe or a card.
//!
//! A start-up or a light cut makes every probe young, and a young probe re-traces every frame for its first
//! sixteen updates. With a budget a frame traces at most that many young probes, the nearest to the eye first,
//! and every probe still takes its sixteen updates within `DdgiSettings::young_settle_frames`. With the budget off,
//! or too large to bind, the probe buffers are the ones the update wrote before the budget existed: byte for byte.
//! Every check counts probe updates read back from the probe records (no wall clock).
//!
//! Every renderer keeps the authored probe cadence (`set_probe_updates_per_frame(Some(0))`, ADR-16455). By
//! default an Apple GPU traces only part of the probes each frame, and these checks set the budget themselves.

use regia_core::glam::Mat4;
use regia_render::{
    DdgiReadback, DdgiSettings, DirectionalLightUniform, FrameQuality, FrameRenderer, LabMaterial, LabMesh,
    LabScene, PostSettings, RenderDevice, RenderProfile, RenderProfilePreset, box_mesh,
};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> Option<RenderDevice> {
    match RenderDevice::headless() {
        Ok(device) => Some(device),
        Err(err) => {
            eprintln!("skip ddgi_young_budget: {err}");
            None
        }
    }
}

/// Probe record words (`ddgi_common.wgsl`): offset, cell + updates, stamp.
const PROBE_WORDS: usize = 12;
/// Updates a young probe takes every frame (`ddgi_trace.wgsl` `DDGI_YOUNG_UPDATES`).
const YOUNG: i32 = 16;
const EYE: [f32; 3] = [0.0, 1.7, 0.0];

fn block(centre: [f32; 3], half: [f32; 3]) -> LabMesh {
    let (vertices, indices) = box_mesh(half);
    LabMesh {
        vertices,
        indices,
        material: 0,
        model: Mat4::from_translation(centre.into()).to_cols_array_2d(),
        ..LabMesh::unskinned()
    }
}

fn sun(elevation_deg: f32) -> DirectionalLightUniform {
    let e = elevation_deg.to_radians();
    let az = 0.6f32;
    DirectionalLightUniform::new(
        [-(e.cos() * az.cos()), -e.sin(), -(e.cos() * az.sin())],
        [1.0; 3],
        100_000.0,
    )
}

/// A ground slab under the sun, seen from `eye` toward -z.
fn scene(eye: [f32; 3], sun_elevation: f32) -> LabScene {
    let mut post = PostSettings::golden_deterministic();
    post.exposure_ev = 14.5;
    LabScene {
        width: 96,
        height: 64,
        eye,
        target: [eye[0], 1.0, eye[2] - 6.0],
        fov_y: 1.0,
        near: 0.05,
        far: 400.0,
        depth_prepass: true,
        directional_shadows: true,
        ibl: false,
        exposure_ev: 14.5,
        ambient_lux: 12_000.0,
        double_sided: false,
        post: Some(post),
        directional: sun(sun_elevation),
        local_lights: Vec::new(),
        materials: vec![LabMaterial {
            base_color: [0.5, 0.5, 0.5, 1.0],
            roughness: 0.9,
            ..LabMaterial::default()
        }],
        // The ground 12 m under the eye, under every probe of both cascades: no probe starts inside geometry or
        // relocates out of it (a probe that leaves geometry restarts its young updates, ADR-2605), so each takes
        // exactly sixteen young updates.
        meshes: vec![block([0.0, -10.55, 0.0], [60.0, 0.25, 60.0])],
    }
}

fn quality() -> FrameQuality {
    let mut q = FrameQuality::from_profile(&RenderProfile::from_preset(RenderProfilePreset::DesktopHigh));
    q.taau = false;
    q.render_scale_permille = 1000;
    q
}

/// Two small cascades (6 × 4 × 6 at 1 m and 3 m, 288 probes), settled probes every eighth frame.
fn settings(young_budget: u32) -> DdgiSettings {
    DdgiSettings {
        cascades: 2,
        dims: [6, 4, 6],
        spacing: 1.0,
        update_divisor: 8,
        bake_on_caller: true,
        min_proxy_radius: 0.2,
        young_budget,
        ..DdgiSettings::default()
    }
}

fn renderer(young_budget: u32) -> FrameRenderer {
    let mut r = FrameRenderer::new();
    r.set_ddgi_settings(settings(young_budget));
    r.set_ddgi_enabled(Some(true));
    r.set_probe_updates_per_frame(Some(0));
    r
}

fn frame(r: &mut FrameRenderer, device: &RenderDevice, lab: &LabScene) -> DdgiReadback {
    r.render_offscreen(device, &lab.as_frame_scene_with_quality(quality()))
        .unwrap_or_else(|err| panic!("frame: {err}"));
    r.ddgi_read_back(device)
        .unwrap_or_else(|err| panic!("read back: {err}"))
        .unwrap_or_else(|| panic!("the probes ran"))
}

fn slots(rb: &DdgiReadback) -> usize {
    (rb.dims[0] * rb.dims[1] * rb.dims[2] * rb.cascades) as usize
}

/// (world cell + updates, last-trace frame) of every slot.
fn records(rb: &DdgiReadback) -> Vec<([i32; 4], u32)> {
    (0..slots(rb))
        .map(|slot| (rb.probe(slot as u32).1, rb.data[slot * PROBE_WORDS + 8]))
        .collect()
}

/// Distance (m) from the eye to the world cell of slot `slot`'s probe.
fn distance(rb: &DdgiReadback, slot: usize, tag: [i32; 4]) -> f32 {
    let per = (rb.dims[0] * rb.dims[1] * rb.dims[2]) as usize;
    let spacing = 3f32.powi((slot / per) as i32);
    let p = [tag[0], tag[1], tag[2]].map(|v| v as f32 * spacing);
    ((p[0] - EYE[0]).powi(2) + (p[1] - EYE[1]).powi(2) + (p[2] - EYE[2]).powi(2)).sqrt()
}

/// Renders from a field where every probe is young (`all_young` names the frame that made them so: the first
/// frame, or a light cut) until every probe has taken sixteen updates. Each frame: at most `budget` young probes
/// traced, exactly `budget` while at least that many are young, the traced ones on the first frame no farther from
/// the eye than a ring (one finest spacing) past the nearest one left waiting. Returns the frames it took.
fn settle_under_budget(
    r: &mut FrameRenderer,
    device: &RenderDevice,
    lab: &LabScene,
    budget: usize,
    mut previous: Option<Vec<([i32; 4], u32)>>,
    what: &str,
) -> u32 {
    let bound = settings(budget as u32).young_settle_frames();
    for n in 1..=bound {
        let rb = frame(r, device, lab);
        let now = records(&rb);
        let this_frame = now.iter().map(|(_, stamp)| *stamp).max().unwrap_or(0);
        // Young when this frame's `classify` ran: every probe on the frame that restarted them, else under
        // sixteen updates on the frame before (the camera holds, so no slot changes cell).
        let restarted_now = n == 1;
        let young_before = |slot: usize| match &previous {
            Some(prev) if !restarted_now => prev[slot].0[3] < YOUNG,
            _ => true,
        };
        let young: Vec<usize> = (0..now.len()).filter(|&s| young_before(s)).collect();
        let traced: Vec<usize> = young
            .iter()
            .copied()
            .filter(|&s| now[s].1 == this_frame)
            .collect();
        assert!(
            traced.len() <= budget,
            "{what}, frame {n}: {} young probes traced for a budget of {budget}",
            traced.len()
        );
        if young.len() >= budget {
            assert_eq!(
                traced.len(),
                budget,
                "{what}, frame {n}: {} young probes waited, so the budget is spent",
                young.len()
            );
        } else {
            assert_eq!(
                traced.len(),
                young.len(),
                "{what}, frame {n}: under the budget every young probe traces"
            );
        }
        if n == 1 {
            let far_traced = traced
                .iter()
                .map(|&s| distance(&rb, s, now[s].0))
                .fold(0.0f32, f32::max);
            let near_waiting = young
                .iter()
                .filter(|s| !traced.contains(s))
                .map(|&s| distance(&rb, s, now[s].0))
                .fold(f32::MAX, f32::min);
            eprintln!(
                "{what}: frame 1 traced {} of {} young probes, out to {far_traced:.2} m; the nearest waiting at \
                 {near_waiting:.2} m",
                traced.len(),
                young.len()
            );
            assert!(
                far_traced <= near_waiting + 1.0,
                "{what}: the nearest young probes trace first ({far_traced} m traced, {near_waiting} m waits)"
            );
        }
        let settled = now.iter().all(|(tag, _)| tag[3] >= YOUNG);
        previous = Some(now);
        if settled {
            eprintln!("{what}: every probe took {YOUNG} updates in {n} frames (bound {bound})");
            return n;
        }
    }
    panic!("{what}: some probe had fewer than {YOUNG} updates after {bound} frames");
}

/// A start-up and a light cut on a field of 288 probes with a budget of 72: at most 72 young probes a frame,
/// all 72 while that many wait, the nearest first, and every probe's sixteen updates within
/// `young_settle_frames` (16 · 288 / 72 + 16 = 80 frames).
#[test]
fn a_light_cut_traces_at_most_the_young_budget_a_frame_and_every_probe_settles_in_time() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let budget = 72usize;
    assert_eq!(settings(budget as u32).young_settle_frames(), 80);
    let mut r = renderer(budget as u32);
    let lab = scene(EYE, 50.0);
    let start = settle_under_budget(&mut r, &device, &lab, budget, None, "start-up");
    // At least the 16 · 288 / 72 = 64 frames the young updates need at 72 a frame.
    assert!(start >= 64, "start-up settled in {start} frames");
    // Hold a few frames, then cut the light (the sun drops 25°): every probe starts over as a young one.
    let mut last = None;
    for _ in 0..8 {
        last = Some(records(&frame(&mut r, &device, &lab)));
    }
    let cut = scene(EYE, 25.0);
    let after = settle_under_budget(&mut r, &device, &cut, budget, last, "light cut");
    assert!(after >= 64, "the light cut settled in {after} frames");
}

/// With the budget off (0, every tier) and with a budget no frame can reach (the probe count), the same 64 frames
/// (a start-up, a light cut at frame 20, the camera moved 2.5 m at frame 40 so the volumes scroll) leave the same
/// probe records, tiles and rays, byte for byte: a budget that does not bind changes nothing, and the passes it
/// adds read only.
#[test]
fn a_budget_that_does_not_bind_leaves_the_probe_buffers_byte_identical() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let probes = settings(0).probe_count() as u32;
    let (mut off, mut wide) = (renderer(0), renderer(probes));
    let mut compared = 0;
    for n in 1..=64u32 {
        let lab = match n {
            1..=19 => scene(EYE, 50.0),
            20..=39 => scene(EYE, 25.0),
            _ => scene([EYE[0] + 2.5, EYE[1], EYE[2]], 25.0),
        };
        let (a, b) = (frame(&mut off, &device, &lab), frame(&mut wide, &device, &lab));
        if matches!(n, 1 | 16 | 20 | 21 | 40 | 41 | 64) {
            assert_eq!(a.bases, b.bases, "frame {n}: the volumes stand where they stood");
            assert!(
                a.data == b.data,
                "frame {n}: probe data words differ with a budget of {probes}"
            );
            assert!(
                a.rays
                    .iter()
                    .flatten()
                    .map(|v| v.to_bits())
                    .eq(b.rays.iter().flatten().map(|v| v.to_bits())),
                "frame {n}: probe rays differ with a budget of {probes}"
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 7);
}

/// A budget that binds traces fewer probes on the first frame than the field holds (the control for the test
/// above: there the budget path ran and changed nothing because it did not bind).
#[test]
fn a_budget_that_binds_holds_the_first_frame_to_it() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let lab = scene(EYE, 50.0);
    let count = |budget: u32| {
        let rb = frame(&mut renderer(budget), &device, &lab);
        let now = records(&rb);
        let this_frame = now.iter().map(|(_, s)| *s).max().unwrap_or(0);
        now.iter().filter(|(_, s)| *s == this_frame).count()
    };
    let probes = settings(0).probe_count() as usize;
    assert_eq!(
        count(0),
        probes,
        "without a budget the first frame traces every probe"
    );
    assert_eq!(count(probes as u32), probes);
    assert_eq!(
        count(100),
        100,
        "a budget of 100 traces 100 of the {probes} young probes"
    );
}

/// ADR-7994: the budget's passes stop once no probe can be young (`young_settle_frames` updates after the last
/// start-up, light cut or scroll) and come back for a scroll. After a start-up and 40 held frames (past the 80 of
/// the window), the camera moves 4.5 m: more new probes than the budget of 72 come in, the first frame traces
/// exactly 72 of them, every frame after it at most 72 young ones, and every probe has its sixteen updates within
/// the bound. Without the scroll restarting the passes the first frame would trace every new probe.
#[test]
fn a_scroll_after_the_window_holds_the_new_probes_to_the_budget() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let budget = 72usize;
    let bound = settings(budget as u32).young_settle_frames();
    let mut r = renderer(budget as u32);
    let lab = scene(EYE, 50.0);
    let start = settle_under_budget(&mut r, &device, &lab, budget, None, "start-up");
    let mut before = records(&frame(&mut r, &device, &lab));
    for _ in 0..40 {
        before = records(&frame(&mut r, &device, &lab));
    }
    assert!(start + 41 > bound, "the field is held past the window");
    assert!(
        before.iter().all(|(tag, _)| tag[3] >= YOUNG),
        "no probe is young before the move"
    );
    let moved = scene([EYE[0] + 4.5, EYE[1], EYE[2]], 50.0);
    let rb = frame(&mut r, &device, &moved);
    let now = records(&rb);
    let this_frame = now.iter().map(|(_, s)| *s).max().unwrap_or(0);
    let new: Vec<usize> = (0..now.len())
        .filter(|&s| now[s].0[..3] != before[s].0[..3])
        .collect();
    let traced = new.iter().filter(|&&s| now[s].1 == this_frame).count();
    eprintln!(
        "scroll: {} new probes, {traced} traced on the first frame",
        new.len()
    );
    assert!(new.len() > budget, "{} new probes: the budget binds", new.len());
    assert_eq!(
        traced, budget,
        "the scroll's first frame traces the budget's young probes"
    );
    let mut previous = now;
    for n in 2..=bound {
        let now = records(&frame(&mut r, &device, &moved));
        let this_frame = now.iter().map(|(_, s)| *s).max().unwrap_or(0);
        let traced = (0..now.len())
            .filter(|&s| previous[s].0[3] < YOUNG && now[s].1 == this_frame)
            .count();
        assert!(
            traced <= budget,
            "scroll, frame {n}: {traced} young probes traced for a budget of {budget}"
        );
        let settled = now.iter().all(|(tag, _)| tag[3] >= YOUNG);
        previous = now;
        if settled {
            eprintln!("scroll: every probe took {YOUNG} updates in {n} frames (bound {bound})");
            return;
        }
    }
    panic!("scroll: some probe had fewer than {YOUNG} updates after {bound} frames");
}

/// The slots whose rays the last update wrote, with the ray scratch on: a traced row is never all zeros (a miss
/// stores a distance of 1e9), and the readback leaves every other slot's zeros.
fn traced_slots(rb: &DdgiReadback) -> Vec<usize> {
    (0..slots(rb))
        .filter(|&slot| {
            rb.rays[slot * 64..slot * 64 + 64]
                .iter()
                .flatten()
                .any(|v| v.to_bits() != 0)
        })
        .collect()
}

/// ADR-10133: with a budget the rays live in a scratch of one row per probe a frame can trace (72 young and the
/// 27 settled probes a frame of this cadence queues, for 288 probes), indexed by queue slot. The rays are read
/// only on the frame that traced them, so the probes are the ones a row per probe gives, byte for byte, on every
/// one of 150 frames: a start-up under the budget, the frames after its passes stop (frame 81 on), a light cut at
/// frame 100, and a scroll at frame 126. The scratch's rows are the rays the other field wrote for those probes.
#[test]
fn the_ray_scratch_leaves_the_probes_byte_identical_to_a_row_per_probe() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let budget = 72u32;
    let scratch = settings(budget);
    let per_probe = DdgiSettings {
        ray_scratch: false,
        ..settings(budget)
    };
    assert_eq!((scratch.settled_due_max(), scratch.ray_rows()), (27, 99));
    assert_eq!(per_probe.ray_rows(), 288);
    assert_eq!(scratch.young_settle_frames(), 80);
    let (mut a, mut b) = (FrameRenderer::new(), FrameRenderer::new());
    a.set_ddgi_settings(scratch);
    a.set_ddgi_enabled(Some(true));
    a.set_probe_updates_per_frame(Some(0));
    b.set_ddgi_settings(per_probe);
    b.set_ddgi_enabled(Some(true));
    b.set_probe_updates_per_frame(Some(0));
    let (mut most, mut rows_compared) = (0, 0usize);
    for n in 1..=150u32 {
        let lab = match n {
            1..=99 => scene(EYE, 50.0),
            100..=125 => scene(EYE, 25.0),
            _ => scene([EYE[0] + 2.5, EYE[1], EYE[2]], 25.0),
        };
        let (ra, rb) = (frame(&mut a, &device, &lab), frame(&mut b, &device, &lab));
        assert_eq!(
            ra.bases, rb.bases,
            "frame {n}: the volumes stand where they stood"
        );
        assert!(
            ra.data == rb.data,
            "frame {n}: probe data words differ with the ray scratch"
        );
        assert_eq!(
            ra.rays.len(),
            rb.rays.len(),
            "frame {n}: the readback is per probe slot"
        );
        let traced = traced_slots(&ra);
        assert!(
            traced.len() <= 99,
            "frame {n}: {} probes traced, 99 rows",
            traced.len()
        );
        for &slot in &traced {
            let rays = |r: &DdgiReadback| -> Vec<u32> {
                r.rays[slot * 64..slot * 64 + 64]
                    .iter()
                    .flatten()
                    .map(|v| v.to_bits())
                    .collect()
            };
            assert!(rays(&ra) == rays(&rb), "frame {n}: slot {slot}'s rays differ");
        }
        rows_compared += traced.len();
        most = most.max(traced.len());
    }
    // The budget bound on some frame (72 young probes traced at once), and the settled cadence ran too.
    assert!(most >= 72, "the most probes traced on one frame: {most}");
    assert!(rows_compared > 16 * 288, "{rows_compared} rows compared");
}

/// ADR-10133, the scratch's bound when the budget's passes do not run on a frame that makes probes young (they
/// always do; the test turns them off, `ddgi_skip_young_passes`). The first update finds every probe young and
/// no count from an update before, so it queues until the rows are full: exactly 99 probes trace and the rest
/// wait (no row is written twice, no probe is stamped without rays). From the second update the count is known
/// and past the budget, so the young probes take turns, one frame in four each (288 / 72): at most 72 young
/// probes a frame, and every probe still takes its sixteen updates, within 4 · 16 frames and the first.
#[test]
fn the_ray_scratch_holds_its_rows_without_the_budgets_passes() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    let mut r = renderer(72);
    r.ddgi_skip_young_passes(true);
    let lab = scene(EYE, 50.0);
    let first = frame(&mut r, &device, &lab);
    let total = slots(&first);
    assert_eq!(total, 288);
    let stamped = |rb: &DdgiReadback| records(rb).iter().filter(|(tag, _)| tag[3] >= 1).count();
    assert_eq!(
        traced_slots(&first).len(),
        99,
        "the first update fills the rows and no more"
    );
    assert_eq!(stamped(&first), 99, "a probe without a row took no update");
    let mut settled_at = None;
    for n in 2..=80u32 {
        let rb = frame(&mut r, &device, &lab);
        let traced = traced_slots(&rb);
        assert!(
            traced.len() <= 99,
            "frame {n}: {} probes traced, 99 rows",
            traced.len()
        );
        let ages: Vec<i32> = records(&rb).iter().map(|(tag, _)| tag[3]).collect();
        // A probe traced while young has at most sixteen updates after this one.
        let young_traced = traced.iter().filter(|&&slot| ages[slot] <= YOUNG).count();
        assert!(
            young_traced <= 72,
            "frame {n}: {young_traced} young probes traced"
        );
        if settled_at.is_none() && ages.iter().all(|&age| age >= YOUNG) {
            settled_at = Some(n);
        }
    }
    let settled_at = settled_at.unwrap_or_else(|| panic!("every probe settles within 80 frames"));
    // Sixteen updates at one frame in four cannot take fewer than 61 frames for the probes the first update
    // left out; with every young probe tracing every frame (no scratch) they would take 16.
    assert!((61..=80).contains(&settled_at), "settled at frame {settled_at}");
}

/// KI-GI-006 (ADR-10204 decision 6): with a fixed tight budget (~1/10 of probes) and the eye
/// moving one probe spacing per frame so near probes constantly scroll in, the age-aware scheduler
/// must ensure every young probe that remains in the volume takes its first trace within
/// `young_settle_frames()` and continues making progress (never starved by near scrolling probes),
/// without changing the default off policy.
#[test]
fn kib_render_gi_probe_updates_moving_camera_tight_budget_progresses_every_probe() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(device) = device() else {
        return;
    };
    assert_eq!(DdgiSettings::default().young_budget, 0);
    // 288 probes (2 cascades of 6 × 4 × 6 at 1 m and 3 m), tight budget = 28 (~1/10 of probes).
    let budget = 28u32;
    let st = settings(budget);
    let settle = st.young_settle_frames();
    let max_wait = 16u32 + (st.probe_count() as u32).div_ceil(budget);
    assert!(max_wait < settle, "aging bound {max_wait} < settle {settle}");

    let mut r = renderer(budget);
    // Track, per slot, the current world cell, the frame that cell appeared (became young),
    // whether it traced at least once, and the worst wait before first trace.
    let total = st.probe_count() as usize;
    let mut slot_cell: Vec<Option<[i32; 3]>> = vec![None; total];
    let mut young_since: Vec<u32> = vec![0; total];
    let mut first_traced: Vec<bool> = vec![false; total];
    let mut max_first_wait = 0u32;
    let mut cascade1_traced = 0usize;
    let per_cascade = (st.dims[0] * st.dims[1] * st.dims[2]) as usize;

    // Move 1 finest spacing per frame back and forth over a 2 m patrol (so cascade 0 scrolls 24
    // fresh near probes on EVERY frame while cascade 1 probes stay in the volume across the run).
    // Without aging, near cascade 0 probes consume all 28 budget slots every frame and far
    // cascade 1 probes starve with 0 traces for the entire run.
    let frames = 48u32;
    for f in 1..=frames {
        // Oscillate X by 1 m/frame between 0 m and 2 m: 0, 1, 2, 1, 0, 1, 2, ...
        let phase = (f - 1) % 4;
        let x = match phase {
            0 => 0.0,
            1 | 3 => 1.0,
            _ => 2.0,
        };
        let lab = scene([x, EYE[1], EYE[2]], 50.0);
        let rb = frame(&mut r, &device, &lab);
        let recs = records(&rb);
        let this_frame = recs.iter().map(|(_, stamp)| *stamp).max().unwrap_or(0);
        let mut young_traced_this_frame = 0u32;
        for (slot, &(tag, stamp)) in recs.iter().enumerate() {
            let cell = [tag[0], tag[1], tag[2]];
            let age = tag[3];
            if slot_cell[slot] != Some(cell) {
                slot_cell[slot] = Some(cell);
                young_since[slot] = this_frame;
                first_traced[slot] = false;
            }
            if stamp == this_frame && age <= YOUNG {
                young_traced_this_frame += 1;
            }
            if age > 0 && !first_traced[slot] {
                first_traced[slot] = true;
                let wait = this_frame.saturating_sub(young_since[slot]);
                max_first_wait = max_first_wait.max(wait);
                if slot >= per_cascade {
                    cascade1_traced += 1;
                }
            }
        }
        assert!(
            young_traced_this_frame <= budget,
            "frame {f}: {young_traced_this_frame} young probes traced, over budget {budget}"
        );
    }

    // Every cascade-1 probe stayed in the volume for all 48 frames (> max_wait = 27).
    // Every one of them MUST have traced at least once within the aging bound.
    let mut starved = 0usize;
    let mut max_age_seen = 0i32;
    let mut min_c1_age = i32::MAX;
    let final_rb = r.ddgi_read_back(&device).expect("read back").expect("probes ran");
    for (slot, &(tag, _)) in records(&final_rb).iter().enumerate() {
        max_age_seen = max_age_seen.max(tag[3]);
        if slot >= per_cascade {
            min_c1_age = min_c1_age.min(tag[3]);
            if tag[3] == 0 {
                starved += 1;
            }
        }
    }
    assert_eq!(
        starved, 0,
        "{starved} of {per_cascade} far probes starved with 0 traces over {frames} frames \
         (budget {budget}, cascade1_traced={cascade1_traced}, max_age={max_age_seen})"
    );
    assert!(
        max_first_wait <= max_wait + 1 && max_first_wait <= settle,
        "worst wait before first trace {max_first_wait} exceeded aging bound {max_wait} (settle {settle})"
    );
    assert!(
        min_c1_age >= 1,
        "every far probe must make progress (min cascade-1 age {min_c1_age})"
    );
}
