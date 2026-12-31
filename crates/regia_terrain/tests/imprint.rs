// SPDX-License-Identifier: MPL-2.0
//! Body imprints (ADR-16982): a pressed or dragged body pushes loose ground into a rim and the
//! rim slumps to rest, through the deformation journal, with the sum of heights unchanged.
//!
//! Everything here runs the CPU path the fixed step owns: [`ImprintRuntime::step`] on a
//! [`TerrainMap`] with a [`TerrainDeformation`] journal. No GPU device is opened.

use regia_terrain::{
    DeformJournal, DeformOpMm, DirtyRect, ImprintContact, ImprintRuntime, ImprintSettings, ImprintSkipReason,
    SandMaterial, SandMaterialMap, TerrainDeformation, TerrainMap,
};

/// Samples per side: 0.25 m spacing over 32 m, with a sample at the world origin.
const SIDE: u32 = 129;
const WORLD_M: f32 = 32.0;
const CELL_MM: i64 = 250;
/// Length of a 60 Hz fixed step in microseconds.
const STEP_US: u32 = 16_667;
const STEPS_PER_SECOND: usize = 60;
/// Weight of a 500 kg crate in newtons.
const CRATE_LOAD_N: f32 = 500.0 * 9.81;
/// Weight of a 1 kg ball in newtons.
const BALL_LOAD_N: f32 = 9.81;
const CRATE: u64 = 7;

fn flat_map() -> TerrainMap {
    TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        WORLD_M,
        100.0,
        -50.0,
    )
    .expect("flat map")
}

fn enabled() -> ImprintSettings {
    ImprintSettings {
        enabled: true,
        ..ImprintSettings::default()
    }
}

fn full_rect() -> DirtyRect {
    DirtyRect {
        col_start: 0,
        col_end: SIDE,
        row_start: 0,
        row_end: SIDE,
    }
}

/// A 1 m crate (0.5 m half sizes) of 500 kg centered at `center`.
fn crate_at(center: [f32; 2]) -> ImprintContact {
    ImprintContact::pressed_box(CRATE, center, [0.5, 0.5], CRATE_LOAD_N)
}

/// One simulated terrain: the map, its journal and the imprint runtime.
struct Sim {
    map: TerrainMap,
    deform: TerrainDeformation,
    runtime: ImprintRuntime,
    settings: ImprintSettings,
    imprint_ops: u64,
    slump_ops: u64,
}

impl Sim {
    fn new(settings: ImprintSettings) -> Self {
        Self {
            map: flat_map(),
            deform: TerrainDeformation::default(),
            runtime: ImprintRuntime::default(),
            settings,
            imprint_ops: 0,
            slump_ops: 0,
        }
    }

    /// Runs one fixed step and checks that it kept the sum of heights.
    fn step(&mut self, contacts: &[ImprintContact]) -> regia_terrain::ImprintStepReport {
        let before = self.height_sum_mm();
        let report = self.runtime.step(
            &self.settings,
            &mut self.deform,
            &mut self.map,
            None,
            contacts,
            STEP_US,
        );
        assert_eq!(
            self.height_sum_mm(),
            before,
            "a step changed the sum of heights (ops {}, slumps {})",
            report.imprint_ops,
            report.slump_ops
        );
        self.imprint_ops += u64::from(report.imprint_ops);
        self.slump_ops += u64::from(report.slump_ops);
        report
    }

    fn heights_mm(&self) -> Vec<i32> {
        self.deform.heights_mm_rect(&self.map, &full_rect())
    }

    fn height_sum_mm(&self) -> i64 {
        self.heights_mm().iter().map(|&h| i64::from(h)).sum()
    }

    fn height_bits(&self) -> Vec<u32> {
        (0..(SIDE * SIDE) as usize)
            .map(|i| self.map.heights()[i].to_bits())
            .collect()
    }

    /// Steps with no contact until every window sleeps; returns the steps taken.
    fn settle(&mut self) -> usize {
        for steps in 0..600 {
            if self.runtime.is_sleeping() {
                return steps;
            }
            self.step(&[]);
        }
        panic!("the windows did not sleep in 10 s");
    }
}

fn height_mm(heights: &[i32], col: u32, row: u32) -> i32 {
    heights[(row * SIDE + col) as usize]
}

