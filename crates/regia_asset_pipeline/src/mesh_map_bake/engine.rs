// SPDX-License-Identifier: MPL-2.0
//! The bake loop: rasterize, trace, encode and pad in bands of rows.
//!
//! Only the band, and the rows its padding can reach into, are in memory. The finished rows go to
//! a [`MapSink`] in order, so the memory of a bake to files grows with the width of the map and
//! not with its area. The band height does not change a single output byte.

use std::sync::Mutex;
use std::sync::atomic::Ordering;

use super::bvh::{ANY_GROUP, Scene};
use super::output::MapSink;
use super::skew::{RayDirection, SkewField, averaged_normals};
use super::{
    AO_BIAS, Aabb, BakeControl, BakeError, BakeMesh, BakeSettings, CageMode, ERR_BAD_PARAMS, ERR_CANCELLED,
    ERR_TOO_LARGE, HeightInfo, HighTri, Hit, MAX_PADDING, MAX_RESOLUTION, MAX_TRIS, MISS_CAP, MapFormat,
    MapKind, PartReport, StepFn, THICKNESS_BIAS, add, basis, cross, dilate, dot, encode_unit, finite3, gpu,
    length, lerp3, lerp4, norm_axis, normalize, normalize_or, parts, prepare, quant8, quant16, scale, shade,
    sub, tangent_normal, transform_point,
};

/// Rows that are emitted together.
const BAND_ROWS: u32 = 64;
/// Covered texels traced together.
const BATCH: usize = 1 << 16;
/// Texels one CPU thread takes at a time.
const CHUNK: usize = 64;
/// Bakes up to this resolution stay on the calling thread.
const SERIAL_RESOLUTION: u32 = 64;
/// Owner of a texel that no low triangle covers.
const UNCOVERED: u32 = u32::MAX;
/// Directions around the normal that [`MapKind::Curvature`] samples.
pub(crate) const RING: usize = 8;

/// Device and queue of a GPU bake.
pub(crate) type GpuDevice<'a> = (&'a wgpu::Device, &'a wgpu::Queue);

struct LowTri {
    pos: [[f32; 3]; 3],
    nrm: [[f32; 3]; 3],
    uv: [[f32; 2]; 3],
    tan: [[f32; 4]; 3],
    /// Averaged normals, or the cage positions of a user cage. Equal to `nrm` otherwise.
    guide: [[f32; 3]; 3],
    group: u32,
}

/// How a texel's cage ray is built.
enum RaySetup {
    Shading,
    Averaged(Option<Box<SkewField>>),
    Cage,
}

struct LowMesh {
    tris: Vec<LowTri>,
    rays: RaySetup,
}

/// One covered texel and its cage ray.
pub(crate) struct Work {
    index: usize,
    low_n: [f32; 3],
    low_t: [f32; 4],
    /// Ray start.
    pub origin: [f32; 3],
    /// Unit ray direction.
    pub dir: [f32; 3],
    /// Ray length.
    pub tmax: f32,
    /// Part group the ray may hit.
    pub group: u32,
    /// Distance from the ray start to the low surface.
    surface: f32,
}

/// High-mesh point that the secondary rays start from.
#[derive(Clone, Copy)]
pub(crate) struct Point {
    /// Position on the high mesh.
    pub pos: [f32; 3],
    /// Unit shading normal.
    pub nrm: [f32; 3],
    /// Part group the rays may hit.
    pub group: u32,
}

/// Results of the secondary rays at one point.
#[derive(Clone, Copy)]
pub(crate) struct Detail {
    /// Share of open hemisphere rays.
    pub visibility: f32,
    /// Sum of the open directions.
    pub bent: [f32; 3],
    /// Mean normal change in the tangent plane.
    pub curvature: f32,
    /// Distance through the mesh over the thickness distance.
    pub thickness: f32,
}

impl Detail {
    const NONE: Self = Self {
        visibility: 1.0,
        bent: [0.0; 3],
        curvature: 0.0,
        thickness: 1.0,
    };
}

/// Secondary rays shared by the CPU tracer and the GPU kernels.
pub(crate) struct DetailPlan {
    /// Cosine-weighted directions in the `(tangent, bitangent, normal)` frame. Empty when neither
    /// occlusion nor bent normals are baked.
    pub hemisphere: Vec<[f32; 3]>,
    /// Length of the hemisphere rays.
    pub ao_distance: f32,
    /// Tangent-plane directions of the curvature samples.
    pub ring: [[f32; 2]; RING],
    /// Curvature step, `0` when curvature is not baked.
    pub curvature_radius: f32,
    /// Length of the thickness ray, `0` when thickness is not baked.
    pub thickness_distance: f32,
}

