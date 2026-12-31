// SPDX-License-Identifier: MPL-2.0
//! Mesh paint from the stroke to its consumers: the saved level, the cooked model a game draws,
//! the source glTF/GLB and its base color texture.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_render::mesh_paint::unpack_rgba8;
use regia_render::{CpuMesh, LabVertex, MeshPaint, MeshRenderer, MeshSource};
use regia_scene::prelude::{EntityGuid, Transform};
use serde_json::{Value, json};

use crate::mesh_source::{ResolvedMesh, resolve_mesh_sources};

/// Vertices per side of the panel fixture.
const SIDE: usize = 5;
/// Texels per side of the panel texture.
const TEXELS: u32 = 32;
/// The panel texture's flat color.
const TEXEL: [u8; 4] = [40, 90, 200, 255];

/// How [`write_panel`] writes the fixture.
#[derive(Clone, Copy)]
struct Panel {
    /// One binary file instead of a `.gltf` with a `.bin` and a `.png`.
    glb: bool,
    /// A material with a base color texture.
    texture: bool,
    /// Grid index of each written vertex slot.
    order: fn(usize) -> usize,
    /// Nodes drawing the one mesh, 2 m apart along X.
    nodes: usize,
}

impl Panel {
    const GLTF: Self = Self {
        glb: false,
        texture: false,
        order: |slot| slot,
        nodes: 1,
    };
}

fn pad4(bytes: &mut Vec<u8>, with: u8) {
    while !bytes.len().is_multiple_of(4) {
        bytes.push(with);
    }
}

fn panel_png() -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(TEXELS, TEXELS, image::Rgba(TEXEL));
    let mut out = std::io::Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png).expect("png");
    out.into_inner()
}

