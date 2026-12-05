// SPDX-License-Identifier: MPL-2.0
//! CT-27 (ADR-8699): chunk size budgets are one per-project policy in `Regia.toml`
//! (`[content.budgets]`, per target and per chunk) that `regia assets chunks --budget`, the cook
//! and the package resolve the same way, with command-line flags as explicit overrides. Disk
//! measurements are bound to the current manifest, build id and target; cooked bytes are never
//! labelled as resident memory; unchanged artifacts give an empty contributor diff.

use std::path::{Path, PathBuf};

use anyhow::Result;
use regia_asset::content::Delivery;
use regia_asset::{AssetId, AssetManifest, ManifestEntry, cooked_cache_dir, cooked_file_name};
use regia_asset_pipeline::chunk_budgets::{
    BudgetOverrides, BudgetPolicy, CODE_OVER, CODE_OVERFLOW, CODE_STALE, CODE_UNMEASURED, Evidence,
    EvidenceBinding, LimitSource, Measurement, ScopeLimits, evaluate,
};
use serde_json::Value;
// The commands are binary-private; compile their actual modules in this integration target
// rather than publishing a new library API solely for tests.
#[macro_use]
#[path = "../src/json_out.rs"]
pub mod json_out;
#[path = "../src/android/mod.rs"]
pub mod android;
#[path = "../src/commands/mod.rs"]
pub mod commands;
#[path = "../src/manifest.rs"]
pub mod manifest;
#[cfg(all(windows, test))]
#[path = "../src/owner_only.rs"]
pub mod owner_only;
#[path = "../src/process.rs"]
pub mod process;

use commands::{assets_budget, content};

const RULES: &str = "[cook.chunks.arena]\ninclude = [\"levels/arena/**\"]\ndelivery = \"on_demand\"\n";

fn atomic_write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    let tmp = path.with_extension("tmp-write");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

struct Fixture {
    root: PathBuf,
    cache: PathBuf,
    ids: [AssetId; 2],
}

impl Fixture {
    /// A two-chunk project (`base` with a menu texture, on-demand `arena` with a level mesh)
    /// with `budgets` appended to its `Regia.toml`.
    fn new(tag: &str, budgets: &str) -> Result<Self> {
        let root = regia_test_utils::unique_temp_dir(tag);
        let cache = cooked_cache_dir(&root, "linux");
        std::fs::create_dir_all(&cache)?;
        let ids = [AssetId::new_random(), AssetId::new_random()];
        let mut manifest = AssetManifest::default();
        for (id, path) in ids
            .iter()
            .zip(["assets/ui/menu.png", "assets/levels/arena/a.glb"])
        {
            atomic_write(&cache.join(cooked_file_name(*id)), path.repeat(100))?;
            manifest.entries.push(ManifestEntry {
                path: path.into(),
                id: *id,
                type_path: "regia_asset::CookedData".into(),
            });
        }
        manifest.write_to_cache(&cache)?;
        let f = Self { root, cache, ids };
        f.set_budgets(budgets)?;
        Ok(f)
    }

    fn set_budgets(&self, budgets: &str) -> Result<()> {
        atomic_write(
            &self.root.join(manifest::MANIFEST_FILE),
            format!(
                "[project]\nname = \"T\"\nid = \"com.example.t\"\nversion = \"1.2.0\"\nbuild_number = 7\n\
                 {RULES}{budgets}"
            ),
        )
    }

    fn pak_dir(&self) -> PathBuf {
        self.root.join("build/paks/linux")
    }

    /// The cook's pack step (it enforces the policy before reporting success).
    fn pack(&self) -> Result<Vec<PathBuf>> {
        content::pack_project_chunks(&self.root, &self.cache, &self.pak_dir(), "linux", true, false)
    }

    fn pak_len(&self, chunk: &str) -> Result<u64> {
        Ok(std::fs::metadata(self.pak_dir().join(format!("{chunk}.fpak")))?.len())
    }

    fn args(&self) -> content::AssetsChunksArgs {
        content::AssetsChunksArgs {
            project: self.root.clone(),
            platform: Some("linux".into()),
            json: true,
            budget: true,
            ..Default::default()
        }
    }

    /// `regia assets chunks --budget --json` with `edit` applied to the arguments.
    fn gate(&self, edit: impl FnOnce(&mut content::AssetsChunksArgs)) -> Result<(Value, Option<String>)> {
        let mut args = self.args();
        edit(&mut args);
        let (text, failure) = assets_budget::gate(&args)?;
        Ok((serde_json::from_str(&text)?, failure))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn row<'a>(report: &'a Value, chunk: &str) -> &'a Value {
    report["chunks"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == chunk))
        .unwrap_or(&Value::Null)
}

