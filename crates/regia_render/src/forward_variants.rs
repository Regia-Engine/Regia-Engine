// SPDX-License-Identifier: MPL-2.0
//! Per-frame forward feature variants (ADR-10767).
//!
//! Five forward blocks (shading debug views, extra directional lights, ambient
//! volumes, the far band of ground-contact blobs, the baked volume on the interior shade) are each
//! behind a uniform test that is false in a frame that does not use the feature. On a compiler
//! with a size ceiling (Qualcomm Adreno, ADR-10754) their code alone kept the forward shader
//! from linking, so v0.7.3 compiled them out on Adreno for good. Here each one is a variant
//! flag instead ([`ForwardExtras`]): in [`ForwardVariantMode::PerFrame`] a frame composes the
//! forward module with only the blocks its features use, and the per-object forward sets and the
//! GPU-driven colour pipelines are keyed by that set. A frame that turns a feature on builds (or
//! finds in the cache) the module with that block; nothing is dropped.
//!
//! Per-frame variants are the default on every device (ADR-12523): a module without the blocks
//! a frame does not use holds fewer live values, so the GPU runs more pixels at once and the
//! forward pass costs less, with the same pixels. [`ForwardVariantMode::Full`]
//! (`REGIA_FORWARD_VARIANTS=0`) composes every block on every frame, the module every device
//! but Adreno composed before: no define is added, so its SPIR-V is byte-identical.
//!
//! The other forward families ([`ForwardFamily`]: glass, lightmap receivers, mask decals, thin
//! film, subsurface, OIT, material graphs, the visibility-buffer resolve) are keyed by the frame's
//! set too (ADR-10861): each composes the frame's blocks, fitted under the Adreno ceiling of its
//! own largest entry ([`family_extras`]). A module no caller keyed (none in a frame; the shader
//! reload's revalidation) composes without the five ADR-10754 blocks in per-frame mode on
//! Adreno, as every unkeyed Adreno module does under ADR-10754, and with every block elsewhere
//! (`settle_defs`). The guards in `tests` measure every family.
//!
//! The seventh block, [`ForwardExtras::PANE_TRACE`] (ADR-10861), is the transmit-add entry's pane
//! reflection trace: it runs only with reflection occlusion on (no mobile preset), so the
//! `lab transmit add (depth)` pipeline of a frame without it composes the main pipelines' set.

use std::collections::HashMap;
use std::sync::OnceLock;

use naga_oil::compose::ShaderDefValue;

/// The environment variable that turns per-frame forward variants on (`1`) or off (`0`) for
/// this process, whatever the adapter.
pub const FORWARD_VARIANTS_ENV: &str = "REGIA_FORWARD_VARIANTS";

/// A set of the forward shader's per-frame feature blocks (bit flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ForwardExtras(u8);

impl ForwardExtras {
    /// No block.
    pub const NONE: Self = Self(0);
    /// Shading debug views (`lights_views::shading_view_code`, ADR-7211).
    pub const DEBUG_VIEWS: Self = Self(1);
    /// Extra directional lights beside the sun (ADR-7211, ADR-10214).
    pub const EXTRA_LIGHTS: Self = Self(1 << 1);
    /// Ambient volumes (ADR-7211).
    pub const AMBIENT_VOLUMES: Self = Self(1 << 2);
    /// The far band of mesh-occluder contact blobs and its near fade (ADR-7970).
    pub const FAR_BAND: Self = Self(1 << 3);
    /// A baked volume on the interior shade (ADR-7975).
    pub const INTERIOR_BAKE: Self = Self(1 << 4);
    /// Large-mesh occluders under the planet image light (`mesh_occluders`): their ground shadow,
    /// the sky and fill they hide, their shadow in reflections.
    pub const MESH_OCCLUDERS: Self = Self(1 << 5);
    /// The transmit-add entry's pane reflection trace and test (ADR-165, ADR-10861): reflection
    /// occlusion is on (`interior_half.w` bit 3).
    pub const PANE_TRACE: Self = Self(1 << 6);
    /// Baked alpha-card maps and temporal hair alpha (ADR-15545).
    pub const CARD_MAPS: Self = Self(1 << 7);
    /// Every block: the full forward module.
    pub const ALL: Self = Self(0b1111_1111);

    /// Whether every block of `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Both sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The raw bits (`DEBUG_VIEWS` = 1 ... `CARD_MAPS` = 128).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// The set of `bits`; all eight bits have named blocks.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// `self` without the blocks of `other`.
    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// `self` with `block` on when `on`.
    #[must_use]
    pub const fn with(self, block: Self, on: bool) -> Self {
        if on { Self(self.0 | block.0) } else { self }
    }

    /// The names of the blocks in the set ([`FORWARD_EXTRA_BLOCKS`] order).
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        FORWARD_EXTRA_BLOCKS
            .iter()
            .filter(|block| self.contains(block.flag))
            .map(|block| block.name)
            .collect()
    }

    /// Every set, [`Self::NONE`] to [`Self::ALL`].
    pub fn every() -> impl Iterator<Item = Self> {
        (0..=Self::ALL.0).map(Self)
    }
}

