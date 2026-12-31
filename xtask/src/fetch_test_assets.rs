// SPDX-License-Identifier: MPL-2.0
//! Download Khronos glTF sample models into a gitignored cache (`cargo xtask fetch-test-assets`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use regia_pins::{ListTrust, PinError, PinList, Pins};

/// Khronos sample models for specs/12 § 9 M4 and glTF extension tests, with the licence each model's own README
/// states (the models are fetched for local tests and never redistributed).
/// DamagedHelmet is non-commercial and Sponza is under the Crytek agreement, so neither may be
/// in a published benchmark (`docs/benchmark-scenes.md`).
const MODELS: &[(&str, &str, &str)] = &[
    (
        "DamagedHelmet",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Models/master/2.0/DamagedHelmet/glTF-Binary/DamagedHelmet.glb",
        "CC-BY-NC (non-commercial)",
    ),
    (
        "Sponza",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Models/master/2.0/Sponza/glTF/Sponza.gltf",
        "Crytek CryEngine Limited License Agreement (restricted)",
    ),
    (
        "FlightHelmet",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Models/master/2.0/FlightHelmet/glTF/FlightHelmet.gltf",
        "CC0-1.0",
    ),
    (
        "Fox",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Models/master/2.0/Fox/glTF-Binary/Fox.glb",
        "CC0-1.0 (mesh) and CC-BY-4.0 (rig, animation)",
    ),
    (
        "CesiumMan",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Models/master/2.0/CesiumMan/glTF-Binary/CesiumMan.glb",
        "CC-BY-4.0",
    ),
    (
        "ClearCoatTest",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/6927e3f720516e33929f0361d564a2c075f4b3d2/Models/ClearCoatTest/glTF-Binary/ClearCoatTest.glb",
        "CC-BY-4.0 (Analytical Graphics, Ed Mackey)",
    ),
    (
        "SheenChair",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/6927e3f720516e33929f0361d564a2c075f4b3d2/Models/SheenChair/glTF-Binary/SheenChair.glb",
        "CC0-1.0 (Wayfair, Eric Chadwick)",
    ),
    (
        "SpecularTest",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/6927e3f720516e33929f0361d564a2c075f4b3d2/Models/SpecularTest/glTF-Binary/SpecularTest.glb",
        "CC-BY-4.0 (Analytical Graphics, Ed Mackey)",
    ),
    (
        "AnisotropyBarnLamp",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/6927e3f720516e33929f0361d564a2c075f4b3d2/Models/AnisotropyBarnLamp/glTF-Binary/AnisotropyBarnLamp.glb",
        "CC-BY-4.0 (Wayfair, Eric Chadwick)",
    ),
    (
        "TextureTransformTest",
        "https://raw.githubusercontent.com/KhronosGroup/glTF-Sample-Assets/6927e3f720516e33929f0361d564a2c075f4b3d2/Models/TextureTransformTest/glTF/TextureTransformTest.gltf",
        "CC0-1.0 (Microsoft)",
    ),
];

/// Cache directory relative to workspace root.
pub fn cache_dir(root: &Path) -> PathBuf {
    root.join(".regia").join("test-assets").join("khronos-gltf")
}

/// The sibling file a download goes to before it is complete.
fn part_path(dest: &Path) -> PathBuf {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

/// The file's name in the digest list (`crates/regia_pins/pins/native-pins.sha256`).
fn pin_name(cache_name: &str) -> String {
    format!("khronos-gltf/{cache_name}")
}

/// Leaves a file with the pinned content at `dest`: a cached one that matches is kept, anything else is
/// downloaded. Returns whether it downloaded.
fn ensure(pins: &PinList, url: &str, cache_name: &str, dest: &Path) -> Result<bool> {
    let name = pin_name(cache_name);
    if !pins.contains(&name) {
        // Nothing is downloaded that could not be checked.
        return Err(PinError::NotListed { name }.into());
    }
    if dest.is_file() {
        match pins.check_file(&name, dest) {
            Ok(()) => return Ok(false),
            Err(error @ PinError::Mismatch { .. }) => println!("cached {error}; fetching it again"),
            Err(error) => return Err(error.into()),
        }
    }
    println!("fetch {cache_name} …");
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let part = part_path(dest);
    let status = Command::new("curl")
        .args(["-fsSL", url, "-o"])
        .arg(&part)
        .stdin(Stdio::null())
        .status()
        .context("spawn curl")?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        anyhow::bail!("curl failed for {url}");
    }
    accept(pins, &name, &part, dest).with_context(|| format!("downloaded from {url}"))?;
    Ok(true)
}

/// Renames a complete download to its place when its content is the pinned one, and deletes it otherwise, so
/// neither an interrupted nor a changed download looks cached on the next run.
fn accept(pins: &PinList, name: &str, part: &Path, dest: &Path) -> Result<()> {
    if let Err(error) = pins.check_file(name, part) {
        let _ = fs::remove_file(part);
        return Err(error.into());
    }
    fs::rename(part, dest).with_context(|| format!("renaming {} to {}", part.display(), dest.display()))
}