/// Writes a 1 m panel in the XY plane facing +Z (5x5 vertices, UV = position) and answers its
/// project-relative path.
fn write_panel(root: &Path, panel: Panel) -> String {
    let dir = root.join("assets/models");
    std::fs::create_dir_all(&dir).expect("dir");
    let slots: Vec<usize> = (0..SIDE * SIDE).map(panel.order).collect();
    let at = |index: usize| {
        [
            (index % SIDE) as f32 / (SIDE - 1) as f32,
            (index / SIDE) as f32 / (SIDE - 1) as f32,
        ]
    };
    let slot_of = |index: usize| slots.iter().position(|&s| s == index).expect("a permutation") as u16;
    let mut bin: Vec<u8> = Vec::new();
    for &slot in &slots {
        let [x, y] = at(slot);
        bin.extend([x, y, 0.0].iter().flat_map(|v: &f32| v.to_le_bytes()));
    }
    for _ in &slots {
        bin.extend([0.0f32, 0.0, 1.0].iter().flat_map(|v| v.to_le_bytes()));
    }
    for &slot in &slots {
        bin.extend(at(slot).iter().flat_map(|v| v.to_le_bytes()));
    }
    let count = slots.len();
    let index_start = bin.len();
    let mut index_count = 0usize;
    for y in 0..SIDE - 1 {
        for x in 0..SIDE - 1 {
            let a = y * SIDE + x;
            for index in [a, a + 1, a + SIDE + 1, a, a + SIDE + 1, a + SIDE] {
                bin.extend(slot_of(index).to_le_bytes());
                index_count += 1;
            }
        }
    }
    let index_len = bin.len() - index_start;
    pad4(&mut bin, 0);
    let mut views = vec![
        json!({"buffer": 0, "byteOffset": 0, "byteLength": count * 12, "target": 34962}),
        json!({"buffer": 0, "byteOffset": count * 12, "byteLength": count * 12, "target": 34962}),
        json!({"buffer": 0, "byteOffset": count * 24, "byteLength": count * 8, "target": 34962}),
        json!({"buffer": 0, "byteOffset": index_start, "byteLength": index_len, "target": 34963}),
    ];
    let mut primitive = json!({"attributes": {"POSITION": 0, "NORMAL": 1, "TEXCOORD_0": 2}, "indices": 3});
    let nodes: Vec<Value> = (0..panel.nodes)
        .map(|n| json!({"mesh": 0, "translation": [2.0 * n as f32, 0.0, 0.0]}))
        .collect();
    let mut doc = json!({
        "asset": {"version": "2.0", "generator": "panel fixture"},
        "scene": 0,
        "scenes": [{"nodes": (0..panel.nodes).collect::<Vec<_>>()}],
        "nodes": nodes,
        "accessors": [
            {"bufferView": 0, "componentType": 5126, "count": count, "type": "VEC3", "min": [0.0, 0.0, 0.0], "max": [1.0, 1.0, 0.0]},
            {"bufferView": 1, "componentType": 5126, "count": count, "type": "VEC3"},
            {"bufferView": 2, "componentType": 5126, "count": count, "type": "VEC2"},
            {"bufferView": 3, "componentType": 5123, "count": index_count, "type": "SCALAR"},
        ],
        "extras": {"kept": "yes"},
    });
    if panel.texture {
        primitive["material"] = json!(0);
        doc["materials"] =
            json!([{"name": "Panel", "pbrMetallicRoughness": {"baseColorTexture": {"index": 0}}}]);
        doc["textures"] = json!([{"source": 0}]);
        let png = panel_png();
        if panel.glb {
            views.push(json!({"buffer": 0, "byteOffset": bin.len(), "byteLength": png.len()}));
            doc["images"] = json!([{"bufferView": 4, "mimeType": "image/png"}]);
            bin.extend(&png);
            pad4(&mut bin, 0);
        } else {
            std::fs::write(dir.join("panel.png"), &png).expect("png");
            doc["images"] = json!([{"uri": "panel.png"}]);
        }
    }
    doc["meshes"] = json!([{"primitives": [primitive]}]);
    doc["bufferViews"] = json!(views);
    doc["buffers"] = json!([{"byteLength": bin.len()}]);
    if panel.glb {
        let mut text = serde_json::to_vec(&doc).expect("json");
        pad4(&mut text, b' ');
        let mut out = Vec::new();
        out.extend(b"glTF");
        out.extend(2u32.to_le_bytes());
        out.extend(((12 + 8 + text.len() + 8 + bin.len()) as u32).to_le_bytes());
        out.extend((text.len() as u32).to_le_bytes());
        out.extend(b"JSON");
        out.extend(&text);
        out.extend((bin.len() as u32).to_le_bytes());
        out.extend(b"BIN\0");
        out.extend(&bin);
        std::fs::write(dir.join("panel.glb"), out).expect("glb");
        "assets/models/panel.glb".to_string()
    } else {
        doc["buffers"][0]["uri"] = json!("panel.bin");
        std::fs::write(dir.join("panel.bin"), &bin).expect("bin");
        std::fs::write(
            dir.join("panel.gltf"),
            serde_json::to_vec_pretty(&doc).expect("json"),
        )
        .expect("gltf");
        "assets/models/panel.gltf".to_string()
    }
}

/// A project directory removed when the test ends.
struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn editor_world(label: &str) -> (World, Project) {
    let root = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(&root).expect("root");
    let mut world = World::new();
    world.init_resource::<regia_app::Time>();
    crate::agent_ext::install(&mut world);
    crate::mesh_source::register_level_types(&mut world);
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.clone()),
    });
    (world, Project(root))
}

fn place(world: &mut World, mesh: &str) -> Entity {
    let entity = world
        .spawn((
            Transform::IDENTITY,
            EntityGuid(Guid::new_random()),
            MeshSource::new(mesh, ""),
        ))
        .id();
    resolve_mesh_sources(world);
    let resolved = world.get::<ResolvedMesh>(entity).expect("resolved");
    assert_eq!(resolved.error, None, "the fixture loads");
    entity
}

fn request(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let regia_agent::LocalReply::Done(result) = regia_agent::call_local(world, method, params, None) else {
        panic!("{method} must reply in the request")
    };
    result
}

