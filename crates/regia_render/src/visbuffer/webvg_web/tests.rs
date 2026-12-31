// SPDX-License-Identifier: MPL-2.0
//! Tests of the web visibility path's CPU side: the device gate, the switch, the draw lists, the
//! selection and a pack streamed through a session. The GPU tests are beside the passes
//! (`raster.rs`).

use bytemuck::Zeroable as _;
use regia_core::glam::camera::rh::proj::directx::perspective;
use regia_core::glam::camera::rh::view::look_at_mat4;
use regia_core::glam::{Mat4, Vec3};

use super::draw::{
    WEBVG_DISPATCH_DIMENSION, WEBVG_SOFTWARE_GROUP, WEBVG_STATE_BASE, WEBVG_STATE_COUNT,
    WEBVG_STATE_DISPATCH, WEBVG_STATE_END,
};
use super::*;
use crate::visbuffer::meshlet::{LodView, Meshlet, MeshletMesh};
use crate::visbuffer::webvg_pack::{
    WebvgPackAttributes, canonical_webvg_pack_fixture, decode_webvg_pack, encode_webvg_pack,
};
use crate::visbuffer::webvg_stream::{
    InMemoryRangeSource, WEBVG_ARENA_SLOT_BYTES, WEBVG_CODE_ARENA_EXHAUSTED, WEBVG_CODE_LIMITS,
    WebvgStreamDirectoryEntry, slots_for_decoded_bytes,
};
use crate::visbuffer::{RESOLVE_STORAGE_BUFFERS, SinglePassFallback};

type MemorySession = WebvgSession<InMemoryRangeSource>;

/// A height field of `n × n` cells, 0.1 apart, with two bump frequencies.
fn bumpy_grid(n: u32) -> (Vec<[f32; 3]>, Vec<u32>) {
    let mut positions = Vec::new();
    for z in 0..=n {
        for x in 0..=n {
            let (fx, fz) = (x as f32 * 0.1, z as f32 * 0.1);
            positions.push([
                fx,
                0.3 * (fx * 0.7).sin() * (fz * 0.5).cos() + 0.05 * (fx * 3.1 + fz * 2.3).sin(),
                fz,
            ]);
        }
    }
    let mut indices = Vec::new();
    for z in 0..n {
        for x in 0..n {
            let a = z * (n + 1) + x;
            indices.extend_from_slice(&[a, a + n + 1, a + 1, a + 1, a + n + 1, a + n + 2]);
        }
    }
    (positions, indices)
}

/// The cooked multi-level pack of [`bumpy_grid`]`(n)`, with the grid's surface area.
fn cooked_pack(n: u32) -> (Vec<u8>, f64) {
    let (positions, indices) = bumpy_grid(n);
    let cooked = regia_asset_pipeline::build_meshlet_mesh(
        &positions,
        &indices,
        &regia_asset_pipeline::MeshletSettings::default(),
    )
    .expect("cook grid");
    // The cooker links its own copy of this crate (a dev-dependency): cross by the format.
    let mesh = MeshletMesh::from_bytes(&cooked.to_bytes()).expect("round trip");
    let pack = encode_webvg_pack(&mesh, &positions, WebvgPackAttributes::default()).expect("encode pack");
    let area = indices
        .as_chunks::<3>()
        .0
        .iter()
        .map(|tri| {
            let [a, b, c] = [tri[0], tri[1], tri[2]].map(|i| Vec3::from_array(positions[i as usize]));
            triangle_area(a, b, c)
        })
        .sum();
    (pack, area)
}

fn triangle_area(a: Vec3, b: Vec3, c: Vec3) -> f64 {
    0.5 * f64::from((b - a).cross(c - a).length())
}

fn open(pack: Vec<u8>, arena_slots: u32) -> MemorySession {
    WebvgSession::open(InMemoryRangeSource::partial_206(pack), false, arena_slots).expect("open pack")
}

/// A view straight down on `target` from `height` above it, 1024 pixels square, 60 degrees.
fn top_view(target: [f32; 3], height: f32, threshold_px: f32, max_software_px: f32) -> WebvgView {
    let target = Vec3::from_array(target);
    let eye = target + Vec3::Y * height;
    let fov = 60.0_f32.to_radians();
    let view_proj = perspective(fov, 1.0, 0.1, 100.0) * look_at_mat4(eye, target, Vec3::Z);
    WebvgView {
        view_proj: view_proj.to_cols_array_2d(),
        eye: eye.to_array(),
        screen: [1024.0, 1024.0],
        focal_px: 512.0 / (0.5 * fov).tan(),
        near: 0.1,
        error_threshold_px: threshold_px,
        max_software_px,
    }
}

/// The view of the bumpy grid: the whole grid is inside the frustum.
fn grid_view(threshold_px: f32) -> WebvgView {
    top_view([3.2, 0.0, 3.2], 12.0, threshold_px, WEBVG_MAX_SOFTWARE_PX)
}