impl DetailPlan {
    fn new(settings: &BakeSettings) -> Self {
        let wants = |kind| settings.maps.contains(&kind);
        let rays = if wants(MapKind::AmbientOcclusion) || wants(MapKind::BentNormal) {
            settings.ao_rays.max(1)
        } else {
            0
        };
        Self {
            hemisphere: (0..rays).map(|i| cosine_dir(i, rays)).collect(),
            ao_distance: settings.ao_distance,
            ring: std::array::from_fn(|k| {
                let angle = k as f32 * std::f32::consts::TAU / RING as f32;
                [angle.cos(), angle.sin()]
            }),
            curvature_radius: if wants(MapKind::Curvature) {
                settings.curvature_radius
            } else {
                0.0
            },
            thickness_distance: if wants(MapKind::Thickness) {
                settings.thickness_distance
            } else {
                0.0
            },
        }
    }

    /// Height above the surface that curvature rays start from.
    pub(crate) fn lift(&self) -> f32 {
        self.curvature_radius.max(0.02)
    }

    /// `true` when curvature or thickness is baked.
    pub(crate) fn wants_probes(&self) -> bool {
        self.curvature_radius > 0.0 || self.thickness_distance > 0.0
    }
}

/// Texel state that only the tests read.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct HitRec {
    /// Hit position. Tests compare it with the analytic sphere and the occlusion reference.
    pub high_pos: [f32; 3],
    /// Low-mesh normal at the texel. Tests rebuild the tangent frame from it.
    pub low_n: [f32; 3],
    /// Low-mesh tangent at the texel.
    pub low_t: [f32; 4],
    /// Tangent-space normal before the 0..1 encode.
    pub ts: [f32; 3],
}

/// What a bake reports besides its maps.
pub(crate) struct Summary {
    pub covered: u32,
    pub missed: u32,
    pub missed_at: Vec<(u32, u32)>,
    pub height: Option<HeightInfo>,
    pub parts: Option<PartReport>,
    #[cfg(test)]
    pub records: Vec<Option<HitRec>>,
}

/// Cancel flag, counters and step hook of one bake.
pub(crate) struct Progress<'a> {
    control: Option<&'a BakeControl>,
    hook: Option<StepFn>,
}

impl<'a> Progress<'a> {
    fn new(control: Option<&'a BakeControl>, texels: u32) -> Self {
        let hook = control.and_then(|c| {
            c.total.store(texels, Ordering::Relaxed);
            c.done.store(0, Ordering::Relaxed);
            c.step.lock().unwrap_or_else(|e| e.into_inner()).clone()
        });
        Self { control, hook }
    }

    fn cancelled(&self) -> bool {
        self.control.is_some_and(|c| c.cancel.load(Ordering::Relaxed))
    }

    /// Fail once the cancel flag is set.
    pub(crate) fn check(&self) -> Result<(), BakeError> {
        if !self.cancelled() {
            return Ok(());
        }
        let read = |f: fn(&BakeControl) -> u32| self.control.map_or(0, f);
        Err(BakeError::new(
            ERR_CANCELLED,
            format!(
                "stopped after {} of {} texels",
                read(|c| c.done.load(Ordering::Relaxed)),
                read(|c| c.total.load(Ordering::Relaxed))
            ),
        ))
    }

    /// Count `texels` as finished.
    fn step(&self, texels: u32) {
        let Some(c) = self.control else {
            return;
        };
        if texels == 0 {
            return;
        }
        let done = c.done.fetch_add(texels, Ordering::Relaxed) + texels;
        if let Some(hook) = &self.hook {
            hook(done);
        }
    }
}

/// Bake into `sink` on the CPU, or on `gpu` when a device is given.
pub(crate) fn run(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
    gpu: Option<GpuDevice<'_>>,
    sink: &mut dyn MapSink,
) -> Result<Summary, BakeError> {
    run_banded(low, high, settings, control, gpu, sink, BAND_ROWS)
}