fn call(world: &mut World, method: &str, params: Value) -> Value {
    request(world, method, params).unwrap_or_else(|error| panic!("{method} failed: {error:?}"))
}

fn refusal(world: &mut World, method: &str, params: Value) -> String {
    let error = request(world, method, params).expect_err("the call is refused");
    error
        .data
        .as_ref()
        .and_then(|data| data["code"].as_str().map(str::to_string))
        .unwrap_or_else(|| panic!("a refusal carries a code: {error:?}"))
}

/// Paints the panel's lower left corner red.
fn paint_corner(world: &mut World, entity: Entity) {
    let result = call(
        world,
        "editor.mesh_paint_stroke",
        json!({
            "entity": entity.to_bits(), "points": [[0.0, 0.0, 0.0]], "direction": [0.0, 0.0, -1.0],
            "color": [1.0, 0.0, 0.0, 1.0], "radius": 0.4, "falloff": "hard",
        }),
    );
    assert_eq!(result["changed"], true, "{result}");
}

/// What [`paint_corner`] leaves at a panel position.
fn corner_color(position: [f32; 3]) -> [f32; 4] {
    if position[0].hypot(position[1]) < 0.4 {
        [1.0, 0.0, 0.0, 1.0]
    } else {
        [1.0; 4]
    }
}

/// The mesh of the entity's first part.
fn drawn(world: &World, entity: Entity) -> Arc<CpuMesh> {
    let part = crate::mesh_paint::paint_parts(world, entity)[0];
    Arc::clone(&world.get::<MeshRenderer>(part).expect("renderer").mesh)
}

fn assert_corner_painted(vertices: &[LabVertex], what: &str) {
    assert!(
        vertices.len() >= SIDE * SIDE,
        "{what}: {} vertices",
        vertices.len()
    );
    let mut painted = 0;
    for vertex in vertices {
        // Panels of further nodes stand beside the first one.
        let position = [
            vertex.position[0].rem_euclid(2.0),
            vertex.position[1],
            vertex.position[2],
        ];
        let want = corner_color(position);
        painted += usize::from(want != [1.0; 4]);
        for (channel, value) in vertex.color.iter().enumerate() {
            assert!(
                (value - want[channel]).abs() < 1.0 / 512.0,
                "{what}: {:?} at {:?}, expected {want:?}",
                vertex.color,
                vertex.position
            );
        }
    }
    assert!(painted >= 4, "{what}: the painted corner has vertices");
}

/// The cooked LOD 0 of the model at `path` as a game draws it.
fn cooked(path: &Path) -> Arc<CpuMesh> {
    let import = regia_asset_pipeline::import_gltf_path(
        path,
        regia_asset::AssetId::new_random(),
        regia_asset_pipeline::Forward::Convert,
        regia_asset_pipeline::host_platform(),
        None,
        regia_asset_pipeline::TextureCookQuality::Low,
    )
    .expect("the model cooks");
    let payload = &import
        .sub_assets
        .iter()
        .find(|sub| sub.type_path == "regia_asset::CookedMesh")
        .expect("a cooked mesh")
        .payload;
    let mesh = regia_asset::CookedMesh::from_postcard(payload).expect("decodes");
    let mesh = regia_render::visbuffer::cooked_mesh_lod0(&mesh).expect("LOD 0");
    let vertices = (0..mesh.positions.len())
        .map(|i| LabVertex {
            color: mesh.colors.get(i).copied().unwrap_or([1.0; 4]),
            ..LabVertex::from_pos_normal_uv(mesh.positions[i], mesh.normals[i], mesh.uvs[i])
        })
        .collect();
    Arc::new(CpuMesh {
        vertices,
        indices: mesh.indices,
    })
}

/// The vertices of a converted (180 degree yaw) model back in the source's frame.
fn unconverted(mesh: &CpuMesh) -> Vec<LabVertex> {
    mesh.vertices
        .iter()
        .map(|v| LabVertex {
            position: [-v.position[0], v.position[1], -v.position[2]],
            ..*v
        })
        .collect()
}

