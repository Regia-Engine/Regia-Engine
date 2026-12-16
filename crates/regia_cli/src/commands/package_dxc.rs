// SPDX-License-Identifier: MPL-2.0
//! The DirectX Shader Compiler pair (`dxcompiler.dll` + `dxil.dll`) every Windows package ships
//! beside its executable by default (ADR-10121). wgpu's DX12 backend loads `dxcompiler.dll` from
//! the executable's folder and compiles with DXC (Shader Model 6); without it, it falls back to FXC
//! (Shader Model 5.1), which compiles the shipped shaders much more slowly cold than DXC (ADR-14544).
//!
//! The pair comes from `REGIA_DXC_DIR` (an unzipped DXC release: the folder itself or its
//! `bin/x64`), then the Windows SDK's `Redist/D3D/x64` folder (Windows hosts). The files are copied
//! unchanged with the licence texts that came with them, verbatim. No compiler bytes or licence
//! text are embedded in this module. `regia doctor --platform windows` runs the same lookup.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// The folder holding the pair: an unzipped DXC release or any folder with both files.
pub(crate) const DXC_DIR_ENV: &str = "REGIA_DXC_DIR";
/// `0` packages without the pair (Direct3D 12 then uses FXC unless the exe links `static-dxc`).
pub(crate) const PACKAGE_DXC_ENV: &str = "REGIA_PACKAGE_DXC";
/// The two files, always shipped together: `dxil.dll` signs what `dxcompiler.dll` compiles.
pub(crate) const PAIR: [&str; 2] = ["dxcompiler.dll", "dxil.dll"];
/// Prefix of the staged licence texts (`DXC-LICENSE-MS.txt`, `DXC-sdk_license.rtf`, ...).
pub(crate) const LICENSE_PREFIX: &str = "DXC-";
/// Where the release with its licence texts is published.
pub(crate) const RELEASES_URL: &str = "https://github.com/microsoft/DirectXShaderCompiler/releases";
/// The exact fix printed when no pair is found.
pub(crate) const MISSING_FIX: &str = "download the DirectX Shader Compiler release zip from \
     https://github.com/microsoft/DirectXShaderCompiler/releases, unzip it and set REGIA_DXC_DIR to \
     the unzipped folder (it holds bin/x64/dxcompiler.dll, bin/x64/dxil.dll and the LICENSE files), \
     or install the Windows SDK on the Windows build host; then package again";

/// The Windows SDK folders searched after `REGIA_DXC_DIR` (Windows hosts only).
pub(crate) const SDK_REDIST_DIRS: [&str; 2] = [
    r"C:\Program Files (x86)\Windows Kits\10\Redist\D3D\x64",
    r"C:\Program Files\Windows Kits\10\Redist\D3D\x64",
];

/// Where a found pair came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairSource {
    /// `REGIA_DXC_DIR`.
    EnvDir,
    /// The Windows SDK's `Redist/D3D/x64`.
    WindowsSdk,
}

impl PairSource {
    /// The manifest and doctor spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::EnvDir => "regia_dxc_dir",
            Self::WindowsSdk => "windows_sdk",
        }
    }
}

/// The result of looking for the pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PairLookup {
    /// Both files in `dir`.
    Found {
        /// The folder holding both files.
        dir: PathBuf,
        /// Where it came from.
        source: PairSource,
    },
    /// `dir` holds one file of the pair but not `missing` (and no candidate holds both).
    Incomplete {
        /// The folder holding one file.
        dir: PathBuf,
        /// Where it came from.
        source: PairSource,
        /// The absent file.
        missing: &'static str,
    },
    /// No candidate holds either file.
    Missing {
        /// The folders searched, in order.
        searched: Vec<PathBuf>,
    },
}