/// [`run`] with a chosen band height.
pub(crate) fn run_banded(
    low: &BakeMesh,
    high: &BakeMesh,
    settings: &BakeSettings,
    control: Option<&BakeControl>,
    gpu: Option<GpuDevice<'_>>,
    sink: &mut dyn MapSink,
    band_rows: u32,
) -> Result<Summary, BakeError> {
    let _span = tracing::info_span!("mesh_map_bake", resolution = settings.resolution).entered();
    check_settings(settings)?;
    check_tris(low, "low")?;
    check_tris(high, "high")?;
    let groups = settings
        .match_by_name
        .as_ref()
        .map(|rule| parts::match_parts(low, high, rule))
        .transpose()?;
    let (low_groups, high_groups, report) = match groups {
        Some(g) => (g.low, g.high, Some(g.report)),
        None => (Vec::new(), Vec::new(), None),
    };
    let (high_tris, bounds) = build_high(high)?;
    let low_mesh = build_low(low, settings, &low_groups)?;
    let height_range = height_range(low, settings);
    let scene = Scene::new(high_tris, high_groups);
    let plan = DetailPlan::new(settings);
    let tracer = match gpu {
        Some((device, queue)) => Tracer::Gpu(Box::new(gpu::Kernels::new(device, queue, &scene, &plan)?)),
        None => Tracer::Cpu,
    };
    let res = settings.resolution;
    let progress = Progress::new(control, res * res);
    let mut bake = Bake {
        settings,
        scene: &scene,
        plan: &plan,
        tracer,
        progress,
        window: Window::new(settings),
        summary: Summary {
            covered: 0,
            missed: 0,
            missed_at: Vec::new(),
            height: settings.maps.contains(&MapKind::Height).then_some(HeightInfo {
                range: height_range,
                measured: None,
            }),
            parts: report,
            #[cfg(test)]
            records: vec![None; (res as usize) * (res as usize)],
        },
    };
    let band_rows = band_rows.clamp(1, res);
    let pad = settings.padding.min(res);
    let ranges = Ranges {
        bounds,
        height: height_range,
    };
    let mut y0 = 0;
    while y0 < res {
        let y1 = (y0 + band_rows).min(res);
        // Padding copies from texels up to `pad` rows below the band.
        let last = (y1 + pad).min(res);
        while bake.window.end() < last {
            let from = bake.window.end();
            bake.compute_rows(&low_mesh, from, (from + band_rows).min(last))?;
        }
        bake.window.emit(settings, &ranges, y0, y1, sink)?;
        bake.window.drop_rows_before(y1.saturating_sub(pad));
        y0 = y1;
    }
    bake.progress.check()?;
    Ok(bake.summary)
}

enum Tracer<'a> {
    Cpu,
    Gpu(Box<gpu::Kernels<'a>>),
}

/// Raw samples of the rows that are still needed.
struct Window {
    width: usize,
    first: u32,
    /// `true` where the ray hit. Everything else takes a padded value.
    hit: Vec<bool>,
    maps: Vec<(MapKind, Vec<f32>)>,
}

impl Window {
    fn new(settings: &BakeSettings) -> Self {
        Self {
            width: settings.resolution as usize,
            first: 0,
            hit: Vec::new(),
            maps: settings.maps.iter().map(|k| (*k, Vec::new())).collect(),
        }
    }

    fn rows(&self) -> u32 {
        (self.hit.len() / self.width) as u32
    }

    /// First row that is not computed yet.
    fn end(&self) -> u32 {
        self.first + self.rows()
    }

    fn grow(&mut self, rows: u32) {
        let texels = self.hit.len() + rows as usize * self.width;
        self.hit.resize(texels, false);
        for (kind, values) in &mut self.maps {
            values.resize(texels * kind.channels(), 0.0);
        }
    }

    fn drop_rows_before(&mut self, y: u32) {
        let texels = y.saturating_sub(self.first) as usize * self.width;
        self.hit.drain(..texels);
        for (kind, values) in &mut self.maps {
            values.drain(..texels * kind.channels());
        }
        self.first = self.first.max(y);
    }

    /// Slot of image texel `index` in the window.
    fn slot(&self, index: usize) -> usize {
        index - self.first as usize * self.width
    }

    /// Pad, encode and send rows `y0..y1`.
    fn emit(
        &self,
        settings: &BakeSettings,
        ranges: &Ranges,
        y0: u32,
        y1: u32,
        sink: &mut dyn MapSink,
    ) -> Result<(), BakeError> {
        let texels = self.slot(y0 as usize * self.width)..self.slot(y1 as usize * self.width);
        let sources = (settings.padding > 0).then(|| {
            dilate::DilationMap::new(&self.hit, self.width as u32, self.rows(), Some(settings.padding))
        });
        for (map, (kind, values)) in self.maps.iter().enumerate() {
            let channels = kind.channels();
            let mut rows = Vec::with_capacity(texels.len() * channels);
            for texel in texels.clone() {
                let source = match &sources {
                    Some(s) if s.src[texel] != dilate::NONE => s.src[texel] as usize,
                    _ => texel,
                };
                rows.extend_from_slice(&values[source * channels..(source + 1) * channels]);
            }
            ranges.apply(&mut rows, *kind, settings.format);
            sink.rows(map, &quantize(&rows, settings.format))?;
        }
        Ok(())
    }
}