/// Column or row of the sample at world coordinate `mm`.
fn index_of(mm: i64) -> u32 {
    ((mm + i64::from(SIDE / 2) * CELL_MM) / CELL_MM) as u32
}

/// Presses the crate at `center` for `steps` steps.
fn press(sim: &mut Sim, center: [f32; 2], steps: usize) {
    let contact = crate_at(center);
    for _ in 0..steps {
        sim.step(&[contact]);
    }
}

/// Drags the crate from `x = -2.5` to `x = +2.5` at 1 m/s along `z = 0`, then lifts it.
fn drag(sim: &mut Sim) {
    let steps = 5 * STEPS_PER_SECOND;
    for i in 0..=steps {
        let x = -2.5 + 5.0 * (i as f32 / steps as f32);
        sim.step(&[crate_at([x, 0.0]).sliding([1.0, 0.0])]);
    }
}

#[test]
fn press_conserves_volume() {
    let mut sim = Sim::new(enabled());
    let start = sim.heights_mm();
    assert!(start.iter().all(|&h| h == 0));

    press(&mut sim, [0.0, 0.0], 2 * STEPS_PER_SECOND);
    let pressed = sim.heights_mm();
    assert_eq!(
        pressed.iter().map(|&h| i64::from(h)).sum::<i64>(),
        0,
        "the sum of height changes is not zero before settling"
    );
    // The crate made a mark: the sample under its center went down, the ring around it went up.
    let mid = SIDE / 2;
    assert!(
        height_mm(&pressed, mid, mid) < -50,
        "center {}",
        height_mm(&pressed, mid, mid)
    );
    assert!(pressed.iter().any(|&h| h > 0), "no rim");
    assert!(sim.imprint_ops > 0);
    assert!(sim.runtime.moved_volume_mm3() > 0);

    sim.settle();
    let settled = sim.heights_mm();
    assert_eq!(
        settled.iter().map(|&h| i64::from(h)).sum::<i64>(),
        0,
        "the sum of height changes is not zero after settling"
    );
    assert!(height_mm(&settled, mid, mid) < -50);
    // Far from the crate nothing moved.
    assert_eq!(height_mm(&settled, mid + 20, mid), 0);
    assert_eq!(height_mm(&settled, mid, mid - 20), 0);
}

#[test]
fn drag_makes_a_furrow_with_berms() {
    let mut sim = Sim::new(enabled());
    drag(&mut sim);
    sim.settle();
    let heights = sim.heights_mm();
    assert_eq!(heights.iter().map(|&h| i64::from(h)).sum::<i64>(), 0);

    let mid_row = SIDE / 2;
    // Along the middle three meters of the drag the center line is lower than the start and the
    // ground beside the furrow is higher, on both sides.
    for x_mm in (-1500..=1500).step_by(CELL_MM as usize) {
        let col = index_of(x_mm);
        assert!(
            height_mm(&heights, col, mid_row) < 0,
            "center line at x = {x_mm} mm is {} mm",
            height_mm(&heights, col, mid_row)
        );
        let side_max = |rows: std::ops::RangeInclusive<u32>| {
            rows.map(|row| height_mm(&heights, col, row)).max().unwrap_or(0)
        };
        let near = side_max(mid_row - 6..=mid_row - 3);
        let far = side_max(mid_row + 3..=mid_row + 6);
        assert!(near > 0, "no berm on the -Z side at x = {x_mm} mm");
        assert!(far > 0, "no berm on the +Z side at x = {x_mm} mm");
    }

    // The pile pushed ahead of the crate holds more than what lies behind its start.
    let raised_in = |cols: std::ops::Range<u32>| -> i64 {
        let mut sum = 0i64;
        for row in 0..SIDE {
            for col in cols.clone() {
                sum += i64::from(height_mm(&heights, col, row).max(0));
            }
        }
        sum
    };
    // The crate's leading edge ends at x = +3.0 m and its trailing edge starts at x = -3.0 m.
    let front = raised_in(index_of(3000) + 1..SIDE);
    let rear = raised_in(0..index_of(-3000));
    assert!(front > rear, "front pile {front} mm, rear {rear} mm");
    assert!(front > 0);
}

