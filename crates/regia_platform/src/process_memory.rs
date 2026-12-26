// SPDX-License-Identifier: MPL-2.0
//! The process's resident memory, current and peak, from the OS: `/proc/self/status` (`VmRSS`,
//! `VmHWM`) on Linux and Android, `K32GetProcessMemoryInfo` (working set, peak working set) on
//! Windows, `proc_pid_rusage` (resident size) and `getrusage` (`ru_maxrss`) on macOS and iOS, the
//! `kern.proc.pid` sysctl (`ki_rssize`) and `getrusage` on FreeBSD (ADR-15360). Telemetry, the
//! agent's `memory.report` and the crash bundles read it through `regia_render::process_rss_bytes`,
//! so a Windows or macOS min-spec run checks a RAM budget from the engine's own numbers (ADR-5860).
//! On Windows, [`private_commit_bytes`] adds the private commit (`PrivateUsage`), which leak bars
//! read there because the working set grows and shrinks at the OS's discretion (ADR-12340).

/// Resident memory of this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemory {
    /// Bytes resident now (Linux `VmRSS`, Windows working set, macOS `ri_resident_size`, FreeBSD
    /// `ki_rssize`).
    pub resident_bytes: u64,
    /// The most bytes resident at once since the process started (Linux `VmHWM`, Windows peak
    /// working set, macOS and FreeBSD `ru_maxrss`).
    pub peak_resident_bytes: u64,
}

/// This process's resident memory; `None` where the OS gives no number (targets other than Linux,
/// FreeBSD, Android, Windows, macOS and iOS) or the query failed.
#[must_use]
pub fn process_memory() -> Option<ProcessMemory> {
    imp::process_memory()
}

/// Bytes this process has committed for its own use (Windows `PrivateUsage`, ADR-12340): resident
/// or paged out, so an OS working-set trim does not lower it. `None` off Windows or when the query
/// failed.
#[must_use]
pub fn private_commit_bytes() -> Option<u64> {
    #[cfg(windows)]
    {
        imp::private_commit_bytes()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Apple's memory accounting (ADR-10755): the footprint the OS charges the process for, and on iOS
/// how much more it may take before the system ends it (the jetsam limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryFootprint {
    /// `ri_phys_footprint` from `proc_pid_rusage`: what jetsam and Xcode's memory gauge count.
    pub footprint_bytes: u64,
    /// `os_proc_available_memory()` on iOS: bytes left before the jetsam limit; `None` on macOS.
    pub available_bytes: Option<u64>,
}

/// This process's footprint and, on iOS, its headroom; `None` off Apple platforms or when the query
/// failed.
#[must_use]
pub fn memory_footprint() -> Option<MemoryFootprint> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        imp::memory_footprint()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        None
    }
}

/// Apple's VM accounting of this process from `task_info(TASK_VM_INFO)` (ADR-12424): the parts a
/// footprint is made of, so a leak bar can show which part moved. Ledger fields are `None` when the
/// kernel returns an older revision of the struct than the one that added them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmAccounting {
    /// `phys_footprint`, the figure [`MemoryFootprint::footprint_bytes`] reports.
    pub phys_footprint: u64,
    /// `internal`: resident anonymous memory (heaps, stacks, anonymous mappings).
    pub internal: u64,
    /// `compressed`: anonymous memory held by the memory compressor.
    pub compressed: u64,
    /// `purgeable_volatile_pmap`: resident purgeable memory currently marked volatile.
    pub purgeable_volatile_pmap: u64,
    /// `ledger_phys_footprint_peak`: the largest footprint so far.
    pub footprint_peak: Option<u64>,
    /// `ledger_purgeable_nonvolatile`: purgeable memory marked non-volatile, charged to the footprint.
    pub purgeable_nonvolatile: Option<u64>,
    /// `ledger_tag_graphics_footprint`: memory tagged as graphics and charged to the footprint.
    pub graphics_footprint: Option<u64>,
    /// `ledger_tag_graphics_footprint_compressed`: the compressed part of `graphics_footprint`.
    pub graphics_footprint_compressed: Option<u64>,
    /// `ledger_tag_media_footprint`: memory tagged as media and charged to the footprint.
    pub media_footprint: Option<u64>,
}

