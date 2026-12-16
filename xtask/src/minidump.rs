// SPDX-License-Identifier: MPL-2.0
//! `cargo xtask minidump <file>`: reads the minidump of a native crash bundle (or a bare `.dmp`)
//! and prints the crash reason and the crashing thread's stack (ADR-158).
//!
//! `rust-minidump` (`minidump` + `minidump-processor`) parses the dump and walks the stack (frame
//! pointers, CFI where the dump has it, stack scanning otherwise). Frames are then resolved to
//! function, file and line with `addr2line` (binutils, the same tool `regia package` already
//! needs for `objcopy`) against the release's split debug symbols: `regia package` writes
//! `symbols/<binary>.debug` for every shipped binary, and that directory is what `--symbols`
//! points at. Without it, an unstripped binary at the path recorded in the dump (a local dev
//! build) works too. The tool only reads; nothing is uploaded.
//!
//! Dev tool only: none of these crates is a runtime dependency.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use goblin::elf::Elf;
use goblin::elf::program_header::{PF_X, PT_LOAD, ProgramHeader};
use minidump::{Minidump, MinidumpLinuxMaps, Module};
use minidump_processor::ProcessState;
use minidump_unwind::{Symbolizer, simple_symbol_supplier};

/// One stack frame of the crashing thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The instruction address in the crashed process.
    pub address: u64,
    /// The module's file name (`partner`, `libvulkan_radeon.so`…), empty when outside any module.
    pub module: String,
    /// The address relative to the module's load address.
    pub offset: u64,
    /// `function at file:line` when symbols resolved it.
    pub symbol: Option<String>,
    /// How the stack walker found the frame (`context`, `cfi`, `frame pointer`, `scan`).
    pub trust: String,
}

/// What `cargo xtask minidump` prints.
#[derive(Debug, Clone)]
pub struct CrashReport {
    /// `SIGSEGV / SEGV_MAPERR`…
    pub reason: String,
    /// The faulting address.
    pub address: u64,
    /// The crashing thread's id.
    pub thread_id: u32,
    /// The crashing thread's name, when the dump has it.
    pub thread_name: Option<String>,
    /// The crashing thread's frames, innermost first.
    pub frames: Vec<Frame>,
    /// Main module: file and build id (to check the symbols belong to this build).
    pub main_module: Option<(String, String)>,
    /// Number of threads in the dump.
    pub threads: usize,
}

impl CrashReport {
    /// The human-readable report.
    #[must_use]
    pub fn text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "crash: {} at {:#x}", self.reason, self.address);
        let name = self.thread_name.as_deref().unwrap_or("<unnamed>");
        let _ = writeln!(
            s,
            "thread: {name} (tid {}), {} threads in the dump",
            self.thread_id, self.threads
        );
        if let Some((file, id)) = &self.main_module {
            let _ = writeln!(s, "main module: {file} (build id {id})");
        }
        let _ = writeln!(s, "\ncrashing thread stack:");
        for (i, f) in self.frames.iter().enumerate() {
            let module = if f.module.is_empty() {
                "?".to_owned()
            } else {
                format!("{}+{:#x}", f.module, f.offset)
            };
            let symbol = f.symbol.as_deref().unwrap_or("");
            let _ = writeln!(
                s,
                "#{i:<3} {:#018x} {module:<40} {symbol}  [{}]",
                f.address, f.trust
            );
        }
        s
    }
}

/// The minidump bytes of `path`: a `.dmp`, or a feedback bundle `.zip` holding `minidump.dmp`.
///
/// # Errors
/// Unreadable file, or a bundle without a minidump.
pub fn load_dump_bytes(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.starts_with(b"PK") {
        let entries = regia_framework::feedback::read_bundle(path).map_err(anyhow::Error::msg)?;
        let Some(entry) = entries.into_iter().find(|e| e.name == "minidump.dmp") else {
            bail!(
                "{} has no minidump.dmp (a panic bundle? its crash.txt holds the backtrace)",
                path.display()
            );
        };
        return Ok(entry.data);
    }
    Ok(bytes)
}

/// Runs a future to completion on this thread (`minidump-processor` is async; nothing here
/// waits on IO, so no executor is needed).
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context as TaskContext, Poll, Wake, Waker};
    struct Unpark(std::thread::Thread);
    impl Wake for Unpark {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = TaskContext::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let Poll::Ready(out) = future.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::park();
    }
}

/// One `PT_LOAD` segment read from an ELF file's program headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ElfLoadSegment {
    p_offset: u64,
    p_vaddr: u64,
    p_filesz: u64,
    p_memsz: u64,
    p_flags: u32,
}

/// One memory mapping extracted from a Linux minidump's `MINIDUMP_LINUX_MAPS` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxMap {
    start: u64,
    end: u64,
    offset: u64,
    dev: (i32, i32),
    inode: u64,
    /// Anonymous mapping with no permissions (`---p`): a linker guard page inside an image
    /// reservation.
    is_guard: bool,
}

/// The `MINIDUMP_LINUX_MAPS` mapping containing an instruction address, plus the image's
/// `offset == 0` load-base mapping when found in the same image span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinuxAddressInfo {
    vma: LinuxMap,
    image_base: Option<u64>,
}

/// Per-frame module metadata collected from the minidump for ELF address translation.
#[derive(Debug, Clone, Copy)]
struct FrameLayout {
    address: u64,
    module_base: u64,
    module_size: u64,
    linux_map: Option<LinuxAddressInfo>,
}

/// Smallest page size (4 KiB) used for page alignment checks and the Tier 3 fallback.
const MIN_PAGE_SIZE: u64 = 0x1000;
/// Bitmask for offsets within a 4 KiB page (`MIN_PAGE_SIZE - 1`).
const MIN_PAGE_MASK: u64 = MIN_PAGE_SIZE - 1;
/// Maximum OS page size tolerated between a VMA start and a segment's `p_vaddr` / `p_offset`
/// (64 KiB covers 4 KiB, 16 KiB and 64 KiB kernels).
const MAX_PAGE_SIZE: u64 = 0x1_0000;
/// Cap the program header table read at 1 MiB so a corrupt header cannot allocate unboundedly.
const MAX_PHDR_TABLE_BYTES: usize = 1024 * 1024;

fn extract_linux_maps(maps: &MinidumpLinuxMaps<'_>) -> Vec<LinuxMap> {
    let mut out: Vec<LinuxMap> = maps
        .by_addr()
        .filter(|m| m.map.address.0 < m.map.address.1)
        .map(|m| LinuxMap {
            start: m.map.address.0,
            end: m.map.address.1,
            offset: m.map.offset,
            dev: m.map.dev,
            inode: m.map.inode,
            is_guard: m.map.inode == 0 && !m.is_readable() && !m.is_writable() && !m.is_executable(),
        })
        .collect();
    out.sort_unstable_by_key(|m| m.start);
    out
}

/// Looks up `address` in the sorted `MINIDUMP_LINUX_MAPS` table and walks backwards across
/// segments of the same file (and any linker guard pages) to find the image's `offset == 0`
/// load-base mapping.
fn find_image_mapping(maps: &[LinuxMap], address: u64) -> Option<LinuxAddressInfo> {
    let idx = maps.partition_point(|m| m.start <= address).checked_sub(1)?;
    let &vma = maps.get(idx)?;
    if address >= vma.end {
        return None;
    }
    let image_base = if vma.offset == 0 {
        Some(vma.start)
    } else if vma.inode != 0 {
        // Walk backwards across segments of the same file (and anonymous `---p` guard pages inside
        // the image reservation) to find the `offset == 0` ELF header mapping. Stopping at any
        // other file or non-guard anonymous mapping avoids crossing into an unrelated earlier mmap
        // of the same file.
        let mut found = None;
        if let Some(before) = maps.get(..idx) {
            for m in before.iter().rev() {
                if m.inode == vma.inode && m.dev == vma.dev {
                    if m.offset == 0 {
                        found = Some(m.start);
                        break;
                    }
                } else if !m.is_guard {
                    break;
                }
            }
        }
        found
    } else {
        None
    };
    Some(LinuxAddressInfo { vma, image_base })
}

