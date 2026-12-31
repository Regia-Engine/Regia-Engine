// SPDX-License-Identifier: MPL-2.0
//! Cooked material graphs: what the cook writes into the cache and the pak, and what a shipped
//! game loads.
//!
//! The cook compiles every `.matgraph.ron` and every `.matinst.ron` and validates the generated
//! code in every host shader ([`regia_render::surface_graph::validate_graph_code`]). Version 2
//! stores one permutation per distinct render-tier switch set (ADR-10496 (5)). The top-level
//! WGSL stays the no-tier compile (instance overrides, then declared defaults). A version 1
//! payload migrates to that table by repeating its single permutation on every tier. Loading
//! is a postcard decode: no graph compile and no WGSL validation at run time.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_asset::AssetId;
use regia_render::surface_graph::{
    GRAPH_PARAM_SLOTS, GRAPH_TEXTURE_SLOTS, GraphCode, GraphTexture, SurfaceGraph,
};
use regia_render::{LabMaterial, LabTexture};
use serde::{Deserialize, Serialize};

use crate::compile::{CompileErrors, compile_with, default_params, tier_overrides};
use crate::format::{ColorSpace, MaterialGraph, SWITCH_TIER_NAMES, Shading, valid_switch_tier};
use crate::instance::{InstanceError, MaterialInstance};
use crate::quality::{MaterialQualityScheme, QUALITY_LEVEL_NAMES, is_quality_level};

/// Version of the cooked payload ([`CookedMaterialGraph::version`]).
///
/// Version 1 is one permutation (the switch defaults and the instance overrides) used on every
/// tier. Version 2 adds [`CookedMaterialGraph::permutations`].
pub const COOKED_MATGRAPH_VERSION: u32 = 2;

/// Type path recorded in the cooked header and the manifest.
pub const COOKED_MATGRAPH_TYPE_PATH: &str = "regia_matgraph::CookedMaterialGraph";

/// A cooked graph could not be built or read.
#[derive(Debug, thiserror::Error)]
pub enum CookedGraphError {
    /// The graph does not compile.
    #[error(transparent)]
    Compile(#[from] CompileErrors),
    /// The instance does not fit its parent.
    #[error(transparent)]
    Instance(#[from] InstanceError),
    /// Postcard encode/decode.
    #[error("cooked material graph: {0}")]
    Postcard(#[from] postcard::Error),
    /// The payload is newer than this engine.
    #[error("cooked material graph v{found} is newer than this engine (v{COOKED_MATGRAPH_VERSION}); recook")]
    NewerVersion {
        /// Version in the payload.
        found: u32,
    },
    /// The parameter block has the wrong size.
    #[error("cooked material graph has {0} parameter slots, expected {GRAPH_PARAM_SLOTS}")]
    ParamSlots(usize),
    /// A texture slot is out of range.
    #[error("cooked material graph binds texture slot {0}")]
    TextureSlot(u8),
    /// A shading value or a parameter is NaN or infinite, or the vertex offset is negative.
    #[error("cooked material graph has an invalid value for `{0}`")]
    BadValue(&'static str),
    /// A permutation names a tier that is not a render tier.
    #[error("cooked material graph tier `{0}` is not a render tier")]
    UnknownTier(String),
    /// The same render tier is listed on more than one permutation.
    #[error("cooked material graph tier `{0}` is listed twice")]
    DuplicateTier(String),
    /// A level branch is not a quality level.
    #[error("cooked material graph level `{0}` is not a quality level")]
    UnknownLevel(String),
    /// A level branch points past the permutation table.
    #[error("cooked material graph level `{level}` points at permutation {index}")]
    BadBranch {
        /// Quality level name.
        level: String,
        /// Permutation index in the payload.
        index: u32,
    },
    /// The quality scheme passed to the cook is not usable.
    #[error("cooked material graph scheme: {0}")]
    Scheme(String),
}

/// One cooked switch permutation and the render tiers that share it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CookedTierPermutation {
    /// Render tiers ([`SWITCH_TIER_NAMES`]) that compile to this permutation.
    pub tiers: Vec<String>,
    /// Generated `material_surface`.
    pub surface_wgsl: String,
    /// Generated `material_vertex_offset`, if the graph offsets positions.
    pub vertex_wgsl: Option<String>,
    /// Reads the second UV set.
    pub uses_uv1: bool,
    /// Reads time.
    pub uses_time: bool,
    /// Texture bindings of this permutation (a switch can drop a sample).
    pub textures: Vec<CookedGraphTexture>,
    /// Switch values of this permutation.
    pub switches: BTreeMap<String, bool>,
}

/// One texture binding of a cooked graph.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CookedGraphTexture {
    /// Texture slot (`regia_render::surface_graph::GRAPH_TEXTURE_BINDINGS`).
    pub slot: u8,
    /// Sampled as sRGB colour.
    pub srgb: bool,
    /// Cooked RGBA8 image (`regia_asset::CookedImage`); `None` binds white.
    pub image: Option<AssetId>,
    /// The project-relative source path (diagnostics).
    pub path: String,
}

/// A compiled, validated graph permutation with its parameter values and texture bindings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CookedMaterialGraph {
    /// [`COOKED_MATGRAPH_VERSION`].
    pub version: u32,
    /// Display name.
    pub name: String,
    /// Generated `material_surface`.
    pub surface_wgsl: String,
    /// Generated `material_vertex_offset`, if the graph offsets positions.
    pub vertex_wgsl: Option<String>,
    /// Reads the second UV set.
    pub uses_uv1: bool,
    /// Reads time.
    pub uses_time: bool,
    /// Parameter block (16 `vec4`s, slot 0 = built-ins, written by the renderer's clock).
    pub params: Vec<[f32; 4]>,
    /// Texture bindings.
    pub textures: Vec<CookedGraphTexture>,
    /// Lighting response and render state.
    pub shading: Shading,
    /// Switch values of the no-tier compile (instance overrides, then declared defaults).
    pub switches: BTreeMap<String, bool>,
    /// One entry per distinct tier switch set. Empty only for a payload built in memory by a
    /// test that does not cook; a cook and a migrated version-1 payload always fill it.
    pub permutations: Vec<CookedTierPermutation>,
    /// Quality level name → index into [`Self::permutations`].
    pub level_branches: BTreeMap<String, u32>,
    /// Quality level whose permutation a reload draws (`high` when a version-1 payload migrates).
    pub selected_level: String,
}

impl CookedMaterialGraph {
    /// Compiles and validates `graph` (function files already resolved) for `instance` (or the
    /// graph's own defaults) and one permutation per distinct render-tier switch set. `image`
    /// maps a texture's project-relative path to its cooked image id (`None`: bind white) and
    /// is called once per path.
    ///
    /// # Errors
    ///
    /// [`CookedGraphError::Compile`] or [`CookedGraphError::Instance`]. A tier that fails to
    /// compile returns `Err` and no graph.
    pub fn cook(
        graph: &MaterialGraph,
        instance: Option<&MaterialInstance>,
        image: &mut dyn FnMut(&str) -> Option<AssetId>,
    ) -> Result<Self, CookedGraphError> {
        Self::cook_with_scheme(graph, instance, None, image)
    }

