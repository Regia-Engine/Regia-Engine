// SPDX-License-Identifier: MPL-2.0
//! Writes the generated coast and its stonework as ordinary project content (a 16-bit heightmap, a
//! terrain layer file, layer textures and binary glTF meshes), so the editor still opens the same
//! place the other stills show.

use std::path::Path;

use anyhow::{Context, Result, anyhow};
use regia_core::glam::{Quat, Vec3};
use regia_terrain::{Rgba8Image, TerrainMap};
use serde_json::{Value, json};

use crate::ground;
use crate::land::{self, HEIGHT_RANGE};
use crate::masonry;
use crate::rocks::{Dice, Mesh, Shape, boulder};
use crate::stone;

/// Samples per side of the exported heightmap, a size the editor's terrain import accepts.
const SAMPLES: u32 = 2049;
/// Sample spacing of the exported heightmap, metres.
const CELL_M: f32 = 0.5;

/// Binary buffer of a glTF file under construction with its views and accessors.
#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    views: Vec<Value>,
    accessors: Vec<Value>,
}

impl Buffer {
    /// Adds `data` as a buffer view and returns its index.
    fn view(&mut self, data: &[u8]) -> usize {
        while !self.bytes.len().is_multiple_of(4) {
            self.bytes.push(0);
        }
        self.views
            .push(json!({ "buffer": 0, "byteOffset": self.bytes.len(), "byteLength": data.len() }));
        self.bytes.extend_from_slice(data);
        self.views.len() - 1
    }

    /// Adds float vectors as an accessor and returns its index.
    fn floats<const N: usize>(&mut self, kind: &str, rows: impl Iterator<Item = [f32; N]>) -> usize {
        let (mut low, mut high) = ([f32::MAX; N], [f32::MIN; N]);
        let (mut data, mut count) = (Vec::new(), 0_usize);
        for row in rows {
            for (axis, value) in row.into_iter().enumerate() {
                low[axis] = low[axis].min(value);
                high[axis] = high[axis].max(value);
                data.extend_from_slice(&value.to_le_bytes());
            }
            count += 1;
        }
        let view = self.view(&data);
        self.accessors.push(json!({
            "bufferView": view, "componentType": 5126, "count": count, "type": kind,
            "min": low.to_vec(), "max": high.to_vec(),
        }));
        self.accessors.len() - 1
    }

    fn indices(&mut self, indices: &[u32]) -> usize {
        let data: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        let view = self.view(&data);
        self.accessors.push(json!({
            "bufferView": view, "componentType": 5125, "count": indices.len(), "type": "SCALAR",
        }));
        self.accessors.len() - 1
    }
}

/// The material of an exported mesh.
struct Surface<'a> {
    name: &'a str,
    /// Albedo, normal and occlusion/roughness/metal, or none for vertex color alone.
    maps: Option<&'a [Rgba8Image; 3]>,
    tint: [f32; 3],
    roughness: f32,
}