fn load_segments_from_phdrs(phdrs: Vec<ProgramHeader>) -> Vec<ElfLoadSegment> {
    phdrs
        .into_iter()
        .filter(|ph| ph.p_type == PT_LOAD)
        .map(|ph| ElfLoadSegment {
            p_offset: ph.p_offset,
            p_vaddr: ph.p_vaddr,
            p_filesz: ph.p_filesz,
            p_memsz: ph.p_memsz,
            p_flags: ph.p_flags,
        })
        .collect()
}

/// Reads only the ELF header and program header table from `path` (avoids loading multi-hundred-MB
/// debug binaries into memory just to inspect `PT_LOAD` segments).
fn read_elf_load_segments(path: &Path) -> Option<Vec<ElfLoadSegment>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = Vec::with_capacity(64);
    (&mut file).take(64).read_to_end(&mut head).ok()?;
    if head.get(..4) != Some(b"\x7fELF") {
        return None;
    }
    let header = Elf::parse_header(&head).ok()?;
    let ctx = goblin::container::Ctx::new(header.container().ok()?, header.endianness().ok()?);
    let phnum = usize::from(header.e_phnum);
    let entry_size = ProgramHeader::size(ctx);
    if phnum == 0 || usize::from(header.e_phentsize) != entry_size {
        return None;
    }
    let table_len = phnum.checked_mul(entry_size)?;
    if table_len > MAX_PHDR_TABLE_BYTES {
        return None;
    }
    file.seek(SeekFrom::Start(header.e_phoff)).ok()?;
    let mut table = vec![0u8; table_len];
    file.read_exact(&mut table).ok()?;
    let phdrs = ProgramHeader::parse(&table, 0, phnum, ctx).ok()?;
    Some(load_segments_from_phdrs(phdrs))
}

/// Derives the logical virtual address of file offset `0` for `first_load` using ELF congruence
/// (`p_vaddr ≡ p_offset (mod page_size)`).
///
/// When `p_offset < MAX_PAGE_SIZE`, `p_vaddr - p_offset` gives the exact page-aligned image base
/// across 4 KiB, 16 KiB, and 64 KiB kernels without needing to know the host page size. If the
/// subtraction underflows or is not 4 KiB aligned (for example, in a `.debug` file whose `p_offset`
/// was rewritten by `objcopy`), this falls back to aligning `p_vaddr` down to a 4 KiB page.
fn first_load_image_base(first_load: &ElfLoadSegment) -> u64 {
    if first_load.p_offset < MAX_PAGE_SIZE
        && let Some(base) = first_load.p_vaddr.checked_sub(first_load.p_offset)
        && (base & MIN_PAGE_MASK) == 0
    {
        return base;
    }
    first_load.p_vaddr & !MIN_PAGE_MASK
}

/// Page-aligns `v` up to a 4 KiB boundary (used only in Tier 3), returning `None` on overflow.
fn page_ceil_4k(v: u64) -> Option<u64> {
    v.checked_add(MIN_PAGE_MASK).map(|x| x & !MIN_PAGE_MASK)
}

/// Highest virtual address reached by `seg` and any immediately page-adjacent following `PT_LOAD`
/// segments under the Tier 3 4 KiB page assumption.
///
/// For full ELFs (`seg.p_filesz > 0`), trailing adjacent segments contribute only their
/// file-backed extent (`p_filesz`) because Linux maps `.bss` tails anonymously and
/// `minidump-writer` only merges adjacent mappings of the same file. For split `.debug` files
/// (`seg.p_filesz == 0`), `p_memsz` is used instead because `objcopy --only-keep-debug` zeroes
/// `p_filesz`.
fn contiguous_run_end_4k(loads: &[ElfLoadSegment], seg: &ElfLoadSegment) -> Option<u64> {
    let seg_end = seg.p_vaddr.checked_add(seg.p_memsz)?;
    let mut raw_end = seg_end;
    let mut page_end = page_ceil_4k(seg_end)?;
    let is_debug = seg.p_filesz == 0;

    let mut after: Vec<&ElfLoadSegment> = loads.iter().filter(|s| s.p_vaddr > seg.p_vaddr).collect();
    after.sort_unstable_by_key(|s| s.p_vaddr);

    for s in after {
        let s_page_start = s.p_vaddr & !MIN_PAGE_MASK;
        if s_page_start > page_end {
            break;
        }
        let ext = if is_debug { s.p_memsz } else { s.p_filesz };
        if ext == 0 {
            continue;
        }
        let Some(s_end) = s.p_vaddr.checked_add(ext) else {
            break;
        };
        let Some(s_page_end) = page_ceil_4k(s_end) else {
            break;
        };
        raw_end = raw_end.max(s_end);
        page_end = page_end.max(s_page_end);
    }
    Some(raw_end)
}