struct Bake<'a> {
    settings: &'a BakeSettings,
    scene: &'a Scene,
    plan: &'a DetailPlan,
    tracer: Tracer<'a>,
    progress: Progress<'a>,
    window: Window,
    summary: Summary,
}

impl Bake<'_> {
    /// Trace rows `y0..y1` and append them to the window.
    fn compute_rows(&mut self, low: &LowMesh, y0: u32, y1: u32) -> Result<(), BakeError> {
        self.progress.check()?;
        let res = self.settings.resolution;
        self.window.grow(y1 - y0);
        let owners = owners(&low.tris, res, y0, y1);
        let covered = owners.iter().filter(|o| **o != UNCOVERED).count() as u32;
        self.summary.covered += covered;
        self.progress.step((y1 - y0) * res - covered);
        let first = y0 as usize * res as usize;
        let mut works = Vec::with_capacity((covered as usize).min(BATCH));
        for (offset, &owner) in owners.iter().enumerate() {
            if owner == UNCOVERED {
                continue;
            }
            works.push(work(low, owner, first + offset, self.settings));
            if works.len() == BATCH {
                self.trace(&works)?;
                works.clear();
            }
        }
        self.trace(&works)
    }

    fn trace(&mut self, works: &[Work]) -> Result<(), BakeError> {
        if works.is_empty() {
            return Ok(());
        }
        let texels = match &mut self.tracer {
            Tracer::Cpu => cpu_texels(
                self.scene,
                self.plan,
                works,
                self.settings.resolution,
                &self.progress,
            )?,
            Tracer::Gpu(kernels) => {
                let texels = gpu_texels(kernels, self.scene, self.plan, works, &self.progress)?;
                self.progress.step(works.len() as u32);
                texels
            }
        };
        for (work, texel) in works.iter().zip(&texels) {
            self.store(work, texel);
        }
        Ok(())
    }

    /// Write one traced texel into every map.
    fn store(&mut self, work: &Work, texel: &Option<(Hit, Detail)>) {
        let res = self.settings.resolution as usize;
        let Some((hit, detail)) = texel else {
            self.summary.missed += 1;
            if self.summary.missed_at.len() < MISS_CAP {
                let (x, y) = (work.index % res, work.index / res);
                self.summary.missed_at.push((x as u32, y as u32));
            }
            return;
        };
        let tri = &self.scene.tris[hit.tri as usize];
        let (high_pos, high_n, color) = shade(tri, hit.u, hit.v);
        let ts = tangent_normal(high_n, work.low_n, work.low_t).unwrap_or([0.0, 0.0, 0.0]);
        #[cfg(test)]
        {
            self.summary.records[work.index] = Some(HitRec {
                high_pos,
                low_n: work.low_n,
                low_t: work.low_t,
                ts,
            });
        }
        let height = work.surface - hit.t;
        if let Some(info) = &mut self.summary.height {
            let [lo, hi] = info.measured.unwrap_or([height; 2]);
            info.measured = Some([lo.min(height), hi.max(height)]);
        }
        let slot = self.window.slot(work.index);
        self.window.hit[slot] = true;
        for (kind, values) in &mut self.window.maps {
            let [x, y, z] = match kind {
                MapKind::Normal => encode_unit(ts),
                MapKind::AmbientOcclusion => [detail.visibility, 0.0, 0.0],
                MapKind::Curvature => [0.5 + 0.5 * detail.curvature.clamp(-1.0, 1.0), 0.0, 0.0],
                MapKind::Thickness => [detail.thickness, 0.0, 0.0],
                MapKind::WorldPosition => transform_point(&self.settings.world_from_object, high_pos),
                MapKind::ObjectPosition => high_pos,
                MapKind::MaterialId => [tri.material as f32, 0.0, 0.0],
                MapKind::VertexColor => [color[0], color[1], color[2]],
                MapKind::BentNormal => {
                    let bent = if length(detail.bent) > 1.0e-8 {
                        normalize(detail.bent)
                    } else {
                        high_n
                    };
                    encode_unit(tangent_normal(bent, work.low_n, work.low_t).unwrap_or([0.0, 0.0, 1.0]))
                }
                MapKind::Height => [height, 0.0, 0.0],
            };
            let channels = kind.channels();
            let sample = [x, y, z, color[3]];
            values[slot * channels..(slot + 1) * channels].copy_from_slice(&sample[..channels]);
        }
    }
}

