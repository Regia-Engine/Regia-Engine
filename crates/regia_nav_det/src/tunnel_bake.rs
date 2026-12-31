// SPDX-License-Identifier: MPL-2.0

//! The tunnel navmesh bake: the seam between the world-geometry compat layer and the deterministic
//! navmesh (spec 121 § 4.2, `TunnelNavBake`).
//!
//! `regia_world_geom::compat::state::TunnelsState<N>` arms a map's tunnels and asks a
//! [`TunnelNavBake`] for its navmesh; [`TunnelNavMeshBake`] is that bake for [`NavMesh`]: one
//! [`Corridor`] per sampled passage (tube, gallery, ramp) and a walkable [`GroundRaster`] from the
//! terrain ([`navmesh_ground`]), baked by [`NavMesh::bake`]. The ramp tops link to the ground at each
//! mouth and the passages join at the junctions, so a route can cross the whole system on the mesh.
//! A host arms [`NavTunnelsState`] (`TunnelsState<NavMesh>`):
//!
//! ```
//! use regia_nav_det::navmesh::{MeshAgent, PolyKind};
//! use regia_nav_det::tunnel_bake::{NavTunnelsState, TunnelNavMeshBake};
//! use regia_world_geom::compat::layout::{LAYOUT_VERSION, SAMPLE_STEP_M, Passage, PassageKind, TunnelLayout};
//! use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
//!
//! let terrain = TerrainSampler::new(HeightGrid::square(4, vec![0; 16]).expect("grid"), 64.0)
//!     .with_zero_counts(0);
//! let layout = TunnelLayout {
//!     map_id: "sample".into(), version: LAYOUT_VERSION, sample_step_m: SAMPLE_STEP_M,
//!     passages: vec![Passage {
//!         id: "corridor".into(), kind: PassageKind::Tube, width_m: 8.0, ceiling_m: 4.0,
//!         points: vec![[-8.0, -8.0, 0.0], [8.0, -8.0, 0.0]],
//!     }],
//!     openings: vec![], junctions: vec![], crawlways: vec![],
//! };
//! let tunnels =
//!     NavTunnelsState::for_layout_with_nav(layout, Some(&terrain), &TunnelNavMeshBake::default());
//! let navmesh = tunnels.navmesh.as_deref().expect("a terrain gives a navmesh");
//! assert!(navmesh.has_tunnels());
//! // A hull route: the hover agent, a tunnel metre at 75 % of a ground metre.
//! let hull = MeshAgent::hover(2.5);
//! if let Some(plan) = navmesh.find_path_scaled([-6.0, -8.0, 0.0], [6.0, -8.0, 0.0], &hull, 75) {
//!     let underground = plan.polys.iter().any(|p| navmesh.poly_kind(*p) == Some(PolyKind::Tunnel));
//!     println!("{} waypoints, underground {underground}", plan.waypoints.len());
//! }
//! ```
//!
//! The bake is a pure function of the sampled layout and the terrain (IEEE `+ - * /` and
//! [`regia_detsim::math::sqrt`] in the source order), so every peer bakes the same bytes and the same
//! [`NavMesh::bake_id`].
//!
//! The module also lets the deterministic grid read the compat terrain: [`TerrainSampler`] implements
//! [`GridGround`] (its own heights, patches and centre), so a host builds the grid and the tunnel
//! layer from the terrain it arms the tunnels with.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_detsim::math;
use regia_world_geom::compat::layout::SampledLayout;
use regia_world_geom::compat::pack::map_dir;
use regia_world_geom::compat::sampler::TerrainSampler;
use regia_world_geom::compat::state::{TunnelNavBake, TunnelsState};

use super::grid::{GridGround, MoveClass, patch_signature};
use super::navmesh::{BakeParts, Corridor, GroundRaster, NAVMESH_SUFFIX, NavMesh};

/// Default cooked tunnel navmesh filename beside `tunnels.json` in a map directory.
pub const TUNNEL_NAVMESH_FILE: &str = "tunnels.detnav";

/// `<root>/assets_regia/maps/<map_id>/tunnels.detnav`, beside `tunnels.json`.
pub fn tunnel_navmesh_path(root: &Path, map_id: &str) -> PathBuf {
    map_dir(root, map_id).join(format!("tunnels{NAVMESH_SUFFIX}"))
}