/// A view down the negative z axis from `(0, 0, distance)`, 1000 pixels square.
fn axis_view(distance: f32, threshold_px: f32, max_software_px: f32) -> WebvgView {
    let eye = Vec3::new(0.0, 0.0, distance);
    let fov = 1.0_f32;
    let view_proj = perspective(fov, 1.0, 0.1, 1000.0) * look_at_mat4(eye, Vec3::ZERO, Vec3::Y);
    WebvgView {
        view_proj: view_proj.to_cols_array_2d(),
        eye: eye.to_array(),
        screen: [1000.0, 1000.0],
        focal_px: 500.0 / (0.5 * fov).tan(),
        near: 0.1,
        error_threshold_px: threshold_px,
        max_software_px,
    }
}

/// The arena buffer and cluster table a GPU would hold, on the CPU: uploads are applied the way
/// `WebvgVisibility::upload_page` writes them, and triangles are read the way `vis_raster.wgsl`
/// reads them.
struct CpuArena {
    words: Vec<u32>,
    table: Vec<Meshlet>,
}

impl CpuArena {
    fn of(session: &MemorySession) -> Self {
        Self {
            words: vec![0; (session.arena_stats().capacity_bytes / 4) as usize],
            table: vec![Meshlet::zeroed(); session.header().cluster_count as usize],
        }
    }

    fn apply(&mut self, upload: &WebvgPageUpload) {
        let base = (upload.byte_offset / 4) as usize;
        self.words[base..base + upload.words.len()].copy_from_slice(&upload.words);
        let begin = upload.cluster_begin as usize;
        self.table[begin..begin + upload.records.len()].copy_from_slice(&upload.records);
    }

    fn position(&self, cluster: &Meshlet, local: u32) -> Vec3 {
        let vertex = self.words[(cluster.vertex_offset + local) as usize] as usize;
        Vec3::new(
            f32::from_bits(self.words[vertex]),
            f32::from_bits(self.words[vertex + 1]),
            f32::from_bits(self.words[vertex + 2]),
        )
    }

    fn area_of(&self, cluster: u32) -> f64 {
        let record = &self.table[cluster as usize];
        (0..record.triangle_count)
            .map(|triangle| {
                let packed = self.words[(record.triangle_offset + triangle) as usize];
                let [a, b, c] = [0, 8, 16].map(|shift| self.position(record, (packed >> shift) & 0xff));
                triangle_area(a, b, c)
            })
            .sum()
    }

    fn area(&self, selection: &WebvgSelection) -> f64 {
        drawn(selection)
            .iter()
            .map(|&cluster| self.area_of(cluster))
            .sum()
    }

    fn triangles(&self, selection: &WebvgSelection) -> u32 {
        drawn(selection)
            .iter()
            .map(|&cluster| self.table[cluster as usize].triangle_count)
            .sum()
    }
}

/// Every cluster a selection draws, sorted.
fn drawn(selection: &WebvgSelection) -> Vec<u32> {
    let mut clusters: Vec<u32> = selection
        .hardware
        .iter()
        .chain(&selection.software)
        .copied()
        .collect();
    clusters.sort_unstable();
    clusters
}

/// Runs decode turns until nothing is queued, applying each upload. A turn that fails is left to
/// the session's codes.
fn drain(session: &mut MemorySession, arena: &mut CpuArena) {
    for _ in 0..4096 {
        for upload in session.step().unwrap_or_default() {
            arena.apply(&upload);
        }
        if session.pending_pages() == 0 {
            return;
        }
    }
    panic!("the decode queue did not drain");
}

/// Streams until the session asks for nothing more.
fn stream_all(session: &mut MemorySession, arena: &mut CpuArena) {
    session.request_first_view().expect("first view");
    for _ in 0..4096 {
        drain(session, arena);
        if session.refine().expect("refine") == 0 {
            return;
        }
    }
    panic!("streaming did not settle");
}

fn close(a: f64, b: f64, relative: f64) -> bool {
    (a - b).abs() <= relative * b.abs()
}

fn entry(page_id: u32, lod_band: u32, root: bool) -> WebvgStreamDirectoryEntry {
    WebvgStreamDirectoryEntry {
        page_id,
        lod_band,
        hilbert_rank: 0,
        flags: u32::from(root),
        payload_length: 32,
        decoded_bytes: 96,
        cluster_begin: page_id,
        cluster_count: 1,
        payload_file_offset: 0,
    }
}

const UNIT: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

/// A cluster record with the fields the selection reads; its simplification and its parent's
/// both cover the unit sphere.
fn cluster(level: u32, bounds: [f32; 4], lod_error: f32, parent_error: f32) -> Meshlet {
    Meshlet {
        bounds,
        lod: UNIT,
        parent: UNIT,
        lod_error,
        parent_error,
        level,
        ..Meshlet::zeroed()
    }
}