/// Trace `works` on this thread, or on every core for a large map. The result order is the order
/// of `works`.
fn cpu_texels(
    scene: &Scene,
    plan: &DetailPlan,
    works: &[Work],
    resolution: u32,
    progress: &Progress<'_>,
) -> Result<Vec<Option<(Hit, Detail)>>, BakeError> {
    let mut texels = vec![None; works.len()];
    let trace = |works: &[Work], texels: &mut [Option<(Hit, Detail)>]| {
        for (work, texel) in works.iter().zip(texels) {
            if progress.cancelled() {
                return;
            }
            *texel = scene
                .trace(work.origin, work.dir, work.tmax, work.group)
                .map(|hit| (hit, detail(scene, plan, &point(scene, &hit, work.group))));
            progress.step(1);
        }
    };
    let threads = if resolution <= SERIAL_RESOLUTION {
        1
    } else {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(works.len().div_ceil(CHUNK))
    };
    if threads <= 1 {
        trace(works, &mut texels);
    } else {
        let queue = Mutex::new(works.chunks(CHUNK).zip(texels.chunks_mut(CHUNK)));
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    loop {
                        let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
                        let Some((works, texels)) = next else {
                            return;
                        };
                        trace(works, texels);
                    }
                });
            }
        });
    }
    progress.check()?;
    Ok(texels)
}

fn gpu_texels(
    kernels: &gpu::Kernels<'_>,
    scene: &Scene,
    plan: &DetailPlan,
    works: &[Work],
    progress: &Progress<'_>,
) -> Result<Vec<Option<(Hit, Detail)>>, BakeError> {
    let hits = kernels.primary(works, progress)?;
    let points: Vec<Point> = hits
        .iter()
        .zip(works)
        .filter_map(|(hit, work)| hit.as_ref().map(|h| point(scene, h, work.group)))
        .collect();
    let mut details = kernels.details(&points, plan, progress)?.into_iter();
    Ok(hits
        .into_iter()
        .map(|hit| hit.map(|h| (h, details.next().unwrap_or(Detail::NONE))))
        .collect())
}

fn point(scene: &Scene, hit: &Hit, group: u32) -> Point {
    let (pos, nrm, _) = shade(&scene.tris[hit.tri as usize], hit.u, hit.v);
    Point {
        pos,
        nrm: normalize_or(nrm, [0.0, 1.0, 0.0]),
        group,
    }
}

/// Secondary rays of one point. `bake.wgsl` holds the same steps for the GPU.
fn detail(scene: &Scene, plan: &DetailPlan, p: &Point) -> Detail {
    let mut out = Detail::NONE;
    if !plan.hemisphere.is_empty() {
        let origin = add(p.pos, scale(p.nrm, AO_BIAS));
        let (t, b) = basis(p.nrm);
        let mut open = 0u32;
        for d in &plan.hemisphere {
            let dir = normalize(add(add(scale(t, d[0]), scale(b, d[1])), scale(p.nrm, d[2])));
            if !scene.occluded(origin, dir, plan.ao_distance, p.group) {
                open += 1;
                out.bent = add(out.bent, dir);
            }
        }
        out.visibility = open as f32 / plan.hemisphere.len() as f32;
    }
    if plan.curvature_radius > 0.0 {
        out.curvature = curvature(scene, plan, p);
    }
    if plan.thickness_distance > 0.0 {
        let origin = sub(p.pos, scale(p.nrm, THICKNESS_BIAS));
        if let Some(hit) = scene.trace(origin, scale(p.nrm, -1.0), plan.thickness_distance, p.group) {
            out.thickness = (hit.t / plan.thickness_distance).clamp(0.0, 1.0);
        }
    }
    out
}

fn curvature(scene: &Scene, plan: &DetailPlan, p: &Point) -> f32 {
    let (t, b) = basis(p.nrm);
    let (radius, lift) = (plan.curvature_radius, plan.lift());
    let mut sum = 0.0;
    let mut count = 0.0;
    for [cos, sin] in plan.ring {
        let dir = add(scale(t, cos), scale(b, sin));
        let origin = add(add(p.pos, scale(dir, radius)), scale(p.nrm, lift));
        if let Some(hit) = scene.trace(origin, scale(p.nrm, -1.0), lift + radius, p.group) {
            let (_, n, _) = shade(&scene.tris[hit.tri as usize], hit.u, hit.v);
            sum += dot(sub(n, p.nrm), dir) / radius;
            count += 1.0;
        }
    }
    if count == 0.0 { 0.0 } else { sum / count }
}

