// SPDX-License-Identifier: MPL-2.0
//! Terrain scatter in the HLOD cook (ADR-3253, spec 78 § 11.6): a synthetic forest (no external
//! assets) on a 4 x 4-cell world, one cell with an authored mesh and the rest scatter only.

use super::scatter::{StreamScatter, WorldSoup, gather};
use super::*;
use regia_core::glam::Vec3;
use regia_core::id::Guid;
use regia_render::visbuffer::VoxelFarProxy;
use regia_terrain::scatter::{ScatterClass, ScatterMeshRef, ScatterSet};
use regia_test_utils::unique_temp_dir;
use regia_world::hlod_voxels::{HlodVoxels, hlod_voxels_id};

const TREE: &str = "trees/oak.gltf";

fn lvl() -> LevelId {
    LevelId(Guid::from_u128(0x3253))
}

fn registry() -> TypeRegistry {
    let mut registry = TypeRegistry::default();
    register_cook_types(&mut registry);
    registry
}

/// A tree of about 300 triangles, pivot at the base: a 4 m trunk and a 2.5 m crown at 5.5 m.
pub(super) fn tree() -> MeshSoup {
    let (trunk, trunk_indices) = regia_render::primitives::box_mesh([0.3, 2.0, 0.3]);
    let (crown, crown_indices) = regia_render::uv_sphere(2.5, 12, 8);
    let mut out = MeshSoup::default();
    for (vertices, indices, lift, color) in [
        (trunk, trunk_indices, 2.0, [0.25, 0.16, 0.08, 1.0]),
        (crown, crown_indices, 5.5, [0.12, 0.3, 0.08, 1.0]),
    ] {
        let base = out.positions.len() as u32;
        for v in &vertices {
            out.positions
                .push([v.position[0], v.position[1] + lift, v.position[2]]);
            out.normals.push(v.normal);
            out.uvs.push(v.uv);
            out.colors.push(color);
        }
        out.indices.extend(indices.iter().map(|i| i + base));
    }
    out
}

/// A forest over a 400 m terrain whose corner is at the world origin (cells 0..=3 on both axes at
/// 100 m), on a gentle slope; `density` trees per 20 m class cell.
pub(super) fn forest(density: f32) -> StreamScatter {
    let n = 33u32;
    let heights = (0..n * n).map(|i| (i % n) as f32 * 0.25).collect();
    let map = regia_terrain::TerrainMap::from_heights(n, n, heights, 400.0, 1.0, 0.0).expect("map");
    let set = ScatterSet {
        seed: 77,
        classes: vec![ScatterClass {
            name: "trees".into(),
            meshes: vec![ScatterMeshRef {
                mesh: TREE.into(),
                weight: 1.0,
                min_scale: 0.9,
                max_scale: 1.3,
                scale_bias: 1.0,
            }],
            cell_size: 20.0,
            density,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut scatter = StreamScatter::from_cooked(&set.to_cooked().expect("cooked set"), map).expect("set");
    scatter.origin = [200.0, 0.0, 200.0];
    scatter
}

/// The cook's assets: the tree mesh by path, and the given scatter.
pub(super) struct Forest(pub(super) Vec<StreamScatter>);

impl StreamAssets for Forest {
    fn cost(&self, _id: AssetId) -> Option<AssetCost> {
        None
    }

    fn mesh(&self, path: &str) -> Option<MeshSoup> {
        (path == TREE).then(tree)
    }

    fn scatter(&self) -> &[StreamScatter] {
        &self.0
    }
}

/// A streamed level with HLOD on and one cube in cell (0, 0): every other cell is scatter only.
pub(super) fn level() -> SceneFile {
    let text = "(format_version: 1, entities: [(guid: \"00000000-0000-0000-0000-000000000001\", name: \"rock\", \
                components: { \"regia_scene::transform::Transform\": (translation: (50.0, 0.0, 50.0)), \
                \"regia_render::runtime::MeshSource\": (mesh: \"builtin:cube\", material: \"\") })], resources: { \
                \"regia_scene::streaming::LevelStreaming\": (enabled: true, cell_size_m: 100.0, load_radius_m: \
                250.0, unload_radius_m: 300.0) })";
    SceneFile::from_ron_str(text).expect("level")
}

fn cook(assets: &dyn StreamAssets, dir: &Path) -> StreamCookOutput {
    cook_streamed_level(
        lvl(),
        &level(),
        &registry(),
        assets,
        Some(dir),
        "maps/forest.level.ron",
    )
    .expect("cook")
    .expect("streamed")
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .expect("dir")
        .filter_map(Result::ok)
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).expect("file"),
            )
        })
        .collect()
}

fn read<T>(dir: &Path, id: AssetId, decode: impl FnOnce(&[u8]) -> T) -> T {
    decode(&std::fs::read(dir.join(cooked_file_name(id))).expect("cooked file"))
}

#[test]
fn a_cell_with_scatter_and_no_meshes_gets_a_non_empty_voxel_proxy() {
    let dir = unique_temp_dir("hlod_scatter_voxels");
    let output = cook(&Forest(vec![forest(2.0)]), &dir);
    let index = read(&dir, world_index_id(lvl()), |b| {
        WorldIndex::from_bytes(b, lvl()).expect("index")
    });
    let hlod = index.hlod.as_ref().expect("hlod");
    let tree = hlod.tree(&index.settings.grid().expect("grid")).expect("tree");
    // Only cell (0, 0) has a record; all 16 cells are leaves of the tree.
    assert_eq!(index.cells.len(), 1);
    assert_eq!(hlod.proxies.len(), 16);
    let table = read(&dir, hlod_voxels_id(lvl()), |b| {
        HlodVoxels::from_bytes(b, lvl()).expect("table")
    });
    assert_eq!(
        table.count(),
        tree.nodes().len(),
        "every node has scatter under it"
    );
    assert_eq!(output.report.voxel_proxies, tree.nodes().len());
    assert!(
        output.report.scatter_instances > 16 * 20,
        "{}",
        output.report.scatter_instances
    );
    let leaf = tree.leaf_for(CellCoord::new(2, 2)).expect("leaf") as usize;
    assert_eq!(
        hlod.node_proxies[leaf], None,
        "a scatter-only cell has no mesh proxy"
    );
    let node = table.node(leaf).expect("voxel proxy");
    assert!(node.instances > 20 && node.voxels > 0, "{node:?}");
    let proxy = read(&dir, node.proxy, |b| {
        VoxelFarProxy::from_cooked_file(b).expect("proxy")
    });
    assert_eq!(proxy.voxel_count(0), node.voxels as usize);
    assert!(regia_render::hlod_voxel_mesh(&proxy).is_some_and(|m| !m.indices.is_empty()));
    // The leaf's height range covers its trees (crowns top out near 8 m times the scale).
    let cell = hlod
        .proxies
        .iter()
        .find(|p| p.cell == CellCoord::new(2, 2))
        .expect("leaf input");
    assert!(cell.max_y > 7.0 && cell.min_y < 30.0, "{cell:?}");
    // Coarser nodes have coarser voxels.
    let root = tree.roots()[0] as usize;
    let root_node = table.node(root).expect("root voxels");
    assert!(
        root_node.voxel_size_m > node.voxel_size_m,
        "{root_node:?} vs {node:?}"
    );
    assert_eq!(root_node.instances as u64, output.report.scatter_instances);
    assert!(
        output
            .manifest
            .iter()
            .any(|m| m.path == "maps/forest.level.ron#hlod_voxels")
    );
}

#[test]
fn cooking_a_forest_twice_gives_identical_bytes() {
    let (a, b) = (
        unique_temp_dir("hlod_scatter_a"),
        unique_temp_dir("hlod_scatter_b"),
    );
    let first = cook(&Forest(vec![forest(2.0)]), &a);
    cook(&Forest(vec![forest(2.0)]), &b);
    assert_eq!(files(&a), files(&b));
    // A recook into the same cache writes nothing.
    let before = files(&a);
    let again = cook(&Forest(vec![forest(2.0)]), &a);
    assert_eq!(files(&a), before);
    assert_eq!(again.manifest, first.manifest);
    assert_eq!(
        (
            again.report.voxel_proxies,
            again.report.voxel_bytes,
            again.report.scatter_instances
        ),
        (
            first.report.voxel_proxies,
            first.report.voxel_bytes,
            first.report.scatter_instances
        )
    );
}

/// A recook that leaves no node with voxels removes the voxel table an earlier cook wrote into the
/// same cache: the runtime probes the table by the level's id (`open_streamed_level`), so a stale
/// one would draw the old forest over the new tree. The recook's files match a fresh cook's,
/// apart from the old per-node proxies, which nothing names any more.
#[test]
fn a_recook_without_scatter_removes_the_stale_voxel_table() {
    let (dir, fresh) = (
        unique_temp_dir("hlod_scatter_stale"),
        unique_temp_dir("hlod_scatter_stale_fresh"),
    );
    let table = cooked_file_name(hlod_voxels_id(lvl()));
    cook(&Forest(vec![forest(2.0)]), &dir);
    assert!(
        files(&dir).contains_key(&table),
        "the forest cook writes the table"
    );
    let recook = cook(&Forest(Vec::new()), &dir);
    assert!(
        !files(&dir).contains_key(&table),
        "the stale table is gone after a recook without scatter"
    );
    assert_eq!(recook.report.voxel_proxies, 0);
    // A recook without a table to remove is fine too.
    cook(&Forest(Vec::new()), &dir);
    cook(&Forest(Vec::new()), &fresh);
    let recooked = files(&dir);
    for (name, bytes) in files(&fresh) {
        assert_eq!(recooked.get(&name), Some(&bytes), "{name}");
    }
}