/// Two leaves under one root. The root's error projects to about 23 pixels from distance 5.
fn two_level_dag() -> Vec<(u32, Meshlet)> {
    vec![
        (0, cluster(0, [-0.5, 0.0, 0.0, 0.5], 0.0, 0.1)),
        (1, cluster(0, [0.5, 0.0, 0.0, 0.5], 0.0, 0.1)),
        (2, cluster(1, UNIT, 0.1, f32::MAX)),
    ]
}

/// Two leaves, one middle cluster, one root: errors 0, 0.05 (about 11 pixels from distance 5) and
/// 0.2 (about 46 pixels).
fn three_level_dag() -> Vec<(u32, Meshlet)> {
    vec![
        (0, cluster(0, [-0.5, 0.0, 0.0, 0.5], 0.0, 0.05)),
        (1, cluster(0, [0.5, 0.0, 0.0, 0.5], 0.0, 0.05)),
        (2, cluster(1, UNIT, 0.05, 0.2)),
        (3, cluster(2, UNIT, 0.2, f32::MAX)),
    ]
}

/// V1: WebGL2's limits fail the gate with `webvg_limits`, naming compute and storage buffers.
#[test]
fn downlevel_webgl2_limits_report_webvg_limits() {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    assert!(!limits_have_compute(&limits));
    let report = check_webvg_limits(&limits, limits_have_compute(&limits));
    assert!(!report.limits_ok());
    assert_eq!(report.code(), Some(WEBVG_CODE_LIMITS));
    assert!(!report.describe().is_empty());
    for limit in [WebvgLimit::Compute, WebvgLimit::StorageBuffers] {
        assert!(
            report.shortfalls.iter().any(|shortfall| shortfall.limit == limit),
            "{limit:?} missing from {report:?}"
        );
    }
    let storage = report
        .shortfalls
        .iter()
        .find(|shortfall| shortfall.limit == WebvgLimit::StorageBuffers)
        .expect("storage buffer shortfall");
    assert_eq!((storage.required, storage.found), (8, 0));

    // Core limits with a backend that has no compute still fail.
    let no_compute = check_webvg_limits(&wgpu::Limits::defaults(), false);
    assert_eq!(no_compute.code(), Some(WEBVG_CODE_LIMITS));
    assert_eq!(no_compute.shortfalls.len(), 1);
    assert_eq!(no_compute.shortfalls[0].limit, WebvgLimit::Compute);
}

/// V1: a failed gate leaves the switch on with `limits_ok` false and `webvg_limits`, and the path
/// takes no pack.
#[test]
fn a_failed_gate_keeps_the_path_inactive() {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    let mut path = WebvgPath::new(WebvgBackend::Webgpu);
    path.set_limits(check_webvg_limits(&limits, false));
    assert!(!path.set_enabled(true));
    let status = path.status();
    assert!(status.enabled);
    assert!(!status.limits_ok);
    assert_eq!(status.codes, vec![WEBVG_CODE_LIMITS]);
    assert!(!path.active());
    assert!(!path.attach_pack(Box::new(open(canonical_webvg_pack_fixture(), 16))));
    assert!(path.pack().is_none());
    assert_eq!(path.status().resident_pages, 0);
}

/// WebGPU core limits pass the gate, and the limits the path requests are the § 5.2 minimums
/// when the adapter offers more.
#[test]
fn core_limits_pass_the_gate() {
    let core = wgpu::Limits::defaults();
    let report = check_webvg_limits(&core, true);
    assert!(report.limits_ok(), "{}", report.describe());
    assert_eq!(report.code(), None);

    let generous = wgpu::Limits {
        max_storage_buffers_per_shader_stage: 64,
        max_storage_buffer_binding_size: 1 << 31,
        max_buffer_size: 1 << 32,
        ..wgpu::Limits::defaults()
    };
    let asked = webvg_required_limits(generous);
    assert_eq!(asked.max_storage_buffers_per_shader_stage, WEBVG_STORAGE_BUFFERS);
    assert!(check_webvg_limits(&asked, true).limits_ok());
}

