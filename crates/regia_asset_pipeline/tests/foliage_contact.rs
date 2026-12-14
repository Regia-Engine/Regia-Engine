// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 14 contact bars on cooked plants (ADR-11019): a character brushing a shrub, the
//! response against speed and mass, a passive body paying the plant's elastic work, coupled
//! spring-back through the parent and siblings, the release projection into the modes, the
//! ring-down after the last contact against the free plant's (ADR-11139) and the free ring-down's
//! damping against the preset (ADR-11096). The contact run time is
//! `regia_render::foliage_dynamics::contact`.

use regia_asset_pipeline::plant_dynamics::{
    PlantMeshInput, RigBranch, RigBranches, VertexBranch, cook_branches, cook_branches_with_mesh,
};
use regia_core::math::Vec3;
use regia_render::foliage_dynamics::contact::{
    ContactPlant, LocalPusher, PusherCapsule, PusherDrive, T2Outcome, elastic_energy, modal_angles,
    modal_energy, modal_part, project_into_modes,
};
use regia_render::foliage_dynamics::runtime::{ModalBank, SpeciesTable};
use regia_render::foliage_dynamics::{PlantDynamics, foliage_preset};

const HZ: f32 = 60.0;
const DT: f32 = 1.0 / HZ;

/// A straight stem from `base` along `dir` (unit) of length `len` in `segments` segments.
fn stem(
    base: [f64; 3],
    dir: [f64; 3],
    len: f64,
    segments: usize,
    r0: f64,
    parent: Option<usize>,
) -> RigBranch {
    RigBranch {
        points: (0..=segments)
            .map(|i| {
                let t = len * i as f64 / segments as f64;
                [base[0] + dir[0] * t, base[1] + dir[1] * t, base[2] + dir[2] * t]
            })
            .collect(),
        radii: (0..=segments)
            .map(|i| r0 * (1.0 - 0.6 * i as f64 / segments as f64))
            .collect(),
        parent,
        level: None,
    }
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    v.map(|c| c / l)
}