/// Read the cooked tunnel navmesh bytes for `map_id` under `root`, if present and readable.
pub fn load_cooked_tunnel_navmesh_bytes(root: &Path, map_id: &str) -> Option<Vec<u8>> {
    std::fs::read(tunnel_navmesh_path(root, map_id)).ok()
}

/// Why cooked `.detnav` tunnel navmesh verification failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CookedTunnelNavError {
    /// No terrain was supplied, so the expected bake id cannot be formed.
    #[error("cooked tunnel navmesh requires terrain to verify its bake id")]
    NoTerrain,
    /// The cooked bytes failed [`NavMesh::from_bytes`] (bad magic, version, truncation, or bounds).
    #[error("cooked tunnel navmesh bytes are invalid or unsupported")]
    InvalidBytes,
    /// The cooked mesh's [`NavMesh::bake_id`] does not match the map's sampled tunnels and terrain.
    #[error("cooked tunnel navmesh bake_id {cooked:016x} does not match expected {expected:016x}")]
    BakeIdMismatch {
        /// Bake id stored inside the cooked `.detnav`.
        cooked: u64,
        /// Bake id computed from the current sampled layout and terrain.
        expected: u64,
    },
}

/// The tunnel arm of a host that links the deterministic navmesh: `TunnelsState` with a [`NavMesh`]
/// baked beside the collision mesh (arm it with the `*_with_nav` constructors and
/// [`TunnelNavMeshBake`]).
pub type NavTunnelsState = TunnelsState<NavMesh>;

/// The [`TunnelNavBake`] for [`NavMesh`]: tunnel corridors from the sampled centrelines on a ground
/// raster from the terrain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TunnelNavMeshBake {
    /// The steepest ground (rise over run) the ground raster marks walkable: a hover hull's cliff
    /// limit. Default [`MoveClass::HOVER`]'s `cliff` (0.78), the grid's hover class, so the mesh and
    /// the grid agree on where a hull can stand.
    pub hover_cliff: f32,
}

impl Default for TunnelNavMeshBake {
    fn default() -> Self {
        TunnelNavMeshBake {
            hover_cliff: MoveClass::HOVER.cliff,
        }
    }
}

