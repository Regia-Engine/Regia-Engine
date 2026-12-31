// SPDX-License-Identifier: MPL-2.0
//! Cargo run on generated files: a project folder stands on its own inside another workspace, and the
//! game executables' Windows build script fails, warns or stays silent on the project's icon.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A fresh temp directory unique to this process and call. Not `regia_test_utils::unique_temp_dir`:
/// see `windows_build_tests`.
fn scratch(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("regia-generated-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Writes `text` at `path`, creating its folders.
fn write(path: &Path, text: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

/// The cargo that runs this test, offline, without the outer build's target folder.
fn cargo(dir: &Path, args: &[&str]) -> Output {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(dir)
        .args(args)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .env_remove("RUSTFLAGS")
        .output()
        .expect("run cargo")
}

/// Everything `out` printed.
fn printed(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// KIF-1594 and KIF-0146: Cargo looks for a workspace in every folder above a package. A project of any
/// template loads inside someone else's workspace, and an extension under the project's
/// `extensions/` loads on its own inside the project. The extension here has no `[workspace]` table, so
/// its check runs without the outer workspace: Cargo looks above a project that excludes the package.
#[test]
fn kib_project_generated_build_every_template_is_a_workspace_boundary() {
    let mut failures = Vec::new();
    // Cargo reads the manifests of path dependencies, `--no-deps` included: the engine must exist.
    let engine = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .display()
        .to_string()
        .replace('\\', "/");
    for &id in crate::TEMPLATE_IDS {
        let outer = scratch(id);
        write(
            &outer.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = []\n",
        );
        let project = outer.join("my_game");
        for (path, text) in crate::template_files(id).expect("a listed template") {
            let text = text
                .replace("{{crate_name}}", "my_game")
                .replace("{{engine}}", &engine);
            write(&project.join(path), text);
        }
        let extension = project.join("extensions/tool");
        write(
            &extension.join("Cargo.toml"),
            "[package]\nname = \"tool\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        );
        write(&extension.join("src/lib.rs"), "");
        for (what, dir) in [("the project", &project), ("its extension", &extension)] {
            if what == "its extension" {
                std::fs::remove_file(outer.join("Cargo.toml")).expect("remove the outer workspace");
            }
            let out = cargo(dir, &["metadata", "--no-deps", "--format-version", "1"]);
            if !out.status.success() {
                failures.push(format!("{id}, {what}: {}", printed(&out)));
            }
        }
        let _ = std::fs::remove_dir_all(&outer);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The executable form of the generated build script: a package whose binary is the script, built
/// with the script's own dependency versions from this workspace's lockfile.
fn build_script_program(dir: &Path) -> PathBuf {
    let mut manifest = String::from(
        "[package]\nname = \"icon_script\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n\n\
         [[bin]]\nname = \"icon_script\"\npath = \"script.rs\"\n\n[dependencies]\n",
    );
    for (name, value) in crate::WINDOWS_BUILD_DEPENDENCIES {
        manifest.push_str(&format!("{name} = {value}\n"));
    }
    write(&dir.join("Cargo.toml"), manifest);
    write(&dir.join("script.rs"), crate::WINDOWS_BUILD_SCRIPT);
    let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    std::fs::copy(&lock, dir.join("Cargo.lock")).expect("the workspace lockfile");
    let out = cargo(dir, &["build"]);
    assert!(out.status.success(), "{}", printed(&out));
    dir.join("target/debug")
        .join(format!("icon_script{}", std::env::consts::EXE_SUFFIX))
}

/// KIF-0392: a configured icon the script cannot use fails the generated build and names the file. A
/// usable one (a path with spaces included) and a project without the key build as before: the
/// conventional icon, or the placeholder.
#[test]
fn kib_project_generated_build_an_unusable_configured_icon_fails_the_build() {
    let dir = scratch("icon");
    let script = build_script_program(&dir.join("script"));
    let png = crate::windows_build::encode_png(&crate::windows_build::placeholder_icon()).expect("png");
    let run = |case: &str, icon: Option<&str>, files: &[(&str, &[u8])]| {
        let root = dir.join(case);
        let key = icon.map_or(String::new(), |v| format!("[platforms.windows]\nicon = {v}\n"));
        write(
            &root.join("Regia.toml"),
            format!("[project]\nname = \"Icons\"\n{key}"),
        );
        write(&root.join("launcher/Cargo.toml"), "");
        for (rel, bytes) in files {
            write(&root.join(rel), bytes);
        }
        let out_dir = root.join("out");
        std::fs::create_dir_all(&out_dir).expect("out dir");
        // A `PATH` without a resource compiler: that problem stays a warning.
        let out = Command::new(&script)
            .current_dir(root.join("launcher"))
            .env("PATH", &out_dir)
            .env("CARGO_CFG_TARGET_OS", "windows")
            .env("CARGO_CFG_TARGET_ENV", "gnu")
            .env("CARGO_CFG_TARGET_ARCH", "x86_64")
            .env("TARGET", "x86_64-pc-windows-gnu")
            .env("HOST", "x86_64-unknown-linux-gnu")
            .env("PROFILE", "debug")
            .env("CARGO_PKG_NAME", "icons_launcher")
            .env("CARGO_PKG_VERSION", "0.1.0")
            .env("CARGO_MANIFEST_DIR", root.join("launcher"))
            .env("OUT_DIR", &out_dir)
            .output()
            .expect("run the build script");
        let ico = std::fs::read(out_dir.join("regia_app.ico")).ok();
        (out.status.success(), printed(&out), ico)
    };
    let solid = crate::windows_build::encode_png(&crate::windows_build::Rgba {
        width: 64,
        height: 64,
        pixels: [10u8, 200, 30, 255].repeat(64 * 64),
    })
    .expect("png");

    for (case, icon, files, named) in [
        ("missing", "\"art/app.png\"", vec![], "app.png"),
        (
            "not-a-png",
            "\"art/app.png\"",
            vec![("art/app.png", &b"text"[..])],
            "app.png",
        ),
        (
            "cut-short",
            "\"art/app.png\"",
            vec![("art/app.png", &solid[..solid.len() / 2])],
            "app.png",
        ),
        ("a-folder", "\"art\"", vec![("art/app.png", &solid[..])], "art"),
        ("not-a-string", "3", vec![], "3"),
    ] {
        let (ok, text, ico) = run(case, Some(icon), &files);
        assert!(!ok, "{case}: the build must fail: {text}");
        assert!(
            text.contains("cargo::error=") && text.contains("[platforms.windows] icon"),
            "{case}: {text}"
        );
        assert!(text.contains(named), "{case}: names the file: {text}");
        assert!(ico.is_none(), "{case}: no icon file is written");
    }

    let placeholder = {
        let (ok, text, ico) = run("omitted", None, &[]);
        assert!(ok, "{text}");
        assert!(!text.contains("cargo::error"), "{text}");
        ico.expect("the placeholder ico")
    };
    for (case, icon, rel) in [
        ("valid", Some("\"art/app.png\""), "art/app.png"),
        (
            "spaces",
            Some("\"art files/my app icon.png\""),
            "art files/my app icon.png",
        ),
        ("conventional", None, "assets/branding/icon.png"),
    ] {
        let (ok, text, ico) = run(case, icon, &[(rel, &solid)]);
        assert!(ok, "{case}: {text}");
        assert!(
            !text.contains("placeholder") && !text.contains("cargo::error"),
            "{case}: {text}"
        );
        assert_ne!(ico.expect("an ico"), placeholder, "{case}: the project's icon");
    }
    // Nothing is configured, so an unreadable conventional icon keeps warning.
    let (ok, text, ico) = run("conventional-bad", None, &[("assets/icon.png", b"text")]);
    assert!(ok, "{text}");
    assert!(
        text.contains("cargo:warning=") && text.contains("placeholder icon"),
        "{text}"
    );
    assert_eq!(ico.expect("an ico"), placeholder);
    let (ok, text, _) = run("placeholder-as-icon", Some("\"icon.png\""), &[("icon.png", &png)]);
    assert!(ok, "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}
