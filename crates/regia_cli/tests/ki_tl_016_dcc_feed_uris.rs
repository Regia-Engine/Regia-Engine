// SPDX-License-Identifier: MPL-2.0
//! KI-TL-016: `regia dcc-feed send` (through `load_scene`, the path the command takes) reads an
//! external texture only from inside the glTF's folder. Each URI that leads out gets its own file:
//! the file may be refused as a whole (the importer's URI check) or load without that texture, but
//! the outside bytes never arrive. A texture in a subfolder still does.

use regia_agent::dcc_feed::wire::TextureSource;
use regia_cli::dcc_feed::load_scene;

fn texture_bytes(dir: &std::path::Path, name: &str, uri: &str) -> Result<Vec<Vec<u8>>, String> {
    let doc = serde_json::json!({
        "asset": { "version": "2.0" },
        "scene": 0,
        "scenes": [{ "nodes": [0] }],
        "nodes": [{ "name": "N" }],
        "images": [{ "uri": uri }],
    });
    let path = dir.join(name);
    std::fs::write(&path, doc.to_string()).map_err(|e| e.to_string())?;
    let scene = load_scene(&path).map_err(|e| e.to_string())?;
    Ok(scene
        .textures
        .iter()
        .map(|t| match &t.source {
            TextureSource::Encoded { bytes, .. } => bytes.clone(),
            other => panic!("unexpected source {other:?}"),
        })
        .collect())
}

#[test]
fn ki_tl_016_dcc_feed_texture_uris_stay_inside_the_gltf_folder() {
    let root = regia_test_utils::unique_temp_dir("dcc-uri-confine-it");
    let model = root.join("model");
    std::fs::create_dir_all(model.join("tex")).expect("model folder");
    let outside = root.join("secret.png");
    std::fs::write(&outside, b"outside").expect("outside file");
    std::fs::write(model.join("tex/in.png"), b"inside").expect("inside file");
    // The link exists on Unix only; elsewhere the name is a missing file.
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, model.join("link.png")).expect("symlink");
    let absolute = outside.to_string_lossy().replace('\\', "/");
    let cases = [
        "../secret.png".to_owned(),
        "tex/../../secret.png".to_owned(),
        "tex/..%2F..%2Fsecret.png".to_owned(),
        absolute,
        "link.png".to_owned(),
    ];
    for (i, uri) in cases.iter().enumerate() {
        match texture_bytes(&model, &format!("case{i}.gltf"), uri) {
            Ok(bytes) => assert!(
                !bytes.iter().any(|b| b.as_slice() == b"outside"),
                "{uri}: a texture outside the glTF's folder was read"
            ),
            Err(refused) => eprintln!("{uri}: file refused: {refused}"),
        }
    }
    let inside = texture_bytes(&model, "inside.gltf", "tex/in.png").expect("inside loads");
    assert_eq!(inside, vec![b"inside".to_vec()]);
    let _ = std::fs::remove_dir_all(&root);
}
