// SPDX-License-Identifier: MPL-2.0
//! A `.garment.ron` through the XPBD solver: the vertex maps give the stiffness their units say
//! (`docs/formats/garment.md`), and [`ClothPreview`] produces the bits of the in-game path. The same
//! patches are measured on the energies the learned solver minimizes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::time::Duration;

use glam::DVec3;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Affine3A, Isometry, Quat, Vec3};
use regia_physics::cloth::asset::{MapData, MeshRef, SimMeshInput, TearSettings};
use regia_physics::cloth::garment::build::{BodyPose, BoundGarment, CookedGarment, GarmentSkeleton};
use regia_physics::cloth::garment::{
    BodyMeshCollider, GarmentError, GarmentLayerSource, GarmentSource, JointPinDef, StandInAxis,
    StandInProxy, StandInShape, StitchDef,
};
use regia_physics::cloth::learned::LearnedEnergyParams;
use regia_physics::cloth::learned::ref_energy::evaluate_total_energy_f64;
use regia_physics::cloth::{
    BodyProxy, ClothCollider, ClothConfig, ClothError, ClothPlugin, ClothPreview, ClothSet, ClothTorn,
    PoseTarget, PreviewBody,
};

const DT: f32 = 1.0 / 60.0;
const GRAVITY: f32 = 9.81;

/// A garment of one layer named `sheet` with every map at its default.
fn sheet_garment() -> GarmentSource {
    GarmentSource::from_ron_str(
        r#"(
            format_version: 1,
            name: "sheet",
            solver: Xpbd,
            layers: [(
                name: "sheet",
                layer_index: 0,
                sim_mesh: (source: "sheet.glb", node: "Sheet"),
                pattern_rest: RestMesh3d,
                rest_dihedrals: Flat,
            )],
        )"#,
    )
    .expect("the sheet garment loads")
}

fn constant(value: f32) -> MapData {
    MapData::Sparse {
        default: value,
        entries: Vec::new(),
    }
}

fn at(entries: Vec<(u32, f32)>) -> MapData {
    MapData::Sparse {
        default: 0.0,
        entries,
    }
}

fn set_map(layer: &mut GarmentLayerSource, name: &str, data: MapData) {
    layer.maps.insert(name.to_owned(), data);
}

/// `columns` by `rows` cells spanned by `across` and `down` from `origin`; vertex `(c, r)` is
/// `r * (columns + 1) + c`.
fn grid(origin: Vec3, across: Vec3, down: Vec3, columns: u32, rows: u32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    for r in 0..=rows {
        for c in 0..=columns {
            mesh.positions
                .push(origin + across * (c as f32 / columns as f32) + down * (r as f32 / rows as f32));
        }
    }
    let row = columns + 1;
    for r in 0..rows {
        for c in 0..columns {
            let v = r * row + c;
            // The diagonal alternates, so the mesh favors neither side.
            if (r + c).is_multiple_of(2) {
                mesh.triangles.push([v, v + row, v + 1]);
                mesh.triangles.push([v + 1, v + row, v + row + 1]);
            } else {
                mesh.triangles.push([v, v + row, v + row + 1]);
                mesh.triangles.push([v, v + row + 1, v + 1]);
            }
        }
    }
    mesh
}

/// A third of the area of the triangles at every vertex.
fn vertex_areas(mesh: &SimMeshInput) -> Vec<f32> {
    let mut areas = vec![0.0; mesh.positions.len()];
    for t in &mesh.triangles {
        let [a, b, c] = t.map(|i| mesh.positions[i as usize]);
        for &i in t {
            areas[i as usize] += (b - a).cross(c - a).length() / 6.0;
        }
    }
    areas
}

fn preview(garment: &GarmentSource, meshes: &[SimMeshInput]) -> ClothPreview {
    let cooked = CookedGarment::cook(garment, meshes, None).expect("cooks");
    ClothPreview::new(cooked, PreviewBody::default()).expect("previews")
}

fn positions(preview: &ClothPreview) -> Vec<Vec3> {
    let mut out = vec![Vec3::ZERO; preview.particle_count()];
    preview.positions(&mut out).expect("sized");
    out
}

fn run(preview: &mut ClothPreview, steps: u32) {
    for _ in 0..steps {
        assert_eq!(preview.step(DT).expect("steps"), 1);
    }
}

fn moved_to(translation: Vec3) -> BodyPose {
    BodyPose {
        root: Isometry::from_translation(translation),
        joints: Vec::new(),
    }
}

// --- The units of the maps.

/// The positions at which the elastic energies of the learned solver balance gravity.
///
/// The learned solver walks down this energy with a trained network, so where it ends depends on the
/// training. The units of the maps are a property of the energy alone, and its minimum is found here
/// by Newton steps on a Hessian from differences of the gradients. Every step is one implicit step of
/// `STEP` seconds from rest, whose inertia keeps the Hessian definite.
fn learned_rest_state(garment: &GarmentSource, mesh: &SimMeshInput) -> Vec<Vec3> {
    const STEP: f32 = 0.5;
    const DIFFERENCE: f64 = 1e-6;
    let cooked = CookedGarment::cook(garment, std::slice::from_ref(mesh), None).expect("cooks");
    let energy = cooked.bind(None).expect("binds").learned_mesh();
    let params = LearnedEnergyParams {
        dt: STEP,
        attach_stiffness: garment.learned_params.attach_stiffness,
        ..LearnedEnergyParams::default()
    };
    let rest: Vec<DVec3> = mesh.positions.iter().map(|p| p.as_dvec3()).collect();
    assert_eq!(rest.len(), energy.vertices.len());
    let calm = vec![DVec3::ZERO; rest.len()];
    let free: Vec<usize> = (0..rest.len() * 3)
        .filter(|&dof| !energy.vertices[dof / 3].pin)
        .collect();
    let mut x = rest.clone();
    for _ in 0..40 {
        let gradient = |at: &[DVec3]| -> Vec<f64> {
            let out =
                evaluate_total_energy_f64(&energy, at, &x, &rest, &calm, &params, true).expect("evaluates");
            free.iter().map(|&dof| out.gradients[dof / 3][dof % 3]).collect()
        };
        let now = gradient(&x);
        if now.iter().all(|g| g.abs() < 1e-9) {
            return x.iter().map(|p| p.as_vec3()).collect();
        }
        // One row per free coordinate; the Hessian is symmetric, so rows and columns are the same.
        let mut system: Vec<Vec<f64>> = free
            .iter()
            .zip(&now)
            .map(|(&dof, g)| {
                let mut moved = x.clone();
                moved[dof / 3][dof % 3] += DIFFERENCE;
                let ahead = gradient(&moved);
                moved[dof / 3][dof % 3] -= 2.0 * DIFFERENCE;
                let behind = gradient(&moved);
                let mut row: Vec<f64> = ahead
                    .iter()
                    .zip(&behind)
                    .map(|(a, b)| (a - b) / (2.0 * DIFFERENCE))
                    .collect();
                row.push(-g);
                row
            })
            .collect();
        for (&dof, step) in free.iter().zip(solve_linear(&mut system)) {
            x[dof / 3][dof % 3] += step;
        }
    }
    panic!("the energy found no rest state");
}