    /// [`Self::cook`] using `scheme` for [`Self::level_branches`] and [`Self::selected_level`].
    /// `None` is the default two-tier scheme (high and medium → `DesktopHigh`, low and lowest →
    /// `MobileLow`). Every render tier is still grouped, not only the two the scheme names.
    ///
    /// # Errors
    ///
    /// [`CookedGraphError`]. An invalid scheme or a failed tier compile does not return a graph.
    pub fn cook_with_scheme(
        graph: &MaterialGraph,
        instance: Option<&MaterialInstance>,
        scheme: Option<&MaterialQualityScheme>,
        image: &mut dyn FnMut(&str) -> Option<AssetId>,
    ) -> Result<Self, CookedGraphError> {
        let scheme = match scheme {
            Some(scheme) => {
                scheme
                    .validate()
                    .map_err(|err| CookedGraphError::Scheme(err.to_string()))?;
                scheme.clone()
            }
            None => MaterialQualityScheme::default(),
        };
        let empty = BTreeMap::new();
        let switches = instance.map_or(&empty, |i| &i.switches);
        let base_switches = tier_overrides(graph, switches, None)?;
        let mut groups: Vec<(BTreeMap<String, bool>, Vec<String>)> = Vec::new();
        for tier in SWITCH_TIER_NAMES {
            let merged = tier_overrides(graph, switches, Some(tier))?;
            if let Some((_, tiers)) = groups.iter_mut().find(|(map, _)| *map == merged) {
                tiers.push((*tier).to_string());
            } else {
                groups.push((merged, vec![(*tier).to_string()]));
            }
        }
        let params = match instance {
            Some(instance) => instance.param_block(graph, 0.0)?,
            None => default_params(graph, 0.0),
        };
        let mut seen: BTreeMap<String, Option<AssetId>> = BTreeMap::new();
        let mut permutations = Vec::with_capacity(groups.len());
        let mut base_compiled = None;
        for (map, tiers) in groups {
            let compiled = compile_with(graph, &map)?;
            if map == base_switches {
                base_compiled = Some(compiled.clone());
            }
            permutations.push(permutation_from(
                graph, instance, &compiled, tiers, image, &mut seen,
            ));
        }
        let compiled = match base_compiled {
            Some(compiled) => compiled,
            None => compile_with(graph, &base_switches)?,
        };
        let textures = bind_textures(graph, instance, &compiled.textures, image, &mut seen);
        let mut level_branches = BTreeMap::new();
        for level in QUALITY_LEVEL_NAMES {
            let tier = scheme
                .tier_for_level(level)
                .map_err(|err| CookedGraphError::Scheme(err.to_string()))?;
            let index = permutations
                .iter()
                .position(|perm| perm.tiers.iter().any(|name| name == tier))
                .ok_or_else(|| CookedGraphError::UnknownTier(tier.to_string()))?;
            let index = u32::try_from(index).map_err(|_| CookedGraphError::BadBranch {
                level: (*level).to_string(),
                index: u32::MAX,
            })?;
            level_branches.insert((*level).to_string(), index);
        }
        let cooked = Self {
            version: COOKED_MATGRAPH_VERSION,
            name: instance.map_or_else(|| graph.name.clone(), |i| i.parent.clone()),
            surface_wgsl: compiled.wgsl.to_string(),
            vertex_wgsl: compiled.vertex_wgsl.as_deref().map(str::to_string),
            uses_uv1: compiled.uses_uv1,
            uses_time: compiled.uses_time,
            params: params.to_vec(),
            textures,
            shading: graph.shading,
            switches: compiled.switches.clone(),
            permutations,
            level_branches,
            selected_level: scheme.selected.clone(),
        };
        cooked.check_table()?;
        Ok(cooked)
    }

    /// Postcard bytes (the cooked payload, version [`COOKED_MATGRAPH_VERSION`]).
    ///
    /// # Errors
    ///
    /// [`CookedGraphError::Postcard`].
    pub fn to_postcard(&self) -> Result<Vec<u8>, CookedGraphError> {
        Ok(postcard::to_allocvec(self)?)
    }

    /// Postcard bytes of the top-level fields as a version-1 payload (one permutation, no tier
    /// table). [`Self::from_postcard`] migrates those bytes back to version 2.
    ///
    /// # Errors
    ///
    /// [`CookedGraphError::Postcard`].
    pub fn to_postcard_v1(&self) -> Result<Vec<u8>, CookedGraphError> {
        let v1 = CookedMaterialGraphV1 {
            version: 1,
            name: self.name.clone(),
            surface_wgsl: self.surface_wgsl.clone(),
            vertex_wgsl: self.vertex_wgsl.clone(),
            uses_uv1: self.uses_uv1,
            uses_time: self.uses_time,
            params: self.params.clone(),
            textures: self.textures.clone(),
            shading: self.shading,
            switches: self.switches.clone(),
        };
        Ok(postcard::to_allocvec(&v1)?)
    }

