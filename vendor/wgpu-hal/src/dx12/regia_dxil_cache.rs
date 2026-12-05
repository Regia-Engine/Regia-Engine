//! Regia patch (ADR-10973, ADR-11044): a disk cache of compiled shader bytecode (DXIL from DXC,
//! DXBC from FXC), so a DX12 launch does not run the HLSL compiler again for a shader it compiled
//! before.
//!
//! Upstream keeps compiled shaders in memory only (`Device::shader_cache`), and DX12 has no
//! pipeline cache in wgpu 30, so every launch ran DXC for every pipeline: 4-7 s for each large
//! fragment shader on an i7-8700K or an Intel N150.
//!
//! The host turns it on with [`set_dxil_disk_cache_dir`]. One file per compiled shader, named by
//! a 64-bit hash of its key; the file stores the whole key (adapter and driver, compiler build,
//! flags, target, entry point and the HLSL text) ahead of the bytecode, and a lookup only returns
//! the bytecode when the stored key equals the one asked for, so a hash collision or a damaged
//! file is a miss (the shader compiles, the file is rewritten). Files are written to a unique
//! temporary name and renamed into place. The bytecode carries its own FNV-1a 64 checksum, so a
//! cut or damaged file is a miss too. Every failure is a miss; nothing here can fail a pipeline.
//!
//! The directory is bounded (ADR-11044): [`set_dxil_disk_cache_limit`], default
//! [`DEFAULT_DXIL_DISK_CACHE_LIMIT`]. A write that takes the directory past the limit removes the
//! least recently used files (a hit refreshes a file's modification time) down to three quarters
//! of it, never the file just written; files of an older schema and leftover temporary files are
//! counted and removed the same way.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use parking_lot::{Mutex, RwLock};

static DIR: RwLock<Option<PathBuf>> = RwLock::new(None);
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static WRITES: AtomicU64 = AtomicU64::new(0);
static EVICTED: AtomicU64 = AtomicU64::new(0);
static TEMP: AtomicU64 = AtomicU64::new(0);
static LIMIT: AtomicU64 = AtomicU64::new(DEFAULT_DXIL_DISK_CACHE_LIMIT);
/// The directory whose size this process tracks, and that size (bytes of cache files).
static TRACKED: Mutex<Option<(PathBuf, u64)>> = Mutex::new(None);

/// v3 (ADR-11044): the key gained the adapter and driver part.
const MAGIC: &[u8; 16] = b"regia-dxil-v3\0\0\0";

/// The default of [`set_dxil_disk_cache_limit`]: 64 MiB, about 30 times what the showcase's 179
/// shaders take.
pub const DEFAULT_DXIL_DISK_CACHE_LIMIT: u64 = 64 * 1024 * 1024;

/// Turns the disk cache on (`Some(dir)`; created on the first write) or off (`None`, the default).
pub fn set_dxil_disk_cache_dir(dir: Option<PathBuf>) {
    *DIR.write() = dir;
}

/// The directory set by [`set_dxil_disk_cache_dir`].
pub fn dxil_disk_cache_dir() -> Option<PathBuf> {
    DIR.read().clone()
}

/// The most bytes the cache directory keeps (default [`DEFAULT_DXIL_DISK_CACHE_LIMIT`]). A write
/// past it removes the least recently used files; a shader larger than the limit is not written.
pub fn set_dxil_disk_cache_limit(bytes: u64) {
    LIMIT.store(bytes, Ordering::Relaxed);
}

/// The limit set by [`set_dxil_disk_cache_limit`].
pub fn dxil_disk_cache_limit() -> u64 {
    LIMIT.load(Ordering::Relaxed)
}

/// What the disk cache did in this process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DxilDiskCacheStats {
    /// Shaders read from the disk instead of compiled.
    pub hits: u64,
    /// Shaders compiled because the disk had none (or a different key under the name).
    pub misses: u64,
    /// Files written.
    pub writes: u64,
    /// Files removed to keep the directory under [`dxil_disk_cache_limit`] (ADR-11044).
    pub evicted: u64,
}