const LAYERED: &str = "[content.budgets]\nmeasure = \"cooked\"\nmax_size = 1000\nmax_total = 5000\n\
                       chunks = { arena = 900 }\n\
                       [content.budgets.targets.android]\nmax_size = 800\nmax_total = 4000\n\
                       chunks = { arena = 700 }\n\
                       [content.budgets.targets.windows]\nmax_size = 600\n";

#[test]
fn project_target_chunk_and_cli_precedence_is_one_resolver() -> Result<()> {
    let policy = BudgetPolicy::from_manifest_toml(LAYERED)?;
    let names = vec!["base".to_owned(), "arena".to_owned()];
    let none = BudgetOverrides::default();
    let src = |target: &str, chunk: &str, o: &BudgetOverrides| {
        policy
            .resolve(target, &names, o)
            .chunks
            .get(chunk)
            .map(|l| (l.bytes, l.source))
    };
    // No target table: project, then the chunk's own limit.
    assert_eq!(src("linux", "base", &none), Some((1000, LimitSource::Project)));
    assert_eq!(src("linux", "arena", &none), Some((900, LimitSource::Chunk)));
    // A target table beats the project; a target + chunk limit beats both.
    assert_eq!(src("android", "base", &none), Some((800, LimitSource::Target)));
    assert_eq!(
        src("android", "arena", &none),
        Some((700, LimitSource::TargetChunk))
    );
    // A per-chunk limit is more specific than a target-wide one.
    assert_eq!(src("windows", "arena", &none), Some((900, LimitSource::Chunk)));
    assert_eq!(src("windows", "base", &none), Some((600, LimitSource::Target)));
    // An explicit --max-size wins over every layer, for every chunk.
    let cli = BudgetOverrides {
        max_size: Some(123),
        ..BudgetOverrides::default()
    };
    assert_eq!(src("android", "arena", &cli), Some((123, LimitSource::Cli)));
    assert_eq!(
        policy.resolve("android", &names, &none).total.map(|l| l.bytes),
        Some(4000)
    );
    assert_eq!(
        policy.resolve("linux", &names, &none).total.map(|l| l.bytes),
        Some(5000)
    );

    // The CLI gate reports the same limits and sources from the project's Regia.toml.
    let f = Fixture::new("budget-precedence", LAYERED)?;
    let (report, _) = f.gate(|_| {})?;
    assert_eq!(report["measure"], "cooked");
    assert_eq!(report["measure_source"], "project");
    assert_eq!(row(&report, "base")["limit"]["source"], "project");
    assert_eq!(row(&report, "arena")["limit"]["bytes"], 900);
    assert_eq!(row(&report, "arena")["limit"]["source"], "chunk");
    assert_eq!(report["total"]["limit"]["source"], "project");
    let (report, _) = f.gate(|a| {
        a.max_size = Some("2K".into());
        a.max_total = Some("3K".into());
    })?;
    assert_eq!(row(&report, "arena")["limit"]["bytes"], 2048);
    assert_eq!(row(&report, "arena")["limit"]["source"], "cli");
    assert_eq!(report["total"]["limit"]["source"], "cli");
    // A chunk the policy names but the build lacks is reported, not silently dropped.
    f.set_budgets(&LAYERED.replace("arena = 900", "arena = 900, arenna = 1"))?;
    let (report, _) = f.gate(|_| {})?;
    assert_eq!(report["unknown_chunks"], serde_json::json!(["arenna"]));
    // A misspelled key is an error, not a silently disabled budget.
    f.set_budgets("[content.budgets]\nmax_sizes = 1\n")?;
    let err = f.gate(|_| {}).err().map(|e| format!("{e:#}")).unwrap_or_default();
    assert!(err.starts_with("content_budget_policy"), "{err}");
    Ok(())
}