/// ADR-8860: removing a stale voxel table is a change like a write, so the
/// old world index goes first. A cache that matches this cook apart from a leftover table: a cook
/// stopped right after that removal (the `cook_partition` test hook) leaves no index, and the
/// complete recook writes it again.
#[test]
fn removing_a_stale_voxel_table_drops_the_old_index_first() {
    let dir = unique_temp_dir("hlod_scatter_stale_index");
    cook(&(), &dir);
    let index = dir.join(cooked_file_name(world_index_id(lvl())));
    let table = dir.join(cooked_file_name(hlod_voxels_id(lvl())));
    assert!(index.is_file() && !table.exists());
    std::fs::write(&table, b"a table an earlier cook left").expect("stale table");
    let writes = test_hooks::file_writes();
    test_hooks::stop_after_writes(Some(1));
    let stopped = cook_streamed_level(
        lvl(),
        &level(),
        &registry(),
        &(),
        Some(&dir),
        "maps/forest.level.ron",
    );
    test_hooks::stop_after_writes(None);
    assert!(
        stopped.is_err(),
        "the stale table's removal is the cook's one change, and the hook stops after it"
    );
    assert_eq!(test_hooks::file_writes() - writes, 1);
    assert!(!table.exists(), "the stale table is gone");
    assert!(
        !index.exists(),
        "the old index was removed before the first change"
    );
    cook(&(), &dir);
    assert!(index.is_file(), "the complete recook writes the index again");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_world_without_scatter_cooks_exactly_as_with_no_scatter_support() {
    let (a, b, c) = (
        unique_temp_dir("hlod_noscatter_a"),
        unique_temp_dir("hlod_noscatter_b"),
        unique_temp_dir("hlod_noscatter_c"),
    );
    let plain = cook(&(), &a);
    let empty = cook(&Forest(Vec::new()), &b);
    // A scatter whose every candidate is thinned out places nothing.
    let mut bare = forest(2.0);
    bare.set.classes[0].density = 0.0;
    let thinned = cook(&Forest(vec![bare]), &c);
    assert_eq!(files(&a), files(&b));
    assert_eq!(files(&a), files(&c));
    assert_eq!(plain.manifest, empty.manifest);
    assert_eq!(plain.manifest, thinned.manifest);
    assert!(!files(&a).contains_key(&cooked_file_name(hlod_voxels_id(lvl()))));
    assert_eq!(plain.report.voxel_proxies, 0);
    // The pinned hash of this cook as the base wrote it (before ADR-3253): measured on the
    // base tree (044ead045) and this branch, identical on both. It pins that ADR-3253 did
    // not change any byte a world without scatter cooks. The cook is compared at cooked scene
    // version 1 and cooked mesh version 3, which is what the pin was measured at (ADR-15140,
    // ADR-16983, ADR-16822).
    super::atlas_tests::rewrite_at_cooked_scene_v1(&a, lvl());
    super::atlas_tests::rewrite_meshes_at_v3(&a);
    let mut hasher = blake3::Hasher::new();
    for (name, bytes) in files(&a) {
        hasher.update(name.as_bytes());
        hasher.update(&bytes);
    }
    let hash = hasher.finalize().to_hex();
    eprintln!("no-scatter cook hash: {hash}");
    assert_eq!(
        hash.as_str(),
        "4837211cc60b17621e8e9ddae862711107b41f8162f1c73b779393b422d73f42"
    );
}

#[test]
fn instances_land_in_the_cell_of_their_ground_point_and_stand_on_the_terrain() {
    let scatter = vec![forest(2.0)];
    let grid = regia_scene::stream_grid::StreamGrid::new(100.0).expect("grid");
    let cells = gather(&scatter, 32, &grid, &|path| (path == TREE).then(tree));
    assert!(cells.warnings.is_empty(), "{:?}", cells.warnings);
    assert_eq!(cells.cells.len(), 16);
    for (coord, cell) in &cells.cells {
        let lo = [coord.x as f64 * 100.0, coord.z as f64 * 100.0];
        // Every trunk base (the lowest vertices) is inside the cell or within a crown of it.
        for p in &cell.soup.positions {
            assert!(p[0] > lo[0] - 5.0 && p[0] < lo[0] + 105.0, "{coord}: {p:?}");
            assert!(p[2] > lo[1] - 5.0 && p[2] < lo[1] + 105.0, "{coord}: {p:?}");
        }
        // The terrain rises 0.25 m per sample (12.5 m apart) along x: trees follow it.
        let ground = (lo[0] + 50.0) / 12.5 * 0.25;
        assert!(
            cell.min_y > ground - 4.0 && cell.min_y < ground + 2.5,
            "{coord}: {}",
            cell.min_y
        );
        assert_eq!(cell.soup.positions.len(), cell.soup.colors.len());
        assert_eq!(cell.soup.positions.len(), cell.soup.uvs.len());
    }
    // An unknown mesh is a warning, not a failure.
    let none = gather(&scatter, 32, &grid, &|_| None);
    assert!(none.cells.is_empty());
    assert_eq!(none.warnings[0].code, "stream_hlod_scatter_mesh");
}

/// Instances whose ground point is outside the addressable cell range
/// (a mis-authored origin) are counted and reported, not dropped in silence.
#[test]
fn instances_outside_the_cell_range_are_reported() {
    let mut far = forest(2.0);
    far.origin = [1.0e22, 0.0, 1.0e22];
    let grid = regia_scene::stream_grid::StreamGrid::new(100.0).expect("grid");
    let cells = gather(&[far], 32, &grid, &|path| (path == TREE).then(tree));
    assert!(cells.cells.is_empty());
    let warning = cells
        .warnings
        .iter()
        .find(|w| w.code == "stream_hlod_scatter_failed")
        .unwrap_or_else(|| panic!("no warning for the dropped instances: {:?}", cells.warnings));
    assert!(
        warning.message.contains("outside the cell range"),
        "{}",
        warning.message
    );
}

/// The coverage a soup leaves on a fixed far view: an unlit red draw against the empty frame,
/// lavapipe readback.
fn coverage(
    device: &regia_render::RenderDevice,
    mesh: Option<(Vec<regia_render::LabVertex>, Vec<u32>)>,
) -> Vec<bool> {
    use regia_render::{DirectionalLightUniform, LabMaterial, LabMesh, LabScene};
    let mut meshes = vec![LabMesh {
        // A speck far behind the camera keeps the mesh list non-empty.
        vertices: vec![
            regia_render::LabVertex {
                position: [0.0, -500.0, 900.0],
                normal: [0.0, 1.0, 0.0],
                uv: [0.0; 2],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            };
            3
        ],
        indices: vec![0, 1, 2],
        material: 0,
        ..LabMesh::unskinned()
    }];
    if let Some((vertices, indices)) = mesh {
        meshes.push(LabMesh {
            vertices,
            indices,
            material: 0,
            ..LabMesh::unskinned()
        });
    }
    let scene = LabScene {
        width: COVERAGE_W,
        height: COVERAGE_H,
        // 450 m from the cell center, 30 degrees above it.
        eye: [250.0, 225.0 + 6.0, 250.0 + 390.0],
        target: [250.0, 6.0, 250.0],
        fov_y: 20.0_f32.to_radians(),
        near: 1.0,
        far: 2000.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: false,
        exposure_ev: 14.8,
        ambient_lux: 0.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new([0.0, -1.0, 0.0], [1.0; 3], 0.0),
        local_lights: vec![],
        materials: vec![LabMaterial {
            base_color: [1.0, 0.0, 0.0, 1.0],
            unlit: true,
            ..LabMaterial::default()
        }],
        meshes,
    };
    let frame = regia_render::render_lab_scene(device, &scene).expect("render");
    let empty = coverage_reference(device, &scene);
    frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(empty.as_chunks::<4>().0)
        .map(|(a, b)| (0..3).any(|k| a[k].abs_diff(b[k]) > 24))
        .collect()
}

fn coverage_reference(device: &regia_render::RenderDevice, scene: &regia_render::LabScene) -> Vec<u8> {
    let mut empty = scene.clone();
    empty.meshes.truncate(1);
    regia_render::render_lab_scene(device, &empty)
        .expect("render")
        .pixels
}

const COVERAGE_W: u32 = 256;
const COVERAGE_H: u32 = 160;

fn lab_vertices(soup: &WorldSoup) -> (Vec<regia_render::LabVertex>, Vec<u32>) {
    let vertices = soup
        .positions
        .iter()
        .zip(&soup.normals)
        .map(|(p, n)| regia_render::LabVertex {
            position: [p[0] as f32, p[1] as f32, p[2] as f32],
            normal: *n,
            uv: [0.0; 2],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: [1.0; 4],
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect();
    (vertices, soup.indices.clone())
}

/// Pixels of `a` with no pixel of `b` within `bound` (Chebyshev).
fn outside(a: &[bool], b: &[bool], bound: i32) -> usize {
    let (w, h) = (COVERAGE_W as i32, COVERAGE_H as i32);
    let at = |x: i32, y: i32| x >= 0 && y >= 0 && x < w && y < h && b[(y * w + x) as usize];
    (0..h)
        .flat_map(|y| (0..w).map(move |x| (x, y)))
        .filter(|&(x, y)| a[(y * w + x) as usize])
        .filter(|&(x, y)| !(-bound..=bound).any(|dy| (-bound..=bound).any(|dx| at(x + dx, y + dy))))
        .count()
}

/// The far view of cell (2, 2): its voxel proxy covers the screen its trees cover, within a stated
/// bound. The proxy's boxes enclose the surface, so every tree pixel is a proxy pixel within one
/// pixel (rasterization), and every proxy pixel lies within a voxel diagonal of a tree pixel
/// (`VOXEL_DIAGONAL_PX`, the diagonal of a 100 m / 32 voxel at 450 m is about 4.6 px here). The
/// covered area is at least the trees' and at most the trees' grown by one voxel edge
/// (`VOXEL_EDGE_PX`, about 3.4 px here): a box touches the surface in its voxel on every face, so
/// it reaches at most one voxel edge past it. Measured on lavapipe: 1178 tree pixels, 2025 proxy
/// pixels (1.72 times; sparse crowns are mostly silhouette, so the edge growth dominates).
#[test]
fn a_voxel_proxy_covers_the_far_view_its_trees_cover() {
    const VOXEL_DIAGONAL_PX: i32 = 5;
    const VOXEL_EDGE_PX: i32 = 4;
    let device = match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip hlod scatter coverage: {err}");
            return;
        }
    };
    let scatter = vec![forest(2.0)];
    let grid = regia_scene::stream_grid::StreamGrid::new(100.0).expect("grid");
    let cells = gather(&scatter, 32, &grid, &|path| (path == TREE).then(tree));
    let cell = &cells.cells[&CellCoord::new(2, 2)];
    let proxy = super::scatter::voxelize("test", &cell.soup, [0.0; 3], None, 32).expect("voxelize");
    let mesh = regia_render::hlod_voxel_mesh(&proxy).expect("surface");
    let full = coverage(&device, Some(lab_vertices(&cell.soup)));
    let voxels = coverage(&device, Some((mesh.vertices, mesh.indices)));
    let (full_px, voxel_px) = (
        full.iter().filter(|c| **c).count(),
        voxels.iter().filter(|c| **c).count(),
    );
    let ratio = voxel_px as f32 / full_px.max(1) as f32;
    let (missed, stray) = (
        outside(&full, &voxels, 1),
        outside(&voxels, &full, VOXEL_DIAGONAL_PX),
    );
    eprintln!(
        "hlod scatter coverage: trees {full_px} px, voxels {voxel_px} px (ratio {ratio:.3}), tree pixels \
         uncovered {missed}, voxel pixels past the bound {stray}"
    );
    assert!(full_px > 200, "the trees are on screen ({full_px} px)");
    assert_eq!(missed, 0, "the proxy covers every tree pixel");
    assert_eq!(stray, 0, "no proxy pixel lies past a voxel diagonal of the trees");
    // The trees' mask grown by one voxel edge: every pixel within `VOXEL_EDGE_PX` of a tree pixel.
    let everywhere = vec![true; full.len()];
    let grown = full.len() - outside(&everywhere, &full, VOXEL_EDGE_PX);
    eprintln!("hlod scatter coverage: trees grown by one voxel edge {grown} px");
    assert!(voxel_px >= full_px, "the proxy covers at least the trees' area");
    assert!(
        voxel_px <= grown,
        "coverage {voxel_px} px past the one-edge growth {grown} px"
    );
}

/// The 8 x 8-cell generated forest of `docs/benchmark-scenes.md` (§ HLOD scatter voxel proxies):
/// 128 m cells over a 1024 m terrain, two tree sizes, no external assets. Prints the cook-size and
/// draw table; timings are printed, never asserted. Run:
/// `cargo test -p regia_asset_pipeline --release --lib hlod_scatter_bench -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark: prints the table in docs/benchmark-scenes.md"]
fn hlod_scatter_bench() {
    let n = 65u32;
    let heights = (0..n * n)
        .map(|i| {
            let (x, z) = ((i % n) as f32, (i / n) as f32);
            (x * 0.21).sin() * 6.0 + (z * 0.17).cos() * 5.0
        })
        .collect();
    let map = regia_terrain::TerrainMap::from_heights(n, n, heights, 1024.0, 1.0, 0.0).expect("map");
    let class = |name: &str, density: f32, scale: (f32, f32)| ScatterClass {
        name: name.into(),
        meshes: vec![ScatterMeshRef {
            mesh: TREE.into(),
            weight: 1.0,
            min_scale: scale.0,
            max_scale: scale.1,
            scale_bias: 1.0,
        }],
        cell_size: 16.0,
        density,
        noise_scale: 90.0,
        noise_amount: 0.6,
        ..ScatterClass::default()
    };
    let set = ScatterSet {
        seed: 2026,
        classes: vec![class("oaks", 1.5, (0.9, 1.4)), class("saplings", 1.0, (0.4, 0.7))],
        ..ScatterSet::default()
    };
    let mut forest = StreamScatter::from_cooked(&set.to_cooked().expect("set"), map).expect("forest");
    forest.origin = [512.0, 0.0, 512.0];
    let text = "(format_version: 1, entities: [(guid: \"00000000-0000-0000-0000-000000000001\", name: \"rock\", \
                components: { \"regia_scene::transform::Transform\": (translation: (64.0, 0.0, 64.0)), \
                \"regia_render::runtime::MeshSource\": (mesh: \"builtin:cube\", material: \"\") })], resources: { \
                \"regia_scene::streaming::LevelStreaming\": (enabled: true, cell_size_m: 128.0, load_radius_m: \
                384.0, unload_radius_m: 448.0) })";
    let scene = SceneFile::from_ron_str(text).expect("level");
    for resolution in [16u32, 32, 64] {
        let dir = unique_temp_dir("hlod_scatter_bench");
        let assets = WithScatter {
            assets: &Forest(Vec::new()),
            scatter: vec![forest.clone()],
            resolution,
        };
        let start = std::time::Instant::now();
        let output = cook_streamed_level(lvl(), &scene, &registry(), &assets, Some(&dir), "bench.level.ron")
            .expect("cook")
            .expect("streamed");
        let seconds = start.elapsed().as_secs_f64();
        let index = read(&dir, world_index_id(lvl()), |b| {
            WorldIndex::from_bytes(b, lvl()).expect("index")
        });
        let hlod = index.hlod.as_ref().expect("hlod");
        let tree = hlod.tree(&index.settings.grid().expect("grid")).expect("tree");
        let table = read(&dir, hlod_voxels_id(lvl()), |b| {
            HlodVoxels::from_bytes(b, lvl()).expect("table")
        });
        let mut by_level: BTreeMap<u32, (u32, u64, u64, f32)> = BTreeMap::new();
        let mut faces = vec![0usize; tree.nodes().len()];
        for (i, node) in tree.nodes().iter().enumerate() {
            let Some(v) = table.node(i) else { continue };
            let proxy = read(&dir, v.proxy, |b| {
                VoxelFarProxy::from_cooked_file(b).expect("proxy")
            });
            faces[i] = regia_render::hlod_voxel_mesh(&proxy).map_or(0, |m| m.indices.len() / 3);
            let row = by_level.entry(node.level).or_insert((0, 0, 0, v.voxel_size_m));
            row.0 += 1;
            row.1 += v.bytes;
            row.2 += u64::from(v.voxels);
        }
        println!(
            "resolution {resolution}: cook {seconds:.2} s, {} instances, {} voxel proxies, {} voxel bytes, {} nodes",
            output.report.scatter_instances,
            output.report.voxel_proxies,
            output.report.voxel_bytes,
            tree.nodes().len()
        );
        for (level, (nodes, bytes, voxels, size)) in &by_level {
            println!(
                "  level {level}: {nodes} nodes, {:.1} KiB per node, {} voxels per node, voxel {size:.2} m",
                *bytes as f64 / f64::from(*nodes) / 1024.0,
                voxels / u64::from(*nodes)
            );
        }
        // The cut from three distances west of the world, on its center line.
        for distance in [256.0f64, 1024.0, 4096.0] {
            let viewer = [-distance, 20.0, 512.0];
            let cut = tree.select(&[viewer]).expect("select");
            let (mut proxies, mut full, mut triangles) = (0, 0, 0usize);
            for draw in &cut {
                match draw.kind {
                    regia_scene::hlod::HlodDrawKind::Proxy => {
                        proxies += 1;
                        triangles += faces[draw.node as usize];
                    }
                    regia_scene::hlod::HlodDrawKind::Full => full += 1,
                }
            }
            println!(
                "  viewer {distance} m out: {proxies} voxel proxies ({triangles} voxel-box triangles), {full} full cells"
            );
        }
    }
}

/// SC2 (ADR-8496): the HLOD cook places a set under its `placement_origin`, so a world-anchored
/// set's proxies hold the world-anchored instances (the ones the runtime field draws), cell by cell;
/// the default stays the map-edge placement.
#[test]
fn a_world_anchored_set_gathers_the_world_anchored_instances() {
    use regia_terrain::scatter::placement::{
        PlacementInputs, PlacementOrigin, WorldAnchor, place_set_with_origin,
    };
    let grid = regia_scene::stream_grid::StreamGrid::new(100.0).expect("grid");
    // Instances per streaming cell of the forest (map centre at world 200, 200) under `origin`.
    let expected = |scatter: &StreamScatter, origin: &PlacementOrigin| {
        let inputs = PlacementInputs {
            map: &scatter.map,
            holes: None,
            layers: None,
            density_maps: None,
        };
        let mut per_cell: BTreeMap<(i64, i64), u32> = BTreeMap::new();
        for p in place_set_with_origin(&scatter.set, inputs, origin).expect("place") {
            let x = ((f64::from(p.position[0]) + 200.0) / 100.0).floor() as i64;
            let z = ((f64::from(p.position[2]) + 200.0) / 100.0).floor() as i64;
            *per_cell.entry((x, z)).or_default() += 1;
        }
        per_cell
    };
    let gathered = |scatter: &StreamScatter| -> BTreeMap<(i64, i64), u32> {
        let cells = gather(std::slice::from_ref(scatter), 32, &grid, &|path| {
            (path == TREE).then(tree)
        });
        assert!(cells.warnings.is_empty(), "{:?}", cells.warnings);
        cells
            .cells
            .iter()
            .map(|(c, cell)| ((c.x, c.z), cell.instances))
            .collect()
    };
    let edge = forest(2.0);
    assert_eq!(edge.placement_origin, PlacementOrigin::MapEdge);
    let edge_cells = gathered(&edge);
    assert_eq!(edge_cells, expected(&edge, &PlacementOrigin::MapEdge));
    let origin = PlacementOrigin::World(WorldAnchor::at([5.0, -7.0]));
    let mut anchored = forest(2.0);
    anchored.placement_origin = origin;
    let anchored_cells = gathered(&anchored);
    assert_eq!(anchored_cells, expected(&anchored, &origin));
    assert_ne!(anchored_cells, edge_cells, "the anchor moves the trees");
    // ADR-10530 (KI-WD-040(a)): a set that stores the anchor (`.scatter.ron` v3) needs no host
    // call: the cooked set carries it, and the cook gathers the anchored instances.
    let mut set = anchored.set.clone();
    set.placement_origin = regia_terrain::ScatterPlacementOrigin::from(origin);
    let mut from_file =
        StreamScatter::from_cooked(&set.to_cooked().expect("cooked set"), anchored.map.clone()).expect("set");
    from_file.origin = anchored.origin;
    assert_eq!(from_file.placement_origin, origin);
    assert_eq!(gathered(&from_file), anchored_cells);
}

/// [`StreamAssets`] that asks the cook for one scatter proxy shape and forwards everything else.
struct ShapedForest(Forest, ScatterProxyShape);

impl StreamAssets for ShapedForest {
    fn cost(&self, id: AssetId) -> Option<AssetCost> {
        self.0.cost(id)
    }

    fn mesh(&self, path: &str) -> Option<MeshSoup> {
        self.0.mesh(path)
    }

    fn scatter(&self) -> &[StreamScatter] {
        self.0.scatter()
    }

    fn scatter_proxy_shape(&self) -> ScatterProxyShape {
        self.1
    }
}

/// One streaming cell of trees: an `extent_m` terrain whose center is `origin`.
fn grove(extent_m: f32, origin: [f64; 3], density: f32, class_cell: f32) -> StreamScatter {
    let n = 17u32;
    let heights = (0..n * n).map(|i| (i % n) as f32 * 0.2).collect();
    let map = regia_terrain::TerrainMap::from_heights(n, n, heights, extent_m, 1.0, 0.0).expect("map");
    let set = ScatterSet {
        seed: 77,
        classes: vec![ScatterClass {
            name: "trees".into(),
            meshes: vec![ScatterMeshRef {
                mesh: TREE.into(),
                weight: 1.0,
                min_scale: 0.9,
                max_scale: 1.3,
                scale_bias: 1.0,
            }],
            cell_size: class_cell,
            density,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut scatter = StreamScatter::from_cooked(&set.to_cooked().expect("cooked set"), map).expect("set");
    scatter.origin = origin;
    scatter
}

fn skin_lab(mesh: &super::canopy_skin::SkinMesh) -> (Vec<regia_render::LabVertex>, Vec<u32>) {
    let vertices = mesh
        .positions
        .iter()
        .zip(&mesh.normals)
        .zip(&mesh.colors)
        .map(|((position, normal), color)| regia_render::LabVertex {
            position: *position,
            normal: *normal,
            uv: [0.0; 2],
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: *color,
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect();
    (vertices, mesh.indices.clone())
}

/// Voxelize one cell at offset 0 (proxy space is world space) and extract its skin.
fn cell_skin(
    scatter: &StreamScatter,
    cell_m: f64,
    coord: CellCoord,
) -> (super::canopy_skin::SkinMesh, WorldSoup) {
    let grid = regia_scene::stream_grid::StreamGrid::new(cell_m).expect("grid");
    let cells = gather(std::slice::from_ref(scatter), 32, &grid, &|path| {
        (path == TREE).then(tree)
    });
    let cell = cells
        .cells
        .get(&coord)
        .unwrap_or_else(|| panic!("no scatter in {coord}"));
    let proxy = super::scatter::voxelize("skin-coverage", &cell.soup, [0.0; 3], None, 32).expect("voxelize");
    let skin = super::canopy_skin::extract(&proxy, &cell.crowns, &cell.grounds, [0.0; 3]);
    (skin, cell.soup.clone())
}

/// Cooking a skin twice writes the same bytes, and the leaf that fits the triangle budget ships
/// the skin mesh rather than the boxes.
#[test]
fn cooking_a_skin_twice_gives_identical_bytes() {
    use regia_world::hlod_voxels::{HLOD_SCATTER_SHAPE_SKIN, hlod_skin_proxy_id};
    let assets = ShapedForest(
        Forest(vec![grove(80.0, [50.0, 0.0, 50.0], 2.0, 20.0)]),
        ScatterProxyShape::Skin,
    );
    let (a, b) = (unique_temp_dir("hlod_skin_a"), unique_temp_dir("hlod_skin_b"));
    let first = cook(&assets, &a);
    cook(&assets, &b);
    assert_eq!(files(&a), files(&b), "a skin cook is deterministic");
    let index = read(&a, world_index_id(lvl()), |bytes| {
        WorldIndex::from_bytes(bytes, lvl()).expect("index")
    });
    let hlod = index.hlod.as_ref().expect("hlod");
    let tree = hlod.tree(&index.settings.grid().expect("grid")).expect("tree");
    let leaf = tree.leaf_for(CellCoord::new(0, 0)).expect("leaf") as usize;
    let table = read(&a, hlod_voxels_id(lvl()), |bytes| {
        HlodVoxels::from_bytes(bytes, lvl()).expect("table")
    });
    let node = table.node(leaf).expect("voxel node");
    if node.shape != HLOD_SCATTER_SHAPE_SKIN {
        let warned = first
            .report
            .warnings
            .iter()
            .any(|warning| warning.code == "stream_hlod_skin_over_budget");
        panic!(
            "leaf shipped shape {} (skin is {HLOD_SCATTER_SHAPE_SKIN}); over-budget warning present: {warned}; {:?}",
            node.shape, first.report.warnings
        );
    }
    assert_eq!(node.proxy, hlod_skin_proxy_id(lvl(), leaf as u32));
    assert!(
        first.manifest.iter().any(|row| row.path.ends_with("/skin")),
        "the manifest names the skin: {:?}",
        first.manifest.iter().map(|row| &row.path).collect::<Vec<_>>()
    );
    let again = cook(&assets, &a);
    assert_eq!(again.manifest, first.manifest);
}

/// One cell's trees and its crowns as the cook ships them (offset 0, held to its boxes' budget), with
/// the size of both cooked files.
fn cell_crowns(scatter: &StreamScatter, cell_m: f64, coord: CellCoord) -> CrownCell {
    cell_crowns_of(scatter, cell_m, coord, &tree)
}

/// [`cell_crowns`] with `mesh` as the tree, cooked through the alpha test of `scatter`.
fn cell_crowns_of(
    scatter: &StreamScatter,
    cell_m: f64,
    coord: CellCoord,
    mesh: &dyn Fn() -> MeshSoup,
) -> CrownCell {
    let grid = regia_scene::stream_grid::StreamGrid::new(cell_m).expect("grid");
    let cells = gather(std::slice::from_ref(scatter), 32, &grid, &|path| {
        (path == TREE).then(mesh)
    });
    let coverage = cells.coverage.as_ref();
    let cell = cells
        .cells
        .get(&coord)
        .unwrap_or_else(|| panic!("no scatter in {coord}"));
    let started = std::time::Instant::now();
    let proxy = super::scatter::voxelize("crowns", &cell.soup, [0.0; 3], coverage, 32).expect("voxelize");
    let voxelize_s = started.elapsed().as_secs_f64();
    let boxes = regia_render::hlod_voxel_mesh(&proxy).expect("box surface");
    let boxes_file =
        super::scatter::cooked_voxel_file(regia_world::hlod_voxels::hlod_voxel_proxy_id(lvl(), 0), &proxy)
            .expect("box file");
    let budget = super::canopy_crowns::CrownBudget {
        triangles: boxes.indices.len() as u64 / 3,
        bytes: boxes_file.len(),
    };
    let started = std::time::Instant::now();
    let crowns = super::canopy_crowns::CrownKinds::new(&cells.meshes, coverage)
        .cook(&cell.trees, [0.0; 3], budget)
        .expect("crowns within the boxes' budget");
    let crowns_s = started.elapsed().as_secs_f64();
    let file = super::canopy_crowns::cooked_crowns_file(
        regia_world::hlod_voxels::hlod_crowns_proxy_id(lvl(), 0),
        &crowns,
    )
    .expect("crowns file");
    let mesh = crowns.mesh().expect("crowns draw");
    CrownCell {
        soup: cell.soup.clone(),
        mesh: (mesh.vertices, mesh.indices),
        boxes: (boxes.vertices, boxes.indices),
        file_bytes: file.len(),
        boxes_file_bytes: boxes_file.len(),
        voxelize_s,
        crowns_s,
    }
}

struct CrownCell {
    soup: WorldSoup,
    mesh: (Vec<regia_render::LabVertex>, Vec<u32>),
    boxes: (Vec<regia_render::LabVertex>, Vec<u32>),
    file_bytes: usize,
    boxes_file_bytes: usize,
    /// Seconds the voxel step took, for the crowns' cook time to be read against.
    voxelize_s: f64,
    crowns_s: f64,
}

/// Cooking crowns twice writes the same bytes, the leaf ships them in place of its boxes, the
/// shipped file reads back with one instance per tree, and it is no larger than the box file.
#[test]
fn cooking_crowns_twice_gives_identical_bytes() {
    use regia_render::canopy_crowns::{CANOPY_CROWNS_TYPE_PATH, CanopyCrowns};
    use regia_world::hlod_voxels::{
        HLOD_SCATTER_SHAPE_BOXES, HLOD_SCATTER_SHAPE_CROWNS, hlod_crowns_proxy_id,
    };
    let forest = |shape| ShapedForest(Forest(vec![grove(80.0, [50.0, 0.0, 50.0], 2.0, 20.0)]), shape);
    let assets = forest(ScatterProxyShape::Crowns);
    let (a, b, c) = (
        unique_temp_dir("hlod_crowns_a"),
        unique_temp_dir("hlod_crowns_b"),
        unique_temp_dir("hlod_crowns_boxes"),
    );
    let first = cook(&assets, &a);
    cook(&assets, &b);
    cook(&forest(ScatterProxyShape::Boxes), &c);
    assert_eq!(files(&a), files(&b), "a crowns cook is deterministic");
    let leaf_of = |dir: &std::path::Path| {
        let index = read(dir, world_index_id(lvl()), |bytes| {
            WorldIndex::from_bytes(bytes, lvl()).expect("index")
        });
        let hlod = index.hlod.as_ref().expect("hlod");
        let tree = hlod.tree(&index.settings.grid().expect("grid")).expect("tree");
        let leaf = tree.leaf_for(CellCoord::new(0, 0)).expect("leaf") as usize;
        let table = read(dir, hlod_voxels_id(lvl()), |bytes| {
            HlodVoxels::from_bytes(bytes, lvl()).expect("table")
        });
        (leaf, *table.node(leaf).expect("voxel node"))
    };
    let ((leaf, node), (_, boxes)) = (leaf_of(&a), leaf_of(&c));
    assert_eq!(boxes.shape, HLOD_SCATTER_SHAPE_BOXES);
    assert_eq!(
        node.shape, HLOD_SCATTER_SHAPE_CROWNS,
        "{:?}",
        first.report.warnings
    );
    assert_eq!(node.proxy, hlod_crowns_proxy_id(lvl(), leaf as u32));
    assert!(
        node.bytes <= boxes.bytes,
        "{} B over {} B",
        node.bytes,
        boxes.bytes
    );
    let crowns = read(&a, node.proxy, |bytes| {
        CanopyCrowns::from_cooked_file(bytes).expect("crowns")
    });
    assert_eq!(crowns.instances.len(), node.instances as usize);
    let row = first
        .manifest
        .iter()
        .find(|row| row.id == node.proxy)
        .expect("the manifest names the crowns");
    assert!(row.path.ends_with("/crowns"), "{}", row.path);
    assert_eq!(row.type_path, CANOPY_CROWNS_TYPE_PATH);
}

/// A stand so dense that even the coarsest hulls would draw more than its voxel boxes keeps those
/// boxes, byte for byte the boxes cook's, and the cook says so once, counting the leaves.
#[test]
fn a_stand_too_dense_for_crowns_keeps_its_boxes() {
    use regia_world::hlod_voxels::HLOD_SCATTER_SHAPE_BOXES;
    let thicket = |shape| ShapedForest(Forest(vec![grove(80.0, [50.0, 0.0, 50.0], 8.0, 5.0)]), shape);
    let (a, b) = (
        unique_temp_dir("hlod_crowns_dense"),
        unique_temp_dir("hlod_crowns_dense_boxes"),
    );
    let crowns = cook(&thicket(ScatterProxyShape::Crowns), &a);
    let boxes = cook(&thicket(ScatterProxyShape::Boxes), &b);
    let warned = |out: &StreamCookOutput| -> Vec<String> {
        out.report
            .warnings
            .iter()
            .filter(|warning| warning.code == "stream_hlod_crowns_over_budget")
            .map(|warning| warning.message.clone())
            .collect()
    };
    let table = read(&a, hlod_voxels_id(lvl()), |bytes| {
        HlodVoxels::from_bytes(bytes, lvl()).expect("table")
    });
    let nodes: Vec<_> = table.nodes.iter().flatten().collect();
    assert!(!nodes.is_empty(), "the stand has a scatter node");
    assert!(nodes.iter().all(|node| node.shape == HLOD_SCATTER_SHAPE_BOXES));
    let index = read(&a, world_index_id(lvl()), |bytes| {
        WorldIndex::from_bytes(bytes, lvl()).expect("index")
    });
    let hlod = index.hlod.as_ref().expect("hlod");
    let tree = hlod.tree(&index.settings.grid().expect("grid")).expect("tree");
    let leaves = (0..tree.nodes().len())
        .filter(|&node| tree.nodes()[node].cell.is_some() && table.node(node).is_some())
        .count();
    let warnings = warned(&crowns);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with(&format!("{leaves} leaf hlod node(s) ")),
        "{warnings:?} for {leaves} leaves"
    );
    assert!(warned(&boxes).is_empty());
    assert_eq!(files(&a), files(&b), "the fallback is the boxes cook");
}

/// Crowns at the 450 m readback of the box proxy, held to the skin's bars: a sparse stand covers at
/// most 1.25 times the trees' area, and a dense one leaves no tree pixel uncovered within one pixel.
#[test]
fn canopy_crowns_cover_the_far_view_as_the_trees_do() {
    let device = match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip hlod canopy crowns coverage: {err}");
            return;
        }
    };
    let count = |mask: &[bool]| mask.iter().filter(|pixel| **pixel).count();
    let sparse = cell_crowns(&forest(2.0), 100.0, CellCoord::new(2, 2));
    let full = count(&coverage(&device, Some(lab_vertices(&sparse.soup))));
    let drawn = count(&coverage(&device, Some(sparse.mesh)));
    eprintln!("hlod canopy crowns coverage: sparse trees {full} px, crowns {drawn} px");
    assert!(full > 200, "the trees are on screen ({full} px)");
    let ratio = drawn as f32 / full as f32;
    assert!(
        (0.8..=1.25).contains(&ratio),
        "crowns cover {ratio} of the trees' area"
    );

    let dense = cell_crowns(
        &grove(100.0, [250.0, 0.0, 250.0], 4.0, 8.0),
        100.0,
        CellCoord::new(2, 2),
    );
    let full = coverage(&device, Some(lab_vertices(&dense.soup)));
    let missed = outside(&full, &coverage(&device, Some(dense.mesh)), 1);
    eprintln!(
        "hlod canopy crowns coverage: dense trees {} px, uncovered within one pixel {missed}",
        count(&full)
    );
    assert!(count(&full) > 200, "the dense crowns are on screen");
    assert_eq!(missed, 0, "a dense tree pixel is not covered within one pixel");
}

/// The skin at the same 450 m readback as the box proxy. Sparse crowns (density 2): covered area
/// at most 1.25× the trees. Dense crowns: every tree pixel is a skin pixel within one pixel.
/// The box test and its bars are unchanged. These bars are not loosened.
#[test]
fn a_canopy_skin_covers_the_far_view_tighter_than_boxes() {
    let device = match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip hlod canopy skin coverage: {err}");
            return;
        }
    };
    let (sparse, soup) = cell_skin(&forest(2.0), 100.0, CellCoord::new(2, 2));
    let full = coverage(&device, Some(lab_vertices(&soup)));
    let skin_mask = coverage(&device, Some(skin_lab(&sparse)));
    let (full_px, skin_px) = (
        full.iter().filter(|pixel| **pixel).count(),
        skin_mask.iter().filter(|pixel| **pixel).count(),
    );
    let ratio = skin_px as f32 / full_px.max(1) as f32;
    eprintln!(
        "hlod canopy skin coverage: sparse trees {full_px} px, skin {skin_px} px (ratio {ratio:.3}), \
         triangles {} exposed faces {} within budget {}",
        sparse.triangles(),
        sparse.exposed_faces,
        sparse.within_budget()
    );
    assert!(full_px > 200, "the trees are on screen ({full_px} px)");
    assert!(
        sparse.within_budget(),
        "the skin that covers this view is the one the cook can ship ({} tris, {} exposed faces)",
        sparse.triangles(),
        sparse.exposed_faces
    );
    assert!(
        (skin_px as f32) <= 1.25 * full_px as f32,
        "sparse covered area {skin_px} px is past 1.25× the trees ({full_px} px)"
    );

    let dense_scatter = grove(100.0, [250.0, 0.0, 250.0], 4.0, 8.0);
    let (dense, dense_soup) = cell_skin(&dense_scatter, 100.0, CellCoord::new(2, 2));
    let dense_full = coverage(&device, Some(lab_vertices(&dense_soup)));
    let dense_skin = coverage(&device, Some(skin_lab(&dense)));
    let missed = outside(&dense_full, &dense_skin, 1);
    let dense_px = dense_full.iter().filter(|pixel| **pixel).count();
    eprintln!(
        "hlod canopy skin coverage: dense trees {dense_px} px, uncovered within one pixel {missed}, \
         triangles {} exposed faces {} within budget {}",
        dense.triangles(),
        dense.exposed_faces,
        dense.within_budget()
    );
    assert!(dense_px > 200, "the dense crowns are on screen ({dense_px} px)");
    assert!(
        dense.within_budget(),
        "dense skin is over the triangle budget ({} tris, {} exposed faces)",
        dense.triangles(),
        dense.exposed_faces
    );
    assert_eq!(
        missed, 0,
        "a dense crown pixel is not covered by the skin within one pixel"
    );
}

/// Switch pop, the 1440p bench row and the side-by-side plates (Addendum A).
///
/// One synthetic 128 m leaf (there is no showcase level in the tree). The derived screen-size
/// threshold puts that leaf's switch at `0.9 * 512` m from the cell box. Each frame uses the
/// render lab's analytic sky and sun, and a ground plane under the trees. The gate is the mean
/// absolute Rec. 709 luminance between the last full-detail frame (one meter inside) and the
/// first proxy frame (one meter outside), over the footprint of the trees, the boxes and the
/// skin (dilated by 2 pixels). The whole-frame mean of the same frames is printed beside it.
/// Noon and morning are both printed. The test asserts the footprint is non-empty and covers
/// the tree pixels. It does not assert the 0.7× bar for the skin. Plates (full | boxes | skin |
/// crowns) are written only when `REGIA_CANOPY_SKIN_PLATES` is a directory.
///
/// `CANOPYCROWNS_GATE` rows hold canopy crowns to that bar over their own footprint (trees, boxes and
/// crowns), and the test asserts it: at most 0.7 of the boxes' jump at both suns, from a file no
/// larger than theirs. `floor` is the same measurement for the full trees drawn at the proxy's
/// camera: what the two meters between the cameras change by themselves, which no proxy can go
/// under except by chance. A bar at or below it would measure the camera, not the proxy.
///
/// `cargo test -p regia_asset_pipeline --release --lib hlod_canopy_skin_switch -- --ignored --nocapture`
#[test]
#[ignore = "measurement: HLOD switch luminance, 1440p bench row and side-by-side plates"]
fn hlod_canopy_skin_switch() {
    let device = match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip hlod canopy skin switch: {err}");
            return;
        }
    };
    let adapter = device.capabilities.adapter_name.clone();
    let lavapipe = adapter.to_ascii_lowercase().contains("llvmpipe");
    let (width, height) = if lavapipe { (640, 360) } else { (2560, 1440) };
    let scatter = grove(128.0, [64.0, 0.0, 64.0], 1.5, 16.0);
    let grid = regia_scene::stream_grid::StreamGrid::new(128.0).expect("grid");
    let cells = gather(std::slice::from_ref(&scatter), 32, &grid, &|path| {
        (path == TREE).then(tree)
    });
    let cell = cells
        .cells
        .get(&CellCoord::new(0, 0))
        .expect("the 128 m leaf has trees");
    let voxel_started = std::time::Instant::now();
    let proxy = super::scatter::voxelize("skin-switch", &cell.soup, [0.0; 3], None, 32).expect("voxelize");
    let voxelize_s = voxel_started.elapsed().as_secs_f64();
    let extract_started = std::time::Instant::now();
    let skin = super::canopy_skin::extract(&proxy, &cell.crowns, &cell.grounds, [0.0; 3]);
    let extract_s = extract_started.elapsed().as_secs_f64();
    let boxes = regia_render::hlod_voxel_mesh(&proxy).expect("box surface");
    let (lo, hi, radius) = leaf_bounds(&grid, &cell.soup);
    let fov = std::f64::consts::FRAC_PI_3;
    let half_tan = (fov * 0.5).tan();
    let threshold = radius / (0.9 * 512.0 * half_tan);
    let switch_m = radius / (threshold * half_tan);
    let boxes_file =
        super::scatter::cooked_voxel_file(regia_world::hlod_voxels::hlod_voxel_proxy_id(lvl(), 0), &proxy)
            .expect("box file");
    let skin_file =
        super::canopy_skin::cooked_mesh_file(regia_world::hlod_voxels::hlod_skin_proxy_id(lvl(), 0), &skin)
            .expect("skin file");
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_else(|_| "n/a".into());
    eprintln!(
        "hlod canopy skin switch: adapter {adapter} {width}x{height} lavapipe {lavapipe} \
         radius {radius:.2} m threshold {threshold:.4} switch {switch_m:.2} m \
         trees {} boxes tris {} ({} B) skin tris {} exposed {} within {} ({} B) \
         voxelize {voxelize_s:.3} s extract {extract_s:.3} s over_1_5x {} loadavg {}",
        cell.instances,
        boxes.indices.len() / 3,
        boxes_file.len(),
        skin.triangles(),
        skin.exposed_faces,
        skin.within_budget(),
        skin_file.len(),
        voxelize_s > 0.0 && extract_s > voxelize_s * 1.5,
        load.trim()
    );

    let crowns = cell_crowns(&scatter, 128.0, CellCoord::new(0, 0));
    assert_eq!(crowns.boxes.1, boxes.indices, "one cell, one set of boxes");
    eprintln!(
        "hlod canopy crowns switch: tris {} ({} B) against boxes tris {} ({} B)",
        crowns.mesh.1.len() / 3,
        crowns.file_bytes,
        boxes.indices.len() / 3,
        crowns.boxes_file_bytes
    );
    let trees = colored_lab(&cell.soup);
    let box_mesh = (boxes.vertices, boxes.indices);
    let skin_mesh = skin_lab(&skin);
    let ground = ground_lab(lo, hi);
    let look = |distance: f64| {
        let eye = eye_west(distance, lo, hi);
        (eye, aabb_distance(eye, lo, hi))
    };
    let noon = ([0.0, -1.0, 0.0], [1.0, 1.0, 1.0]);
    let morning = ([0.42, -0.4226, 0.80], [1.0, 0.96, 0.90]);
    let (full_in_eye, full_in_d) = look(switch_m - 1.0);
    let (proxy_eye, proxy_d) = look(switch_m + 1.0);
    let shot = |eye| LabView {
        width,
        height,
        eye,
        lo,
        hi,
    };
    let frame_px = (width as usize).saturating_mul(height as usize);
    let mut gate_pass = true;
    let mut footprints = Vec::new();
    let mut crowns_jumps = Vec::new();
    for (sun_name, sun) in [("noon", noon), ("morning", morning)] {
        let full_in = paint(&device, &shot(full_in_eye), sun, &ground, Some(&trees));
        let full_bg = paint(&device, &shot(full_in_eye), sun, &ground, None);
        let full_out = paint(&device, &shot(proxy_eye), sun, &ground, Some(&trees));
        let proxy_bg = paint(&device, &shot(proxy_eye), sun, &ground, None);
        let boxes_out = paint(&device, &shot(proxy_eye), sun, &ground, Some(&box_mesh));
        let skin_out = paint(&device, &shot(proxy_eye), sun, &ground, Some(&skin_mesh));
        let tree_cover = covered_pixels(&full_in.0, &full_bg.0, width, height, COVER_DELTA);
        let box_cover = covered_pixels(&boxes_out.0, &proxy_bg.0, width, height, COVER_DELTA);
        let skin_cover = covered_pixels(&skin_out.0, &proxy_bg.0, width, height, COVER_DELTA);
        let mask = dilate_union(
            &[&tree_cover, &box_cover, &skin_cover],
            width,
            height,
            FOOTPRINT_DILATE,
        );
        let count = |pixels: &[bool]| pixels.iter().filter(|pixel| **pixel).count();
        let (tree_px, box_px, skin_px, mask_px) = (
            count(&tree_cover),
            count(&box_cover),
            count(&skin_cover),
            count(&mask),
        );
        let masked_boxes = mean_abs_luma_masked(&full_in.0, &boxes_out.0, &mask);
        let masked_skin = mean_abs_luma_masked(&full_in.0, &skin_out.0, &mask);
        let whole_boxes = mean_abs_luma(&full_in.0, &boxes_out.0);
        let whole_skin = mean_abs_luma(&full_in.0, &skin_out.0);
        let ratio = |skin_jump: f64, boxes_jump: f64| {
            if boxes_jump > 1.0e-8 {
                skin_jump / boxes_jump
            } else {
                f64::NAN
            }
        };
        let masked_ratio = ratio(masked_skin, masked_boxes);
        let whole_ratio = ratio(whole_skin, whole_boxes);
        let pass = masked_ratio.is_finite() && masked_ratio <= 0.7;
        gate_pass &= pass;
        eprintln!(
            "hlod canopy skin dolly {sun_name}: full inside {full_in_d:.2} m (mean luma {:.5}), \
             proxy outside {proxy_d:.2} m (trees {:.5}, boxes {:.5}, skin {:.5}); \
             same-camera trees-vs-boxes {:.5} trees-vs-skin {:.5}",
            mean_luma(&full_in.0),
            mean_luma(&full_out.0),
            mean_luma(&boxes_out.0),
            mean_luma(&skin_out.0),
            mean_abs_luma(&full_out.0, &boxes_out.0),
            mean_abs_luma(&full_out.0, &skin_out.0)
        );
        eprintln!(
            "hlod canopy skin bench {sun_name}: render_lab_scene wall ms (readback included; a 5080 link is Gen5 x8) \
             full-in {:.2} full-out {:.2} boxes {:.2} skin {:.2}",
            full_in.1, full_out.1, boxes_out.1, skin_out.1
        );
        eprintln!(
            "CANOPYSKIN_GATE sun={sun_name} masked_boxes={masked_boxes:.6} masked_skin={masked_skin:.6} \
             masked_ratio={masked_ratio:.4} whole_boxes={whole_boxes:.6} whole_skin={whole_skin:.6} \
             whole_ratio={whole_ratio:.4} tree_px={tree_px} box_px={box_px} skin_px={skin_px} \
             mask_px={mask_px} frame_px={frame_px} pass={pass}"
        );
        let crowns_out = paint(&device, &shot(proxy_eye), sun, &ground, Some(&crowns.mesh));
        let crowns_cover = covered_pixels(&crowns_out.0, &proxy_bg.0, width, height, COVER_DELTA);
        let crowns_mask = dilate_union(
            &[&tree_cover, &box_cover, &crowns_cover],
            width,
            height,
            FOOTPRINT_DILATE,
        );
        let jump = |frame: &[u8]| mean_abs_luma_masked(&full_in.0, frame, &crowns_mask);
        let (floor, boxes_jump, crowns_jump) = (jump(&full_out.0), jump(&boxes_out.0), jump(&crowns_out.0));
        let crowns_ratio = ratio(crowns_jump, boxes_jump);
        eprintln!(
            "CANOPYCROWNS_GATE sun={sun_name} floor={floor:.6} masked_boxes={boxes_jump:.6} \
             masked_crowns={crowns_jump:.6} masked_ratio={crowns_ratio:.4} floor_ratio={:.4} \
             same_camera_boxes={:.6} same_camera_crowns={:.6} crowns_px={} mask_px={} pass={}",
            ratio(floor, boxes_jump),
            mean_abs_luma_masked(&full_out.0, &boxes_out.0, &crowns_mask),
            mean_abs_luma_masked(&full_out.0, &crowns_out.0, &crowns_mask),
            count(&crowns_cover),
            count(&crowns_mask),
            crowns_ratio <= 0.7
        );
        crowns_jumps.push((sun_name, floor, boxes_jump, crowns_ratio));
        footprints.push((sun_name, mask, tree_cover, mask_px));
    }
    let (km_eye, km_d) = look(1000.0);
    let boxes_km = paint(&device, &shot(km_eye), noon, &ground, Some(&box_mesh));
    let skin_km = paint(&device, &shot(km_eye), noon, &ground, Some(&skin_mesh));
    eprintln!(
        "hlod canopy skin bench 1 km ({km_d:.1} m): boxes {:.2} ms skin {:.2} ms",
        boxes_km.1, skin_km.1
    );
    eprintln!("CANOPYSKIN_GATE pass={gate_pass}");
    for (sun_name, mask, tree_cover, mask_px) in &footprints {
        assert!(*mask_px > 0, "{sun_name}: the footprint mask is empty");
        assert!(
            mask_covers(mask, tree_cover),
            "{sun_name}: the footprint misses pixels the full trees cover"
        );
    }

    let hold_the_bar = || {
        assert!(crowns.file_bytes <= crowns.boxes_file_bytes);
        for (sun_name, floor, boxes_jump, crowns_ratio) in &crowns_jumps {
            assert!(
                *floor < 0.7 * boxes_jump,
                "{sun_name}: the bar is inside the camera's own change ({floor} against {boxes_jump})"
            );
            assert!(
                *crowns_ratio <= 0.7,
                "{sun_name}: crowns jump by {crowns_ratio} of the boxes"
            );
        }
    };
    let Some(dir) = std::env::var_os("REGIA_CANOPY_SKIN_PLATES") else {
        hold_the_bar();
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).expect("plate dir");
    for (name, distance) in [("450", 450.0), ("switch", switch_m), ("1000", 1000.0)] {
        for (sun_name, sun) in [("noon", noon), ("morning", morning)] {
            let (eye, distance_m) = look(distance);
            let full = paint(&device, &shot(eye), sun, &ground, Some(&trees));
            let box_frame = paint(&device, &shot(eye), sun, &ground, Some(&box_mesh));
            let skin_frame = paint(&device, &shot(eye), sun, &ground, Some(&skin_mesh));
            let crowns_frame = paint(&device, &shot(eye), sun, &ground, Some(&crowns.mesh));
            let rgb = side_by_side(
                &[full.0, box_frame.0, skin_frame.0, crowns_frame.0],
                width,
                height,
            );
            let path = dir.join(format!("canopy-skin-{name}-{sun_name}.png"));
            write_png_atomic(&path, &png_rgb(width * 4, height, &rgb));
            eprintln!(
                "hlod canopy skin plate {} {sun_name}: distance {distance_m:.1} m wall {:.2}+{:.2}+{:.2}+{:.2} ms -> {}",
                name,
                full.1,
                box_frame.1,
                skin_frame.1,
                crowns_frame.1,
                path.display()
            );
        }
    }
    hold_the_bar();
}