/// Turns a crashed-process instruction address into `(vaddr_for_addr2line, display_offset)`, where
/// `vaddr_for_addr2line` is the ELF virtual address that `addr2line` expects and `display_offset`
/// is the offset relative to the module's image load base (ADR-13657, ADR-13686, ADR-13837).
///
/// Linkers such as `lld` can place a page gap between `LOAD R` (`[0, …)`) and `LOAD R E`. When
/// that happens, `minidump-writer` does not merge the two VMAs and records `module.base_address()`
/// as the start of `LOAD R E` instead of the image's load base, so `instruction - module_base` is
/// shifted down by the gap plus the read-only segment size.
fn resolve_elf_addresses(layout: &FrameLayout, loads: &[ElfLoadSegment]) -> (u64, u64) {
    let fallback_offset = layout
        .linux_map
        .and_then(|lm| lm.image_base)
        .and_then(|base| layout.address.checked_sub(base))
        .unwrap_or_else(|| layout.address.saturating_sub(layout.module_base));

    let Some(first_load) = loads.iter().min_by_key(|seg| seg.p_vaddr) else {
        return (fallback_offset, fallback_offset);
    };
    let first_load_page = first_load_image_base(first_load);

    let contains_vaddr = |seg: &ElfLoadSegment, vaddr: u64| -> bool {
        seg.p_vaddr
            .checked_add(seg.p_memsz)
            .is_some_and(|end| vaddr >= seg.p_vaddr && vaddr < end)
    };
    let find_vaddr_segment = |vaddr: u64| -> Option<&ElfLoadSegment> {
        loads
            .iter()
            .find(|s| (s.p_flags & PF_X) != 0 && contains_vaddr(s, vaddr))
            .or_else(|| loads.iter().find(|s| contains_vaddr(s, vaddr)))
    };

    // Tier 1: `MINIDUMP_LINUX_MAPS` gave both the instruction's VMA and the image's `offset == 0`
    // base mapping. Translate `(address - base) + first_load_page` using checked arithmetic (which
    // handles both positive and negative load bias for prelinked `ET_DYN` without wrapping); this
    // works for full ELFs, `objcopy --only-keep-debug` split symbol files, PIE, non-PIE `ET_EXEC`,
    // and sub-VMAs split inside a single `PT_LOAD` (e.g. `mprotect`, RELRO, hugepage remaps).
    if let Some(lm) = layout.linux_map
        && let Some(base) = lm.image_base
        && let Some(image_rel) = layout.address.checked_sub(base)
        && let Some(vma_rel) = lm.vma.start.checked_sub(base)
        && let Some(vaddr) = image_rel.checked_add(first_load_page)
        && let Some(vma_vaddr) = vma_rel.checked_add(first_load_page)
        && let Some(seg) = find_vaddr_segment(vaddr)
    {
        let vma_valid = contains_vaddr(seg, vma_vaddr)
            || loads.iter().any(|s| {
                s.p_vaddr <= seg.p_vaddr
                    && s.p_vaddr
                        .checked_sub(vma_vaddr)
                        .is_some_and(|d| d < MAX_PAGE_SIZE)
            });
        if vma_valid {
            return (vaddr, image_rel);
        }
    }

    // Tier 2: `MINIDUMP_LINUX_MAPS` gave the instruction's VMA and file offset, but the
    // `offset == 0` base mapping was absent or did not match. Translate the file offset through
    // the matching `PT_LOAD` segment's `[p_offset, p_offset + p_filesz)` range using checked
    // arithmetic. Accepting `vma.offset` either within `MAX_PAGE_SIZE` below `p_offset` or inside
    // `[p_offset, p_offset + p_filesz)` handles sub-VMAs split within a segment while still
    // rejecting split `.debug` files whose `p_filesz` is zeroed or whose `p_offset` is collapsed.
    if let Some(lm) = layout.linux_map
        && let Some(delta) = layout.address.checked_sub(lm.vma.start)
        && let Some(file_off) = delta.checked_add(lm.vma.offset)
    {
        let tier2_vaddr = |seg: &ElfLoadSegment| -> Option<u64> {
            if seg.p_filesz == 0 {
                return None;
            }
            let file_end = seg.p_offset.checked_add(seg.p_filesz)?;
            if file_off < seg.p_offset || file_off >= file_end {
                return None;
            }
            let vma_matches = (lm.vma.offset >= seg.p_offset && lm.vma.offset < file_end)
                || seg
                    .p_offset
                    .checked_sub(lm.vma.offset)
                    .is_some_and(|d| d < MAX_PAGE_SIZE);
            if !vma_matches {
                return None;
            }
            let vaddr = file_off.checked_sub(seg.p_offset)?.checked_add(seg.p_vaddr)?;
            contains_vaddr(seg, vaddr).then_some(vaddr)
        };
        if let Some(vaddr) = loads
            .iter()
            .filter(|s| (s.p_flags & PF_X) != 0)
            .find_map(tier2_vaddr)
            .or_else(|| loads.iter().find_map(tier2_vaddr))
        {
            let display_offset = vaddr.saturating_sub(first_load_page);
            return (vaddr, display_offset);
        }
    }

    // Tier 3: no usable `MINIDUMP_LINUX_MAPS` entry (for example, a dump carrying only
    // `MINIDUMP_MODULE_LIST`). Decide from the `PT_LOAD` layout and `module_size` whether
    // `module_base` is the image load base or the page-aligned start of an executable segment
    // split off at a gap. `MINIDUMP_MODULE_LIST` does not carry the kernel page size, so both
    // the unsplit first-load base and split segment page rounding here assume 4 KiB pages;
    // Tiers 1 and 2 handle 4 KiB, 16 KiB, and 64 KiB kernels without that assumption.
    let Some(rel) = layout.address.checked_sub(layout.module_base) else {
        return (fallback_offset, fallback_offset);
    };
    let tier3_first_load_page = first_load.p_vaddr & !MIN_PAGE_MASK;
    let cand_full = rel.checked_add(tier3_first_load_page);
    let full_seg = cand_full.and_then(|cand| {
        loads
            .iter()
            .find(|s| (s.p_flags & PF_X) != 0 && contains_vaddr(s, cand))
            .map(|seg| (cand, seg))
    });
    if let Some((cand, seg)) = full_seg {
        let needed_span =
            contiguous_run_end_4k(loads, seg).and_then(|end| end.checked_sub(tier3_first_load_page));
        if seg.p_vaddr == first_load.p_vaddr || needed_span.is_some_and(|span| layout.module_size >= span) {
            return (cand, rel);
        }
    }

    let module_base_page = layout.module_base & !MIN_PAGE_MASK;
    let split_candidate = |seg: &ElfLoadSegment| -> Option<(u64, bool, u64, bool)> {
        let seg_page = seg.p_vaddr & !MIN_PAGE_MASK;
        let vaddr = rel.checked_add(seg_page)?;
        if !contains_vaddr(seg, vaddr) {
            return None;
        }
        let seg_end = seg.p_vaddr.checked_add(seg.p_memsz)?;
        let seg_span = page_ceil_4k(seg_end)?.checked_sub(seg_page)?;
        let run_span = contiguous_run_end_4k(loads, seg)
            .and_then(page_ceil_4k)
            .and_then(|end| end.checked_sub(seg_page))
            .unwrap_or(seg_span);
        let fits = seg.p_memsz <= layout.module_size.saturating_add(MIN_PAGE_SIZE);
        let span_diff = seg_span
            .abs_diff(layout.module_size)
            .min(run_span.abs_diff(layout.module_size));
        let base_match = seg_page == module_base_page;
        Some((vaddr, fits, span_diff, base_match))
    };
    let split_match = loads
        .iter()
        .filter(|s| (s.p_flags & PF_X) != 0)
        .filter_map(split_candidate)
        .min_by_key(|&(_, fits, span_diff, base_match)| (!fits, span_diff, !base_match));
    if let Some((vaddr, _, _, _)) = split_match {
        let display_offset = vaddr.saturating_sub(tier3_first_load_page);
        return (vaddr, display_offset);
    }

    if let Some((cand, _)) = full_seg {
        return (cand, rel);
    }

    (fallback_offset, fallback_offset)
}