/// One per-frame block of the forward shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardExtraBlock {
    /// The flag.
    pub flag: ForwardExtras,
    /// The name the agent protocol shows (`render.forward_variants`).
    pub name: &'static str,
    /// The define that compiles the block out (`lab_forward.wgsl`).
    pub off_def: &'static str,
}

/// The per-frame blocks, in bit order.
pub const FORWARD_EXTRA_BLOCKS: [ForwardExtraBlock; 8] = [
    ForwardExtraBlock {
        flag: ForwardExtras::DEBUG_VIEWS,
        name: "debug_views",
        off_def: "FORWARD_NO_DEBUG_VIEWS",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::EXTRA_LIGHTS,
        name: "extra_lights",
        off_def: "FORWARD_NO_EXTRA_LIGHTS",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::AMBIENT_VOLUMES,
        name: "ambient_volumes",
        off_def: "FORWARD_NO_AMBIENT_VOLUMES",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::FAR_BAND,
        name: "far_band",
        off_def: "FORWARD_NO_FAR_BAND",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::INTERIOR_BAKE,
        name: "interior_bake",
        off_def: "FORWARD_NO_INTERIOR_BAKE",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::MESH_OCCLUDERS,
        name: "mesh_occluders",
        off_def: "FORWARD_NO_MESH_OCCLUDERS",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::PANE_TRACE,
        name: "pane_trace",
        off_def: "FORWARD_NO_PANE_TRACE",
    },
    ForwardExtraBlock {
        flag: ForwardExtras::CARD_MAPS,
        name: "card_maps",
        off_def: "FORWARD_NO_CARD_MAPS",
    },
];

/// How a process composes the forward shader's per-frame blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardVariantMode {
    /// Every block on every frame (`REGIA_FORWARD_VARIANTS=0`): the module every non-Adreno
    /// device composed before ADR-12523.
    Full,
    /// Each frame composes the blocks its features use ([`ForwardExtras`]); the default on every
    /// device (ADR-12523; on Adreno since ADR-10767, whose compiler fails to link the full forward
    /// shader, ADR-10754).
    PerFrame,
}

impl ForwardVariantMode {
    /// The protocol name (`full`, `per_frame`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::PerFrame => "per_frame",
        }
    }
}

/// The mode of a process with [`FORWARD_VARIANTS_ENV`] set to `env`: per-frame variants on every
/// device (ADR-12523), `0`/`false` full, anything else ignored. A module without the blocks a
/// frame does not use has fewer live values, so its pixels cost less (the full module's pixels,
/// byte for byte).
#[must_use]
pub fn forward_variant_mode_for(env: Option<&str>) -> ForwardVariantMode {
    match env.map(str::trim) {
        Some("0" | "false") => ForwardVariantMode::Full,
        _ => ForwardVariantMode::PerFrame,
    }
}

/// This process's mode, from the environment (read once).
#[must_use]
pub fn forward_variant_mode() -> ForwardVariantMode {
    static ENV: OnceLock<Option<String>> = OnceLock::new();
    let env = ENV.get_or_init(|| {
        regia_core::brand::env_var_os(FORWARD_VARIANTS_ENV).and_then(|v| v.to_str().map(str::to_string))
    });
    forward_variant_mode_for(env.as_deref())
}

/// Whether this process composes per-frame variants.
#[must_use]
pub fn per_frame() -> bool {
    forward_variant_mode() == ForwardVariantMode::PerFrame
}

/// What a frame uses, as the forward shader's uniform tests read it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FrameExtrasInputs {
    /// `LabFrame::view_mode` as the frame uploads it (x = debug view code, y = extra directional
    /// lights, z = ambient volumes).
    pub view_mode: [f32; 4],
    /// The mesh-occluder block has far-band blobs (`header.z`) or a non-zero near fade.
    pub far_band: bool,
    /// The mesh-occluder block has occluders (`header.x`).
    pub mesh_occluders: bool,
    /// The frame's DDGI uniform is a baked volume's (screen-only, `dims.w` 0) with probes on.
    pub baked_volume: bool,
    /// Reflection occlusion is on (`interior_half.w` bit 3: transmissive panes trace their
    /// reflection, ADR-165).
    pub pane_trace: bool,
}