#[test]
fn sinking_stops() {
    let mut sim = Sim::new(enabled());
    let contact = crate_at([0.0, 0.0]);
    let mid = SIDE / 2;

    // The crate reaches its depth and the rim settles in under two seconds.
    let mut last_change = 0usize;
    for step in 1..=2 * STEPS_PER_SECOND {
        let report = sim.step(&[contact]);
        if report.changed.is_some() {
            last_change = step;
        }
    }
    assert!(last_change > 0, "the crate made no mark");
    assert!(
        last_change < 2 * STEPS_PER_SECOND,
        "heights still changed in step {last_change}"
    );
    assert!(sim.runtime.is_sleeping(), "the window is still awake after 2 s");
    let depth = sim.heights_mm();
    let final_depth = -height_mm(&depth, mid, mid);
    assert!(final_depth > 50, "final depth {final_depth} mm");
    let sand = sim.settings.material(SandMaterial::Sand);
    assert!(final_depth <= (sand.max_depth_m * 1000.0) as i32);
    let journal_len = sim.deform.journal_len();
    let digest = sim.deform.state_digest();

    // Ten more seconds under the same load: no sample changes, no journal entry, asleep.
    for _ in 0..10 * STEPS_PER_SECOND {
        let report = sim.step(&[contact]);
        assert_eq!(report.imprint_ops, 0);
        assert_eq!(report.slump_ops, 0);
        assert!(report.changed.is_none());
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].reason, ImprintSkipReason::AtRest);
        assert!(sim.runtime.is_sleeping());
    }
    assert_eq!(sim.heights_mm(), depth);
    assert_eq!(sim.deform.journal_len(), journal_len);
    assert_eq!(sim.deform.state_digest(), digest);
}

#[test]
fn light_body_leaves_no_mark() {
    let mut sim = Sim::new(enabled());
    sim.deform
        .set_material_map(Some(SandMaterialMap::uniform(SIDE, SIDE, SandMaterial::Soil)));
    let bits = sim.height_bits();
    let ball = ImprintContact::pressed_disc(3, [0.0, 0.0], 0.1, BALL_LOAD_N);
    for _ in 0..2 * STEPS_PER_SECOND {
        let report = sim.step(&[ball]);
        assert_eq!(report.imprint_ops, 0);
        assert_eq!(report.slump_ops, 0);
        assert_eq!(report.seq, None);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].body, 3);
        assert_eq!(report.skipped[0].reason, ImprintSkipReason::LightLoad);
    }
    assert_eq!(sim.deform.journal_len(), 0, "a light body wrote a journal entry");
    assert_eq!(sim.deform.journal_seq(), 0);
    assert_eq!(sim.height_bits(), bits);
    assert!(sim.runtime.is_sleeping());
    assert_eq!(sim.runtime.ops_total(), 0);
    // The same ball rolling leaves no mark either.
    let report = sim.step(&[ball.sliding([2.0, 0.0])]);
    assert_eq!(report.imprint_ops, 0);
    assert_eq!(sim.deform.journal_len(), 0);
}

#[test]
fn tile_border_keeps_volume() {
    // Edit tiles are 32 samples wide. Column and row 64 lie on a tile corner; column and row 80
    // lie in the middle of a tile, 16 samples (4 m) away.
    let shift_cells = 16u32;
    let on_border = index_of(0);
    assert!(on_border.is_multiple_of(regia_terrain::EDIT_CELL_SIZE));
    assert_eq!((on_border + shift_cells) % regia_terrain::EDIT_CELL_SIZE, 16);

    let mut border = Sim::new(enabled());
    press(&mut border, [0.0, 0.0], STEPS_PER_SECOND);
    border.settle();
    let mut inside = Sim::new(enabled());
    press(&mut inside, [4.0, 4.0], STEPS_PER_SECOND);
    inside.settle();

    let a = border.heights_mm();
    let b = inside.heights_mm();
    assert_eq!(a.iter().map(|&h| i64::from(h)).sum::<i64>(), 0);
    assert_eq!(b.iter().map(|&h| i64::from(h)).sum::<i64>(), 0);
    assert!(a.iter().any(|&h| h < 0));
    // The press on the border is the press inside the tile, moved by 16 samples.
    let reach = 24u32;
    for dr in 0..=2 * reach {
        for dc in 0..=2 * reach {
            let (col, row) = (on_border - reach + dc, on_border - reach + dr);
            assert_eq!(
                height_mm(&a, col, row),
                height_mm(&b, col + shift_cells, row + shift_cells),
                "sample ({col}, {row}) differs from its twin inside the tile"
            );
        }
    }
    // Nothing changed outside the compared square.
    let changed = |heights: &[i32]| heights.iter().filter(|&&h| h != 0).count();
    let mut in_square = 0;
    for dr in 0..=2 * reach {
        for dc in 0..=2 * reach {
            if height_mm(&a, on_border - reach + dc, on_border - reach + dr) != 0 {
                in_square += 1;
            }
        }
    }
    assert_eq!(changed(&a), in_square);
    assert_eq!(changed(&a), changed(&b));

    // A press on the corner of the map has less ground to push into and still loses nothing.
    let mut corner = Sim::new(enabled());
    press(&mut corner, [-16.0, -16.0], STEPS_PER_SECOND);
    corner.settle();
    let c = corner.heights_mm();
    assert!(height_mm(&c, 0, 0) < 0, "corner sample {}", height_mm(&c, 0, 0));
    assert_eq!(c.iter().map(|&h| i64::from(h)).sum::<i64>(), 0);
}