/// Gaussian elimination with row pivoting; the last entry of a row is its right-hand side.
fn solve_linear(rows: &mut [Vec<f64>]) -> Vec<f64> {
    let n = rows.len();
    for column in 0..n {
        let pivot = (column..n)
            .max_by(|&a, &b| rows[a][column].abs().total_cmp(&rows[b][column].abs()))
            .expect("a row is left");
        rows.swap(column, pivot);
        let (done, below) = rows.split_at_mut(column + 1);
        let top = &done[column];
        for row in below {
            let factor = row[column] / top[column];
            if factor != 0.0 {
                for (value, above) in row[column..].iter_mut().zip(&top[column..]) {
                    *value -= factor * above;
                }
            }
        }
    }
    let mut out = vec![0.0; n];
    for r in (0..n).rev() {
        let known: f64 = rows[r][r + 1..n]
            .iter()
            .zip(&out[r + 1..])
            .map(|(a, b)| a * b)
            .sum();
        out[r] = (rows[r][n] - known) / rows[r][r];
    }
    out
}

/// A strip that hangs from its top row with a weight on its bottom row. `tri_ke` and `tri_ka` come
/// from a Young's modulus and Poisson's ratio with the importer formulas of `docs/formats/garment.md`.
struct StretchPatch {
    garment: GarmentSource,
    mesh: SimMeshInput,
    /// Weight of every vertex in newtons.
    weights: Vec<f32>,
}

impl StretchPatch {
    /// Young's modulus times the thickness, in N/m.
    const EH: f32 = 1000.0;
    const POISSON: f32 = 0.3;
    const WIDTH: f32 = 0.1;
    const LENGTH: f32 = 0.4;
    const COLUMNS: u32 = 4;
    const ROWS: u32 = 16;

    fn new() -> Self {
        const STRAIN: f32 = 0.01;
        let (columns, rows) = (Self::COLUMNS, Self::ROWS);
        // The loaded row rests near the origin. Its corrections per sweep are the smallest ones, and
        // `f32` drops part of them where the coordinates are larger.
        let mesh = grid(
            Vec3::Y * Self::LENGTH,
            Vec3::X * Self::WIDTH,
            Vec3::NEG_Y * Self::LENGTH,
            columns,
            rows,
        );
        let row = columns + 1;
        // The weight that gives the strain, spread over the bottom edge: its end vertices carry half.
        let load = Self::EH * Self::WIDTH * STRAIN;
        let areas = vertex_areas(&mesh);
        let mut density = vec![0.2; areas.len()];
        for c in 0..row {
            let share = if c == 0 || c == columns { 0.5 } else { 1.0 };
            let vertex = (rows * row + c) as usize;
            density[vertex] = load * share / (columns as f32 * GRAVITY) / areas[vertex];
        }
        let weights = density.iter().zip(&areas).map(|(d, a)| d * a * GRAVITY).collect();

        let mut garment = sheet_garment();
        // A substep damps the speed its gravity adds as well, so a sheet at rest carries
        // `1 - damping * h` of its weight: 1 % less here.
        garment.xpbd_fallback.damping = 10.0;
        // Longer substeps resolve smaller changes of the speed in `f32`, so the strip comes to rest
        // instead of coasting. They need more sweeps to carry the load up the rows.
        garment.xpbd_fallback.substeps = 16;
        garment.xpbd_fallback.iterations = 64;
        let layer = &mut garment.layers[0];
        set_map(
            layer,
            "tri_ke",
            constant(Self::EH / (2.0 * (1.0 + Self::POISSON))),
        );
        set_map(
            layer,
            "tri_ka",
            constant(Self::EH * Self::POISSON / (1.0 - Self::POISSON * Self::POISSON)),
        );
        set_map(layer, "pin", at((0..row).map(|v| (v, 1.0)).collect()));
        set_map(layer, "density", MapData::Dense(density));
        Self {
            garment,
            mesh,
            weights,
        }
    }

    /// The strain in the middle, away from both ends, is the plane-stress one.
    fn check(&self, out: &[Vec3]) {
        let (columns, rows) = (Self::COLUMNS, Self::ROWS);
        let row = columns + 1;
        let (from, to) = (rows / 2 - 2, rows / 2 + 2);
        let height = |r: u32| (0..row).map(|c| out[(r * row + c) as usize].y).sum::<f32>() / row as f32;
        let rest = Self::LENGTH * (to - from) as f32 / rows as f32;
        let strain = (height(from) - height(to)) / rest - 1.0;
        // The middle also carries the weight of the fabric below it, and its own row hangs half on
        // each side.
        let weight = |r: u32| {
            (0..row)
                .map(|c| self.weights[(r * row + c) as usize])
                .sum::<f32>()
        };
        let below: f32 = (rows / 2 + 1..=rows).map(weight).sum();
        let expected = (below + 0.5 * weight(rows / 2)) / (Self::EH * Self::WIDTH);
        assert!((0.0099..0.0107).contains(&expected), "{expected}");
        let error = strain / expected - 1.0;
        println!("uniaxial: strain {strain}, plane stress {expected}, error {error}");
        assert!(error.abs() < 0.02, "strain {strain}, plane stress {expected}");

        let across = |r: u32| out[(r * row + columns) as usize].x - out[(r * row) as usize].x;
        let contraction = 1.0 - across(rows / 2) / Self::WIDTH;
        println!("uniaxial: contraction {contraction}");
        assert!(
            (contraction / (Self::POISSON * expected) - 1.0).abs() < 0.05,
            "contraction {contraction}, expected {}",
            Self::POISSON * expected
        );
    }
}

#[test]
fn a_uniaxial_stretch_patch_carries_the_plane_stress_force() {
    let patch = StretchPatch::new();
    let mut preview = preview(&patch.garment, std::slice::from_ref(&patch.mesh));
    run(&mut preview, 90);
    let mut motions = Vec::new();
    let mut out = positions(&preview);
    // A slow swing of the hanging strip outlasts its stretch.
    while motions.last().is_none_or(|&motion| motion >= 1e-5) {
        assert!(motions.len() < 40, "the strip still moves, in m: {motions:?}");
        let before = out;
        run(&mut preview, 10);
        out = positions(&preview);
        motions.push(
            out.iter()
                .zip(&before)
                .map(|(a, b)| a.distance(*b))
                .fold(0.0, f32::max),
        );
    }
    println!("uniaxial: motion over 10 steps {motions:?}");
    patch.check(&out);
}

#[test]
fn the_learned_energies_carry_the_plane_stress_force() {
    let patch = StretchPatch::new();
    patch.check(&learned_rest_state(&patch.garment, &patch.mesh));
}

