// SPDX-License-Identifier: MPL-2.0
//! glTF metallic-roughness materials as UsdPreviewSurface networks, and their texture files.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use gltf::image::Source;
use gltf::material::AlphaMode;
use gltf::texture::{MagFilter, MinFilter, WrappingMode};

use super::files::OutFile;
use super::geometry::uv_primvar;
use super::notes::label;
use super::text::{open_prim, push_line, write_f32, write_tuple};
use super::{Stage, UsdaError};

/// The longest part of a texture file's name that comes from the glTF image's name.
const MAX_IMAGE_NAME: usize = 64;

/// The texture files the stage refers to.
pub(super) struct Textures {
    /// The stage's own name, which starts every texture's name.
    stem: String,
    /// File names in use, in lower case: some file systems do not tell `A.png` from `a.png`.
    names: HashSet<String>,
    /// The file each image became, or `None` for an image that cannot be written.
    pub(super) by_image: BTreeMap<usize, Option<String>>,
    pub(super) files: Vec<OutFile>,
    folder: PathBuf,
}

impl Textures {
    pub(super) fn beside(stage: &Path) -> Self {
        let raw = stage.file_stem().unwrap_or_default().to_string_lossy();
        let mut stem = clean(&raw);
        if stem != raw {
            // Two stages whose names differ only in replaced characters keep apart.
            let hash = blake3::hash(raw.as_bytes()).to_hex();
            stem = format!("{stem}_{}", &hash.as_str()[..8]);
        }
        Self {
            stem,
            names: HashSet::new(),
            by_image: BTreeMap::new(),
            files: Vec::new(),
            folder: stage.parent().unwrap_or(Path::new("")).to_path_buf(),
        }
    }

    /// Takes one image's bytes and returns the name of its file.
    fn add(&mut self, image: &gltf::Image<'_>, bytes: Vec<u8>, extension: &str) -> String {
        let mut name = clean(image.name().unwrap_or(""));
        name.truncate(MAX_IMAGE_NAME);
        if name.is_empty() {
            name = format!("image{}", image.index());
        }
        let mut file = format!("{}.{name}.{extension}", self.stem);
        let mut suffix = 2_u64;
        while !self.names.insert(file.to_ascii_lowercase()) {
            file = format!("{}.{name}_{suffix}.{extension}", self.stem);
            suffix += 1;
        }
        self.files.push(OutFile {
            path: self.folder.join(&file),
            bytes,
        });
        file
    }
}

/// A name that needs no quoting in a path or an asset reference on any system.
fn clean(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            ch if ch.is_ascii_alphanumeric() || ch == '-' => ch,
            _ => '_',
        })
        .collect()
}

/// One `UsdUVTexture`: `scale` and `bias` turn the image's value into the input's.
struct TextureInput {
    shader: &'static str,
    file: String,
    uv_set: u32,
    /// The image holds colors, not data.
    color: bool,
    wrap: [WrappingMode; 2],
    scale: [f32; 4],
    bias: [f32; 4],
    outputs: &'static [&'static str],
}

const NO_BIAS: [f32; 4] = [0.0; 4];

/// Writes the `Materials` scope: every material a written mesh binds, in glTF order.
pub(super) fn write_materials(stage: &mut Stage<'_>) -> Result<(), UsdaError> {
    if stage.used_materials.is_empty() {
        return Ok(());
    }
    let scope = stage.materials_path.clone();
    let name = scope.rsplit('/').next().unwrap_or(&scope);
    open_prim(&mut stage.out, 1, "Scope", name, &[]);
    for material in stage.document.materials() {
        if let Some(index) = material.index()
            && stage.used_materials.contains(&index)
        {
            write_material(stage, &material, index)?;
        }
    }
    push_line(&mut stage.out, 1, "}");
    Ok(())
}

/// The alpha threshold when the material is not opaque. A threshold of 0 blends.
fn alpha_threshold(material: &gltf::Material<'_>) -> Option<f32> {
    match material.alpha_mode() {
        AlphaMode::Opaque => None,
        AlphaMode::Blend => Some(0.0),
        // Nothing is below a cutoff of 0, so such a mask is opaque.
        AlphaMode::Mask => Some(material.alpha_cutoff().unwrap_or(0.5)).filter(|cutoff| *cutoff > 0.0),
    }
}

fn emission(material: &gltf::Material<'_>) -> [f32; 3] {
    let strength = material.emissive_strength().unwrap_or(1.0);
    material.emissive_factor().map(|value| value * strength)
}