/// Side of the leaf texture, in texels.
const LEAF_TEXELS: u32 = 64;

/// Alpha of a leaf card: an opaque strip on the left for the bark, then round leaves with gaps.
fn leaf_alpha() -> Vec<u8> {
    let n = LEAF_TEXELS as i32;
    let leaves: Vec<(i32, i32)> = (0..26i32)
        .map(|k| (12 + (k * 37 + 5) % 48, 4 + (k * 23 + 11) % 56))
        .collect();
    (0..n * n)
        .map(|i| {
            let (x, y) = (i % n, i / n);
            let leaf = leaves
                .iter()
                .any(|(cx, cy)| (x - cx).pow(2) + (y - cy).pow(2) <= 25);
            if x < 8 || leaf { 255 } else { 0 }
        })
        .collect()
}

/// A tree whose crown is 70 alpha-tested leaf cards, each turned its own way and lit by its own
/// normal: a porous crown with a ragged outline, over a 4 m box trunk.
fn card_tree() -> MeshSoup {
    let (trunk, trunk_indices) = regia_render::primitives::box_mesh([0.25, 2.0, 0.25]);
    let mut out = MeshSoup::default();
    for v in &trunk {
        out.positions
            .push([v.position[0], v.position[1] + 2.0, v.position[2]]);
        out.normals.push(v.normal);
        out.uvs.push([0.06, 0.5]);
        out.colors.push([0.25, 0.16, 0.08, 1.0]);
    }
    out.indices.extend(trunk_indices);
    let direction = |n: f32| {
        let y = 1.0 - 2.0 * (n * 0.618_034).fract();
        let (sin, cos) = (n * 2.399_963).sin_cos();
        let flat = (1.0 - y * y).max(0.0).sqrt();
        Vec3::new(flat * cos, y, flat * sin)
    };
    for card in 0..70u16 {
        let k = f32::from(card);
        let center = Vec3::new(0.0, 5.6, 0.0) + direction(k + 0.5) * 2.2 * ((k * 0.754_878).fract()).cbrt();
        let normal = direction(k * 1.7 + 11.3);
        let across = normal.any_orthonormal_vector() * 0.85;
        let up = normal.cross(across);
        let shade = 0.7 + 0.6 * (k * 0.569_840).fract();
        let base = out.positions.len() as u32;
        for (a, b, uv) in [
            (-1.0, -1.0, [0.125, 1.0]),
            (1.0, -1.0, [1.0, 1.0]),
            (1.0, 1.0, [1.0, 0.0]),
            (-1.0, 1.0, [0.125, 0.0]),
        ] {
            out.positions.push((center + across * a + up * b).to_array());
            out.normals.push(normal.to_array());
            out.uvs.push(uv);
            out.colors.push([0.12 * shade, 0.3 * shade, 0.08 * shade, 1.0]);
        }
        out.indices
            .extend([0u32, 1, 2, 0, 2, 3].map(|corner| base + corner));
    }
    out
}

