// SPDX-License-Identifier: MPL-2.0
//! Triangle primitives: reading them from the glTF binary and writing them as `Mesh` prims.

use gltf::mesh::Semantic;

use super::accessor;
use super::notes::{Notes, label};
use super::text::{
    IDENTITY, open_prim, push_f32, push_indent, push_int, push_line, push_list, push_matrix, write_ints,
    write_tokens, write_value, write_vectors,
};
use super::{Stage, UsdaError};

/// One `JOINTS_n` / `WEIGHTS_n` pair: four joints and their weights for each vertex.
type InfluenceSet = (Vec<[u32; 4]>, Vec<[f32; 4]>);

/// One triangle primitive.
pub(super) struct PrimData {
    pub(super) name_hint: String,
    pub(super) label: String,
    points: Vec<[f32; 3]>,
    counts: Vec<i32>,
    indices: Vec<i32>,
    normals: Option<Vec<[f32; 3]>>,
    /// Each UV set by its glTF number.
    uvs: Vec<(u32, Vec<[f32; 2]>)>,
    /// The glTF joint number and weight of every influence, `influences` of them per point.
    pub(super) joints: Vec<u32>,
    pub(super) weights: Vec<f32>,
    pub(super) influences: usize,
    pub(super) morphs: Vec<Morph>,
    pub(super) material: Option<usize>,
    double_sided: bool,
}

/// One morph target: how far it moves each point and normal.
pub(super) struct Morph {
    offsets: Vec<[f32; 3]>,
    normals: Option<Vec<[f32; 3]>>,
}

/// How a mesh is tied to a skeleton and its blend shapes.
pub(super) struct SkelLink<'a> {
    pub(super) skeleton: &'a str,
    /// Joint numbers in the skeleton's own order. Absent when only blend shapes deform the mesh.
    pub(super) joints: Option<Vec<i32>>,
    /// One name per morph target.
    pub(super) shapes: &'a [String],
}

/// The primvar that holds UV set `set`.
pub(super) fn uv_primvar(set: u32) -> String {
    if set == 0 {
        "st".to_string()
    } else {
        format!("st{set}")
    }
}

/// The triangle primitives of a node's mesh. Every primitive it leaves out is named in the notes.
pub(super) fn read_prims(
    stage: &mut Stage<'_>,
    mesh: &gltf::Mesh<'_>,
    skinned: bool,
) -> Result<Vec<PrimData>, UsdaError> {
    let subject = label("mesh", mesh.name(), mesh.index());
    let count = mesh.primitives().len();
    let mut out = Vec::new();
    for primitive in mesh.primitives() {
        let index = primitive.index();
        let subject = format!("{subject} primitive {index}");
        let name_hint = match mesh.name() {
            Some(name) if count == 1 => name.to_string(),
            Some(name) => format!("{name}_{index}"),
            None => format!("Mesh{index}"),
        };
        if let Some(prim) = read_prim(
            &primitive,
            stage.buffers,
            name_hint,
            subject,
            skinned,
            &mut stage.notes,
        )? {
            out.push(prim);
        }
    }
    Ok(out)
}

fn read_prim(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    name_hint: String,
    subject: String,
    skinned: bool,
    notes: &mut Notes,
) -> Result<Option<PrimData>, UsdaError> {
    let mode = primitive.mode();
    if mode != gltf::mesh::Mode::Triangles {
        notes.add(
            &subject,
            &format!("not written: drawing mode {mode:?} is not a triangle list"),
        );
        return Ok(None);
    }
    let points: Vec<[f32; 3]> = match primitive.get(&Semantic::Positions) {
        Some(positions) => accessor::floats(&positions, buffers, "a position")?,
        None => Vec::new(),
    };
    let indices = read_indices(primitive, buffers, points.len())?;
    if points.is_empty() || indices.is_empty() {
        notes.add(&subject, "not written: it has no triangles");
        return Ok(None);
    }
    if !indices.len().is_multiple_of(3) {
        return Err(UsdaError::new(
            "usda_glb_invalid",
            "a triangle primitive's index count is not a multiple of 3",
        ));
    }
    let mut prim = PrimData {
        name_hint,
        label: subject,
        counts: vec![3; indices.len() / 3],
        indices,
        normals: None,
        uvs: Vec::new(),
        joints: Vec::new(),
        weights: Vec::new(),
        influences: 0,
        morphs: Vec::new(),
        material: primitive.material().index(),
        double_sided: primitive.material().double_sided(),
        points,
    };
    read_attributes(primitive, buffers, skinned, &mut prim, notes)?;
    read_morphs(primitive, buffers, &mut prim, notes)?;
    Ok(Some(prim))
}