/// A binary glTF with one node per named mesh, all using `surface`.
fn glb(parts: &[(&str, &Mesh)], surface: &Surface) -> Result<Vec<u8>> {
    let mut buffer = Buffer::default();
    let mut images = Vec::new();
    for (kind, image) in ["albedo", "normal", "orm"]
        .iter()
        .zip(surface.maps.into_iter().flatten())
    {
        let view = buffer.view(&stone::png(image)?);
        let name = format!("{}_{kind}", surface.name);
        images.push(json!({ "bufferView": view, "mimeType": "image/png", "name": name }));
    }
    let (mut meshes, mut nodes) = (Vec::new(), Vec::new());
    for (name, mesh) in parts {
        let vertices = || mesh.vertices.iter();
        let attributes = json!({
            "POSITION": buffer.floats("VEC3", vertices().map(|v| v.position)),
            "NORMAL": buffer.floats("VEC3", vertices().map(|v| v.normal)),
            "TANGENT": buffer.floats("VEC4", vertices().map(|v| v.tangent)),
            "TEXCOORD_0": buffer.floats("VEC2", vertices().map(|v| v.uv)),
            "COLOR_0": buffer.floats("VEC4", vertices().map(|v| v.color)),
        });
        let indices = buffer.indices(&mesh.indices);
        meshes.push(json!({
            "name": name,
            "primitives": [{ "attributes": attributes, "indices": indices, "material": 0 }],
        }));
        nodes.push(json!({ "name": name, "mesh": meshes.len() - 1 }));
    }
    while !buffer.bytes.len().is_multiple_of(4) {
        buffer.bytes.push(0);
    }
    let images_empty = images.is_empty();
    let mut metal_rough = json!({
        "baseColorFactor": [surface.tint[0], surface.tint[1], surface.tint[2], 1.0],
        "metallicFactor": 0.0,
        "roughnessFactor": surface.roughness,
    });
    let mut material = json!({ "name": surface.name });
    if !images_empty {
        metal_rough["baseColorTexture"] = json!({ "index": 0 });
        metal_rough["metallicRoughnessTexture"] = json!({ "index": 2 });
        material["normalTexture"] = json!({ "index": 1 });
        material["occlusionTexture"] = json!({ "index": 2 });
    }
    material["pbrMetallicRoughness"] = metal_rough;
    let mut document = json!({
        "asset": { "version": "2.0", "generator": "regia site_scenes" },
        "scene": 0,
        "scenes": [{ "nodes": (0..nodes.len()).collect::<Vec<_>>() }],
        "nodes": nodes,
        "meshes": meshes,
        "materials": [material],
        "textures": (0..images.len()).map(|i| json!({ "source": i, "sampler": 0 })).collect::<Vec<_>>(),
        "samplers": [{ "magFilter": 9729, "minFilter": 9987, "wrapS": 10497, "wrapT": 10497 }],
        "images": images,
        "bufferViews": buffer.views,
        "accessors": buffer.accessors,
        "buffers": [{ "byteLength": buffer.bytes.len() }],
    });
    if images_empty {
        // glTF forbids empty arrays.
        for key in ["textures", "samplers", "images"] {
            document.as_object_mut().map(|fields| fields.remove(key));
        }
    }
    let mut text = serde_json::to_vec(&document)?;
    while !text.len().is_multiple_of(4) {
        text.push(b' ');
    }
    let total = 12 + 8 + text.len() + 8 + buffer.bytes.len();
    let mut out = Vec::with_capacity(total);
    let word = |value: usize| u32::try_from(value).map(u32::to_le_bytes);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2_u32.to_le_bytes());
    out.extend_from_slice(&word(total)?);
    out.extend_from_slice(&word(text.len())?);
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&text);
    out.extend_from_slice(&word(buffer.bytes.len())?);
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&buffer.bytes);
    Ok(out)
}

fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    }
    std::fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

fn heightmap(map: &TerrainMap, out: &Path) -> Result<()> {
    let half = (SAMPLES - 1) as f32 * CELL_M * 0.5;
    let span = HEIGHT_RANGE[1] - HEIGHT_RANGE[0];
    let samples: Vec<u16> = (0..SAMPLES * SAMPLES)
        .map(|i| {
            let (x, z) = (
                (i % SAMPLES) as f32 * CELL_M - half,
                (i / SAMPLES) as f32 * CELL_M - half,
            );
            let height = map.sample_bilinear(x, z) - ground::terrain_drop(x, z);
            let share = (height - HEIGHT_RANGE[0]) / span;
            (share.clamp(0.0, 1.0) * 65535.0).round() as u16
        })
        .collect();
    let image = image::ImageBuffer::<image::Luma<u16>, _>::from_raw(SAMPLES, SAMPLES, samples)
        .ok_or_else(|| anyhow!("heightmap size"))?;
    image
        .save(out)
        .with_context(|| format!("writing {}", out.display()))
}