/// The switch of [`hlod_canopy_skin_switch`] over trees of leaf cards, cooked and drawn through one
/// alpha test. The boxes are drawn twice: with the crowns' surface, and with the default material the
/// runtime gives them. Crowns have to hold the bar against both.
///
/// Known miss (ADR-16649, "Leaf cards"): on an RTX 5080 the noon rows hold the bar and the morning
/// rows do not, so this test fails at its last assertion there. The bar stays as the target: a
/// smooth hull has one lit and one dark side where a crown of loose leaves has neither.
#[test]
#[ignore = "measurement: HLOD switch luminance of leaf-card trees, 1440p on a hardware card"]
fn hlod_canopy_crowns_leaf_card_switch() {
    use regia_render::{ALPHA_MASK, LabMaterial, LabTexture};
    let device = match regia_render::RenderDevice::shared_headless() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip hlod canopy crowns leaf cards: {err}");
            return;
        }
    };
    let adapter = device.capabilities.adapter_name.clone();
    let lavapipe = adapter.to_ascii_lowercase().contains("llvmpipe");
    let (width, height) = if lavapipe { (640, 360) } else { (2560, 1440) };
    let mut scatter = grove(128.0, [64.0, 0.0, 64.0], 1.5, 16.0);
    let alpha = leaf_alpha();
    scatter.coverage = Some(super::scatter::ScatterCoverage {
        width: LEAF_TEXELS,
        height: LEAF_TEXELS,
        alpha: alpha.clone(),
        factor: 1.0,
        cutoff: 0.5,
    });
    let grid = regia_scene::stream_grid::StreamGrid::new(128.0).expect("grid");
    let cell = cell_crowns_of(&scatter, 128.0, CellCoord::new(0, 0), &card_tree);
    let (lo, hi, radius) = leaf_bounds(&grid, &cell.soup);
    let switch_m = 0.9 * 512.0;
    let foliage = LabMaterial {
        alpha_mode: ALPHA_MASK,
        alpha_cutoff: 0.5,
        albedo: Some(LabTexture {
            width: LEAF_TEXELS,
            height: LEAF_TEXELS,
            rgba: alpha.iter().flat_map(|a| [255, 255, 255, *a]).collect(),
        }),
        ..matte()
    };
    let runtime = LabMaterial {
        base_color: [0.8, 0.8, 0.8, 1.0],
        roughness: 0.5,
        ..matte()
    };
    eprintln!(
        "hlod canopy crowns leaf cards: adapter {adapter} {width}x{height} radius {radius:.2} m switch \
         {switch_m:.1} m crowns {} tris {} B, boxes {} tris {} B, voxelize {:.3} s crowns cook {:.3} s",
        cell.mesh.1.len() / 3,
        cell.file_bytes,
        cell.boxes.1.len() / 3,
        cell.boxes_file_bytes,
        cell.voxelize_s,
        cell.crowns_s
    );
    let trees = colored_lab(&cell.soup);
    let ground = ground_lab(lo, hi);
    let shot = |distance: f64| LabView {
        width,
        height,
        eye: eye_west(distance, lo, hi),
        lo,
        hi,
    };
    let (inside, outside) = (shot(switch_m - 1.0), shot(switch_m + 1.0));
    let mut rows = Vec::new();
    for (sun_name, sun) in [
        ("noon", ([0.0, -1.0, 0.0], [1.0, 1.0, 1.0])),
        ("morning", ([0.42, -0.4226, 0.80], [1.0, 0.96, 0.90])),
    ] {
        let near = paint_as(&device, &inside, sun, &ground, Some(&trees), &foliage).0;
        let near_bg = paint(&device, &inside, sun, &ground, None).0;
        let far_bg = paint(&device, &outside, sun, &ground, None).0;
        let far = paint_as(&device, &outside, sun, &ground, Some(&trees), &foliage).0;
        let boxes = paint(&device, &outside, sun, &ground, Some(&cell.boxes)).0;
        let boxes_runtime = paint_as(&device, &outside, sun, &ground, Some(&cell.boxes), &runtime).0;
        let crowns = paint(&device, &outside, sun, &ground, Some(&cell.mesh)).0;
        let cover =
            |frame: &[u8], background: &[u8]| covered_pixels(frame, background, width, height, COVER_DELTA);
        let (tree_cover, box_cover, runtime_cover, crowns_cover) = (
            cover(&near, &near_bg),
            cover(&boxes, &far_bg),
            cover(&boxes_runtime, &far_bg),
            cover(&crowns, &far_bg),
        );
        let mask = dilate_union(
            &[&tree_cover, &box_cover, &runtime_cover, &crowns_cover],
            width,
            height,
            FOOTPRINT_DILATE,
        );
        let count = |pixels: &[bool]| pixels.iter().filter(|pixel| **pixel).count();
        let jump = |frame: &[u8]| mean_abs_luma_masked(&near, frame, &mask);
        let (floor, box_jump, runtime_jump, crowns_jump) =
            (jump(&far), jump(&boxes), jump(&boxes_runtime), jump(&crowns));
        eprintln!(
            "CANOPYCROWNS_CARDS sun={sun_name} floor={floor:.6} boxes={box_jump:.6} \
             boxes_runtime={runtime_jump:.6} crowns={crowns_jump:.6} ratio={:.4} ratio_runtime={:.4} \
             mean_luma_trees={:.6} mean_luma_boxes={:.6} mean_luma_boxes_runtime={:.6} \
             mean_luma_crowns={:.6} tree_px={} box_px={} crowns_px={} mask_px={}",
            crowns_jump / box_jump,
            crowns_jump / runtime_jump,
            mean_luma(&far),
            mean_luma(&boxes),
            mean_luma(&boxes_runtime),
            mean_luma(&crowns),
            count(&tree_cover),
            count(&box_cover),
            count(&crowns_cover),
            count(&mask)
        );
        if let Some(dir) = std::env::var_os("REGIA_CANOPY_SKIN_PLATES") {
            let dir = std::path::PathBuf::from(dir);
            std::fs::create_dir_all(&dir).expect("plate dir");
            let rgb = side_by_side(&[far, boxes, boxes_runtime, crowns], width, height);
            write_png_atomic(
                &dir.join(format!("canopy-cards-{sun_name}.png")),
                &png_rgb(width * 4, height, &rgb),
            );
        }
        rows.push((sun_name, floor, box_jump.min(runtime_jump), crowns_jump));
    }
    assert!(cell.file_bytes <= cell.boxes_file_bytes);
    for (sun_name, floor, boxes, crowns) in rows {
        assert!(
            floor < 0.7 * boxes,
            "{sun_name}: the bar is inside the camera's own change ({floor} against {boxes})"
        );
        assert!(
            crowns <= 0.7 * boxes,
            "{sun_name}: crowns jump by {crowns} against {boxes}"
        );
    }
}