fn read_indices(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    point_count: usize,
) -> Result<Vec<i32>, UsdaError> {
    let too_large = || UsdaError::new("usda_glb_invalid", "a vertex index does not fit in a USDA int");
    let Some(accessor) = primitive.indices() else {
        let count = i32::try_from(point_count).map_err(|_| too_large())?;
        return Ok((0..count).collect());
    };
    accessor::ints::<1>(&accessor, buffers, "a vertex index")?
        .into_iter()
        .map(|[index]| {
            if usize::try_from(index).is_ok_and(|index| index < point_count) {
                i32::try_from(index).map_err(|_| too_large())
            } else {
                Err(UsdaError::new(
                    "usda_glb_invalid",
                    "a vertex index is outside the primitive's points",
                ))
            }
        })
        .collect()
}

/// Reads normals, UVs and joint influences, and names the attributes the stage does not hold.
fn read_attributes(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    skinned: bool,
    prim: &mut PrimData,
    notes: &mut Notes,
) -> Result<(), UsdaError> {
    let count = prim.points.len();
    let mut influences: Vec<InfluenceSet> = Vec::new();
    for (semantic, accessor) in primitive.attributes() {
        let name = semantic.to_string();
        if semantic != Semantic::Positions && accessor.count() != count {
            notes.add(
                &prim.label,
                &format!("attribute {name} is not written: it does not have one value per point"),
            );
            continue;
        }
        match semantic {
            Semantic::Positions => {}
            Semantic::Normals => prim.normals = Some(accessor::floats(&accessor, buffers, "a normal")?),
            Semantic::TexCoords(set) => {
                let mut uvs: Vec<[f32; 2]> = accessor::floats(&accessor, buffers, "a UV")?;
                // glTF counts v down from the image's top edge, USD counts t up from its bottom edge.
                for uv in &mut uvs {
                    uv[1] = 1.0 - uv[1];
                }
                prim.uvs.push((set, uvs));
            }
            Semantic::Joints(set) if skinned => {
                match primitive
                    .get(&Semantic::Weights(set))
                    .filter(|weights| weights.count() == count)
                {
                    Some(weights) => influences.push((
                        accessor::ints(&accessor, buffers, "a joint number")?,
                        accessor::floats(&weights, buffers, "a joint weight")?,
                    )),
                    None => notes.add(
                        &prim.label,
                        &format!("attribute {name} is not written: it has no weights"),
                    ),
                }
            }
            Semantic::Weights(set) if skinned && primitive.get(&Semantic::Joints(set)).is_some() => {}
            Semantic::Tangents => notes.add(
                &prim.label,
                "attribute TANGENT is not written: a reader derives tangents from the normals and UVs",
            ),
            _ => notes.add(&prim.label, &format!("attribute {name} is not written")),
        }
    }
    prim.influences = influences.len() * 4;
    for point in 0..count {
        for (joints, weights) in &influences {
            prim.joints.extend(joints[point]);
            prim.weights.extend(weights[point]);
        }
    }
    Ok(())
}

fn read_morphs(
    primitive: &gltf::Primitive<'_>,
    buffers: &[gltf::buffer::Data],
    prim: &mut PrimData,
    notes: &mut Notes,
) -> Result<(), UsdaError> {
    let count = prim.points.len();
    for target in primitive.morph_targets() {
        let read = |accessor: Option<gltf::Accessor<'_>>| -> Result<Option<Vec<[f32; 3]>>, UsdaError> {
            let Some(accessor) = accessor else {
                return Ok(None);
            };
            if accessor.count() != count {
                return Err(UsdaError::new(
                    "usda_glb_invalid",
                    "a morph target does not have one value per point",
                ));
            }
            accessor::floats(&accessor, buffers, "a morph target").map(Some)
        };
        if target.tangents().is_some() {
            notes.add(&prim.label, "the tangents of its morph targets are not written");
        }
        prim.morphs.push(Morph {
            offsets: read(target.positions())?.unwrap_or_else(|| vec![[0.0; 3]; count]),
            normals: read(target.normals())?,
        });
    }
    Ok(())
}

