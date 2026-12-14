// SPDX-License-Identifier: MPL-2.0
//! ADR-10985: portable review of the real DXIL file cache, without a GPU or DXC.
//! The cache module is compiled directly; only its native-bytecode accessor has a stand-in.

extern crate alloc;

use regia_test_utils::temp::TempDir;
use std::sync::Mutex;

static CACHE_TEST: Mutex<()> = Mutex::new(());

// ADR-10985: these names match the D3D shader bytecode descriptor consumed by the vendor helper.
#[expect(non_snake_case, reason = "D3D field spelling in review adapter, ADR-10985")]
struct NativeShader {
    pShaderBytecode: *const u8,
    BytecodeLength: usize,
}

struct CompiledShader(Vec<u8>);

impl CompiledShader {
    fn create_native_shader(&self) -> NativeShader {
        NativeShader {
            pShaderBytecode: self.0.as_ptr(),
            BytecodeLength: self.0.len(),
        }
    }
}

// SAFETY: the imported bytecode helper borrows this test's live Vec-backed descriptor;
// the fixture never gives it a dangling pointer. All cache file I/O remains unchanged.
#[expect(
    unsafe_code,
    reason = "ADR-10985: unchanged vendor bytecode helper in a test-only adapter"
)]
#[path = "../../../vendor/wgpu-hal/src/dx12/regia_dxil_cache.rs"]
mod cache;

/// ADR-11044: every key names the adapter and its driver; the review fixtures use this one.
const ADAPTER: &str = "10de:2208 subsys 00000000 rev a1 driver 32.0.15.6094";

struct CacheDir(TempDir);

impl CacheDir {
    fn new() -> Self {
        let dir = TempDir::new("review-dxil-cache");
        cache::set_dxil_disk_cache_dir(Some(dir.path().to_path_buf()));
        Self(dir)
    }
}

impl Drop for CacheDir {
    fn drop(&mut self) {
        cache::set_dxil_disk_cache_dir(None);
    }
}

#[test]
fn cache_source_flags_target_entry_and_corruption_are_checked() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    assert_eq!(cache::dxil_disk_cache_dir().as_deref(), Some(dir.0.path()));
    let shader = CompiledShader(b"signed bytecode fixture".to_vec());
    let bytes = cache::bytecode(&shader);
    let entry = cache::Entry::new(ADAPTER, "dxc 1.8", "debug=false", "cs_6_0", "main", "source")
        .expect("cache enabled");
    entry.store(bytes);
    let before = cache::dxil_disk_cache_stats();
    assert_eq!(entry.load().as_deref(), Some(bytes));
    assert_eq!(cache::dxil_disk_cache_stats().hits, before.hits + 1);
    for parts in [
        ["dxc 1.9", "debug=false", "cs_6_0", "main", "source"],
        ["dxc 1.8", "debug=true", "cs_6_0", "main", "source"],
        ["dxc 1.8", "debug=false", "cs_6_1", "main", "source"],
        ["dxc 1.8", "debug=false", "cs_6_0", "other", "source"],
        ["dxc 1.8", "debug=false", "cs_6_0", "main", "changed source"],
    ] {
        assert!(
            cache::Entry::new(ADAPTER, parts[0], parts[1], parts[2], parts[3], parts[4])
                .expect("enabled")
                .load()
                .is_none(),
            "changed input must miss: {parts:?}"
        );
    }
    let file = std::fs::read_dir(dir.0.path())
        .expect("cache directory")
        .next()
        .expect("written entry")
        .expect("directory entry")
        .path();
    let mut data = std::fs::read(&file).expect("cache bytes");
    let last = data.last_mut().expect("nonempty bytecode");
    *last ^= 1;
    regia_test_utils::temp::write_atomic(&file, &data).expect("corrupt atomically");
    assert!(entry.load().is_none(), "checksum rejects changed bytecode");
    entry.store(bytes);
    assert_eq!(entry.load().as_deref(), Some(bytes));
    let good = std::fs::read(&file).expect("repaired entry");
    for cut in [0, 1, 16, 23, good.len() / 2, good.len() - 1] {
        regia_test_utils::temp::write_atomic(&file, &good[..cut]).expect("truncate atomically");
        assert!(entry.load().is_none(), "cut file of length {cut} must miss");
    }
    let mut wrong_key = good.clone();
    // Header: 16-byte magic, 8-byte key length, then the length-prefixed key.
    wrong_key[32] ^= 1;
    regia_test_utils::temp::write_atomic(&file, &wrong_key).expect("wrong key atomically");
    assert!(
        entry.load().is_none(),
        "filename collision must not return another key's bytecode"
    );
    let mut oversized_key = good;
    oversized_key[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
    regia_test_utils::temp::write_atomic(&file, &oversized_key).expect("bad length atomically");
    assert!(
        entry.load().is_none(),
        "impossible key length must miss without panicking"
    );
    entry.store(bytes);
    assert_eq!(entry.load().as_deref(), Some(bytes));
}