/// The folders to search, in order: `REGIA_DXC_DIR` and its `bin/x64` (the release zip's layout),
/// then the Windows SDK folders on a Windows host.
pub(crate) fn candidate_dirs(env_dir: Option<&Path>, host_is_windows: bool) -> Vec<(PathBuf, PairSource)> {
    let mut out = Vec::new();
    if let Some(dir) = env_dir {
        out.push((dir.to_path_buf(), PairSource::EnvDir));
        out.push((dir.join("bin").join("x64"), PairSource::EnvDir));
    }
    if host_is_windows {
        out.extend(
            SDK_REDIST_DIRS
                .iter()
                .map(|dir| (PathBuf::from(dir), PairSource::WindowsSdk)),
        );
    }
    out
}

/// The first candidate holding both files; else the first holding one; else [`PairLookup::Missing`].
pub(crate) fn find_pair(candidates: &[(PathBuf, PairSource)], is_file: impl Fn(&Path) -> bool) -> PairLookup {
    let mut incomplete = None;
    for (dir, source) in candidates {
        let present = PAIR.map(|name| is_file(&dir.join(name)));
        match present {
            [true, true] => {
                return PairLookup::Found {
                    dir: dir.clone(),
                    source: *source,
                };
            }
            [false, false] => {}
            [has_compiler, _] => {
                incomplete.get_or_insert(PairLookup::Incomplete {
                    dir: dir.clone(),
                    source: *source,
                    missing: if has_compiler { PAIR[1] } else { PAIR[0] },
                });
            }
        }
    }
    incomplete.unwrap_or_else(|| PairLookup::Missing {
        searched: candidates.iter().map(|(dir, _)| dir.clone()).collect(),
    })
}

/// A validated pair with its licence texts. Creating it copies nothing.
#[derive(Debug)]
pub(super) struct Plan {
    dir: PathBuf,
    source: PairSource,
    licenses: Vec<PathBuf>,
}

/// What a Windows package does about the pair.
#[derive(Debug)]
pub(super) enum Resolution {
    /// Ship the pair.
    Bundle(Plan),
    /// Ship without it; `warning` is printed (`None` when the user opted out).
    Skip {
        /// Why the package has no pair.
        reason: String,
        /// The warning with the exact fix, or `None` for `REGIA_PACKAGE_DXC=0`.
        warning: Option<String>,
    },
}

impl Resolution {
    /// `REGIA_PACKAGE_DXC`, `REGIA_DXC_DIR` and the host's SDK folders.
    pub(super) fn from_env() -> Result<Self> {
        let opt_out = match std::env::var_os(PACKAGE_DXC_ENV) {
            None => false,
            Some(value) if value == "0" => true,
            Some(value) if value == "1" => false,
            Some(_) => bail!("dxc_package_invalid: {PACKAGE_DXC_ENV} must be 0 or 1"),
        };
        let env_dir = std::env::var_os(DXC_DIR_ENV).map(PathBuf::from);
        Self::resolve(opt_out, env_dir.as_deref(), cfg!(windows))
    }