    /// Decodes a cooked payload. Version 1 migrates onto every render tier. A newer version is
    /// refused before the body is decoded, and `bytes` is not written. Bytes after the payload do
    /// not decode.
    ///
    /// # Errors
    ///
    /// [`CookedGraphError`].
    pub fn from_postcard(bytes: &[u8]) -> Result<Self, CookedGraphError> {
        let (version, _) = postcard::take_from_bytes::<u32>(bytes)?;
        if version > COOKED_MATGRAPH_VERSION {
            return Err(CookedGraphError::NewerVersion { found: version });
        }
        let (mut cooked, remaining) = if version <= 1 {
            let (legacy, remaining) = postcard::take_from_bytes::<CookedMaterialGraphV1>(bytes)?;
            (Self::from_v1(legacy), remaining)
        } else {
            postcard::take_from_bytes::<Self>(bytes)?
        };
        if !remaining.is_empty() {
            return Err(postcard::Error::DeserializeBadEncoding.into());
        }
        // A graph cooked before the rename to Regia Engine imports the engine's shader modules
        // under the legacy name (`<old name>::pbr::surface`); spell them as the renamed library
        // defines them (ADR-1429).
        rename_wgsl(&mut cooked.surface_wgsl);
        if let Some(vertex) = cooked.vertex_wgsl.as_mut() {
            rename_wgsl(vertex);
        }
        for perm in &mut cooked.permutations {
            rename_wgsl(&mut perm.surface_wgsl);
            if let Some(vertex) = perm.vertex_wgsl.as_mut() {
                rename_wgsl(vertex);
            }
        }
        if cooked.params.len() != GRAPH_PARAM_SLOTS {
            return Err(CookedGraphError::ParamSlots(cooked.params.len()));
        }
        if let Some(bad) = cooked
            .textures
            .iter()
            .chain(cooked.permutations.iter().flat_map(|perm| perm.textures.iter()))
            .find(|t| usize::from(t.slot) >= GRAPH_TEXTURE_SLOTS)
        {
            return Err(CookedGraphError::TextureSlot(bad.slot));
        }
        cooked.check_values()?;
        cooked.check_table()?;
        Ok(cooked)
    }

    /// Replaces `self` only after `bytes` decodes. A refusal leaves `self` unchanged.
    ///
    /// # Errors
    ///
    /// [`CookedGraphError`].
    pub fn reload_from_postcard(&mut self, bytes: &[u8]) -> Result<(), CookedGraphError> {
        let next = Self::from_postcard(bytes)?;
        *self = next;
        Ok(())
    }

    /// The permutation that lists `tier`.
    #[must_use]
    pub fn permutation_for_tier(&self, tier: &str) -> Option<&CookedTierPermutation> {
        self.permutations
            .iter()
            .find(|perm| perm.tiers.iter().any(|name| name == tier))
    }

    /// The permutation [`Self::level_branches`] selects for `level`.
    #[must_use]
    pub fn permutation_for_level(&self, level: &str) -> Option<&CookedTierPermutation> {
        let index = self.level_branches.get(level).copied()?;
        self.permutations.get(usize::try_from(index).ok()?)
    }

    /// The permutation a reload draws: [`Self::selected_level`], or the top-level fields when
    /// the table is empty.
    #[must_use]
    pub fn active_permutation(&self) -> Option<&CookedTierPermutation> {
        if self.permutations.is_empty() {
            return None;
        }
        self.permutation_for_level(&self.selected_level)
            .or_else(|| self.permutations.first())
    }

    fn from_v1(v1: CookedMaterialGraphV1) -> Self {
        let perm = CookedTierPermutation {
            tiers: SWITCH_TIER_NAMES.iter().map(|tier| (*tier).to_string()).collect(),
            surface_wgsl: v1.surface_wgsl.clone(),
            vertex_wgsl: v1.vertex_wgsl.clone(),
            uses_uv1: v1.uses_uv1,
            uses_time: v1.uses_time,
            textures: v1.textures.clone(),
            switches: v1.switches.clone(),
        };
        let mut level_branches = BTreeMap::new();
        for level in QUALITY_LEVEL_NAMES {
            level_branches.insert((*level).to_string(), 0);
        }
        Self {
            version: COOKED_MATGRAPH_VERSION,
            name: v1.name,
            surface_wgsl: v1.surface_wgsl,
            vertex_wgsl: v1.vertex_wgsl,
            uses_uv1: v1.uses_uv1,
            uses_time: v1.uses_time,
            params: v1.params,
            textures: v1.textures,
            shading: v1.shading,
            switches: v1.switches,
            permutations: vec![perm],
            level_branches,
            selected_level: "high".to_string(),
        }
    }

    /// Rejects non-finite shading values and parameters and a negative vertex offset (a
    /// shipped game never compiles, so a damaged payload is caught here).
    fn check_values(&self) -> Result<(), CookedGraphError> {
        let sh = &self.shading;
        let mut values = vec![
            ("clearcoat", sh.clearcoat),
            ("clearcoat_roughness", sh.clearcoat_roughness),
            ("anisotropy", sh.anisotropy),
            ("anisotropy_rotation", sh.anisotropy_rotation),
        ];
        if let crate::format::GraphAlphaMode::Mask(cutoff) = sh.alpha_mode {
            values.push(("alpha cutoff", cutoff));
        }
        for (what, value) in values {
            if !value.is_finite() {
                return Err(CookedGraphError::BadValue(what));
            }
        }
        if !sh.max_vertex_offset.is_finite() || sh.max_vertex_offset < 0.0 {
            return Err(CookedGraphError::BadValue("max_vertex_offset"));
        }
        if self.params.iter().flatten().any(|v| !v.is_finite()) {
            return Err(CookedGraphError::BadValue("params"));
        }
        Ok(())
    }

    /// Refuses an unknown or repeated tier and a level branch that does not name a permutation.
    /// An empty permutation table (an in-memory payload that was not cooked) is allowed.
    fn check_table(&self) -> Result<(), CookedGraphError> {
        if self.permutations.is_empty() {
            if !self.selected_level.is_empty() && !is_quality_level(&self.selected_level) {
                return Err(CookedGraphError::UnknownLevel(self.selected_level.clone()));
            }
            return Ok(());
        }
        let mut seen = BTreeMap::<String, ()>::new();
        for perm in &self.permutations {
            for tier in &perm.tiers {
                if !valid_switch_tier(tier) {
                    return Err(CookedGraphError::UnknownTier(tier.clone()));
                }
                if seen.insert(tier.clone(), ()).is_some() {
                    return Err(CookedGraphError::DuplicateTier(tier.clone()));
                }
            }
        }
        if !is_quality_level(&self.selected_level) {
            return Err(CookedGraphError::UnknownLevel(self.selected_level.clone()));
        }
        for (level, index) in &self.level_branches {
            if !is_quality_level(level) {
                return Err(CookedGraphError::UnknownLevel(level.clone()));
            }
            if self
                .permutations
                .get(usize::try_from(*index).unwrap_or(usize::MAX))
                .is_none()
            {
                return Err(CookedGraphError::BadBranch {
                    level: level.clone(),
                    index: *index,
                });
            }
        }
        Ok(())
    }

    /// The code fields as the renderer keys them.
    #[must_use]
    pub fn code(&self) -> GraphCode {
        GraphCode {
            surface: self.surface_wgsl.as_str().into(),
            vertex: self.vertex_wgsl.as_deref().map(Arc::from),
            uv1: self.uses_uv1,
        }
    }

