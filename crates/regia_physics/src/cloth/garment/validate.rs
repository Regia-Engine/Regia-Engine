// SPDX-License-Identifier: MPL-2.0
//! The rules of a `.garment.ron` that can be checked without its meshes.

use std::collections::{BTreeMap, BTreeSet};
use std::f32::consts::PI;

use super::super::asset::{MapData, MeshRef, RenderMeshRef};
use super::{
    BodyMeshCollider, GARMENT_FORMAT_VERSION, GARMENT_MAP_NAMES, GarmentCollision, GarmentError,
    GarmentLayerSource, GarmentLodSource, GarmentSolverChoice, GarmentSource, GarmentTetPart, JointPinDef,
    LearnedClothParams, MAX_GARMENT_COLLIDERS, MAX_GARMENT_LAYERS, MAX_GARMENT_LODS, MAX_GARMENT_NAME_BYTES,
    MAX_GARMENT_STITCHES, MAX_GARMENT_TETS, MAX_LAYER_NAME_BYTES, ModelRef, PatternRestKind,
    RestDihedralMode, StandInProxy, StandInShape, StitchDef, invalid,
};

fn bad_layer(reason: impl Into<String>) -> GarmentError {
    GarmentError::BadLayer {
        reason: reason.into(),
    }
}

fn bad_stitch(reason: impl Into<String>) -> GarmentError {
    GarmentError::BadStitch {
        reason: reason.into(),
    }
}

/// Refuses a version this build does not read.
pub(super) fn version(found: u32) -> Result<(), GarmentError> {
    if found > GARMENT_FORMAT_VERSION {
        return Err(GarmentError::UnsupportedVersion {
            found,
            supported: GARMENT_FORMAT_VERSION,
        });
    }
    if found == 0 {
        return Err(invalid("format_version 0"));
    }
    Ok(())
}

/// The accepted values of a number. NaN and infinity are never accepted.
#[derive(Clone, Copy)]
enum Range {
    Finite,
    /// Greater than zero.
    Positive,
    /// Zero or more.
    NonNegative,
    /// Between two values, both included.
    Within(f32, f32),
}

impl Range {
    fn accepts(self, value: f32) -> bool {
        value.is_finite()
            && match self {
                Self::Finite => true,
                Self::Positive => value > 0.0,
                Self::NonNegative => value >= 0.0,
                Self::Within(low, high) => (low..=high).contains(&value),
            }
    }
}

fn check(what: &str, value: f32, range: Range) -> Result<(), GarmentError> {
    if range.accepts(value) {
        return Ok(());
    }
    let rule = match range {
        Range::Finite => "must be finite".to_owned(),
        Range::Positive => "must be finite and greater than 0".to_owned(),
        Range::NonNegative => "must be finite and at least 0".to_owned(),
        Range::Within(low, high) => format!("must be in {low}..={high}"),
    };
    Err(invalid(format!("{what} is {value}, {rule}")))
}

fn check_count(what: &str, value: u32, low: u32, high: u32) -> Result<(), GarmentError> {
    if (low..=high).contains(&value) {
        Ok(())
    } else {
        Err(invalid(format!("{what} is {value}, must be in {low}..={high}")))
    }
}

fn check_text(what: &str, text: &str) -> Result<(), GarmentError> {
    if text.trim().is_empty() {
        Err(invalid(format!("{what} is empty")))
    } else {
        Ok(())
    }
}

fn check_mesh(what: &str, mesh: &MeshRef) -> Result<(), GarmentError> {
    check_text(&format!("{what} source"), &mesh.source)?;
    check_text(&format!("{what} node"), &mesh.node)
}

fn check_render_mesh(what: &str, mesh: Option<&RenderMeshRef>) -> Result<(), GarmentError> {
    let Some(mesh) = mesh else { return Ok(()) };
    check_text(&format!("{what} source"), &mesh.source)?;
    check_text(&format!("{what} node"), &mesh.node)
}

/// Checks a whole garment.
pub(super) fn garment(source: &GarmentSource) -> Result<(), GarmentError> {
    version(source.format_version)?;
    check_text("name", &source.name)?;
    if source.name.len() > MAX_GARMENT_NAME_BYTES {
        return Err(invalid(format!(
            "name has {} bytes, the most is {MAX_GARMENT_NAME_BYTES}",
            source.name.len()
        )));
    }
    if let Some(skeleton) = &source.skeleton {
        check_text("skeleton", skeleton)?;
    }
    model(source)?;
    layers(&source.layers)?;
    stitches(source)?;
    if let Some(part) = &source.tets {
        tet_part(part, source.layers.len())?;
    }
    collision(&source.collision)?;
    learned("learned_params", &source.learned_params)?;
    source
        .xpbd_fallback
        .validate()
        .map_err(|e| invalid(format!("xpbd_fallback: {e}")))?;
    lods(source)
}