/// The backend decides `limits_ok` before any report: WebGL2 and a host with no player never
/// pass, and their names are the protocol's.
#[test]
fn webgl2_and_absent_backends_never_pass() {
    assert_eq!(WebvgBackend::Webgpu.name(), "webgpu");
    assert_eq!(WebvgBackend::Webgl2.name(), "webgl2");
    assert_eq!(WebvgBackend::Absent.name(), "absent");

    let off = WebvgPath::default().status();
    assert_eq!(off, WebvgStatus::default());
    assert!(!off.enabled);
    assert_eq!(off.backend, WebvgBackend::Absent);
    assert!(off.codes.is_empty());

    for backend in [WebvgBackend::Webgl2, WebvgBackend::Absent] {
        let mut path = WebvgPath::new(backend);
        path.set_limits(check_webvg_limits(&wgpu::Limits::defaults(), true));
        path.set_enabled(true);
        let status = path.status();
        assert_eq!(status.backend, backend);
        assert!(!status.limits_ok);
        assert_eq!(status.codes, vec![WEBVG_CODE_LIMITS]);
        assert!(!path.active());
    }

    // Leaving WebGPU drops the gate's result with the device it was made for.
    let mut path = WebvgPath::new(WebvgBackend::Webgpu);
    path.set_limits(check_webvg_limits(&wgpu::Limits::defaults(), true));
    assert!(path.limits_ok());
    path.set_backend(WebvgBackend::Webgl2);
    path.set_backend(WebvgBackend::Webgpu);
    assert!(!path.limits_ok());
}

/// V2: no web shader declares a 64-bit atomic, the software raster keeps two `atomic<u32>` words,
/// and every source binds at most the storage buffers a core device grants.
#[test]
fn web_shaders_need_no_wide_atomics_and_fit_eight_storage_buffers() {
    assert!(declares_wide_atomic("var a: array<atomic< u64 >>;"));
    assert!(declares_wide_atomic("x: atomic<i64>,"));
    assert!(!declares_wide_atomic("x: atomic<u32>, y: u64"));
    const { assert!(WEBVG_RASTER_STORAGE_BUFFERS <= WEBVG_STORAGE_BUFFERS) };
    for (name, source) in WEBVG_WEB_SHADERS {
        assert!(!declares_wide_atomic(source), "{name} declares a 64-bit atomic");
        let storage = source.matches("var<storage").count();
        assert!(
            storage <= WEBVG_RASTER_STORAGE_BUFFERS as usize,
            "{name} binds {storage} storage buffers"
        );
    }
    let software = WEBVG_WEB_SHADERS
        .iter()
        .find(|(name, _)| *name == "vis_software.wgsl")
        .expect("software raster source")
        .1;
    assert!(software.contains("atomic<u32>"));
}

/// V6: the indirect draw of the web pass has `firstInstance` 0, in the struct and in the bytes
/// the indirect buffer takes.
#[test]
fn web_indirect_draws_start_at_instance_zero() {
    let selection = WebvgSelection {
        hardware: vec![5, 9, 11],
        software: vec![3],
        wants_finer: false,
    };
    for capacity in [1, 4, 4096] {
        let list = build_draw_list(&selection, capacity);
        assert_eq!(list.args.first_instance, 0);
        assert_eq!(list.args.first_vertex, 0);
        assert_eq!(list.args.vertex_count, WEBVG_CLUSTER_VERTICES);
        assert_eq!(list.args.instance_count as usize, list.hardware.len());
        let bytes = bytemuck::bytes_of(&list.args);
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[12..16], &[0; 4]);
        // The instance a cluster belongs to is in the list entry, not in the draw.
        assert!(
            list.hardware
                .iter()
                .chain(&list.software)
                .all(|pair| pair[0] == 0)
        );
    }
    assert_eq!(WebvgDrawArgs::clusters(7).instance_count, 7);
    assert_eq!(WebvgDrawArgs::clusters(7).first_instance, 0);
    assert_eq!(WebvgDrawArgs::default().first_instance, 0);
}

/// The IDs the rasters write lead back to the pack's clusters through the frame's list.
#[test]
fn draw_list_ids_name_their_clusters() {
    let selection = WebvgSelection {
        hardware: vec![5, 9],
        software: vec![3],
        wants_finer: false,
    };
    let list = build_draw_list(&selection, 4);
    assert_eq!(list.capacity, 4);
    assert_eq!(list.hardware, vec![[0, 5], [0, 9]]);
    assert_eq!(list.software, vec![[0, 3]]);
    assert_eq!(list.dropped, 0);
    assert_eq!(list.software_byte_offset(), 4 * 2 * 8);
    assert_eq!(list.cluster_of(WebvgDrawList::hardware_id(0, 0)), Some(5));
    assert_eq!(list.cluster_of(WebvgDrawList::hardware_id(1, 123)), Some(9));
    assert_eq!(list.cluster_of(list.software_id(0, 17)), Some(3));
    assert_eq!(list.cluster_of(u32::MAX), None);
    assert_eq!(list.cluster_of(WebvgDrawList::hardware_id(3, 0)), None);
    assert_eq!(list.cluster_of(list.software_id(1, 0)), None);
    // A software ID has the top bit; its slot starts past the hardware range.
    assert_eq!(list.software_id(0, 17) >> 31, 1);
    assert_eq!((list.software_id(0, 17) >> 7) & 0x00ff_ffff, 4);
}