/// Rows of equilateral triangles `side` wide, in the XZ plane with the rows along X. Every second
/// row is shifted by half a triangle and has a vertex at both ends, so the strip has straight sides.
fn equilateral_strip(side: f32, columns: u32, rows: u32) -> SimMeshInput {
    let mut mesh = SimMeshInput::default();
    let height = side * 3f32.sqrt() / 2.0;
    let mut starts = Vec::new();
    for r in 0..=rows {
        starts.push(mesh.positions.len() as u32);
        let z = height * r as f32;
        if r.is_multiple_of(2) {
            mesh.positions
                .extend((0..=columns).map(|c| Vec3::new(side * c as f32, 0.0, z)));
        } else {
            mesh.positions.push(Vec3::new(0.0, 0.0, z));
            mesh.positions
                .extend((0..columns).map(|c| Vec3::new(side * (c as f32 + 0.5), 0.0, z)));
            mesh.positions.push(Vec3::new(side * columns as f32, 0.0, z));
        }
    }
    for r in 0..rows as usize {
        let down = r.is_multiple_of(2);
        let (even, odd) = if down {
            (starts[r], starts[r + 1])
        } else {
            (starts[r + 1], starts[r])
        };
        let mut push = |[a, b, c]: [u32; 3]| mesh.triangles.push(if down { [a, b, c] } else { [a, c, b] });
        for c in 0..=columns {
            push([even + c, odd + c, odd + c + 1]);
            if c < columns {
                push([even + c, odd + c + 1, even + c + 1]);
            }
        }
    }
    mesh
}

/// A horizontal strip that sags under its own weight. The first two rows are pinned and hold the
/// angle, and `edge_ke` is the bending rigidity over the spacing of the rows.
struct Cantilever {
    garment: GarmentSource,
    mesh: SimMeshInput,
    /// Vertices of the free end, the last ones of the mesh.
    tip: usize,
    /// The `q L^4 / 8 D` of Euler-Bernoulli, in meters.
    expected: f32,
}

impl Cantilever {
    fn new(mesh: SimMeshInput, pinned: u32, tip: usize, rows: u32) -> Self {
        const DENSITY: f32 = 0.2;
        const SAG: f32 = 0.05;
        let spacing = mesh.positions[mesh.positions.len() - 1].z / rows as f32;
        // A hinge carries the curvature of half a cell on each side of it, so the clamp of the beam
        // is halfway between the two pinned rows.
        let length = spacing * (rows as f32 - 0.5);
        let expected = SAG * length;
        let rigidity = DENSITY * GRAVITY * length.powi(4) / (8.0 * expected);

        let mut garment = sheet_garment();
        garment.xpbd_fallback.damping = 20.0;
        garment.xpbd_fallback.substeps = 64;
        garment.xpbd_fallback.iterations = 4;
        let layer = &mut garment.layers[0];
        set_map(layer, "tri_ke", constant(400.0));
        set_map(layer, "tri_ka", constant(300.0));
        set_map(layer, "edge_ke", constant(rigidity / spacing));
        set_map(layer, "density", constant(DENSITY));
        set_map(layer, "pin", at((0..pinned).map(|v| (v, 1.0)).collect()));
        Self {
            garment,
            mesh,
            tip,
            expected,
        }
    }

    /// Equilateral triangles, whose hinge energy bends alike in every direction.
    fn equilateral() -> Self {
        let (columns, rows) = (4, 10);
        let mesh = equilateral_strip(0.024, columns, rows);
        Self::new(mesh, 2 * columns + 3, columns as usize + 1, rows)
    }

    /// Square cells cut by a diagonal.
    fn square_cells() -> Self {
        let (columns, rows) = (4, 11);
        let cell = 0.02;
        let mesh = grid(
            Vec3::ZERO,
            Vec3::X * (cell * columns as f32),
            Vec3::Z * (cell * rows as f32),
            columns,
            rows,
        );
        Self::new(mesh, 2 * (columns + 1), columns as usize + 1, rows)
    }

    /// Mean drop of the tip over the one of the beam.
    fn drop_ratio(&self, out: &[Vec3]) -> f32 {
        let tip = &out[out.len() - self.tip..];
        -tip.iter().map(|p| p.y).sum::<f32>() / self.tip as f32 / self.expected
    }

    /// [`Self::drop_ratio`] of the strip at rest in the XPBD solver.
    fn xpbd(&self) -> f32 {
        let mut preview = preview(&self.garment, std::slice::from_ref(&self.mesh));
        run(&mut preview, 90);
        let settled = self.drop_ratio(&positions(&preview));
        run(&mut preview, 10);
        let ratio = self.drop_ratio(&positions(&preview));
        println!("cantilever: tip drop over Euler-Bernoulli {ratio}");
        assert!((ratio - settled).abs() < 1e-3, "the strip still moves");
        ratio
    }

    /// [`Self::drop_ratio`] of the strip at rest in the energies of the learned solver.
    fn learned(&self) -> f32 {
        let ratio = self.drop_ratio(&learned_rest_state(&self.garment, &self.mesh));
        println!("cantilever, learned energies: tip drop over Euler-Bernoulli {ratio}");
        ratio
    }
}

#[test]
fn a_cantilever_strip_bends_as_euler_bernoulli() {
    let ratio = Cantilever::equilateral().xpbd();
    assert!((ratio - 1.0).abs() < 0.1, "tip drop {ratio} of the beam's");
}

#[test]
fn the_learned_energies_bend_a_strip_as_euler_bernoulli() {
    let ratio = Cantilever::equilateral().learned();
    assert!((ratio - 1.0).abs() < 0.1, "tip drop {ratio} of the beam's");
}

/// The limit `docs/formats/garment.md` gives for square cells cut by a diagonal: the diagonals fold
/// too, and the strip sags about a quarter more than its rigidity says.
#[test]
fn a_strip_of_square_cells_is_softer_than_its_rigidity() {
    let strip = Cantilever::square_cells();
    for ratio in [strip.xpbd(), strip.learned()] {
        assert!((1.15..1.4).contains(&ratio), "tip drop {ratio} of the beam's");
    }
}

/// One triangle whose corners weigh the same, softly attached, without gravity or air damping. It
/// moves as one body: `m x'' = -k (x - t) - beta k (x' - t')`.
///
/// Many substeps keep the damping of the implicit integration small. A test of where the triangle
/// ends takes [`COARSE_SUBSTEPS`]: one meter from the origin a substep of 1/3840 s cannot change the
/// speed by less than half a millimeter per second in `f32`, and a spring that changes it by less
/// than that does not pull. That starts millimeters away from the target.
fn attached_triangle(substeps: u32, stiffness: f32, damping: f32, slack: f32, gravity: f32) -> ClothPreview {
    let mut garment = sheet_garment();
    garment.learned_params.attach_stiffness = stiffness;
    garment.xpbd_fallback.damping = 0.0;
    garment.xpbd_fallback.substeps = substeps;
    garment.xpbd_fallback.gravity_scale = gravity;
    let layer = &mut garment.layers[0];
    set_map(layer, "attach", constant(1.0));
    set_map(layer, "density", constant(0.6));
    layer.attach_damping = damping;
    layer.attach_slack = slack;
    let mesh = SimMeshInput {
        positions: vec![Vec3::ZERO, Vec3::X, Vec3::NEG_Z],
        triangles: vec![[0, 1, 2]],
        ..SimMeshInput::default()
    };
    preview(&garment, &[mesh])
}