impl TunnelNavMeshBake {
    /// The bake inputs: one corridor per sampled passage (its floor points, half its width, its
    /// ceiling), the ground raster and the map width. `None` without a terrain (no surface to link to).
    pub fn parts(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<BakeParts> {
        let terrain = terrain?;
        let corridors = sampled
            .passages
            .iter()
            .map(|p| Corridor {
                points: p.samples.iter().map(|s| s.p).collect(),
                half_width_m: p.width_m * 0.5,
                ceiling_m: p.ceiling_m,
            })
            .collect();
        Some(BakeParts {
            ground: Some(navmesh_ground(terrain, self.hover_cliff)),
            corridors,
            extent_m: terrain.width() as f32 * terrain.spacing,
            ..BakeParts::default()
        })
    }

    /// Expected [`NavMesh::bake_id`] for `sampled` and `terrain`, without running the full bake.
    pub fn expected_bake_id(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<u64> {
        let parts = self.parts(sampled, terrain)?;
        Some(NavMesh::bake_id_for(&parts))
    }

    /// Bake the tunnel navmesh and serialize it as cooked `.detnav` bytes (`NVM2`).
    pub fn cook_bytes(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<Vec<u8>> {
        let mesh = self.bake(sampled, terrain)?;
        Some(mesh.to_bytes())
    }

    /// Bake and atomically write `<root>/assets_regia/maps/<map_id>/tunnels.detnav`.
    ///
    /// Writes to a sibling temporary file and renames it into place so concurrent readers never
    /// observe a half-written file. Returns `Ok(Some(bake_id))` when written, or `Ok(None)` when
    /// no terrain was supplied or the bake refused the parts.
    pub fn cook_to_dir(
        &self,
        root: &Path,
        map_id: &str,
        sampled: &SampledLayout,
        terrain: Option<&TerrainSampler>,
    ) -> Result<Option<u64>, std::io::Error> {
        let Some(mesh) = self.bake(sampled, terrain) else {
            return Ok(None);
        };
        let path = tunnel_navmesh_path(root, map_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        static COOK_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = COOK_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_file_name(format!("{TUNNEL_NAVMESH_FILE}.{}.{seq}.tmp", std::process::id()));
        if let Err(err) = std::fs::write(&tmp, mesh.to_bytes()).and_then(|()| std::fs::rename(&tmp, &path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        Ok(Some(mesh.bake_id()))
    }

    /// Decode cooked `.detnav` bytes and verify their [`NavMesh::bake_id`] against `sampled` and
    /// `terrain` without running the load-time polygon bake.
    pub fn load_cooked_verified(
        &self,
        bytes: &[u8],
        sampled: &SampledLayout,
        terrain: Option<&TerrainSampler>,
    ) -> Result<NavMesh, CookedTunnelNavError> {
        let expected = self
            .expected_bake_id(sampled, terrain)
            .ok_or(CookedTunnelNavError::NoTerrain)?;
        let mesh = NavMesh::from_bytes(bytes).ok_or(CookedTunnelNavError::InvalidBytes)?;
        let cooked = mesh.bake_id();
        if cooked != expected {
            return Err(CookedTunnelNavError::BakeIdMismatch { cooked, expected });
        }
        Ok(mesh)
    }
}

/// [`TunnelNavBake`] that loads a cooked `.detnav` tunnel navmesh when present and verified by
/// [`NavMesh::bake_id`], falling back to the load-time [`TunnelNavMeshBake`] otherwise (KI-WD-028,
/// ADR-16508).
///
/// Set [`Self::with_fallback`]`(false)` for a strict cooked-only authority that refuses to bake at
/// load time when the `.detnav` file is missing, corrupt, or drifted.
#[derive(Debug, Clone)]
pub struct CookedTunnelNavBake {
    cooked_bytes: Option<Vec<u8>>,
    fallback: TunnelNavMeshBake,
    allow_fallback: bool,
}

impl CookedTunnelNavBake {
    /// Construct from preloaded `.detnav` bytes (or `None` when absent) and a load-time fallback.
    pub fn from_bytes(cooked_bytes: Option<Vec<u8>>, fallback: TunnelNavMeshBake) -> Self {
        Self {
            cooked_bytes,
            fallback,
            allow_fallback: true,
        }
    }

    /// Load `<root>/assets_regia/maps/<map_id>/tunnels.detnav` if present, keeping `fallback` for
    /// missing or drifted files.
    pub fn from_dir(root: &Path, map_id: &str, fallback: TunnelNavMeshBake) -> Self {
        Self::from_bytes(load_cooked_tunnel_navmesh_bytes(root, map_id), fallback)
    }

    /// Control whether missing, corrupt, or mismatched `.detnav` bytes fall back to baking at load
    /// time (default `true`).
    #[must_use]
    pub fn with_fallback(mut self, allow_fallback: bool) -> Self {
        self.allow_fallback = allow_fallback;
        self
    }

    /// Resolve the tunnel navmesh and report whether it was loaded from the cooked `.detnav` bytes
    /// (`true`) or baked at load time (`false`).
    pub fn resolve(
        &self,
        sampled: &SampledLayout,
        terrain: Option<&TerrainSampler>,
    ) -> Option<(Arc<NavMesh>, bool)> {
        let _span = tracing::trace_span!("cooked_tunnel_navmesh_resolve").entered();
        if let Some(bytes) = self.cooked_bytes.as_deref() {
            match self.fallback.load_cooked_verified(bytes, sampled, terrain) {
                Ok(mesh) => return Some((Arc::new(mesh), true)),
                Err(err) => {
                    tracing::warn!("cooked tunnel navmesh rejected ({err})");
                }
            }
        }
        if self.allow_fallback {
            self.fallback.bake(sampled, terrain).map(|mesh| (mesh, false))
        } else {
            None
        }
    }
}

impl TunnelNavBake for CookedTunnelNavBake {
    type Mesh = NavMesh;

    fn bake(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<Arc<NavMesh>> {
        self.resolve(sampled, terrain).map(|(mesh, _)| mesh)
    }
}

impl TunnelNavBake for TunnelNavMeshBake {
    type Mesh = NavMesh;

    /// Bakes the navmesh from the sampled centrelines (tube, gallery and ramp corridors) plus a
    /// walkable ground raster from the terrain. `None` without a terrain (no surface to link to) or
    /// when [`NavMesh::bake`] refuses the parts. Deterministic: a pure function of the map data.
    fn bake(&self, sampled: &SampledLayout, terrain: Option<&TerrainSampler>) -> Option<Arc<NavMesh>> {
        let _span = tracing::trace_span!("tunnel_navmesh_bake").entered();
        let parts = self.parts(sampled, terrain)?;
        NavMesh::bake(&parts).ok().map(Arc::new)
    }
}

/// The surface navmesh raster from the terrain: one cell per terrain sample, walkable where a hover
/// hull can stand (the central-difference slope at or under `hover_cliff`, as the grid's hover cost
/// reads it). The base heightfield is used, not the baked ground patches: a mouth funnel lowers the
/// drawn ground into the open cut for the floor query, but the navmesh walks the ramp corridors there,
/// so the surface stays the flat ground the ramp tops link to.
pub fn navmesh_ground(terrain: &TerrainSampler, hover_cliff: f32) -> GroundRaster {
    let (w, h) = (terrain.width(), terrain.height());
    let cell_m = terrain.spacing;
    let (origin_x, origin_z) = (-terrain.half_x, -terrain.half_z);
    let mut height = vec![0.0f32; w * h];
    for z in 0..h {
        for x in 0..w {
            height[z * w + x] = terrain.height_at_index(x, z);
        }
    }
    let cliff = hover_cliff;
    let mut walk = vec![false; w * h];
    for z in 0..h {
        for x in 0..w {
            let (xa, xb) = (x.saturating_sub(1), (x + 1).min(w - 1));
            let (za, zb) = (z.saturating_sub(1), (z + 1).min(h - 1));
            // det-scan: allow(std_float_fn): `(xb - xa)` is a usize span, `Ord::max`, not a float order method.
            let gx = (height[z * w + xb] - height[z * w + xa]) / (cell_m * (xb - xa).max(1) as f32);
            // det-scan: allow(std_float_fn): `(zb - za)` is a usize span, `Ord::max`, not a float order method.
            let gz = (height[zb * w + x] - height[za * w + x]) / (cell_m * (zb - za).max(1) as f32);
            let steep = math::sqrt(gx * gx + gz * gz);
            walk[z * w + x] = steep <= cliff;
        }
    }
    GroundRaster {
        cols: w,
        rows: h,
        step_m: cell_m,
        origin_x,
        origin_z,
        walk,
        height,
    }
}

/// The compat terrain as the grid's ground: its samples (centre height subtracted), its half extents,
/// and its baked patches (a patch only lowers the ground; the grid flags the cells it lowers).
impl GridGround for TerrainSampler {
    fn cols(&self) -> usize {
        self.width()
    }
    fn rows(&self) -> usize {
        self.height()
    }
    fn spacing(&self) -> f32 {
        self.spacing
    }
    fn half_x(&self) -> f32 {
        self.half_x
    }
    fn half_z(&self) -> f32 {
        self.half_z
    }
    fn center_height(&self) -> f32 {
        self.center_height
    }
    fn height_at_index(&self, x: usize, z: usize) -> f32 {
        TerrainSampler::height_at_index(self, x, z)
    }
    fn height_at_world(&self, x: f32, z: f32) -> f32 {
        TerrainSampler::height_at_world(self, x, z)
    }
    fn has_patches(&self) -> bool {
        !self.patches.is_empty()
    }
    fn patch_signature(&self) -> u64 {
        patch_signature(
            self.patches
                .iter()
                .map(|p| (p.cols, p.rows, p.heights.as_slice())),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use regia_world_geom::compat::layout::{
        LAYOUT_VERSION, Opening, Passage, PassageKind, SAMPLE_STEP_M, TunnelLayout,
    };
    use regia_world_geom::compat::pack::parse_tunnels;
    use regia_world_geom::compat::sampler::HeightGrid;

    use super::*;
    use crate::navmesh::{MeshAgent, PolyKind};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root() -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("regia-navdet-cooked-{}-{seq}", std::process::id()))
    }

    fn sample_terrain_and_layout() -> (TerrainSampler, TunnelLayout) {
        let terrain =
            TerrainSampler::new(HeightGrid::square(8, vec![0; 64]).expect("grid"), 64.0).with_zero_counts(0);
        let layout = TunnelLayout {
            map_id: "cooked_sample".into(),
            version: LAYOUT_VERSION,
            sample_step_m: SAMPLE_STEP_M,
            passages: vec![Passage {
                id: "corridor".into(),
                kind: PassageKind::Tube,
                width_m: 8.0,
                ceiling_m: 4.0,
                points: vec![[-12.0, -8.0, 0.0], [12.0, -8.0, 0.0]],
            }],
            openings: Vec::new(),
            junctions: Vec::new(),
            crawlways: Vec::new(),
        };
        (terrain, layout)
    }

    #[test]
    fn kib_nav_request_layers_cooked_tunnel_navmesh_matches_load_bake() {
        let (terrain, layout) = sample_terrain_and_layout();
        let sampled = layout.sample(Some(&terrain));
        let bake = TunnelNavMeshBake::default();
        let live = bake.bake(&sampled, Some(&terrain)).expect("live bake");
        let root = temp_root();
        let cooked_id = bake
            .cook_to_dir(&root, "cooked_sample", &sampled, Some(&terrain))
            .expect("write cooked")
            .expect("bake id");
        assert_eq!(cooked_id, live.bake_id());
        assert_eq!(
            bake.expected_bake_id(&sampled, Some(&terrain)),
            Some(live.bake_id())
        );

        let loader = CookedTunnelNavBake::from_dir(&root, "cooked_sample", bake);
        let (loaded, from_cooked) = loader.resolve(&sampled, Some(&terrain)).expect("load cooked");
        assert!(from_cooked, "must load from cooked .detnav without baking");
        assert_eq!(loaded.bake_id(), live.bake_id());
        assert_eq!(loaded.to_bytes(), live.to_bytes());

        // Arming through TunnelsState uses the cooked loader seamlessly.
        let armed = NavTunnelsState::for_layout_with_nav(layout.clone(), Some(&terrain), &loader);
        let armed_mesh = armed.navmesh.as_deref().expect("armed cooked navmesh");
        assert_eq!(armed_mesh.to_bytes(), live.to_bytes());

        // Corrupt bytes: strict mode refuses; fallback mode bakes at load.
        let corrupt = CookedTunnelNavBake::from_bytes(Some(b"not-a-detnav".to_vec()), bake);
        assert!(
            corrupt
                .clone()
                .with_fallback(false)
                .resolve(&sampled, Some(&terrain))
                .is_none()
        );
        let (rebuilt, from_cooked_fallback) = corrupt
            .resolve(&sampled, Some(&terrain))
            .expect("fallback rebuild");
        assert!(!from_cooked_fallback);
        assert_eq!(rebuilt.to_bytes(), live.to_bytes());

        // Mismatched bake id (different terrain) is refused in strict mode and falls back otherwise.
        let other_terrain = TerrainSampler::new(HeightGrid::square(8, vec![320; 64]).expect("grid"), 64.0)
            .with_zero_counts(0);
        let err = bake
            .load_cooked_verified(&live.to_bytes(), &sampled, Some(&other_terrain))
            .expect_err("drifted terrain must be refused");
        assert!(matches!(err, CookedTunnelNavError::BakeIdMismatch { .. }));
        assert!(
            loader
                .clone()
                .with_fallback(false)
                .resolve(&sampled, Some(&other_terrain))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR-16508: test thread verifies cooked .detnav bytes match across threads"
    )]
    fn kib_nav_request_layers_cooked_bytes_are_bit_identical_across_threads() {
        let (terrain, layout) = sample_terrain_and_layout();
        let sampled = layout.sample(Some(&terrain));
        let bake = TunnelNavMeshBake::default();
        let bytes_a = bake.cook_bytes(&sampled, Some(&terrain)).expect("cook a");
        let sampled_t = sampled.clone();
        let terrain_t = terrain.clone();
        let bytes_b =
            std::thread::spawn(move || bake.cook_bytes(&sampled_t, Some(&terrain_t)).expect("cook b"))
                .join()
                .expect("join");
        assert_eq!(bytes_a, bytes_b);
    }

    fn flat_terrain(width_m: f32) -> TerrainSampler {
        TerrainSampler::new(HeightGrid::square(8, vec![0; 64]).expect("grid"), width_m).with_zero_counts(0)
    }

    fn sample_layout(map_id: &str, floor_y: f32) -> TunnelLayout {
        TunnelLayout {
            map_id: map_id.into(),
            version: LAYOUT_VERSION,
            sample_step_m: SAMPLE_STEP_M,
            passages: vec![
                Passage {
                    id: "ramp_w".into(),
                    kind: PassageKind::Ramp,
                    width_m: 12.0,
                    ceiling_m: 6.0,
                    points: vec![[-16.0, floor_y, 0.0], [-28.0, 0.0, 0.0]],
                },
                Passage {
                    id: "tube".into(),
                    kind: PassageKind::Tube,
                    width_m: 12.0,
                    ceiling_m: 6.0,
                    points: vec![[-16.0, floor_y, 0.0], [16.0, floor_y, 0.0]],
                },
                Passage {
                    id: "ramp_e".into(),
                    kind: PassageKind::Ramp,
                    width_m: 12.0,
                    ceiling_m: 6.0,
                    points: vec![[16.0, floor_y, 0.0], [28.0, 0.0, 0.0]],
                },
            ],
            openings: vec![
                Opening {
                    id: "west".into(),
                    kind: "portal".into(),
                    ramp: "ramp_w".into(),
                    top: [-28.0, 0.0, 0.0],
                },
                Opening {
                    id: "east".into(),
                    kind: "portal".into(),
                    ramp: "ramp_e".into(),
                    top: [28.0, 0.0, 0.0],
                },
            ],
            junctions: Vec::new(),
            crawlways: Vec::new(),
        }
    }

    /// Cooking a tunnel `.detnav` file to disk and arming `NavTunnelsState` via
    /// `CookedTunnelNavBake` loads the verified `.detnav` without load-time baking and produces
    /// byte-identical navmesh wire bytes, bake id, and routes.
    #[test]
    fn kib_nav_request_layers_cooked_detnav_roundtrip_and_consumer_route() {
        let root = temp_root();
        let terrain = flat_terrain(128.0);
        let layout = sample_layout("cooked_map", -8.0);
        let sampled = layout.sample(Some(&terrain));
        let baker = TunnelNavMeshBake::default();

        let direct = NavTunnelsState::for_layout_with_nav(layout.clone(), Some(&terrain), &baker);
        let direct_mesh = direct.navmesh.as_deref().expect("direct navmesh");

        // Cook `.detnav` to the conventional map directory and verify expected_bake_id matches.
        let expected_id = baker
            .expected_bake_id(&sampled, Some(&terrain))
            .expect("expected bake id");
        assert_eq!(expected_id, direct_mesh.bake_id());
        let cooked_id = baker
            .cook_to_dir(&root, "cooked_map", &sampled, Some(&terrain))
            .expect("cooked file written")
            .expect("a terrain gives a navmesh");
        assert_eq!(cooked_id, direct_mesh.bake_id());
        let detnav_path = tunnel_navmesh_path(&root, "cooked_map");
        assert!(detnav_path.is_file(), "cooked .detnav file exists");

        // Strict cooked-only arming from splines and from baked `tunnels.json`.
        let strict_loader = CookedTunnelNavBake::from_dir(&root, "cooked_map", baker).with_fallback(false);
        let armed = NavTunnelsState::for_layout_with_nav(layout.clone(), Some(&terrain), &strict_loader);
        let armed_mesh = armed.navmesh.as_deref().expect("cooked navmesh armed");
        assert_eq!(armed_mesh.bake_id(), direct_mesh.bake_id());
        assert_eq!(armed_mesh.to_bytes(), direct_mesh.to_bytes());

        let baked_json = layout.export_json(Some(&terrain));
        let baked_file = parse_tunnels(&baked_json).expect("baked file parses");
        let strict_from_baked =
            CookedTunnelNavBake::from_dir(&root, "cooked_map", baker).with_fallback(false);
        let armed_from_baked =
            NavTunnelsState::from_baked_with_nav(&baked_file, &terrain, &strict_from_baked);
        assert_eq!(
            armed_from_baked
                .navmesh
                .as_deref()
                .expect("from_baked cooked navmesh")
                .to_bytes(),
            direct_mesh.to_bytes()
        );

        // Full `load_tunnels` consumer path: `tunnels.json` + `tunnels.detnav` in the same map dir.
        let map_root = map_dir(&root, "cooked_map");
        std::fs::write(map_root.join("tunnels.json"), &baked_json).expect("write tunnels.json");
        let loader_strict = CookedTunnelNavBake::from_dir(&root, "cooked_map", baker).with_fallback(false);
        let via_load_tunnels = regia_world_geom::compat::pack::load_tunnels(
            &root,
            "cooked_map",
            Some(&terrain),
            |file, t| NavTunnelsState::from_baked_with_nav(file, t, &loader_strict),
            |_, _| panic!("expected baked tunnels.json path"),
        )
        .expect("load_tunnels armed");
        assert_eq!(
            via_load_tunnels
                .navmesh
                .as_deref()
                .expect("load_tunnels cooked navmesh")
                .to_bytes(),
            direct_mesh.to_bytes()
        );

        // Consumer check: routes through the tunnel match the freshly baked navmesh identically.
        let hull = MeshAgent::hover(2.5);
        let plan_direct = direct_mesh
            .find_path_scaled([-14.0, -8.0, 0.0], [14.0, -8.0, 0.0], &hull, 75)
            .expect("direct tunnel route");
        let plan_cooked = armed_mesh
            .find_path_scaled([-14.0, -8.0, 0.0], [14.0, -8.0, 0.0], &hull, 75)
            .expect("cooked tunnel route");
        assert_eq!(plan_cooked.waypoints, plan_direct.waypoints);
        assert_eq!(plan_cooked.polys, plan_direct.polys);
        assert!(
            plan_cooked
                .polys
                .iter()
                .any(|p| armed_mesh.poly_kind(*p) == Some(PolyKind::Tunnel))
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Missing terrain, a missing file, corrupt bytes and a drifted layout are each refused; a strict
    /// loader then gives no navmesh and a fallback loader bakes the current layout.
    #[test]
    fn kib_nav_request_layers_cooked_detnav_refusal_and_fallback() {
        let root = temp_root();
        let terrain = flat_terrain(128.0);
        let sampled_a = sample_layout("refusal_map", -8.0).sample(Some(&terrain));
        let sampled_b = sample_layout("refusal_map", -10.0).sample(Some(&terrain));
        let baker = TunnelNavMeshBake::default();

        assert_eq!(baker.cook_bytes(&sampled_a, None), None);
        assert_eq!(
            baker
                .cook_to_dir(&root, "refusal_map", &sampled_a, None)
                .expect("nothing to write"),
            None
        );
        assert!(!tunnel_navmesh_path(&root, "refusal_map").exists());
        assert_eq!(
            baker.load_cooked_verified(b"NVM2", &sampled_a, None).err(),
            Some(CookedTunnelNavError::NoTerrain)
        );
        assert_eq!(
            baker
                .load_cooked_verified(b"corrupt-detnav-bytes", &sampled_a, Some(&terrain))
                .err(),
            Some(CookedTunnelNavError::InvalidBytes)
        );
        let bytes_a = baker.cook_bytes(&sampled_a, Some(&terrain)).expect("cook");
        let id_a = baker.expected_bake_id(&sampled_a, Some(&terrain)).expect("id a");
        let id_b = baker.expected_bake_id(&sampled_b, Some(&terrain)).expect("id b");
        assert_eq!(
            baker
                .load_cooked_verified(&bytes_a, &sampled_b, Some(&terrain))
                .err(),
            Some(CookedTunnelNavError::BakeIdMismatch {
                cooked: id_a,
                expected: id_b
            })
        );

        let missing = CookedTunnelNavBake::from_dir(&root, "missing_map", baker);
        let corrupt = CookedTunnelNavBake::from_bytes(Some(b"corrupt".to_vec()), baker);
        let drifted = CookedTunnelNavBake::from_bytes(Some(bytes_a), baker);
        for (name, loader) in [("missing", missing), ("corrupt", corrupt), ("drifted", drifted)] {
            let strict = loader.clone().with_fallback(false);
            assert!(strict.resolve(&sampled_b, Some(&terrain)).is_none(), "{name}");
            let (mesh, from_cooked) = loader
                .resolve(&sampled_b, Some(&terrain))
                .expect("fallback bakes at load");
            assert!(!from_cooked, "{name}");
            assert_eq!(mesh.bake_id(), id_b, "{name}");
        }
    }
}
