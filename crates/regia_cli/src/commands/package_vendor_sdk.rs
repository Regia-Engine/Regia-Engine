// SPDX-License-Identifier: MPL-2.0
//! The shared vendor SDK path of `regia package` (ADR-10122): what the DLSS (`REGIA_PACKAGE_DLSS`,
//! ADR-4758) and XeSS (`REGIA_PACKAGE_XESS`, ADR-7820) opt-ins have in common.
//!
//! A vendor runtime is copied beside the executable with its bytes unchanged, the SDK's own licence
//! files are copied beside it and appended verbatim to the package's `THIRD_PARTY_NOTICES.md`, and
//! `build_info.json` records the runtime's file name, version, size and BLAKE3 hash under
//! `vendor_sdks`. An SDK directory without its licence file is refused with
//! `vendor_sdk_licence_missing`. No SDK bytes or licence text are embedded in this module.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The error code of an SDK directory without its licence file (or with an empty one).
pub(super) const LICENCE_MISSING: &str = "vendor_sdk_licence_missing";

/// The notices file every package ships (`copy_notices`).
const NOTICES_FILE: &str = "THIRD_PARTY_NOTICES.md";

/// One vendor runtime and the licence files that go with it, validated before the cook and build.
/// Creating it copies nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VendorSdk {
    /// The vendor's code in `build_info.json` and the agent protocol (`dlss`, `xess`).
    pub(super) vendor: &'static str,
    /// The heading of the vendor's section in the package notices.
    pub(super) title: &'static str,
    /// The environment variable that opted in (named in the notices).
    pub(super) opt_in: &'static str,
    /// The runtime library inside the SDK (canonical path).
    pub(super) runtime: PathBuf,
    /// `(source, name in the package)` of each licence or notice file, in notice order.
    pub(super) licences: Vec<(PathBuf, &'static str)>,
}

/// What [`VendorSdk::stage`] put into a package: the `build_info.json` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VendorRecord {
    /// `dlss` or `xess`.
    pub(super) vendor: &'static str,
    /// The runtime's file name beside the executable.
    pub(super) file: String,
    /// The runtime's version (file name suffix or PE file version), `unknown` when it has none.
    pub(super) version: String,
    /// The runtime's size in bytes.
    pub(super) bytes: u64,
    /// The runtime's BLAKE3 hash (lowercase hex).
    pub(super) blake3: String,
    /// The staged licence and notice files, in notice order.
    pub(super) licence_files: Vec<&'static str>,
}

impl VendorRecord {
    /// The `build_info.json` `vendor_sdks` row.
    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "vendor": self.vendor,
            "file": self.file,
            "version": self.version,
            "bytes": self.bytes,
            "blake3": self.blake3,
            "licence_files": self.licence_files,
        })
    }
}

/// `sdk/<file>` when it is a nonempty file, else `vendor_sdk_licence_missing` naming the SDK.
pub(super) fn require_licence(vendor: &str, sdk: &Path, file: &str) -> Result<PathBuf> {
    let path = sdk.join(file);
    match std::fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => Ok(path),
        Ok(_) => bail!(
            "{LICENCE_MISSING}: {vendor}: {} is empty or not a file; the package ships the SDK's licence \
             text verbatim and refuses an SDK without it",
            path.display()
        ),
        Err(_) => bail!(
            "{LICENCE_MISSING}: {vendor}: the SDK at {} has no {file}; the package ships the SDK's licence \
             text verbatim and refuses an SDK without it",
            sdk.display()
        ),
    }
}