/// ADR-10985 asked for a finite budget; ADR-11044 chose 64 MiB (`DEFAULT_DXIL_DISK_CACHE_LIMIT`)
/// and scaled the workload above it (1100 x 64 KiB, about 72 MB). Each edit changes the source
/// key; old variants must eventually be evicted instead of accumulating forever. No timing
/// assertion or GPU.
#[test]
fn review_dxil_disk_growth_is_bounded_across_shader_edits() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    const BUDGET: u64 = 64 * 1024 * 1024;
    let bytes = vec![0x5a; 64 * 1024];
    for revision in 0..1100 {
        let entry = cache::Entry::new(
            ADAPTER,
            "dxc 1.8",
            "debug=false",
            "cs_6_0",
            "main",
            &format!("shader revision {revision}"),
        )
        .expect("cache enabled");
        entry.store(&bytes);
        assert_eq!(entry.load().as_deref(), Some(bytes.as_slice()));
    }
    let size: u64 = std::fs::read_dir(dir.0.path())
        .expect("cache directory")
        .map(|entry| entry.expect("entry").metadata().expect("metadata").len())
        .sum();
    assert!(
        size <= BUDGET,
        "shader edits accumulated {size} bytes, budget {BUDGET}"
    );
}

/// Source contract: regression for the exact major/minor-only identity at the review base.
/// A compiler build ID (or DLL digest) must distinguish two builds of the same DXC release;
/// a failed version query must disable caching instead of claiming version 1.0.
#[test]
fn review_compiler_identity_does_not_alias_distinct_dxc_builds() {
    let source = include_str!("../../../vendor/wgpu-hal/src/dx12/shader_compilation.rs");
    assert!(
        !source.contains("alloc::format!(\"{kind} {major}.{minor}\")"),
        "DXC major/minor aliases different compiler builds; include the build identity and fail closed"
    );
}

#[test]
fn review_vendor_patch_has_dependency_and_port_records() {
    let dependencies = include_str!("../../../docs/03-workspace-and-dependencies.md");
    let ports = include_str!("../../../docs/ported-sources.toml");
    assert!(
        dependencies.contains("vendor/wgpu-hal") && ports.contains("vendor/wgpu-hal/REGIA-PATCHES.md"),
        "patched wgpu-hal needs a docs/03 dependency entry and the cleanroom source-distribution port record"
    );
}

/// The requested next-bump policy is to upstream or retire the patch. Reapplying it forever
/// is not an upstream/retirement plan; record the decision in the patch's maintenance notes.
#[test]
fn review_vendor_patch_has_an_upstream_or_retirement_plan() {
    let manifest = include_str!("../../../vendor/wgpu-hal/REGIA-PATCHES.md");
    let maintenance = manifest.rsplit("Off until").next().expect("maintenance notes");
    assert!(
        maintenance.contains("upstream") || maintenance.contains("drop") || maintenance.contains("retire"),
        "next wgpu bump only says re-apply; document the requested upstream-or-retire plan"
    );
}

/// Source contract for the brief's adapter/driver invalidation requirement. The reviewed
/// list is the entire key, and the host supplies a shared dxil directory for every adapter.
#[test]
fn review_dxil_key_is_not_shared_across_adapters_and_drivers() {
    let source = include_str!("../../../vendor/wgpu-hal/src/dx12/regia_dxil_cache.rs");
    assert!(
        !source.contains("for part in [compiler, flags, full_stage, entry_point, source]"),
        "the complete key omits adapter/driver identity; namespace entries or document an approved exception"
    );
}