/// This process's counts.
pub fn dxil_disk_cache_stats() -> DxilDiskCacheStats {
    DxilDiskCacheStats {
        hits: HITS.load(Ordering::Relaxed),
        misses: MISSES.load(Ordering::Relaxed),
        writes: WRITES.load(Ordering::Relaxed),
        evicted: EVICTED.load(Ordering::Relaxed),
    }
}

/// One shader's place in the disk cache.
pub(super) struct Entry {
    path: PathBuf,
    key: Vec<u8>,
}

/// FNV-1a 64: names the file and checksums the bytecode; the key itself is compared on every read.
pub(super) fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Whether a compile gets debug information and no optimization (ADR-11044): with the instance's
/// DEBUG flag, except that DXC drops them under the WARP `avoid_shader_debug_info` workaround; FXC
/// has no such workaround. `compile_dxc`, `compile_fxc` and the cache key all use this, so the key
/// always names the flags the compiler really got.
pub(super) fn emits_debug_info(dxc: bool, debug: bool, avoid_debug_info: bool) -> bool {
    debug && !(dxc && avoid_debug_info)
}

/// The compiler an identity names is DXC: its first word (`CompilerContainer::regia_cache_identity`
/// starts every identity with `fxc`, `dxc` or `static-dxc`). Anything else keys like FXC, whose
/// keys never merge two flag sets.
fn names_dxc(compiler: &str) -> bool {
    matches!(compiler.split(' ').next(), Some("dxc" | "static-dxc"))
}

/// The cache files of `dir` (`.dxil`, including other schemas, and leftover `.tmp` files): path,
/// size and modification time.
fn cache_files(dir: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    read.filter_map(|entry| {
        let entry = entry.ok()?;
        let path = entry.path();
        let ext = path.extension()?.to_str()?;
        if ext != "dxil" && ext != "tmp" {
            return None;
        }
        let meta = entry.metadata().ok()?;
        meta.is_file().then(|| {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            (path, meta.len(), modified)
        })
    })
    .collect()
}

/// Removes the least recently modified cache files of `dir` (never `keep`) until they take at most
/// `target` bytes; returns the bytes left.
fn evict(dir: &Path, keep: &Path, target: u64) -> u64 {
    let mut files = cache_files(dir);
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    for (path, len, _) in files {
        if total <= target {
            break;
        }
        if path != keep && std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            EVICTED.fetch_add(1, Ordering::Relaxed);
        }
    }
    total
}

/// Counts `added` bytes written to `kept` in `dir`, and evicts when the directory passes `limit`.
fn account(dir: &Path, kept: &Path, added: u64, limit: u64) {
    let mut tracked = TRACKED.lock();
    let known = match tracked.as_mut() {
        Some((tracked_dir, total)) if tracked_dir.as_path() == dir => {
            *total = total.saturating_add(added);
            Some(*total)
        }
        _ => None,
    };
    let total = match known {
        Some(total) => total,
        // First write to this directory in this process: measure it (the new file included).
        None => {
            let total = cache_files(dir).iter().map(|(_, len, _)| *len).sum();
            *tracked = Some((dir.to_path_buf(), total));
            total
        }
    };
    if total > limit {
        let left = evict(dir, kept, limit - limit / 4);
        *tracked = Some((dir.to_path_buf(), left));
    }
}

impl Entry {
    /// The entry for a compilation (ADR-11044): `flags` is (the instance's DEBUG flag, 16-bit
    /// types, the WARP `avoid_shader_debug_info` workaround), projected to the flags the compiler
    /// named by `compiler` really gets ([`emits_debug_info`]).
    pub(super) fn for_compilation(
        adapter: &str,
        compiler: &str,
        flags: (bool, bool, bool),
        full_stage: &str,
        entry_point: &str,
        source: &str,
    ) -> Option<Self> {
        let (debug, half, avoid_debug_info) = flags;
        let debug = emits_debug_info(names_dxc(compiler), debug, avoid_debug_info);
        Self::new(
            adapter,
            compiler,
            &alloc::format!("debug={debug} 16bit={half} hv=2018"),
            full_stage,
            entry_point,
            source,
        )
    }