impl VendorSdk {
    /// Copies the runtime beside the executable and the licence files, bytes unchanged (the vendor's
    /// signature stays valid), appends the licence texts to the package notices, and returns the
    /// `build_info.json` row. `error` prefixes IO failures (`dlss_package_invalid`, ...).
    pub(super) fn stage(&self, staging: &Path, error: &str) -> Result<VendorRecord> {
        let file = self
            .runtime
            .file_name()
            .and_then(|name| name.to_str())
            .with_context(|| format!("{error}: the runtime has no UTF-8 file name"))?
            .to_owned();
        // `fs::copy` keeps the bytes and the file's permissions; the hash is of the staged copy.
        let destination = staging.join(&file);
        std::fs::copy(&self.runtime, &destination)
            .with_context(|| format!("{error}: staging {}", destination.display()))?;
        let bytes = std::fs::read(&destination)
            .with_context(|| format!("{error}: reading {}", destination.display()))?;
        let mut texts = Vec::with_capacity(self.licences.len());
        for (source, name) in &self.licences {
            let destination = staging.join(name);
            std::fs::copy(source, &destination)
                .with_context(|| format!("{error}: staging {}", destination.display()))?;
            let text = std::fs::read(&destination)
                .with_context(|| format!("{error}: reading {}", destination.display()))?;
            texts.push((*name, text));
        }
        let record = VendorRecord {
            vendor: self.vendor,
            version: runtime_version(&file, &bytes).unwrap_or_else(|| "unknown".to_owned()),
            bytes: bytes.len() as u64,
            blake3: blake3::hash(&bytes).to_hex().to_string(),
            licence_files: self.licences.iter().map(|(_, name)| *name).collect(),
            file,
        };
        let notices = staging.join(NOTICES_FILE);
        let mut out = std::fs::read(&notices).unwrap_or_default();
        out.extend_from_slice(self.notice_section(&record, &texts).as_bytes());
        std::fs::write(&notices, out).with_context(|| format!("{error}: writing {}", notices.display()))?;
        Ok(record)
    }

    /// The package-notices section: what ships, then each licence file verbatim in a fence longer
    /// than any backtick run in it.
    fn notice_section(&self, record: &VendorRecord, texts: &[(&str, Vec<u8>)]) -> String {
        let mut out = format!(
            "\n\n## {} (vendor SDK runtime, `{}=1`)\n\nThis package ships `{}` (version {}, {} bytes, BLAKE3 \
             `{}`) unmodified from the vendor's SDK, under the vendor's licence below. The same texts ship \
             beside the executable as {}.\n",
            self.title,
            self.opt_in,
            record.file,
            record.version,
            record.bytes,
            record.blake3,
            record
                .licence_files
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(" and "),
        );
        for (name, text) in texts {
            let text = String::from_utf8_lossy(text);
            let fence = "`".repeat(longest_backtick_run(&text).max(2) + 1);
            out.push_str(&format!("\n### {name}\n\n{fence}text\n{}", text));
            if !text.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&fence);
            out.push('\n');
        }
        out
    }
}

fn longest_backtick_run(text: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

/// The version of a vendor runtime: the numeric suffix of a versioned Linux name
/// (`libnvidia-ngx-dlss.so.310.9.16`), else the file version of a Windows PE image.
pub(super) fn runtime_version(file_name: &str, bytes: &[u8]) -> Option<String> {
    if let Some((_, suffix)) = file_name.split_once(".so.")
        && !suffix.is_empty()
        && suffix
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(suffix.to_owned());
    }
    if file_name.to_ascii_lowercase().ends_with(".dll") {
        pe_file_version(bytes)
    } else {
        None
    }
}

/// The file version of a Windows PE image: the first `VS_FIXEDFILEINFO` (signature `0xFEEF04BD`,
/// structure version 1.0, then `dwFileVersionMS` and `dwFileVersionLS`) as `a.b.c`, or `a.b.c.d`
/// when the fourth part is not zero. Microsoft documents the structure in the Win32 version
/// information reference (`VS_FIXEDFILEINFO`); `regia_dlss`'s build script reads the SDK version the
/// same way.
pub(super) fn pe_file_version(bytes: &[u8]) -> Option<String> {
    let mut needle = [0u8; 8];
    needle[..4].copy_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
    needle[4..].copy_from_slice(&0x0001_0000_u32.to_le_bytes());
    let at = bytes.windows(needle.len()).position(|window| window == needle)?;
    let word = |offset: usize| {
        bytes
            .get(at + offset..at + offset + 4)
            .and_then(|b| <[u8; 4]>::try_from(b).ok())
            .map(u32::from_le_bytes)
    };
    let (ms, ls) = (word(8)?, word(12)?);
    let parts = [ms >> 16, ms & 0xffff, ls >> 16, ls & 0xffff];
    Some(if parts[3] == 0 {
        format!("{}.{}.{}", parts[0], parts[1], parts[2])
    } else {
        format!("{}.{}.{}.{}", parts[0], parts[1], parts[2], parts[3])
    })
}