/// Cell box the HLOD tree would build for this leaf, and the bounding-sphere radius.
fn leaf_bounds(grid: &regia_scene::stream_grid::StreamGrid, soup: &WorldSoup) -> ([f64; 3], [f64; 3], f64) {
    let lo2 = grid.cell_min(CellCoord::new(0, 0));
    let hi2 = grid.cell_max(CellCoord::new(0, 0));
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for p in &soup.positions {
        min_y = min_y.min(p[1]);
        max_y = max_y.max(p[1]);
    }
    let lo = [lo2[0], min_y, lo2[1]];
    let hi = [hi2[0], max_y, hi2[1]];
    let (dx, dy, dz) = (hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]);
    (lo, hi, 0.5 * (dx * dx + dy * dy + dz * dz).sqrt())
}

fn eye_west(distance: f64, lo: [f64; 3], hi: [f64; 3]) -> [f32; 3] {
    [
        (lo[0] - distance) as f32,
        ((lo[1] + hi[1]) * 0.5) as f32,
        ((lo[2] + hi[2]) * 0.5) as f32,
    ]
}

fn look_target(lo: [f64; 3], hi: [f64; 3]) -> [f32; 3] {
    [
        ((lo[0] + hi[0]) * 0.5) as f32,
        ((lo[1] + hi[1]) * 0.5) as f32,
        ((lo[2] + hi[2]) * 0.5) as f32,
    ]
}