/// Mass of a corner of [`attached_triangle`]: 0.6 kg/m^2 on half a square meter, by three.
const CORNER_MASS: f32 = 0.1;
const FINE_SUBSTEPS: u32 = 64;
const COARSE_SUBSTEPS: u32 = 4;

#[test]
fn attach_damping_decays_a_swing_at_the_rate_of_its_seconds() {
    const OMEGA: f32 = 10.0;
    let stiffness = CORNER_MASS * OMEGA * OMEGA;
    let decrement = |seconds: f32| {
        let mut preview = attached_triangle(FINE_SUBSTEPS, stiffness, seconds, 0.0, 0.0);
        run(&mut preview, 20);
        preview.set_pose(&moved_to(Vec3::Y * 0.1)).expect("pose");
        run(&mut preview, 1);
        let heights: Vec<f32> = (0..240)
            .map(|_| {
                run(&mut preview, 1);
                positions(&preview)[0].y - 0.1
            })
            .collect();
        let peaks: Vec<f32> = heights
            .windows(3)
            .filter(|w| w[1] > 0.0 && w[1] >= w[0] && w[1] > w[2])
            .map(|w| w[1])
            .collect();
        assert!(peaks.len() >= 3, "{peaks:?}");
        (peaks[0] / peaks[2]).ln() / 2.0
    };
    let ratio = 0.1;
    let damped = decrement(2.0 * ratio / OMEGA);
    let free = decrement(0.0);
    let expected = TAU * ratio / (1.0 - ratio * ratio).sqrt();
    println!("attach damping: decrement {damped}, undamped {free}, expected {expected}");
    // Implicit integration damps a little on its own.
    assert!((0.0..0.05).contains(&free), "undamped decrement {free}");
    assert!(
        ((damped - free) / expected - 1.0).abs() < 0.05,
        "decrement {damped}, undamped {free}, expected {expected}"
    );
}

/// The learned solver gets the seconds and the meters of the layer for every one of its vertices.
#[test]
fn the_learned_attachments_are_the_ones_of_the_layer() {
    let attachments = attached_triangle(FINE_SUBSTEPS, 10.0, 0.02, 0.05, 0.0)
        .garment()
        .learned_attachments();
    assert_eq!(attachments.len(), 3);
    for attachment in attachments {
        assert_eq!([attachment.damping, attachment.slack], [0.02, 0.05]);
    }
    let plain = attached_triangle(FINE_SUBSTEPS, 10.0, 0.0, 0.0, 0.0);
    assert!(plain.garment().learned_attachments().is_empty());
}

#[test]
fn attach_damping_does_not_hold_back_a_vertex_that_moves_with_its_target() {
    let mut preview = attached_triangle(COARSE_SUBSTEPS, 10.0, 0.05, 0.0, 0.0);
    let speed = 0.5;
    let mut target = 0.0;
    for _ in 0..300 {
        target += speed * DT;
        preview.set_pose(&moved_to(Vec3::X * target)).expect("pose");
        run(&mut preview, 1);
    }
    let lag = target - positions(&preview)[0].x;
    // A drag on the absolute velocity would hold it back by `damping * speed`, 0.025 m.
    assert!(lag.abs() < 2.5e-4, "lag {lag} m");
}

#[test]
fn an_attachment_pulls_only_past_its_slack() {
    let (stiffness, slack) = (50.0, 0.05);
    let mut resting = attached_triangle(COARSE_SUBSTEPS, stiffness, 0.0, slack, 0.0);
    resting.set_pose(&moved_to(Vec3::X * 0.04)).expect("pose");
    run(&mut resting, 60);
    assert_eq!(
        positions(&resting)[0],
        Vec3::ZERO,
        "inside the slack nothing pulls"
    );

    // The damper has no slack: it takes the triangle along by as much as its target moved.
    let mut carried = attached_triangle(COARSE_SUBSTEPS, stiffness, 0.1, slack, 0.0);
    carried.set_pose(&moved_to(Vec3::X * 0.04)).expect("pose");
    run(&mut carried, 60);
    let moved = positions(&carried)[0];
    assert!(moved.distance(Vec3::X * 0.04) < 1e-4, "moved by {moved}");

    let mut hanging = attached_triangle(COARSE_SUBSTEPS, stiffness, 0.1, slack, 1.0);
    run(&mut hanging, 600);
    let drop = -positions(&hanging)[0].y;
    let expected = slack + CORNER_MASS * GRAVITY / stiffness;
    assert!(
        (drop / expected - 1.0).abs() < 0.01,
        "drop {drop}, expected {expected}"
    );
}

#[test]
fn a_garment_without_the_attachment_fields_solves_as_with_them_at_zero() {
    let mesh = grid(Vec3::ZERO, Vec3::X * 0.4, Vec3::NEG_Y * 0.4, 6, 6);
    let mut source = sheet_garment();
    set_map(&mut source.layers[0], "pin", at(vec![(0, 1.0), (6, 1.0)]));
    set_map(&mut source.layers[0], "attach", constant(0.2));
    let written = source.to_ron_string().expect("writes");
    let mut old = String::new();
    for line in written.lines() {
        if !["attach_slack:", "attach_damping:", "joint_pins:"]
            .iter()
            .any(|field| line.trim_start().starts_with(field))
        {
            old.push_str(line);
            old.push('\n');
        }
    }
    assert!(written.contains("joint_pins") && !old.contains("joint_pins"));
    let digests: Vec<u64> = [&written, &old]
        .map(|text| {
            let garment = GarmentSource::from_ron_str(text).expect("loads");
            let mut preview = preview(&garment, std::slice::from_ref(&mesh));
            run(&mut preview, 60);
            preview.state_digest()
        })
        .to_vec();
    assert_eq!(digests[0], digests[1]);
}

// --- Cook and bind.

fn skeleton(names: &[&str]) -> GarmentSkeleton {
    GarmentSkeleton::new(
        names
            .iter()
            .map(|name| ((*name).to_owned(), Affine3A::IDENTITY))
            .collect(),
    )
    .expect("a skeleton")
}

fn small_sheet() -> SimMeshInput {
    grid(Vec3::ZERO, Vec3::X * 0.2, Vec3::NEG_Y * 0.2, 2, 2)
}

fn cook(garment: &GarmentSource, skeleton: Option<&GarmentSkeleton>) -> Result<CookedGarment, GarmentError> {
    CookedGarment::cook(garment, &[small_sheet()], skeleton)
}

fn joint_pinned() -> GarmentSource {
    let mut garment = sheet_garment();
    set_map(&mut garment.layers[0], "pin", at(vec![(0, 1.0)]));
    garment.layers[0].joint_pins = vec![JointPinDef {
        vertex: 0,
        joint: "spine".into(),
    }];
    garment
}