/// AGENTS.md rule 2 permits WGSL shaders and the listed platform/build exceptions.
/// Bringing an entire dependency archive into git also brings these GLSL/HTML sources;
/// the reviewed ADR records no exception for them. Required GLES shaders must not simply
/// be removed: resolve the policy with an explicit owner exception or another patch layout.
#[test]
fn review_vendor_archive_respects_the_rust_and_wgsl_source_policy() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/wgpu-hal");
    let disallowed: Vec<_> = [
        "examples/raw-gles.em.html",
        "src/gles/shaders/clear.vert",
        "src/gles/shaders/clear.frag",
        "src/gles/shaders/srgb_present.vert",
        "src/gles/shaders/srgb_present.frag",
    ]
    .into_iter()
    .filter(|path| root.join(path).exists())
    .collect();
    assert!(
        disallowed.is_empty(),
        "AGENTS.md rule 2 has no vendor-source exception for these newly committed sources: {disallowed:?}"
    );
}

/// The mechanical extraction preserves existing DXC cache bytes: the WARP workaround
/// suppresses DXC debug info, while a normal DXC debug build still gets a distinct entry.
#[test]
fn dxc_flag_projection_preserves_existing_cache_entries() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _dir = CacheDir::new();
    let old = cache::Entry::new(
        ADAPTER,
        "dxc 1.8",
        "debug=false 16bit=false hv=2018",
        "cs_6_0",
        "main",
        "source",
    )
    .expect("cache enabled");
    old.store(b"optimized dxc bytecode");
    for debug in [true, false] {
        let current = cache::Entry::for_compilation(
            ADAPTER,
            "dxc 1.8",
            (debug, false, true),
            "cs_6_0",
            "main",
            "source",
        )
        .expect("cache enabled");
        assert_eq!(
            current.load().as_deref(),
            Some(b"optimized dxc bytecode".as_slice())
        );
    }
    let debug = cache::Entry::for_compilation(
        ADAPTER,
        "dxc 1.8",
        (true, false, false),
        "cs_6_0",
        "main",
        "source",
    )
    .expect("cache enabled");
    assert!(debug.load().is_none(), "DXC with debug info needs another key");
}

/// compile_fxc tests only InstanceFlags::DEBUG when selecting DEBUG|SKIP_OPTIMIZATION;
/// unlike compile_dxc it does not suppress those flags for avoid_shader_debug_info.
/// The cache must therefore distinguish FXC debug/release on WARP with that workaround.
#[test]
fn review_fxc_debug_and_release_do_not_alias_on_warp() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _dir = CacheDir::new();
    let debug =
        cache::Entry::for_compilation(ADAPTER, "fxc", (true, false, true), "cs_5_1", "main", "source")
            .expect("cache enabled");
    debug.store(b"fxc DEBUG and SKIP_OPTIMIZATION output");
    let release =
        cache::Entry::for_compilation(ADAPTER, "fxc", (false, false, true), "cs_5_1", "main", "source")
            .expect("cache enabled");
    assert!(
        release.load().is_none(),
        "the cache used DXC's debug-info workaround for FXC and returned a debug artifact for release flags"
    );
}

/// Restores the default limit when a test that changed it ends (also on a failed assert).
struct Limit;

impl Limit {
    fn set(bytes: u64) -> Self {
        cache::set_dxil_disk_cache_limit(bytes);
        Self
    }
}

impl Drop for Limit {
    fn drop(&mut self) {
        cache::set_dxil_disk_cache_limit(cache::DEFAULT_DXIL_DISK_CACHE_LIMIT);
    }
}

fn set_mtime(path: &std::path::Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open cache file")
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .expect("set modification time");
}

fn source_entry(source: &str) -> cache::Entry {
    cache::Entry::new(ADAPTER, "dxc 1.8", "debug=false", "cs_6_0", "main", source).expect("cache enabled")
}