    /// The code a shipped game draws: [`Self::active_permutation`]'s, or [`Self::code`] when the
    /// permutation table is empty. The renderer builds a graph's pipeline set from this code, so
    /// the cook's permutation list, its budgets and its binding checks key a graph by it.
    #[must_use]
    pub fn active_code(&self) -> GraphCode {
        match self.active_permutation() {
            Some(permutation) => permutation.code(),
            None => self.code(),
        }
    }

    /// The runtime material of the no-tier compile: `images` maps a texture slot to its pixels
    /// (a missing slot binds white).
    #[must_use]
    pub fn to_material(&self, images: &BTreeMap<u8, LabTexture>) -> LabMaterial {
        self.material_from(
            &self.surface_wgsl,
            self.vertex_wgsl.as_deref(),
            self.uses_uv1,
            self.uses_time,
            &self.textures,
            images,
        )
    }

    /// The runtime material of quality level `level`. An empty permutation table uses
    /// [`Self::to_material`].
    ///
    /// # Errors
    ///
    /// [`CookedGraphError::UnknownLevel`] or [`CookedGraphError::BadBranch`] when `level` is
    /// not in the table.
    pub fn to_material_for_level(
        &self,
        level: &str,
        images: &BTreeMap<u8, LabTexture>,
    ) -> Result<LabMaterial, CookedGraphError> {
        if self.permutations.is_empty() {
            return Ok(self.to_material(images));
        }
        let perm = self
            .permutation_for_level(level)
            .ok_or_else(|| CookedGraphError::UnknownLevel(level.to_string()))?;
        Ok(self.material_from(
            &perm.surface_wgsl,
            perm.vertex_wgsl.as_deref(),
            perm.uses_uv1,
            perm.uses_time,
            &perm.textures,
            images,
        ))
    }

    /// The runtime material of [`Self::active_permutation`], or [`Self::to_material`] when the
    /// table is empty.
    #[must_use]
    pub fn to_active_material(&self, images: &BTreeMap<u8, LabTexture>) -> LabMaterial {
        match self.active_permutation() {
            Some(perm) => self.material_from(
                &perm.surface_wgsl,
                perm.vertex_wgsl.as_deref(),
                perm.uses_uv1,
                perm.uses_time,
                &perm.textures,
                images,
            ),
            None => self.to_material(images),
        }
    }

    fn material_from(
        &self,
        surface_wgsl: &str,
        vertex_wgsl: Option<&str>,
        uses_uv1: bool,
        uses_time: bool,
        bound: &[CookedGraphTexture],
        images: &BTreeMap<u8, LabTexture>,
    ) -> LabMaterial {
        let mut params = [[0.0; 4]; GRAPH_PARAM_SLOTS];
        for (slot, value) in params.iter_mut().zip(&self.params) {
            *slot = *value;
        }
        let mut textures: [Option<GraphTexture>; GRAPH_TEXTURE_SLOTS] = Default::default();
        for texture in bound {
            if let (Some(slot), Some(image)) = (
                textures.get_mut(usize::from(texture.slot)),
                images.get(&texture.slot),
            ) {
                *slot = Some(GraphTexture::rgba(image.clone(), texture.srgb));
            }
        }
        let code = GraphCode {
            surface: surface_wgsl.into(),
            vertex: vertex_wgsl.map(Arc::from),
            uv1: uses_uv1,
        };
        let mut surface = SurfaceGraph::from_code(&code);
        surface.uses_time = uses_time;
        surface.max_vertex_offset = if vertex_wgsl.is_some() {
            self.shading.max_vertex_offset.max(0.0)
        } else {
            0.0
        };
        surface.params = params;
        surface.textures = textures;
        let mut material = LabMaterial::EMPTY;
        crate::material::apply_shading(&mut material, &self.shading);
        material.surface_graph = Some(Arc::new(surface));
        material
    }
}

impl CookedTierPermutation {
    /// The code fields as the renderer keys them.
    #[must_use]
    pub fn code(&self) -> GraphCode {
        GraphCode {
            surface: self.surface_wgsl.as_str().into(),
            vertex: self.vertex_wgsl.as_deref().map(Arc::from),
            uv1: self.uses_uv1,
        }
    }
}

/// Version-1 cooked payload: the fields [`CookedMaterialGraph`] had before the permutation table.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct CookedMaterialGraphV1 {
    version: u32,
    name: String,
    surface_wgsl: String,
    vertex_wgsl: Option<String>,
    uses_uv1: bool,
    uses_time: bool,
    params: Vec<[f32; 4]>,
    textures: Vec<CookedGraphTexture>,
    shading: Shading,
    switches: BTreeMap<String, bool>,
}

fn rename_wgsl(wgsl: &mut String) {
    *wgsl = regia_core::brand::current_type_path(wgsl).into_owned();
}

fn permutation_from(
    graph: &MaterialGraph,
    instance: Option<&MaterialInstance>,
    compiled: &crate::compile::CompiledGraph,
    tiers: Vec<String>,
    image: &mut dyn FnMut(&str) -> Option<AssetId>,
    seen: &mut BTreeMap<String, Option<AssetId>>,
) -> CookedTierPermutation {
    CookedTierPermutation {
        tiers,
        surface_wgsl: compiled.wgsl.to_string(),
        vertex_wgsl: compiled.vertex_wgsl.as_deref().map(str::to_string),
        uses_uv1: compiled.uses_uv1,
        uses_time: compiled.uses_time,
        textures: bind_textures(graph, instance, &compiled.textures, image, seen),
        switches: compiled.switches.clone(),
    }
}