/// This process's [`VmAccounting`]; `None` off macOS and iOS or when the query failed.
#[must_use]
pub fn vm_accounting() -> Option<VmAccounting> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        imp::vm_accounting()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        None
    }
}

/// Returns the C allocator's free heap pages to the OS; `true` when some memory was returned.
///
/// glibc keeps the pages of freed blocks mapped when live blocks sit around them in the heap, so
/// a burst of short-lived allocations made by C code on several threads (a driver's shader
/// compiler) stays in the process's RSS after it is freed. `malloc_trim(0)` walks every arena
/// and releases each whole free page (ADR-12485). Other C libraries (bionic, musl, the Windows
/// and Apple allocators) have no such call here: `false`.
///
/// It takes every arena's lock in turn: call it off the frame path, after the burst.
pub fn release_free_heap() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` takes a byte count and only changes the allocator's own state
        // under its arena locks; it is safe to call from any thread at any time.
        unsafe { libc::malloc_trim(0) != 0 }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::ProcessMemory;

    pub(super) fn process_memory() -> Option<ProcessMemory> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let resident = status_kib(&status, "VmRSS:")?;
        // A kernel without `VmHWM` still has a current value; the peak is at least that.
        let peak = status_kib(&status, "VmHWM:").unwrap_or(resident).max(resident);
        Some(ProcessMemory {
            resident_bytes: resident * 1024,
            peak_resident_bytes: peak * 1024,
        })
    }

    /// The kibibyte value of the `/proc/<pid>/status` line starting with `key`.
    pub(super) fn status_kib(status: &str, key: &str) -> Option<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|n| n.parse().ok())
    }
}

#[cfg(windows)]
mod imp {
    use super::ProcessMemory;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn process_memory() -> Option<ProcessMemory> {
        // SAFETY: PROCESS_MEMORY_COUNTERS is plain data; all-zero is a valid value before `cb` is set.
        let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        counters.cb = size;
        // SAFETY: the current-process pseudo handle is always valid, and `counters` is a writable
        // PROCESS_MEMORY_COUNTERS whose size is passed as `cb`, as the API requires.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
        (ok != 0).then(|| ProcessMemory {
            resident_bytes: counters.WorkingSetSize as u64,
            peak_resident_bytes: (counters.PeakWorkingSetSize as u64).max(counters.WorkingSetSize as u64),
        })
    }

    pub(super) fn private_commit_bytes() -> Option<u64> {
        // SAFETY: PROCESS_MEMORY_COUNTERS_EX is plain data; all-zero is a valid value before `cb` is set.
        let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        counters.cb = size;
        // SAFETY: the current-process pseudo handle is always valid; `counters` is a writable
        // PROCESS_MEMORY_COUNTERS_EX, which starts with the PROCESS_MEMORY_COUNTERS fields, and its
        // size is passed as `cb`, which tells the API to fill the extended struct.
        let ok = unsafe {
            K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        };
        (ok != 0 && counters.PrivateUsage != 0).then_some(counters.PrivateUsage as u64)
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod imp {
    use super::{MemoryFootprint, ProcessMemory};
    #[cfg(target_os = "macos")]
    use libc::proc_pid_rusage;

    // The `libc` crate declares `proc_pid_rusage` for macOS only; libSystem exports the same call
    // on iOS (`<libproc.h>`), with the same signature.
    #[cfg(target_os = "ios")]
    // SAFETY: the declaration matches `<libproc.h>`, the same signature `libc` declares on macOS.
    unsafe extern "C" {
        fn proc_pid_rusage(
            pid: libc::c_int,
            flavor: libc::c_int,
            buffer: *mut libc::rusage_info_t,
        ) -> libc::c_int;
    }

    pub(super) fn process_memory() -> Option<ProcessMemory> {
        // SAFETY: `rusage_info_v4` is plain data; all-zero is a valid value for the kernel to fill.
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is a writable `rusage_info_v4`, the struct the `RUSAGE_INFO_V4` flavor
        // writes; libc declares the buffer as `*mut rusage_info_t`, a pointer to the struct.
        let rc = unsafe {
            proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                (&raw mut info).cast::<libc::rusage_info_t>(),
            )
        };
        if rc != 0 || info.ri_resident_size == 0 {
            return None;
        }
        // SAFETY: `rusage` is plain data; all-zero is a valid value for `getrusage` to fill.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a writable `rusage`; `RUSAGE_SELF` is always a valid target.
        let peak = if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) } == 0 {
            // macOS reports `ru_maxrss` in bytes (Linux uses KiB).
            u64::try_from(usage.ru_maxrss).unwrap_or(0)
        } else {
            0
        };
        Some(ProcessMemory {
            resident_bytes: info.ri_resident_size,
            peak_resident_bytes: peak.max(info.ri_resident_size),
        })
    }

    #[cfg(target_os = "ios")]
    // SAFETY: the declaration matches `<os/proc.h>` (no arguments, returns `size_t`).
    unsafe extern "C" {
        // `<os/proc.h>` (iOS 13+): bytes the process may still allocate before the jetsam limit.
        fn os_proc_available_memory() -> usize;
    }

    pub(super) fn memory_footprint() -> Option<MemoryFootprint> {
        // SAFETY: `rusage_info_v4` is plain data; all-zero is a valid value for the kernel to fill.
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: as in `process_memory`: a writable `rusage_info_v4` for the V4 flavor.
        let rc = unsafe {
            proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                (&raw mut info).cast::<libc::rusage_info_t>(),
            )
        };
        if rc != 0 || info.ri_phys_footprint == 0 {
            return None;
        }
        #[cfg(target_os = "ios")]
        // SAFETY: takes no arguments and only reads the process's memory limit.
        let available = Some(unsafe { os_proc_available_memory() } as u64);
        #[cfg(not(target_os = "ios"))]
        let available = None;
        Some(MemoryFootprint {
            footprint_bytes: info.ri_phys_footprint,
            available_bytes: available,
        })
    }

    /// `TASK_VM_INFO` from `<mach/task_info.h>`.
    const TASK_VM_INFO: libc::task_flavor_t = 22;
    /// `TASK_VM_INFO_REV1_COUNT`: the first revision with `phys_footprint`.
    const REV1_COUNT: libc::mach_msg_type_number_t = 38;

    /// `struct task_vm_info` up to revision 3 (the ledger fields), laid out as the header declares
    /// it under `#pragma pack(4)`: 84 `natural_t` words.
    #[repr(C, packed(4))]
    #[derive(Clone, Copy)]
    struct TaskVmInfo {
        virtual_size: u64,
        region_count: i32,
        page_size: i32,
        resident_size: u64,
        resident_size_peak: u64,
        device: u64,
        device_peak: u64,
        internal: u64,
        internal_peak: u64,
        external: u64,
        external_peak: u64,
        reusable: u64,
        reusable_peak: u64,
        purgeable_volatile_pmap: u64,
        purgeable_volatile_resident: u64,
        purgeable_volatile_virtual: u64,
        compressed: u64,
        compressed_peak: u64,
        compressed_lifetime: u64,
        // Revision 1.
        phys_footprint: u64,
        // Revision 2.
        min_address: u64,
        max_address: u64,
        // Revision 3: the ledgers, in header order.
        ledger_phys_footprint_peak: i64,
        ledger_purgeable_nonvolatile: i64,
        ledger_purgeable_nonvolatile_compressed: i64,
        ledger_purgeable_volatile: i64,
        ledger_purgeable_volatile_compressed: i64,
        ledger_tag_network_nonvolatile: i64,
        ledger_tag_network_nonvolatile_compressed: i64,
        ledger_tag_network_volatile: i64,
        ledger_tag_network_volatile_compressed: i64,
        ledger_tag_media_footprint: i64,
        ledger_tag_media_footprint_compressed: i64,
        ledger_tag_media_nofootprint: i64,
        ledger_tag_media_nofootprint_compressed: i64,
        ledger_tag_graphics_footprint: i64,
        ledger_tag_graphics_footprint_compressed: i64,
        ledger_tag_graphics_nofootprint: i64,
        ledger_tag_graphics_nofootprint_compressed: i64,
        ledger_tag_neural_footprint: i64,
        ledger_tag_neural_footprint_compressed: i64,
        ledger_tag_neural_nofootprint: i64,
        ledger_tag_neural_nofootprint_compressed: i64,
    }

    /// The struct's size in `natural_t` words, the count `task_info` takes and returns.
    const REV3_COUNT: libc::mach_msg_type_number_t =
        (std::mem::size_of::<TaskVmInfo>() / std::mem::size_of::<libc::natural_t>()) as _;
    const _: () = assert!(REV3_COUNT == 84);

    // SAFETY: `mach_task_self_` is the task port libSystem sets up before `main` (it is what the
    // header's `mach_task_self()` macro reads), on macOS and iOS alike.
    unsafe extern "C" {
        static mach_task_self_: libc::mach_port_t;
    }

    pub(super) fn vm_accounting() -> Option<super::VmAccounting> {
        // SAFETY: `TaskVmInfo` is plain integers; all-zero is a valid value for the kernel to fill.
        let mut info: TaskVmInfo = unsafe { std::mem::zeroed() };
        let mut count = REV3_COUNT;
        // SAFETY: `mach_task_self_` is initialised before `main` and only read; `info` is a
        // writable buffer of `count` natural_t words, and the kernel writes at most `count` words
        // and returns how many it wrote in `count`.
        let rc = unsafe {
            libc::task_info(
                mach_task_self_,
                TASK_VM_INFO,
                (&raw mut info).cast::<libc::integer_t>(),
                &raw mut count,
            )
        };
        if rc != libc::KERN_SUCCESS || count < REV1_COUNT {
            return None;
        }
        let ledgers = count >= REV3_COUNT;
        let ledger = |v: i64| ledgers.then(|| u64::try_from(v).unwrap_or(0));
        // Copies out of the packed struct: references to its fields may be unaligned.
        let TaskVmInfo {
            internal,
            compressed,
            purgeable_volatile_pmap,
            phys_footprint,
            ledger_phys_footprint_peak,
            ledger_purgeable_nonvolatile,
            ledger_tag_graphics_footprint,
            ledger_tag_graphics_footprint_compressed,
            ledger_tag_media_footprint,
            ..
        } = info;
        Some(super::VmAccounting {
            phys_footprint,
            internal,
            compressed,
            purgeable_volatile_pmap,
            footprint_peak: ledger(ledger_phys_footprint_peak),
            purgeable_nonvolatile: ledger(ledger_purgeable_nonvolatile),
            graphics_footprint: ledger(ledger_tag_graphics_footprint),
            graphics_footprint_compressed: ledger(ledger_tag_graphics_footprint_compressed),
            media_footprint: ledger(ledger_tag_media_footprint),
        })
    }
}