/// The blocks a frame with `inputs` uses. A block left out is one whose uniform test in
/// `lab_forward.wgsl` is false for this frame, so the variant draws the full module's pixels.
#[must_use]
pub fn frame_extras(inputs: &FrameExtrasInputs) -> ForwardExtras {
    let [code, lights, volumes, _] = inputs.view_mode;
    ForwardExtras::NONE
        // `u32(view_mode.x + 0.5) != 0u`.
        .with(ForwardExtras::DEBUG_VIEWS, code + 0.5 >= 1.0)
        // `min(u32(view_mode.y + 0.5), 3u)` iterations.
        .with(ForwardExtras::EXTRA_LIGHTS, lights + 0.5 >= 1.0)
        // `view_mode.z > 0.5`.
        .with(ForwardExtras::AMBIENT_VOLUMES, volumes > 0.5)
        .with(ForwardExtras::FAR_BAND, inputs.far_band)
        .with(ForwardExtras::INTERIOR_BAKE, inputs.baked_volume)
        // `mesh_occ.header.x > 0.5`; the far band lives inside the occluder walk.
        .with(
            ForwardExtras::MESH_OCCLUDERS,
            inputs.mesh_occluders || inputs.far_band,
        )
        // `(u32(interior_half.w + 0.5) & 8u) != 0u` in `fs_transmit_add`.
        .with(ForwardExtras::PANE_TRACE, inputs.pane_trace)
}

/// Marks a module whose caller chose its blocks (removed by [`settle_defs`] before composing).
const KEYED_MARK: &str = "__REGIA_FORWARD_EXTRAS_KEYED";

/// Adds the off defines of the blocks missing from `extras` to a keyed forward module's `defs`
/// (none for [`ForwardExtras::ALL`]: the full module, as before).
pub(crate) fn add_extras_defs(defs: &mut HashMap<String, ShaderDefValue>, extras: ForwardExtras) {
    add_off_defs(defs, extras);
    defs.insert(KEYED_MARK.to_string(), ShaderDefValue::Bool(true));
}

/// Adds the off defines of the blocks missing from `extras` (offline compositions: the guards).
pub(crate) fn add_off_defs(defs: &mut HashMap<String, ShaderDefValue>, extras: ForwardExtras) {
    for block in FORWARD_EXTRA_BLOCKS {
        if !extras.contains(block.flag) {
            defs.insert(block.off_def.to_string(), ShaderDefValue::Bool(true));
        }
    }
    exclude_card_maps(defs);
}

fn exclude_card_maps(defs: &mut HashMap<String, ShaderDefValue>) {
    // Hair is excluded from both the visibility-buffer and order-independent draw lists.
    if defs.contains_key("VISBUFFER") || defs.contains_key("OIT") {
        defs.insert("FORWARD_NO_CARD_MAPS".into(), ShaderDefValue::Bool(true));
    }
}

/// Called for every forward module (`bindless::add_material_defs`): a keyed module keeps what
/// [`add_extras_defs`] chose; an unkeyed one composes without [`unkeyed_off`]'s blocks.
pub(crate) fn settle_defs(defs: &mut HashMap<String, ShaderDefValue>) {
    exclude_card_maps(defs);
    if defs.remove(KEYED_MARK).is_none() {
        let off = unkeyed_off(per_frame(), crate::shader_workarounds::sun_shadow_pcf_only());
        add_off_defs(defs, ForwardExtras::ALL.without(off));
    }
}

/// The blocks an unkeyed forward module goes without: [`UNKEYED_OFF`] in per-frame mode on
/// Adreno (`adreno`: the ADR-1749 workaround is on), whose compiler fails to link the full
/// module (per ADR-10754: the mesh occluders stay); none elsewhere, so an unkeyed module off
/// Adreno is the full module in either mode.
pub(crate) const fn unkeyed_off(per_frame: bool, adreno: bool) -> ForwardExtras {
    if per_frame && adreno {
        UNKEYED_OFF
    } else {
        ForwardExtras::NONE
    }
}

/// The blocks an unkeyed forward family goes without in per-frame mode on Adreno: the five
/// ADR-10754 takes out there (not the mesh occluders, which those families always had).
pub(crate) const UNKEYED_OFF: ForwardExtras = ForwardExtras(
    ForwardExtras::DEBUG_VIEWS.0
        | ForwardExtras::EXTRA_LIGHTS.0
        | ForwardExtras::AMBIENT_VOLUMES.0
        | ForwardExtras::FAR_BAND.0
        | ForwardExtras::INTERIOR_BAKE.0,
);

/// The largest `fs_transmit_add` known to link on Adreno 643 (Fairphone 5, driver 923a446bf8,
/// compiler EV031.35.01.12), in [`reachable_expressions`]: v0.7.3's trimmed opaque set (ADR-10754);
/// the per-frame sets at 10 735 (occluders and interior bake) and up fail to link (ADR-10767, an
/// on-phone sweep of every block set).
pub const ADRENO_LINKED: usize = 10_701;

/// The largest entry other than `fs_transmit_add` (the `lab forward` / blend family, `fs_main`)
/// known to link on the same phone: occluders, debug views and ambient volumes at 10 709; the set
/// at 10 873 (occluders, debug views, far band) fails (ADR-10767).
pub const ADRENO_LINKED_MAIN: usize = 10_709;