/// The owner's shrub: five 1.1 m stems of four segments (6 mm at the base, about 4 Hz), rooted on
/// a line 0.36 m from the path
/// axis (z = 0) and leaning into it, so a capsule of radius 0.3 m walking along x meets their
/// upper halves while every root stays outside its path.
fn five_stem_shrub() -> RigBranches {
    let branches = (0..5)
        .map(|i| {
            let x = -0.3 + 0.15 * i as f64;
            let lean = unit([0.05 * (i as f64 - 2.0), 1.0, -0.35]);
            stem([x, 0.0, 0.36], lean, 1.1, 4, 0.006, None)
        })
        .collect();
    RigBranches {
        branches,
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

/// Leaf area per stem of the leafy shrub, m² (one side): three vertical cards of 0.2 m along
/// each stem's upper three segments, about thirty 40 cm² leaves.
const SHRUB_LEAF_AREA_M2: f64 = 0.12;

/// [`five_stem_shrub`] with leaves: per stem, a vertical card (two triangles, normal horizontal)
/// of `leaf_m2 / 3` centred on each of its upper three segments, bound to the stem. The cook gives
/// the bones the cards' area, drag area and mass (the preset's leaf areal density) and grows
/// their contact capsules by the cards' half width.
fn leafy_five_stem_shrub(leaf_m2: f64) -> (RigBranches, PlantMeshInput) {
    let mut branches = five_stem_shrub();
    let mut mesh = PlantMeshInput::default();
    let mut vertices = Vec::new();
    let h = 0.2f64;
    let w = leaf_m2 / 3.0 / h;
    for (i, br) in branches.branches.iter().enumerate() {
        for seg in 1..br.points.len() - 1 {
            let (a, b) = (br.points[seg], br.points[seg + 1]);
            let mid = [0.5 * (a[0] + b[0]), 0.5 * (a[1] + b[1]), 0.5 * (a[2] + b[2])];
            let d = unit([b[0] - a[0], b[1] - a[1], b[2] - a[2]]);
            let base = mesh.positions.len() as u32;
            for (su, sv) in [(-0.5, -0.5), (0.5, -0.5), (0.5, 0.5), (-0.5, 0.5)] {
                mesh.positions.push(
                    [
                        mid[0] + su * w + sv * h * d[0],
                        mid[1] + sv * h * d[1],
                        mid[2] + sv * h * d[2],
                    ]
                    .map(|c| c as f32),
                );
                vertices.push(VertexBranch {
                    branch: Some(i),
                    leaf: true,
                });
            }
            mesh.indices
                .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    mesh.leaf = vec![true; mesh.positions.len()];
    branches.vertices = vertices;
    (branches, mesh)
}

/// One stem rooted on the path axis.
fn path_stem() -> RigBranches {
    RigBranches {
        branches: vec![stem([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], 1.0, 4, 0.012, None)],
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

/// A sapling: one 2 m stem of eight segments, 3 cm at the base.
fn sapling() -> RigBranches {
    RigBranches {
        branches: vec![stem([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], 2.0, 8, 0.03, None)],
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

/// A small tree: a 1.5 m trunk of three segments and three 0.8 m laterals of two segments from
/// its top joint.
fn small_tree() -> RigBranches {
    let mut branches = vec![stem([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], 1.5, 3, 0.03, None)];
    for k in 0..3 {
        let a = std::f64::consts::TAU * k as f64 / 3.0;
        branches.push(stem(
            [0.0, 1.5, 0.0],
            unit([a.cos(), 0.6, a.sin()]),
            0.8,
            2,
            0.012,
            Some(0),
        ));
    }
    RigBranches {
        branches,
        vertices: Vec::new(),
        fixed_joints: false,
    }
}

fn cook(branches: &RigBranches, preset: &str, modes: usize) -> PlantDynamics {
    let preset = foliage_preset(preset).expect("preset");
    cook_branches(branches, preset, modes, 256).expect("cook")
}

/// A character's capsule (r 0.3 m, 1.8 m tall) centred on x, on the path axis.
fn character(x: f32, radius: f32) -> PusherCapsule {
    PusherCapsule::new(Vec3::new(x, radius, 0.0), Vec3::new(x, 1.8 - radius, 0.0), radius)
}

fn pusher(capsules: Vec<PusherCapsule>, velocity: [f32; 3], mass: f32, drive: PusherDrive) -> LocalPusher {
    let v2 = velocity[0] * velocity[0] + velocity[1] * velocity[1] + velocity[2] * velocity[2];
    LocalPusher {
        index: 0,
        capsules,
        velocity,
        drive,
        mass_kg: mass,
        kinetic_j: 0.5 * mass * v2,
        strength: 1.0,
    }
}

/// The deepest contact point inside `capsule` (metres, ≤ 0 when none is inside).
fn worst_penetration(plant: &ContactPlant, capsule: &PusherCapsule) -> f32 {
    plant
        .contact_points()
        .iter()
        .map(|(p, r)| regia_render::foliage_dynamics::contact::capsule_penetration(*p, *r, capsule).0)
        .fold(f32::NEG_INFINITY, f32::max)
}

/// The bones that end a branch (no child).
fn tip_bones(model: &PlantDynamics) -> Vec<usize> {
    (0..model.bones.len())
        .filter(|&b| model.bones.iter().all(|c| usize::from(c.parent) != b))
        .collect()
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

struct Walk {
    /// Per tip bone, its displacement from rest per tick.
    tips: Vec<Vec<[f32; 3]>>,
    /// Worst penetration after each tick's solve while in contact.
    worst: f32,
    /// The first tick after which the capsule never touches again.
    clear_tick: usize,
    /// Ticks that reported a contact.
    touched: usize,
    /// The largest pass_through count.
    pass_through: u32,
    /// The plant's first-mode period, s.
    period_s: f32,
    /// The largest joint angle seen, rad, and α_max.
    max_angle: f32,
    alpha_max: f32,
}

/// Walks a driven capsule of mass `mass` along +x at `speed` past `model`, from x = −1.2 m for
/// `secs` seconds.
fn walk(model: &PlantDynamics, speed: f32, mass: f32, secs: f32) -> Walk {
    walk_with(model, speed, mass, secs, 1.0)
}

/// Scales a species' drag areas by `factor` (a leafy crown on a cook without leaves).
fn scale_drag(sp: &mut SpeciesTable, factor: f32) {
    for d in sp.sample_drag.iter_mut().chain(sp.bone_drag.iter_mut()) {
        *d *= factor;
    }
}

/// [`walk`] with the plant's drag area scaled by `leaf_drag` (a leafy crown on a cook without
/// leaves, as the runtime lane's storm-hour test does).
fn walk_with(model: &PlantDynamics, speed: f32, mass: f32, secs: f32, leaf_drag: f32) -> Walk {
    let mut plant = ContactPlant::new(model, DT, 16);
    if leaf_drag != 1.0 {
        scale_drag(&mut plant.species, leaf_drag);
        plant.bank = ModalBank::new(vec![plant.species.clone()], vec![0]);
    }
    let tips = tip_bones(model);
    let rest = plant.tips();
    let mut out = Walk {
        tips: vec![Vec::new(); tips.len()],
        worst: 0.0,
        clear_tick: 0,
        touched: 0,
        pass_through: 0,
        period_s: std::f32::consts::TAU / plant.species.omega[0],
        max_angle: 0.0,
        alpha_max: plant.species.alpha_max,
    };
    let ticks = (secs * HZ) as usize;
    for i in 0..ticks {
        let x = -1.2 + speed * DT * (i + 1) as f32;
        let cap = character(x, 0.3);
        let o: T2Outcome = plant.tick(&[pusher(vec![cap], [speed, 0.0, 0.0], mass, PusherDrive::Driven)]);
        if o.touched {
            out.touched += 1;
            out.clear_tick = i + 1;
            out.worst = out.worst.max(worst_penetration(&plant, &cap));
        }
        out.pass_through = out.pass_through.max(o.pass_through);
        let angles = modal_angles(
            &plant.species,
            &plant.bank.q(0, false),
            &plant.bank.forces(0, false),
        );
        for (a, e) in angles.iter().zip(plant.t2.extra()) {
            let m = ((a[0] + e[0]).powi(2) + (a[1] + e[1]).powi(2)).sqrt();
            out.max_angle = out.max_angle.max(m.min(out.alpha_max));
        }
        let now = plant.tips();
        for (k, &b) in tips.iter().enumerate() {
            out.tips[k].push([0, 1, 2].map(|c| now[b][c] - rest[b][c]));
        }
    }
    out
}

fn norm(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

fn peak_tip(w: &Walk) -> f32 {
    w.tips
        .iter()
        .flat_map(|t| t.iter().map(|d| norm(*d)))
        .fold(0.0, f32::max)
}

#[test]
fn character_brushes_a_bush() {
    // The shrub's stems carry leaves (their drag damps the ring-down in still air, their mass
    // slows it).
    let (branches, mesh) = leafy_five_stem_shrub(SHRUB_LEAF_AREA_M2);
    let preset = foliage_preset("shrub").expect("preset");
    let model = cook_branches_with_mesh(&branches, &mesh, preset, 16, 256).expect("cook");
    let w = walk(&model, 1.5, 70.0, 5.0);
    println!(
        "shrub: {} bones, first mode {:.3} s, contact ticks {}, worst penetration {:.4} m, peak tip {:.3} m",
        model.bones.len(),
        w.period_s,
        w.touched,
        w.worst,
        peak_tip(&w)
    );
    assert!(
        w.touched > 10,
        "the capsule brushes the shrub ({} ticks)",
        w.touched
    );
    assert!(
        w.worst <= 0.01,
        "after each tick's solve no contact point is more than 1 cm inside the capsule (worst {:.4} m)",
        w.worst
    );
    for (k, t) in w.tips.iter().enumerate() {
        let peak = t.iter().map(|d| norm(*d)).fold(0.0, f32::max);
        assert!(peak > 0.02, "stem {k} was pushed (peak {peak:.4} m)");
        let after = &t[w.clear_tick..];
        // Recorded, not asserted (ADR-11096 item 2: the spec's former 2-period number
        // is not supported by the sourced damping).
        let last_big = after
            .iter()
            .rposition(|d| norm(*d) > 0.05 * peak)
            .map_or(0, |i| i + 1);
        println!(
            "  stem {k}: peak {:.3} m, within 5 % of peak {:.2} first-mode periods after the capsule clears",
            peak,
            last_big as f32 / HZ / w.period_s
        );
        // At least one overshoot: the tip crosses its rest position against its release direction.
        let release = t[w.clear_tick.saturating_sub(1)];
        let rn = norm(release).max(1e-9);
        let along: Vec<f32> = after
            .iter()
            .map(|d| (d[0] * release[0] + d[1] * release[1] + d[2] * release[2]) / rn)
            .collect();
        assert!(
            along.iter().any(|a| *a < -0.01 * peak),
            "stem {k} springs back with at least one overshoot (min along release {:.4} m)",
            along.iter().copied().fold(f32::INFINITY, f32::min)
        );
    }
    // Spring-back (spec 141 § 14 as corrected by ADR-11096 item 2, the ADR-11139 (b)
    // comparison): after a stem's own last contact its tip rings down per half period no slower
    // than the same plant released freely (still air, no contact) from that stem's pose at the
    // release: the held correction, the release projection and the out-of-basis remainder add no
    // ringing. The free ring-down's own damping is checked against the preset in
    // `the_shrubs_free_ring_down_has_the_presets_damping`.
    let released = brush_and_release(&model, 300);
    assert_eq!(released.len(), w.tips.len());
    for (s, r) in released.iter().enumerate() {
        let free = free_release(&model, &r.pose, r.tip, r.along.len());
        let floor = 0.015 * r.peak;
        let brushed_peaks = half_peaks(&r.along);
        let free_peaks = half_peaks(&free);
        let (Some(brushed), Some(control)) = (
            decay_per_half_period(&brushed_peaks, floor),
            decay_per_half_period(&free_peaks, floor),
        ) else {
            panic!("stem {s}: too few half cycles above {floor:.4} m ({brushed_peaks:?} / {free_peaks:?})");
        };
        println!(
            "  stem {s}: released at tick {} at {:.3} m (peak {:.3}); decay per half period brushed {brushed:.3}, \
             free {control:.3}",
            r.release_tick, r.at_release, r.peak
        );
        assert!(brushed < 1.0 && control < 1.0, "stem {s}: both ring down");
        assert!(
            brushed <= control + 0.04,
            "stem {s}: the brushed tail decays as the free plant's ({brushed:.3} vs {control:.3} per half period)"
        );
    }
    // A stem rooted in the path bends to α_max and the leg passes it.
    let rooted = cook(&path_stem(), "shrub", 16);
    let w = walk(&rooted, 1.5, 70.0, 2.0);
    println!(
        "rooted stem: max angle {:.3} rad of {:.3}, pass_through {}",
        w.max_angle, w.alpha_max, w.pass_through
    );
    assert!(w.pass_through > 0, "the rooted stem counts as pass_through");
    assert!(
        w.max_angle >= 0.99 * w.alpha_max,
        "the rooted stem bends to α_max ({:.3} of {:.3})",
        w.max_angle,
        w.alpha_max
    );
}

#[test]
fn driven_response_scales_with_speed() {
    let model = cook(&five_stem_shrub(), "shrub", 16);
    let peaks: Vec<f32> = [0.5f32, 1.5, 4.0]
        .iter()
        .map(|&v| peak_tip(&walk(&model, v, 70.0, 2.4 / v + 3.0)))
        .collect();
    println!("peak tip at 0.5, 1.5, 4 m/s: {peaks:?}");
    assert!(
        peaks[0] < peaks[1] && peaks[1] < peaks[2],
        "peak tip strictly increasing with speed: {peaks:?}"
    );
    let masses: Vec<f32> = [5.0f32, 70.0, 2000.0]
        .iter()
        .map(|&m| peak_tip(&walk(&model, 1.5, m, 4.6)))
        .collect();
    println!("peak tip at 5, 70, 2000 kg: {masses:?}");
    let lo = masses.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = masses.iter().copied().fold(0.0, f32::max);
    assert!(
        hi <= 1.05 * lo,
        "within 5 % across masses (geometry decides): {masses:?}"
    );
}

/// Throws a passive ball (r 0.12 m) at `speed` along +x straight at the sapling, 1.2 m up:
/// `(peak tip deflection, kinetic-energy loss, the plant's work)`, the work being the largest
/// mechanical energy the plant held while in contact (the elastic energy of its pose plus the
/// kinetic energy of its modes and of its held correction).
fn throw(model: &PlantDynamics, mass: f32, speed: f32) -> (f32, f32, f32) {
    let mut plant = ContactPlant::new(model, DT, 16);
    let top = tip_bones(model)[0];
    let rest = plant.tips()[top];
    let mut x = -0.5f32;
    let mut v = speed;
    let ke0 = 0.5 * mass * v * v;
    let mut peak = 0.0f32;
    let mut work = 0.0f64;
    for _ in 0..(2.0 * HZ) as usize {
        x += v * DT;
        let ball = PusherCapsule::sphere(Vec3::new(x, 1.2, 0.0), 0.12);
        let o = plant.tick(&[pusher(vec![ball], [v, 0.0, 0.0], mass, PusherDrive::Passive)]);
        let paid: f32 = o.shares.iter().map(|s| s.energy_j).sum();
        v = (v * v - 2.0 * paid / mass).max(0.0).sqrt();
        if o.touched {
            let sp = &plant.species;
            let angles: Vec<[f32; 2]> =
                modal_angles(sp, &plant.bank.q(0, false), &plant.bank.forces(0, false))
                    .iter()
                    .zip(plant.t2.extra())
                    .map(|(a, e)| [a[0] + e[0], a[1] + e[1]])
                    .collect();
            let qd: Vec<f32> = (0..sp.modes)
                .map(|k| plant.bank.mode_state(0, k, false)[1])
                .collect();
            let correction_qd = project_into_modes(sp, &plant.table, &plant.t2.rate);
            let e = f64::from(elastic_energy(&plant.table, &angles))
                + modal_energy(sp, &[], &qd)
                + modal_energy(sp, &[], &correction_qd);
            work = work.max(e);
        }
        peak = peak.max(dist(plant.tips()[top], rest));
    }
    (peak, ke0 - 0.5 * mass * v * v, work as f32)
}

#[test]
fn passive_body_pays_the_plant() {
    let model = cook(&sapling(), "broadleaf_sapling", 16);
    let mut last = 0.0f32;
    for m in [0.5f32, 2.0, 10.0, 70.0] {
        let (peak, ke_loss, work) = throw(&model, m, 3.0);
        println!(
            "{m:5.1} kg: peak tip {peak:.4} m, kinetic energy loss {ke_loss:.4} J, the plant's work {work:.4} J"
        );
        assert!(
            peak > last,
            "deflection strictly increasing with mass ({m} kg: {peak} <= {last})"
        );
        last = peak;
        assert!(work > 0.0, "{m} kg: the plant took elastic work");
        assert!(
            (ke_loss - work).abs() <= 0.10 * work,
            "{m} kg: kinetic-energy loss {ke_loss} equals the elastic work {work} within 10 %"
        );
    }
    // And with speed, at one mass.
    let slow = throw(&model, 2.0, 1.0).0;
    let fast = throw(&model, 2.0, 3.0).0;
    assert!(slow < fast, "deflection increasing with speed ({slow} < {fast})");
}

#[test]
fn pushing_one_branch_moves_its_parent_and_siblings() {
    let model = cook(&small_tree(), "broadleaf_sapling", 16);
    let mut plant = ContactPlant::new(&model, DT, 16);
    let tips = tip_bones(&model);
    // A lateral's tip bone is pushed; the trunk's top bone is the parent; another lateral's tip a
    // sibling.
    let trunk_top = (0..model.bones.len())
        .min_by(|&a, &b| {
            dist(model.bones[a].tip, [0.0, 1.5, 0.0]).total_cmp(&dist(model.bones[b].tip, [0.0, 1.5, 0.0]))
        })
        .unwrap_or(0);
    assert!(tips.len() >= 3, "three lateral tips");
    let (pushed, sibling) = (tips[0], tips[1]);
    let rest = plant.tips();
    let tip0 = rest[pushed];
    // An arm (a vertical capsule, r 4 cm) sweeps sideways through the pushed tip for 0.25 s, then
    // leaves.
    let side = {
        let d = [tip0[0], 0.0, tip0[2]];
        let l = (d[0] * d[0] + d[2] * d[2]).sqrt().max(1e-6);
        [-d[2] / l, 0.0, d[0] / l]
    };
    let speed = 1.0f32;
    let start = [tip0[0] - side[0] * 0.2, tip0[1], tip0[2] - side[2] * 0.2];
    let mut traj: [Vec<f32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for i in 0..(3.0 * HZ) as usize {
        let t = (i + 1) as f32 * DT;
        let pushers = if t < 0.4 {
            let c = [0, 1, 2].map(|k| start[k] + side[k] * speed * t);
            vec![pusher(
                vec![PusherCapsule::new(
                    Vec3::from(c) - Vec3::new(0.0, 0.25, 0.0),
                    Vec3::from(c) + Vec3::new(0.0, 0.25, 0.0),
                    0.04,
                )],
                [side[0] * speed, 0.0, side[2] * speed],
                5.0,
                PusherDrive::Driven,
            )]
        } else {
            Vec::new()
        };
        plant.tick(&pushers);
        let now = plant.tips();
        for (slot, b) in traj.iter_mut().zip([pushed, trunk_top, sibling]) {
            let d = [0, 1, 2].map(|c| now[b][c] - rest[b][c]);
            slot.push(d[0] * side[0] + d[2] * side[2]);
        }
    }
    // The free motion after the arm has gone: each trajectory's largest excursion and when it
    // happens. An independent-spring model would leave the parent and the sibling at rest; a
    // coupled one moves them, out of step with the pushed branch.
    let after = (0.45 * HZ) as usize;
    let peak_at = |v: &[f32]| {
        (after..v.len())
            .max_by(|&a, &b| v[a].abs().total_cmp(&v[b].abs()))
            .unwrap_or(after)
    };
    let amp = |v: &[f32]| v.iter().fold(0.0f32, |a, x| a.max(x.abs()));
    let first_crossing = |v: &[f32]| {
        (after + 1..v.len())
            .find(|&i| v[i - 1].signum() != v[i].signum() && v[i - 1] != 0.0)
            .unwrap_or(v.len())
    };
    println!(
        "pushed {:.4} m (after: peak tick {}, first crossing {}), parent {:.4} m ({}, {}), sibling {:.4} m ({}, {})",
        amp(&traj[0]),
        peak_at(&traj[0]),
        first_crossing(&traj[0]),
        amp(&traj[1]),
        peak_at(&traj[1]),
        first_crossing(&traj[1]),
        amp(&traj[2]),
        peak_at(&traj[2]),
        first_crossing(&traj[2])
    );
    assert!(amp(&traj[0]) > 0.02, "the pushed branch moves");
    assert!(amp(&traj[1]) > 1e-3, "the parent moves (non-zero)");
    assert!(amp(&traj[2]) > 1e-3, "the sibling moves (non-zero)");
    let lagged = |v: &[f32]| {
        peak_at(v).abs_diff(peak_at(&traj[0])) >= 1
            || first_crossing(v).abs_diff(first_crossing(&traj[0])) >= 1
    };
    assert!(
        lagged(&traj[1]),
        "the parent's motion is phase-lagged against the pushed branch"
    );
    assert!(
        lagged(&traj[2]),
        "the sibling's motion is phase-lagged against the pushed branch"
    );
}

#[test]
fn release_projects_into_modes() {
    // A single four-bone stem has 8 degrees of freedom: all 8 modes are kept, so the projection is
    // the whole correction.
    let model = cook(&path_stem(), "shrub", 16);
    let mut plant = ContactPlant::new(&model, DT, 16);
    let sp = plant.species.clone();
    assert_eq!(sp.modes, 2 * sp.bones, "full basis");
    // 1. A correction in the span of the kept modes projects to its coefficients, energy kept.
    let c: Vec<f32> = (0..sp.modes).map(|k| 0.02 * (k as f32 + 1.0).recip()).collect();
    let delta = modal_part(&sp, &c);
    let dq = project_into_modes(&sp, &plant.table, &delta);
    for k in 0..sp.modes {
        assert!(
            (dq[k] - c[k]).abs() <= 1e-3 * c[0].abs(),
            "mode {k}: {} vs {}",
            dq[k],
            c[k]
        );
    }
    let e_modal = modal_energy(&sp, &dq, &[]);
    let e_corr = f64::from(elastic_energy(&plant.table, &delta));
    assert!(
        (e_modal - e_corr).abs() <= 0.05 * e_corr,
        "span: modal {e_modal} vs correction {e_corr}"
    );
    // 2. A real contact: hold the stem bent by a resting capsule, then remove it; the modal energy
    //    right after release equals the held correction's energy.
    let cap = PusherCapsule::new(Vec3::new(0.25, 0.3, 0.0), Vec3::new(0.25, 1.5, 0.0), 0.3);
    // It approaches from 0.6 m over 30 ticks (no artificial initial overlap), then rests 30 ticks.
    for i in 0..60 {
        let x = 0.35 - 0.35 * (i.min(30) as f32 / 30.0);
        plant.tick(&[pusher(
            vec![cap.moved(Vec3::new(x, 0.0, 0.0))],
            [0.0; 3],
            70.0,
            PusherDrive::Driven,
        )]);
    }
    // The correction the release projects: the held one after its free first-mode step.
    let t = sp.transitions[0];
    let released: Vec<[f32; 2]> = plant
        .t2
        .delta
        .iter()
        .zip(&plant.t2.rate)
        .map(|(d, v)| [0, 1].map(|c| t.a[0] * d[c] + t.a[1] * v[c]))
        .collect();
    let e_held = f64::from(elastic_energy(&plant.table, &released));
    let o = plant.tick(&[]);
    assert!(o.released, "the contact ends");
    let q = plant.bank.q(0, false);
    let qd: Vec<f32> = (0..sp.modes)
        .map(|k| plant.bank.mode_state(0, k, false)[1])
        .collect();
    let e_after = modal_energy(&sp, &q, &[]);
    println!(
        "held correction energy {e_held:.5} J, modal potential energy after release {e_after:.5} J, kinetic {:.5} J",
        modal_energy(&sp, &[], &qd)
    );
    assert!(e_held > 1e-4, "the capsule bent the stem");
    assert!(
        (e_after - e_held).abs() <= 0.05 * e_held,
        "release: modal {e_after} vs correction {e_held}"
    );
}

#[test]
fn bone_drag_projections_sum_to_the_wind_projections() {
    // The run time's per-bone centre-of-pressure shapes, aggregated over each wind sample by drag
    // area, are the cook's wind projections (ADR-11051): the per-bone drag gives a plant at rest
    // in a wind the same generalized forces the samples did.
    for (name, model) in [
        ("shrub", cook(&five_stem_shrub(), "shrub", 16)),
        ("small tree", cook(&small_tree(), "broadleaf_sapling", 16)),
        ("sapling", cook(&sapling(), "broadleaf_sapling", 16)),
    ] {
        let sp = SpeciesTable::new(&model, DT, 16);
        let mut area = vec![0.0f64; sp.samples];
        for b in &model.bones {
            area[usize::from(b.sample)] += f64::from(b.drag_area_m2);
        }
        let (mut worst, mut scale) = (0.0f64, 0.0f64);
        for k in 0..sp.modes {
            for (s, &area_s) in area.iter().enumerate() {
                let mut sum = [0.0f64; 3];
                for (b, bone) in model.bones.iter().enumerate() {
                    if usize::from(bone.sample) != s || area_s <= 0.0 {
                        continue;
                    }
                    let share = f64::from(bone.drag_area_m2) / area_s;
                    let w = sp.bone_projections[k * sp.bones + b];
                    for (acc, wc) in sum.iter_mut().zip(w) {
                        *acc += share * f64::from(wc);
                    }
                }
                let want = sp.wind_projections[k * sp.samples + s];
                for (got, wc) in sum.iter().zip(want) {
                    worst = worst.max((got - f64::from(wc)).abs());
                    scale = scale.max(f64::from(wc).abs());
                }
            }
        }
        println!("{name}: per-bone projections vs wind projections: max |Δ| {worst:.3e} of {scale:.3e}");
        assert!(scale > 0.0, "{name}: the plant has wind projections");
        assert!(worst <= 1e-4 * scale, "{name}: {worst:e} > 1e-4 x {scale:e}");
    }
}

/// Ticks until the tip of bone `tip` stays within 5 % of its peak displacement, in first-mode
/// periods, after a kick of the joint rates `rates` in still air.
fn ring_down(model: &PlantDynamics, leaf_drag: f32, rates: &[[f32; 2]], tip: usize) -> (f32, f32) {
    let mut plant = ContactPlant::new(model, DT, 16);
    scale_drag(&mut plant.species, leaf_drag);
    plant.bank = ModalBank::new(vec![plant.species.clone()], vec![0]);
    let dqd = project_into_modes(&plant.species, &plant.table, rates);
    plant.bank.add_plant_state(0, &vec![0.0; dqd.len()], &dqd);
    let rest = ContactPlant::new(model, DT, 16).tips()[tip];
    let mut d = Vec::new();
    for _ in 0..(4.0 * HZ) as usize {
        plant.bank.step(&[], &[]);
        d.push(dist(plant.tips()[tip], rest));
    }
    let peak = d.iter().copied().fold(0.0, f32::max);
    let last = d.iter().rposition(|x| *x > 0.05 * peak).map_or(0, |i| i + 1);
    let period = std::f32::consts::TAU / plant.species.omega[0];
    (last as f32 / HZ / period, peak)
}

#[test]
fn a_lone_stem_keeps_its_aerodynamic_damping() {
    // One stem of the five-stem shrub, kicked alone, rings down as the same stem cooked on its
    // own (ADR-11051): before, the drag acted on each wind sample's mean velocity, which the
    // four still stems sharing the sample cut to a fifth, so a stem moving alone (as after a
    // brush) kept only its structural damping.
    let shrub = cook(&five_stem_shrub(), "shrub", 16);
    let mut single_branches = five_stem_shrub();
    single_branches.branches.truncate(1);
    let single = cook(&single_branches, "shrub", 16);
    let n = single.bones.len();
    for b in 0..n {
        assert_eq!(
            shrub.bones[b].pivot, single.bones[b].pivot,
            "stem 0 is the shrub's first {n} bones"
        );
    }
    // The single stem's first-mode joint shape, at a first-mode rate of 3 (tip speed about 1 m/s).
    let shape: Vec<[f32; 2]> = (0..n).map(|b| single.angle_shapes[b]).collect();
    let kick = |bones: usize| -> Vec<[f32; 2]> {
        (0..bones)
            .map(|b| shape.get(b).map_or([0.0; 2], |a| [3.0 * a[0], 3.0 * a[1]]))
            .collect()
    };
    let tip = n - 1;
    for leaf in [1.0f32, 300.0] {
        let (alone, peak_alone) = ring_down(&single, leaf, &kick(n), tip);
        let (in_shrub, peak_shrub) = ring_down(&shrub, leaf, &kick(shrub.bones.len()), tip);
        println!(
            "leaf drag x{leaf}: within 5 % of peak after {alone:.2} periods alone (peak {peak_alone:.3} m), \
             {in_shrub:.2} in the shrub (peak {peak_shrub:.3} m)"
        );
        assert!(
            // A quarter: the shrub keeps 16 of its 40 modes, so part of the stem's higher modes
            // (and their share of the drag) is cut; the threshold crossing moves by whole ticks.
            (in_shrub - alone).abs() <= 0.25 * alone.max(0.5),
            "leaf drag x{leaf}: the shrub's stem rings down as the lone stem ({in_shrub:.2} vs {alone:.2} periods)"
        );
    }
}

/// The root bone of `bone` (its ancestor without a parent).
fn root_bone(model: &PlantDynamics, mut bone: usize) -> usize {
    for _ in 0..model.bones.len() {
        let parent = model.bones[bone].parent;
        if parent == regia_render::foliage_dynamics::NO_PARENT {
            break;
        }
        bone = usize::from(parent);
    }
    bone
}

/// The signed extrema of `s` between its sign changes (the half-cycle peaks), in order.
fn half_peaks(s: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut best = 0.0f32;
    for w in s.windows(2) {
        if w[0].abs() > best.abs() {
            best = w[0];
        }
        if w[0] * w[1] < 0.0 {
            out.push(best);
            best = 0.0;
        }
    }
    out.push(best);
    out
}

/// The mean of `|p[i+1]| / |p[i]|` over the half-cycle peaks after the first (which may be cut by
/// the release) while both stay above `floor`: the decay per half period.
fn decay_per_half_period(peaks: &[f32], floor: f32) -> Option<f32> {
    let kept: Vec<f32> = peaks
        .iter()
        .skip(1)
        .map(|p| p.abs())
        .take_while(|p| *p > floor)
        .collect();
    let ratios: Vec<f32> = kept.windows(2).map(|w| w[1] / w[0]).collect();
    (!ratios.is_empty()).then(|| ratios.iter().sum::<f32>() / ratios.len() as f32)
}

/// The tip displacement of `tip` along its first sample's direction, per tick, in still air after
/// `angles` (joint angles, zero rate) are released into a fresh plant's modes.
fn free_release(model: &PlantDynamics, angles: &[[f32; 2]], tip: usize, ticks: usize) -> Vec<f32> {
    let mut plant = ContactPlant::new(model, DT, 16);
    let rest = plant.tips()[tip];
    let dq = project_into_modes(&plant.species, &plant.table, angles);
    plant.bank.add_plant_state(0, &dq, &vec![0.0; dq.len()]);
    let start = plant.tips()[tip];
    let dir = [0, 1, 2].map(|c| start[c] - rest[c]);
    let dn = norm(dir).max(1e-9);
    let mut out = vec![dn];
    for _ in 0..ticks {
        plant.bank.step(&[], &[]);
        let now = plant.tips()[tip];
        out.push((0..3).map(|c| (now[c] - rest[c]) * dir[c]).sum::<f32>() / dn);
    }
    out
}

/// One stem of a brushed plant at its own last contact (from [`brush_and_release`]).
struct StemRelease {
    /// The stem's tip bone.
    tip: usize,
    /// The tick of its last contact (the first tick after it is in `along`).
    release_tick: usize,
    /// Its tip's largest displacement over the walk, m.
    peak: f32,
    /// Its tip's displacement at the release, m.
    at_release: f32,
    /// Its tip's displacement along the release direction per tick after the release, m.
    along: Vec<f32>,
    /// The plant's joint angles at the release on this stem's bones (zero elsewhere), rad.
    pose: Vec<[f32; 2]>,
}

/// Walks the 70 kg capsule (r 0.3 m) along +x at 1.5 m/s past `model` for `ticks` ticks (the walk
/// of [`walk`]) and returns, per stem, its tip's motion after its OWN last contact (a contact point
/// within 3 mm of the capsule) and the plant's pose on that stem at the release.
fn brush_and_release(model: &PlantDynamics, ticks: usize) -> Vec<StemRelease> {
    use regia_render::foliage_dynamics::contact::capsule_penetration;
    let mut plant = ContactPlant::new(model, DT, 16);
    let bones = plant.species.bones;
    let tips = tip_bones(model);
    let roots: Vec<usize> = tips.iter().map(|&t| root_bone(model, t)).collect();
    let stem_of: Vec<Option<usize>> = (0..bones)
        .map(|b| roots.iter().position(|&r| r == root_bone(model, b)))
        .collect();
    let rest = plant.tips();
    let mut series: Vec<Vec<[f32; 3]>> = vec![Vec::new(); tips.len()];
    let mut angles: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut last_touch = vec![0usize; tips.len()];
    for i in 0..ticks {
        let x = -1.2 + 1.5 * DT * (i + 1) as f32;
        let cap = character(x, 0.3);
        plant.tick(&[pusher(vec![cap], [1.5, 0.0, 0.0], 70.0, PusherDrive::Driven)]);
        let points = plant.contact_points();
        let mut k = 0;
        for (b, stem) in stem_of.iter().enumerate() {
            for _ in 0..plant.table.points[b] {
                let (p, r) = points[k];
                k += 1;
                if let Some(s) = *stem
                    && capsule_penetration(p, r, &cap).0 > -0.003
                {
                    last_touch[s] = i + 1;
                }
            }
        }
        angles.push(
            modal_angles(
                &plant.species,
                &plant.bank.q(0, false),
                &plant.bank.forces(0, false),
            )
            .iter()
            .zip(plant.t2.extra())
            .map(|(a, e)| [a[0] + e[0], a[1] + e[1]])
            .collect(),
        );
        let now = plant.tips();
        for (s, &b) in tips.iter().enumerate() {
            series[s].push([0, 1, 2].map(|c| now[b][c] - rest[b][c]));
        }
    }
    series
        .iter()
        .enumerate()
        .map(|(s, t)| {
            let rel = last_touch[s];
            assert!(
                rel > 0 && rel + 120 < ticks,
                "stem {s} is brushed and released in the walk (tick {rel})"
            );
            let release = t[rel - 1];
            let rn = norm(release).max(1e-9);
            StemRelease {
                tip: tips[s],
                release_tick: rel,
                peak: t.iter().map(|d| norm(*d)).fold(0.0, f32::max),
                at_release: rn,
                along: t[rel..]
                    .iter()
                    .map(|d| (d[0] * release[0] + d[1] * release[1] + d[2] * release[2]) / rn)
                    .collect(),
                pose: (0..bones)
                    .map(|b| {
                        if stem_of[b] == Some(s) {
                            angles[rel - 1][b]
                        } else {
                            [0.0; 2]
                        }
                    })
                    .collect(),
            }
        })
        .collect()
}

/// `pose` scaled so the tip of `tip` starts `amplitude_m` out (read from a small probe, where the
/// tip moves linearly with the pose).
fn pose_with_tip_amplitude(
    model: &PlantDynamics,
    pose: &[[f32; 2]],
    tip: usize,
    amplitude_m: f32,
) -> Vec<[f32; 2]> {
    let scaled = |s: f32| -> Vec<[f32; 2]> { pose.iter().map(|a| [a[0] * s, a[1] * s]).collect() };
    let probe = 1e-3
        / pose
            .iter()
            .map(|a| a[0].abs().max(a[1].abs()))
            .fold(1e-9, f32::max);
    let unit_tip = free_release(model, &scaled(probe), tip, 0)[0] / probe;
    scaled(amplitude_m / unit_tip.max(1e-9))
}

#[test]
fn the_shrubs_free_ring_down_has_the_presets_damping() {
    // Spec 141 § 14 spring-back, second half (ADR-11096 item 2): the free ring-down that
    // `character_brushes_a_bush` compares the brushed tail against has the `shrub` preset's
    // damping. Each stem of the cooked leafy shrub is released, at rest in still air, from its pose
    // at its own last contact of the walk, scaled down to a pull-and-release test's amplitude, and
    // the effective damping ratio of the decay (single-degree-of-freedom fit of the half-cycle
    // peaks, the method of the cited field studies) must be the preset's within 10 %. The sourced
    // numbers (Jackson et al. 2019, whole broadleaf trees pulled and released) are linear fits, so
    // the check runs where the decay is linear: two amplitudes a factor of two apart must give the
    // same ratio. At brushing amplitudes the per-bone leaf drag adds an amplitude-dependent share
    // on top (`a_leafy_stem_is_damped_more_than_a_bare_one_and_more_when_plucked_harder`); that
    // value is printed, not asserted.
    let (branches, mesh) = leafy_five_stem_shrub(SHRUB_LEAF_AREA_M2);
    let preset = foliage_preset("shrub").expect("preset");
    let zeta = preset.damping_ratio as f32;
    let model = cook_branches_with_mesh(&branches, &mesh, preset, 16, 256).expect("cook");
    let released = brush_and_release(&model, 300);
    for (s, r) in released.iter().enumerate() {
        let mut fitted = Vec::new();
        for amplitude in [0.001f32, 0.002] {
            let pose = pose_with_tip_amplitude(&model, &r.pose, r.tip, amplitude);
            let d = free_release(&model, &pose, r.tip, (4.0 * HZ) as usize);
            assert!(
                (d[0] - amplitude).abs() <= 0.1 * amplitude,
                "stem {s}: the tip starts {:.5} m out (want {amplitude} m)",
                d[0]
            );
            let peaks = half_peaks(&d);
            let ratio = decay_per_half_period(&peaks, 0.1 * amplitude)
                .unwrap_or_else(|| panic!("stem {s}, {amplitude} m: too few half cycles ({peaks:?})"));
            fitted.push(zeta_from_half_period_decay(ratio));
        }
        let brushing = free_release(&model, &r.pose, r.tip, r.along.len());
        let at_brushing =
            decay_per_half_period(&half_peaks(&brushing), 0.015 * r.peak).map(zeta_from_half_period_decay);
        println!(
            "stem {s}: free ring-down effective zeta {:.4} at 1 mm, {:.4} at 2 mm (preset {zeta:.3}); \
             from the release pose itself ({:.3} m): {}",
            fitted[0],
            fitted[1],
            r.at_release,
            at_brushing.map_or_else(|| "n/a".to_owned(), |z| format!("{z:.4}"))
        );
        assert!(
            (fitted[0] - fitted[1]).abs() <= 0.005,
            "stem {s}: the decay is linear at a pull test's amplitude ({:.4} vs {:.4})",
            fitted[0],
            fitted[1]
        );
        for z in &fitted {
            assert!(
                (z - zeta).abs() <= 0.1 * zeta,
                "stem {s}: the free ring-down's effective zeta {z:.4} is the preset's {zeta:.3} within 10 %"
            );
        }
    }
}

/// The first stem of [`leafy_five_stem_shrub`] cooked alone (one branch, its three leaf cards),
/// or of [`five_stem_shrub`] without leaves when `leaf_m2` is zero.
fn one_shrub_stem(leaf_m2: f64) -> PlantDynamics {
    let preset = foliage_preset("shrub").expect("preset");
    if leaf_m2 <= 0.0 {
        let mut branches = five_stem_shrub();
        branches.branches.truncate(1);
        return cook_branches(&branches, preset, 16, 256).expect("cook");
    }
    let (mut branches, mut mesh) = leafy_five_stem_shrub(leaf_m2);
    // Stem 0's three cards are the first 12 vertices and 18 indices.
    branches.branches.truncate(1);
    branches.vertices.truncate(12);
    mesh.positions.truncate(12);
    mesh.leaf.truncate(12);
    mesh.indices.truncate(18);
    cook_branches_with_mesh(&branches, &mesh, preset, 16, 256).expect("cook")
}

/// The effective damping ratio of a free ring-down whose tip falls by `r` per half period
/// (`r = exp(−π ζ / √(1 − ζ²))`).
fn zeta_from_half_period_decay(r: f32) -> f32 {
    let l = r.ln();
    -l / (std::f32::consts::PI * std::f32::consts::PI + l * l).sqrt()
}

/// The pluck test of a stem (bent into its first-mode shape until its tip is `amplitude_m` out,
/// released at rest in still air): the effective damping ratio over the first half cycles,
/// while the tip stays above a quarter of the pluck.
fn pluck_zeta(model: &PlantDynamics, amplitude_m: f32) -> f32 {
    let tip = model.bones.len() - 1;
    let shape: Vec<[f32; 2]> = model
        .angle_shapes
        .iter()
        .take(model.bones.len())
        .copied()
        .collect();
    // The mass-normalized shape bends the stem far past α_max, so the tip's reach per unit of
    // shape is read from a small probe (where the tip moves linearly) and scaled.
    let scaled = |s: f32| -> Vec<[f32; 2]> { shape.iter().map(|a| [a[0] * s, a[1] * s]).collect() };
    let probe = 1e-3;
    let unit_tip = free_release(model, &scaled(probe), tip, 0)[0] / probe;
    let d = free_release(
        model,
        &scaled(amplitude_m / unit_tip.max(1e-9)),
        tip,
        (3.0 * HZ) as usize,
    );
    assert!(
        (d[0] - amplitude_m).abs() <= 0.1 * amplitude_m,
        "pluck {amplitude_m} m: the tip starts {:.4} m out",
        d[0]
    );
    let peaks = half_peaks(&d);
    let r = decay_per_half_period(&peaks, 0.25 * amplitude_m)
        .unwrap_or_else(|| panic!("pluck {amplitude_m} m: too few half cycles ({peaks:?})"));
    zeta_from_half_period_decay(r)
}

#[test]
fn a_leafy_stem_is_damped_more_than_a_bare_one_and_more_when_plucked_harder() {
    // ADR-11096 item 2: the two behaviors the cited field studies
    // agree on, as a pluck test of one shrub stem in still air (release from a bent pose, decay of
    // the half-cycle peaks, the single-degree-of-freedom fit those studies use):
    // - leaves raise the damping ratio (leaf-on above leaf-off in pull-and-release and pluck tests
    //   of broadleaf trees and branches);
    // - the foliage's share is aerodynamic drag, so it grows with the motion's amplitude, while
    //   bare wood keeps about its structural ratio.
    // The run time carries this through the per-bone drag on each bone's own relative velocity
    // (ADR-11051), weighted by each bone's leaf drag area; the preset's ζ is the plant's linear
    // (small-amplitude) damping and the drag adds its amplitude-dependent share on top (ADR-11096).
    let structural = foliage_preset("shrub").expect("preset").damping_ratio as f32;
    let bare = one_shrub_stem(0.0);
    let leafy = one_shrub_stem(SHRUB_LEAF_AREA_M2);
    let amplitudes = [0.02f32, 0.05, 0.10, 0.20];
    let mut foliage = Vec::new();
    for a in amplitudes {
        let zb = pluck_zeta(&bare, a);
        let zl = pluck_zeta(&leafy, a);
        println!(
            "pluck {a:.2} m: effective zeta bare {zb:.4}, leafy ({SHRUB_LEAF_AREA_M2} m2) {zl:.4}, foliage share {:.4} \
             (structural {structural:.3})",
            zl - zb
        );
        assert!(
            zl > zb + 0.002,
            "pluck {a} m: the leafy stem is damped more than the bare one ({zl:.4} vs {zb:.4})"
        );
        assert!(
            (zb - structural).abs() < 0.03,
            "pluck {a} m: the bare stem keeps about its structural ratio ({zb:.4} vs {structural:.3})"
        );
        foliage.push(zl - zb);
    }
    for (w, a) in foliage.windows(2).zip(amplitudes.windows(2)) {
        assert!(
            w[1] > w[0],
            "the foliage share grows from a {} m to a {} m pluck ({:.4} -> {:.4})",
            a[0],
            a[1],
            w[0],
            w[1]
        );
    }
}