#[test]
fn exact_boundary_bytes_pass_and_one_byte_over_fails() -> Result<()> {
    let f = Fixture::new("budget-boundary", "")?;
    f.pack()?;
    let arena = f.pak_len("arena")?;
    let base = f.pak_len("base")?;
    // Per chunk: exactly the pak's length passes, one byte less fails.
    f.set_budgets(&format!("[content.budgets]\nchunks = {{ arena = {arena} }}\n"))?;
    let (report, failure) = f.gate(|_| {})?;
    assert!(failure.is_none(), "{report}");
    assert_eq!(row(&report, "arena")["evidence"], "fresh");
    f.set_budgets(&format!(
        "[content.budgets]\nchunks = {{ arena = {} }}\n",
        arena - 1
    ))?;
    let (report, failure) = f.gate(|_| {})?;
    assert!(
        failure.as_deref().is_some_and(|m| m.starts_with(CODE_OVER)),
        "{failure:?}"
    );
    assert_eq!(row(&report, "arena")["code"], CODE_OVER);
    assert_eq!(report["over_budget"], serde_json::json!(["arena"]));
    // Total: the exact sum passes, one byte less fails.
    f.set_budgets(&format!("[content.budgets]\nmax_total = {}\n", arena + base))?;
    assert!(f.gate(|_| {})?.1.is_none());
    f.set_budgets(&format!("[content.budgets]\nmax_total = {}\n", arena + base - 1))?;
    let (report, failure) = f.gate(|_| {})?;
    assert!(failure.is_some());
    assert_eq!(report["total"]["over"], true);
    // The cook enforces the same policy before it reports success.
    f.set_budgets(&format!(
        "[content.budgets]\nchunks = {{ arena = {} }}\n",
        arena - 1
    ))?;
    let err = f.pack().err().map(|e| format!("{e:#}")).unwrap_or_default();
    assert!(err.starts_with(CODE_OVER) && err.contains("cook"), "{err}");
    f.set_budgets(&format!("[content.budgets]\nchunks = {{ arena = {arena} }}\n"))?;
    f.pack()?;
    // And the package's staging check.
    content::enforce_project_budgets(&f.root, "linux")?;
    Ok(())
}