/// The largest `fs_transmit_add` without the pane trace ([`ForwardExtras::PANE_TRACE`] off: every
/// frame without reflection occlusion) known to link on the same phone: the mesh occluders with the
/// extra lights at 10 743 (twice); the occluders with ambient volumes and the far band at 10 750 and
/// with debug views and ambient volumes at 10 755 fail (ADR-10861, on-phone sweep). Without the
/// trace the entry is `fs_main` + 46.
pub const ADRENO_LINKED_TRANSMIT_PLAIN: usize = 10_743;

/// The ceiling of `fs_transmit_add` composed with `extras`: [`ADRENO_LINKED`] with the pane trace,
/// [`ADRENO_LINKED_TRANSMIT_PLAIN`] without it.
#[must_use]
pub const fn transmit_add_ceiling(extras: ForwardExtras) -> usize {
    if extras.contains(ForwardExtras::PANE_TRACE) {
        ADRENO_LINKED
    } else {
        ADRENO_LINKED_TRANSMIT_PLAIN
    }
}

/// The base variant (no per-frame block) of every Adreno forward entry stays at or under this:
/// [`ADRENO_LINKED`] less room to grow (ADR-10767).
pub const ADRENO_VARIANT_BUDGET: usize = 10_200;

/// Expressions reachable from `function` through calls, each called function counted once: the
/// size measure ADR-10754 calibrated on the Fairphone 5.
#[must_use]
pub fn reachable_expressions(module: &naga::Module, function: &naga::Function) -> usize {
    fn calls(block: &naga::Block, out: &mut Vec<naga::Handle<naga::Function>>) {
        for statement in block.iter() {
            match statement {
                naga::Statement::Call { function, .. } => out.push(*function),
                naga::Statement::Block(inner) => calls(inner, out),
                naga::Statement::If { accept, reject, .. } => {
                    calls(accept, out);
                    calls(reject, out);
                }
                naga::Statement::Switch { cases, .. } => {
                    for case in cases {
                        calls(&case.body, out);
                    }
                }
                naga::Statement::Loop { body, continuing, .. } => {
                    calls(body, out);
                    calls(continuing, out);
                }
                _ => {}
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![function];
    let mut total = 0;
    while let Some(f) = stack.pop() {
        total += f.expressions.len();
        let mut callees = Vec::new();
        calls(&f.body, &mut callees);
        for callee in callees {
            if seen.insert(callee) {
                stack.push(&module.functions[callee]);
            }
        }
    }
    total
}

/// Which fragment entries of the forward module a fit is for: `fs_transmit_add` alone draws the
/// `lab transmit add (depth)` pipeline (transmissive materials over the refraction copy) and is
/// the largest; every other pipeline of the set uses the other entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdrenoEntries {
    /// Every fragment entry but `fs_transmit_add`.
    Main,
    /// `fs_transmit_add`.
    TransmitAdd,
}

/// The Adreno forward compositions a keyed pipeline of `extras` builds (the opaque per-object set
/// and the GPU-driven colour set, as `shader_check::shader_sources` lists them), measured: the
/// largest of `[Main, TransmitAdd]` entries, or `None` when one does not compose.
pub(crate) fn adreno_variant_sizes(extras: ForwardExtras) -> Option<[usize; 2]> {
    let mut largest = [0; 2];
    for set in ["ALPHA_TEST", "GPU_DRIVEN"] {
        let mut defs: HashMap<String, ShaderDefValue> = crate::shader_workarounds::workaround_defs(true)
            .iter()
            .chain(std::iter::once(&set))
            .map(|name| ((*name).to_string(), ShaderDefValue::Bool(true)))
            .collect();
        if set == "GPU_DRIVEN" {
            defs.insert("skip_srgb_encode".to_string(), ShaderDefValue::Bool(true));
        }
        add_off_defs(&mut defs, extras);
        let module = crate::shader_lib::compose_source(
            include_str!("../shaders/lab_forward.wgsl"),
            "lab_forward.wgsl",
            defs,
        )
        .ok()?;
        for entry in &module.entry_points {
            if entry.stage == naga::ShaderStage::Fragment {
                let slot = usize::from(entry.name == "fs_transmit_add");
                largest[slot] = largest[slot].max(reachable_expressions(&module, &entry.function));
            }
        }
    }
    Some(largest)
}

/// The order blocks are dropped from a set past the Adreno ceiling (first dropped first). In a
/// debug-view frame the lighting blocks go first: the view replaces the lit colour. The pane trace
/// changes only `fs_transmit_add`, so only that entry's fit drops it ([`TRANSMIT_DROP_ORDER`]).
const DROP_ORDER: [ForwardExtras; 6] = [
    ForwardExtras::FAR_BAND,
    ForwardExtras::AMBIENT_VOLUMES,
    ForwardExtras::INTERIOR_BAKE,
    ForwardExtras::EXTRA_LIGHTS,
    ForwardExtras::MESH_OCCLUDERS,
    ForwardExtras::DEBUG_VIEWS,
];

/// [`DROP_ORDER`] for `fs_transmit_add`: the pane trace first (a pane keeps its environment
/// reflection, as the panes behind the nearest one do on Adreno since ADR-3145).
const TRANSMIT_DROP_ORDER: [ForwardExtras; 7] = [
    ForwardExtras::PANE_TRACE,
    ForwardExtras::FAR_BAND,
    ForwardExtras::AMBIENT_VOLUMES,
    ForwardExtras::INTERIOR_BAKE,
    ForwardExtras::EXTRA_LIGHTS,
    ForwardExtras::MESH_OCCLUDERS,
    ForwardExtras::DEBUG_VIEWS,
];

/// The set an Adreno frame using `used` composes, and the blocks dropped to get there: `used`
/// itself when its measured variant ([`adreno_variant_sizes`]) is at or under `limit`; otherwise
/// blocks leave in [`DROP_ORDER`] (the far band with or before the occluders) until it is. A
/// pipeline past the ceiling would fail to link and lose the device (ADR-10754); a dropped block
/// is reported (`render.forward_variants` `dropped`, a warning), never silent. `size` measures a
/// set (cached by the caller).
pub(crate) fn fit_under(
    used: ForwardExtras,
    limit: usize,
    size: impl FnMut(ForwardExtras) -> Option<usize>,
) -> (ForwardExtras, ForwardExtras) {
    fit_in_order(used, |_| limit, &DROP_ORDER, size)
}

/// [`fit_under`] dropping in `order`, under the ceiling `limit` gives for the set at hand.
pub(crate) fn fit_in_order(
    used: ForwardExtras,
    limit: impl Fn(ForwardExtras) -> usize,
    order: &[ForwardExtras],
    mut size: impl FnMut(ForwardExtras) -> Option<usize>,
) -> (ForwardExtras, ForwardExtras) {
    let mut composed = used;
    for block in order {
        if size(composed).is_some_and(|s| s <= limit(composed)) {
            break;
        }
        if composed.contains(*block) {
            composed = ForwardExtras(composed.0 & !block.0);
            if *block == ForwardExtras::MESH_OCCLUDERS {
                composed = ForwardExtras(composed.0 & !ForwardExtras::FAR_BAND.0);
            }
        }
    }
    (composed, ForwardExtras(used.0 & !composed.0))
}

/// Warns once per `(what, used)` that a fit dropped blocks.
fn warn_dropped(what: &str, used: ForwardExtras, dropped: ForwardExtras, limit: usize) {
    if dropped == ForwardExtras::NONE {
        return;
    }
    static WARNED: std::sync::Mutex<Vec<(String, ForwardExtras)>> = std::sync::Mutex::new(Vec::new());
    let mut warned = WARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if warned.iter().any(|(w, u)| w == what && *u == used) {
        return;
    }
    warned.push((what.to_string(), used));
    tracing::warn!(
        target: "regia_render",
        used = ?used.names(),
        dropped = ?dropped.names(),
        pipelines = what,
        "forward variant past the Adreno shader size ceiling ({limit}): these forward \
         pipelines go without the dropped blocks (ADR-10767, ADR-10861, render.forward_variants)"
    );
}

/// [`fit_under`] the proven ceiling of `entries` ([`ADRENO_LINKED_MAIN`], [`ADRENO_LINKED`]), with
/// this process's measured, cached sizes.
/// The base and every single block fit both (the size guard,
/// `tests::every_keyed_adreno_variant_fits_and_the_base_has_headroom`, holds them), so an ordinary
/// frame measures nothing.
pub(crate) fn fit_adreno(used: ForwardExtras, entries: AdrenoEntries) -> (ForwardExtras, ForwardExtras) {
    if used.bits().count_ones() <= 1 {
        return (used, ForwardExtras::NONE);
    }
    type Sizes = Vec<(ForwardExtras, Option<[usize; 2]>)>;
    static SIZES: std::sync::Mutex<Sizes> = std::sync::Mutex::new(Vec::new());
    let slot = usize::from(entries == AdrenoEntries::TransmitAdd);
    let (order, what): (&[ForwardExtras], &str) = match entries {
        AdrenoEntries::Main => (&DROP_ORDER, "main"),
        AdrenoEntries::TransmitAdd => (&TRANSMIT_DROP_ORDER, "lab transmit add (depth)"),
    };
    let limit = |extras: ForwardExtras| match entries {
        AdrenoEntries::Main => ADRENO_LINKED_MAIN,
        AdrenoEntries::TransmitAdd => transmit_add_ceiling(extras),
    };
    let fit = fit_in_order(used, limit, order, |extras| {
        let mut sizes = SIZES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, size)) = sizes.iter().find(|(e, _)| *e == extras) {
            return size.map(|s| s[slot]);
        }
        let _span = tracing::info_span!("forward_variant_size").entered();
        let size = adreno_variant_sizes(extras);
        sizes.push((extras, size));
        size.map(|s| s[slot])
    });
    warn_dropped(what, used, fit.1, limit(fit.0));
    fit
}