#[test]
fn kib_vertex_paint_persistence_saved_paint_reaches_the_cooked_game_mesh() {
    let (mut world, project) = editor_world("paint-save-cook-load");
    let mesh = write_panel(&project.0, Panel::GLTF);
    let entity = place(&mut world, &mesh);
    paint_corner(&mut world, entity);
    assert_corner_painted(&drawn(&world, entity).vertices, "editor");
    let text = regia_scene::spawn::snapshot_scene(&mut world, &Default::default())
        .expect("snapshot")
        .to_ron_string()
        .expect("level text");

    let mut app = App::new();
    app.add_plugins((
        regia_app::MinimalPlugins,
        regia_scene::ScenePlugin,
        regia_render::RenderPlugin { headless: true },
    ));
    let level = regia_scene::format::SceneFile::from_ron_str(&text).expect("the saved level loads");
    regia_scene::spawn::spawn_scene(app.world_mut(), &level, &Default::default()).expect("spawns");
    let placed: Vec<Entity> = app
        .world_mut()
        .query_filtered::<Entity, With<MeshSource>>()
        .iter(app.world())
        .collect();
    assert_eq!(placed.len(), 1);
    let base = cooked(&project.0.join(&mesh));
    assert!(
        base.vertices.iter().all(|v| v.color == [1.0; 4]),
        "the source has no paint"
    );
    app.world_mut().entity_mut(placed[0]).insert(MeshRenderer::new(
        Arc::clone(&base),
        Arc::new(regia_render::LabMaterial::default()),
    ));
    app.update();
    let frame = app.world().resource::<regia_render::ExtractedFrame>();
    assert_eq!(frame.meshes.len(), 1);
    assert_corner_painted(&unconverted(&frame.meshes[0].mesh), "game");
}

/// Paint, write to the source, reload, undo and redo for one container format.
fn source_round_trip(label: &str, glb: bool) {
    let (mut world, project) = editor_world(label);
    let mesh = write_panel(&project.0, Panel { glb, ..Panel::GLTF });
    let path = project.0.join(&mesh);
    let original = std::fs::read(&path).expect("source");
    let entity = place(&mut world, &mesh);
    paint_corner(&mut world, entity);
    let layer = world.get::<MeshPaint>(entity).cloned().expect("painted");
    let result = call(
        &mut world,
        "editor.mesh_paint_bake_source",
        json!({"entity": entity.to_bits()}),
    );
    assert_eq!(result["path"], mesh.as_str(), "{result}");
    assert_eq!(result["vertices"], SIDE * SIDE, "{result}");
    let written = std::fs::read(&path).expect("source");
    assert_ne!(written, original);

    // The file itself carries the paint: a fresh reader sees it, and so does the cook.
    let (document, buffers, _) = gltf::import(&path).expect("a valid glTF");
    let primitive = document
        .meshes()
        .next()
        .expect("mesh")
        .primitives()
        .next()
        .expect("primitive");
    let reader = primitive.reader(|buffer| buffers.get(buffer.index()).map(|data| &data.0[..]));
    let positions: Vec<[f32; 3]> = reader.read_positions().expect("positions").collect();
    let colors: Vec<[f32; 4]> = reader.read_colors(0).expect("COLOR_0").into_rgba_f32().collect();
    assert_eq!(colors.len(), positions.len());
    for (position, color) in positions.iter().zip(&colors) {
        assert_eq!(*color, corner_color(*position), "at {position:?}");
    }
    assert_corner_painted(&unconverted(&cooked(&path)), "cook");

    // The placement's own layer is now redundant; it and every other placement draw the source.
    assert!(world.get::<MeshPaint>(entity).is_none());
    assert_corner_painted(&drawn(&world, entity).vertices, "the painted placement");
    let other = place(&mut world, &mesh);
    assert_corner_painted(&drawn(&world, other).vertices, "another placement");

    call(&mut world, "editor.undo", json!({}));
    resolve_mesh_sources(&mut world);
    assert_eq!(
        std::fs::read(&path).expect("source"),
        original,
        "undo restores the source bytes"
    );
    assert_eq!(
        world.get::<MeshPaint>(entity),
        Some(&layer),
        "undo restores the layer"
    );
    assert_corner_painted(&drawn(&world, entity).vertices, "after undo");
    assert!(drawn(&world, other).vertices.iter().all(|v| v.color == [1.0; 4]));

    call(&mut world, "editor.redo", json!({}));
    resolve_mesh_sources(&mut world);
    assert_eq!(
        std::fs::read(&path).expect("source"),
        written,
        "redo writes the paint again"
    );
    assert_corner_painted(&drawn(&world, other).vertices, "after redo");
}