/// The publisher's release steps for the vendors a package ships (O-08, ADR-10122), printed once per
/// package: `None` when it ships none.
pub(super) fn owner_reminder(vendors: &[&str]) -> Option<String> {
    if vendors.is_empty() {
        return None;
    }
    Some(format!(
        "vendor SDK reminder (O-08): this package ships vendor runtimes ({}). Redistribution was approved by \
         the owner; any pre-commercial-release notification a vendor's licence asks for is an owner step at \
         release time. This command sends nothing.",
        vendors.join(", ")
    ))
}

/// Adds the `vendor_sdks` rows to `build_info.json`'s extra fields. A package without a vendor
/// runtime keeps its `build_info.json` unchanged (no key).
pub(super) fn insert_records(
    extra: &mut serde_json::Map<String, serde_json::Value>,
    records: &[VendorRecord],
) {
    if records.is_empty() {
        return;
    }
    extra.insert(
        "vendor_sdks".into(),
        serde_json::Value::Array(records.iter().map(VendorRecord::to_json).collect()),
    );
}

/// The Cargo feature of the game's direct `regia` dependency that links each vendor binding
/// (`regia/dlss`, `regia/xess`), or nothing (with a warning) when the game's package has no direct
/// `regia` dependency: such a binary keeps reporting `sdk_not_bundled` until it enables the binding
/// itself.
pub(super) fn binding_features(game_manifest: Option<&str>, vendors: &[&str]) -> Vec<String> {
    if vendors.is_empty() {
        return Vec::new();
    }
    let direct = game_manifest
        .and_then(|text| toml::from_str::<toml::Value>(text).ok())
        .is_some_and(|doc| {
            doc.get("dependencies")
                .and_then(|deps| deps.get("regia"))
                .is_some()
        });
    if !direct {
        tracing::warn!(
            "the game's package has no direct `regia` dependency: enable the vendor bindings ({}) through \
             your own features, or the packaged game reports sdk_not_bundled",
            vendors.join(", ")
        );
        return Vec::new();
    }
    vendors.iter().map(|vendor| format!("regia/{vendor}")).collect()
}