fn cache_path(dir: &std::path::Path, written_before: &[std::path::PathBuf]) -> std::path::PathBuf {
    std::fs::read_dir(dir)
        .expect("cache directory")
        .map(|e| e.expect("entry").path())
        .find(|p| !written_before.contains(p))
        .expect("the new file")
}

/// ADR-11044: the eviction is least recently used. A hit refreshes a file, so the shader in use
/// survives; older files, an old-schema file and a leftover temporary file go first; the file
/// just written is never removed. Modification times are set explicitly (no clock races).
#[test]
fn eviction_removes_least_recently_used_files_and_keeps_hits() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    let code = vec![0x33; 4096];
    let mut seen = Vec::new();
    let (a, b, c) = (source_entry("a"), source_entry("b"), source_entry("c"));
    for (entry, secs) in [(&a, 10), (&b, 20), (&c, 30)] {
        entry.store(&code);
        let path = cache_path(dir.0.path(), &seen);
        set_mtime(&path, secs);
        seen.push(path);
    }
    let file = std::fs::metadata(&seen[0]).expect("entry a").len();
    // Strays of an older schema and of a crashed write count toward the limit and go first.
    let old_schema = dir.0.path().join("00000000deadbeef.dxil");
    let stray = dir.0.path().join("00000000deadbeef.123.0.tmp");
    for path in [&old_schema, &stray] {
        regia_test_utils::temp::write_atomic(path, b"regia-dxil-v2\0\0\0 old").expect("stray file");
        set_mtime(path, 1);
    }
    // Room for about four entries: the next write passes it and evicts down to three quarters.
    let _limit = Limit::set(file * 4 + file / 2);
    assert!(a.load().is_some(), "a is cached");
    let before = cache::dxil_disk_cache_stats();
    let d = source_entry("d");
    d.store(&code);
    // d still fits under the limit; e passes it.
    let e = source_entry("e");
    e.store(&code);
    let evicted = cache::dxil_disk_cache_stats().evicted - before.evicted;
    assert!(evicted >= 3, "evicted {evicted}");
    assert!(!old_schema.exists() && !stray.exists(), "strays go first");
    assert!(b.load().is_none(), "b was the least recently used entry");
    assert!(a.load().is_some(), "a hit refreshed a: kept");
    assert!(e.load().is_some(), "the entry just written is kept");
    let size: u64 = std::fs::read_dir(dir.0.path())
        .expect("cache directory")
        .map(|entry| entry.expect("entry").metadata().expect("metadata").len())
        .sum();
    assert!(size <= cache::dxil_disk_cache_limit(), "{size} bytes");
}

/// ADR-11044: a shader larger than the whole limit is not written (and evicts nothing).
#[test]
fn a_shader_larger_than_the_limit_is_not_written() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    let small = source_entry("small");
    small.store(b"small bytecode");
    let _limit = Limit::set(1024);
    assert_eq!(cache::dxil_disk_cache_limit(), 1024);
    let big = source_entry("big");
    let before = cache::dxil_disk_cache_stats();
    big.store(&[7; 4096]);
    let after = cache::dxil_disk_cache_stats();
    assert_eq!(after.writes, before.writes, "not written");
    assert!(big.load().is_none());
    assert!(small.load().is_some(), "nothing evicted for it");
    assert_eq!(std::fs::read_dir(dir.0.path()).expect("dir").count(), 1);
}

/// ADR-11044: the same shader on another adapter, or on the same adapter after a driver update,
/// is another entry (the DXIL itself is adapter-independent, but nothing a driver might read is
/// shared between drivers).
#[test]
fn another_adapter_or_driver_is_a_miss() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _dir = CacheDir::new();
    let here =
        cache::Entry::for_compilation(ADAPTER, "dxc 1.8", (false, false, false), "ps_6_0", "fs", "src")
            .expect("cache enabled");
    here.store(b"dxil for this driver");
    assert!(here.load().is_some());
    for adapter in [
        "10de:2208 subsys 00000000 rev a1 driver 32.0.15.7000",
        "8086:46d1 subsys 00000000 rev 0 driver 31.0.101.5590",
        "",
    ] {
        let other =
            cache::Entry::for_compilation(adapter, "dxc 1.8", (false, false, false), "ps_6_0", "fs", "src")
                .expect("cache enabled");
        assert!(other.load().is_none(), "{adapter:?} must miss");
    }
}