/// Software clusters past the software range go to the hardware raster while it has room; what
/// fits neither is counted.
#[test]
fn draw_list_spills_and_counts_what_does_not_fit() {
    let fits = build_draw_list(
        &WebvgSelection {
            hardware: vec![0],
            software: vec![1, 2, 3],
            wants_finer: false,
        },
        2,
    );
    assert_eq!(fits.software, vec![[0, 1], [0, 2]]);
    assert_eq!(fits.hardware, vec![[0, 0], [0, 3]]);
    assert_eq!(fits.dropped, 0);

    let full = build_draw_list(
        &WebvgSelection {
            hardware: vec![0, 4],
            software: vec![1, 2, 3],
            wants_finer: false,
        },
        2,
    );
    assert_eq!(full.hardware, vec![[0, 0], [0, 4]]);
    assert_eq!(full.dropped, 1);
    assert_eq!(full.args.instance_count, 2);

    let empty = build_draw_list(&WebvgSelection::default(), 0);
    assert_eq!(empty.capacity, 1);
    assert_eq!(empty.args.instance_count, 0);
    assert_eq!(empty.state[WEBVG_STATE_COUNT], 0);
}

/// The state block gives the software raster one round over every listed cluster.
#[test]
fn state_block_dispatches_every_software_cluster() {
    assert_eq!(web_software_dispatch(0), [0, 1, 1]);
    assert_eq!(web_software_dispatch(1), [1, 1, 1]);
    assert_eq!(web_software_dispatch(WEBVG_SOFTWARE_GROUP), [1, 1, 1]);
    assert_eq!(web_software_dispatch(WEBVG_SOFTWARE_GROUP + 1), [2, 1, 1]);
    let wide = WEBVG_DISPATCH_DIMENSION * WEBVG_SOFTWARE_GROUP + 1;
    assert_eq!(web_software_dispatch(wide), [WEBVG_DISPATCH_DIMENSION, 2, 1]);
    for software in [1, 40, wide] {
        let [x, y, _] = web_software_dispatch(software);
        assert!(u64::from(x) * u64::from(y) * u64::from(WEBVG_SOFTWARE_GROUP) >= u64::from(software));
    }

    let words = web_state_words(40);
    assert_eq!(words[WEBVG_STATE_DISPATCH..WEBVG_STATE_DISPATCH + 3], [3, 1, 1]);
    assert_eq!(words[WEBVG_STATE_COUNT], 40);
    assert_eq!(words[WEBVG_STATE_BASE], 0);
    assert_eq!(words[WEBVG_STATE_END], 40);

    assert_eq!(web_cluster_capacity(0), 1);
    assert_eq!(web_cluster_capacity(300), 300);
    assert_eq!(web_software_capacity(300), 300);
    assert_eq!(web_cluster_list_entries(300), 900);
}

/// The single-pass resolve binds more storage buffers than a core device grants: at eight the
/// web frame takes the storage-limits fallback.
#[test]
fn the_resolve_takes_the_storage_limits_fallback_at_eight_buffers() {
    const { assert!(WEBVG_STORAGE_BUFFERS < RESOLVE_STORAGE_BUFFERS) };
    assert_eq!(
        web_resolve_fallback(WEBVG_STORAGE_BUFFERS),
        Some(SinglePassFallback::StorageLimits)
    );
    assert_eq!(web_resolve_fallback(0), Some(SinglePassFallback::StorageLimits));
    assert_eq!(web_resolve_fallback(RESOLVE_STORAGE_BUFFERS), None);
}

/// The floor is the finest level whose pages, and every coarser level's, are all resident.
#[test]
fn residency_floor_follows_complete_levels() {
    let directory = [
        entry(0, 2, true),
        entry(1, 1, false),
        entry(2, 1, false),
        entry(3, 0, false),
        entry(4, 0, false),
    ];
    let floor = |resident: &[u32]| residency_floor(&directory, 3, |page| resident.contains(&page));
    assert_eq!(floor(&[]), None);
    assert_eq!(floor(&[1, 2, 3, 4]), None);
    assert_eq!(floor(&[0]), Some(2));
    assert_eq!(floor(&[0, 1]), Some(2));
    assert_eq!(floor(&[0, 1, 2]), Some(1));
    assert_eq!(floor(&[0, 1, 2, 3]), Some(1));
    assert_eq!(floor(&[0, 1, 2, 3, 4]), Some(0));
    // A complete finer level does not count under an incomplete coarser one.
    assert_eq!(floor(&[0, 3, 4]), Some(2));

    // A top level with pages beside the root pages: roots alone give the level count.
    let split = [entry(0, 1, true), entry(1, 1, false), entry(2, 0, false)];
    let floor = |resident: &[u32]| residency_floor(&split, 2, |page| resident.contains(&page));
    assert_eq!(floor(&[0]), Some(2));
    assert_eq!(floor(&[0, 1]), Some(1));
    assert_eq!(floor(&[0, 1, 2]), Some(0));
}

