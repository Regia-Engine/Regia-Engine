// SPDX-License-Identifier: MPL-2.0
//! `check-exports`: dynamic-symbol budget and shipping-boundary developer-symbol guard for the
//! engine dylibs, `regia_dylib` and `regia_dylib_platform` (ADR-015, ADR-16623, ADR-16806,
//! `docs/06` § 5). The budget applies to each library, since the PE limit is per DLL.
//!
//! Warn at 50,000, fail at 60,000 (the Windows PE export table hard-caps at 65,535 exports).
//! ELF and PE binaries are parsed directly with `goblin`, so no external binary-inspection tool is
//! needed for them. ELF artifacts are checked for dynamic exports, static symbols and unstripped
//! debug sections; PE artifacts for the export table and debug sections. Mach-O `.dylib` artifacts
//! are read through `nm -D --defined-only` and only their defined dynamic symbols are checked.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

/// Print a warning once the dynamic-symbol count reaches this.
pub const WARN_AT: u64 = 50_000;
/// Fail once the count reaches this. The Windows DLL format itself stops at 65,535.
pub const FAIL_AT: u64 = 60_000;

/// The engine dylibs `check-exports` builds and counts. One `cargo build -p regia_dylib` makes both.
pub const ENGINE_DYLIBS: &[&str] = &["regia_dylib", "regia_dylib_platform"];

/// Workspace crates that are development- or tool-only and must never appear in a shipping engine
/// library artifact.
pub const FORBIDDEN_DEV_CRATES: &[&str] = &[
    "regia_agent",
    "regia_agent_content",
    "regia_agent_core",
    "regia_agent_play",
    "regia_agent_render",
    "regia_agent_sim",
    "regia_agent_world",
    "regia_editor",
    "regia_asset_pipeline",
    "regia_cli",
    "regia_test_utils",
    "regia_templates",
    "xtask",
];

/// Substring markers identifying developer-only modules or private test/internal symbols that must
/// not cross the shipping artifact boundary.
pub const FORBIDDEN_PRIVATE_MARKERS: &[&str] = &[
    "functional_tests",
    "dev_assets",
    "dcc_feed",
    "__regia_private_",
    "regia_dev_only_",
];

/// Cargo arguments used to build the shipping-boundary `regia_dylib` artifact (`--release` avoids
/// dev-profile `share-generics` symbol inflation; `--no-default-features` excludes dev-only
/// `agent` and `functional-tests` features).
pub const SHIPPING_BUILD_ARGS: &[&str] = &[
    "build",
    "-p",
    "regia_dylib",
    "--release",
    "--no-default-features",
    "--features",
    "client,ui,quick,procgen",
    "--message-format=json",
];

/// What CI should do with a measured dynamic-symbol count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Under the warning line.
    Ok,
    /// At or above [`WARN_AT`] and below [`FAIL_AT`].
    Warn,
    /// At or above [`FAIL_AT`].
    Fail,
}

/// One developer or private symbol finding at the shipping artifact boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolFinding {
    /// Symbol or section name that tripped the guard.
    pub symbol: String,
    /// Rule identifier (`dev_crate_symbol`, `private_symbol`, `unstripped_debug_section`).
    pub rule: &'static str,
    /// Table or binary region where the finding appeared (`dynsym`, `symtab`, `pe_export`,
    /// `macho_dynsym`, `section`).
    pub source: &'static str,
}

/// Full inspection result for a library artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactInspection {
    /// Count of defined dynamic symbols (ELF `.dynsym`, PE export table, or Mach-O `nm`).
    pub dynamic_symbol_count: u64,
    /// Budget classification for [`Self::dynamic_symbol_count`].
    pub verdict: Verdict,
    /// Developer-only, private-symbol, or unstripped-debug findings.
    pub findings: Vec<SymbolFinding>,
    /// Whether the artifact retained a static `.symtab` table.
    pub has_symtab: bool,
    /// Whether the artifact retained unstripped `.debug_*` sections.
    pub has_debug_sections: bool,
}

impl ArtifactInspection {
    /// True when the dynamic-symbol count is below [`FAIL_AT`] and no developer/private symbol
    /// finding was reported.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.verdict != Verdict::Fail && self.findings.is_empty()
    }
}

/// Classify `count`.
#[must_use]
pub fn verdict(count: u64) -> Verdict {
    if count >= FAIL_AT {
        Verdict::Fail
    } else if count >= WARN_AT {
        Verdict::Warn
    } else {
        Verdict::Ok
    }
}

/// Return the cargo argument list used to build the shipping-boundary `regia_dylib`.
#[must_use]
pub fn shipping_build_args() -> &'static [&'static str] {
    SHIPPING_BUILD_ARGS
}