    /// The decision for explicit inputs (tests pass a staging dir of stand-in files).
    pub(super) fn resolve(opt_out: bool, env_dir: Option<&Path>, host_is_windows: bool) -> Result<Self> {
        if opt_out {
            return Ok(Self::Skip {
                reason: format!("{PACKAGE_DXC_ENV}=0"),
                warning: None,
            });
        }
        if let Some(dir) = env_dir
            && !dir.is_absolute()
        {
            bail!("dxc_package_invalid: {DXC_DIR_ENV} must be an absolute path");
        }
        match find_pair(&candidate_dirs(env_dir, host_is_windows), Path::is_file) {
            PairLookup::Found {
                dir,
                source: PairSource::EnvDir,
            } => Plan::new(dir, PairSource::EnvDir).map(Self::Bundle),
            // The SDK was not asked for by name: a problem with it warns instead of stopping a package.
            PairLookup::Found {
                dir,
                source: PairSource::WindowsSdk,
            } => Ok(match Plan::new(dir, PairSource::WindowsSdk) {
                Ok(plan) => Self::Bundle(plan),
                Err(error) => Self::skip(format!("{error:#}")),
            }),
            PairLookup::Incomplete {
                dir,
                source: PairSource::EnvDir,
                missing,
            } => bail!(
                "dxc_package_invalid: {} has no {missing}; {DXC_DIR_ENV} needs both {} and {} (the release's bin/x64)",
                dir.display(),
                PAIR[0],
                PAIR[1]
            ),
            PairLookup::Incomplete { dir, missing, .. } => {
                Ok(Self::skip(format!("{} has no {missing}", dir.display())))
            }
            PairLookup::Missing { searched } => Ok(Self::skip(if searched.is_empty() {
                format!("{DXC_DIR_ENV} is not set")
            } else {
                format!(
                    "no {} with {} in {}",
                    PAIR[0],
                    PAIR[1],
                    searched
                        .iter()
                        .map(|dir| dir.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })),
        }
    }

    fn skip(reason: String) -> Self {
        let warning = format!(
            "dxc_pair_missing: the Windows package ships without dxcompiler.dll and dxil.dll ({reason}): \
             Direct3D 12 falls back to FXC (Shader Model 5.1), which has much slower cold shader \
             compilation than DXC (ADR-14544). Fix: {MISSING_FIX}"
        );
        Self::Skip {
            reason,
            warning: Some(warning),
        }
    }

    /// Stages the pair (when bundled) and returns the `build_info.json` `dx12` object. Runs after
    /// `copy_notices`: a bundled pair appends its rows to the staged `THIRD_PARTY_NOTICES.md`.
    pub(super) fn apply(&self, staging: &Path) -> Result<Value> {
        match self {
            Self::Bundle(plan) => plan.stage(staging),
            Self::Skip { reason, warning } => {
                if let Some(warning) = warning {
                    tracing::warn!("{warning}");
                }
                Ok(json!({
                    "compiler": "fxc",
                    "source": Value::Null,
                    "files": [],
                    "licenses": [],
                    "note": format!(
                        "no DXC pair in the package ({reason}): Direct3D 12 compiles with FXC (Shader Model 5.1) \
                         unless the exe was built with the static-dxc feature"
                    ),
                }))
            }
        }
    }
}

impl Plan {
    fn new(dir: PathBuf, source: PairSource) -> Result<Self> {
        for name in PAIR {
            let path = dir.join(name);
            let bytes = std::fs::read(&path)
                .with_context(|| format!("dxc_package_invalid: reading {}", path.display()))?;
            if !is_x64_pe(&bytes) {
                bail!(
                    "dxc_package_invalid: {} is not an x64 PE image (take the release's bin/x64 files)",
                    path.display()
                );
            }
        }
        let licenses = match source {
            PairSource::EnvDir => release_licenses(&dir),
            PairSource::WindowsSdk => sdk_licenses(&dir),
        };
        if licenses.is_empty() {
            bail!(
                "dxc_package_invalid: no licence text beside the pair in {} (the DXC release's LICENSE*.txt files, \
                 or the Windows SDK's Licenses folder); the pair ships only with its licence texts ({RELEASES_URL})",
                dir.display()
            );
        }
        Ok(Self {
            dir,
            source,
            licenses,
        })
    }

    /// Copies the pair beside the executable and the licence texts as `DXC-<name>`, bytes unchanged,
    /// appends the notices rows, and returns the manifest object.
    fn stage(&self, staging: &Path) -> Result<Value> {
        let mut files = Vec::new();
        for name in PAIR {
            let source = self.dir.join(name);
            let bytes = std::fs::read(&source)
                .with_context(|| format!("dxc_package_invalid: reading {}", source.display()))?;
            let destination = staging.join(name);
            std::fs::write(&destination, &bytes)
                .with_context(|| format!("dxc_package_invalid: staging {}", destination.display()))?;
            files.push(json!({
                "name": name,
                "bytes": bytes.len(),
                "blake3": blake3::hash(&bytes).to_hex().to_string(),
            }));
        }
        let mut licenses = Vec::new();
        for source in &self.licenses {
            let name = source
                .file_name()
                .and_then(|name| name.to_str())
                .context("dxc_package_invalid: licence file name")?;
            let staged = format!("{LICENSE_PREFIX}{name}");
            std::fs::copy(source, staging.join(&staged))
                .with_context(|| format!("dxc_package_invalid: staging {staged}"))?;
            licenses.push(staged);
        }
        append_notices(staging, self.source, &files, &licenses)?;
        Ok(json!({
            "compiler": "dxc",
            "source": self.source.as_str(),
            "files": files,
            "licenses": licenses,
            "note": "dxcompiler.dll and dxil.dll sit next to the exe; Direct3D 12 compiles shaders with DXC \
                     (Shader Model 6). Keep the two files together.",
        }))
    }
}

/// Whether `bytes` is a PE image for x86_64 (machine `0x8664`).
fn is_x64_pe(bytes: &[u8]) -> bool {
    if bytes.get(..2) != Some(b"MZ") {
        return false;
    }
    let Some(offset) = bytes
        .get(0x3c..0x40)
        .and_then(|raw| raw.try_into().ok())
        .map(u32::from_le_bytes)
        .and_then(|offset| usize::try_from(offset).ok())
    else {
        return false;
    };
    bytes.get(offset..offset + 4) == Some(b"PE\0\0")
        && bytes.get(offset + 4..offset + 6) == Some(&[0x64, 0x86])
}

/// The release's licence texts: `LICENSE*` / `LICENCE*` files in the pair's folder and, for the
/// zip's `bin/x64` layout, in the release root two levels up. Sorted by name.
fn release_licenses(dir: &Path) -> Vec<PathBuf> {
    let mut roots = vec![dir.to_path_buf()];
    if dir.ends_with(Path::new("bin").join("x64"))
        && let Some(root) = dir.parent().and_then(Path::parent)
    {
        roots.push(root.to_path_buf());
    }
    let mut out: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        let upper = name.to_ascii_uppercase();
                        upper.starts_with("LICENSE") || upper.starts_with("LICENCE")
                    })
        })
        .collect();
    out.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    out
}