/// Writes the project content into `out` and `scene.json`, which tells the capture script what to
/// place where.
///
/// # Errors
///
/// A missing starter-content texture or a file that cannot be written.
pub fn export(out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("creating {}", out.display()))?;
    let map = land::build_map()?;
    heightmap(&map, &out.join("coast_height.png"))?;
    let layers = land::layers();
    let mut flat = layers.clone();
    for (layer, color) in flat.layers.iter_mut().zip(ground::mean_colors(&layers)?) {
        layer.albedo = color;
    }
    let text = flat.to_ron().map_err(|e| anyhow!("terrain layers: {e}"))?;
    write(&out.join("terrain.layers.ron"), text.as_bytes())?;
    for (index, layer) in layers.layers.iter().enumerate() {
        let set = land::layer_set(index)?;
        let folder = out.join("layers").join(&layer.name);
        for (kind, image) in [
            ("albedo", &set.albedo),
            ("normal", &set.normal),
            ("orm", &set.orm),
            ("height", &set.height),
        ] {
            write(&folder.join(format!("{kind}.png")), &stone::png(image)?)?;
        }
    }

    let mut meshes = Vec::new();
    let mut add = |file: String, bytes: &[u8]| -> Result<()> {
        write(&out.join("meshes").join(&file), bytes)?;
        meshes.push(json!({ "mesh": file, "translation": [0.0, 0.0, 0.0] }));
        Ok(())
    };
    for (index, patch) in ground::PATCHES.into_iter().enumerate() {
        let maps = ground::patch_maps(&map, &layers, patch)?;
        let surface = Surface {
            name: patch.name,
            maps: Some(&maps.images),
            tint: [1.0; 3],
            roughness: 1.0,
        };
        let mesh = ground::patch_mesh(&map, index);
        add(
            format!("{}.glb", patch.name),
            &glb(&[(patch.name, &mesh)], &surface)?,
        )?;
    }
    let waves = ground::wave_maps();
    let water = Surface {
        name: "sea",
        maps: Some(&waves.images),
        tint: [1.0; 3],
        roughness: 1.0,
    };
    add(
        "sea.glb".into(),
        &glb(&[("Sea", &ground::sea_mesh(&map))], &water)?,
    )?;
    let blades = Surface {
        name: "grass",
        maps: None,
        tint: [1.0; 3],
        roughness: 0.85,
    };
    add(
        "grass.glb".into(),
        &glb(&[("Grass", &ground::grass_mesh(&map, &layers))], &blades)?,
    )?;

    let maps = stone::maps();
    let stone_images = [&maps.albedo, &maps.normal, &maps.orm].map(|data| stone::image(data));
    let rough_stone = |tint: [f32; 3]| Surface {
        name: "rough_stone",
        maps: Some(&stone_images),
        tint,
        roughness: 0.9,
    };

    // The wall at rest, moved to its own origin so its entity's transform means something.
    let at = Vec3::new(land::PAD[0], land::PAD_Y, land::PAD[1]);
    let mut wall = Mesh::default();
    wall.append(
        &masonry::simulate(0, 0.0).blocks,
        Quat::IDENTITY,
        Vec3::ONE,
        -at,
        [1.0; 3],
    );
    write(
        &out.join("meshes/stone_wall.glb"),
        &glb(&[("Stone wall", &wall)], &rough_stone([1.0, 0.97, 0.92]))?,
    )?;

    let mut dice = Dice::new(4242);
    let names = ["boulder_a", "boulder_b", "boulder_c", "boulder_d"];
    for (i, name) in names.iter().enumerate() {
        let shape = Shape {
            subdivisions: 5,
            cuts: 15,
            relief: 0.10,
            uv_scale: 0.8,
        };
        let mesh = boulder(600 + i as u32, shape);
        write(
            &out.join(format!("meshes/{name}.glb")),
            &glb(&[(name, &mesh)], &rough_stone([0.92, 0.91, 0.89]))?,
        )?;
    }
    let mut boulders = Vec::new();
    for (dx, dz, radius) in [
        (3.4, -2.6, 0.62),
        (4.6, -1.2, 0.34),
        (-5.4, 1.9, 0.48),
        (-6.6, -2.2, 0.85),
        (2.2, 3.4, 0.27),
        (7.8, 2.6, 0.55),
        (-3.0, 4.6, 0.22),
        (-9.4, 3.8, 0.70),
        (9.6, -4.4, 0.95),
        (-12.6, -5.0, 1.15),
    ] {
        let (x, z) = (at.x + dx, at.z + dz);
        let turn = Quat::from_rotation_y(dice.range(0.0, std::f32::consts::TAU))
            * Quat::from_rotation_x(dice.range(-0.3, 0.3));
        let height = map.sample_bilinear(x, z) + radius * 0.38;
        let pick = (dice.roll() * 3.99) as usize;
        boulders.push(json!({
            "mesh": format!("{}.glb", names[pick]),
            "translation": [x, height, z],
            "rotation": turn.to_array(),
            "scale": [radius, radius * 0.8, radius],
        }));
    }
    let scene = json!({
        "heightmap": { "file": "coast_height.png", "cell_size": CELL_M, "height_range": HEIGHT_RANGE },
        "layers": layers.layers.iter().map(|layer| layer.name.as_str()).collect::<Vec<_>>(),
        "wall": { "mesh": "stone_wall.glb", "translation": at.to_array() },
        "boulders": boulders,
        "surfaces": meshes,
    });
    write(&out.join("scene.json"), &serde_json::to_vec_pretty(&scene)?)?;
    println!("exported the coast to {}", out.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_glb_has_consistent_lengths_and_one_node_per_part() {
        let rock = boulder(
            1,
            Shape {
                subdivisions: 1,
                cuts: 4,
                relief: 0.05,
                uv_scale: 1.0,
            },
        );
        let plain = Surface {
            name: "plain",
            maps: None,
            tint: [1.0; 3],
            roughness: 1.0,
        };
        let bytes = glb(&[("a", &rock), ("b", &rock)], &plain).expect("a mesh without maps");
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        assert_eq!(&bytes[..4], b"glTF");
        assert_eq!(word(8) as usize, bytes.len());
        let json_len = word(12) as usize;
        let document: Value = serde_json::from_slice(&bytes[20..20 + json_len]).expect("json chunk");
        assert_eq!(document["nodes"].as_array().map(Vec::len), Some(2));
        assert!(document.get("images").is_none());
        assert_eq!(document["buffers"][0]["byteLength"], word(20 + json_len));
    }
}