/// A forward family: pipelines composed from the forward shader with a feature define of their
/// own, keyed by the frame's blocks like the main forward pipelines (ADR-10861).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ForwardFamily {
    /// Per-instance glass (`GLASS`): its multiply, refract and add pipelines.
    Glass,
    /// Material mask recolor and decal slots (`MASK_DECALS`).
    MaskDecals,
    /// Thin film over the base specular (`THIN_FILM`).
    ThinFilm,
    /// Runtime weathering layers and the material bent normal (`WEATHERING`).
    Weathering,
    /// Subsurface scattering's draws (`SUBSURFACE`).
    Subsurface,
    /// Order-independent transparency's accumulation (`OIT`).
    Oit,
    /// Baked lightmap receivers on the CPU path (`LIGHTMAP`).
    Lightmap,
    /// Instanced lightmap receivers on the GPU-driven path (`LIGHTMAP`, `GPU_INSTANCED`).
    LightmapInstanced,
    /// Material graphs' forward pipelines (`MATERIAL_GRAPH`): every block when the graph's module
    /// fits (`compose_full_if_it_fits`), not keyed by the frame (their sets resolve before it
    /// picks its blocks).
    Graph,
    /// The visibility-buffer resolve (`VISBUFFER`), both passes.
    Visbuffer,
    /// The visibility resolve's lightmap shade (`VISBUFFER`, `LIGHTMAP`).
    VisbufferLightmap,
    /// Detail maps on the mesh's second UV set (`DETAIL_UV1`, ADR-16444).
    DetailUv1,
}