/// Parses `bytes` and walks the crashing thread's stack, resolving frames against `symbols`
/// (a directory of `<module>.debug` files) or the module files themselves when they exist.
///
/// # Errors
/// Not a minidump, or no crashing thread in it.
pub fn analyze(bytes: Vec<u8>, symbols: Option<&Path>) -> Result<CrashReport> {
    let dump = Minidump::read(bytes).map_err(|e| anyhow::anyhow!("not a minidump: {e}"))?;
    let linux_maps = dump
        .get_stream::<MinidumpLinuxMaps<'_>>()
        .ok()
        .map(|m| extract_linux_maps(&m))
        .unwrap_or_default();
    let provider = Symbolizer::new(simple_symbol_supplier(Vec::new()));
    let state: ProcessState = block_on(minidump_processor::process_minidump(&dump, &provider))
        .map_err(|e| anyhow::anyhow!("could not process the minidump: {e}"))?;
    let exception = state.exception_info.as_ref();
    let index = state
        .requesting_thread
        .context("the minidump names no crashing thread")?;
    let stack = state.threads.get(index).context("crashing thread missing")?;
    let mut layouts = Vec::with_capacity(stack.frames.len());
    let mut frames: Vec<Frame> = stack
        .frames
        .iter()
        .map(|f| {
            let linux_map = find_image_mapping(&linux_maps, f.instruction);
            let (module, module_base, module_size) = f.module.as_ref().map_or((String::new(), 0, 0), |m| {
                (file_name(&m.code_file()), m.base_address(), m.size())
            });
            let offset = if module.is_empty() {
                0
            } else {
                linux_map
                    .and_then(|lm| lm.image_base)
                    .and_then(|base| f.instruction.checked_sub(base))
                    .unwrap_or_else(|| f.instruction.saturating_sub(module_base))
            };
            layouts.push(FrameLayout {
                address: f.instruction,
                module_base,
                module_size,
                linux_map,
            });
            Frame {
                address: f.instruction,
                module,
                offset,
                symbol: f.function_name.clone(),
                trust: f.trust.as_str().to_owned(),
            }
        })
        .collect();
    let module_files: BTreeMap<String, PathBuf> = stack
        .frames
        .iter()
        .filter_map(|f| f.module.as_ref())
        .map(|m| (file_name(&m.code_file()), PathBuf::from(m.code_file().as_ref())))
        .collect();
    symbolize(&mut frames, &layouts, symbols, &module_files);
    let main_module = state.modules.main_module().map(|m| {
        (
            m.code_file().into_owned(),
            m.code_identifier()
                .map_or_else(|| "unknown".to_owned(), |id| id.to_string()),
        )
    });
    Ok(CrashReport {
        reason: exception.map_or_else(|| "no exception record".to_owned(), |e| e.reason.to_string()),
        address: exception.map_or(0, |e| e.address.0),
        thread_id: stack.thread_id,
        thread_name: stack.thread_name.clone(),
        frames,
        main_module,
        threads: state.threads.len(),
    })
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map_or_else(|| path.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// Resolves frames with `addr2line`, one call per module. For ELF binaries and split `.debug`
/// symbol files, instruction addresses are translated to ELF virtual addresses using
/// `MINIDUMP_LINUX_MAPS` and the file's `PT_LOAD` program headers (ADR-13657), handling linkers
/// that leave a page gap between read-only and executable segments.
fn symbolize(
    frames: &mut [Frame],
    layouts: &[FrameLayout],
    symbols: Option<&Path>,
    module_files: &BTreeMap<String, PathBuf>,
) {
    let mut by_module: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, f) in frames.iter().enumerate() {
        if !f.module.is_empty() {
            by_module.entry(f.module.clone()).or_default().push(i);
        }
    }
    for (module, indices) in by_module {
        let candidates = [
            symbols.map(|d| d.join(format!("{module}.debug"))),
            symbols.map(|d| d.join(&module)),
            module_files.get(&module).cloned(),
        ];
        let Some(file) = candidates.into_iter().flatten().find(|p| p.is_file()) else {
            continue;
        };
        let loads = read_elf_load_segments(&file).unwrap_or_default();
        let mut cmd = Command::new("addr2line");
        cmd.arg("-C").arg("-f").arg("-i").arg("-a").arg("-e").arg(&file);
        let mut resolved_indices = Vec::with_capacity(indices.len());
        for &i in &indices {
            let Some(layout) = layouts.get(i) else {
                continue;
            };
            let (vaddr, display_offset) = resolve_elf_addresses(layout, &loads);
            if let Some(frame) = frames.get_mut(i) {
                frame.offset = display_offset;
            }
            resolved_indices.push(i);
            cmd.arg(format!("{vaddr:#x}"));
        }
        let Ok(out) = cmd.output() else {
            eprintln!("note: `addr2line` (binutils) is not installed; frames stay unresolved");
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        // `-a` prints the address, then (function, file:line) pairs: more than one when inlined.
        let mut groups: Vec<Vec<String>> = Vec::new();
        for line in text.lines() {
            if let Some(hex) = line.strip_prefix("0x")
                && !hex.is_empty()
                && hex.chars().all(|c| c.is_ascii_hexdigit())
            {
                groups.push(Vec::new());
            } else if let Some(g) = groups.last_mut() {
                g.push(line.to_owned());
            }
        }
        for (&i, group) in resolved_indices.iter().zip(groups) {
            let pairs: Vec<String> = group
                .chunks(2)
                .filter_map(|p| {
                    let func = p.first().filter(|f| f.as_str() != "??")?;
                    let loc = p.get(1).map_or("??", String::as_str);
                    Some(format!("{func} at {loc}"))
                })
                .collect();
            if !pairs.is_empty()
                && let Some(frame) = frames.get_mut(i)
            {
                frame.symbol = Some(pairs.join(" <- inlined into "));
            }
        }
    }
}

/// `cargo xtask minidump`.
///
/// # Errors
/// Unreadable or invalid dump.
pub fn run(path: &Path, symbols: Option<&Path>) -> Result<std::process::ExitCode> {
    let report = analyze(load_dump_bytes(path)?, symbols)?;
    print!("{}", report.text());
    if report
        .main_module
        .as_ref()
        .is_some_and(|(file, _)| file.to_lowercase().ends_with(".exe"))
    {
        println!(
            "\nnote: this is a Windows dump. `addr2line` cannot read PDBs, so frames stay module+offset. For \
             function names convert the release's `symbols/<name>.pdb` with `dump_syms` and walk the dump \
             with `minidump-stackwalk --symbols-path` (see the Feedback chapter, \"Reading a Windows minidump\")"
        );
    } else if symbols.is_none() {
        println!(
            "\nnote: pass --symbols <package>/symbols (the release's `symbols/<binary>.debug`) to resolve \
             shipped, stripped builds"
        );
    }
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use goblin::elf::program_header::{PF_R, PF_W};

    use super::*;

    /// Builds a minimal little-endian ELF64 image containing only the ELF header and `PT_LOAD`
    /// program headers matching `segments`.
    fn synthetic_elf64(segments: &[ElfLoadSegment]) -> Vec<u8> {
        let phoff = 64usize;
        let phentsize = 56usize;
        let mut bytes = vec![0u8; phoff + segments.len() * phentsize];
        // e_ident: magic, ELFCLASS64, ELFDATA2LSB, EV_CURRENT
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        // e_type = ET_DYN (3), e_machine = EM_X86_64 (62), e_version = 1
        bytes[16..18].copy_from_slice(&3u16.to_le_bytes());
        bytes[18..20].copy_from_slice(&62u16.to_le_bytes());
        bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
        // e_phoff, e_ehsize (64), e_phentsize (56), e_phnum
        bytes[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&(phentsize as u16).to_le_bytes());
        bytes[56..58].copy_from_slice(&(segments.len() as u16).to_le_bytes());
        for (i, seg) in segments.iter().enumerate() {
            let at = phoff + i * phentsize;
            bytes[at..at + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&seg.p_flags.to_le_bytes());
            bytes[at + 8..at + 16].copy_from_slice(&seg.p_offset.to_le_bytes());
            bytes[at + 16..at + 24].copy_from_slice(&seg.p_vaddr.to_le_bytes());
            bytes[at + 24..at + 32].copy_from_slice(&seg.p_vaddr.to_le_bytes());
            bytes[at + 32..at + 40].copy_from_slice(&seg.p_filesz.to_le_bytes());
            bytes[at + 40..at + 48].copy_from_slice(&seg.p_memsz.to_le_bytes());
            bytes[at + 48..at + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        }
        bytes
    }

    fn split_pie_segments() -> Vec<ElfLoadSegment> {
        vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_0000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
        ]
    }

    #[test]
    fn split_segment_layout_resolves_true_vaddr_from_linux_maps_and_elf() {
        let dir = regia_test_utils::unique_temp_dir("minidump-split-elf");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let elf_path = dir.join("split_pie");
        let expected = split_pie_segments();
        regia_test_utils::write_atomic(&elf_path, &synthetic_elf64(&expected)).expect("write elf");

        let loads = read_elf_load_segments(&elf_path).expect("parse ELF PT_LOAD");
        assert_eq!(loads, expected);

        let base = 0x55a1_0000_0000u64;
        // One-page unmapped gap at [base + 0xf00000, base + 0xf01000).
        let maps = vec![
            LinuxMap {
                start: base,
                end: base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 42,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_1000,
                end: base + 0x0110_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 42,
                is_guard: false,
            },
        ];
        // Fault at vaddr 0xf04980; minidump-writer recorded base_address = start of LOAD R E.
        let addr = base + 0x00f0_4980;
        let layout = FrameLayout {
            address: addr,
            module_base: base + 0x00f0_1000,
            module_size: 0x0020_0000,
            linux_map: find_image_mapping(&maps, addr),
        };
        assert_eq!(layout.linux_map.and_then(|m| m.image_base), Some(base));
        assert_eq!(resolve_elf_addresses(&layout, &loads), (0x00f0_4980, 0x00f0_4980));

        // Without the `offset == 0` mapping, Tier 2 still translates through `p_offset -> p_vaddr`.
        let vma_only = FrameLayout {
            linux_map: find_image_mapping(&maps[1..], addr),
            ..layout
        };
        assert_eq!(vma_only.linux_map.and_then(|m| m.image_base), None);
        assert_eq!(
            resolve_elf_addresses(&vma_only, &loads),
            (0x00f0_4980, 0x00f0_4980)
        );

        // Without `MINIDUMP_LINUX_MAPS`, Tier 3 maps the split module offset onto `LOAD R E`.
        let no_maps = FrameLayout {
            linux_map: None,
            ..layout
        };
        assert_eq!(
            resolve_elf_addresses(&no_maps, &loads),
            (0x00f0_4980, 0x00f0_4980)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_debug_file_with_collapsed_offsets_still_resolves() {
        // `objcopy --only-keep-debug` turns allocatable sections into SHT_NOBITS, collapsing
        // `p_offset` and zeroing `p_filesz` while keeping `p_vaddr` and `p_memsz`.
        let debug_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x3ac,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let maps = vec![
            LinuxMap {
                start: base,
                end: base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 99,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_1000,
                end: base + 0x0110_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 99,
                is_guard: false,
            },
        ];
        let addr = base + 0x00f0_4980;
        let with_maps = FrameLayout {
            address: addr,
            module_base: base + 0x00f0_1000,
            module_size: 0x0020_0000,
            linux_map: find_image_mapping(&maps, addr),
        };
        assert_eq!(
            resolve_elf_addresses(&with_maps, &debug_loads),
            (0x00f0_4980, 0x00f0_4980)
        );

        let without_maps = FrameLayout {
            linux_map: None,
            ..with_maps
        };
        assert_eq!(
            resolve_elf_addresses(&without_maps, &debug_loads),
            (0x00f0_4980, 0x00f0_4980)
        );
    }

    #[test]
    fn huge_split_text_segment_disambiguates_split_vs_contiguous() {
        // `LOAD R E` (32 MiB) is wider than `LOAD R` (15 MiB), so a raw offset of `0x1003980`
        // inside the split segment also lands inside `[0xf01000, 0x2f01000)`.
        let loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_0000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0x0200_0000,
                p_memsz: 0x0200_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let addr = base + 0x01f0_4980;
        let maps = vec![
            LinuxMap {
                start: base,
                end: base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 7,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_1000,
                end: base + 0x02f0_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 7,
                is_guard: false,
            },
        ];
        let split_with_maps = FrameLayout {
            address: addr,
            module_base: base + 0x00f0_1000,
            module_size: 0x0200_0000,
            linux_map: find_image_mapping(&maps, addr),
        };
        assert_eq!(
            resolve_elf_addresses(&split_with_maps, &loads),
            (0x01f0_4980, 0x01f0_4980)
        );

        // Even without `LinuxMaps`, `module_size` (0x200_0000) is smaller than `0x2f0_1000`, so
        // Tier 3 identifies the split base rather than misreading `0x1003980` as a full vaddr.
        let split_no_maps = FrameLayout {
            linux_map: None,
            ..split_with_maps
        };
        assert_eq!(
            resolve_elf_addresses(&split_no_maps, &loads),
            (0x01f0_4980, 0x01f0_4980)
        );

        // When mappings are contiguous and merged, `module_base == base` and `module_size` spans
        // the whole image.
        let contiguous = FrameLayout {
            address: addr,
            module_base: base,
            module_size: 0x02f0_1000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&contiguous, &loads),
            (0x01f0_4980, 0x01f0_4980)
        );
    }

    #[test]
    fn non_pie_guard_pages_unaligned_segments_and_unrelated_mmaps_behave_safely() {
        // Non-PIE ET_EXEC starting at 0x400000 with a gap before LOAD R E at 0x1301000.
        let exec_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0x0040_0000,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_0000,
                p_vaddr: 0x0130_1000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let exec_maps = vec![
            LinuxMap {
                start: 0x0040_0000,
                end: 0x0130_0000,
                offset: 0,
                dev: (8, 1),
                inode: 5,
                is_guard: false,
            },
            // Guard page inside the reservation should not break the backward walk.
            LinuxMap {
                start: 0x0130_0000,
                end: 0x0130_1000,
                offset: 0,
                dev: (0, 0),
                inode: 0,
                is_guard: true,
            },
            LinuxMap {
                start: 0x0130_1000,
                end: 0x0140_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 5,
                is_guard: false,
            },
        ];
        let exec_layout = FrameLayout {
            address: 0x0130_4980,
            module_base: 0x0130_1000,
            module_size: 0x0010_0000,
            linux_map: find_image_mapping(&exec_maps, 0x0130_4980),
        };
        assert_eq!(
            resolve_elf_addresses(&exec_layout, &exec_loads),
            (0x0130_4980, 0x00f0_4980)
        );

        // Non-page-aligned `p_offset` / `p_vaddr` (`0xefffd0` / `0xf00fd0`).
        let unaligned_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00ef_ffd0,
                p_vaddr: 0x00f0_0fd0,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let unaligned_maps = vec![
            LinuxMap {
                start: base,
                end: base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 11,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_0000,
                end: base + 0x0110_1000,
                offset: 0x00ef_f000,
                dev: (8, 1),
                inode: 11,
                is_guard: false,
            },
        ];
        let unaligned_layout = FrameLayout {
            address: base + 0x00f0_4980,
            module_base: base + 0x00f0_0000,
            module_size: 0x0020_1000,
            linux_map: find_image_mapping(&unaligned_maps, base + 0x00f0_4980),
        };
        assert_eq!(
            resolve_elf_addresses(&unaligned_layout, &unaligned_loads),
            (0x00f0_4980, 0x00f0_4980)
        );

        // An unrelated earlier mmap of the same inode separated by another file must not be chosen
        // as `image_base`.
        let separated_maps = vec![
            LinuxMap {
                start: 0x1000_0000,
                end: 0x1001_0000,
                offset: 0,
                dev: (8, 1),
                inode: 42,
                is_guard: false,
            },
            LinuxMap {
                start: 0x4000_0000,
                end: 0x4001_0000,
                offset: 0,
                dev: (8, 1),
                inode: 999,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_1000,
                end: base + 0x0110_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 42,
                is_guard: false,
            },
        ];
        let separated = find_image_mapping(&separated_maps, base + 0x00f0_4980).expect("vma");
        assert_eq!(separated.image_base, None);
        // Tier 2 still resolves via `vma.offset` + full ELF `PT_LOAD`.
        let separated_layout = FrameLayout {
            address: base + 0x00f0_4980,
            module_base: base + 0x00f0_1000,
            module_size: 0x0020_0000,
            linux_map: Some(separated),
        };
        assert_eq!(
            resolve_elf_addresses(&separated_layout, &split_pie_segments()),
            (0x00f0_4980, 0x00f0_4980)
        );

        // Non-ELF (e.g. Windows PE): empty `loads` preserves raw `address - module_base`.
        let pe_layout = FrameLayout {
            address: 0x7ff6_1000_4321,
            module_base: 0x7ff6_1000_0000,
            module_size: 0x0010_0000,
            linux_map: None,
        };
        assert_eq!(resolve_elf_addresses(&pe_layout, &[]), (0x4321, 0x4321));
    }

    #[test]
    fn tier2_overflow_in_untrusted_elf_does_not_panic_and_falls_through() {
        // Malformed ELF with `p_vaddr = u64::MAX` would overflow `(file_off - p_offset) + p_vaddr`
        // in Tier 2; untrusted values must fall through without panicking.
        let malformed_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x1000,
                p_memsz: 0x1000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: u64::MAX,
                p_filesz: 0x2000,
                p_memsz: 0x2000,
                p_flags: PF_R | PF_X,
            },
        ];
        let vma = LinuxMap {
            start: 0x55a1_0000_1000,
            end: 0x55a1_0000_3000,
            offset: 0x1000,
            dev: (8, 1),
            inode: 77,
            is_guard: false,
        };
        let layout = FrameLayout {
            address: 0x55a1_0000_1001,
            module_base: 0x55a1_0000_1000,
            module_size: 0x2000,
            linux_map: Some(LinuxAddressInfo {
                vma,
                image_base: None,
            }),
        };
        assert_eq!(resolve_elf_addresses(&layout, &malformed_loads), (1, 1));

        // Overflowing `delta + vma.offset` in Tier 2 must fall through to Tier 3 instead of
        // clamping to `u64::MAX`.
        let valid_loads = split_pie_segments();
        let overflow_vma = LinuxMap {
            start: 0x55a1_00f0_1000,
            end: 0x55a1_0110_1000,
            offset: u64::MAX - 0x10,
            dev: (8, 1),
            inode: 78,
            is_guard: false,
        };
        let overflow_layout = FrameLayout {
            address: 0x55a1_00f0_4980,
            module_base: 0x55a1_00f0_1000,
            module_size: 0x0020_0000,
            linux_map: Some(LinuxAddressInfo {
                vma: overflow_vma,
                image_base: None,
            }),
        };
        assert_eq!(
            resolve_elf_addresses(&overflow_layout, &valid_loads),
            (0x00f0_4980, 0x00f0_4980)
        );

        // Overflowing `p_vaddr + p_memsz`, `p_offset + p_filesz`, `address < image_base`, and
        // `address < module_base` must all avoid panicking and fall back safely.
        let bad_extents = vec![ElfLoadSegment {
            p_offset: u64::MAX - 0x100,
            p_vaddr: u64::MAX - 0x100,
            p_filesz: 0x1000,
            p_memsz: 0x1000,
            p_flags: PF_R | PF_X,
        }];
        let underflow_layout = FrameLayout {
            address: 0x1000,
            module_base: 0x2000,
            module_size: 0x4000,
            linux_map: Some(LinuxAddressInfo {
                vma: LinuxMap {
                    start: 0x2000,
                    end: 0x6000,
                    offset: 0x1000,
                    dev: (8, 1),
                    inode: 79,
                    is_guard: false,
                },
                image_base: Some(0x3000),
            }),
        };
        assert_eq!(resolve_elf_addresses(&underflow_layout, &bad_extents), (0, 0));
    }

    #[test]
    fn sub_vma_split_inside_single_pt_load_resolves_in_tier1_and_tier2() {
        // A single `LOAD R E` segment split into two VMAs (e.g. by `mprotect` or hugepage text
        // remapping): a frame in the second sub-VMA must still resolve in Tier 1 and Tier 2.
        let loads = split_pie_segments();
        let base = 0x55a1_0000_0000u64;
        let maps = vec![
            LinuxMap {
                start: base,
                end: base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 61,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x00f0_1000,
                end: base + 0x0100_0000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 61,
                is_guard: false,
            },
            LinuxMap {
                start: base + 0x0100_0000,
                end: base + 0x0110_1000,
                offset: 0x00ff_f000,
                dev: (8, 1),
                inode: 61,
                is_guard: false,
            },
        ];
        let addr = base + 0x0100_1234;
        let tier1_layout = FrameLayout {
            address: addr,
            module_base: base + 0x0100_0000,
            module_size: 0x0010_1000,
            linux_map: find_image_mapping(&maps, addr),
        };
        assert_eq!(tier1_layout.linux_map.and_then(|m| m.image_base), Some(base));
        assert_eq!(
            resolve_elf_addresses(&tier1_layout, &loads),
            (0x0100_1234, 0x0100_1234)
        );

        // Tier 2 (no `offset == 0` mapping) must also resolve the sub-VMA via `vma.offset`.
        let tier2_layout = FrameLayout {
            linux_map: find_image_mapping(&maps[2..], addr),
            ..tier1_layout
        };
        assert_eq!(tier2_layout.linux_map.and_then(|m| m.image_base), None);
        assert_eq!(
            resolve_elf_addresses(&tier2_layout, &loads),
            (0x0100_1234, 0x0100_1234)
        );

        // Split `.debug` file (collapsed `p_offset`, `p_filesz == 0`) still resolves sub-VMA in
        // Tier 1.
        let debug_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x3ac,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        assert_eq!(
            resolve_elf_addresses(&tier1_layout, &debug_loads),
            (0x0100_1234, 0x0100_1234)
        );
    }

    #[test]
    fn non_4k_page_size_first_load_uses_congruence_base() {
        // Non-PIE binary with `first_load.p_vaddr = 0x40_1000, p_offset = 0x1000` mapped on a
        // 16 KiB or 64 KiB kernel: the kernel aligns down to `0x40_0000` at file offset `0`.
        let loads = vec![
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x0040_1000,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_1000,
                p_vaddr: 0x0131_1000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        // 16 KiB kernel rounds `LOAD R` down to `0x0040_0000` (offset 0) and `LOAD R E` down to
        // `0x0131_0000` (offset `0x00f0_0000`).
        let maps = vec![
            LinuxMap {
                start: 0x0040_0000,
                end: 0x0130_4000,
                offset: 0,
                dev: (8, 1),
                inode: 81,
                is_guard: false,
            },
            LinuxMap {
                start: 0x0131_0000,
                end: 0x0141_4000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 81,
                is_guard: false,
            },
        ];
        let addr = 0x0131_4980;
        let layout = FrameLayout {
            address: addr,
            module_base: 0x0131_0000,
            module_size: 0x0010_4000,
            linux_map: find_image_mapping(&maps, addr),
        };
        assert_eq!(resolve_elf_addresses(&layout, &loads), (0x0131_4980, 0x00f1_4980));

        // 64 KiB kernel with `first_load.p_vaddr = 0x40_4000, p_offset = 0x4000` mapped at
        // `0x40_0000` (`offset = 0`).
        let loads_64k = vec![
            ElfLoadSegment {
                p_offset: 0x4000,
                p_vaddr: 0x0040_4000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0010_4000,
                p_vaddr: 0x0051_4000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let maps_64k = vec![
            LinuxMap {
                start: 0x0040_0000,
                end: 0x0051_0000,
                offset: 0,
                dev: (8, 1),
                inode: 82,
                is_guard: false,
            },
            LinuxMap {
                start: 0x0051_0000,
                end: 0x0062_0000,
                offset: 0x0010_0000,
                dev: (8, 1),
                inode: 82,
                is_guard: false,
            },
        ];
        let layout_64k = FrameLayout {
            address: 0x0051_6789,
            module_base: 0x0051_0000,
            module_size: 0x0011_0000,
            linux_map: find_image_mapping(&maps_64k, 0x0051_6789),
        };
        assert_eq!(
            resolve_elf_addresses(&layout_64k, &loads_64k),
            (0x0051_6789, 0x0011_6789)
        );

        // `.debug` file with unaligned collapsed `p_offset` (`0x200`) falls back to 4 KiB mask.
        let debug_first = ElfLoadSegment {
            p_offset: 0x200,
            p_vaddr: 0x0040_0000,
            p_filesz: 0,
            p_memsz: 0x1000,
            p_flags: PF_R,
        };
        assert_eq!(first_load_image_base(&debug_first), 0x0040_0000);
    }

    #[test]
    fn tier3_split_exec_merged_with_adjacent_rw_resolves_split_vaddr() {
        // 3-segment ELF with a gap after `LOAD R` and an adjacent `LOAD RW` after `LOAD R E`.
        // `minidump-writer` merges `LOAD R E + LOAD RW` into a 48 MiB split module starting at
        // `base + 0xf01000`, which exceeds `LOAD R + LOAD R E` (47 MiB) but is smaller than the
        // full image (63 MiB).
        let loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_0000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0x0200_0000,
                p_memsz: 0x0200_0000,
                p_flags: PF_R | PF_X,
            },
            ElfLoadSegment {
                p_offset: 0x02f0_0000,
                p_vaddr: 0x02f0_1000,
                p_filesz: 0x0100_0000,
                p_memsz: 0x0100_0000,
                p_flags: PF_R | PF_W,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let addr = base + 0x01f0_4980;
        let split_merged_rw = FrameLayout {
            address: addr,
            module_base: base + 0x00f0_1000,
            module_size: 0x0300_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&split_merged_rw, &loads),
            (0x01f0_4980, 0x01f0_4980)
        );

        // Truly unsplit full image still resolves via `cand_full`.
        let full_image = FrameLayout {
            address: addr,
            module_base: base,
            module_size: 0x03f0_1000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&full_image, &loads),
            (0x01f0_4980, 0x01f0_4980)
        );
    }

    #[test]
    fn tier3_multi_exec_segments_selects_segment_matching_module_size() {
        // Binary with two split `PF_X` segments (2 MiB hot `.text` and 3 MiB cold `.text`): a
        // crash in the larger second segment (`module_size = 0x30_0000`) must select the second
        // segment rather than the first smaller one.
        let loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0010_0000,
                p_vaddr: 0x0020_0000,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
            ElfLoadSegment {
                p_offset: 0x0030_0000,
                p_vaddr: 0x0050_0000,
                p_filesz: 0x0030_0000,
                p_memsz: 0x0030_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let cold_crash = FrameLayout {
            address: base + 0x0060_1234,
            module_base: base + 0x0050_0000,
            module_size: 0x0030_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&cold_crash, &loads),
            (0x0060_1234, 0x0060_1234)
        );

        let hot_crash = FrameLayout {
            address: base + 0x0030_1234,
            module_base: base + 0x0020_0000,
            module_size: 0x0020_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&hot_crash, &loads),
            (0x0030_1234, 0x0030_1234)
        );
    }

    #[test]
    fn read_elf_load_segments_rejects_malformed_inputs() {
        let dir = regia_test_utils::unique_temp_dir("minidump-malformed-elf");
        std::fs::create_dir_all(&dir).expect("temp dir");

        let check_none = |name: &str, bytes: &[u8]| {
            let p = dir.join(name);
            regia_test_utils::write_atomic(&p, bytes).expect("write malformed");
            assert_eq!(read_elf_load_segments(&p), None, "{name}");
        };

        // Empty file, truncated header, invalid magic.
        check_none("empty", b"");
        check_none("truncated", b"\x7fELF\x02\x01\x01");
        check_none("not_elf", &[b'M', b'Z', 0, 0, 0, 0, 0, 0]);

        // Valid ELF64 header with `e_phnum == 0`.
        let base_elf = synthetic_elf64(&split_pie_segments());
        let mut zero_phnum = base_elf.clone();
        zero_phnum[56..58].copy_from_slice(&0u16.to_le_bytes());
        check_none("zero_phnum", &zero_phnum);

        // Wrong `e_phentsize`.
        let mut bad_entsize = base_elf.clone();
        bad_entsize[54..56].copy_from_slice(&32u16.to_le_bytes());
        check_none("bad_entsize", &bad_entsize);

        // Oversized `e_phnum` exceeding the 1 MiB cap (`20000 * 56 = 1_120_000 > 1 MiB`).
        let mut huge_phnum = base_elf.clone();
        huge_phnum[56..58].copy_from_slice(&20_000u16.to_le_bytes());
        check_none("huge_phnum", &huge_phnum);

        // `e_phoff` pointing past EOF.
        let mut past_eof = base_elf;
        past_eof[32..40].copy_from_slice(&0x1000_0000u64.to_le_bytes());
        check_none("phoff_past_eof", &past_eof);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier2_rejects_split_debug_collapsed_offsets_and_falls_through_to_tier3() {
        // Without `image_base` (`maps[1..]`), Tier 2 sees `vma.offset = 0xf00000` against a split
        // `.debug` file whose `LOAD R E` has `p_filesz = 0` and collapsed `p_offset = 0x1000`.
        // Tier 2 must reject the `.debug` segment and fall through to Tier 3.
        let debug_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x3ac,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let base = 0x55a1_0000_0000u64;
        let vma = LinuxMap {
            start: base + 0x00f0_1000,
            end: base + 0x0110_1000,
            offset: 0x00f0_0000,
            dev: (8, 1),
            inode: 99,
            is_guard: false,
        };
        let layout = FrameLayout {
            address: base + 0x00f0_4980,
            module_base: base + 0x00f0_1000,
            module_size: 0x0020_0000,
            linux_map: Some(LinuxAddressInfo {
                vma,
                image_base: None,
            }),
        };
        assert_eq!(
            resolve_elf_addresses(&layout, &debug_loads),
            (0x00f0_4980, 0x00f0_4980)
        );
    }

    #[test]
    fn unsplit_single_segment_four_segment_and_negative_bias_prelinked_resolve() {
        // 1. Unsplit single-segment `LOAD R E` at `offset == 0` with `MINIDUMP_LINUX_MAPS`.
        let single_loads = vec![ElfLoadSegment {
            p_offset: 0,
            p_vaddr: 0,
            p_filesz: 0x0008_0000,
            p_memsz: 0x0008_0000,
            p_flags: PF_R | PF_X,
        }];
        let base = 0x7f10_0000_0000u64;
        let single_maps = vec![LinuxMap {
            start: base,
            end: base + 0x0008_0000,
            offset: 0,
            dev: (8, 1),
            inode: 31,
            is_guard: false,
        }];
        let single_layout = FrameLayout {
            address: base + 0x1234,
            module_base: base,
            module_size: 0x0008_0000,
            linux_map: find_image_mapping(&single_maps, base + 0x1234),
        };
        assert_eq!(
            resolve_elf_addresses(&single_layout, &single_loads),
            (0x1234, 0x1234)
        );

        // 2. Prelinked `ET_DYN` loaded below `first_load.p_vaddr` (negative load bias).
        let prelinked_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0x0040_0000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0010_0000,
                p_vaddr: 0x0050_1000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let low_base = 0x0020_0000u64;
        let prelinked_maps = vec![
            LinuxMap {
                start: low_base,
                end: low_base + 0x0010_0000,
                offset: 0,
                dev: (8, 1),
                inode: 32,
                is_guard: false,
            },
            LinuxMap {
                start: low_base + 0x0010_1000,
                end: low_base + 0x0020_1000,
                offset: 0x0010_0000,
                dev: (8, 1),
                inode: 32,
                is_guard: false,
            },
        ];
        let prelinked_addr = low_base + 0x0010_4980;
        let prelinked_layout = FrameLayout {
            address: prelinked_addr,
            module_base: low_base + 0x0010_1000,
            module_size: 0x0010_0000,
            linux_map: find_image_mapping(&prelinked_maps, prelinked_addr),
        };
        assert_eq!(
            resolve_elf_addresses(&prelinked_layout, &prelinked_loads),
            (0x0050_4980, 0x0010_4980)
        );

        // 3. Realistic 4-segment ELF (`LOAD R`, `LOAD R E`, `LOAD RW` RELRO, `LOAD RW` data+bss)
        //    exercised across Tiers 1, 2, and 3 (including unsplit with anonymous `.bss` tail).
        let four_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x00ef_ffd0,
                p_memsz: 0x00ef_ffd0,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x00f0_0000,
                p_vaddr: 0x00f0_1000,
                p_filesz: 0x0200_0000,
                p_memsz: 0x0200_0000,
                p_flags: PF_R | PF_X,
            },
            ElfLoadSegment {
                p_offset: 0x02f0_0000,
                p_vaddr: 0x02f0_1000,
                p_filesz: 0x0040_0000,
                p_memsz: 0x0040_0000,
                p_flags: PF_R | PF_W,
            },
            ElfLoadSegment {
                p_offset: 0x0330_0000,
                p_vaddr: 0x0330_1000,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0100_0000, // 14 MiB anonymous `.bss` tail not file-backed
                p_flags: PF_R | PF_W,
            },
        ];
        let img_base = 0x55a1_0000_0000u64;
        let addr = img_base + 0x01f0_4980;
        let four_maps = vec![
            LinuxMap {
                start: img_base,
                end: img_base + 0x00f0_0000,
                offset: 0,
                dev: (8, 1),
                inode: 33,
                is_guard: false,
            },
            LinuxMap {
                start: img_base + 0x00f0_1000,
                end: img_base + 0x02f0_1000,
                offset: 0x00f0_0000,
                dev: (8, 1),
                inode: 33,
                is_guard: false,
            },
            LinuxMap {
                start: img_base + 0x02f0_1000,
                end: img_base + 0x0330_1000,
                offset: 0x02f0_0000,
                dev: (8, 1),
                inode: 33,
                is_guard: false,
            },
            LinuxMap {
                start: img_base + 0x0330_1000,
                end: img_base + 0x0350_1000,
                offset: 0x0330_0000,
                dev: (8, 1),
                inode: 33,
                is_guard: false,
            },
        ];
        // Tier 1.
        let t1 = FrameLayout {
            address: addr,
            module_base: img_base + 0x00f0_1000,
            module_size: 0x0260_0000,
            linux_map: find_image_mapping(&four_maps, addr),
        };
        assert_eq!(
            resolve_elf_addresses(&t1, &four_loads),
            (0x01f0_4980, 0x01f0_4980)
        );
        // Tier 2.
        let t2 = FrameLayout {
            linux_map: find_image_mapping(&four_maps[1..], addr),
            ..t1
        };
        assert_eq!(
            resolve_elf_addresses(&t2, &four_loads),
            (0x01f0_4980, 0x01f0_4980)
        );
        // Tier 3 split (`LOAD R E + RELRO + file-backed data` = 0x260_0000 < full file-backed 0x350_1000).
        let t3_split = FrameLayout {
            linux_map: None,
            ..t1
        };
        assert_eq!(
            resolve_elf_addresses(&t3_split, &four_loads),
            (0x01f0_4980, 0x01f0_4980)
        );
        // Tier 3 unsplit with anonymous `.bss` tail excluded from `module_size` (0x350_1000).
        let t3_unsplit = FrameLayout {
            address: addr,
            module_base: img_base,
            module_size: 0x0350_1000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&t3_unsplit, &four_loads),
            (0x01f0_4980, 0x01f0_4980)
        );
    }

    #[test]
    fn tier3_nonzero_first_load_offset_uses_4k_vaddr_page() {
        // Without `MINIDUMP_LINUX_MAPS`, Tier 3 assumes 4 KiB pages, so an unsplit module starts
        // at `first_load.p_vaddr & !MIN_PAGE_MASK` rather than `p_vaddr - p_offset`.
        let single_loads = vec![ElfLoadSegment {
            p_offset: 0x1000,
            p_vaddr: 0x0040_1000,
            p_filesz: 0x0020_0000,
            p_memsz: 0x0020_0000,
            p_flags: PF_R | PF_X,
        }];
        let single_layout = FrameLayout {
            address: 0x0040_2000,
            module_base: 0x0040_1000,
            module_size: 0x0020_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&single_layout, &single_loads),
            (0x0040_2000, 0x1000)
        );

        // Unsplit two-segment image where `first_load` has `p_offset = 0x1000` and the crash lies
        // in a later `PF_X` segment: `needed_span` is measured from `0x40_1000`, so `module_size =
        // 0x30_000` matches the unsplit image rather than falling into the split branch.
        let two_loads = vec![
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x0040_1000,
                p_filesz: 0x0001_0000,
                p_memsz: 0x0001_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0001_1000,
                p_vaddr: 0x0041_1000,
                p_filesz: 0x0002_0000,
                p_memsz: 0x0002_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let unsplit_mid = FrameLayout {
            address: 0x0042_0000,
            module_base: 0x0040_1000,
            module_size: 0x0003_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&unsplit_mid, &two_loads),
            (0x0042_0000, 0x0001_f000)
        );
        let unsplit_later = FrameLayout {
            address: 0x0042_1000,
            ..unsplit_mid
        };
        assert_eq!(
            resolve_elf_addresses(&unsplit_later, &two_loads),
            (0x0042_1000, 0x0002_0000)
        );

        // Split `PF_X` after a gap: `display_offset` is measured from `0x40_1000` (the 4 KiB
        // page of `first_load.p_vaddr`), matching the unsplit image base in Tier 3.
        let split_loads = vec![
            ElfLoadSegment {
                p_offset: 0x1000,
                p_vaddr: 0x0040_1000,
                p_filesz: 0x0001_0000,
                p_memsz: 0x0001_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0001_1000,
                p_vaddr: 0x0041_2000,
                p_filesz: 0x0002_0000,
                p_memsz: 0x0002_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let split_later = FrameLayout {
            address: 0x0041_5000,
            module_base: 0x0041_2000,
            module_size: 0x0002_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&split_later, &split_loads),
            (0x0041_5000, 0x0001_4000)
        );
    }

    #[test]
    fn tier3_multi_exec_span_tie_prefers_matching_base_then_program_header_order() {
        // Hot `PF_X` (1 MiB) + adjacent `PF_R | PF_W` (2 MiB file-backed) gives `run_span = 3 MiB`,
        // tying cold `PF_X` (3 MiB) on `span_diff == 0`.
        let pie_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0010_0000,
                p_vaddr: 0x0020_0000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
            ElfLoadSegment {
                p_offset: 0x0020_0000,
                p_vaddr: 0x0030_0000,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_W,
            },
            ElfLoadSegment {
                p_offset: 0x0040_0000,
                p_vaddr: 0x0060_0000,
                p_filesz: 0x0030_0000,
                p_memsz: 0x0030_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        // On a PIE dump with an ASLR base, `module_base` matches no ELF `p_vaddr`, so an equal
        // `span_diff` tie preserves ELF program-header order (resolving a hot-segment crash to the
        // first `PF_X` segment). Offsets beyond the hot segment's `p_memsz` still resolve to cold.
        let base = 0x55a1_0000_0000u64;
        let pie_hot = FrameLayout {
            address: base + 0x0020_0100,
            module_base: base + 0x0020_0000,
            module_size: 0x0030_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&pie_hot, &pie_loads),
            (0x0020_0100, 0x0020_0100)
        );
        let pie_cold_past_hot = FrameLayout {
            address: base + 0x0075_0100,
            module_base: base + 0x0060_0000,
            module_size: 0x0030_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&pie_cold_past_hot, &pie_loads),
            (0x0075_0100, 0x0075_0100)
        );

        // For non-PIE binaries, an exact 4 KiB-aligned `module_base` match breaks the tie in favor
        // of the mapped segment (both cold and hot-merged-with-RW).
        let exec_loads = vec![
            ElfLoadSegment {
                p_offset: 0,
                p_vaddr: 0x0010_0000,
                p_filesz: 0x0008_0000,
                p_memsz: 0x0008_0000,
                p_flags: PF_R,
            },
            ElfLoadSegment {
                p_offset: 0x0010_0000,
                p_vaddr: 0x0020_0000,
                p_filesz: 0x0010_0000,
                p_memsz: 0x0010_0000,
                p_flags: PF_R | PF_X,
            },
            ElfLoadSegment {
                p_offset: 0x0020_0000,
                p_vaddr: 0x0030_0000,
                p_filesz: 0x0020_0000,
                p_memsz: 0x0020_0000,
                p_flags: PF_R | PF_W,
            },
            ElfLoadSegment {
                p_offset: 0x0040_0000,
                p_vaddr: 0x0060_0000,
                p_filesz: 0x0030_0000,
                p_memsz: 0x0030_0000,
                p_flags: PF_R | PF_X,
            },
        ];
        let exec_cold = FrameLayout {
            address: 0x0060_0100,
            module_base: 0x0060_0000,
            module_size: 0x0030_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&exec_cold, &exec_loads),
            (0x0060_0100, 0x0050_0100)
        );
        let exec_hot_merged = FrameLayout {
            address: 0x0020_0100,
            module_base: 0x0020_0000,
            module_size: 0x0030_0000,
            linux_map: None,
        };
        assert_eq!(
            resolve_elf_addresses(&exec_hot_merged, &exec_loads),
            (0x0020_0100, 0x0010_0100)
        );
    }
}