fn read_textures(
    stage: &mut Stage<'_>,
    material: &gltf::Material<'_>,
) -> Result<Vec<TextureInput>, UsdaError> {
    let pbr = material.pbr_metallic_roughness();
    let mut out = Vec::new();
    let mut add = |texture: gltf::Texture<'_>, input: TextureInput| -> Result<(), UsdaError> {
        if let Some(file) = image_file(stage, &texture.source())? {
            let sampler = texture.sampler();
            let nearest = matches!(sampler.mag_filter(), Some(MagFilter::Nearest))
                || matches!(
                    sampler.min_filter(),
                    Some(
                        MinFilter::Nearest | MinFilter::NearestMipmapNearest | MinFilter::NearestMipmapLinear
                    )
                );
            if let Some(index) = sampler.index().filter(|_| nearest) {
                let subject = label("sampler", sampler.name(), index);
                stage.notes.add(&subject, "nearest filtering is not written");
            }
            out.push(TextureInput {
                file,
                wrap: [sampler.wrap_s(), sampler.wrap_t()],
                ..input
            });
        }
        Ok(())
    };
    let input = |shader, uv_set, color, scale, bias, outputs| TextureInput {
        shader,
        file: String::new(),
        uv_set,
        color,
        wrap: [WrappingMode::Repeat; 2],
        scale,
        bias,
        outputs,
    };
    if let Some(info) = pbr.base_color_texture() {
        let outputs: &[&str] = match alpha_threshold(material) {
            Some(_) => &["float3 outputs:rgb", "float outputs:a"],
            None => &["float3 outputs:rgb"],
        };
        let factor = pbr.base_color_factor();
        let input = input("BaseColor", info.tex_coord(), true, factor, NO_BIAS, outputs);
        add(info.texture(), input)?;
    }
    if let Some(info) = pbr.metallic_roughness_texture() {
        let scale = [1.0, pbr.roughness_factor(), pbr.metallic_factor(), 1.0];
        let outputs = &["float outputs:g", "float outputs:b"];
        let input = input(
            "MetallicRoughness",
            info.tex_coord(),
            false,
            scale,
            NO_BIAS,
            outputs,
        );
        add(info.texture(), input)?;
    }
    if let Some(info) = material.normal_texture() {
        // The image holds 0 to 1 for a normal of -1 to 1. glTF's scale applies to x and y only.
        let s = info.scale();
        let (scale, bias) = ([2.0 * s, 2.0 * s, 2.0, 1.0], [-s, -s, -1.0, 0.0]);
        let outputs = &["float3 outputs:rgb"];
        let input = input("Normal", info.tex_coord(), false, scale, bias, outputs);
        add(info.texture(), input)?;
    }
    if let Some(info) = material.occlusion_texture() {
        // glTF's strength s gives 1 + s * (occlusion - 1).
        let s = info.strength();
        let (scale, bias) = ([s, s, s, 1.0], [1.0 - s, 1.0 - s, 1.0 - s, 0.0]);
        let outputs = &["float outputs:r"];
        let input = input("Occlusion", info.tex_coord(), false, scale, bias, outputs);
        add(info.texture(), input)?;
    }
    let [r, g, b] = emission(material);
    if let Some(info) = material.emissive_texture().filter(|_| [r, g, b] != [0.0; 3]) {
        let outputs = &["float3 outputs:rgb"];
        let scale = [r, g, b, 1.0];
        let input = input("Emissive", info.tex_coord(), true, scale, NO_BIAS, outputs);
        add(info.texture(), input)?;
    }
    Ok(out)
}

fn write_material(
    stage: &mut Stage<'_>,
    material: &gltf::Material<'_>,
    index: usize,
) -> Result<(), UsdaError> {
    let textures = read_textures(stage, material)?;
    let pbr = material.pbr_metallic_roughness();
    let base = pbr.base_color_factor();
    let emissive = emission(material);
    let name = &stage.material_names[index];
    let path = format!("{}/{name}", stage.materials_path);

    let out = &mut stage.out;
    open_prim(out, 2, "Material", name, &[]);
    let line = format!("token outputs:surface.connect = <{path}/Surface.outputs:surface>");
    push_line(out, 3, &line);
    open_prim(out, 3, "Shader", "Surface", &[]);
    push_line(out, 4, "uniform token info:id = \"UsdPreviewSurface\"");
    push_line(out, 4, "int inputs:useSpecularWorkflow = 0");
    // An input reads its texture when there is one, else it holds the constant.
    let mut input = |decl: &str, shader: &str, output: &str, constant: &[f32]| {
        if textures.iter().any(|texture| texture.shader == shader) {
            let line = format!("{decl}.connect = <{path}/{shader}.outputs:{output}>");
            push_line(out, 4, &line);
        } else if let [value] = constant {
            write_f32(out, 4, decl, *value);
        } else if !constant.is_empty() {
            write_tuple(out, 4, decl, constant);
        }
    };
    input("color3f inputs:diffuseColor", "BaseColor", "rgb", &base[..3]);
    if emissive != [0.0; 3] {
        input("color3f inputs:emissiveColor", "Emissive", "rgb", &emissive);
    }
    let decl = "float inputs:metallic";
    input(decl, "MetallicRoughness", "b", &[pbr.metallic_factor()]);
    let decl = "float inputs:roughness";
    input(decl, "MetallicRoughness", "g", &[pbr.roughness_factor()]);
    if let Some(ior) = material.ior() {
        input("float inputs:ior", "", "", &[ior]);
    }
    if let Some(threshold) = alpha_threshold(material) {
        input("float inputs:opacity", "BaseColor", "a", &[base[3]]);
        if threshold > 0.0 {
            input("float inputs:opacityThreshold", "", "", &[threshold]);
        }
    }
    input("normal3f inputs:normal", "Normal", "rgb", &[]);
    input("float inputs:occlusion", "Occlusion", "r", &[]);
    push_line(out, 4, "token outputs:surface");
    push_line(out, 3, "}");

    let sets: BTreeSet<u32> = textures.iter().map(|texture| texture.uv_set).collect();
    for set in sets {
        let primvar = uv_primvar(set);
        open_prim(out, 3, "Shader", &primvar, &[]);
        push_line(out, 4, "uniform token info:id = \"UsdPrimvarReader_float2\"");
        push_line(out, 4, &format!("string inputs:varname = \"{primvar}\""));
        push_line(out, 4, "float2 outputs:result");
        push_line(out, 3, "}");
    }
    for texture in &textures {
        write_texture(out, &path, texture);
    }
    push_line(out, 2, "}");
    Ok(())
}