fn model(source: &GarmentSource) -> Result<(), GarmentError> {
    if let Some(ModelRef { path, blake3 }) = &source.model {
        check_text("model path", path)?;
        if blake3.len() != 64 || !blake3.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(invalid("model blake3 must be 64 lowercase hexadecimal digits"));
        }
        return Ok(());
    }
    if source.solver.needs_model() {
        return Err(invalid(format!("solver {:?} needs a model", source.solver)));
    }
    match source
        .lods
        .iter()
        .position(|lod| lod.preferred_solver.needs_model())
    {
        Some(i) => Err(invalid(format!(
            "lods[{i}] prefers {:?}, which needs a model",
            source.lods[i].preferred_solver
        ))),
        None => Ok(()),
    }
}

fn layers(layers: &[GarmentLayerSource]) -> Result<(), GarmentError> {
    if layers.is_empty() || layers.len() > MAX_GARMENT_LAYERS {
        return Err(bad_layer(format!(
            "{} layers, a garment has 1 to {MAX_GARMENT_LAYERS}",
            layers.len()
        )));
    }
    let mut names = BTreeSet::new();
    for (i, layer) in layers.iter().enumerate() {
        if layer.name.trim().is_empty() {
            return Err(bad_layer(format!("layers[{i}] has an empty name")));
        }
        if layer.name.len() > MAX_LAYER_NAME_BYTES {
            return Err(bad_layer(format!(
                "the name of layers[{i}] has {} bytes, the most is {MAX_LAYER_NAME_BYTES}",
                layer.name.len()
            )));
        }
        if !names.insert(layer.name.as_str()) {
            return Err(bad_layer(format!("two layers are named {:?}", layer.name)));
        }
        self::layer(layer)?;
    }
    Ok(())
}

fn layer(layer: &GarmentLayerSource) -> Result<(), GarmentError> {
    let name = &layer.name;
    check_mesh(&format!("layer {name:?} sim_mesh"), &layer.sim_mesh)?;
    check_render_mesh(&format!("layer {name:?} render_mesh"), layer.render_mesh.as_ref())?;
    check(
        &format!("layer {name:?} layer_gap"),
        layer.layer_gap,
        Range::NonNegative,
    )?;
    if let PatternRestKind::UvPattern {
        uv_set,
        meters_per_uv,
    } = layer.pattern_rest
    {
        let bad = |reason: String| GarmentError::BadPattern {
            reason: format!("layer {name:?}: {reason}"),
        };
        if uv_set > 1 {
            return Err(bad(format!("uv_set is {uv_set}, must be 0 or 1")));
        }
        if !Range::Positive.accepts(meters_per_uv) {
            return Err(bad(format!(
                "meters_per_uv is {meters_per_uv}, must be finite and greater than 0"
            )));
        }
    }
    dihedrals(name, &layer.rest_dihedrals)?;
    for (map, data) in &layer.maps {
        vertex_map(name, map, data)?;
    }
    check(
        &format!("layer {name:?} attach_slack"),
        layer.attach_slack,
        Range::NonNegative,
    )?;
    check(
        &format!("layer {name:?} attach_damping"),
        layer.attach_damping,
        Range::NonNegative,
    )?;
    joint_pins(layer)
}

/// Checks that each joint pin names a joint, is listed once and has `pin` 1. A vertex outside a
/// dense map is the cooker's to refuse, which knows the vertex count.
fn joint_pins(layer: &GarmentLayerSource) -> Result<(), GarmentError> {
    let name = &layer.name;
    let pin = layer.maps.get("pin").map(PinLookup::new);
    let mut vertices = BTreeSet::new();
    for JointPinDef { vertex, joint } in &layer.joint_pins {
        check_text(&format!("layer {name:?} joint of joint pin {vertex}"), joint)?;
        if !vertices.insert(*vertex) {
            return Err(invalid(format!(
                "layer {name:?} joint_pins lists vertex {vertex} twice"
            )));
        }
        let pinned = match &pin {
            Some(map) => map.get(*vertex),
            None => Some(0.0),
        };
        if pinned == Some(0.0) {
            return Err(invalid(format!(
                "layer {name:?} joint pin of vertex {vertex} needs 1 in the \"pin\" map, which has 0"
            )));
        }
    }
    Ok(())
}