#[test]
fn a_garment_that_needs_joints_does_not_bind_without_a_skeleton() {
    let code = |garment: &GarmentSource| cook(garment, None).unwrap().bind(None).map_err(|e| e.code());
    assert!(code(&sheet_garment()).is_ok(), "follows the entity transform");
    assert_eq!(code(&joint_pinned()).unwrap_err(), "garment_bind_no_skeleton");

    let mut garment = sheet_garment();
    garment.collision.stand_ins = vec![sphere("spine", 0.1)];
    assert_eq!(code(&garment).unwrap_err(), "garment_bind_no_skeleton");

    let mut garment = sheet_garment();
    garment.skeleton = Some("body.skeleton".into());
    assert_eq!(code(&garment).unwrap_err(), "garment_bind_no_skeleton");
}

#[test]
fn a_joint_is_checked_at_cook_when_the_garment_names_its_skeleton_and_at_bind_otherwise() {
    let (right, wrong) = (skeleton(&["hips", "spine"]), skeleton(&["hips"]));
    let mut garment = joint_pinned();
    let cooked = cook(&garment, Some(&wrong)).expect("the garment names no skeleton");
    let error = cooked.clone().bind(Some(wrong.clone())).unwrap_err();
    assert_eq!(error.code(), "garment_asset_invalid");
    assert!(error.to_string().contains("spine"), "{error}");
    cooked.bind(Some(right.clone())).expect("binds");

    garment.skeleton = Some("body.skeleton".into());
    assert_eq!(
        cook(&garment, Some(&wrong)).unwrap_err().code(),
        "garment_asset_invalid"
    );
    cook(&garment, Some(&right)).expect("cooks");
}

#[test]
fn a_joint_pin_follows_its_joint_and_not_the_skin() {
    let mut mesh = small_sheet();
    mesh.joints = vec![[0; 4]; mesh.positions.len()];
    mesh.weights = vec![[1.0, 0.0, 0.0, 0.0]; mesh.positions.len()];
    let mut garment = joint_pinned();
    set_map(&mut garment.layers[0], "pin", at(vec![(0, 1.0), (2, 1.0)]));
    let bind_spine =
        Affine3A::from_rotation_translation(Quat::from_rotation_z(0.4), Vec3::new(0.0, 1.0, 0.0));
    let skeleton = GarmentSkeleton::new(vec![
        ("hips".into(), Affine3A::IDENTITY),
        ("spine".into(), bind_spine.inverse()),
    ])
    .expect("a skeleton");
    let bound = CookedGarment::cook(&garment, std::slice::from_ref(&mesh), None)
        .expect("cooks")
        .bind(Some(skeleton))
        .expect("binds");
    let hips = Affine3A::from_translation(Vec3::new(0.3, 0.0, 0.0));
    let spine = Affine3A::from_rotation_translation(Quat::from_rotation_x(0.7), Vec3::new(0.0, 1.5, 0.2));
    let mut targets = Vec::new();
    bound
        .pose_targets(
            &BodyPose {
                root: Isometry::IDENTITY,
                joints: vec![hips, spine],
            },
            &mut targets,
        )
        .expect("targets");
    let expected = (spine * bind_spine.inverse()).transform_point3(mesh.positions[0]);
    assert!(
        targets[0].position.distance(expected) < 1e-6,
        "{}",
        targets[0].position
    );
    let skinned = hips.transform_point3(mesh.positions[2]);
    assert!(
        targets[2].position.distance(skinned) < 1e-6,
        "{}",
        targets[2].position
    );
}

#[test]
fn a_weld_makes_one_particle_and_a_stitch_past_the_mesh_is_refused() {
    // Two separate triangles with an edge each in the same place.
    let mesh = SimMeshInput {
        positions: vec![
            Vec3::ZERO,
            Vec3::X,
            Vec3::Y,
            Vec3::X,
            Vec3::new(1.0, 1.0, 0.0),
            Vec3::Y,
        ],
        triangles: vec![[0, 1, 2], [3, 4, 5]],
        ..SimMeshInput::default()
    };
    let weld = |a: u32, b: u32| StitchDef {
        a_layer: 0,
        a_vertex: a,
        b_layer: 0,
        b_vertex: b,
        rest_length: 0.0,
        stiffness: None,
        weld: true,
    };
    let mut garment = sheet_garment();
    garment.stitches = vec![weld(1, 3), weld(5, 2)];
    let preview = preview(&garment, std::slice::from_ref(&mesh));
    assert_eq!(preview.particle_count(), 4);
    assert_eq!(preview.layer_particles("sheet"), Some(&[0, 1, 2, 1, 3, 2][..]));
    assert_eq!(preview.layer_particles("coat"), None);
    assert_eq!(preview.triangles(), &[[0, 1, 2], [1, 3, 2]]);

    for (what, stitch) in [
        ("past the mesh", weld(0, 6)),
        ("a collapsed triangle", weld(0, 1)),
    ] {
        garment.stitches = vec![stitch];
        let error = CookedGarment::cook(&garment, std::slice::from_ref(&mesh), None).unwrap_err();
        assert_eq!(error.code(), "garment_bad_stitch", "{what}: {error}");
    }
}

#[test]
fn a_body_that_does_not_fit_the_garment_is_refused() {
    let garment = cook(&sheet_garment(), None).unwrap();
    let body = |names: &[&str], joint: &str| PreviewBody {
        skeleton: Some(skeleton(&["hips"])),
        proxies: names
            .iter()
            .map(|n| ((*n).to_owned(), sphere(joint, 0.1).into()))
            .collect(),
        body_mesh: None,
    };
    for (what, body) in [
        ("a proxy listed twice", body(&["hip", "hip"], "hips")),
        ("a proxy on an unknown joint", body(&["hip"], "tail")),
    ] {
        let error = ClothPreview::new(garment.clone(), body).expect_err(what);
        assert_eq!(error.code(), "garment_asset_invalid", "{what}");
    }
    let mut source = sheet_garment();
    source.collision.proxies = vec!["head".into()];
    let error =
        ClothPreview::new(cook(&source, None).unwrap(), body(&["hip"], "hips")).expect_err("no such proxy");
    assert!(error.to_string().contains("head"), "{error}");
}

// --- The body and the air around a preview.

/// A level sheet 0.4 m wide with its middle at `height` above the origin.
fn level_sheet(height: f32) -> SimMeshInput {
    grid(Vec3::new(-0.2, height, -0.2), Vec3::X * 0.4, Vec3::Z * 0.4, 8, 8)
}

fn hips_at(translation: Vec3) -> BodyPose {
    BodyPose {
        root: Isometry::IDENTITY,
        joints: vec![Affine3A::from_translation(translation)],
    }
}