/// The Windows SDK's licence texts for `Redist/D3D/x64`: `Licenses/<newest version>/` under the
/// kit root (`sdk_license.rtf`, `sdk_third_party_notices.rtf`).
fn sdk_licenses(dir: &Path) -> Vec<PathBuf> {
    let Some(kit) = dir.parent().and_then(Path::parent).and_then(Path::parent) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(kit.join("Licenses")) else {
        return Vec::new();
    };
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_dir())
        .collect();
    versions.sort_by_key(|path| version_key(path));
    let Some(newest) = versions.last() else {
        return Vec::new();
    };
    ["sdk_license.rtf", "sdk_third_party_notices.rtf"]
        .iter()
        .map(|name| newest.join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// `10.0.26100.0` as numbers, so `10.0.9` sorts before `10.0.26100`.
fn version_key(path: &Path) -> Vec<u64> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.split('.').map(|part| part.parse().unwrap_or(0)).collect())
        .unwrap_or_default()
}

/// The heading of the rows appended to the staged notices.
pub(super) const NOTICES_HEADING: &str = "## Direct3D 12 shader compiler (bundled, ADR-10121)";

fn append_notices(staging: &Path, source: PairSource, files: &[Value], licenses: &[String]) -> Result<()> {
    let path = staging.join("THIRD_PARTY_NOTICES.md");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "\n{NOTICES_HEADING}\n\nThis package ships the DirectX Shader Compiler runtime ({RELEASES_URL}) next to the \
         executable, unmodified, from `{}`. Its licence texts ship with it verbatim.\n\n\
         | File | Bytes | BLAKE3 | Licence texts in this package |\n|---|---|---|---|\n",
        source.as_str()
    ));
    let texts = licenses.join(", ");
    for file in files {
        text.push_str(&format!(
            "| {} | {} | {} | {texts} |\n",
            file["name"].as_str().unwrap_or_default(),
            file["bytes"],
            file["blake3"].as_str().unwrap_or_default(),
        ));
    }
    std::fs::write(&path, text).with_context(|| format!("dxc_package_invalid: writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::{unique_temp_dir, write_atomic};

    /// A minimal PE header for `machine`: `MZ`, `e_lfanew` = 0x40, `PE\0\0`, machine.
    fn pe(machine: u16, tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x40];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        bytes.extend_from_slice(b"PE\0\0");
        bytes.extend_from_slice(&machine.to_le_bytes());
        bytes.extend_from_slice(tag);
        bytes
    }

    /// The release zip's layout with stand-in files (no real DLL in git).
    fn release(name: &str) -> PathBuf {
        let root = unique_temp_dir(name);
        let bin = root.join("bin").join("x64");
        std::fs::create_dir_all(&bin).expect("release fixture");
        write_atomic(&bin.join("dxcompiler.dll"), &pe(0x8664, b"stand-in compiler")).expect("compiler");
        write_atomic(&bin.join("dxil.dll"), &pe(0x8664, b"stand-in signer")).expect("signer");
        write_atomic(&bin.join("dxc.exe"), b"not shipped").expect("tool");
        for (file, text) in [
            ("LICENSE-MS.txt", "fixture terms one"),
            ("LICENSE-LLVM.txt", "fixture terms two"),
            ("LICENCE-MIT.txt", "fixture terms three"),
        ] {
            write_atomic(&root.join(file), text.as_bytes()).expect("licence");
        }
        root
    }

    fn staging(name: &str) -> PathBuf {
        let dir = unique_temp_dir(name);
        write_atomic(
            &dir.join("THIRD_PARTY_NOTICES.md"),
            b"# Third-party notices\n\n| crate rows |\n",
        )
        .expect("notices");
        dir
    }

    #[test]
    fn package_windows_includes_dxc_pair() {
        let root = release("dxc-release");
        let staging = staging("dxc-staging");
        let resolution = Resolution::resolve(false, Some(&root), false).expect("resolve");
        let manifest = resolution.apply(&staging).expect("stage");
        // Both files beside the exe, bytes unchanged; the release's other tools stay out.
        for name in PAIR {
            assert_eq!(
                std::fs::read(staging.join(name)).expect("staged"),
                std::fs::read(root.join("bin/x64").join(name)).expect("source"),
                "{name}"
            );
        }
        assert!(!staging.join("dxc.exe").exists());
        // The licence texts, verbatim.
        for (staged, text) in [
            ("DXC-LICENSE-MS.txt", "fixture terms one"),
            ("DXC-LICENSE-LLVM.txt", "fixture terms two"),
            ("DXC-LICENCE-MIT.txt", "fixture terms three"),
        ] {
            assert_eq!(std::fs::read_to_string(staging.join(staged)).expect(staged), text);
        }
        // The manifest's compiler choice.
        assert_eq!(manifest["compiler"], "dxc");
        assert_eq!(manifest["source"], "regia_dxc_dir");
        let names: Vec<&str> = manifest["files"]
            .as_array()
            .expect("files")
            .iter()
            .filter_map(|f| f["name"].as_str())
            .collect();
        assert_eq!(names, PAIR);
        assert_eq!(
            manifest["licenses"],
            json!([
                "DXC-LICENCE-MIT.txt",
                "DXC-LICENSE-LLVM.txt",
                "DXC-LICENSE-MS.txt"
            ])
        );
        // The notices keep the crate table and gain one row per file.
        let notices = std::fs::read_to_string(staging.join("THIRD_PARTY_NOTICES.md")).expect("notices");
        assert!(
            notices.starts_with("# Third-party notices\n\n| crate rows |\n"),
            "{notices}"
        );
        assert!(notices.contains(NOTICES_HEADING), "{notices}");
        for name in PAIR {
            let row = notices
                .lines()
                .find(|line| line.starts_with(&format!("| {name} |")))
                .unwrap_or_else(|| panic!("no {name} row: {notices}"));
            assert!(row.contains("DXC-LICENSE-MS.txt"), "{row}");
        }
        // A flat folder with the pair and its licence works the same.
        let flat = unique_temp_dir("dxc-flat");
        for name in PAIR {
            std::fs::copy(root.join("bin/x64").join(name), flat.join(name)).expect("copy");
        }
        write_atomic(&flat.join("LICENSE-MS.txt"), b"flat terms").expect("licence");
        let flat_staging = self::staging("dxc-flat-staging");
        let manifest = Resolution::resolve(false, Some(&flat), false)
            .expect("resolve")
            .apply(&flat_staging)
            .expect("stage");
        assert_eq!(manifest["licenses"], json!(["DXC-LICENSE-MS.txt"]));
        for dir in [root, staging, flat, flat_staging] {
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }

    #[test]
    fn package_windows_warns_without_dxc() {
        let staging = staging("dxc-none");
        let empty = unique_temp_dir("dxc-empty");
        for env_dir in [None, Some(empty.as_path())] {
            let resolution = Resolution::resolve(false, env_dir, false).expect("a missing pair is no error");
            let Resolution::Skip { warning, .. } = &resolution else {
                panic!("{resolution:?}");
            };
            let warning = warning.as_deref().expect("a warning");
            assert!(warning.starts_with("dxc_pair_missing:"), "{warning}");
            // The exact fix: where to get the release and which variable to set.
            assert!(warning.contains(RELEASES_URL), "{warning}");
            assert!(warning.contains("set REGIA_DXC_DIR"), "{warning}");
            assert!(
                !warning.contains("cannot compile every engine shader"),
                "stale FXC failure claim: {warning}"
            );
            assert!(warning.contains("ADR-14544"), "{warning}");
            let manifest = resolution.apply(&staging).expect("apply");
            assert_eq!(manifest["compiler"], "fxc");
            assert_eq!(manifest["source"], Value::Null);
            assert_eq!(manifest["files"], json!([]));
        }
        for name in PAIR {
            assert!(!staging.join(name).exists(), "{name}");
        }
        let notices = std::fs::read_to_string(staging.join("THIRD_PARTY_NOTICES.md")).expect("notices");
        assert!(!notices.contains(NOTICES_HEADING), "{notices}");
        // Opting out is quiet.
        let Resolution::Skip { warning, reason } = Resolution::resolve(true, None, false).expect("opt out")
        else {
            panic!("opt-out bundles nothing");
        };
        assert_eq!((warning, reason.as_str()), (None, "REGIA_PACKAGE_DXC=0"));
        for dir in [staging, empty] {
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }

    #[test]
    fn an_explicit_dxc_dir_must_hold_an_x64_pair_with_its_licence() {
        let root = release("dxc-bad");
        let bin = root.join("bin/x64");
        // Relative path.
        let error = Resolution::resolve(false, Some(Path::new("dxc")), false).expect_err("relative");
        assert!(error.to_string().starts_with("dxc_package_invalid"), "{error}");
        // Half a pair is an error when the user named the folder.
        std::fs::remove_file(bin.join("dxil.dll")).expect("remove signer");
        let error = Resolution::resolve(false, Some(&root), false).expect_err("half a pair");
        assert!(error.to_string().contains("has no dxil.dll"), "{error}");
        // An arm64 image is refused.
        write_atomic(&bin.join("dxil.dll"), &pe(0xaa64, b"arm64")).expect("arm64");
        let error = Resolution::resolve(false, Some(&root), false).expect_err("arm64");
        assert!(error.to_string().contains("not an x64 PE image"), "{error}");
        write_atomic(&bin.join("dxil.dll"), b"MZ").expect("truncated");
        assert!(Resolution::resolve(false, Some(&root), false).is_err());
        // No licence text: never shipped bare.
        write_atomic(&bin.join("dxil.dll"), &pe(0x8664, b"signer")).expect("restore");
        for file in ["LICENSE-MS.txt", "LICENSE-LLVM.txt", "LICENCE-MIT.txt"] {
            std::fs::remove_file(root.join(file)).expect("remove licence");
        }
        let error = Resolution::resolve(false, Some(&root), false).expect_err("no licence");
        assert!(error.to_string().contains("no licence text"), "{error}");
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn the_lookup_prefers_the_env_dir_then_the_sdk_and_names_what_is_missing() {
        let env = Path::new("/dxc");
        let candidates = candidate_dirs(Some(env), true);
        assert_eq!(candidates.len(), 4);
        assert_eq!(candidates[0], (env.to_path_buf(), PairSource::EnvDir));
        assert_eq!(candidates[1], (env.join("bin").join("x64"), PairSource::EnvDir));
        assert_eq!(candidates[2].1, PairSource::WindowsSdk);
        assert!(candidate_dirs(None, false).is_empty());
        let sdk = PathBuf::from(SDK_REDIST_DIRS[0]);
        let files = [
            sdk.join("dxcompiler.dll"),
            sdk.join("dxil.dll"),
            env.join("dxcompiler.dll"),
        ];
        let lookup = find_pair(&candidates, |path| files.iter().any(|f| f == path));
        assert_eq!(
            lookup,
            PairLookup::Found {
                dir: sdk,
                source: PairSource::WindowsSdk
            }
        );
        let lookup = find_pair(&candidates, |path| path == env.join("dxcompiler.dll"));
        assert_eq!(
            lookup,
            PairLookup::Incomplete {
                dir: env.to_path_buf(),
                source: PairSource::EnvDir,
                missing: "dxil.dll"
            }
        );
        assert!(
            matches!(find_pair(&candidates, |_| false), PairLookup::Missing { searched } if searched.len() == 4)
        );
    }

    #[test]
    fn the_sdk_pair_ships_the_newest_kit_licence_texts() {
        let kit = unique_temp_dir("dxc-kit");
        let redist = kit.join("Redist").join("D3D").join("x64");
        std::fs::create_dir_all(&redist).expect("kit");
        write_atomic(&redist.join("dxcompiler.dll"), &pe(0x8664, b"sdk compiler")).expect("compiler");
        write_atomic(&redist.join("dxil.dll"), &pe(0x8664, b"sdk signer")).expect("signer");
        for (version, text) in [("10.0.9200.0", "old"), ("10.0.26100.0", "new")] {
            let dir = kit.join("Licenses").join(version);
            std::fs::create_dir_all(&dir).expect("licences");
            write_atomic(&dir.join("sdk_license.rtf"), text.as_bytes()).expect("licence");
            write_atomic(&dir.join("sdk_third_party_notices.rtf"), text.as_bytes()).expect("notices");
        }
        let plan = Plan::new(redist, PairSource::WindowsSdk).expect("plan");
        let staging = staging("dxc-kit-staging");
        let manifest = plan.stage(&staging).expect("stage");
        assert_eq!(manifest["source"], "windows_sdk");
        assert_eq!(
            manifest["licenses"],
            json!(["DXC-sdk_license.rtf", "DXC-sdk_third_party_notices.rtf"])
        );
        assert_eq!(
            std::fs::read_to_string(staging.join("DXC-sdk_license.rtf")).expect("licence"),
            "new"
        );
        // An SDK pair without its licence texts is never shipped bare: no plan.
        std::fs::remove_dir_all(kit.join("Licenses")).expect("remove licences");
        let error = Plan::new(kit.join("Redist").join("D3D").join("x64"), PairSource::WindowsSdk)
            .expect_err("no licence");
        assert!(error.to_string().contains("no licence text"), "{error}");
        for dir in [kit, staging] {
            std::fs::remove_dir_all(dir).expect("cleanup");
        }
    }
}