/// A press, a drag across it and a second press, with a pause to settle: the script the replay
/// test runs. Returns the final state digest and the height bits.
fn scripted_run() -> (Sim, u64, Vec<u32>) {
    let mut sim = Sim::new(enabled());
    press(&mut sim, [1.0, -3.0], STEPS_PER_SECOND / 2);
    drag(&mut sim);
    let second = ImprintContact::pressed_disc(11, [-4.0, 5.0], 0.6, 3_000.0);
    for i in 0..STEPS_PER_SECOND {
        // Two bodies in one step, handed over in changing order.
        let first = crate_at([2.0, 0.5]).sliding([0.0, 0.5]);
        if i.is_multiple_of(2) {
            sim.step(&[first, second]);
        } else {
            sim.step(&[second, first]);
        }
    }
    sim.settle();
    let digest = sim.deform.state_digest();
    let bits = sim.height_bits();
    (sim, digest, bits)
}

#[test]
fn replay_gives_the_same_heights() {
    // One thread.
    let (sim, digest, bits) = scripted_run();
    assert!(sim.imprint_ops > 0 && sim.slump_ops > 0);
    let (_, digest_again, bits_again) = scripted_run();
    assert_eq!(digest, digest_again, "two runs differ");
    assert_eq!(bits, bits_again);

    // Eight threads at once: each run owns its terrain, and none depends on the others.
    let runs: Vec<(u64, Vec<u32>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    let (_, digest, bits) = scripted_run();
                    (digest, bits)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("run thread"))
            .collect()
    });
    for (thread_digest, thread_bits) in &runs {
        assert_eq!(*thread_digest, digest, "a run on eight threads differs");
        assert_eq!(thread_bits, &bits);
    }

    // The replay: the journal bytes alone, applied to a fresh terrain without the runtime.
    let bytes = sim
        .deform
        .export_journal(&sim.map)
        .to_bytes()
        .expect("journal bytes");
    let journal = DeformJournal::from_bytes(&bytes).expect("journal decodes");
    assert!(
        journal
            .entries
            .iter()
            .flat_map(|entry| entry.ops.iter())
            .any(|op| matches!(op, DeformOpMm::Imprint { .. })),
        "the journal holds no imprint operation"
    );
    let mut replay_map = flat_map();
    let mut replay = TerrainDeformation::default();
    replay
        .apply_journal_map(&journal, &mut replay_map)
        .expect("journal replays");
    assert_eq!(replay.state_digest(), digest, "the replay digest differs");
    let replay_bits: Vec<u32> = (0..(SIDE * SIDE) as usize)
        .map(|i| replay_map.heights()[i].to_bits())
        .collect();
    assert_eq!(replay_bits, bits, "the replay heights differ");
}