fn aabb_distance(eye: [f32; 3], lo: [f64; 3], hi: [f64; 3]) -> f64 {
    (0..3)
        .map(|axis| {
            let v = f64::from(eye[axis]);
            let d = (lo[axis] - v).max(v - hi[axis]).max(0.0);
            d * d
        })
        .sum::<f64>()
        .sqrt()
}

fn colored_lab(soup: &WorldSoup) -> (Vec<regia_render::LabVertex>, Vec<u32>) {
    let vertices = soup
        .positions
        .iter()
        .zip(&soup.normals)
        .zip(&soup.colors)
        .zip(&soup.uvs)
        .map(|(((position, normal), color), uv)| regia_render::LabVertex {
            position: [position[0] as f32, position[1] as f32, position[2] as f32],
            normal: *normal,
            uv: *uv,
            tangent: [1.0, 0.0, 0.0, 1.0],
            color: *color,
            joints: [0; 4],
            weights: [0.0; 4],
        })
        .collect();
    (vertices, soup.indices.clone())
}

/// Camera and frame size for one lit lab shot.
struct LabView {
    width: u32,
    height: u32,
    eye: [f32; 3],
    lo: [f64; 3],
    hi: [f64; 3],
}

/// A ground quad 0.05 m under the leaf's lowest vertex. It is wide enough to fill the lower
/// half of the switch view, so the clear behind the trees is sky and ground.
fn ground_lab(lo: [f64; 3], hi: [f64; 3]) -> (Vec<regia_render::LabVertex>, Vec<u32>) {
    let y = lo[1] as f32 - 0.05;
    let cx = ((lo[0] + hi[0]) * 0.5) as f32;
    let cz = ((lo[2] + hi[2]) * 0.5) as f32;
    let extent = 2000.0;
    let color = [0.24, 0.22, 0.16, 1.0];
    let normal = [0.0, 1.0, 0.0];
    let vertex = |x: f32, z: f32| regia_render::LabVertex {
        position: [x, y, z],
        normal,
        uv: [0.0; 2],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color,
        joints: [0; 4],
        weights: [0.0; 4],
    };
    (
        vec![
            vertex(cx - extent, cz - extent),
            vertex(cx + extent, cz - extent),
            vertex(cx + extent, cz + extent),
            vertex(cx - extent, cz + extent),
        ],
        // Both windings are drawn (`double_sided`), so the quad faces the camera from the west.
        vec![0, 2, 1, 0, 3, 2],
    )
}