/// With everything resident the selection is the screen-space cut: fine clusters near, the root
/// far or under a loose threshold.
#[test]
fn selection_cuts_by_projected_error() {
    let dag = two_level_dag();
    let instance = WebvgInstance::default();

    let near = select_clusters(&dag, 0, &instance, &axis_view(5.0, 1.0, 64.0));
    assert_eq!(near.hardware, vec![0, 1]);
    assert!(near.software.is_empty());
    assert!(!near.wants_finer);

    let loose = select_clusters(&dag, 0, &instance, &axis_view(5.0, 100.0, 64.0));
    assert_eq!(drawn(&loose), vec![2]);
    assert!(!loose.wants_finer);

    // Far away the root is fine enough, and small enough for the software raster.
    let far = select_clusters(&dag, 0, &instance, &axis_view(500.0, 1.0, 64.0));
    assert_eq!(far.software, vec![2]);
    assert!(far.hardware.is_empty());
    let far_hardware = select_clusters(&dag, 0, &instance, &axis_view(500.0, 1.0, 0.0));
    assert_eq!(far_hardware.hardware, vec![2]);
    assert!(far_hardware.software.is_empty());

    // Scale grows the error and the spheres with the object.
    let fits = select_clusters(&dag, 0, &instance, &axis_view(5.0, 30.0, 64.0));
    assert_eq!(drawn(&fits), vec![2]);
    let scaled = WebvgInstance {
        model: Mat4::from_scale(Vec3::splat(2.0)).to_cols_array_2d(),
        scale: 2.0,
    };
    let grown = select_clusters(&dag, 0, &scaled, &axis_view(5.0, 30.0, 64.0));
    assert_eq!(drawn(&grown), vec![0, 1]);

    // Behind the eye nothing is drawn.
    let behind = WebvgInstance {
        model: Mat4::from_translation(Vec3::new(0.0, 0.0, 50.0)).to_cols_array_2d(),
        scale: 1.0,
    };
    let culled = select_clusters(&dag, 0, &behind, &axis_view(5.0, 1.0, 64.0));
    assert!(drawn(&culled).is_empty());
}

/// Above level 0 the floor holds the cut: the floor's clusters are drawn where the view wants
/// finer ones, finer records are not read, and the frame says it wants more.
#[test]
fn selection_holds_the_cut_at_the_residency_floor() {
    let dag = three_level_dag();
    let instance = WebvgInstance::default();
    let records = || dag.iter().map(|(_, record)| record);
    assert_eq!(floor_error(records(), 0), f32::NEG_INFINITY);
    assert_eq!(floor_error(records(), 1), 0.05);
    assert_eq!(floor_error(records(), 2), 0.2);
    assert!(in_floor_set(&dag[3].1, 0) && in_floor_set(&dag[3].1, 3));
    assert!(in_floor_set(&dag[2].1, 1) && !in_floor_set(&dag[2].1, 2));

    let tight = axis_view(5.0, 1.0, 64.0);
    let all = select_clusters(&dag, 0, &instance, &tight);
    assert_eq!(drawn(&all), vec![0, 1]);
    assert!(!all.wants_finer);

    let middle = select_clusters(&dag, 1, &instance, &tight);
    assert_eq!(drawn(&middle), vec![2]);
    assert!(middle.wants_finer);

    let roots = select_clusters(&dag, 2, &instance, &tight);
    assert_eq!(drawn(&roots), vec![3]);
    assert!(roots.wants_finer);

    // A floor above the level the view wants changes nothing and asks for nothing.
    let medium = select_clusters(&dag, 1, &instance, &axis_view(5.0, 20.0, 64.0));
    assert_eq!(drawn(&medium), vec![2]);
    assert!(!medium.wants_finer);
    let loose = select_clusters(&dag, 1, &instance, &axis_view(5.0, 100.0, 64.0));
    assert_eq!(drawn(&loose), vec![3]);
    assert!(!loose.wants_finer);

    // The same cut whether the finer records are in the table or not.
    let without_leaves = select_clusters(&dag[2..], 1, &instance, &tight);
    assert_eq!(drawn(&without_leaves), vec![2]);
}