/// Writes one `Mesh` prim. `path` is the prim's own path, which its blend shapes sit under.
pub(super) fn write_mesh(
    out: &mut String,
    indent: usize,
    path: &str,
    prim: &PrimData,
    material: Option<&str>,
    skel: Option<&SkelLink<'_>>,
) {
    let mut schemas = Vec::new();
    if material.is_some() {
        schemas.push("MaterialBindingAPI");
    }
    if skel.is_some() {
        schemas.push("SkelBindingAPI");
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    open_prim(out, indent, "Mesh", name, &schemas);
    let inner = indent + 1;
    write_vectors(out, inner, "point3f[] points", &prim.points, None);
    write_ints(out, inner, "int[] faceVertexCounts", &prim.counts);
    write_ints(out, inner, "int[] faceVertexIndices", &prim.indices);
    if let Some(normals) = &prim.normals {
        write_vectors(out, inner, "normal3f[] normals", normals, Some("vertex"));
    }
    for (set, uvs) in &prim.uvs {
        let decl = format!("texCoord2f[] primvars:{}", uv_primvar(*set));
        write_vectors(out, inner, &decl, uvs, Some("vertex"));
    }
    push_line(out, inner, "uniform token subdivisionScheme = \"none\"");
    push_line(out, inner, "uniform token orientation = \"rightHanded\"");
    if prim.double_sided {
        push_line(out, inner, "uniform bool doubleSided = 1");
    }
    let (min, max) = extent(&prim.points);
    write_vectors(out, inner, "float3[] extent", &[min, max], None);
    if let Some(material) = material {
        push_line(out, inner, &format!("rel material:binding = <{material}>"));
    }
    if let Some(skel) = skel {
        write_skel_link(out, inner, path, prim, skel);
    }
    push_line(out, indent, "}");
}

fn write_skel_link(out: &mut String, indent: usize, path: &str, prim: &PrimData, skel: &SkelLink<'_>) {
    push_line(out, indent, &format!("rel skel:skeleton = <{}>", skel.skeleton));
    if let Some(joints) = &skel.joints {
        // glTF's inverse bind matrices start from the mesh's own space, so the mesh needs no
        // transform of its own at bind time.
        write_value(out, indent, "matrix4d primvars:skel:geomBindTransform", |out| {
            push_matrix(out, &IDENTITY)
        });
        let decl = "int[] primvars:skel:jointIndices";
        write_influences(out, indent, decl, prim.influences, joints, push_int);
        let decl = "float[] primvars:skel:jointWeights";
        write_influences(out, indent, decl, prim.influences, &prim.weights, |out, value| {
            push_f32(out, *value);
        });
    }
    let shapes: Vec<_> = prim.morphs.iter().zip(skel.shapes).collect();
    if shapes.is_empty() {
        return;
    }
    let names: Vec<_> = shapes.iter().map(|(_, name)| name).collect();
    write_tokens(out, indent, "uniform token[] skel:blendShapes", &names);
    write_value(out, indent, "rel skel:blendShapeTargets", |out| {
        push_list(out, &names, |out, name| {
            out.push_str(&format!("<{path}/{name}>"));
        });
    });
    for (morph, name) in shapes {
        open_prim(out, indent, "BlendShape", name, &[]);
        let decl = "uniform vector3f[] offsets";
        write_vectors(out, indent + 1, decl, &morph.offsets, None);
        if let Some(normals) = &morph.normals {
            let decl = "uniform vector3f[] normalOffsets";
            write_vectors(out, indent + 1, decl, normals, None);
        }
        push_line(out, indent, "}");
    }
}

fn write_influences<T>(
    out: &mut String,
    indent: usize,
    decl: &str,
    influences: usize,
    values: &[T],
    push: impl FnMut(&mut String, &T),
) {
    write_value(out, indent, decl, |out| {
        push_list(out, values, push);
        out.push_str(" (\n");
        push_line(out, indent + 1, &format!("elementSize = {influences}"));
        push_line(out, indent + 1, "interpolation = \"vertex\"");
        push_indent(out, indent);
        out.push(')');
    });
}

/// The least and greatest corner. `points` is not empty.
pub(super) fn extent(points: &[[f32; 3]]) -> ([f32; 3], [f32; 3]) {
    let pick = |pick: fn(f32, f32) -> f32| {
        points
            .iter()
            .copied()
            .reduce(|a, b| std::array::from_fn(|axis| pick(a[axis], b[axis])))
            .unwrap_or_default()
    };
    (pick(f32::min), pick(f32::max))
}