#[test]
fn undo_restores_exactly() {
    let mut sim = Sim::new(enabled());
    let base_bits = sim.height_bits();
    // The digest covers the map the controller is bound to. The first commit binds it and an undo
    // keeps it bound, so the reference is the bound controller before any edit.
    let base_digest = sim
        .deform
        .restore_map(0, &mut sim.map)
        .expect("bind without an edit")
        .digest;

    // One step is one journal entry: undo the first press step alone.
    let report = sim.step(&[crate_at([0.0, 0.0])]);
    assert_eq!(report.imprint_ops, 1);
    assert_eq!(report.seq, Some(1));
    assert_ne!(sim.height_bits(), base_bits);
    sim.deform.restore_map(0, &mut sim.map).expect("undo of one step");
    assert_eq!(
        sim.height_bits(),
        base_bits,
        "undo of one imprint step left a change"
    );
    assert_eq!(sim.deform.state_digest(), base_digest);

    // Undo a whole press with its slumps, back to a point in the middle and then to the start.
    press(&mut sim, [0.0, 0.0], STEPS_PER_SECOND / 4);
    let mid_seq = sim.deform.journal_seq();
    let mid_bits = sim.height_bits();
    let mid_digest = sim.deform.state_digest();
    press(&mut sim, [0.0, 0.0], STEPS_PER_SECOND);
    sim.settle();
    assert!(sim.deform.journal_seq() > mid_seq);
    assert_ne!(sim.height_bits(), mid_bits);

    sim.deform
        .restore_map(mid_seq, &mut sim.map)
        .expect("undo to the middle");
    assert_eq!(sim.height_bits(), mid_bits);
    assert_eq!(sim.deform.state_digest(), mid_digest);
    sim.deform
        .restore_map(0, &mut sim.map)
        .expect("undo to the start");
    assert_eq!(sim.height_bits(), base_bits);
    assert_eq!(sim.deform.state_digest(), base_digest);

    // After the undo the runtime starts from the restored ground: the same press gives the same
    // heights as on fresh ground.
    press(&mut sim, [0.0, 0.0], STEPS_PER_SECOND);
    sim.settle();
    let mut fresh = Sim::new(enabled());
    press(&mut fresh, [0.0, 0.0], STEPS_PER_SECOND);
    fresh.settle();
    assert_eq!(sim.heights_mm(), fresh.heights_mm());
}

#[test]
fn imprint_off_is_bit_identical() {
    let off = ImprintSettings::default();
    assert!(!off.enabled, "imprints must be off by default");

    // The digest and height bits of a terrain no imprint code has touched.
    let untouched_map = flat_map();
    let untouched = TerrainDeformation::default();
    let base_digest = untouched.state_digest();
    let base_bits: Vec<u32> = (0..(SIDE * SIDE) as usize)
        .map(|i| untouched_map.heights()[i].to_bits())
        .collect();

    let mut sim = Sim::new(off);
    press(&mut sim, [0.0, 0.0], STEPS_PER_SECOND);
    drag(&mut sim);
    assert_eq!(sim.imprint_ops, 0);
    assert_eq!(sim.slump_ops, 0);
    assert_eq!(sim.deform.journal_len(), 0);
    assert_eq!(sim.deform.journal_seq(), 0);
    assert_eq!(sim.deform.state_digest(), base_digest);
    assert_eq!(sim.height_bits(), base_bits);
    assert_eq!(sim.runtime.skip_counts(), [0; 9]);
    assert!(sim.runtime.is_sleeping());

    // A dig committed with imprints off gives the digest it gives without the imprint runtime.
    let dig = |deform: &mut TerrainDeformation, map: &mut TerrainMap| {
        let tx = deform.begin(regia_terrain::DeformRegion::Full).expect("begin");
        deform
            .submit(
                tx,
                regia_terrain::DeformOp::Dig {
                    center: [1.0, 2.0],
                    radius_m: 2.0,
                    depth_m: 0.4,
                    falloff: regia_terrain::FalloffProfile::Smoothstep,
                },
            )
            .expect("submit");
        deform.commit_map(tx, map).expect("commit").digest
    };
    let mut plain_map = flat_map();
    let mut plain = TerrainDeformation::default();
    let plain_digest = dig(&mut plain, &mut plain_map);
    let with_runtime = dig(&mut sim.deform, &mut sim.map);
    sim.step(&[crate_at([1.0, 2.0])]);
    assert_eq!(with_runtime, plain_digest);
    assert_eq!(sim.deform.state_digest(), plain.state_digest());
    assert_eq!(sim.deform.journal_len(), 1);
}

/// Samples of the fine beach patch: 50 mm spacing over 6.4 m, so a shoe sole covers several.
const FINE_WORLD_M: f32 = 6.4;
const FINE_CELL_MM: f32 = 50.0;