    /// The entry for these inputs, or `None` while the cache is off. `adapter` names the adapter
    /// and its driver, `compiler` the compiler build (ADR-11044).
    pub(super) fn new(
        adapter: &str,
        compiler: &str,
        flags: &str,
        full_stage: &str,
        entry_point: &str,
        source: &str,
    ) -> Option<Self> {
        let dir = DIR.read().clone()?;
        let mut key = Vec::with_capacity(source.len() + adapter.len() + 128);
        for part in [adapter, compiler, flags, full_stage, entry_point, source] {
            key.extend_from_slice(&(part.len() as u64).to_le_bytes());
            key.extend_from_slice(part.as_bytes());
        }
        let path = dir.join(alloc::format!("{:016x}.dxil", fnv1a(&key)));
        Some(Self { path, key })
    }

    /// The cached bytecode, when the file holds exactly this key. A hit marks the file as
    /// recently used (its modification time) for the eviction.
    pub(super) fn load(&self) -> Option<Vec<u8>> {
        let found = std::fs::read(&self.path).ok().and_then(|data| {
            let rest = data.strip_prefix(MAGIC.as_slice())?;
            let (len, rest) = rest.split_at_checked(8)?;
            let key_len = usize::try_from(u64::from_le_bytes(len.try_into().ok()?)).ok()?;
            let (key, rest) = rest.split_at_checked(key_len)?;
            let (sum, code) = rest.split_at_checked(8)?;
            // The bytecode's own length and checksum: a cut or damaged file is a miss.
            (key == self.key.as_slice()
                && !code.is_empty()
                && u64::from_le_bytes(sum.try_into().ok()?) == fnv1a(code))
            .then(|| code.to_vec())
        });
        match &found {
            Some(_) => {
                HITS.fetch_add(1, Ordering::Relaxed);
                // Best effort: a read-only directory just keeps the old time.
                let _ = std::fs::File::options()
                    .write(true)
                    .open(&self.path)
                    .and_then(|file| file.set_modified(SystemTime::now()));
            }
            None => {
                MISSES.fetch_add(1, Ordering::Relaxed);
            }
        }
        found
    }

    /// Writes `code` under this key (atomically: a unique temporary file renamed into place), then
    /// keeps the directory under [`dxil_disk_cache_limit`].
    pub(super) fn store(&self, code: &[u8]) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        let size = (MAGIC.len() + 16 + self.key.len() + code.len()) as u64;
        let limit = dxil_disk_cache_limit();
        if code.is_empty() || size > limit || std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let mut data = Vec::with_capacity(MAGIC.len() + 16 + self.key.len() + code.len());
        data.extend_from_slice(MAGIC);
        data.extend_from_slice(&(self.key.len() as u64).to_le_bytes());
        data.extend_from_slice(&self.key);
        data.extend_from_slice(&fnv1a(code).to_le_bytes());
        data.extend_from_slice(code);
        let tmp = self.path.with_extension(alloc::format!(
            "{}.{}.tmp",
            std::process::id(),
            TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        if std::fs::write(&tmp, &data).is_ok() && std::fs::rename(&tmp, &self.path).is_ok() {
            WRITES.fetch_add(1, Ordering::Relaxed);
            account(dir, &self.path, size, limit);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// The bytes of a compiled shader.
pub(super) fn bytecode(shader: &super::CompiledShader) -> &[u8] {
    let native = shader.create_native_shader();
    if native.pShaderBytecode.is_null() || native.BytecodeLength == 0 {
        return &[];
    }
    // SAFETY: the pointer and length describe the blob or vector `shader` owns, which outlives
    // the returned slice (it borrows `shader`).
    unsafe { core::slice::from_raw_parts(native.pShaderBytecode.cast::<u8>(), native.BytecodeLength) }
}