fn write_texture(out: &mut String, material: &str, texture: &TextureInput) {
    open_prim(out, 3, "Shader", texture.shader, &[]);
    push_line(out, 4, "uniform token info:id = \"UsdUVTexture\"");
    push_line(out, 4, &format!("asset inputs:file = @./{}@", texture.file));
    let primvar = uv_primvar(texture.uv_set);
    let line = format!("float2 inputs:st.connect = <{material}/{primvar}.outputs:result>");
    push_line(out, 4, &line);
    let space = if texture.color { "sRGB" } else { "raw" };
    push_line(out, 4, &format!("token inputs:sourceColorSpace = \"{space}\""));
    for (input, mode) in ["wrapS", "wrapT"].into_iter().zip(texture.wrap) {
        let mode = match mode {
            WrappingMode::ClampToEdge => "clamp",
            WrappingMode::MirroredRepeat => "mirror",
            WrappingMode::Repeat => "repeat",
        };
        push_line(out, 4, &format!("token inputs:{input} = \"{mode}\""));
    }
    if texture.scale != [1.0; 4] {
        write_tuple(out, 4, "float4 inputs:scale", &texture.scale);
    }
    if texture.bias != NO_BIAS {
        write_tuple(out, 4, "float4 inputs:bias", &texture.bias);
    }
    for output in texture.outputs {
        push_line(out, 4, output);
    }
    push_line(out, 3, "}");
}

/// The name of the file an image becomes. An image that cannot be written is named in the notes, and
/// the materials that use it keep their constant values.
fn image_file(stage: &mut Stage<'_>, image: &gltf::Image<'_>) -> Result<Option<String>, UsdaError> {
    if let Some(known) = stage.textures.by_image.get(&image.index()) {
        return Ok(known.clone());
    }
    let subject = label("image", image.name(), image.index());
    let file = match image_bytes(stage, image)? {
        None => Err("it is not in the glTF binary"),
        Some(bytes) if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Ok((bytes, "png")),
        Some(bytes) if bytes.starts_with(b"\xff\xd8\xff") => Ok((bytes, "jpg")),
        Some(_) => Err("it is not a PNG or JPEG image"),
    };
    let name = match file {
        Ok((bytes, extension)) => Some(stage.textures.add(image, bytes, extension)),
        Err(reason) => {
            let reason = format!("not written: {reason}, so its materials keep their constant values");
            stage.notes.add(&subject, &reason);
            None
        }
    };
    stage.textures.by_image.insert(image.index(), name.clone());
    Ok(name)
}

/// The image's own bytes, or `None` when they are in another file.
fn image_bytes(stage: &Stage<'_>, image: &gltf::Image<'_>) -> Result<Option<Vec<u8>>, UsdaError> {
    let invalid = |detail: &str| UsdaError::new("usda_glb_invalid", detail);
    match image.source() {
        Source::View { view, .. } => {
            let start = view.offset();
            let bytes = stage.buffers.get(view.buffer().index()).and_then(|buffer| {
                let end = start.checked_add(view.length())?;
                buffer.0.get(start..end)
            });
            match bytes {
                Some(bytes) => Ok(Some(bytes.to_vec())),
                None => Err(invalid("an image reaches outside the file's data")),
            }
        }
        Source::Uri { uri, .. } if uri.starts_with("data:") => {
            let source = gltf::buffer::Source::Uri(uri);
            let mut bytes = gltf::buffer::Data::from_source(source, None)
                .map_err(|err| invalid(&format!("an image could not be decoded: {err}")))?
                .0;
            // The decoder pads its result to a multiple of 4; the file is the exact bytes.
            let text = uri.rsplit(',').next().unwrap_or("").trim_end_matches('=');
            bytes.truncate(text.len() / 4 * 3 + text.len() % 4 * 3 / 4);
            Ok(Some(bytes))
        }
        Source::Uri { .. } => Ok(None),
    }
}