/// ADR-11044: two builds of one DXC release (another commit) and two FXC DLLs never share an
/// entry; identity strings are what `regia_cache_identity` makes.
#[test]
fn another_compiler_build_is_a_miss() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let flags = (false, false, false);
    for (stored, other) in [
        ("dxc 1.8 commit 4812 7c17b3b8", "dxc 1.8 commit 4867 a2c0bb5d"),
        (
            "static-dxc 1.8 commit 4812 7c17b3b8",
            "dxc 1.8 commit 4812 7c17b3b8",
        ),
        (
            "fxc d3dcompiler_47 4916856 0123456789abcdef",
            "fxc d3dcompiler_47 4916856 fedcba9876543210",
        ),
    ] {
        // A fresh directory per pair: only `stored` is on disk.
        let _dir = CacheDir::new();
        let entry =
            cache::Entry::for_compilation(ADAPTER, stored, flags, "cs_6_0", "main", "src").expect("on");
        entry.store(b"bytecode");
        assert!(entry.load().is_some());
        let miss = cache::Entry::for_compilation(ADAPTER, other, flags, "cs_6_0", "main", "src").expect("on");
        assert!(miss.load().is_none(), "{stored:?} vs {other:?}");
    }
}

/// ADR-11044: the debug projection is shared by the compile functions and the key: DXC drops
/// debug info under the WARP workaround, FXC does not.
#[test]
fn the_debug_projection_matches_each_compiler() {
    assert!(
        cache::emits_debug_info(false, true, true),
        "FXC keeps DEBUG on WARP"
    );
    assert!(!cache::emits_debug_info(true, true, true), "DXC drops it there");
    assert!(cache::emits_debug_info(true, true, false));
    assert!(!cache::emits_debug_info(false, false, true));
}

/// ADR-11255: an editor and a player can share the per-user cache directory. Both writers
/// use the real cache implementation, with a process boundary so their size trackers differ.
/// The parent writes before and after the child: no concurrent I/O or clock synchronization.
#[test]
fn review_shared_directory_growth_is_counted_before_eviction() {
    const CHILD_DIR: &str = "REGIA_REVIEW_SHARED_DXIL_DIR";
    const LIMIT: u64 = 4096;
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _limit = Limit::set(LIMIT);
    let code = [0x55; 1024];
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        cache::set_dxil_disk_cache_dir(Some(dir.into()));
        source_entry("b").store(&code);
        source_entry("c").store(&code);
        return;
    }
    let dir = CacheDir::new();
    source_entry("a").store(&code);
    let child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "review_shared_directory_growth_is_counted_before_eviction",
            "--nocapture",
        ])
        .env(CHILD_DIR, dir.0.path())
        .output()
        .expect("run independent cache writer");
    assert!(child.status.success(), "child writer: {child:?}");
    let last = source_entry("d");
    last.store(&code);
    assert!(last.load().is_some(), "keep the shader just written");
    let size: u64 = std::fs::read_dir(dir.0.path())
        .expect("shared cache directory")
        .map(|entry| entry.expect("entry").metadata().expect("metadata").len())
        .sum();
    assert!(
        size <= LIMIT,
        "shared cache grew to {size} bytes after a write, past its {LIMIT}-byte directory limit"
    );
}

/// ADR-11255: rewriting one entry replaces its bytes; it must not charge the whole file
/// again and evict unrelated shaders while the directory still fits inside its budget.
#[test]
fn review_replacing_an_entry_does_not_evict_a_cache_that_fits() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    let _limit = Limit::set(4096);
    let code = [0x55; 1024];
    let (a, b, c) = (source_entry("a"), source_entry("b"), source_entry("c"));
    a.store(&code);
    b.store(&code);
    c.store(&code);
    let path = cache_path(dir.0.path(), &[]);
    let actual_size = std::fs::metadata(path).expect("entry size").len() * 3;
    assert!(actual_size < cache::dxil_disk_cache_limit());
    assert!(actual_size > cache::dxil_disk_cache_limit() * 3 / 4);
    let before = cache::dxil_disk_cache_stats();
    // A racing cold compilation or repair can replace an already stored key.
    for _ in 0..4 {
        a.store(&code);
    }
    assert_eq!(
        cache::dxil_disk_cache_stats().evicted,
        before.evicted,
        "replacement bytes were counted as new files and caused unnecessary eviction"
    );
    assert!(b.load().is_some(), "the unrelated shader still fits");
}