/// Reads single values of a map without expanding it.
enum PinLookup<'a> {
    Dense(&'a [f32]),
    Sparse(f32, BTreeMap<u32, f32>),
}

impl<'a> PinLookup<'a> {
    fn new(data: &'a MapData) -> Self {
        match data {
            MapData::Dense(values) => Self::Dense(values),
            MapData::Sparse { default, entries } => Self::Sparse(*default, entries.iter().copied().collect()),
        }
    }

    /// The value of `vertex`; `None` past the end of a dense map.
    fn get(&self, vertex: u32) -> Option<f32> {
        match self {
            Self::Dense(values) => values.get(vertex as usize).copied(),
            Self::Sparse(default, entries) => Some(entries.get(&vertex).copied().unwrap_or(*default)),
        }
    }
}

fn dihedrals(layer: &str, mode: &RestDihedralMode) -> Result<(), GarmentError> {
    let RestDihedralMode::Authored {
        default_rad,
        overrides,
    } = mode
    else {
        return Ok(());
    };
    let angle = |what: &str, value: f32| {
        if value > -PI && value <= PI {
            Ok(())
        } else {
            Err(invalid(format!(
                "layer {layer:?} {what} is {value}, must be in (-pi, pi]"
            )))
        }
    };
    angle("default_rad", *default_rad)?;
    let mut edges = BTreeSet::new();
    for hinge in overrides {
        let (a, b) = hinge.edge;
        if a == b {
            return Err(invalid(format!(
                "layer {layer:?} hinge edge ({a}, {b}) joins a vertex to itself"
            )));
        }
        let edge = if a < b { (a, b) } else { (b, a) };
        if !edges.insert(edge) {
            return Err(invalid(format!(
                "layer {layer:?} hinge edge ({a}, {b}) is listed twice"
            )));
        }
        angle(&format!("angle_rad of edge ({a}, {b})"), hinge.angle_rad)?;
    }
    Ok(())
}

/// The accepted values of a vertex map (`pin` has a rule of its own on top).
fn map_range(map: &str) -> Option<Range> {
    Some(match map {
        "tri_ke" | "tri_ka" | "edge_ke" | "reach" => Range::NonNegative,
        "density" => Range::Positive,
        "friction" => Range::Within(0.0, 2.0),
        "pin" | "attach" | "sim_mix" => Range::Within(0.0, 1.0),
        "standoff" => Range::Finite,
        _ => return None,
    })
}

fn vertex_map(layer: &str, map: &str, data: &MapData) -> Result<(), GarmentError> {
    let Some(range) = map_range(map) else {
        return Err(invalid(format!(
            "layer {layer:?} has an unknown map {map:?}, the names are {}",
            GARMENT_MAP_NAMES.join(", ")
        )));
    };
    let value = |at: &dyn Fn() -> String, value: f32| {
        if !range.accepts(value) {
            return check(&format!("layer {layer:?} map {map:?} {}", at()), value, range);
        }
        if map == "pin" && value > 0.0 && value < 1.0 {
            return Err(invalid(format!(
                "layer {layer:?} map \"pin\" {} is {value}, must be 0 or 1",
                at()
            )));
        }
        Ok(())
    };
    match data {
        MapData::Dense(values) => {
            for (i, v) in values.iter().enumerate() {
                value(&|| format!("vertex {i}"), *v)?;
            }
        }
        MapData::Sparse { default, entries } => {
            value(&|| "default".to_owned(), *default)?;
            let mut seen = BTreeSet::new();
            for (i, v) in entries {
                if !seen.insert(*i) {
                    return Err(invalid(format!(
                        "layer {layer:?} map {map:?} lists vertex {i} twice"
                    )));
                }
                value(&|| format!("vertex {i}"), *v)?;
            }
        }
    }
    Ok(())
}

fn stitch_numbers(list: &str, index: usize, stitch: &StitchDef) -> Result<(), GarmentError> {
    let numbers = [
        ("rest_length", Some(stitch.rest_length)),
        ("stiffness", stitch.stiffness),
    ];
    for (field, value) in numbers {
        if let Some(value) = value
            && !Range::NonNegative.accepts(value)
        {
            return Err(bad_stitch(format!(
                "{list}[{index}] {field} is {value}, must be finite and at least 0"
            )));
        }
    }
    Ok(())
}