impl ForwardFamily {
    /// Every family.
    pub const EVERY: [Self; 12] = [
        Self::Glass,
        Self::MaskDecals,
        Self::ThinFilm,
        Self::Weathering,
        Self::Subsurface,
        Self::Oit,
        Self::Lightmap,
        Self::LightmapInstanced,
        Self::Graph,
        Self::Visbuffer,
        Self::VisbufferLightmap,
        Self::DetailUv1,
    ];

    /// The protocol name (`render.forward_variants` `families`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Glass => "glass",
            Self::MaskDecals => "mask_decals",
            Self::ThinFilm => "thin_film",
            Self::Weathering => "weathering",
            Self::Subsurface => "subsurface",
            Self::Oit => "oit",
            Self::Lightmap => "lightmap",
            Self::LightmapInstanced => "lightmap_instanced",
            Self::Graph => "material_graph",
            Self::Visbuffer => "visbuffer",
            Self::VisbufferLightmap => "visbuffer_lightmap",
            Self::DetailUv1 => "detail_uv1",
        }
    }

    /// The fragment entries its pipelines draw with.
    pub(crate) const fn entries(self) -> &'static [&'static str] {
        match self {
            Self::Glass => &[
                "fs_transmit",
                "fs_refract",
                "fs_main",
                "fs_glass_add",
                "fs_canopy_add",
                "fs_canopy_add_front",
            ],
            Self::MaskDecals
            | Self::ThinFilm
            | Self::Weathering
            | Self::Lightmap
            | Self::LightmapInstanced
            | Self::DetailUv1 => &["fs_main"],
            Self::Subsurface => &["fs_subsurface"],
            Self::Oit => &["fs_main", "fs_oit"],
            Self::Graph => &["fs_depth", "fs_main", "fs_oit", "fs_transmit"],
            Self::Visbuffer | Self::VisbufferLightmap => &["fs_vis_resolve"],
        }
    }

    /// Its Adreno composition as the frame builds it, without the workaround's and the blocks'
    /// defines: `(source, file, defines)`. A graph is measured with the validation gate's sample
    /// surface.
    pub(crate) fn composition(
        self,
    ) -> (
        std::borrow::Cow<'static, str>,
        &'static str,
        HashMap<String, ShaderDefValue>,
    ) {
        use std::borrow::Cow;
        let defs = |names: &[&str]| -> HashMap<String, ShaderDefValue> {
            names
                .iter()
                .map(|name| ((*name).to_string(), ShaderDefValue::Bool(true)))
                .collect()
        };
        let forward = Cow::Borrowed(include_str!("../shaders/lab_forward.wgsl"));
        match self {
            Self::Glass => (forward, "lab_forward.wgsl", defs(&["GLASS", "ALPHA_TEST"])),
            Self::MaskDecals => (forward, "lab_forward.wgsl", defs(&["MASK_DECALS", "ALPHA_TEST"])),
            Self::ThinFilm => (forward, "lab_forward.wgsl", defs(&["THIN_FILM", "ALPHA_TEST"])),
            Self::Weathering => (forward, "lab_forward.wgsl", defs(&["WEATHERING", "ALPHA_TEST"])),
            Self::Subsurface => (
                forward,
                "lab_forward.wgsl",
                defs(&["SUBSURFACE", "ALPHA_TEST", "skip_srgb_encode"]),
            ),
            Self::Oit => (
                forward,
                "lab_forward.wgsl",
                defs(&["OIT", "ALPHA_TEST", "skip_srgb_encode"]),
            ),
            Self::Lightmap => (forward, "lab_forward.wgsl", defs(&["LIGHTMAP", "ALPHA_TEST"])),
            Self::LightmapInstanced => (
                forward,
                "lab_forward.wgsl",
                defs(&["GPU_DRIVEN", "GPU_INSTANCED", "LIGHTMAP", "ALPHA_TEST"]),
            ),
            Self::Graph => {
                let code = crate::surface_graph::GraphCode::surface(crate::surface_graph::SAMPLE_SURFACE);
                let source =
                    crate::surface_graph::forward_source_with_code(&code).map_or(forward, Cow::Owned);
                (
                    source,
                    "lab_forward_graph.wgsl",
                    crate::surface_graph::code_defs(&code, &["ALPHA_TEST"]),
                )
            }
            Self::Visbuffer => (
                Cow::Borrowed(crate::visbuffer::gpu::resolve_source()),
                "vis_resolve.wgsl",
                defs(&["VISBUFFER"]),
            ),
            Self::VisbufferLightmap => (
                Cow::Borrowed(crate::visbuffer::gpu::resolve_source()),
                "vis_resolve.wgsl",
                defs(&["VISBUFFER", "LIGHTMAP"]),
            ),
            Self::DetailUv1 => (forward, "lab_forward.wgsl", defs(&["DETAIL_UV1", "ALPHA_TEST"])),
        }
    }
}