#[test]
fn a_garment_meets_the_proxies_it_names() {
    let mut source = sheet_garment();
    source.collision.proxies = vec!["hip".into()];
    let mut preview = ClothPreview::new(
        CookedGarment::cook(&source, &[level_sheet(0.15)], None).expect("cooks"),
        PreviewBody {
            skeleton: Some(skeleton(&["hips"])),
            proxies: vec![
                ("hip".to_owned(), sphere("hips", 0.1).into()),
                // Not named by the garment: it would hold the sheet far above the other one.
                ("tail".to_owned(), sphere("hips", 0.14).into()),
            ],
            body_mesh: None,
        },
    )
    .expect("previews");
    run(&mut preview, 60);
    let middle = 4 * 9 + 4;
    let rested = positions(&preview);
    for (i, p) in rested.iter().enumerate() {
        assert!(p.length() > 0.1, "vertex {i} is inside the proxy at {p}");
    }
    assert!(
        (0.1..0.13).contains(&rested[middle].y),
        "the middle rests at {}",
        rested[middle].y
    );

    // The proxy moves with its joint and lifts the sheet.
    for step in 1_u8..=30 {
        preview
            .set_pose(&hips_at(Vec3::Y * (0.01 * f32::from(step))))
            .expect("a pose");
        run(&mut preview, 1);
    }
    let lifted = positions(&preview)[middle].y;
    assert!(
        lifted > 0.38,
        "the middle is at {lifted} on a body lifted by 0.3 m"
    );
}

#[test]
fn a_garment_rests_on_its_body_mesh() {
    let mut source = sheet_garment();
    source.collision.body_mesh = Some(BodyMeshCollider {
        mesh: MeshRef {
            source: "body.glb".into(),
            node: "Body".into(),
        },
        contact_radius: 0.01,
        friction: 0.5,
    });
    let mut floor = grid(Vec3::new(-0.5, 0.0, -0.5), Vec3::X * 1.0, Vec3::Z * 1.0, 2, 2);
    floor.joints = vec![[0; 4]; floor.positions.len()];
    floor.weights = vec![[1.0, 0.0, 0.0, 0.0]; floor.positions.len()];
    let cooked = CookedGarment::cook(&source, &[level_sheet(0.1)], None).expect("cooks");
    let on = |body_mesh: Option<SimMeshInput>| {
        ClothPreview::new(
            cooked.clone(),
            PreviewBody {
                skeleton: Some(skeleton(&["hips"])),
                proxies: Vec::new(),
                body_mesh,
            },
        )
        .expect("previews")
    };
    let mut preview = on(Some(floor));
    run(&mut preview, 90);
    // The mesh is held off by its contact radius and by the thickness of the cloth.
    let gap = 0.01 + ClothConfig::default().thickness;
    let rests_at = |preview: &ClothPreview, height: f32| {
        for (i, p) in positions(preview).iter().enumerate() {
            assert!(
                (p.y - height - gap).abs() < 5e-3,
                "vertex {i} is at {} over a body at {height}",
                p.y
            );
        }
    };
    rests_at(&preview, 0.0);

    // The mesh follows its joint.
    preview.set_pose(&hips_at(Vec3::Y * -0.2)).expect("a pose");
    run(&mut preview, 90);
    rests_at(&preview, -0.2);

    // A body that brings no mesh has nothing to rest on.
    let mut without = on(None);
    run(&mut without, 90);
    assert!(positions(&without).iter().all(|p| p.y < -1.0));
}

#[test]
fn the_wind_a_garment_feels_is_scaled_by_its_parameter() {
    let blown = |wind_scale: f32, wind: Vec3| {
        let mut source = sheet_garment();
        source.learned_params.wind_scale = wind_scale;
        set_map(&mut source.layers[0], "pin", at(vec![(0, 1.0), (2, 1.0)]));
        let mut preview = preview(&source, &[small_sheet()]);
        preview.set_wind(wind).expect("a finite wind");
        run(&mut preview, 30);
        positions(&preview).into_iter().map(bits).collect::<Vec<_>>()
    };
    let wind = Vec3::new(0.0, 0.0, 3.0);
    let calm = blown(1.0, Vec3::ZERO);
    assert_eq!(blown(0.0, wind), calm, "a scale of zero is calm air");
    assert_ne!(blown(1.0, wind), calm, "the wind moves the sheet");
    assert_eq!(blown(2.0, wind), blown(1.0, wind * 2.0));
}

// --- The preview against the in-game path.

fn sphere(joint: &str, radius: f32) -> StandInProxy {
    StandInProxy {
        joint: joint.to_owned(),
        offset: (0.0, 0.0, 0.0),
        shape: StandInShape::Sphere { radius },
        friction: 0.3,
    }
}

/// A two-layer garment that uses pins, joint pins, soft attachments with slack and damping, reach,
/// stitches, layers, colliders and tearing at once.
struct Outfit {
    cooked: CookedGarment,
    body: PreviewBody,
}

const HAND_REST: Vec3 = Vec3::new(0.6, 0.5, 0.0);
const SKIRT_COLUMNS: u32 = 8;
const SKIRT_ROWS: u32 = 8;

fn outfit() -> Outfit {
    let mut skirt = grid(
        Vec3::new(0.0, 1.1, 0.15),
        Vec3::X * 0.6,
        Vec3::NEG_Y * 0.6,
        SKIRT_COLUMNS,
        SKIRT_ROWS,
    );
    skirt.joints = vec![[0, 1, 0, 0]; skirt.positions.len()];
    skirt.weights = skirt
        .positions
        .iter()
        .map(|p| {
            let hand = 0.5 * p.x / 0.6;
            [1.0 - hand, hand, 0.0, 0.0]
        })
        .collect();
    let mut belt = grid(
        Vec3::new(0.0, 1.05, 0.17),
        Vec3::X * 0.6,
        Vec3::NEG_Y * 0.15,
        8,
        2,
    );
    belt.joints = vec![[0; 4]; belt.positions.len()];
    belt.weights = vec![[1.0, 0.0, 0.0, 0.0]; belt.positions.len()];

    let mut garment = sheet_garment();
    let last = (SKIRT_ROWS + 1) * (SKIRT_COLUMNS + 1) - 1;
    let layer = &mut garment.layers[0];
    let mut outer = layer.clone();
    set_map(layer, "tri_ke", constant(200.0));
    set_map(layer, "tri_ka", constant(100.0));
    let mut pins: Vec<(u32, f32)> = (0..=SKIRT_COLUMNS).map(|v| (v, 1.0)).collect();
    pins.push((last, 1.0));
    set_map(layer, "pin", at(pins));
    set_map(layer, "attach", at(vec![(40, 1.0), (41, 0.5), (42, 0.25)]));
    set_map(
        layer,
        "reach",
        MapData::Sparse {
            default: 10.0,
            entries: vec![(30, 0.05)],
        },
    );
    layer.attach_slack = 0.01;
    layer.attach_damping = 0.02;
    layer.joint_pins = vec![JointPinDef {
        vertex: last,
        joint: "hand".into(),
    }];
    outer.name = "belt".into();
    outer.layer_index = 1;
    garment.layers.push(outer);
    garment.stitches = [0, 4, 8]
        .map(|v| StitchDef {
            a_layer: 0,
            a_vertex: SKIRT_COLUMNS + 1 + v,
            b_layer: 1,
            b_vertex: v,
            rest_length: 0.02,
            stiffness: Some(500.0),
            weld: false,
        })
        .to_vec();
    garment.collision.stand_ins = vec![StandInProxy {
        joint: "hips".into(),
        offset: (0.3, 0.6, 0.0),
        shape: StandInShape::Capsule {
            half_height: 0.3,
            radius: 0.1,
            axis: StandInAxis::Y,
        },
        friction: 0.4,
    }];
    garment.collision.proxies = vec!["wrist".into()];
    garment.xpbd_fallback.tear = Some(TearSettings {
        strain: 1.25,
        max_per_step: 4,
    });

    let bind = Affine3A::from_translation(HAND_REST);
    let skeleton = GarmentSkeleton::new(vec![
        ("hips".into(), Affine3A::IDENTITY),
        ("hand".into(), bind.inverse()),
    ])
    .expect("a skeleton");
    Outfit {
        cooked: CookedGarment::cook(&garment, &[skirt, belt], Some(&skeleton)).expect("cooks"),
        body: PreviewBody {
            skeleton: Some(skeleton),
            proxies: vec![
                ("ankle".into(), sphere("hips", 0.5).into()),
                ("wrist".into(), sphere("hand", 0.05).into()),
            ],
            body_mesh: None,
        },
    }
}