#[test]
fn kib_vertex_paint_persistence_paint_writes_into_a_gltf_source() {
    source_round_trip("paint-bake-gltf", false);
}

#[test]
fn kib_vertex_paint_persistence_paint_writes_into_a_glb_source() {
    source_round_trip("paint-bake-glb", true);
}

#[test]
fn kib_vertex_paint_persistence_source_write_refusals_change_nothing() {
    let (mut world, project) = editor_world("paint-bake-refusals");
    let mesh = write_panel(
        &project.0,
        Panel {
            nodes: 2,
            ..Panel::GLTF
        },
    );
    let path = project.0.join(&mesh);
    let original = std::fs::read(&path).expect("source");
    let entity = place(&mut world, &mesh);
    let bake = |world: &mut World, entity: Entity| {
        refusal(
            world,
            "editor.mesh_paint_bake_source",
            json!({"entity": entity.to_bits()}),
        )
    };
    assert_eq!(bake(&mut world, entity), "mesh_paint_no_paint");
    // One mesh drawn by two nodes cannot hold a paint that differs between them.
    paint_corner(&mut world, entity);
    let layer = world.get::<MeshPaint>(entity).cloned().expect("painted");
    let depth = world.resource::<crate::command::UndoStack>().undo_depth();
    assert_eq!(bake(&mut world, entity), "mesh_paint_shared_primitive");
    let cube = place(&mut world, MeshSource::BUILTIN_CUBE);
    call(
        &mut world,
        "editor.mesh_paint_stroke",
        json!({
            "entity": cube.to_bits(), "points": [[0.5, 0.5, 0.5]], "direction": [0.0, 0.0, -1.0],
            "color": [1.0, 0.0, 0.0, 1.0], "radius": 0.2, "falloff": "hard",
        }),
    );
    assert_eq!(bake(&mut world, cube), "mesh_paint_source_not_gltf");
    assert_eq!(std::fs::read(&path).expect("source"), original);
    assert_eq!(world.get::<MeshPaint>(entity), Some(&layer));
    assert_eq!(
        world.resource::<crate::command::UndoStack>().undo_depth(),
        depth + 1
    );
}

#[test]
fn kib_vertex_paint_persistence_undo_keeps_a_source_changed_outside() {
    let (mut world, project) = editor_world("paint-bake-foreign-edit");
    let mesh = write_panel(&project.0, Panel::GLTF);
    let path = project.0.join(&mesh);
    let entity = place(&mut world, &mesh);
    paint_corner(&mut world, entity);
    call(
        &mut world,
        "editor.mesh_paint_bake_source",
        json!({"entity": entity.to_bits()}),
    );
    let baked = std::fs::read(&path).expect("source");
    let mut foreign = baked.clone();
    foreign.push(b'\n');
    std::fs::write(&path, &foreign).expect("another program writes the source");
    let depth = world.resource::<crate::command::UndoStack>().undo_depth();
    let result = call(&mut world, "editor.undo", json!({}));
    assert_eq!(result["undone"], false, "{result}");
    assert!(
        result["error"].to_string().contains("changed on disk"),
        "{result}"
    );
    assert_eq!(
        std::fs::read(&path).expect("source"),
        foreign,
        "the outside edit stays"
    );
    assert!(world.get::<MeshPaint>(entity).is_none());
    assert_eq!(
        world.resource::<crate::command::UndoStack>().undo_depth(),
        depth,
        "the step can be undone once the file is back"
    );
    std::fs::write(&path, &baked).expect("the baked file is back");
    assert_eq!(call(&mut world, "editor.undo", json!({}))["undone"], true);
    assert!(world.get::<MeshPaint>(entity).is_some());
}