/// Direction `i` of `count` in the frame of the normal.
fn cosine_dir(i: u32, count: u32) -> [f32; 3] {
    let u = (i as f32 + 0.5) / count.max(1) as f32;
    let r = u.sqrt();
    let z = (1.0 - r * r).max(0.0).sqrt();
    // Golden angle (2π/φ²) at f32 precision. The spiral is the Malley cosine map.
    let theta = i as f32 * 2.399_963_1;
    [r * theta.cos(), r * theta.sin(), z]
}

/// First triangle, in mesh order, that covers each texel center of rows `y0..y1`.
fn owners(tris: &[LowTri], res: u32, y0: u32, y1: u32) -> Vec<u32> {
    let width = res as usize;
    let size = res as f32;
    let mut owners = vec![UNCOVERED; width * (y1 - y0) as usize];
    for (index, tri) in tris.iter().enumerate() {
        // The coverage test accepts a small negative weight, which reaches past the triangle's
        // box in proportion to its size.
        let span = |axis: usize, lo: u32, hi: u32| {
            let c = tri.uv.map(|uv| uv[axis]);
            let min = c[0].min(c[1]).min(c[2]);
            let max = c[0].max(c[1]).max(c[2]);
            let slack = 1.0 + (max - min) * size * 4.0e-5;
            let from = (min * size - 0.5 - slack).floor().max(lo as f32);
            let to = (max * size - 0.5 + slack).ceil().min(hi as f32 - 1.0);
            (from <= to).then(|| from as u32..to as u32 + 1)
        };
        let (Some(ys), Some(xs)) = (span(1, y0, y1), span(0, 0, res)) else {
            continue;
        };
        for y in ys {
            for x in xs.clone() {
                let slot = &mut owners[(y - y0) as usize * width + x as usize];
                if *slot == UNCOVERED && bary_uv(tri.uv, texel_uv(x, y, size)).is_some() {
                    *slot = index as u32;
                }
            }
        }
    }
    owners
}

fn texel_uv(x: u32, y: u32, size: f32) -> [f32; 2] {
    [(x as f32 + 0.5) / size, (y as f32 + 0.5) / size]
}

fn bary_uv(uv: [[f32; 2]; 3], p: [f32; 2]) -> Option<(f32, f32, f32)> {
    let e1 = [uv[1][0] - uv[0][0], uv[1][1] - uv[0][1]];
    let e2 = [uv[2][0] - uv[0][0], uv[2][1] - uv[0][1]];
    let det = e1[0] * e2[1] - e1[1] * e2[0];
    if det.abs() < 1.0e-20 {
        return None;
    }
    let inv = 1.0 / det;
    let d = [p[0] - uv[0][0], p[1] - uv[0][1]];
    let u = (d[0] * e2[1] - d[1] * e2[0]) * inv;
    let v = (e1[0] * d[1] - e1[1] * d[0]) * inv;
    let w = 1.0 - u - v;
    const EDGE: f32 = -1.0e-5;
    (u >= EDGE && v >= EDGE && w >= EDGE).then_some((w, u, v))
}

fn work(low: &LowMesh, owner: u32, index: usize, settings: &BakeSettings) -> Work {
    let tri = &low.tris[owner as usize];
    let res = settings.resolution;
    let (x, y) = (index % res as usize, index / res as usize);
    let uv = texel_uv(x as u32, y as u32, res as f32);
    let (w, u, v) = bary_uv(tri.uv, uv).unwrap_or((1.0, 0.0, 0.0));
    let mix = |c: &[[f32; 3]; 3]| lerp3(c[0], c[1], c[2], w, u, v);
    let pos = mix(&tri.pos);
    let low_n = normalize_or(mix(&tri.nrm), [0.0, 1.0, 0.0]);
    let (cage, ray_n) = match &low.rays {
        RaySetup::Shading => (None, low_n),
        RaySetup::Cage => (Some(mix(&tri.guide)), low_n),
        RaySetup::Averaged(field) => {
            let averaged = normalize_or(mix(&tri.guide), low_n);
            let ray_n = field.as_ref().map_or(averaged, |f| {
                let face = normalize_or(
                    cross(sub(tri.pos[1], tri.pos[0]), sub(tri.pos[2], tri.pos[0])),
                    averaged,
                );
                f.direction(pos, uv, averaged, low_n, face)
            });
            (None, ray_n)
        }
    };
    let (origin, dir, tmax, surface) = cage_ray(pos, ray_n, cage, settings);
    Work {
        index,
        low_n,
        low_t: lerp4(tri.tan[0], tri.tan[1], tri.tan[2], w, u, v),
        origin,
        dir,
        tmax,
        group: tri.group,
        surface,
    }
}