/// The body at a fixed step: the hips sway and turn, and the hand pulls away until the fabric tears.
fn motion(step: u32) -> BodyPose {
    let t = step as f32 * DT;
    let root = Isometry::new(
        Quat::from_rotation_y(0.2 * (1.5 * t).sin()),
        Vec3::new(0.05 * (3.0 * t).sin(), 0.0, 0.03 * (2.0 * t).sin()),
    );
    let hips = Affine3A::from_rotation_translation(root.rotation, root.translation);
    let pull = (t - 0.5).clamp(0.0, 0.8);
    let hand = hips * Affine3A::from_translation(HAND_REST + Vec3::new(pull, -0.2 * pull, 0.0));
    BodyPose {
        root,
        joints: vec![hips, hand],
    }
}

/// The same garment in a [`ClothSet`], fed as game code feeds it and stepped by [`ClothPlugin`].
struct InGame {
    app: App,
    garment: BoundGarment,
    /// Targets, colliders and root at the end of the last step.
    from: (Vec<PoseTarget>, Vec<ClothCollider>, Isometry),
}

impl InGame {
    fn new(outfit: Outfit) -> Self {
        let garment = outfit.cooked.bind(outfit.body.skeleton).expect("binds");
        let pose = bind_pose(&garment);
        let mut solver = garment.build_solver(DT, &pose).expect("builds");
        solver.set_root_motion(pose.root, pose.root).expect("root");
        let from = Self::pose(&garment, &pose);
        for collider in &from.1[1..] {
            solver.add_collider(*collider).expect("collider");
        }
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )))
        .add_plugins(ClothPlugin);
        app.world_mut()
            .resource_mut::<ClothSet>()
            .insert("outfit", solver);
        Self { app, garment, from }
    }

    fn pose(garment: &BoundGarment, body: &BodyPose) -> (Vec<PoseTarget>, Vec<ClothCollider>, Isometry) {
        let (mut targets, mut colliders) = (Vec::new(), Vec::new());
        garment.pose_targets(body, &mut targets).expect("targets");
        garment
            .stand_in_colliders(body, &mut colliders)
            .expect("colliders");
        colliders.push(ClothCollider {
            shape: regia_physics::cloth::ClothShape::Sphere {
                center: body.joints[1].transform_point3(Vec3::ZERO),
                radius: 0.05,
            },
            friction: 0.3,
        });
        (targets, colliders, body.root)
    }

    fn step(&mut self, body: &BodyPose) {
        let to = Self::pose(&self.garment, body);
        let mut set = self.app.world_mut().resource_mut::<ClothSet>();
        let solver = set.get_mut("outfit").expect("outfit");
        solver.set_pose_targets(&self.from.0, &to.0).expect("targets");
        solver.set_root_motion(self.from.2, to.2).expect("root");
        for (i, (from, to)) in self.from.1.iter().zip(&to.1).enumerate() {
            solver.set_collider(i, *to).expect("collider");
            solver.set_collider_previous(i, from.shape).expect("previous");
        }
        self.app.update();
        self.from = to;
    }

    fn output(&self) -> Vec<PoseTarget> {
        let mut out = Vec::new();
        self.solver().output(&mut out);
        out
    }

    fn solver(&self) -> &regia_physics::cloth::ClothSolver {
        self.app
            .world()
            .resource::<ClothSet>()
            .get("outfit")
            .expect("outfit")
    }
}

fn bind_pose(garment: &BoundGarment) -> BodyPose {
    BodyPose {
        root: Isometry::IDENTITY,
        joints: garment
            .skeleton()
            .map(GarmentSkeleton::bind_pose)
            .unwrap_or_default(),
    }
}

fn bits(v: Vec3) -> [u32; 3] {
    v.to_array().map(f32::to_bits)
}

/// The position readback over 120 frames, the edges that tear and the frame they tear in, the
/// triangles that go with them and the whole solver state are the in-game path's.
#[test]
fn the_preview_matches_the_in_game_path_bit_for_bit() {
    let Outfit { cooked, body } = outfit();
    let mut preview = ClothPreview::new(cooked, body).expect("previews");
    let mut game = InGame::new(outfit());
    assert_eq!(
        FixedTime::default().step().as_secs_f32().to_bits(),
        DT.to_bits(),
        "the two paths step by the same time"
    );
    // The first update of an app has no delta, so it runs no fixed step.
    game.app.update();
    let warm_up = game.solver().stats().steps;
    let mut read = vec![Vec3::ZERO; preview.particle_count()];
    let mut normals = read.clone();
    let mut torn: Vec<ClothTorn> = Vec::new();
    let mut torn_in_game: Vec<ClothTorn> = Vec::new();
    // Both start from the bind pose, whichever way the first update went.
    for _ in 0..warm_up {
        assert_eq!(preview.step(DT).expect("steps"), 1);
    }
    for frame in 1..=120 {
        let body = motion(frame);
        preview.set_pose(&body).expect("pose");
        assert_eq!(preview.step(DT).expect("steps"), 1);
        game.step(&body);

        preview.positions(&mut read).expect("positions");
        preview.normals(&mut normals).expect("normals");
        let expected = game.output();
        assert_eq!(expected.len(), read.len());
        for (i, expected) in expected.iter().enumerate() {
            assert_eq!(
                bits(read[i]),
                bits(expected.position),
                "position of particle {i} in frame {frame}"
            );
            assert_eq!(
                bits(normals[i]),
                bits(expected.normal),
                "normal of particle {i} in frame {frame}"
            );
        }
        assert_eq!(
            preview.state_digest(),
            game.solver().state_digest(),
            "frame {frame}"
        );

        preview.drain_torn(&mut torn);
        game.app
            .world_mut()
            .resource_mut::<ClothSet>()
            .get_mut("outfit")
            .expect("outfit")
            .drain_torn(&mut torn_in_game);
        assert_eq!(torn, torn_in_game, "frame {frame}");
    }
    assert!(!torn.is_empty(), "the hand tears the skirt");
    let hidden: Vec<usize> = (0..preview.triangles().len())
        .filter(|&t| !preview.triangle_visible(t))
        .collect();
    assert!(!hidden.is_empty());
    for t in 0..preview.triangles().len() {
        assert_eq!(preview.triangle_visible(t), game.solver().triangle_visible(t));
    }
}