/// Download models when missing, check every file against its pinned digest, and record licences in the cache
/// `LICENSES.txt`.
pub fn run(root: &Path) -> Result<()> {
    let pins = Pins::committed()?;
    if pins.trust() == ListTrust::Unsigned {
        println!(
            "note: the digest list has no pinned signer; files are checked, the list's signature is not"
        );
    }
    let dest = cache_dir(root);
    fs::create_dir_all(&dest).with_context(|| format!("creating {}", dest.display()))?;
    let notice = dest.join("LICENSES.txt");
    for (name, url, licence) in MODELS {
        let ext = if url.ends_with(".gltf") { "gltf" } else { "glb" };
        let file = format!("{name}.{ext}");
        let out = dest.join(&file);
        let fetched = ensure(pins.list(), url, &file, &out)?;
        // A sidecar that failed last time is fetched now (present ones are only checked).
        if ext == "gltf" {
            fetch_gltf_sidecars(pins.list(), &out, &dest, url)?;
        }
        if !fetched {
            println!("skip {name} (already cached)");
            continue;
        }
        let mut f = fs::OpenOptions::new().create(true).append(true).open(&notice)?;
        writeln!(f, "{name}: Khronos glTF Sample Models ({licence}) — {url}")?;
    }
    Ok(())
}

fn fetch_gltf_sidecars(pins: &PinList, gltf_path: &Path, cache_dir: &Path, gltf_url: &str) -> Result<()> {
    let json = fs::read_to_string(gltf_path)?;
    let base_url = gltf_url.rsplit_once('/').map(|(b, _)| b).unwrap_or(gltf_url);
    for uri in extract_uri_refs(&json) {
        if uri.starts_with("data:") {
            continue;
        }
        ensure(pins, &format!("{base_url}/{uri}"), &uri, &cache_dir.join(&uri))?;
    }
    Ok(())
}

fn extract_uri_refs(json: &str) -> Vec<String> {
    let mut uris = Vec::new();
    for line in json.lines() {
        if let Some(quoted) = line
            .split("\"uri\"")
            .nth(1)
            .and_then(|rest| rest.split('"').nth(1))
        {
            uris.push(quoted.to_string());
        }
    }
    uris
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The licence labels stay the ones the models' READMEs state: a restricted model must not
    /// read as CC0 (it would end up in a published benchmark).
    #[test]
    fn restricted_models_are_not_labelled_cc0() {
        let licence = |name: &str| {
            MODELS
                .iter()
                .find(|m| m.0 == name)
                .map(|m| m.2)
                .expect("model listed")
        };
        assert!(!licence("DamagedHelmet").contains("CC0"));
        assert!(!licence("Sponza").contains("CC0"));
        assert_eq!(licence("FlightHelmet"), "CC0-1.0");
        assert!(licence("Fox").contains("CC-BY"));
        assert!(licence("CesiumMan").contains("CC-BY"));
    }

    #[test]
    fn a_download_goes_to_a_part_file_beside_the_destination() {
        let dest = Path::new("/cache/khronos-gltf/textures/Sponza_bump.png");
        assert_eq!(
            part_path(dest),
            Path::new("/cache/khronos-gltf/textures/Sponza_bump.png.part")
        );
        // A name without an extension keeps its whole name.
        assert_eq!(part_path(Path::new("/c/LICENSE")), Path::new("/c/LICENSE.part"));
    }

    #[test]
    fn every_model_has_a_pinned_digest() {
        let pins = Pins::committed().expect("the committed list opens");
        for (name, url, _) in MODELS {
            let ext = if url.ends_with(".gltf") { "gltf" } else { "glb" };
            assert!(
                pins.list().contains(&pin_name(&format!("{name}.{ext}"))),
                "{name}"
            );
        }
    }

    /// The SHA-256 of `abc` (FIPS 180-4 example).
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn a_tampered_download_is_refused_and_leaves_no_file() {
        let dir = std::env::temp_dir().join(format!("regia-fetch-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let pins = PinList::parse(&format!("{ABC}  khronos-gltf/a.glb\n")).expect("list");
        let (part, dest) = (dir.join("a.glb.part"), dir.join("a.glb"));

        fs::write(&part, b"abd").expect("write");
        let error = accept(&pins, "khronos-gltf/a.glb", &part, &dest).expect_err("refused");
        assert!(
            error.to_string().contains("does not match its pinned digest"),
            "{error}"
        );
        assert!(!part.exists() && !dest.exists());

        fs::write(&part, b"abc").expect("write");
        accept(&pins, "khronos-gltf/a.glb", &part, &dest).expect("accepted");
        assert!(!part.exists() && dest.exists());
        // A cached file that matches needs no download; an unlisted name is refused before one.
        assert!(!ensure(&pins, "https://invalid.invalid/a", "a.glb", &dest).expect("cached"));
        let unlisted = ensure(&pins, "https://invalid.invalid/b", "b.glb", &dir.join("b.glb"));
        assert!(
            unlisted
                .expect_err("unlisted")
                .to_string()
                .contains("no pinned digest")
        );
        fs::remove_dir_all(&dir).expect("clean up");
    }
}