fn fine_sim() -> Sim {
    let mut sim = Sim::new(enabled());
    sim.map = TerrainMap::from_heights(
        SIDE,
        SIDE,
        vec![0.0; (SIDE * SIDE) as usize],
        FINE_WORLD_M,
        100.0,
        -50.0,
    )
    .expect("fine flat map");
    sim
}

/// The shoe sole of an 80 kg walker standing on one foot.
fn foot_at(body: u64, center: [f32; 2]) -> ImprintContact {
    ImprintContact::pressed_box(body, center, [0.14, 0.05], 80.0 * 9.81)
}

/// Checks a dent centered on the origin: the ground is lower under the contact, higher in the
/// ring around it, unchanged far away, and what went down equals what went up.
fn assert_height_dent(name: &str, sim: &Sim, half_extents: [f32; 2]) {
    let heights = sim.heights_mm();
    let mid = SIDE / 2;
    let center = height_mm(&heights, mid, mid);
    assert!(center <= -10, "{name}: the ground under it is at {center} mm");
    // The height the engine samples (drawing, collision, queries) moved with the journal's.
    let sampled = sim.map.heights()[(mid * SIDE + mid) as usize];
    assert!(sampled <= -0.0095, "{name}: the terrain map is at {sampled} m");

    let (mut cut, mut rim, mut rim_top) = (0i64, 0i64, 0i32);
    let reach_m = half_extents[0].hypot(half_extents[1]) + sim.settings.rim_width_m + 0.5;
    for row in 0..SIDE {
        for col in 0..SIDE {
            let h = height_mm(&heights, col, row);
            let x = (col as f32 - mid as f32) * FINE_CELL_MM / 1000.0;
            let z = (row as f32 - mid as f32) * FINE_CELL_MM / 1000.0;
            if x.hypot(z) > reach_m {
                assert_eq!(h, 0, "{name}: the ground moved at ({x}, {z})");
            }
            cut += i64::from((-h).max(0));
            rim += i64::from(h.max(0));
            rim_top = rim_top.max(h);
        }
    }
    assert!(rim_top > 0, "{name}: no raised rim");
    assert!(cut > 0);
    assert_eq!(
        cut, rim,
        "{name}: the volume cut is not the volume laid on the rim"
    );
}

#[test]
fn feet_wheels_and_props_dent_the_sand_height() {
    let foot = foot_at(1, [0.0, 0.0]);
    // The contact patch of one wheel of a 1200 kg buggy.
    let wheel = ImprintContact::pressed_box(2, [0.0, 0.0], [0.12, 0.1], 300.0 * 9.81);
    // A 60 kg barrel standing on its end.
    let prop = ImprintContact::pressed_disc(3, [0.0, 0.0], 0.15, 60.0 * 9.81);
    for (name, contact) in [("foot", foot), ("wheel", wheel), ("prop", prop)] {
        let mut sim = fine_sim();
        for _ in 0..STEPS_PER_SECOND / 2 {
            sim.step(&[contact]);
        }
        assert_height_dent(name, &sim, contact.half_extents);
        sim.settle();
        assert_height_dent(name, &sim, contact.half_extents);
    }
}

#[test]
fn walking_crowd_stays_in_the_step_budget() {
    // 32 walkers on the coarse grid, each setting a foot down every half second.
    let mut sim = Sim::new(enabled());
    let budget = sim.settings.relax_max_cells_per_step;
    let mut most_cells = 0;
    for step in 0..4 * STEPS_PER_SECOND {
        let stride = (step / (STEPS_PER_SECOND / 2)) as f32 * 0.7;
        let feet: Vec<_> = (0..32u8)
            .map(|walker| {
                let row = f32::from(walker / 4) * 3.5 - 12.25;
                let col = f32::from(walker % 4) * 7.0 - 14.0;
                foot_at(u64::from(walker) + 1, [col + stride, row])
            })
            .collect();
        let report = sim.step(&feet);
        assert!(report.imprint_ops <= 32);
        let cells = sim.runtime.last_step_cells();
        assert!(
            cells <= budget,
            "step {step} relaxed {cells} samples, budget {budget}"
        );
        most_cells = most_cells.max(cells);
    }
    assert!(sim.imprint_ops > 0 && most_cells > 0, "the walkers left no mark");
}