fn stitches(source: &GarmentSource) -> Result<(), GarmentError> {
    if source.stitches.len() > MAX_GARMENT_STITCHES {
        return Err(bad_stitch(format!(
            "{} stitches, the most is {MAX_GARMENT_STITCHES}",
            source.stitches.len()
        )));
    }
    let layers = source.layers.len();
    for (i, stitch) in source.stitches.iter().enumerate() {
        for layer in [stitch.a_layer, stitch.b_layer] {
            if layer as usize >= layers {
                return Err(bad_stitch(format!(
                    "stitches[{i}] names layer {layer} of a garment with {layers}"
                )));
            }
        }
        if (stitch.a_layer, stitch.a_vertex) == (stitch.b_layer, stitch.b_vertex) {
            return Err(bad_stitch(format!("stitches[{i}] joins a vertex to itself")));
        }
        stitch_numbers("stitches", i, stitch)?;
        if stitch.weld && stitch.a_layer != stitch.b_layer {
            return Err(bad_stitch(format!("stitches[{i}] welds two different layers")));
        }
        if stitch.weld && stitch.rest_length > 0.0 {
            return Err(bad_stitch(format!(
                "stitches[{i}] is a weld with rest_length {}, a weld needs 0",
                stitch.rest_length
            )));
        }
    }
    Ok(())
}

fn tet_part(part: &GarmentTetPart, layers: usize) -> Result<(), GarmentError> {
    check_mesh("tets source", &part.source)?;
    if part.tets.is_empty() || part.tets.len() > MAX_GARMENT_TETS {
        return Err(invalid(format!(
            "tets has {} tetrahedra, must have 1 to {MAX_GARMENT_TETS}",
            part.tets.len()
        )));
    }
    for (i, tet) in part.tets.iter().enumerate() {
        if (1..4).any(|k| tet[..k].contains(&tet[k])) {
            return Err(invalid(format!("tets[{i}] repeats a vertex")));
        }
    }
    check("tets youngs_modulus", part.youngs_modulus, Range::Positive)?;
    check("tets poissons_ratio", part.poissons_ratio, Range::NonNegative)?;
    if part.poissons_ratio >= 0.499 {
        return Err(invalid(format!(
            "tets poissons_ratio is {}, must be less than 0.499",
            part.poissons_ratio
        )));
    }
    check("tets density", part.density, Range::Positive)?;
    if part.attach_stitches.len() > MAX_GARMENT_STITCHES {
        return Err(bad_stitch(format!(
            "{} attach_stitches, the most is {MAX_GARMENT_STITCHES}",
            part.attach_stitches.len()
        )));
    }
    for (i, stitch) in part.attach_stitches.iter().enumerate() {
        if stitch.a_layer as usize >= layers {
            return Err(bad_stitch(format!(
                "attach_stitches[{i}] names layer {} of a garment with {layers}",
                stitch.a_layer
            )));
        }
        if stitch.b_layer as usize != layers {
            return Err(bad_stitch(format!(
                "attach_stitches[{i}] has b_layer {}, the tet part is {layers} (the number of layers)",
                stitch.b_layer
            )));
        }
        if stitch.weld {
            return Err(bad_stitch(format!(
                "attach_stitches[{i}] is a weld, a tet part is only sprung"
            )));
        }
        stitch_numbers("attach_stitches", i, stitch)?;
    }
    Ok(())
}

fn collision(collision: &GarmentCollision) -> Result<(), GarmentError> {
    let total = collision.proxies.len() + collision.stand_ins.len();
    if total > MAX_GARMENT_COLLIDERS {
        return Err(invalid(format!(
            "collision has {total} proxies and stand-ins, the most is {MAX_GARMENT_COLLIDERS}"
        )));
    }
    let mut names = BTreeSet::new();
    for (i, proxy) in collision.proxies.iter().enumerate() {
        check_text(&format!("collision proxies[{i}]"), proxy)?;
        if !names.insert(proxy.as_str()) {
            return Err(invalid(format!("collision proxies lists {proxy:?} twice")));
        }
    }
    for (i, stand_in) in collision.stand_ins.iter().enumerate() {
        self::stand_in(&format!("collision stand_ins[{i}]"), stand_in)?;
    }
    if let Some(BodyMeshCollider {
        mesh,
        contact_radius,
        friction,
    }) = &collision.body_mesh
    {
        check_mesh("collision body_mesh", mesh)?;
        check(
            "collision body_mesh contact_radius",
            *contact_radius,
            Range::NonNegative,
        )?;
        check("collision body_mesh friction", *friction, Range::Within(0.0, 2.0))?;
    }
    Ok(())
}