/// Ray start, direction, length, and the distance from the start to the low surface.
fn cage_ray(
    pos: [f32; 3],
    nrm: [f32; 3],
    cage: Option<[f32; 3]>,
    settings: &BakeSettings,
) -> ([f32; 3], [f32; 3], f32, f32) {
    let capped = |tmax: f32| {
        if settings.max_ray_distance > 0.0 {
            tmax.min(settings.max_ray_distance).max(0.0)
        } else {
            tmax.max(0.0)
        }
    };
    if let Some(cage) = cage {
        let offset = sub(pos, cage);
        let len = length(offset);
        if len > CAGE_MIN {
            return (cage, scale(offset, 1.0 / len), capped(len + settings.rear), len);
        }
    }
    let n = normalize_or(nrm, [0.0, 1.0, 0.0]);
    let origin = add(pos, scale(n, settings.front));
    (
        origin,
        scale(n, -1.0),
        capped(settings.front + settings.rear),
        settings.front,
    )
}

/// Cage offsets up to this length use the auto cage.
const CAGE_MIN: f32 = 1.0e-5;

/// Height range that an unorm map stores as `0..=1`: the span the cage rays can reach.
fn height_range(low: &BakeMesh, settings: &BakeSettings) -> [f32; 2] {
    if let Some(range) = settings.height_range {
        return range;
    }
    let front = match &settings.cage {
        CageMode::Auto => settings.front,
        CageMode::User(cage) => cage
            .positions
            .iter()
            .zip(&low.positions)
            .map(|(c, p)| {
                let len = length(sub(*c, *p));
                if len > CAGE_MIN { len } else { settings.front }
            })
            .fold(0.0, f32::max),
    };
    [-settings.rear, front]
}

/// Value ranges that unorm maps are normalized by.
struct Ranges {
    bounds: Aabb,
    height: [f32; 2],
}

impl Ranges {
    /// Float maps keep raw positions, material ids and heights.
    fn apply(&self, values: &mut [f32], kind: MapKind, format: MapFormat) {
        if format == MapFormat::Float {
            return;
        }
        match kind {
            MapKind::WorldPosition | MapKind::ObjectPosition => {
                for pixel in values.chunks_mut(3) {
                    for (axis, v) in pixel.iter_mut().enumerate() {
                        *v = norm_axis(*v, self.bounds.min[axis], self.bounds.max[axis]);
                    }
                }
            }
            MapKind::MaterialId => {
                for v in values {
                    *v = (*v / 255.0).clamp(0.0, 1.0);
                }
            }
            MapKind::Height => {
                for v in values {
                    *v = norm_axis(*v, self.height[0], self.height[1]);
                }
            }
            _ => {}
        }
    }
}

fn quantize(values: &[f32], format: MapFormat) -> Vec<u8> {
    match format {
        MapFormat::Unorm8 => values.iter().copied().map(quant8).collect(),
        MapFormat::Unorm16 => values.iter().flat_map(|v| quant16(*v).to_le_bytes()).collect(),
        MapFormat::Float => values
            .iter()
            .flat_map(|v| if v.is_finite() { *v } else { 0.0 }.to_le_bytes())
            .collect(),
    }
}

fn build_high(mesh: &BakeMesh) -> Result<(Vec<HighTri>, Aabb), BakeError> {
    let attr = prepare(mesh, false)?;
    let (idx, _) = attr.indices.as_chunks::<3>();
    if !mesh.material_ids.is_empty() && mesh.material_ids.len() != idx.len() {
        return Err(BakeError::new(
            ERR_BAD_PARAMS,
            format!(
                "material_ids has {} entries for {} triangles",
                mesh.material_ids.len(),
                idx.len()
            ),
        ));
    }
    let tris = idx
        .iter()
        .enumerate()
        .map(|(ti, tri)| HighTri {
            pos: tri.map(|i| attr.positions[i as usize]),
            nrm: tri.map(|i| attr.normals[i as usize]),
            color: tri.map(|i| attr.colors[i as usize]),
            material: mesh.material_ids.get(ti).copied().unwrap_or(0),
        })
        .collect();
    Ok((tris, attr.aabb))
}

