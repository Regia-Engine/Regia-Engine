// SPDX-License-Identifier: MPL-2.0
//! Particle material graphs ([`GraphDomain::Particle`], ADR-16099): the unlit sprite domain a
//! `.vfx.ron` emitter draws its billboards with.
//!
//! A particle graph compiles to one WGSL function,
//! `fn particle_material(in: ParticleMaterialInput) -> ParticleMaterialOutput`, over the
//! contract structs in [`PARTICLE_CONTRACT_WGSL`]. The graph reads the particle through `Input`
//! nodes named in [`PARTICLE_INPUTS`] (plus `TexCoord`, `VertexColor` and `Time`, which read the
//! same fields), and its parameters through `mg_particle_param(slot)`, which the cook bakes from
//! the declared defaults ([`particle_param_wgsl`]): a particle graph has no material uniform, so
//! one cooked graph is one shader. The host shader composes
//! [`CookedParticleGraph::shader_source`] after its own bindings and calls `particle_material`
//! from its fragment stage.
//!
//! Unset outputs fall back to the particle itself: `base_color` to the particle color's `rgb`,
//! `alpha` to its `a`, `emissive` to black. So an empty particle graph draws the particle's
//! color as a flat quad.

use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, CompileErrors, compile_with, default_params, fnv64};
use crate::format::{GraphDomain, MaterialGraph, ValueType};

/// The particle inputs a particle graph reads with `Input(name)`, with their types: the sprite
/// UV (`0..=1`, `v` down), the particle color (linear `rgb` and alpha after the emitter's color
/// curves), the normalized age (`0` at spawn, `1` at death), the flipbook frame index (a whole
/// number) and the blend factor towards the next frame (`0..1`).
pub const PARTICLE_INPUTS: [(&str, ValueType); 5] = [
    ("uv", ValueType::Vec2),
    ("color", ValueType::Vec4),
    ("age", ValueType::Float),
    ("frame", ValueType::Float),
    ("frame_blend", ValueType::Float),
];

/// The type and the `ParticleMaterialInput` field of particle input `name`, or `None` for a
/// name not in [`PARTICLE_INPUTS`].
#[must_use]
pub fn particle_input(name: &str) -> Option<(ValueType, &'static str)> {
    let field = match name {
        "uv" => "uv",
        "color" => "vertex_color",
        "age" => "age",
        "frame" => "frame",
        "frame_blend" => "frame_blend",
        _ => return None,
    };
    PARTICLE_INPUTS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|&(_, ty)| (ty, field))
}

/// The structs a particle graph's function takes and returns. A host shader that calls
/// `particle_material` includes these once, before the graph code.
pub const PARTICLE_CONTRACT_WGSL: &str = "\
struct ParticleMaterialInput {
    uv: vec2<f32>,
    vertex_color: vec4<f32>,
    time: f32,
    age: f32,
    frame: f32,
    frame_blend: f32,
}

struct ParticleMaterialOutput {
    color: vec3<f32>,
    alpha: f32,
    emissive: vec3<f32>,
}
";

/// Version of the cooked particle payload ([`CookedParticleGraph::version`]).
pub const COOKED_PARTICLE_GRAPH_VERSION: u32 = 1;

/// Type path recorded in the cooked header and the manifest.
pub const COOKED_PARTICLE_GRAPH_TYPE_PATH: &str = "regia_matgraph::CookedParticleGraph";

/// `fn mg_particle_param(slot: u32) -> vec4<f32>`: the baked parameter block, `params[i]` at
/// slot `i + 1` (slot 0 is the clock slot of the surface domain and stays unused). A `switch`
/// rather than a constant array: function-local arrays indexed by a runtime value are slow or
/// refused on some drivers (ADR-026).
#[must_use]
pub fn particle_param_wgsl(params: &[[f32; 4]]) -> String {
    use std::fmt::Write as _;
    let mut src = String::from("fn mg_particle_param(slot: u32) -> vec4<f32> {\n    switch slot {\n");
    for (i, v) in params.iter().enumerate() {
        let _ = writeln!(
            src,
            "        case {}u: {{ return vec4<f32>({}, {}, {}, {}); }}",
            i + 1,
            wgsl_f32(v[0]),
            wgsl_f32(v[1]),
            wgsl_f32(v[2]),
            wgsl_f32(v[3])
        );
    }
    src.push_str("        default: { return vec4<f32>(0.0); }\n    }\n}\n");
    src
}

/// A WGSL `f32` literal that parses back to `v` (non-finite values bake as `0.0`; the compiler
/// refuses them before this runs).
fn wgsl_f32(v: f32) -> String {
    if !v.is_finite() {
        return "0.0".into();
    }
    let text = format!("{v:?}");
    if text.contains('.') || text.contains('e') {
        text
    } else {
        format!("{text}.0")
    }
}

/// Parses and validates generated particle code in a stand-in host: the contract, an empty
/// parameter block, the code and a fragment entry point that calls `particle_material`.
///
/// # Errors
///
/// The parse or validation message.
pub fn validate_particle_code(code: &str) -> Result<(), String> {
    let source = format!(
        "{PARTICLE_CONTRACT_WGSL}{}{code}\n\
         @fragment\n\
         fn mg_particle_check(@location(0) uv: vec2<f32>) -> @location(0) vec4<f32> {{\n    \
         let o = particle_material(ParticleMaterialInput(uv, vec4<f32>(1.0), 0.0, uv.x, 0.0, uv.y));\n    \
         return vec4<f32>(o.color + o.emissive, o.alpha);\n}}\n",
        particle_param_wgsl(&[])
    );
    let module = naga::front::wgsl::parse_str(&source).map_err(|e| e.message().to_string())?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    )
    .validate(&module)
    .map(|_| ())
    .map_err(|e| e.as_inner().to_string())
}