#[test]
fn kib_vertex_paint_persistence_newer_paint_is_not_edited() {
    let (mut world, project) = editor_world("paint-newer-version");
    let mesh = write_panel(&project.0, Panel::GLTF);
    let path = project.0.join(&mesh);
    let original = std::fs::read(&path).expect("source");
    let entity = place(&mut world, &mesh);
    paint_corner(&mut world, entity);
    world
        .get_mut::<MeshPaint>(entity)
        .expect("painted")
        .format_version += 1;
    let newer = world.get::<MeshPaint>(entity).cloned();
    let depth = world.resource::<crate::command::UndoStack>().undo_depth();
    let stroke = json!({
        "entity": entity.to_bits(), "points": [[0.5, 0.5, 0.0]], "direction": [0.0, 0.0, -1.0],
        "color": [0.0, 1.0, 0.0, 1.0], "radius": 0.4, "falloff": "hard",
    });
    assert_eq!(
        refusal(&mut world, "editor.mesh_paint_stroke", stroke),
        "mesh_paint_newer_version"
    );
    assert_eq!(
        refusal(
            &mut world,
            "editor.mesh_paint_bake_source",
            json!({"entity": entity.to_bits()})
        ),
        "mesh_paint_newer_version"
    );
    assert_eq!(world.get::<MeshPaint>(entity).cloned(), newer);
    assert_eq!(std::fs::read(&path).expect("source"), original);
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), depth);
}

#[test]
fn kib_vertex_paint_persistence_editor_follows_a_replaced_source() {
    let (mut world, project) = editor_world("paint-replaced-source");
    let mesh = write_panel(&project.0, Panel::GLTF);
    let entity = place(&mut world, &mesh);
    paint_corner(&mut world, entity);
    // The same panel exported again with its vertices in another order: other bytes, same count.
    write_panel(
        &project.0,
        Panel {
            order: |slot| (slot * 7 + 3) % (SIDE * SIDE),
            ..Panel::GLTF
        },
    );
    // A coarse file clock can give both writes one stamp; the loader compares size and time.
    let file = std::fs::File::options()
        .append(true)
        .open(project.0.join(&mesh))
        .expect("source");
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .expect("stamp");
    drop(file);
    resolve_mesh_sources(&mut world);
    let mesh = drawn(&world, entity);
    assert_ne!(mesh.vertices[0].position, [0.0; 3], "the new order is loaded");
    assert_corner_painted(&mesh.vertices, "replaced source");
}