#[test]
fn an_existing_but_stale_pak_fails_strict_measurement() -> Result<()> {
    let f = Fixture::new("budget-stale", "[content.budgets]\nmax_size = \"1GiB\"\n")?;
    f.pack()?;
    assert!(f.gate(|_| {})?.1.is_none());
    let pak = f.pak_dir().join("arena.fpak");
    let mut bytes = std::fs::read(&pak)?;
    // Same length, other bytes: only the BLAKE3 tells.
    if let Some(last) = bytes.last_mut() {
        *last ^= 0xff;
    }
    atomic_write(&pak, &bytes)?;
    let (report, failure) = f.gate(|_| {})?;
    assert!(
        failure.as_deref().is_some_and(|m| m.starts_with(CODE_STALE)),
        "{failure:?}"
    );
    assert_eq!(row(&report, "arena")["evidence"], "stale");
    assert_eq!(row(&report, "arena")["evidence_detail"], "hash");
    assert_eq!(row(&report, "base")["evidence"], "fresh");
    let err = content::enforce_project_budgets(&f.root, "linux")
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
    assert!(err.starts_with(CODE_STALE) && err.contains("package"), "{err}");
    // Another length.
    bytes.push(0);
    atomic_write(&pak, &bytes)?;
    let (report, _) = f.gate(|_| {})?;
    assert_eq!(row(&report, "arena")["evidence_detail"], "size");
    // A new cook (another asset manifest, so another build id) leaves every old pak stale.
    f.pack()?;
    let mut manifest = AssetManifest::read_from_cache(&f.cache)?.unwrap_or_default();
    let extra = AssetId::new_random();
    atomic_write(&f.cache.join(cooked_file_name(extra)), "extra".repeat(10))?;
    manifest.entries.push(ManifestEntry {
        path: "assets/ui/extra.png".into(),
        id: extra,
        type_path: "regia_asset::CookedData".into(),
    });
    manifest.write_to_cache(&f.cache)?;
    let (report, failure) = f.gate(|_| {})?;
    assert!(failure.is_some());
    assert_eq!(row(&report, "arena")["evidence_detail"], "build_id");
    let cook = report["evidence"]["cook_hash"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let packed = report["evidence"]["manifest_build_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(cook.len() == 12 && !packed.ends_with(&cook), "{cook} {packed}");
    assert!(report["evidence"]["manifest_hash"].is_string());
    Ok(())
}

#[test]
fn a_missing_measurement_remains_an_error() -> Result<()> {
    let f = Fixture::new("budget-missing", "[content.budgets]\nmax_size = \"1GiB\"\n")?;
    // No pack yet: no pak to measure, never a silent zero.
    let (report, failure) = f.gate(|_| {})?;
    assert!(
        failure.as_deref().is_some_and(|m| m.starts_with(CODE_UNMEASURED)),
        "{failure:?}"
    );
    assert_eq!(row(&report, "arena")["evidence"], "missing");
    assert!(row(&report, "arena")["bytes"].is_null());
    assert_eq!(report["total"]["complete"], false);
    // Even with no limit at all, a disk measurement of a missing pak fails.
    f.set_budgets("")?;
    let (_, failure) = f.gate(|_| {})?;
    assert!(failure.as_deref().is_some_and(|m| m.starts_with(CODE_UNMEASURED)));
    Ok(())
}

#[test]
fn sums_saturate_safely_and_report_overflow() -> Result<()> {
    // TOML integers stop at i64::MAX, so the u64::MAX limit is built in code.
    let policy = BudgetPolicy {
        project: ScopeLimits {
            max_total: Some(u64::MAX),
            ..ScopeLimits::default()
        },
        ..BudgetPolicy::default()
    };
    let names = vec!["a".to_owned(), "b".to_owned()];
    let budget = policy.resolve("linux", &names, &BudgetOverrides::default());
    let m = |chunk: &str, bytes| Measurement {
        chunk: chunk.into(),
        delivery: Delivery::Install,
        bytes: Some(bytes),
        evidence: Evidence::Fresh,
    };
    let e = evaluate(
        budget,
        vec![m("a", u64::MAX), m("b", 1)],
        None,
        EvidenceBinding::default(),
        Vec::new(),
    );
    assert_eq!(e.total.bytes, u64::MAX);
    assert!(e.total.overflow);
    // Even a u64::MAX total limit fails an overflowed sum.
    assert!(e.total.over);
    let codes: Vec<&str> = e.problems().iter().map(|p| p.code).collect();
    assert_eq!(codes, [CODE_OVERFLOW]);
    assert_eq!(e.to_json()["total"]["overflow"], true);
    assert!(e.to_text().contains("overflow"));
    Ok(())
}

#[test]
fn decompressed_size_is_never_labelled_rss_or_vram() -> Result<()> {
    let f = Fixture::new("budget-labels", "[content.budgets]\nmax_size = \"1GiB\"\n")?;
    // `--measure memory` (the old name) measures decompressed cooked bytes and says so.
    let (report, failure) = f.gate(|a| a.measure = Some(assets_budget::Measure::Cooked))?;
    assert!(failure.is_none());
    let label = report["measure"].as_str().unwrap_or_default();
    assert_eq!(label, "cooked");
    for word in ["memory", "rss", "vram", "resident"] {
        assert!(!label.contains(word), "{label}");
    }
    let description = report["measure_description"].as_str().unwrap_or_default();
    assert!(
        description.starts_with("decompressed cooked bytes"),
        "{description}"
    );
    assert!(
        description.contains("not a resident-memory or VRAM estimate"),
        "{description}"
    );
    assert_eq!(report["size_map_measure"], "cooked");
    let mut args = f.args();
    args.json = false;
    args.measure = Some(assets_budget::Measure::Cooked);
    let (text, _) = assets_budget::gate(&args)?;
    assert!(
        text.contains("[cooked]") && !text.contains("memory bytes"),
        "{text}"
    );
    Ok(())
}

#[test]
fn unchanged_artifacts_yield_an_empty_contributor_diff() -> Result<()> {
    let f = Fixture::new(
        "budget-diff",
        "[content.budgets]\nmeasure = \"cooked\"\nmax_size = \"1GiB\"\n",
    )?;
    let (before, _) = f.gate(|_| {})?;
    let baseline = f.root.join("baseline.json");
    atomic_write(&baseline, serde_json::to_vec(&before)?)?;
    let (report, failure) = f.gate(|a| a.baseline = Some(baseline.clone()))?;
    assert!(failure.is_none());
    assert_eq!(report["contributor_diff"]["changed"], 0);
    assert_eq!(report["contributor_diff"]["contributors"], serde_json::json!([]));
    // One asset grows: it is the one contributor listed, with both sizes.
    atomic_write(
        &f.cache.join(cooked_file_name(f.ids[1])),
        "assets/levels/arena/a.glb".repeat(101),
    )?;
    let (report, _) = f.gate(|a| a.baseline = Some(baseline.clone()))?;
    assert_eq!(report["contributor_diff"]["changed"], 1);
    let c = &report["contributor_diff"]["contributors"][0];
    assert_eq!(c["chunk"], "arena");
    assert_eq!(c["path"], "assets/levels/arena/a.glb");
    assert_eq!(c["delta"], "25");
    assert_eq!(report["contributor_diff"]["grown_bytes"], 25);
    // A baseline of another measure is not comparable.
    let err = f
        .gate(|a| {
            a.baseline = Some(baseline.clone());
            a.measure = Some(assets_budget::Measure::Disk);
        })
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
    assert!(err.starts_with("content_budget_baseline"), "{err}");
    Ok(())
}