/// The ceiling a family's entries are fitted under: [`ADRENO_LINKED`], the lower of the two the
/// Fairphone 5 proved.
pub const ADRENO_FAMILY_LINKED: usize = ADRENO_LINKED;

/// `family`'s Adreno composition with `extras`, measured: its largest entry
/// ([`reachable_expressions`]), or `None` when it does not compose.
pub(crate) fn adreno_family_size(family: ForwardFamily, extras: ForwardExtras) -> Option<usize> {
    let (source, file, mut defs) = family.composition();
    for name in crate::shader_workarounds::workaround_defs(true) {
        defs.insert((*name).to_string(), ShaderDefValue::Bool(true));
    }
    add_off_defs(&mut defs, extras);
    let module = crate::shader_lib::compose_source(&source, file, defs).ok()?;
    module
        .entry_points
        .iter()
        .filter(|entry| {
            entry.stage == naga::ShaderStage::Fragment && family.entries().contains(&entry.name.as_str())
        })
        .map(|entry| reachable_expressions(&module, &entry.function))
        .max()
}

/// The blocks `family` composes in a frame whose main forward pipelines compose `extras`, and the
/// blocks it drops on top: `extras` itself in [`ForwardVariantMode::Full`] ([`ForwardExtras::ALL`])
/// and off Adreno; on Adreno, `extras` without the pane trace (no family entry has it), fitted
/// under [`ADRENO_FAMILY_LINKED`] with measured, cached sizes. The base fits every family (the
/// guard `tests::every_family_variant_fits_under_the_adreno_ceiling`), so a frame without a block
/// measures nothing.
#[must_use]
pub fn family_extras(extras: ForwardExtras, family: ForwardFamily) -> (ForwardExtras, ForwardExtras) {
    if family == ForwardFamily::Graph && per_frame() {
        // A graph composes every block when its module fits ([`compose_full_if_it_fits`]).
        return (ForwardExtras::ALL, ForwardExtras::NONE);
    }
    if extras == ForwardExtras::ALL || !crate::shader_workarounds::sun_shadow_pcf_only() {
        return (extras, ForwardExtras::NONE);
    }
    let used = extras.without(ForwardExtras::PANE_TRACE);
    if used == ForwardExtras::NONE {
        return (used, ForwardExtras::NONE);
    }
    type Sizes = Vec<((ForwardFamily, ForwardExtras), Option<usize>)>;
    static SIZES: std::sync::Mutex<Sizes> = std::sync::Mutex::new(Vec::new());
    let fit = fit_under(used, ADRENO_FAMILY_LINKED, |set| {
        let mut sizes = SIZES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, size)) = sizes.iter().find(|(key, _)| *key == (family, set)) {
            return *size;
        }
        let _span = tracing::info_span!("forward_family_size").entered();
        let size = adreno_family_size(family, set);
        sizes.push(((family, set), size));
        size
    });
    warn_dropped(family.name(), used, fit.1, ADRENO_FAMILY_LINKED);
    fit
}

/// Modules [`compose_full_if_it_fits`] composed with every block, and those it trimmed.
static FULL_FIT_MODULES: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// The largest fragment entry of `module` ([`reachable_expressions`]); 0 without one.
pub(crate) fn largest_fragment(module: &naga::Module) -> usize {
    module
        .entry_points
        .iter()
        .filter(|entry| entry.stage == naga::ShaderStage::Fragment)
        .map(|entry| reachable_expressions(module, &entry.function))
        .max()
        .unwrap_or(0)
}