#[test]
fn the_same_poses_and_steps_give_the_same_bits() {
    let run = || {
        let Outfit { cooked, body } = outfit();
        let mut preview = ClothPreview::new(cooked, body).expect("previews");
        for frame in 1..=60 {
            preview.set_pose(&motion(frame)).expect("pose");
            preview.step(DT).expect("steps");
        }
        (preview.state_digest(), positions(&preview))
    };
    let (first, second) = (run(), run());
    assert_eq!(first.0, second.0);
    assert!(first.1.iter().zip(&second.1).all(|(a, b)| bits(*a) == bits(*b)));
}

#[test]
fn a_pinned_vertex_does_not_move() {
    let mesh = grid(Vec3::new(0.1, 1.3, 0.7), Vec3::X * 0.5, Vec3::NEG_Y * 0.5, 8, 8);
    let pinned = [0u32, 5, 8, 40];
    let mut garment = sheet_garment();
    set_map(
        &mut garment.layers[0],
        "pin",
        at(pinned.iter().map(|&v| (v, 1.0)).collect()),
    );
    let mut preview = preview(&garment, std::slice::from_ref(&mesh));
    preview.set_wind(Vec3::new(4.0, 0.5, 7.0)).expect("wind");
    for step in 0..120 {
        run(&mut preview, 1);
        let out = positions(&preview);
        for v in pinned {
            let rest = mesh.positions[v as usize];
            assert_eq!(bits(out[v as usize]), bits(rest), "vertex {v} in step {step}");
        }
    }
    let free = positions(&preview)[80].distance(mesh.positions[80]);
    assert!(free > 0.01, "the rest of the sheet moves ({free} m)");
}

/// Stiff attachments pull the ends of an edge to a set strain: the edge holds under the tear
/// threshold and is cut above it. (A link with a pinned end never tears.)
#[test]
fn an_edge_tears_past_its_threshold() {
    let torn = |strain: f32| {
        let mesh = SimMeshInput {
            positions: vec![Vec3::ZERO, Vec3::X, Vec3::new(0.5, 0.0, 1.0)],
            triangles: vec![[0, 2, 1]],
            joints: vec![[0; 4], [1, 0, 0, 0], [0; 4]],
            weights: vec![[1.0, 0.0, 0.0, 0.0]; 3],
            ..SimMeshInput::default()
        };
        let mut garment = sheet_garment();
        garment.learned_params.attach_stiffness = 1.0e6;
        garment.xpbd_fallback.gravity_scale = 0.0;
        garment.xpbd_fallback.tear = Some(TearSettings {
            strain: 1.2,
            max_per_step: 8,
        });
        set_map(&mut garment.layers[0], "attach", constant(1.0));
        let cooked = CookedGarment::cook(&garment, &[mesh], None).expect("cooks");
        let body = PreviewBody {
            skeleton: Some(skeleton(&["hips", "hand"])),
            proxies: Vec::new(),
            body_mesh: None,
        };
        let mut preview = ClothPreview::new(cooked, body).expect("previews");
        preview
            .set_pose(&BodyPose {
                root: Isometry::IDENTITY,
                joints: vec![
                    Affine3A::IDENTITY,
                    Affine3A::from_translation(Vec3::X * (strain - 1.0)),
                ],
            })
            .expect("pose");
        run(&mut preview, 30);
        let mut torn = Vec::new();
        preview.drain_torn(&mut torn);
        (torn.len(), preview.triangle_visible(0))
    };
    // The other edge at the moved corner stretches by less than half as much.
    assert_eq!(torn(1.19), (0, true));
    assert_eq!(torn(1.21), (1, false));
}

#[test]
fn step_and_readback_check_their_arguments() {
    let mut preview = preview(&sheet_garment(), &[small_sheet()]);
    let before = preview.state_digest();
    assert_eq!(preview.step(DT * 0.5).expect("steps"), 0, "time is kept");
    assert_eq!(preview.step(DT * 0.75).expect("steps"), 1);
    assert_ne!(preview.state_digest(), before);
    assert!(matches!(
        preview.step(f32::NAN),
        Err(ClothError::NonFinite { .. })
    ));
    assert!(preview.step(-1.0).is_err());
    let mut short = vec![Vec3::ZERO; preview.particle_count() - 1];
    assert!(matches!(
        preview.positions(&mut short),
        Err(ClothError::PoseSizeMismatch { .. })
    ));
    assert!(preview.normals(&mut short).is_err());
    let nan = moved_to(Vec3::splat(f32::NAN));
    assert!(preview.set_pose(&nan).is_err());

    preview.reset(&moved_to(Vec3::X)).expect("resets");
    let mesh = small_sheet();
    for (out, rest) in positions(&preview).iter().zip(&mesh.positions) {
        assert!(out.distance(*rest + Vec3::X) < 1e-6, "{out}");
    }
}

/// The whole interface spelled out in plain types: this stops compiling when an ECS type, a world or
/// a renderer enters it.
#[test]
fn the_interface_takes_no_ecs_types() {
    let _: fn(CookedGarment, PreviewBody) -> Result<ClothPreview, GarmentError> = ClothPreview::new;
    let _: fn(CookedGarment, PreviewBody, f32) -> Result<ClothPreview, GarmentError> =
        ClothPreview::with_time_step;
    let _: fn(&mut ClothPreview, &BodyPose) -> Result<(), ClothError> = ClothPreview::set_pose;
    let _: fn(&mut ClothPreview, &BodyPose) -> Result<(), ClothError> = ClothPreview::reset;
    let _: fn(&mut ClothPreview, f32) -> Result<u32, ClothError> = ClothPreview::step;
    let _: fn(&ClothPreview, &mut [Vec3]) -> Result<(), ClothError> = ClothPreview::positions;
    let _: fn(&ClothPreview, &mut [Vec3]) -> Result<(), ClothError> = ClothPreview::normals;
    let _: fn(&ClothPreview) -> &[[usize; 3]] = ClothPreview::triangles;
    let _: fn(&mut ClothPreview, &mut Vec<ClothTorn>) = ClothPreview::drain_torn;
    let _: fn(&mut ClothPreview, Vec3) -> Result<(), ClothError> = ClothPreview::set_wind;
    // The body is plain data that a caller outside the engine can fill in.
    let PreviewBody {
        skeleton,
        proxies,
        body_mesh,
    } = PreviewBody::default();
    let _: (Option<GarmentSkeleton>, Vec<(String, BodyProxy)>) = (skeleton, proxies);
    let _: Option<SimMeshInput> = body_mesh;
    let _: BTreeMap<String, MapData> = sheet_garment().layers[0].maps.clone();
}