/// Pull the dynamic-library path of target `krate` out of `cargo build --message-format=json` stdout.
#[must_use]
pub fn dylib_from_cargo_json(text: &str, krate: &str) -> Option<PathBuf> {
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("reason").and_then(|r| r.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let name = value.pointer("/target/name").and_then(|n| n.as_str());
        if name != Some(krate) {
            continue;
        }
        let filenames = value.get("filenames").and_then(|f| f.as_array())?;
        for filename in filenames {
            let Some(path) = filename.as_str() else { continue };
            if path.ends_with(".so") || path.ends_with(".dll") || path.ends_with(".dylib") {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

/// Count defined dynamic symbols in `nm -D --defined-only` output.
#[must_use]
pub fn count_nm_defined(stdout: &str) -> u64 {
    stdout.lines().filter(|line| !line.trim().is_empty()).count() as u64
}

/// Read the "N number of functions" line from `dumpbin /exports`.
pub fn count_dumpbin_exports(stdout: &str) -> Result<u64> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_suffix("number of functions") {
            let n: u64 = rest
                .trim()
                .parse()
                .with_context(|| format!("dumpbin function count in {trimmed:?}"))?;
            return Ok(n);
        }
    }
    bail!("dumpbin output has no 'number of functions' line")
}

/// Check one raw (possibly mangled) symbol name against the developer-crate and private-symbol
/// rules.
#[must_use]
pub fn classify_private_symbol(raw_name: &str, source: &'static str) -> Option<SymbolFinding> {
    if raw_name.is_empty() {
        return None;
    }
    for dev_crate in FORBIDDEN_DEV_CRATES {
        if symbol_references_crate(raw_name, dev_crate) {
            return Some(SymbolFinding {
                symbol: raw_name.to_owned(),
                rule: "dev_crate_symbol",
                source,
            });
        }
    }
    for marker in FORBIDDEN_PRIVATE_MARKERS {
        if raw_name.contains(marker) {
            return Some(SymbolFinding {
                symbol: raw_name.to_owned(),
                rule: "private_symbol",
                source,
            });
        }
    }
    None
}

/// Match `crate_name` as a distinct Rust path segment in plain, legacy (`_ZN`), or v0 (`_R`)
/// mangled symbols so partial prefix collisions are avoided.
fn symbol_references_crate(raw_name: &str, crate_name: &str) -> bool {
    // Plain or demangled path segment: `regia_agent::...` or exact symbol `regia_agent`.
    if raw_name == crate_name
        || raw_name.starts_with(&format!("{crate_name}::"))
        || raw_name.contains(&format!("::{crate_name}::"))
        || raw_name.contains(&format!("<{crate_name}::"))
    {
        return true;
    }
    // Length-prefixed identifier used by both legacy (`_ZN11regia_agent...`) and v0
    // (`..._11regia_agent...` / `C11regia_agent...`) Rust symbol mangling.
    // The prefix fixes where the identifier ends, so whatever follows it needs no check.
    let len_prefixed = format!("{}{}", crate_name.len(), crate_name);
    let bytes = raw_name.as_bytes();
    let mut start = 0;
    while let Some(pos) = raw_name[start..].find(&len_prefixed) {
        let abs = start + pos;
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_digit();
        if before_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Inspect raw ELF or PE binary bytes for dynamic-symbol count, developer/private symbols, and
/// unstripped debug sections.
pub fn inspect_artifact_bytes(bytes: &[u8]) -> Result<ArtifactInspection> {
    if bytes.starts_with(b"\x7fELF") {
        return inspect_elf(bytes);
    }
    if bytes.starts_with(b"MZ") {
        return inspect_pe(bytes);
    }
    bail!("unsupported binary format (expected ELF or PE)")
}

fn inspect_elf(bytes: &[u8]) -> Result<ArtifactInspection> {
    let elf = goblin::elf::Elf::parse(bytes).context("parsing ELF artifact")?;
    let mut dynamic_symbol_count = 0_u64;
    let mut findings = Vec::new();

    if !elf.dynsyms.is_empty() {
        for sym in &elf.dynsyms {
            if sym.is_import() || sym.st_shndx == 0 {
                continue;
            }
            dynamic_symbol_count += 1;
            if let Some(name) = elf.dynstrtab.get_at(sym.st_name)
                && let Some(finding) = classify_private_symbol(name, "dynsym")
            {
                findings.push(finding);
            }
        }
    } else if let Some(sh) = elf
        .section_headers
        .iter()
        .find(|s| s.sh_type == goblin::elf::section_header::SHT_DYNSYM)
    {
        // ELF objects without a PT_DYNAMIC program header still expose dynamic exports through
        // their SHT_DYNSYM section and linked string table.
        let ctx = goblin::container::Ctx::new(
            if elf.is_64 {
                goblin::container::Container::Big
            } else {
                goblin::container::Container::Little
            },
            if elf.little_endian {
                goblin::container::Endian::Little
            } else {
                goblin::container::Endian::Big
            },
        );
        // A section without an entry size holds no countable symbols.
        let count = sh.sh_size.checked_div(sh.sh_entsize).unwrap_or(0) as usize;
        let dynsyms = goblin::elf::Symtab::parse(bytes, sh.sh_offset as usize, count, ctx)
            .context("parsing ELF SHT_DYNSYM section")?;
        let str_sh = elf
            .section_headers
            .get(sh.sh_link as usize)
            .context("ELF SHT_DYNSYM sh_link out of range")?;
        let dynstrtab =
            goblin::strtab::Strtab::parse(bytes, str_sh.sh_offset as usize, str_sh.sh_size as usize, 0)
                .context("parsing ELF .dynstr section")?;
        for sym in &dynsyms {
            if sym.is_import() || sym.st_shndx == 0 {
                continue;
            }
            dynamic_symbol_count += 1;
            if let Some(name) = dynstrtab.get_at(sym.st_name)
                && let Some(finding) = classify_private_symbol(name, "dynsym")
            {
                findings.push(finding);
            }
        }
    }

    let has_symtab = !elf.syms.is_empty();
    for sym in &elf.syms {
        if sym.is_import() || sym.st_shndx == 0 {
            continue;
        }
        if let Some(name) = elf.strtab.get_at(sym.st_name)
            && let Some(finding) = classify_private_symbol(name, "symtab")
        {
            findings.push(finding);
        }
    }

    let mut has_debug_sections = false;
    for sh in &elf.section_headers {
        if let Some(name) = elf.shdr_strtab.get_at(sh.sh_name)
            && name.starts_with(".debug_")
        {
            has_debug_sections = true;
            findings.push(SymbolFinding {
                symbol: name.to_owned(),
                rule: "unstripped_debug_section",
                source: "section",
            });
        }
    }

    Ok(ArtifactInspection {
        dynamic_symbol_count,
        verdict: verdict(dynamic_symbol_count),
        findings,
        has_symtab,
        has_debug_sections,
    })
}

fn inspect_pe(bytes: &[u8]) -> Result<ArtifactInspection> {
    let pe = goblin::pe::PE::parse(bytes).context("parsing PE artifact")?;
    let dynamic_symbol_count = pe.exports.len() as u64;
    let mut findings = Vec::new();

    for export in &pe.exports {
        if let Some(name) = export.name
            && let Some(finding) = classify_private_symbol(name, "pe_export")
        {
            findings.push(finding);
        }
    }

    let mut has_debug_sections = false;
    for section in &pe.sections {
        if let Ok(name) = section.name()
            && name.starts_with(".debug_")
        {
            has_debug_sections = true;
            findings.push(SymbolFinding {
                symbol: name.to_owned(),
                rule: "unstripped_debug_section",
                source: "section",
            });
        }
    }

    Ok(ArtifactInspection {
        dynamic_symbol_count,
        verdict: verdict(dynamic_symbol_count),
        findings,
        has_symtab: false,
        has_debug_sections,
    })
}

fn inspect_macho_via_nm(lib: &Path) -> Result<ArtifactInspection> {
    let output = Command::new("nm")
        .args(["-D", "--defined-only"])
        .arg(lib)
        .output()
        .context("running nm -D --defined-only (binutils)")?;
    if !output.status.success() {
        bail!("nm failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let dynamic_symbol_count = count_nm_defined(&stdout);
    let mut findings = Vec::new();
    for line in stdout.lines() {
        let Some(name) = line.split_whitespace().last() else {
            continue;
        };
        if let Some(finding) = classify_private_symbol(name, "macho_dynsym") {
            findings.push(finding);
        }
    }
    Ok(ArtifactInspection {
        dynamic_symbol_count,
        verdict: verdict(dynamic_symbol_count),
        findings,
        has_symtab: false,
        has_debug_sections: false,
    })
}

/// Each of [`ENGINE_DYLIBS`] with its path in cargo's JSON output. An engine dylib cargo did not
/// report is an error, so a library that dropped out of the build cannot pass uncounted.
pub fn engine_dylibs_from_cargo_json(text: &str) -> Result<Vec<(&'static str, PathBuf)>> {
    ENGINE_DYLIBS
        .iter()
        .map(|krate| {
            dylib_from_cargo_json(text, krate)
                .map(|path| (*krate, path))
                .with_context(|| format!("cargo did not report a {krate} artifact"))
        })
        .collect()
}

/// Build the shipping-boundary `regia_dylib` and return each engine dylib's name and path.
pub fn build_dylibs(root: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
    let output = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(SHIPPING_BUILD_ARGS)
        .current_dir(root)
        .output()
        .context("starting shipping cargo build -p regia_dylib")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("cargo build -p regia_dylib failed\n{stderr}");
    }
    engine_dylibs_from_cargo_json(&stdout)
}

/// Inspect `lib` on disk for dynamic-symbol count and developer/private symbol leaks.
pub fn inspect_library(lib: &Path) -> Result<ArtifactInspection> {
    let bytes = fs::read(lib).with_context(|| format!("reading {}", lib.display()))?;
    if bytes.starts_with(b"\x7fELF") || bytes.starts_with(b"MZ") {
        inspect_artifact_bytes(&bytes)
    } else {
        inspect_macho_via_nm(lib)
    }
}

/// Count dynamic symbols in `lib`.
pub fn count_library(lib: &Path) -> Result<u64> {
    Ok(inspect_library(lib)?.dynamic_symbol_count)
}

/// Build (unless `lib` is set), inspect and print each library, and return the process exit code:
/// failure when any library is over the budget or carries a developer or private symbol.
pub fn run(root: &Path, lib: Option<&Path>) -> Result<std::process::ExitCode> {
    let libraries = match lib {
        Some(lib) => {
            let name = lib.file_name().map_or_else(
                || lib.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            vec![(name, lib.to_path_buf())]
        }
        None => build_dylibs(root)?
            .into_iter()
            .map(|(name, path)| (name.to_owned(), path))
            .collect(),
    };
    let mut passed = true;
    for (name, path) in &libraries {
        passed &= report(name, path, &inspect_library(path)?);
    }
    if !passed {
        return Ok(std::process::ExitCode::FAILURE);
    }
    println!("check-exports: ok (warn at {WARN_AT}, fail at {FAIL_AT}, per library)");
    Ok(std::process::ExitCode::SUCCESS)
}

/// Print what `inspection` found in library `name`; `true` when it passes (a warning passes).
fn report(name: &str, path: &Path, inspection: &ArtifactInspection) -> bool {
    let count = inspection.dynamic_symbol_count;
    println!("{name} dynamic symbols: {count} ({})", path.display());
    if !inspection.findings.is_empty() {
        eprintln!(
            "error: shipping artifact boundary rejected {} developer/private symbol finding(s) in {name}:",
            inspection.findings.len()
        );
        for finding in inspection.findings.iter().take(16) {
            eprintln!("  [{}] ({}) {}", finding.rule, finding.source, finding.symbol);
        }
        if inspection.findings.len() > 16 {
            eprintln!("  ... and {} more", inspection.findings.len() - 16);
        }
    }
    match inspection.verdict {
        Verdict::Ok => {}
        Verdict::Warn => {
            println!("::warning::{name} has {count} dynamic symbols (warn at {WARN_AT}, fail at {FAIL_AT})");
            eprintln!("warning: {name} has {count} dynamic symbols, warn line is {WARN_AT}");
        }
        Verdict::Fail => {
            eprintln!("error: {name} has {count} dynamic symbols, fail line is {FAIL_AT}");
        }
    }
    inspection.findings.is_empty() && inspection.verdict != Verdict::Fail
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_boundaries() {
        assert_eq!(verdict(0), Verdict::Ok);
        assert_eq!(verdict(WARN_AT - 1), Verdict::Ok);
        assert_eq!(verdict(WARN_AT), Verdict::Warn);
        assert_eq!(verdict(FAIL_AT - 1), Verdict::Warn);
        assert_eq!(verdict(FAIL_AT), Verdict::Fail);
        assert_eq!(verdict(65_535), Verdict::Fail);
    }

    #[test]
    fn nm_count_skips_blank_lines() {
        let text = "0000000000001110 T foo\n\n0000000000002220 T bar\n";
        assert_eq!(count_nm_defined(text), 2);
    }

    #[test]
    fn dumpbin_reads_function_count() {
        let text = "\
           34479 number of functions\n\
           34479 number of names\n";
        assert_eq!(count_dumpbin_exports(text).expect("function count"), 34_479);
    }

    #[test]
    fn cargo_json_picks_the_dylib() {
        let text = r#"{"reason":"compiler-artifact","target":{"name":"regia_dylib"},"filenames":["/t/deps/libregia_dylib.rlib","/t/debug/libregia_dylib.so"]}"#;
        let path = dylib_from_cargo_json(text, "regia_dylib").expect("dylib path");
        assert!(path.ends_with("libregia_dylib.so"));
    }

    #[test]
    fn cargo_json_needs_every_engine_dylib() {
        let engine = r#"{"reason":"compiler-artifact","target":{"name":"regia_dylib"},"filenames":["/t/libregia_dylib.so"]}"#;
        let platform = r#"{"reason":"compiler-artifact","target":{"name":"regia_dylib_platform"},"filenames":["/t/libregia_dylib_platform.so"]}"#;
        let both = engine_dylibs_from_cargo_json(&format!("{platform}\n{engine}\n")).expect("both");
        assert_eq!(
            both,
            [
                ("regia_dylib", PathBuf::from("/t/libregia_dylib.so")),
                (
                    "regia_dylib_platform",
                    PathBuf::from("/t/libregia_dylib_platform.so")
                ),
            ]
        );
        let missing = engine_dylibs_from_cargo_json(engine).expect_err("the platform dylib is missing");
        assert!(missing.to_string().contains("regia_dylib_platform"), "{missing}");
    }

    #[test]
    fn each_library_has_its_own_budget() {
        let inspection = |count: u64| ArtifactInspection {
            dynamic_symbol_count: count,
            verdict: verdict(count),
            findings: Vec::new(),
            has_symtab: false,
            has_debug_sections: false,
        };
        let path = Path::new("/t/lib.so");
        // Two libraries under the line pass even when their sum is over it.
        assert!(report("regia_dylib", path, &inspection(FAIL_AT - 1)));
        assert!(report("regia_dylib_platform", path, &inspection(FAIL_AT - 1)));
        assert!(!report("regia_dylib_platform", path, &inspection(FAIL_AT)));
    }

    #[test]
    fn crate_match_follows_the_mangled_length_prefix() {
        let hit = |name: &str| classify_private_symbol(name, "dynsym").map(|f| f.rule);
        // v0 writes a disambiguator (`s_`) between the crate name and a disambiguated crate-root item.
        assert_eq!(hit("_RNCCs1234_11regia_agents_0"), Some("dev_crate_symbol"));
        assert_eq!(hit("_RNvCs1234_11regia_agent4init"), Some("dev_crate_symbol"));
        assert_eq!(
            hit("_ZN11regia_agent4init17h0123456789abcdefE"),
            Some("dev_crate_symbol")
        );
        // A longer identifier with the same start carries another length prefix.
        assert_eq!(hit("_RNvCs1234_17regia_agent_proto4init"), None);
        assert_eq!(hit("_RNvCs1234_10regia_core4init"), None);
    }

    #[test]
    fn dumpbin_without_the_line_errors() {
        assert!(count_dumpbin_exports("no exports here").is_err());
    }
}

#[cfg(test)]
mod kib_project_dependency_hygiene {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::ExitCode;

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask sits directly under workspace root")
            .to_path_buf()
    }

    fn locked_versions_by_name(lock_text: &str) -> BTreeMap<String, Vec<String>> {
        let doc: toml::Value = toml::from_str(lock_text).expect("parse Cargo.lock");
        let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for pkg in doc
            .get("package")
            .and_then(toml::Value::as_array)
            .expect("Cargo.lock package array")
        {
            let name = pkg
                .get("name")
                .and_then(toml::Value::as_str)
                .expect("package name");
            let ver = pkg
                .get("version")
                .and_then(toml::Value::as_str)
                .expect("package version");
            by_name.entry(name.to_owned()).or_default().push(ver.to_owned());
        }
        by_name
    }

    fn parse_semver_triple(v: &str) -> (u64, u64, u64) {
        let core = v
            .trim_start_matches(['=', '^', '~', '>', '<'])
            .split(['-', '+'])
            .next()
            .unwrap_or("");
        let mut parts = core.split('.');
        let major = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
        let minor = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
        let patch = parts.next().and_then(|p| p.parse::<u64>().ok()).unwrap_or(0);
        (major, minor, patch)
    }

    /// Build a minimal ELF64 shared object containing a `.symtab` and optional `.debug_line`
    /// section to test unstripped developer-symbol detection.
    fn build_elf_with_symtab_and_debug(symtab_names: &[&str], include_debug_line: bool) -> Vec<u8> {
        let le16 = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
        let le32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
        let le64 = |v: &mut Vec<u8>, x: u64| v.extend_from_slice(&x.to_le_bytes());

        let mut strtab = vec![0_u8];
        let mut symtab = vec![0_u8; 24];
        for name in symtab_names {
            let off = strtab.len() as u32;
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
            le32(&mut symtab, off);
            symtab.push(0x12); // STB_GLOBAL | STT_FUNC
            symtab.push(0);
            le16(&mut symtab, 1); // section 1 (.text)
            le64(&mut symtab, 0x1000);
            le64(&mut symtab, 16);
        }

        let mut shstrtab = Vec::new();
        let mut sh_names = Vec::new();
        let mut section_list = vec!["", ".text", ".symtab", ".strtab", ".shstrtab"];
        if include_debug_line {
            section_list.push(".debug_line");
        }
        for s in &section_list {
            sh_names.push(shstrtab.len() as u32);
            shstrtab.extend_from_slice(s.as_bytes());
            shstrtab.push(0);
        }

        let mut file = vec![0_u8; 64];
        let text_off = file.len() as u64;
        file.extend_from_slice(&[0x90_u8; 32]);
        let sym_off = file.len() as u64;
        file.extend_from_slice(&symtab);
        let str_off = file.len() as u64;
        file.extend_from_slice(&strtab);
        let shstr_off = file.len() as u64;
        file.extend_from_slice(&shstrtab);
        let debug_off = file.len() as u64;
        if include_debug_line {
            file.extend_from_slice(&[0_u8; 16]);
        }
        while !file.len().is_multiple_of(8) {
            file.push(0);
        }
        let sh_off = file.len() as u64;

        let shdr = |out: &mut Vec<u8>,
                    name: u32,
                    kind: u32,
                    flags: u64,
                    addr: u64,
                    off: u64,
                    size: u64,
                    link: u32,
                    info: u32,
                    entsize: u64| {
            le32(out, name);
            le32(out, kind);
            le64(out, flags);
            le64(out, addr);
            le64(out, off);
            le64(out, size);
            le32(out, link);
            le32(out, info);
            le64(out, 8);
            le64(out, entsize);
        };

        shdr(&mut file, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        shdr(&mut file, sh_names[1], 1, 0x6, 0x1000, text_off, 32, 0, 0, 0);
        shdr(
            &mut file,
            sh_names[2],
            2,
            0,
            0,
            sym_off,
            symtab.len() as u64,
            3,
            1,
            24,
        );
        shdr(
            &mut file,
            sh_names[3],
            3,
            0,
            0,
            str_off,
            strtab.len() as u64,
            0,
            0,
            0,
        );
        shdr(
            &mut file,
            sh_names[4],
            3,
            0,
            0,
            shstr_off,
            shstrtab.len() as u64,
            0,
            0,
            0,
        );
        if include_debug_line {
            shdr(&mut file, sh_names[5], 1, 0, 0, debug_off, 16, 0, 0, 0);
        }

        let mut h = Vec::new();
        h.extend_from_slice(b"\x7fELF\x02\x01\x01\x00");
        h.extend_from_slice(&[0; 8]);
        le16(&mut h, 3); // ET_DYN
        le16(&mut h, 62); // EM_X86_64
        le32(&mut h, 1);
        le64(&mut h, 0);
        le64(&mut h, 0);
        le64(&mut h, sh_off);
        le32(&mut h, 0);
        le16(&mut h, 64);
        le16(&mut h, 56);
        le16(&mut h, 0);
        le16(&mut h, 64);
        le16(&mut h, section_list.len() as u16);
        le16(&mut h, 4); // .shstrtab index
        file[..64].copy_from_slice(&h);
        file
    }

    #[test]
    fn serde_manifest_and_lock_avoid_yanked_1_0_229() {
        let root = workspace_root();
        let manifest_text = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
        let manifest: toml::Value = toml::from_str(&manifest_text).expect("parse Cargo.toml");
        let serde_dep = manifest
            .get("workspace")
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get("serde"))
            .expect("workspace.dependencies.serde");
        let serde_req = serde_dep
            .as_str()
            .or_else(|| serde_dep.get("version").and_then(toml::Value::as_str))
            .expect("serde version requirement");
        assert_ne!(
            serde_req, "1.0.229",
            "Cargo.toml must not specify yanked serde 1.0.229"
        );
        assert!(
            parse_semver_triple(serde_req) >= (1, 0, 230),
            "Cargo.toml serde requirement `{serde_req}` must be >= 1.0.230"
        );

        let lock_text = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
        let locked = locked_versions_by_name(&lock_text);
        for name in ["serde", "serde_core", "serde_derive"] {
            let versions = locked
                .get(name)
                .unwrap_or_else(|| panic!("{name} missing from Cargo.lock"));
            for ver in versions {
                assert_ne!(ver, "1.0.229", "Cargo.lock must not lock yanked {name} 1.0.229");
                assert!(
                    parse_semver_triple(ver) >= (1, 0, 230),
                    "Cargo.lock {name} {ver} must be >= 1.0.230"
                );
            }
        }
    }

    #[test]
    fn deny_toml_has_no_nonexistent_advisory_ignores_or_stale_skips() {
        let root = workspace_root();
        let deny_text = fs::read_to_string(root.join("deny.toml")).expect("read deny.toml");
        let deny: toml::Value = toml::from_str(&deny_text).expect("parse deny.toml");
        let lock_text = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
        let locked = locked_versions_by_name(&lock_text);

        let removed_ids = [
            "RUSTSEC-2024-0436",
            "RUSTSEC-2026-0192",
            "RUSTSEC-2026-0370",
            "RUSTSEC-2026-0371",
            "RUSTSEC-2026-0372",
        ];
        let ignores = deny
            .get("advisories")
            .and_then(|v| v.get("ignore"))
            .and_then(toml::Value::as_array)
            .expect("deny.toml advisories.ignore array");
        for entry in ignores {
            let id = entry
                .as_str()
                .or_else(|| entry.get("id").and_then(toml::Value::as_str))
                .expect("advisory ignore id");
            assert!(
                !removed_ids.contains(&id),
                "stale nonexistent advisory ignore `{id}` must not remain in deny.toml"
            );
            let reason = entry
                .get("reason")
                .and_then(toml::Value::as_str)
                .expect("every advisory ignore needs a reason");
            assert!(
                !reason.trim().is_empty(),
                "advisory ignore `{id}` has empty reason"
            );
            let matches_locked = (reason.contains("quick-xml")
                && locked
                    .get("quick-xml")
                    .is_some_and(|v| v.iter().any(|s| s == "0.31.0")))
                || (reason.contains("zip")
                    && locked
                        .get("zip")
                        .is_some_and(|v| v.iter().any(|s| s.starts_with("8."))));
            assert!(
                matches_locked,
                "advisory ignore `{id}` does not match a locked crate version: {reason}"
            );
        }

        let skips = deny
            .get("bans")
            .and_then(|v| v.get("skip"))
            .and_then(toml::Value::as_array)
            .expect("deny.toml bans.skip array");
        for entry in skips {
            let spec = entry
                .get("crate")
                .and_then(toml::Value::as_str)
                .expect("bans.skip crate spec");
            let (name, ver) = spec
                .split_once('@')
                .unwrap_or_else(|| panic!("bans.skip `{spec}` must pin name@version"));
            let versions = locked
                .get(name)
                .unwrap_or_else(|| panic!("bans.skip `{spec}` not present in Cargo.lock"));
            assert!(
                versions.iter().any(|v| v == ver),
                "bans.skip `{spec}` version not in Cargo.lock ({versions:?})"
            );
            assert!(
                versions.len() > 1,
                "bans.skip `{spec}` is no longer a duplicate in Cargo.lock ({versions:?})"
            );
        }
    }

    #[test]
    fn chrono_and_exr_pulp_removed_from_lockfile() {
        let root = workspace_root();
        let manifest_text = fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
        let manifest: toml::Value = toml::from_str(&manifest_text).expect("parse Cargo.toml");
        let lock_text = fs::read_to_string(root.join("Cargo.lock")).expect("read Cargo.lock");
        let locked = locked_versions_by_name(&lock_text);

        assert!(
            !locked.contains_key("chrono"),
            "transitive unmaintained crate `chrono` must be removed from Cargo.lock: {:?}",
            locked.get("chrono")
        );
        assert!(
            !locked.contains_key("pulp"),
            "transitive crate `pulp` (exr -> pulp -> paste) must be removed from Cargo.lock: {:?}",
            locked.get("pulp")
        );

        let workspace_deps = manifest
            .get("workspace")
            .and_then(|v| v.get("dependencies"))
            .expect("workspace.dependencies");
        let rmcp = workspace_deps.get("rmcp").expect("workspace.dependencies.rmcp");
        assert_eq!(
            rmcp.get("default-features").and_then(toml::Value::as_bool),
            Some(false),
            "rmcp must set default-features = false so its optional chrono feature stays off"
        );

        // Coupled stack must remain unbumped.
        for (crate_name, expected) in [
            ("egui", "0.36.2"),
            ("wgpu", "30"),
            ("winit", "0.30.13"),
            ("glam", "0.33.12"),
            ("bevy_ecs", "=0.20.0"),
        ] {
            let entry = workspace_deps
                .get(crate_name)
                .unwrap_or_else(|| panic!("missing workspace dep {crate_name}"));
            let ver = entry
                .as_str()
                .or_else(|| entry.get("version").and_then(toml::Value::as_str))
                .expect("version string");
            assert_eq!(
                ver, expected,
                "coupled stack crate `{crate_name}` must not be bumped"
            );
        }
    }

    #[test]
    fn export_count_is_not_dropped_as_private_only() {
        let root = workspace_root();
        let manifest_path = root.join("xtask/public-export.toml");
        let Ok(manifest_text) = fs::read_to_string(&manifest_path) else {
            // The public tree has neither the manifest nor the deny list; the private tree has both.
            assert!(
                !root.join("CLEANROOM-DENY.txt").exists(),
                "xtask/public-export.toml cannot be read"
            );
            return;
        };
        let manifest =
            crate::public_export::parse_manifest(&manifest_text).expect("parse xtask/public-export.toml");
        assert!(
            !manifest
                .drop_jobs
                .iter()
                .any(|entry| entry == ".github/workflows/export-count.yml:linux"),
            "export-count.yml:linux must not be relocated to private-only via drop_jobs"
        );

        let workflow_text = fs::read_to_string(root.join(".github/workflows/export-count.yml"))
            .expect("read export-count.yml");
        let drop: Vec<&str> = manifest
            .drop_jobs
            .iter()
            .filter_map(|d| {
                d.strip_prefix(".github/workflows/export-count.yml")?
                    .strip_prefix(':')
            })
            .collect();
        let public = crate::public_export::public_workflow(&workflow_text, &manifest.hosted_runner, &drop);
        assert!(
            public.hosted.iter().any(|job| job == "linux"),
            "export-count linux job must survive public export on a GitHub-hosted runner: {:?}",
            public.hosted
        );
        let exported_yaml = public
            .text
            .expect("export-count.yml must remain present in public export");
        let non_hosted = crate::public_export::non_hosted_runners(&exported_yaml);
        assert!(
            non_hosted.is_empty(),
            "exported export-count.yml must use GitHub-hosted runners only: {non_hosted:?}"
        );
    }

    #[test]
    fn shipping_symbol_guard_rejects_injected_private_symbol_and_accepts_stripped_fixture() {
        use regia_framework::extension::objfile::synth;

        let root = workspace_root();
        let dir = regia_test_utils::unique_temp_dir("kib_exports_symbol_guard");
        let approved_elf_path = dir.join("approved_stripped.so");
        let injected_elf_path = dir.join("injected_private.so");
        let approved_pe_path = dir.join("approved_stripped.dll");
        let injected_pe_path = dir.join("injected_private.dll");

        let approved_elf = synth::elf64(
            &[
                ("regia_game_entry", b"\x01\x02\x03\x04"),
                (
                    "_ZN10regia_core4math3add17h0123456789abcdefE",
                    b"\x05\x06\x07\x08",
                ),
            ],
            &["libstd-0123abcd.so"],
        );
        let injected_elf = synth::elf64(
            &[
                ("regia_game_entry", b"\x01\x02\x03\x04"),
                (
                    "_ZN11regia_agent6server11AgentServer3new17h0123456789abcdefE",
                    b"\x09\x0a\x0b\x0c",
                ),
            ],
            &["libstd-0123abcd.so"],
        );
        let shift_pe_lfanew = |mut pe: Vec<u8>| -> Vec<u8> {
            // `synth::pe64` places the PE signature at 0x40; `goblin::pe::PE::parse` requires
            // `e_lfanew > 0x40`, so move the PE/COFF/optional/section headers (0x130 bytes) to
            // 0x80 inside the 0x200-byte header region without shifting section file offsets.
            let header_block = pe[0x40..0x170].to_vec();
            pe[0x40..0x80].fill(0);
            pe[0x80..0x1b0].copy_from_slice(&header_block);
            pe[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
            let opt = 0x80 + 4 + 20;
            pe[opt + 32..opt + 36].copy_from_slice(&0x1000_u32.to_le_bytes()); // SectionAlignment
            pe[opt + 36..opt + 40].copy_from_slice(&0x200_u32.to_le_bytes()); // FileAlignment
            pe[opt + 56..opt + 60].copy_from_slice(&0x2000_u32.to_le_bytes()); // SizeOfImage
            pe[opt + 60..opt + 64].copy_from_slice(&0x200_u32.to_le_bytes()); // SizeOfHeaders
            pe
        };
        let approved_pe = shift_pe_lfanew(synth::pe64(
            &[
                ("regia_game_entry", b"\x01\x02\x03\x04"),
                ("_RNvCs1234_10regia_core4init", b"\x05\x06\x07\x08"),
            ],
            &[],
        ));
        let injected_pe = shift_pe_lfanew(synth::pe64(
            &[
                ("regia_game_entry", b"\x01\x02\x03\x04"),
                ("__regia_private_dev_hook", b"\x09\x0a\x0b\x0c"),
            ],
            &[],
        ));

        fs::write(&approved_elf_path, &approved_elf).expect("write approved ELF");
        fs::write(&injected_elf_path, &injected_elf).expect("write injected ELF");
        fs::write(&approved_pe_path, &approved_pe).expect("write approved PE");
        fs::write(&injected_pe_path, &injected_pe).expect("write injected PE");

        let elf_ok = inspect_library(&approved_elf_path).expect("inspect approved ELF");
        assert_eq!(elf_ok.dynamic_symbol_count, 2);
        assert!(elf_ok.is_clean(), "{elf_ok:?}");
        assert!(!elf_ok.has_symtab);
        assert!(!elf_ok.has_debug_sections);
        assert_eq!(
            run(&root, Some(&approved_elf_path)).expect("run approved ELF"),
            ExitCode::SUCCESS
        );

        let elf_bad = inspect_library(&injected_elf_path).expect("inspect injected ELF");
        assert_eq!(elf_bad.dynamic_symbol_count, 2);
        assert!(!elf_bad.is_clean());
        assert!(
            elf_bad
                .findings
                .iter()
                .any(|f| f.rule == "dev_crate_symbol" && f.source == "dynsym"),
            "{elf_bad:?}"
        );
        assert_eq!(
            run(&root, Some(&injected_elf_path)).expect("run injected ELF"),
            ExitCode::FAILURE
        );

        let pe_ok = inspect_library(&approved_pe_path).expect("inspect approved PE");
        assert_eq!(pe_ok.dynamic_symbol_count, 2);
        assert!(pe_ok.is_clean(), "{pe_ok:?}");
        assert_eq!(
            run(&root, Some(&approved_pe_path)).expect("run approved PE"),
            ExitCode::SUCCESS
        );

        let pe_bad = inspect_library(&injected_pe_path).expect("inspect injected PE");
        assert!(!pe_bad.is_clean());
        assert!(
            pe_bad
                .findings
                .iter()
                .any(|f| f.rule == "private_symbol" && f.source == "pe_export"),
            "{pe_bad:?}"
        );
        assert_eq!(
            run(&root, Some(&injected_pe_path)).expect("run injected PE"),
            ExitCode::FAILURE
        );

        // Unstripped static `.symtab` dev symbol and `.debug_line` section also fail.
        let unstripped = build_elf_with_symtab_and_debug(
            &[
                "_RINvCs9syyNojDgZw_8smallvec10deallocateINtNtCs1C1lLj4PWSY_5alloc3vec3VecyEECs9DjoeTmoPme_11regia_agent",
            ],
            true,
        );
        let unstripped_report = inspect_artifact_bytes(&unstripped).expect("inspect unstripped ELF");
        assert!(unstripped_report.has_symtab);
        assert!(unstripped_report.has_debug_sections);
        assert!(
            unstripped_report
                .findings
                .iter()
                .any(|f| f.rule == "dev_crate_symbol" && f.source == "symtab"),
            "{unstripped_report:?}"
        );
        assert!(
            unstripped_report
                .findings
                .iter()
                .any(|f| f.rule == "unstripped_debug_section" && f.symbol == ".debug_line"),
            "{unstripped_report:?}"
        );

        // Shipping build args avoid dev share-generics and dev-only features.
        let args = shipping_build_args();
        assert!(args.contains(&"--release"));
        assert!(args.contains(&"--no-default-features"));
        assert!(
            !args
                .iter()
                .any(|a| a.contains("agent") || a.contains("functional-tests")),
            "shipping_build_args must exclude dev-only features: {args:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