/// A decoded page laid out for the arena is `decoded_bytes` long, and relocation moves every
/// offset by the page's first arena word.
#[test]
fn arena_pages_relocate_to_their_arena_offset() {
    let pack = decode_webvg_pack(&canonical_webvg_pack_fixture()).expect("decode fixture");
    let page = &pack.pages[0];
    let words = arena_page_words(page).expect("lay out");
    assert_eq!(words.len() * 4, pack.directory[0].decoded_bytes as usize);
    let clusters = page.meshlets.len() as u32;

    let mut in_place = words.clone();
    let local = relocate_arena_page(&mut in_place, clusters, 0).expect("relocate by 0");
    assert_eq!(in_place, words);
    let mut moved_words = words.clone();
    let moved = relocate_arena_page(&mut moved_words, clusters, 1024).expect("relocate by 1024");
    assert_eq!(moved.len(), local.len());
    for (before, after) in local.iter().zip(&moved) {
        assert_eq!(after.vertex_offset, before.vertex_offset + 1024);
        assert_eq!(after.triangle_offset, before.triangle_offset + 1024);
        assert_eq!(after.bounds, before.bounds);
        // Each vertex list entry leads to its record's position, counted from the arena's start.
        for local_vertex in 0..before.vertex_count {
            let list_word = (before.vertex_offset + local_vertex) as usize;
            let record = moved_words[list_word] - 1024;
            assert_eq!(record, words[list_word]);
            let position = [0, 1, 2].map(|axis| f32::from_bits(words[record as usize + axis]));
            assert!(page.positions.contains(&position));
        }
    }

    assert_eq!(vertex_attribute_word([0x12, 0x34], 0xff), 0x003f_3412);
    let mut overflowing = words.clone();
    assert!(relocate_arena_page(&mut overflowing, clusters, u32::MAX).is_err());
    assert!(relocate_arena_page(&mut [0; 8], 1, 0).is_err());
}

/// V3 at the resource: a streamed pack shows in the status, and switching off reports
/// `enabled: false` and `resident_pages: 0`.
#[test]
fn switching_off_drops_the_pack() {
    let mut session = open(canonical_webvg_pack_fixture(), 16);
    let view = top_view([0.5, 0.0, 0.5], 3.0, 1.0, 0.0);
    let instance = WebvgInstance::default();
    assert_eq!(session.floor(), None);
    assert!(drawn(&session.select(&instance, &view)).is_empty());

    assert_eq!(session.request_first_view().expect("first view"), 1);
    assert_eq!(session.pending_pages(), 1);
    let mut arena = CpuArena::of(&session);
    let uploads = session.step().expect("decode turn");
    assert_eq!(uploads.len(), 1);
    assert_eq!(
        uploads[0].words.len() * 4,
        session.directory()[0].decoded_bytes as usize
    );
    assert!(
        uploads[0]
            .byte_offset
            .is_multiple_of(u64::from(WEBVG_ARENA_SLOT_BYTES))
    );
    arena.apply(&uploads[0]);
    assert_eq!(session.pending_pages(), 0);
    assert_eq!(session.floor(), Some(0));
    assert_eq!(session.last_error(), None);
    assert_eq!(session.resident_clusters().len(), 1);
    assert_eq!(session.cluster_capacity(), 1);
    // Asking again fetches nothing: the page is resident.
    assert_eq!(session.request_first_view().expect("first view again"), 0);
    assert_eq!(session.refine().expect("refine"), 0);

    let selection = session.select(&instance, &view);
    assert_eq!(drawn(&selection), vec![0]);
    assert!(!selection.wants_finer);
    assert!(
        close(arena.area(&selection), 1.0, 1e-3),
        "area {}",
        arena.area(&selection)
    );

    let mut path = WebvgPath::new(WebvgBackend::Webgpu);
    path.set_limits(check_webvg_limits(&wgpu::Limits::defaults(), true));
    // Off is the default, and a path that is off takes no pack.
    assert!(!path.status().enabled);
    assert!(!path.attach_pack(Box::new(open(canonical_webvg_pack_fixture(), 16))));
    assert!(!path.set_enabled(true));
    assert!(path.attach_pack(Box::new(session)));
    let on = path.status();
    assert!(on.enabled && on.limits_ok);
    assert_eq!(on.backend, WebvgBackend::Webgpu);
    assert_eq!(on.resident_pages, 1);
    assert_eq!(on.arena_bytes, 16 * u64::from(WEBVG_ARENA_SLOT_BYTES));
    assert!(!on.codes.contains(&WEBVG_CODE_LIMITS));

    assert!(path.set_enabled(false));
    let off = path.status();
    assert!(!off.enabled);
    assert_eq!(off.resident_pages, 0);
    assert_eq!(off.arena_bytes, 0);
    assert!(off.codes.is_empty());
    assert!(path.pack().is_none());
    // Switching on again starts with no pack.
    path.set_enabled(true);
    assert_eq!(path.status().resident_pages, 0);
}