/// Composes a forward module whose pipelines resolve before the frame picks its blocks (material
/// graphs, the single-pass visibility resolve; ADR-10861) with every per-frame block: `defs(true)`
/// gives its defines with the full set keyed, `defs(false)` unkeyed. In per-frame mode on Adreno a
/// module whose largest fragment entry is past [`ADRENO_FAMILY_LINKED`] composes unkeyed instead
/// (without the five ADR-10754 blocks), counted
/// ([`ForwardVariantsReport::trimmed_modules`]) and warned once. Elsewhere it is the module it
/// always was.
///
/// # Errors
///
/// [`crate::RenderError::Shader`] when the module does not compose.
pub(crate) fn compose_full_if_it_fits(
    source: &str,
    file: &str,
    defs: impl Fn(bool) -> HashMap<String, ShaderDefValue>,
) -> Result<naga::Module, crate::RenderError> {
    use std::sync::atomic::Ordering;
    if !per_frame() {
        return crate::shader_lib::compose_source(source, file, defs(false));
    }
    let module = crate::shader_lib::compose_source(source, file, defs(true))?;
    let size = largest_fragment(&module);
    if !crate::shader_workarounds::sun_shadow_pcf_only() || size <= ADRENO_FAMILY_LINKED {
        FULL_FIT_MODULES[0].fetch_add(1, Ordering::Relaxed);
        return Ok(module);
    }
    if FULL_FIT_MODULES[1].fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::warn!(
            target: "regia_render",
            file,
            size,
            "forward module past the Adreno shader size ceiling ({ADRENO_FAMILY_LINKED}) with every \
             per-frame block: it goes without the five ADR-10754 blocks (ADR-10861, \
             render.forward_variants trimmed_modules)"
        );
    }
    let trimmed_defs = defs(false);
    let trimmed = crate::shader_lib::compose_source(source, file, trimmed_defs.clone())?;
    if largest_fragment(&trimmed) <= ADRENO_FAMILY_LINKED {
        return Ok(trimmed);
    }
    let mut card_defs = trimmed_defs;
    card_defs.insert("FORWARD_NO_MESH_OCCLUDERS".into(), ShaderDefValue::Bool(true));
    card_defs.insert("FORWARD_NO_FAR_BAND".into(), ShaderDefValue::Bool(true));
    let fitted = crate::shader_lib::compose_source(source, file, card_defs)?;
    if largest_fragment(&fitted) > ADRENO_FAMILY_LINKED {
        return Err(crate::RenderError::Shader(format!(
            "forward graph exceeds the proven {ADRENO_FAMILY_LINKED} expression ceiling"
        )));
    }
    Ok(fitted)
}

/// Modules [`compose_full_if_it_fits`] trimmed so far in this process.
#[must_use]
pub(crate) fn trimmed_modules() -> u64 {
    FULL_FIT_MODULES[1].load(std::sync::atomic::Ordering::Relaxed)
}

/// The agent-protocol view of the per-frame variants (`render.forward_variants`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardVariantsReport {
    /// The process's mode.
    pub mode: ForwardVariantMode,
    /// The blocks the last frame used.
    pub used: ForwardExtras,
    /// The blocks the last frame's keyed forward pipelines composed.
    pub composed: ForwardExtras,
    /// Blocks the last frame used but did not compose: its set measured past the Adreno ceiling
    /// ([`ADRENO_LINKED`]), so they were dropped to keep the pipelines linkable (none elsewhere).
    pub dropped: ForwardExtras,
    /// Blocks the last frame's `lab transmit add (depth)` pipeline (transmissive materials, entry
    /// `fs_transmit_add`, the largest) dropped on top of [`Self::dropped`] (none elsewhere).
    pub transmit_dropped: ForwardExtras,
    /// Distinct block sets among the per-object forward sets built so far.
    pub sets_by_extras: Vec<(ForwardExtras, usize)>,
    /// Distinct block sets among the GPU-driven colour pipelines built so far.
    pub gpu_color_by_extras: Vec<(ForwardExtras, usize)>,
    /// Per forward family, the blocks its pipelines compose in a frame like the last one, and
    /// those it drops on top of [`Self::dropped`] (none elsewhere than on Adreno, ADR-10861).
    pub families: Vec<(ForwardFamily, ForwardExtras, ForwardExtras)>,
    /// Material-graph and single-pass resolve modules this process composed without the five
    /// ADR-10754 blocks because their full module is past the Adreno ceiling (0 elsewhere,
    /// ADR-10861).
    pub trimmed_modules: u64,
}

/// Counts of `keys` by set, sorted by set.
pub(crate) fn count_by_extras(keys: impl Iterator<Item = ForwardExtras>) -> Vec<(ForwardExtras, usize)> {
    let mut counts = std::collections::BTreeMap::new();
    for key in keys {
        *counts.entry(key).or_insert(0usize) += 1;
    }
    counts.into_iter().collect()
}

#[cfg(test)]
mod tests;