fn stand_in(what: &str, stand_in: &StandInProxy) -> Result<(), GarmentError> {
    check_text(&format!("{what} joint"), &stand_in.joint)?;
    let radius = match stand_in.shape {
        StandInShape::Sphere { radius } => radius,
        StandInShape::Capsule {
            half_height, radius, ..
        } => {
            check(&format!("{what} half_height"), half_height, Range::NonNegative)?;
            radius
        }
    };
    check(&format!("{what} radius"), radius, Range::Positive)?;
    let (x, y, z) = stand_in.offset;
    for component in [x, y, z] {
        check(&format!("{what} offset"), component, Range::Finite)?;
    }
    check(
        &format!("{what} friction"),
        stand_in.friction,
        Range::Within(0.0, 2.0),
    )
}

fn learned(what: &str, p: &LearnedClothParams) -> Result<(), GarmentError> {
    let numbers = [
        ("dt", p.dt, Range::Within(1e-4, 1.0 / 30.0)),
        ("query_radius", p.query_radius, Range::Within(1e-3, 0.2)),
        ("gamma", p.gamma, Range::Within(0.1, 0.99)),
        ("contact_radius", p.contact_radius, Range::Within(1e-4, 0.05)),
        ("contact_stiffness", p.contact_stiffness, Range::Positive),
        ("friction_eps", p.friction_eps, Range::Within(1e-5, 1.0)),
        ("attach_stiffness", p.attach_stiffness, Range::NonNegative),
        ("stitch_stiffness", p.stitch_stiffness, Range::NonNegative),
        ("damping", p.damping, Range::Within(0.0, 20.0)),
        ("gravity_scale", p.gravity_scale, Range::Within(-4.0, 4.0)),
        ("wind_scale", p.wind_scale, Range::Within(0.0, 10.0)),
        ("inertia_scale", p.inertia_scale, Range::Within(0.0, 1.0)),
        ("teleport_distance", p.teleport_distance, Range::Positive),
        ("learned_max_distance", p.learned_max_distance, Range::Positive),
    ];
    for (field, value, range) in numbers {
        check(&format!("{what} {field}"), value, range)?;
    }
    let counts = [
        ("substeps", p.substeps, 16),
        ("iterations", p.iterations, 30),
        ("min_iterations", p.min_iterations, p.iterations),
        ("max_substeps_per_frame", p.max_substeps_per_frame, 32),
    ];
    for (field, value, high) in counts {
        check_count(&format!("{what} {field}"), value, 1, high)?;
    }
    Ok(())
}

fn lods(source: &GarmentSource) -> Result<(), GarmentError> {
    if source.lods.len() > MAX_GARMENT_LODS {
        return Err(invalid(format!(
            "{} lods, the most is {MAX_GARMENT_LODS}",
            source.lods.len()
        )));
    }
    let mut nearest = 0.0;
    for (i, lod) in source.lods.iter().enumerate() {
        let what = format!("lods[{i}]");
        check(&format!("{what} distance_m"), lod.distance_m, Range::Positive)?;
        if lod.distance_m <= nearest {
            return Err(invalid(format!(
                "{what} distance_m is {}, must be greater than the {nearest} before it",
                lod.distance_m
            )));
        }
        nearest = lod.distance_m;
        lod_layers(&what, lod, &source.layers)?;
        // The solver runs the parameters after the overrides, so those are what must be in range.
        learned(
            &format!("{what} learned_overrides"),
            &source.learned_params.with_overrides(&lod.learned_overrides),
        )?;
        source
            .xpbd_fallback
            .apply(&lod.xpbd_overrides)
            .validate()
            .map_err(|e| invalid(format!("{what} xpbd_overrides: {e}")))?;
    }
    Ok(())
}

fn lod_layers(what: &str, lod: &GarmentLodSource, layers: &[GarmentLayerSource]) -> Result<(), GarmentError> {
    if lod.preferred_solver == GarmentSolverChoice::Skinned && !lod.layers.is_empty() {
        return Err(bad_layer(format!("{what} is Skinned and must list no layers")));
    }
    let mut names = BTreeSet::new();
    for layer in &lod.layers {
        let name = &layer.name;
        if !layers.iter().any(|l| l.name == *name) {
            return Err(bad_layer(format!("{what} names an unknown layer {name:?}")));
        }
        if !names.insert(name.as_str()) {
            return Err(bad_layer(format!("{what} lists layer {name:?} twice")));
        }
        check_mesh(&format!("{what} layer {name:?} sim_mesh"), &layer.sim_mesh)?;
        check_render_mesh(
            &format!("{what} layer {name:?} render_mesh"),
            layer.render_mesh.as_ref(),
        )?;
    }
    Ok(())
}