/// Lit frame. `sun` is (direction the light travels, linear color). `ground` is drawn in every
/// frame, including the sky-and-ground reference (`mesh` = `None`). The analytic sky is on, so
/// the background is not a black clear. Returns pixels and the wall-clock milliseconds of
/// `render_lab_scene`, which includes the readback.
fn paint(
    device: &regia_render::RenderDevice,
    view: &LabView,
    sun: ([f32; 3], [f32; 3]),
    ground: &(Vec<regia_render::LabVertex>, Vec<u32>),
    mesh: Option<&(Vec<regia_render::LabVertex>, Vec<u32>)>,
) -> (Vec<u8>, f64) {
    paint_as(device, view, sun, ground, mesh, &matte())
}

/// White and rough: the vertex colors are the surface.
fn matte() -> regia_render::LabMaterial {
    regia_render::LabMaterial {
        base_color: [1.0, 1.0, 1.0, 1.0],
        roughness: 0.8,
        metallic: 0.0,
        ..regia_render::LabMaterial::default()
    }
}

/// [`paint`] with `surface` on `mesh`; the ground stays matte.
fn paint_as(
    device: &regia_render::RenderDevice,
    view: &LabView,
    sun: ([f32; 3], [f32; 3]),
    ground: &(Vec<regia_render::LabVertex>, Vec<u32>),
    mesh: Option<&(Vec<regia_render::LabVertex>, Vec<u32>)>,
    surface: &regia_render::LabMaterial,
) -> (Vec<u8>, f64) {
    use regia_render::{DirectionalLightUniform, LabMesh, LabScene};
    let mut meshes = vec![LabMesh {
        vertices: vec![
            regia_render::LabVertex {
                position: [0.0, -500.0, 900.0],
                normal: [0.0, 1.0, 0.0],
                uv: [0.0; 2],
                tangent: [1.0, 0.0, 0.0, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            };
            3
        ],
        indices: vec![0, 1, 2],
        material: 0,
        ..LabMesh::unskinned()
    }];
    meshes.push(LabMesh {
        vertices: ground.0.clone(),
        indices: ground.1.clone(),
        material: 0,
        ..LabMesh::unskinned()
    });
    if let Some((vertices, indices)) = mesh {
        meshes.push(LabMesh {
            vertices: vertices.clone(),
            indices: indices.clone(),
            material: 1,
            ..LabMesh::unskinned()
        });
    }
    let scene = LabScene {
        width: view.width,
        height: view.height,
        eye: view.eye,
        target: look_target(view.lo, view.hi),
        fov_y: 60.0_f32.to_radians(),
        near: 1.0,
        far: 4000.0,
        depth_prepass: true,
        directional_shadows: false,
        ibl: true,
        exposure_ev: 14.8,
        ambient_lux: 1500.0,
        double_sided: true,
        post: None,
        directional: DirectionalLightUniform::new(sun.0, sun.1, 80_000.0),
        local_lights: vec![],
        materials: vec![matte(), surface.clone()],
        meshes,
    };
    let started = std::time::Instant::now();
    let frame = regia_render::render_lab_scene(device, &scene).expect("render");
    (frame.pixels, started.elapsed().as_secs_f64() * 1_000.0)
}

fn lin_srgb(channel: u8) -> f32 {
    let u = f32::from(channel) / 255.0;
    if u <= 0.04045 {
        u / 12.92
    } else {
        ((u + 0.055) / 1.055).powf(2.4)
    }
}

fn luma(pixel: &[u8; 4]) -> f32 {
    0.2126 * lin_srgb(pixel[0]) + 0.7152 * lin_srgb(pixel[1]) + 0.0722 * lin_srgb(pixel[2])
}

fn mean_luma(frame: &[u8]) -> f64 {
    let pixels = frame.as_chunks::<4>().0;
    let n = pixels.len().max(1) as f64;
    pixels.iter().map(|pixel| f64::from(luma(pixel))).sum::<f64>() / n
}

fn mean_abs_luma(a: &[u8], b: &[u8]) -> f64 {
    let left = a.as_chunks::<4>().0;
    let right = b.as_chunks::<4>().0;
    let n = left.len().min(right.len()).max(1) as f64;
    left.iter()
        .zip(right)
        .map(|(p, q)| f64::from((luma(p) - luma(q)).abs()))
        .sum::<f64>()
        / n
}

/// A display channel must move by more than this to count as covered. The sky and the ground
/// match the same-camera reference, so a lit leaf clears it and a one-count shade does not.
const COVER_DELTA: u8 = 4;

/// Chebyshev radius of the footprint dilation, in pixels.
const FOOTPRINT_DILATE: i32 = 2;

/// Pixels of `frame` whose display RGB differs from `background` by more than `delta` in any
/// channel. Both buffers are tightly packed RGBA8 of `width` by `height`.
fn covered_pixels(frame: &[u8], background: &[u8], width: u32, height: u32, delta: u8) -> Vec<bool> {
    let n = (width as usize).saturating_mul(height as usize);
    let left = frame.as_chunks::<4>().0;
    let right = background.as_chunks::<4>().0;
    let mut out = vec![false; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let (Some(a), Some(b)) = (left.get(i), right.get(i)) else {
            break;
        };
        *slot = (0..3).any(|channel| a[channel].abs_diff(b[channel]) > delta);
    }
    out
}

/// Union of `masks`, then a Chebyshev dilation of `radius` pixels. A radius of 2 is a 5×5
/// square, so a tree pixel and the two pixels of raster fringe around it stay in the mean.
fn dilate_union(masks: &[&[bool]], width: u32, height: u32, radius: i32) -> Vec<bool> {
    let w = width as i32;
    let h = height as i32;
    let n = (w.max(0) as usize).saturating_mul(h.max(0) as usize);
    let mut raw = vec![false; n];
    for mask in masks {
        for (i, on) in mask.iter().enumerate().take(n) {
            if *on {
                raw[i] = true;
            }
        }
    }
    if radius <= 0 || w <= 0 || h <= 0 {
        return raw;
    }
    let mut out = raw.clone();
    for y in 0..h {
        for x in 0..w {
            if !raw[(y * w + x) as usize] {
                continue;
            }
            let y0 = (y - radius).max(0);
            let y1 = (y + radius).min(h - 1);
            let x0 = (x - radius).max(0);
            let x1 = (x + radius).min(w - 1);
            for yy in y0..=y1 {
                for xx in x0..=x1 {
                    out[(yy * w + xx) as usize] = true;
                }
            }
        }
    }
    out
}

/// Every set pixel of `subject` is set in `mask`.
fn mask_covers(mask: &[bool], subject: &[bool]) -> bool {
    subject.iter().zip(mask).all(|(pixel, kept)| !pixel || *kept)
}

/// [`mean_abs_luma`] over the pixels `mask` marks. Empty mask is NaN: the caller asserts the
/// footprint first, and a ratio against NaN does not pass the bar.
fn mean_abs_luma_masked(a: &[u8], b: &[u8], mask: &[bool]) -> f64 {
    let left = a.as_chunks::<4>().0;
    let right = b.as_chunks::<4>().0;
    let mut sum = 0.0f64;
    let mut n = 0u64;
    for ((p, q), on) in left.iter().zip(right).zip(mask) {
        if *on {
            sum += f64::from((luma(p) - luma(q)).abs());
            n += 1;
        }
    }
    if n == 0 { f64::NAN } else { sum / n as f64 }
}

/// The footprint is the dilated union of covered pixels. It is non-empty, it contains every
/// tree pixel, and a pixel three steps from an isolated cover stays out.
#[test]
fn the_switch_footprint_covers_the_trees_and_is_not_empty() {
    let (width, height) = (16u32, 8u32);
    let n = (width * height) as usize;
    let mut background = vec![0u8; n * 4];
    for pixel in background.as_chunks_mut::<4>().0 {
        *pixel = [10, 20, 40, 255];
    }
    let mut trees = background.clone();
    let mut boxes = background.clone();
    let mut skin = background.clone();
    let paint = |frame: &mut [u8], x: u32, y: u32, color: [u8; 4]| {
        let i = (y * width + x) as usize;
        frame[i * 4..i * 4 + 4].copy_from_slice(&color);
    };
    // One tree pixel, one box pixel far from it, one skin pixel beside the tree.
    paint(&mut trees, 8, 4, [20, 180, 40, 255]);
    paint(&mut boxes, 1, 1, [200, 40, 40, 255]);
    paint(&mut skin, 9, 4, [30, 160, 50, 255]);
    let tree_cover = covered_pixels(&trees, &background, width, height, COVER_DELTA);
    let box_cover = covered_pixels(&boxes, &background, width, height, COVER_DELTA);
    let skin_cover = covered_pixels(&skin, &background, width, height, COVER_DELTA);
    assert_eq!(tree_cover.iter().filter(|pixel| **pixel).count(), 1);
    assert!(
        tree_cover[(4 * width + 8) as usize],
        "the tree pixel is the cover"
    );
    let mask = dilate_union(
        &[&tree_cover, &box_cover, &skin_cover],
        width,
        height,
        FOOTPRINT_DILATE,
    );
    assert!(mask.iter().any(|pixel| *pixel), "the footprint is empty");
    assert!(
        mask_covers(&mask, &tree_cover),
        "the footprint misses the tree pixel"
    );
    assert!(mask_covers(&mask, &box_cover));
    assert!(mask_covers(&mask, &skin_cover));
    let at = |x: i32, y: i32| mask[(y as u32 * width + x as u32) as usize];
    assert!(at(6, 4), "two pixels west of the tree stays inside the dilation");
    assert!(at(8, 2), "two pixels north of the tree stays inside the dilation");
    assert!(at(10, 6), "the skin pixel's dilation reaches this corner");
    assert!(
        !at(5, 4),
        "three pixels from the tree, and not near the box, stays out"
    );
    // A one-count change is not coverage: the sky must not enter the mask.
    let mut shade = background.clone();
    shade[0] = 11;
    let faint = covered_pixels(&shade, &background, width, height, COVER_DELTA);
    assert!(faint.iter().all(|pixel| !pixel));
    let jump_a = trees.clone();
    let jump_b = background.clone();
    let masked = mean_abs_luma_masked(&jump_a, &jump_b, &mask);
    let whole = mean_abs_luma(&jump_a, &jump_b);
    assert!(
        masked.is_finite() && masked > whole,
        "the footprint mean is not the whole frame"
    );
}

/// RGB rows of `frames` placed left to right. Each frame is tightly packed sRGB RGBA8.
fn side_by_side(frames: &[Vec<u8>], width: u32, height: u32) -> Vec<u8> {
    let across = width as usize * frames.len();
    let mut rgb = vec![0u8; across * height as usize * 3];
    for (slot, frame) in frames.iter().enumerate() {
        let pixels = frame.as_chunks::<4>().0;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let pixel = pixels[y * width as usize + x];
                let at = (y * across + slot * width as usize + x) * 3;
                rgb[at] = pixel[0];
                rgb[at + 1] = pixel[1];
                rgb[at + 2] = pixel[2];
            }
        }
    }
    rgb
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Zlib method 0 (stored blocks). No extra crate: the plates are a measurement artifact.
fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut rest = data;
    while !rest.is_empty() {
        let n = rest.len().min(65535);
        let last = n == rest.len();
        out.push(u8::from(last));
        let len = n as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(&rest[..n]);
        rest = &rest[n..];
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::with_capacity(12 + data.len());
    chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(data);
    let crc = crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    chunk
}

/// 8-bit RGB PNG. Each scanline is a stored filter byte of 0 plus the row.
fn png_rgb(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let stride = width as usize * 3;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in rgb.chunks(stride) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png.extend(png_chunk(b"IHDR", &ihdr));
    png.extend(png_chunk(b"IDAT", &zlib_store(&raw)));
    png.extend(png_chunk(b"IEND", &[]));
    png
}

fn write_png_atomic(path: &std::path::Path, bytes: &[u8]) {
    let tmp = path.with_extension("png.tmp");
    std::fs::write(&tmp, bytes).unwrap_or_else(|err| panic!("write {}: {err}", tmp.display()));
    std::fs::rename(&tmp, path).unwrap_or_else(|err| panic!("rename {}: {err}", path.display()));
}