/// FreeBSD: the process's `kinfo_proc` record and `getrusage` (`platform/freebsd.rs`).
#[cfg(target_os = "freebsd")]
mod imp {
    use super::ProcessMemory;

    pub(super) fn process_memory() -> Option<ProcessMemory> {
        crate::platform::freebsd::process_memory()
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::ProcessMemory;

    pub(super) fn process_memory() -> Option<ProcessMemory> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(unix, windows))]
    #[test]
    fn the_os_reports_resident_memory_and_the_peak_is_never_below_it() {
        // Touch a few MiB so the working set is clearly above zero on every OS.
        let block = vec![1u8; 8 << 20];
        let mem =
            process_memory().expect("Linux, FreeBSD, Android, Windows and macOS report resident memory");
        assert!(mem.resident_bytes > 0, "{mem:?}");
        assert!(mem.peak_resident_bytes >= mem.resident_bytes, "{mem:?}");
        assert!(
            mem.peak_resident_bytes >= 8 << 20,
            "an 8 MiB block was resident: {mem:?}"
        );
        assert_eq!(block.iter().map(|&b| u64::from(b)).sum::<u64>(), 8 << 20);
    }

    /// Other targets have no reader yet: they report no figure rather than a made-up one.
    #[cfg(not(any(unix, windows)))]
    #[test]
    fn targets_without_a_reader_report_nothing() {
        assert_eq!(process_memory(), None);
    }

    /// Off Apple platforms there is no footprint figure; on them it is at least the touched block.
    #[test]
    fn the_footprint_is_apple_only() {
        let block = vec![1u8; 8 << 20];
        let footprint = memory_footprint();
        if cfg!(any(target_os = "macos", target_os = "ios")) {
            let f = footprint.expect("Apple platforms report a footprint");
            assert!(f.footprint_bytes >= 8 << 20, "{f:?}");
            assert_eq!(f.available_bytes.is_some(), cfg!(target_os = "ios"), "{f:?}");
        } else {
            assert_eq!(footprint, None);
        }
        assert_eq!(block.iter().map(|&b| u64::from(b)).sum::<u64>(), 8 << 20);
    }

    #[test]
    fn vm_accounting_is_apple_only_and_agrees_with_the_footprint() {
        let block = vec![1u8; 8 << 20];
        let vm = vm_accounting();
        if cfg!(any(target_os = "macos", target_os = "ios")) {
            let vm = vm.expect("Apple platforms report TASK_VM_INFO");
            assert!(vm.internal >= 8 << 20, "{vm:?}");
            assert!(vm.phys_footprint >= 8 << 20, "{vm:?}");
            // The ledgers exist on every supported OS release (macOS 13, iOS 16).
            assert!(
                vm.footprint_peak.is_some_and(|peak| peak >= vm.phys_footprint),
                "{vm:?}"
            );
            assert!(vm.graphics_footprint.is_some(), "{vm:?}");
            let rusage = memory_footprint().expect("footprint").footprint_bytes;
            // Two reads a moment apart: the same ledger, within allocator noise.
            assert!(
                rusage.abs_diff(vm.phys_footprint) < 64 << 20,
                "{rusage} vs {vm:?}"
            );
        } else {
            assert_eq!(vm, None);
        }
        assert_eq!(block.iter().map(|&b| u64::from(b)).sum::<u64>(), 8 << 20);
    }

    /// Windows reports private commit, which counts a committed block whether or not it is resident;
    /// other targets report no figure.
    #[test]
    fn private_commit_is_windows_only_and_counts_committed_memory() {
        let block = vec![1u8; 16 << 20];
        let commit = private_commit_bytes();
        if cfg!(windows) {
            let bytes = commit.expect("Windows reports private commit");
            assert!(bytes >= 16 << 20, "a 16 MiB block is committed: {bytes}");
        } else {
            assert_eq!(commit, None);
        }
        assert_eq!(block.iter().map(|&b| u64::from(b)).sum::<u64>(), 16 << 20);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn proc_status_lines_parse_in_kib() {
        let status = "Name:\tx\nVmHWM:\t  2048 kB\nVmRSS:\t  1024 kB\n";
        assert_eq!(imp::status_kib(status, "VmRSS:"), Some(1024));
        assert_eq!(imp::status_kib(status, "VmHWM:"), Some(2048));
        assert_eq!(imp::status_kib(status, "VmSwap:"), None);
    }
}