/// A PE-like blob with one `VS_FIXEDFILEINFO` holding `version` (test fixtures).
#[cfg(test)]
pub(super) fn fake_dll(version: [u16; 4]) -> Vec<u8> {
    let mut bytes = b"MZ fixture runtime ".to_vec();
    bytes.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
    bytes.extend_from_slice(&0x0001_0000_u32.to_le_bytes());
    let ms = (u32::from(version[0]) << 16) | u32::from(version[1]);
    let ls = (u32::from(version[2]) << 16) | u32::from(version[3]);
    bytes.extend_from_slice(&ms.to_le_bytes());
    bytes.extend_from_slice(&ls.to_le_bytes());
    bytes.extend_from_slice(b" tail");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_test_utils::{unique_temp_dir, write_atomic};

    #[test]
    fn vendor_runtime_versions_come_from_the_name_or_the_pe_resource() {
        assert_eq!(
            runtime_version("libnvidia-ngx-dlss.so.310.9.16", b"elf").as_deref(),
            Some("310.9.16")
        );
        assert_eq!(
            runtime_version("nvngx_dlss.dll", &fake_dll([310, 9, 16, 0])).as_deref(),
            Some("310.9.16")
        );
        assert_eq!(
            runtime_version("libxess.dll", &fake_dll([3, 0, 2, 7])).as_deref(),
            Some("3.0.2.7")
        );
        assert_eq!(runtime_version("libxess.dll", b"MZ no resource"), None);
        assert_eq!(runtime_version("libnvidia-ngx-dlss.so.txt", b"x"), None);
    }

    #[test]
    fn the_licence_check_names_the_code_and_the_sdk() {
        let sdk = unique_temp_dir("vendor-sdk-licence");
        let error = require_licence("dlss", &sdk, "LICENSE.txt").expect_err("no licence");
        assert!(error.to_string().starts_with(LICENCE_MISSING), "{error}");
        write_atomic(&sdk.join("LICENSE.txt"), b"").expect("empty licence");
        let error = require_licence("dlss", &sdk, "LICENSE.txt").expect_err("empty licence");
        assert!(error.to_string().starts_with(LICENCE_MISSING), "{error}");
        write_atomic(&sdk.join("LICENSE.txt"), b"terms").expect("licence");
        assert_eq!(
            require_licence("dlss", &sdk, "LICENSE.txt").expect("licence"),
            sdk.join("LICENSE.txt")
        );
        std::fs::remove_dir_all(sdk).expect("remove fixture");
    }

    #[test]
    fn notices_fence_survives_backticks_in_the_licence() {
        let root = unique_temp_dir("vendor-sdk-fence");
        let runtime = root.join("libxess.dll");
        write_atomic(&runtime, &fake_dll([3, 0, 2, 0])).expect("runtime");
        let licence = root.join("LICENSE.txt");
        write_atomic(&licence, b"terms with ``` and ```` inside").expect("licence");
        let staging = root.join("staging");
        std::fs::create_dir_all(&staging).expect("staging");
        let sdk = VendorSdk {
            vendor: "xess",
            title: "XeSS Super Resolution",
            opt_in: "REGIA_PACKAGE_XESS",
            runtime,
            licences: vec![(licence, "INTEL-XESS-LICENSE.txt")],
        };
        sdk.stage(&staging, "xess_package_invalid").expect("stage");
        let notices = std::fs::read_to_string(staging.join(NOTICES_FILE)).expect("notices");
        assert!(
            notices.contains("\n`````text\nterms with ``` and ```` inside\n`````\n"),
            "{notices}"
        );
        std::fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn the_owner_reminder_lists_every_vendor_once() {
        assert_eq!(owner_reminder(&[]), None);
        let reminder = owner_reminder(&["dlss", "xess"]).expect("reminder");
        assert!(reminder.contains("(dlss, xess)"), "{reminder}");
        assert!(reminder.contains("O-08"), "{reminder}");
        assert!(reminder.contains("sends nothing"), "{reminder}");
    }

    #[test]
    fn binding_features_need_a_direct_regia_dependency() {
        let game = "[package]\nname = \"g\"\n[dependencies]\nregia = { path = \"../regia\" }\n";
        assert_eq!(
            binding_features(Some(game), &["dlss", "xess"]),
            ["regia/dlss", "regia/xess"]
        );
        assert!(binding_features(Some(game), &[]).is_empty());
        let indirect = "[package]\nname = \"g\"\n[dependencies]\nmy_engine = \"1\"\n";
        assert!(binding_features(Some(indirect), &["dlss"]).is_empty());
        assert!(binding_features(None, &["dlss"]).is_empty());
    }

    /// The SDK layouts the two opt-ins read, with fake runtimes: DLSS `lib/<platform>/{rel,dev}`
    /// (Windows DLL and versioned Linux library), XeSS `bin/` with its other features' DLLs.
    struct FakeSdks {
        root: PathBuf,
        dlss: PathBuf,
        dlss_notices: PathBuf,
        xess: PathBuf,
    }

    fn fake_sdks(name: &str) -> FakeSdks {
        let root = unique_temp_dir(name);
        let dlss = root.join("dlss-sdk");
        for (platform, file, bytes) in [
            ("Windows_x86_64", "nvngx_dlss.dll", fake_dll([310, 9, 16, 0])),
            (
                "Linux_x86_64",
                "libnvidia-ngx-dlss.so.310.9.16",
                b"ELF dlss rel".to_vec(),
            ),
        ] {
            for flavor in ["rel", "dev"] {
                let dir = dlss.join("lib").join(platform).join(flavor);
                std::fs::create_dir_all(&dir).expect("DLSS fixture directory");
                let bytes = if flavor == "rel" {
                    bytes.clone()
                } else {
                    b"dev runtime".to_vec()
                };
                write_atomic(&dir.join(file), &bytes).expect("DLSS runtime fixture");
                write_atomic(&dir.join("nvngx_dlssg.dll"), b"do not stage").expect("other feature");
            }
        }
        write_atomic(&dlss.join("LICENSE.txt"), b"fixture DLSS SDK licence\n").expect("DLSS licence");
        let dlss_notices = root.join("dlss-runtime-notices.txt");
        write_atomic(&dlss_notices, b"fixture DLSS runtime notices").expect("DLSS notices");
        let xess = root.join("xess-sdk");
        std::fs::create_dir_all(xess.join("bin")).expect("XeSS fixture directory");
        write_atomic(&xess.join("bin/libxess.dll"), &fake_dll([3, 0, 2, 0])).expect("XeSS runtime");
        for other in ["libxess_fg.dll", "libxell.dll", "libxess_dx11.dll"] {
            write_atomic(&xess.join("bin").join(other), b"do not stage").expect("other XeSS feature");
        }
        write_atomic(&xess.join("LICENSE.txt"), b"fixture XeSS licence\n").expect("XeSS licence");
        write_atomic(&xess.join("third-party-programs.txt"), b"fixture XeSS programs\n")
            .expect("XeSS programs");
        FakeSdks {
            root,
            dlss,
            dlss_notices,
            xess,
        }
    }

    /// ADR-10122 acceptance: for each package platform layout, the opted-in runtimes land beside the
    /// executable byte for byte, the SDKs' own licence texts land beside them and verbatim in the
    /// package notices (after the engine's), and `build_info.json` records each runtime's name,
    /// version, size and hash. Nothing else from the SDKs is staged.
    #[test]
    fn package_copies_vendor_sdk_runtime_and_notice() {
        use super::super::{Platform, package_dlss, package_xess, stage_vendor_sdks};
        let sdks = fake_sdks("vendor-sdk-package");
        let mut layouts = vec![(Platform::Windows, "nvngx_dlss.dll", "310.9.16", true)];
        if std::env::consts::ARCH == "x86_64" {
            layouts.push((
                Platform::Linux,
                "libnvidia-ngx-dlss.so.310.9.16",
                "310.9.16",
                false,
            ));
        }
        for (platform, dlss_file, dlss_version, with_xess) in layouts {
            let staging = sdks.root.join(format!("staging-{platform:?}"));
            std::fs::create_dir_all(&staging).expect("staging");
            write_atomic(&staging.join(NOTICES_FILE), b"# Engine notices\n").expect("engine notices");
            let dlss = package_dlss::Plan::new(&sdks.dlss, &sdks.dlss_notices, platform).expect("DLSS plan");
            let xess = with_xess.then(|| package_xess::Plan::new(&sdks.xess, platform).expect("XeSS plan"));
            let records = stage_vendor_sdks(&staging, Some(&dlss), xess.as_ref()).expect("stage");

            let rel = sdks.dlss.join("lib").join(match platform {
                Platform::Windows => "Windows_x86_64",
                _ => "Linux_x86_64",
            });
            let dlss_bytes = std::fs::read(rel.join("rel").join(dlss_file)).expect("SDK runtime");
            assert_eq!(
                std::fs::read(staging.join(dlss_file)).expect("staged DLSS"),
                dlss_bytes
            );
            assert_eq!(
                std::fs::read(staging.join("NVIDIA-DLSS-LICENSE.txt")).expect("DLSS licence"),
                b"fixture DLSS SDK licence\n"
            );
            for other in [
                "nvngx_dlssg.dll",
                "libxess_fg.dll",
                "libxell.dll",
                "libxess_dx11.dll",
            ] {
                assert!(!staging.join(other).exists(), "{other} was staged");
            }
            let notices = std::fs::read_to_string(staging.join(NOTICES_FILE)).expect("notices");
            assert!(notices.starts_with("# Engine notices\n"), "{notices}");
            assert!(notices.contains("## NVIDIA DLSS Super Resolution"), "{notices}");
            assert!(
                notices.contains("\n```text\nfixture DLSS SDK licence\n```\n"),
                "{notices}"
            );
            assert!(notices.contains("fixture DLSS runtime notices"), "{notices}");

            let mut expected = vec![VendorRecord {
                vendor: "dlss",
                file: dlss_file.to_owned(),
                version: dlss_version.to_owned(),
                bytes: dlss_bytes.len() as u64,
                blake3: blake3::hash(&dlss_bytes).to_hex().to_string(),
                licence_files: vec!["NVIDIA-DLSS-LICENSE.txt", "NVIDIA-DLSS-THIRD-PARTY-NOTICES.txt"],
            }];
            if with_xess {
                let xess_bytes = std::fs::read(sdks.xess.join("bin/libxess.dll")).expect("SDK runtime");
                assert_eq!(
                    std::fs::read(staging.join("libxess.dll")).expect("staged XeSS"),
                    xess_bytes
                );
                assert!(notices.contains("## Intel XeSS Super Resolution"), "{notices}");
                assert!(
                    notices.contains("\n```text\nfixture XeSS licence\n```\n"),
                    "{notices}"
                );
                assert!(
                    notices.contains("\n```text\nfixture XeSS programs\n```\n"),
                    "{notices}"
                );
                expected.push(VendorRecord {
                    vendor: "xess",
                    file: "libxess.dll".to_owned(),
                    version: "3.0.2".to_owned(),
                    bytes: xess_bytes.len() as u64,
                    blake3: blake3::hash(&xess_bytes).to_hex().to_string(),
                    licence_files: vec!["INTEL-XESS-LICENSE.txt", "INTEL-XESS-THIRD-PARTY-PROGRAMS.txt"],
                });
            }
            assert_eq!(records, expected);
            let mut extra = serde_json::Map::new();
            insert_records(&mut extra, &records);
            let rows = extra["vendor_sdks"].as_array().expect("vendor_sdks rows");
            assert_eq!(rows.len(), expected.len());
            assert_eq!(rows[0]["file"], dlss_file);
            assert_eq!(rows[0]["version"], dlss_version);
            assert_eq!(rows[0]["blake3"], expected[0].blake3.as_str());
        }
        let mut extra = serde_json::Map::new();
        insert_records(&mut extra, &[]);
        assert!(
            extra.is_empty(),
            "a package without vendor runtimes keeps build_info.json as it was"
        );
        std::fs::remove_dir_all(sdks.root).expect("remove fixture");
    }

    /// ADR-10122 acceptance: an SDK directory without its licence file (or with an empty one) is
    /// refused with `vendor_sdk_licence_missing` by both opt-ins, in every platform layout, before
    /// anything is staged.
    #[test]
    fn package_refuses_sdk_without_licence() {
        use super::super::{Platform, package_dlss, package_xess};
        let sdks = fake_sdks("vendor-sdk-no-licence");
        let mut dlss_platforms = vec![Platform::Windows];
        if std::env::consts::ARCH == "x86_64" {
            dlss_platforms.push(Platform::Linux);
        }
        for empty in [false, true] {
            for licence in [sdks.dlss.join("LICENSE.txt"), sdks.xess.join("LICENSE.txt")] {
                if empty {
                    write_atomic(&licence, b"").expect("empty licence");
                } else {
                    std::fs::remove_file(&licence).expect("remove licence");
                }
            }
            for &platform in &dlss_platforms {
                let error = package_dlss::Plan::new(&sdks.dlss, &sdks.dlss_notices, platform)
                    .err()
                    .expect("DLSS without a licence");
                assert!(error.to_string().starts_with(LICENCE_MISSING), "{error}");
            }
            let error = package_xess::Plan::new(&sdks.xess, Platform::Windows)
                .err()
                .expect("XeSS without a licence");
            assert!(error.to_string().starts_with(LICENCE_MISSING), "{error}");
        }
        // XeSS's third-party-programs file is part of its licence notice.
        write_atomic(&sdks.xess.join("LICENSE.txt"), b"terms").expect("restore licence");
        std::fs::remove_file(sdks.xess.join("third-party-programs.txt")).expect("remove programs");
        let error = package_xess::Plan::new(&sdks.xess, Platform::Windows)
            .err()
            .expect("XeSS without its programs file");
        assert!(error.to_string().starts_with(LICENCE_MISSING), "{error}");
        std::fs::remove_dir_all(sdks.root).expect("remove fixture");
    }
}