/// A cooked particle graph could not be built or read.
#[derive(Debug, thiserror::Error)]
pub enum CookedParticleError {
    /// The graph does not compile.
    #[error(transparent)]
    Compile(#[from] CompileErrors),
    /// The graph's domain is not [`GraphDomain::Particle`].
    #[error("`{0}` is a surface graph; a particle emitter draws only a graph with `domain: Particle`")]
    NotParticle(String),
    /// Postcard encode/decode.
    #[error("cooked particle graph: {0}")]
    Postcard(#[from] postcard::Error),
    /// The payload is newer than this engine.
    #[error(
        "cooked particle graph v{found} is newer than this engine (v{COOKED_PARTICLE_GRAPH_VERSION}); recook"
    )]
    NewerVersion {
        /// Version in the payload.
        found: u32,
    },
    /// A parameter is NaN or infinite, or there are more than [`crate::MAX_PARAMS`].
    #[error("cooked particle graph has an invalid parameter block")]
    BadParams,
}

/// A particle graph ready to draw: the generated function, its baked parameter block and the
/// key a renderer caches its pipeline under. Loading one is a postcard decode: no graph compile.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CookedParticleGraph {
    /// Payload version ([`COOKED_PARTICLE_GRAPH_VERSION`]).
    pub version: u32,
    /// The source graph's name (diagnostics only; not part of [`Self::key`]).
    pub name: String,
    /// The generated `particle_material` function.
    pub wgsl: String,
    /// The graph reads `Time`.
    pub uses_time: bool,
    /// Parameter values by declaration order (slot `i + 1`), as `vec4`.
    pub params: Vec<[f32; 4]>,
    /// Pipeline key: FNV-1a 64 of [`Self::shader_source`]. Two graphs with the same code and
    /// parameter values share it (and one pipeline).
    pub key: u64,
}

impl CookedParticleGraph {
    /// Compiles `graph` (declared switch defaults and parameter defaults) and bakes it.
    ///
    /// # Errors
    ///
    /// [`CookedParticleError::NotParticle`] for a surface graph, or the compile errors.
    pub fn cook(graph: &MaterialGraph) -> Result<Self, CookedParticleError> {
        if graph.domain != GraphDomain::Particle {
            return Err(CookedParticleError::NotParticle(graph.name.clone()));
        }
        let compiled = compile_with(graph, &std::collections::BTreeMap::new())?;
        let block = default_params(graph, 0.0);
        let params: Vec<[f32; 4]> = compiled
            .params
            .iter()
            .map(|p| block.get(p.slot).copied().unwrap_or([0.0; 4]))
            .collect();
        let mut cooked = Self {
            version: COOKED_PARTICLE_GRAPH_VERSION,
            name: graph.name.clone(),
            wgsl: compiled.wgsl.to_string(),
            uses_time: compiled.uses_time,
            params,
            key: 0,
        };
        cooked.key = fnv64(cooked.shader_source().as_bytes());
        Ok(cooked)
    }

    /// The code a host composes after its bindings: the contract structs, the parameter block
    /// and the graph function.
    #[must_use]
    pub fn shader_source(&self) -> String {
        format!(
            "{PARTICLE_CONTRACT_WGSL}{}{}",
            particle_param_wgsl(&self.params),
            self.wgsl
        )
    }

    /// Encodes the cooked payload.
    ///
    /// # Errors
    ///
    /// [`CookedParticleError::Postcard`].
    pub fn to_postcard(&self) -> Result<Vec<u8>, CookedParticleError> {
        Ok(postcard::to_allocvec(self)?)
    }

    /// Decodes a cooked payload, rejecting a newer version and a malformed parameter block.
    ///
    /// # Errors
    ///
    /// [`CookedParticleError`].
    pub fn from_postcard(bytes: &[u8]) -> Result<Self, CookedParticleError> {
        let cooked: Self = postcard::from_bytes(bytes)?;
        if cooked.version > COOKED_PARTICLE_GRAPH_VERSION {
            return Err(CookedParticleError::NewerVersion {
                found: cooked.version,
            });
        }
        if cooked.params.len() > crate::compile::MAX_PARAMS
            || cooked.params.iter().flatten().any(|v| !v.is_finite())
        {
            return Err(CookedParticleError::BadParams);
        }
        Ok(cooked)
    }
}

/// The error a particle-only read gets in a surface graph (and the reverse), shared by the
/// lowering and type passes.
pub(crate) fn surface_input_error(node: &str, input: &str) -> CompileError {
    let hint = if particle_input(input).is_some() {
        format!(
            "`{input}` is a particle input; set the graph's `domain: Particle` to read it (Input is only valid inside a material function or a particle graph)"
        )
    } else {
        "Input is only valid inside a material function".to_string()
    };
    CompileError {
        node: Some(node.to_string()),
        message: hint,
    }
}