fn bind_textures(
    graph: &MaterialGraph,
    instance: Option<&MaterialInstance>,
    slots: &[crate::compile::TextureSlot],
    image: &mut dyn FnMut(&str) -> Option<AssetId>,
    seen: &mut BTreeMap<String, Option<AssetId>>,
) -> Vec<CookedGraphTexture> {
    let mut textures = Vec::new();
    for slot in slots {
        let path = instance
            .and_then(|i| i.textures.get(&slot.name).cloned())
            .or_else(|| {
                graph
                    .textures
                    .iter()
                    .find(|texture| texture.name == slot.name)
                    .map(|texture| texture.path.clone())
            })
            .unwrap_or_default();
        let image_id = if path.is_empty() {
            None
        } else if let Some(cached) = seen.get(&path) {
            *cached
        } else {
            let id = image(&path);
            seen.insert(path.clone(), id);
            id
        };
        textures.push(CookedGraphTexture {
            slot: u8::try_from(slot.slot).unwrap_or(u8::MAX),
            srgb: slot.color_space == ColorSpace::Srgb,
            image: image_id,
            path,
        });
    }
    textures
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{ColorSpace, Node, ParamDecl, ParamValue, SwitchDecl, TextureDecl};

    fn assert_same_image(left: &LabTexture, right: &LabTexture) {
        assert_eq!(left.width, right.width);
        assert_eq!(left.height, right.height);
        assert_eq!(left.rgba, right.rgba);
    }

    const GRAPH: &str = r#"(
        format_version: 2,
        params: [(name: "tint", value: Color((0.5, 0.25, 0.125)))],
        textures: [(name: "albedo", path: "assets/a.png", color_space: Srgb)],
        switches: [(name: "textured", default: true)],
        nodes: {
            "uv": TexCoord,
            "s": Sample(texture: "albedo", uv: "uv"),
            "rgb": Swizzle(input: "s", channels: "rgb"),
            "tint": Param("tint"),
            "mul": Mul("rgb", "tint"),
            "base": Switch(switch: "textured", on: "mul", off: "tint"),
        },
        output: (base_color: Some("base")),
        shading: (clearcoat: 0.5),
    )"#;

    #[test]
    fn a_cooked_instance_round_trips_into_the_same_material_as_a_compiled_one() {
        let graph = MaterialGraph::from_ron(GRAPH).expect("graph");
        let mut instance = MaterialInstance::new("assets/g.matgraph.ron");
        instance.set("tint", crate::ParamValue::Color([1.0, 0.0, 0.0]));
        instance.textures.insert("albedo".into(), "assets/b.png".into());
        let id = AssetId::new_random();
        let mut asked = Vec::new();
        let cooked = CookedMaterialGraph::cook(&graph, Some(&instance), &mut |path| {
            asked.push(path.to_string());
            Some(id)
        })
        .expect("cook");
        assert_eq!(asked, vec!["assets/b.png".to_string()]);
        let bytes = cooked.to_postcard().expect("encode");
        let back = CookedMaterialGraph::from_postcard(&bytes).expect("decode");
        assert_eq!(back, cooked);

        let image = LabTexture {
            width: 1,
            height: 1,
            rgba: vec![200, 100, 50, 255],
        };
        let mut images = BTreeMap::new();
        images.insert(0u8, image.clone());
        let from_cook = back.to_material(&images);
        let compiled = crate::compile(&graph).expect("compile");
        let mut by_name = BTreeMap::new();
        by_name.insert("albedo".to_string(), image);
        let direct = crate::instance_material(&graph, &compiled, &instance, &by_name, 0.0).expect("direct");
        let (a, b) = (
            from_cook.surface_graph.as_ref().expect("graph"),
            direct.surface_graph.as_ref().expect("graph"),
        );
        assert_eq!(a.key, b.key);
        assert_eq!(a.params, b.params);
        assert_eq!(from_cook.hard_surface.clearcoat, 0.5);
        assert!(a.textures[0].as_ref().is_some_and(|t| t.srgb));

        // A switch override cooks another permutation.
        instance.switches.insert("textured".into(), false);
        let plain = CookedMaterialGraph::cook(&graph, Some(&instance), &mut |_| Some(id)).expect("cook");
        assert_ne!(plain.code().key(), cooked.code().key());
        assert!(!plain.surface_wgsl.contains("textureSample"));
    }

    fn assert_same_runtime_material(left: &LabMaterial, right: &LabMaterial) {
        assert_eq!(left.alpha_mode, right.alpha_mode);
        assert_eq!(left.alpha_cutoff, right.alpha_cutoff);
        assert_eq!(left.unlit, right.unlit);
        assert_eq!(left.hard_surface, right.hard_surface);

        let left = left.surface_graph.as_ref().expect("left graph");
        let right = right.surface_graph.as_ref().expect("right graph");
        assert_eq!(left.key, right.key);
        assert_eq!(left.wgsl, right.wgsl);
        assert_eq!(left.vertex_wgsl, right.vertex_wgsl);
        assert_eq!(left.uses_uv1, right.uses_uv1);
        assert_eq!(left.uses_time, right.uses_time);
        assert_eq!(left.max_vertex_offset, right.max_vertex_offset);
        assert_eq!(left.params, right.params);
        let fallback = LabTexture {
            width: 1,
            height: 1,
            rgba: vec![255; 4],
        };
        for (left, right) in left.textures.iter().zip(&right.textures) {
            match (left, right) {
                (Some(left), Some(right)) => {
                    assert_same_image(&left.image, &right.image);
                    assert_eq!(left.srgb, right.srgb);
                }
                (None, None) => {}
                (None, Some(right)) => {
                    assert_same_image(&right.image, &fallback);
                    assert!(right.srgb);
                }
                _ => panic!("graph texture slots differ"),
            }
        }
    }

    fn parity_graph() -> MaterialGraph {
        let mut graph = MaterialGraph::new("parity");
        graph
            .params
            .push(ParamDecl::new("tint", ParamValue::Color([0.25, 0.5, 0.75])));
        graph.textures = vec![
            TextureDecl {
                name: "unused_hole".into(),
                path: "missing.png".into(),
                color_space: ColorSpace::Srgb,
            },
            TextureDecl {
                name: "mask".into(),
                path: "mask.png".into(),
                color_space: ColorSpace::Linear,
            },
            TextureDecl {
                name: "albedo".into(),
                path: "albedo.png".into(),
                color_space: ColorSpace::Srgb,
            },
        ];
        graph.switches.push(SwitchDecl {
            name: "detail".into(),
            default: true,
            tiers: Default::default(),
        });
        graph.nodes.insert("uv1".into(), Node::TexCoord1);
        graph.nodes.insert("time".into(), Node::Time);
        graph.nodes.insert("tint".into(), Node::Param("tint".into()));
        graph.nodes.insert("mask_uv".into(), Node::TexCoord);
        graph.nodes.insert(
            "mask_sample".into(),
            Node::Sample {
                texture: "mask".into(),
                uv: "mask_uv".into(),
                lod: None,
            },
        );
        graph.nodes.insert("albedo_uv".into(), Node::TexCoord1);
        graph.nodes.insert(
            "albedo_sample".into(),
            Node::Sample {
                texture: "albedo".into(),
                uv: "albedo_uv".into(),
                lod: None,
            },
        );
        graph.nodes.insert(
            "albedo_rgb".into(),
            Node::Swizzle {
                input: "albedo_sample".into(),
                channels: "rgb".into(),
            },
        );
        graph.nodes.insert(
            "detail".into(),
            Node::Switch {
                switch: "detail".into(),
                on: "albedo_rgb".into(),
                off: "tint".into(),
            },
        );
        graph.nodes.insert("offset".into(), Node::Vec3([0.0, 0.2, 0.0]));
        graph.output.base_color = Some("detail".into());
        graph.output.roughness = Some("time".into());
        graph.output.world_position_offset = Some("offset".into());
        graph.shading.max_vertex_offset = 0.375;
        graph.shading.clearcoat = 0.4;
        graph
    }

    #[test]
    fn cooked_postcard_material_matches_compiled_graph_feature_matrix() {
        let graph = parity_graph();
        let mut instance = MaterialInstance::new("parity");
        instance.set("tint", ParamValue::Color([0.9, 0.4, 0.1]));
        let ids = [
            AssetId::sub_asset(AssetId::NIL, "missing"),
            AssetId::sub_asset(AssetId::NIL, "mask"),
            AssetId::sub_asset(AssetId::NIL, "albedo"),
        ];
        let mut resolved = Vec::new();
        let cooked = CookedMaterialGraph::cook(&graph, Some(&instance), &mut |path| {
            resolved.push(path.to_owned());
            (path != "missing.png").then_some(if path == "mask.png" { ids[1] } else { ids[2] })
        })
        .expect("cook");
        assert_eq!(
            resolved,
            vec![
                "missing.png".to_owned(),
                "mask.png".to_owned(),
                "albedo.png".to_owned(),
            ]
        );
        let back =
            CookedMaterialGraph::from_postcard(&cooked.to_postcard().expect("encode")).expect("decode");
        assert!(back.uses_uv1);
        assert!(back.uses_time);
        assert!(back.vertex_wgsl.is_some());
        assert_eq!(back.shading.max_vertex_offset, 0.375);
        assert_eq!(
            back.textures.iter().map(|t| t.slot).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(
            back.textures.iter().map(|t| t.image).collect::<Vec<_>>(),
            [None, Some(ids[1]), Some(ids[2])]
        );
        assert_eq!(
            back.textures.iter().map(|t| t.srgb).collect::<Vec<_>>(),
            [true, false, true]
        );

        let mask = LabTexture {
            width: 1,
            height: 1,
            rgba: vec![32, 64, 128, 255],
        };
        let albedo = LabTexture {
            width: 1,
            height: 1,
            rgba: vec![200, 100, 50, 255],
        };
        // Missing slot 0 intentionally remains unbound (the documented white fallback).
        let cooked_images = BTreeMap::from([(1, mask.clone()), (2, albedo.clone())]);
        let from_cooked = back.to_material(&cooked_images);
        let direct_compiled = crate::compile_with(&graph, &instance.switches).expect("compile switches");
        assert_eq!(back.code(), direct_compiled.code());
        assert_eq!(back.code().uv1, direct_compiled.uses_uv1);
        let named_images = BTreeMap::from([
            (
                "unused_hole".into(),
                LabTexture {
                    width: 1,
                    height: 1,
                    rgba: vec![255; 4],
                },
            ),
            ("mask".into(), mask),
            ("albedo".into(), albedo),
        ]);
        let direct = crate::instance_material(&graph, &direct_compiled, &instance, &named_images, 0.0)
            .expect("direct material");
        assert_same_runtime_material(&from_cooked, &direct);
        let surface = from_cooked.surface_graph.as_ref().expect("surface");
        assert_eq!(surface.max_vertex_offset, 0.375);
        assert_eq!(surface.params[0][0], 0.0);
        assert!(surface.textures[0].is_none());
        assert_eq!(surface.textures[1].as_ref().map(|t| t.srgb), Some(false));
        assert_eq!(surface.textures[2].as_ref().map(|t| t.srgb), Some(true));

        // With no vertex output the declared bound is not used for culling.
        let mut surface_only = graph.clone();
        surface_only.output.world_position_offset = None;
        let no_vertex = CookedMaterialGraph::cook(&surface_only, None, &mut |_| None).expect("surface only");
        let no_vertex_back =
            CookedMaterialGraph::from_postcard(&no_vertex.to_postcard().expect("encode")).expect("decode");
        assert_eq!(
            no_vertex_back
                .to_material(&BTreeMap::new())
                .surface_graph
                .as_ref()
                .expect("surface")
                .max_vertex_offset,
            0.0
        );

        // Switches select code, while parameter overrides stay on each material instance.
        let mut plain_instance = instance.clone();
        plain_instance.switches.insert("detail".into(), false);
        plain_instance.set("tint", ParamValue::Color([0.1, 0.2, 0.3]));
        let plain =
            CookedMaterialGraph::cook(&graph, Some(&plain_instance), &mut |_| None).expect("plain cook");
        let plain_back =
            CookedMaterialGraph::from_postcard(&plain.to_postcard().expect("encode")).expect("decode");
        assert_ne!(plain_back.code().key(), back.code().key());
        let mut same_code_instance = instance.clone();
        same_code_instance.set("tint", ParamValue::Color([0.3, 0.6, 0.9]));
        let same_code = CookedMaterialGraph::cook(&graph, Some(&same_code_instance), &mut |_| None)
            .expect("second instance cook");
        let same_code_back =
            CookedMaterialGraph::from_postcard(&same_code.to_postcard().expect("second instance encode"))
                .expect("second instance decode");
        assert_eq!(back.code().key(), same_code_back.code().key());
        let first_material = back.to_material(&BTreeMap::new());
        let second_material = same_code_back.to_material(&BTreeMap::new());
        let first_surface = first_material
            .surface_graph
            .as_ref()
            .expect("first instance graph");
        let second_surface = second_material
            .surface_graph
            .as_ref()
            .expect("second instance graph");
        assert_eq!(first_surface.key, second_surface.key);
        assert_ne!(first_surface.params[1], second_surface.params[1]);
        assert_eq!(back.params[1], [0.9, 0.4, 0.1, 0.0]);
        assert_eq!(same_code_back.params[1], [0.3, 0.6, 0.9, 0.0]);
        assert_eq!(plain_back.params[1], [0.1, 0.2, 0.3, 0.0]);
        assert!(!plain_back.surface_wgsl.contains("textureSample"));
    }

    #[test]
    fn a_graph_cooked_before_the_rename_imports_the_renamed_shader_library() {
        let graph = MaterialGraph::from_ron(GRAPH).expect("graph");
        let cooked = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        let current = format!("{}::pbr::surface::", regia_core::brand::MAIN_CRATE);
        let legacy = format!("{}::pbr::surface::", regia_core::brand::LEGACY_MAIN_CRATE);
        assert!(cooked.surface_wgsl.contains(&current), "{}", cooked.surface_wgsl);
        let mut old = cooked.clone();
        old.surface_wgsl = old.surface_wgsl.replace(&current, &legacy);
        old.vertex_wgsl = Some(format!("fn v(in: {legacy}VertexOffsetInput) {{}}"));
        let back = CookedMaterialGraph::from_postcard(&old.to_postcard().expect("encode")).expect("decode");
        assert_eq!(back.surface_wgsl, cooked.surface_wgsl);
        assert_eq!(
            back.vertex_wgsl.as_deref(),
            Some(format!("fn v(in: {current}VertexOffsetInput) {{}}").as_str())
        );
    }

    /// Two render tiers that disagree must cook as two permutations (ADR-10496 (5),
    /// `COOKED_MATGRAPH_VERSION` 2). A v1 payload migrates to that table and still draws the
    /// single permutation it was cooked with. An explicit tier compile is the source of each
    /// branch.
    #[test]
    fn kib_material_quality_permutations() {
        let graph = MaterialGraph::from_ron(
            r#"(
                format_version: 6,
                name: "quality",
                switches: [(
                    name: "detail",
                    default: false,
                    tiers: { "DesktopHigh": true, "DesktopUltra": true }
                )],
                nodes: {
                    "hi": Vec3((1.0, 0.0, 0.0)),
                    "lo": Vec3((0.0, 0.0, 1.0)),
                    "pick": Switch(switch: "detail", on: "hi", off: "lo"),
                },
                output: (base_color: Some("pick")),
            )"#,
        )
        .expect("graph");
        let empty = BTreeMap::new();
        let ultra =
            crate::compile::compile_with_tier(&graph, &empty, Some("DesktopUltra")).expect("ultra tier");
        let mobile =
            crate::compile::compile_with_tier(&graph, &empty, Some("MobileLow")).expect("mobile tier");
        assert_ne!(ultra.key, mobile.key, "two tiers are different permutations");
        let cooked = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        let bytes = cooked.to_postcard().expect("encode");
        let reloaded = CookedMaterialGraph::from_postcard(&bytes).expect("reload");
        assert_eq!(
            reloaded.version, 2,
            "the cook writes one permutation per distinct tier set (COOKED_MATGRAPH_VERSION 2)"
        );
        let again = CookedMaterialGraph::from_postcard(&bytes).expect("second reload");
        assert_eq!(
            again, reloaded,
            "reloading the cooked bytes keeps the v2 permutation table"
        );
        let high = reloaded
            .permutation_for_tier("DesktopHigh")
            .expect("desktop high");
        let ultra_perm = reloaded
            .permutation_for_tier("DesktopUltra")
            .expect("desktop ultra");
        assert_eq!(high.surface_wgsl, ultra_perm.surface_wgsl);
        assert_eq!(high.surface_wgsl, ultra.wgsl.as_ref());
        assert_eq!(high.switches.get("detail"), Some(&true));
        let mobile_perm = reloaded.permutation_for_tier("MobileLow").expect("mobile");
        assert_eq!(mobile_perm.surface_wgsl, mobile.wgsl.as_ref());
        assert_eq!(mobile_perm.switches.get("detail"), Some(&false));
        assert_ne!(high.surface_wgsl, mobile_perm.surface_wgsl);
        assert_eq!(
            reloaded
                .permutation_for_level("high")
                .expect("high level")
                .surface_wgsl,
            high.surface_wgsl
        );
        assert_eq!(
            reloaded
                .permutation_for_level("medium")
                .expect("medium")
                .surface_wgsl,
            high.surface_wgsl
        );
        assert_eq!(
            reloaded
                .permutation_for_level("low")
                .expect("low level")
                .surface_wgsl,
            mobile_perm.surface_wgsl
        );
        assert_eq!(
            reloaded
                .permutation_for_level("lowest")
                .expect("lowest")
                .surface_wgsl,
            mobile_perm.surface_wgsl
        );
        let low_mat = reloaded
            .to_material_for_level("low", &BTreeMap::new())
            .expect("consumer");
        let low_surface = low_mat.surface_graph.expect("surface");
        assert_eq!(low_surface.wgsl.as_ref(), mobile.wgsl.as_ref());
        assert_eq!(
            reloaded
                .to_active_material(&BTreeMap::new())
                .surface_graph
                .expect("active")
                .wgsl
                .as_ref(),
            ultra.wgsl.as_ref(),
            "selected level high draws the DesktopHigh permutation"
        );

        let v1 = cooked.to_postcard_v1().expect("v1");
        let migrated = CookedMaterialGraph::from_postcard(&v1).expect("migrate v1");
        assert_eq!(migrated.version, 2);
        for tier in crate::format::SWITCH_TIER_NAMES {
            let perm = migrated.permutation_for_tier(tier).expect(tier);
            assert_eq!(perm.surface_wgsl, cooked.surface_wgsl, "{tier}");
        }
        for level in crate::quality::QUALITY_LEVEL_NAMES {
            assert_eq!(migrated.level_branches[level], 0, "{level}");
            assert_eq!(
                migrated.permutation_for_level(level).expect(level).surface_wgsl,
                cooked.surface_wgsl
            );
        }
        assert_eq!(migrated.selected_level, "high");

        let mut newer = reloaded.clone();
        newer.version = 3;
        let newer_bytes = newer.to_postcard().expect("v3");
        let snapshot = newer_bytes.clone();
        assert!(matches!(
            CookedMaterialGraph::from_postcard(&newer_bytes),
            Err(CookedGraphError::NewerVersion { found: 3 })
        ));
        assert_eq!(newer_bytes, snapshot, "a refused payload is not rewritten");
        let mut kept = reloaded.clone();
        assert!(kept.reload_from_postcard(&newer_bytes).is_err());
        assert_eq!(kept, reloaded, "a refused reload leaves the previous graph");

        let mut dup = reloaded.clone();
        dup.permutations[0].tiers.push("DesktopHigh".into());
        assert!(matches!(
            CookedMaterialGraph::from_postcard(&dup.to_postcard().expect("dup")),
            Err(CookedGraphError::DuplicateTier(_))
        ));
        let mut unknown = reloaded.clone();
        unknown.permutations[0].tiers = vec!["Potato".into()];
        assert!(matches!(
            CookedMaterialGraph::from_postcard(&unknown.to_postcard().expect("potato")),
            Err(CookedGraphError::UnknownTier(_))
        ));

        let bad_scheme = crate::quality::MaterialQualityScheme {
            high: "Potato".into(),
            ..crate::quality::MaterialQualityScheme::default()
        };
        assert!(
            CookedMaterialGraph::cook_with_scheme(&graph, None, Some(&bad_scheme), &mut |_| None).is_err()
        );
        assert_eq!(
            CookedMaterialGraph::from_postcard(&bytes).expect("still the good cook"),
            reloaded
        );
    }

    /// A shipped game draws the selected level's permutation
    /// ([`CookedMaterialGraph::to_active_material`]), so the code the renderer builds a pipeline
    /// set from is that permutation's, not the no-tier compile the top-level fields keep.
    #[test]
    fn kib_material_quality_permutations_active_code() {
        let graph = MaterialGraph::from_ron(
            r#"(
                format_version: 6,
                name: "quality",
                switches: [(
                    name: "detail",
                    default: false,
                    tiers: { "DesktopHigh": true, "DesktopUltra": true }
                )],
                nodes: {
                    "hi": Vec3((1.0, 0.0, 0.0)),
                    "lo": Vec3((0.0, 0.0, 1.0)),
                    "pick": Switch(switch: "detail", on: "hi", off: "lo"),
                },
                output: (base_color: Some("pick")),
            )"#,
        )
        .expect("graph");
        let cooked = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        let active = cooked.active_permutation().expect("a cook fills the table");
        assert_eq!(cooked.active_code().key(), active.code().key());
        assert_eq!(
            cooked.active_code().key(),
            cooked
                .permutation_for_tier("DesktopHigh")
                .expect("tier")
                .code()
                .key()
        );
        assert_ne!(
            cooked.active_code().key(),
            cooked.code().key(),
            "the default selection draws the high tier, not the no-tier compile"
        );
        let low = CookedMaterialGraph::cook_with_scheme(
            &graph,
            None,
            Some(&MaterialQualityScheme {
                selected: "low".to_string(),
                ..Default::default()
            }),
            &mut |_| None,
        )
        .expect("cook low");
        assert_eq!(
            low.active_code().key(),
            low.permutation_for_tier("MobileLow").expect("tier").code().key()
        );
        assert_ne!(low.active_code().key(), cooked.active_code().key());
        assert_eq!(
            low.active_code().key(),
            low.code().key(),
            "the low tier is the declared default, so it is also the no-tier compile"
        );

        let reloaded =
            CookedMaterialGraph::from_postcard(&cooked.to_postcard().expect("encode")).expect("reload");
        assert_eq!(
            reloaded.active_code().key(),
            active.code().key(),
            "a reload keeps the code that is drawn"
        );
        let migrated =
            CookedMaterialGraph::from_postcard(&cooked.to_postcard_v1().expect("v1")).expect("migrate");
        assert_eq!(
            migrated.active_code().key(),
            migrated.code().key(),
            "a version 1 payload draws its one permutation"
        );
        let mut bare = migrated;
        bare.permutations.clear();
        assert_eq!(
            bare.active_code().key(),
            bare.code().key(),
            "no table: the top-level code"
        );
    }

    /// Bytes after the payload do not decode, on the version 1 and the version 2 path alike: a
    /// padded or damaged file is refused instead of read up to the first field that fits.
    #[test]
    fn kib_material_quality_permutations_trailing_bytes_are_refused() {
        let graph = MaterialGraph::from_ron(GRAPH).expect("graph");
        let cooked = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        for (name, bytes) in [
            ("v2", cooked.to_postcard().expect("encode")),
            ("v1", cooked.to_postcard_v1().expect("encode")),
        ] {
            let decoded = CookedMaterialGraph::from_postcard(&bytes).expect("the payload decodes");
            assert_eq!(decoded.version, COOKED_MATGRAPH_VERSION, "{name}");
            let mut padded = bytes.clone();
            padded.push(0);
            assert!(
                CookedMaterialGraph::from_postcard(&padded).is_err(),
                "{name}: a byte after the payload must not decode"
            );
        }
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        let graph = MaterialGraph::from_ron(GRAPH).expect("graph");
        let mut cooked = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        assert!(cooked.textures[0].image.is_none());
        cooked.version = COOKED_MATGRAPH_VERSION + 1;
        let bytes = cooked.to_postcard().expect("encode");
        assert!(matches!(
            CookedMaterialGraph::from_postcard(&bytes),
            Err(CookedGraphError::NewerVersion { .. })
        ));
        cooked.version = COOKED_MATGRAPH_VERSION;
        cooked.params.pop();
        let bytes = cooked.to_postcard().expect("encode");
        assert!(matches!(
            CookedMaterialGraph::from_postcard(&bytes),
            Err(CookedGraphError::ParamSlots(15))
        ));
        assert!(CookedMaterialGraph::from_postcard(&bytes[..4]).is_err());
    }

    #[test]
    fn non_finite_or_negative_values_are_rejected_on_load() {
        let graph = MaterialGraph::from_ron(GRAPH).expect("graph");
        let good = CookedMaterialGraph::cook(&graph, None, &mut |_| None).expect("cook");
        let decode =
            |c: &CookedMaterialGraph| CookedMaterialGraph::from_postcard(&c.to_postcard().expect("encode"));
        assert!(decode(&good).is_ok());
        let mut c = good.clone();
        c.shading.clearcoat = f32::NAN;
        assert!(matches!(decode(&c), Err(CookedGraphError::BadValue("clearcoat"))));
        let mut c = good.clone();
        c.shading.alpha_mode = crate::format::GraphAlphaMode::Mask(f32::NAN);
        assert!(matches!(
            decode(&c),
            Err(CookedGraphError::BadValue("alpha cutoff"))
        ));
        let mut c = good.clone();
        c.shading.max_vertex_offset = f32::NAN;
        assert!(matches!(
            decode(&c),
            Err(CookedGraphError::BadValue("max_vertex_offset"))
        ));
        let mut c = good.clone();
        c.shading.max_vertex_offset = -0.2;
        assert!(matches!(
            decode(&c),
            Err(CookedGraphError::BadValue("max_vertex_offset"))
        ));
        let mut c = good;
        c.params[3][1] = f32::INFINITY;
        assert!(matches!(decode(&c), Err(CookedGraphError::BadValue("params"))));
    }
}