/// ADR-11255: cleanroom section 2 and the provenance gate require a declared primary source
/// class. Isolate the reviewed lane's new row so unrelated historical rows cannot mask it.
#[test]
fn review_dxil_bound_provenance_declares_its_primary_source_class() {
    let log = include_str!("../../../docs/provenance.md");
    let row = log
        .lines()
        .find(|line| line.starts_with("| Render / DX12 shader cache bound and identity ("))
        .expect("ADR-11044 provenance row");
    let source = row.split('|').nth(3).expect("Source cell").trim();
    assert!(
        source.starts_with("[class: "),
        "ADR-11044 has no primary cleanroom source declaration; check-provenance rejects it \
         with source_class: {source}"
    );
}

/// ADR-13886: another process removing a cache entry frees disk space; a subsequent write that
/// still fits inside the directory limit must not evict unrelated entries based on a stale
/// process-local total.
#[test]
fn external_removal_is_reconciled_before_eviction() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    let _limit = Limit::set(4096);
    let code = [0x55; 1024];
    let mut seen = Vec::new();
    let (a, b, c) = (source_entry("a"), source_entry("b"), source_entry("c"));
    for (entry, secs) in [(&a, 10), (&b, 20), (&c, 30)] {
        entry.store(&code);
        let path = cache_path(dir.0.path(), &seen);
        set_mtime(&path, secs);
        seen.push(path);
    }
    // Remove `a` directly to simulate eviction or cleanup by another process.
    std::fs::remove_file(&seen[0]).expect("remove first entry");
    let before = cache::dxil_disk_cache_stats();
    let d = source_entry("d");
    d.store(&code);
    assert_eq!(
        cache::dxil_disk_cache_stats().evicted,
        before.evicted,
        "stale directory total caused unnecessary eviction after an external removal"
    );
    let size: u64 = std::fs::read_dir(dir.0.path())
        .expect("cache directory")
        .map(|entry| entry.expect("entry").metadata().expect("metadata").len())
        .sum();
    assert!(size < cache::dxil_disk_cache_limit());
    assert!(size > cache::dxil_disk_cache_limit() * 3 / 4);
    assert!(b.load().is_some(), "b still fits after external removal");
    assert!(c.load().is_some(), "c still fits after external removal");
    assert!(d.load().is_some(), "newly stored d is readable");
}

/// ADR-13886: replacing an existing key with larger bytecode that pushes the directory past its
/// limit evicts the oldest other entries down to target and keeps the replaced entry.
#[test]
fn growing_replacement_evicts_oldest_and_keeps_replaced_entry() {
    let _lock = CACHE_TEST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = CacheDir::new();
    let _limit = Limit::set(4096);
    let small = [0x55; 1024];
    let large = [0xaa; 2048];
    let mut seen = Vec::new();
    let (a, b, c) = (source_entry("a"), source_entry("b"), source_entry("c"));
    for (entry, secs) in [(&b, 10), (&c, 20), (&a, 30)] {
        entry.store(&small);
        let path = cache_path(dir.0.path(), &seen);
        set_mtime(&path, secs);
        seen.push(path);
    }
    let before = cache::dxil_disk_cache_stats();
    a.store(&large);
    let evicted = cache::dxil_disk_cache_stats().evicted - before.evicted;
    assert!(evicted >= 1, "expected eviction when replacement exceeds limit");
    assert_eq!(
        a.load().as_deref(),
        Some(large.as_slice()),
        "replaced entry must be kept with its new bytecode"
    );
    assert!(b.load().is_none(), "oldest other entry must be evicted first");
    let size: u64 = std::fs::read_dir(dir.0.path())
        .expect("cache directory")
        .map(|entry| entry.expect("entry").metadata().expect("metadata").len())
        .sum();
    assert!(size <= cache::dxil_disk_cache_limit(), "{size} bytes");
}