/// Paints the panel's base color texture and undoes it, for one container format.
fn texture_round_trip(label: &str, glb: bool) {
    let (mut world, project) = editor_world(label);
    let mesh = write_panel(
        &project.0,
        Panel {
            glb,
            texture: true,
            ..Panel::GLTF
        },
    );
    let entity = place(&mut world, &mesh);
    let file = if glb {
        mesh.clone()
    } else {
        "assets/models/panel.png".to_string()
    };
    let path = project.0.join(&file);
    let original = std::fs::read(&path).expect("texture");
    let result = call(
        &mut world,
        "editor.mesh_paint_texture",
        json!({
            "entity": entity.to_bits(), "points": [[0.25, 0.25, 0.0]], "direction": [0.0, 0.0, -1.0],
            "color": [1.0, 0.0, 0.0], "radius": 0.2, "falloff": "hard",
        }),
    );
    assert_eq!(result["textures"][0]["path"], file.as_str(), "{result}");
    assert!(
        result["textures"][0]["texels"].as_u64().is_some_and(|n| n > 60),
        "{result}"
    );

    // Read back from the file through a plain glTF reader, not from the editor's own state.
    let (_, _, images) = gltf::import(project.0.join(&mesh)).expect("a valid glTF");
    assert_eq!((images[0].width, images[0].height), (TEXELS, TEXELS));
    let channels = images[0].pixels.len() / (TEXELS * TEXELS) as usize;
    let mut painted = 0;
    for y in 0..TEXELS {
        for x in 0..TEXELS {
            let texel = &images[0].pixels[(y * TEXELS + x) as usize * channels..][..3];
            let center = [(x as f32 + 0.5) / TEXELS as f32, (y as f32 + 0.5) / TEXELS as f32];
            let distance = (center[0] - 0.25).hypot(center[1] - 0.25);
            if distance < 0.18 {
                assert_eq!(texel, [255, 0, 0], "texel {x},{y}");
                painted += 1;
            } else if distance > 0.22 {
                assert_eq!(texel, &TEXEL[..3], "texel {x},{y} is untouched");
            }
        }
    }
    assert!(painted > 60);
    let sampled = |world: &World| {
        let part = crate::mesh_paint::paint_parts(world, entity)[0];
        let material = &world.get::<MeshRenderer>(part).expect("renderer").material;
        let texture = material.albedo.as_ref().expect("textured");
        let at = ((8 * texture.width + 8) * 4) as usize;
        [texture.rgba[at], texture.rgba[at + 1], texture.rgba[at + 2]]
    };
    assert_eq!(
        sampled(&world),
        [255, 0, 0],
        "the placed mesh draws the painted texture"
    );

    call(&mut world, "editor.undo", json!({}));
    resolve_mesh_sources(&mut world);
    assert_eq!(std::fs::read(&path).expect("texture"), original);
    assert_eq!(sampled(&world), [TEXEL[0], TEXEL[1], TEXEL[2]]);
}

#[test]
fn kib_vertex_paint_persistence_texture_color_paints_an_image_file() {
    texture_round_trip("paint-texture-file", false);
}

#[test]
fn kib_vertex_paint_persistence_texture_color_paints_an_embedded_image() {
    texture_round_trip("paint-texture-glb", true);
}

#[test]
fn kib_vertex_paint_persistence_texture_refusals_change_nothing() {
    let (mut world, project) = editor_world("paint-texture-refusals");
    let mesh = write_panel(&project.0, Panel::GLTF);
    let bytes = std::fs::read(project.0.join(&mesh)).expect("source");
    let entity = place(&mut world, &mesh);
    let stroke = |entity: Entity, at: [f32; 3]| {
        json!({
            "entity": entity.to_bits(), "points": [at], "direction": [0.0, 0.0, -1.0],
            "color": [1.0, 0.0, 0.0], "radius": 0.2, "falloff": "hard",
        })
    };
    assert_eq!(
        refusal(
            &mut world,
            "editor.mesh_paint_texture",
            stroke(entity, [0.5, 0.5, 0.0])
        ),
        "mesh_paint_no_texture"
    );
    // An image does not keep what was under the paint, so erasing needs a color to erase to.
    let mut erase = stroke(entity, [0.5, 0.5, 0.0]);
    erase["mode"] = json!("erase");
    assert_eq!(
        refusal(&mut world, "editor.mesh_paint_texture", erase),
        "mesh_paint_bad_settings"
    );
    assert_eq!(std::fs::read(project.0.join(&mesh)).expect("source"), bytes);
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
}

#[test]
fn kib_vertex_paint_persistence_fixture_color_is_exact() {
    // The corner test color survives the RGBA8 packing, so the exact comparisons above hold.
    assert_eq!(unpack_rgba8(0xFF00_00FF), [1.0, 0.0, 0.0, 1.0]);
}