/// A cooked multi-level pack streams coarse to fine. The first view draws the whole surface from
/// the root pages; with every page resident the selection is the native reference cut
/// ([`LodView::selects`]) and the finest cut is the source mesh.
#[test]
fn a_streamed_pack_draws_the_reference_cut() {
    let (pack, source_area) = cooked_pack(64);
    let mut session = open(pack, 8192);
    assert!(
        session.header().lod_band_count >= 2,
        "the grid must cook to several levels"
    );
    let mut arena = CpuArena::of(&session);
    let instance = WebvgInstance::default();

    assert!(session.request_first_view().expect("first view") >= 1);
    drain(&mut session, &mut arena);
    let first_floor = session.floor().expect("root pages resident");
    assert!(first_floor >= 1);
    let coarse = session.select(&instance, &grid_view(1e-6));
    assert!(coarse.wants_finer);
    assert!(
        close(arena.area(&coarse), source_area, 0.15),
        "first view area {} of {source_area}",
        arena.area(&coarse)
    );

    stream_all(&mut session, &mut arena);
    assert_eq!(session.floor(), Some(0));
    assert_eq!(session.pending_pages(), 0);
    assert_eq!(session.last_error(), None);
    assert_eq!(session.arena_stats().resident_pages, session.header().page_count);
    assert_eq!(
        session.resident_clusters().len() as u32,
        session.header().cluster_count
    );
    assert!(!session.session_codes().contains(&WEBVG_CODE_ARENA_EXHAUSTED));
    assert_eq!(session.refine().expect("refine at level 0"), 0);

    let fine = session.select(&instance, &grid_view(1e-6));
    assert!(!fine.wants_finer);
    assert!(
        close(arena.area(&fine), source_area, 0.01),
        "finest area {} of {source_area}",
        arena.area(&fine)
    );
    let roots = session.select(&instance, &grid_view(1e9));
    assert!(!drawn(&roots).is_empty());
    assert!(
        drawn(&roots)
            .iter()
            .all(|&cluster| arena.table[cluster as usize].parent_error >= WEBVG_ROOT_ERROR)
    );
    assert!(close(arena.area(&roots), source_area, 0.15));
    assert!(arena.triangles(&roots) < arena.triangles(&fine));

    for threshold_px in [0.05, 0.5, 2.0, 8.0] {
        let view = grid_view(threshold_px);
        let reference_view = LodView {
            eye: view.eye,
            pixels_per_unit: view.focal_px,
            threshold_px,
            near: view.near,
        };
        let mut reference: Vec<u32> = session
            .resident_clusters()
            .iter()
            .filter(|(_, record)| reference_view.selects(record))
            .map(|(index, _)| *index)
            .collect();
        reference.sort_unstable();
        let selection = session.select(&instance, &view);
        assert_eq!(drawn(&selection), reference, "cut at {threshold_px} px");
        assert!(!selection.wants_finer);
        assert!(close(arena.area(&selection), source_area, 0.15));
        // The lists the passes read name the same clusters.
        let list = build_draw_list(&selection, session.cluster_capacity());
        assert_eq!(list.dropped, 0);
        assert_eq!(list.args.first_instance, 0);
        assert_eq!(list.hardware.len() + list.software.len(), reference.len());
    }
}

/// An arena one slot short of the whole pack stops above level 0: the level that does not fit is
/// not fetched, `webvg_arena_exhausted` is reported, and the frame draws the coarser cut.
#[test]
fn a_full_arena_keeps_the_coarser_cut() {
    let (pack, source_area) = cooked_pack(64);
    let total_slots: u32 = open(pack.clone(), 1)
        .directory()
        .iter()
        .map(|entry| slots_for_decoded_bytes(entry.decoded_bytes))
        .sum();
    let mut session = open(pack, total_slots - 1);
    let mut arena = CpuArena::of(&session);
    stream_all(&mut session, &mut arena);

    assert_eq!(session.floor(), Some(1));
    assert_eq!(session.pending_pages(), 0);
    assert!(session.session_codes().contains(&WEBVG_CODE_ARENA_EXHAUSTED));
    let fetched = session.pipeline().client().source().recorded_ranges().len();
    assert_eq!(session.refine().expect("refine with a full arena"), 0);
    assert_eq!(session.refine().expect("refine again"), 0);
    assert_eq!(
        session.pipeline().client().source().recorded_ranges().len(),
        fetched,
        "a level that does not fit is not fetched again"
    );

    let selection = session.select(&WebvgInstance::default(), &grid_view(1e-6));
    assert!(selection.wants_finer);
    assert!(!drawn(&selection).is_empty());
    for cluster in drawn(&selection) {
        let record = &arena.table[cluster as usize];
        assert!(record.level >= 1 || record.parent_error >= WEBVG_ROOT_ERROR);
    }
    assert!(
        close(arena.area(&selection), source_area, 0.15),
        "floor 1 area {} of {source_area}",
        arena.area(&selection)
    );

    let mut path = WebvgPath::new(WebvgBackend::Webgpu);
    path.set_limits(check_webvg_limits(&wgpu::Limits::defaults(), true));
    path.set_enabled(true);
    assert!(path.attach_pack(Box::new(session)));
    assert!(path.status().codes.contains(&WEBVG_CODE_ARENA_EXHAUSTED));
}
