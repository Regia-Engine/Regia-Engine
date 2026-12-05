// SPDX-License-Identifier: MPL-2.0
//! `regia nav bake` cooks a streamed level and `--check` exits 1 when the cooked cache differs.

use std::path::{Path, PathBuf};
use std::process::Command;

use regia_asset::cooked_cache_dir;
use regia_asset_pipeline::host_platform;

fn regia() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_regia"))
}

struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_project(root: &Path) {
    std::fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"nav-bake-fixture\"\nid = \"dev.regia.nav_bake_fixture\"\nversion = \"0.1.0\"\n",
    )
    .expect("Regia.toml");
    let assets = root.join("assets");
    std::fs::create_dir_all(&assets).expect("assets");
    let level = r#"(format_version: 1, entities: [(guid: "00000000-0000-0000-0000-000000000001", name: "e1", components: { "regia_scene::transform::Transform": (translation: (0.0, -0.1, 0.0)), "regia_physics::components::RigidBody": (kind: Static), "regia_physics::components::Collider": (shape: Box(half_extents: (8.0, 0.1, 8.0))) })], resources: { "regia_scene::streaming::LevelStreaming": (enabled: true, cell_size_m: 128.0, load_radius_m: 256.0, unload_radius_m: 384.0, hlod: None, nav: Some((cell_size: 0.5, cell_height: 0.2, border_size: 1.0, tile_size: 16, agent_radius: 0.35, agent_height: 1.6, agent_max_climb: 0.5, agent_max_slope: 0.7853981633974483))) })"#;
    let path = assets.join("tiny.level.ron");
    let tmp = assets.join("tiny.level.ron.tmp");
    std::fs::write(&tmp, level).expect("level tmp");
    std::fs::rename(&tmp, &path).expect("level rename");
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(regia()).args(args).output().expect("spawn regia")
}

fn first_file(dir: &Path) -> Option<PathBuf> {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

fn flip_byte(path: &Path) {
    let mut bytes = std::fs::read(path).expect("cooked bytes");
    if bytes.is_empty() {
        bytes.push(1);
    } else {
        bytes[0] ^= 0xff;
    }
    let tmp = path.with_extension("flip-tmp");
    std::fs::write(&tmp, &bytes).expect("flip tmp");
    std::fs::rename(&tmp, path).expect("flip rename");
}

#[test]
fn regia_nav_bake_check_detects_a_stale_cook() {
    let root = regia_test_utils::unique_temp_dir("nav_bake_cli");
    let _cleanup = Cleanup(root.clone());
    write_project(&root);
    let project = root.to_str().expect("utf-8 project path");

    let baked = run(&["nav", "bake", project, "--level", "tiny"]);
    assert!(
        baked.status.success(),
        "bake failed\nstdout {}\nstderr {}",
        String::from_utf8_lossy(&baked.stdout),
        String::from_utf8_lossy(&baked.stderr)
    );

    let checked = run(&["nav", "bake", project, "--level", "tiny", "--check"]);
    assert!(
        checked.status.success(),
        "check failed\nstdout {}\nstderr {}",
        String::from_utf8_lossy(&checked.stdout),
        String::from_utf8_lossy(&checked.stderr)
    );

    let cache = cooked_cache_dir(&root, host_platform());
    let file = first_file(&cache).expect("cooked file");
    flip_byte(&file);

    let stale = run(&["nav", "bake", project, "--level", "tiny", "--check"]);
    assert_eq!(
        stale.status.code(),
        Some(1),
        "stale check\nstdout {}\nstderr {}",
        String::from_utf8_lossy(&stale.stdout),
        String::from_utf8_lossy(&stale.stderr)
    );
}