fn build_low(mesh: &BakeMesh, settings: &BakeSettings, groups: &[u32]) -> Result<LowMesh, BakeError> {
    let attr = prepare(mesh, true)?;
    let (guide, rays) = match (&settings.cage, settings.ray_direction) {
        (CageMode::User(cage), _) => {
            if cage.positions.len() != mesh.positions.len() {
                return Err(BakeError::new(
                    ERR_BAD_PARAMS,
                    format!(
                        "cage has {} vertices and the low mesh has {}",
                        cage.positions.len(),
                        mesh.positions.len()
                    ),
                ));
            }
            if cage.positions.iter().any(|p| !finite3(*p)) {
                return Err(BakeError::new(ERR_BAD_PARAMS, "cage position is not finite"));
            }
            (cage.positions.clone(), RaySetup::Cage)
        }
        (CageMode::Auto, RayDirection::Shading) => (attr.normals.clone(), RaySetup::Shading),
        (CageMode::Auto, RayDirection::Averaged) => {
            let averaged = averaged_normals(&attr.positions, &attr.normals, &attr.indices);
            let field = settings.skew.as_ref().map(|s| {
                Box::new(SkewField::new(
                    &attr.positions,
                    &attr.normals,
                    &attr.indices,
                    &attr.aabb,
                    s,
                ))
            });
            (averaged, RaySetup::Averaged(field))
        }
    };
    let (idx, _) = attr.indices.as_chunks::<3>();
    let tris = idx
        .iter()
        .enumerate()
        .map(|(ti, tri)| LowTri {
            pos: tri.map(|i| attr.positions[i as usize]),
            nrm: tri.map(|i| attr.normals[i as usize]),
            uv: tri.map(|i| attr.uvs[i as usize]),
            tan: tri.map(|i| attr.tangents[i as usize]),
            guide: tri.map(|i| guide[i as usize]),
            group: groups.get(ti).copied().unwrap_or(ANY_GROUP),
        })
        .collect();
    Ok(LowMesh { tris, rays })
}

fn check_tris(mesh: &BakeMesh, label: &str) -> Result<(), BakeError> {
    let tris = mesh.indices.len() / 3;
    if tris > MAX_TRIS as usize {
        return Err(BakeError::new(
            ERR_TOO_LARGE,
            format!("the {label} mesh has {tris} triangles, above the cap of {MAX_TRIS}"),
        ));
    }
    Ok(())
}

fn check_settings(settings: &BakeSettings) -> Result<(), BakeError> {
    let bad = |message: String| Err(BakeError::new(ERR_BAD_PARAMS, message));
    if settings.maps.is_empty() {
        return bad("maps is empty".to_string());
    }
    for (i, kind) in settings.maps.iter().enumerate() {
        if settings.maps[..i].contains(kind) {
            return bad(format!("maps lists {} twice", kind.as_str()));
        }
    }
    if settings.resolution == 0 || settings.resolution > MAX_RESOLUTION {
        return bad(format!(
            "resolution {} is outside 1..={MAX_RESOLUTION}",
            settings.resolution
        ));
    }
    if settings.padding > MAX_PADDING {
        return bad(format!("padding {} is above {MAX_PADDING}", settings.padding));
    }
    let length_ok = |v: f32| v.is_finite() && v >= 0.0;
    if !length_ok(settings.front) || !length_ok(settings.rear) {
        return bad("front and rear must be finite and >= 0".to_string());
    }
    if !settings.max_ray_distance.is_finite()
        || !length_ok(settings.ao_distance)
        || !length_ok(settings.curvature_radius)
        || !length_ok(settings.thickness_distance)
    {
        return bad("a distance is negative or not finite".to_string());
    }
    if settings.ao_rays > 4096 {
        return bad("ao_rays is above 4096".to_string());
    }
    if settings.world_from_object.iter().any(|c| !c.is_finite()) {
        return bad("world_from_object is not finite".to_string());
    }
    if let Some([lo, hi]) = settings.height_range
        && !(lo.is_finite() && hi.is_finite() && lo < hi)
    {
        return bad(format!(
            "height_range [{lo}, {hi}] is not a finite, increasing range"
        ));
    }
    let averaged = settings.ray_direction == RayDirection::Averaged;
    if averaged && matches!(settings.cage, CageMode::User(_)) {
        return bad("ray_direction averaged needs the auto cage".to_string());
    }
    if let Some(skew) = &settings.skew {
        if !averaged {
            return bad("skew needs ray_direction averaged".to_string());
        }
        skew.check()?;
    }
    Ok(())
}
