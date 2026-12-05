// SPDX-License-Identifier: MPL-2.0
//! The target-independent half of the macOS backend (ADR-10151): what a Mach exception means as a
//! record, which images go into the record's maps text, and the crash-test switch. Built on macOS
//! and in the tests of every target (ADR-8821 item 6: Linux cannot compile `cfg(target_os =
//! "macos")` code, so the logic lives here and `macos.rs` keeps only the Mach and libc calls).
//!
//! Everything the crash path uses works on caller-provided buffers and a caller-provided memory
//! reader, and allocates nothing: [`classify`], [`is_fault`], [`text_segment`],
//! [`image_lines`] and [`LineBuf`]. The reader is `mach_vm_read_overwrite` on macOS (a bad
//! address is an error, never a second fault) and a byte map in the tests.

use super::record::{ADDRESS_MASK, MAPS_LINE_MAX};

/// `EXC_BAD_ACCESS` (`mach/exception_types.h`): a bad memory access.
pub const EXC_BAD_ACCESS: u32 = 1;
/// `EXC_BAD_INSTRUCTION`: an illegal instruction.
pub const EXC_BAD_INSTRUCTION: u32 = 2;
/// `EXC_ARITHMETIC`: an arithmetic fault.
pub const EXC_ARITHMETIC: u32 = 3;
/// `EXC_SOFTWARE`: a software exception; `crash-handler` forwards `SIGABRT` as one, with
/// [`EXC_SOFT_SIGNAL`] and the signal as subcode.
pub const EXC_SOFTWARE: u32 = 5;
/// `EXC_BREAKPOINT`: a breakpoint or trap instruction (`brk`, Rust's `abort` intrinsic).
pub const EXC_BREAKPOINT: u32 = 6;
/// `EXC_CRASH`: the process is already exiting of a fatal signal.
pub const EXC_CRASH: u32 = 10;
/// `EXC_RESOURCE`: a resource limit (`crash-handler` passes on only the fatal ones).
pub const EXC_RESOURCE: u32 = 11;
/// `EXC_GUARD`: a guarded resource was misused.
pub const EXC_GUARD: u32 = 12;
/// `EXC_SOFT_SIGNAL`: the code of an [`EXC_SOFTWARE`] exception that carries a Unix signal.
pub const EXC_SOFT_SIGNAL: u64 = 0x10003;
/// `KERN_INVALID_ADDRESS`: the [`EXC_BAD_ACCESS`] code of an access to unmapped memory.
pub const KERN_INVALID_ADDRESS: u64 = 1;

/// The Darwin signal numbers that differ from the record's (Linux and Android) numbering.
const DARWIN_SIGBUS: u32 = 10;
/// The record's (Linux) `SIGBUS`.
const RECORD_SIGBUS: u32 = 7;
/// `SIGKILL`: what the kernel ends a guard or fatal resource violation with.
const SIGKILL: u32 = 9;

/// One fault as the record stores it: the signal in the record's numbering (Linux and Android:
/// `SIGBUS` is 7), the code, and the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fault {
    /// The signal, record numbering (`super::record::signal_name` names it).
    pub signal: u32,
    /// For a fault, the Mach exception code (`KERN_INVALID_ADDRESS` 1, `KERN_PROTECTION_FAILURE`
    /// 2, ...); `0` for a signal sent by a process or `abort`, as `SI_USER` is on Linux.
    pub code: i32,
    /// The faulting address for a bad access, else 0 (a guard or resource violation keeps its
    /// 64-bit Mach code here, the detail that names the violation).
    pub address: u64,
}

/// A Darwin signal number in the record's numbering: `SIGBUS` 10 becomes 7; the other crash
/// signals (`SIGILL` 4, `SIGTRAP` 5, `SIGABRT` 6, `SIGFPE` 8, `SIGSEGV` 11) already agree.
#[must_use]
pub const fn record_signal(darwin_signal: u32) -> u32 {
    if darwin_signal == DARWIN_SIGBUS {
        RECORD_SIGBUS
    } else {
        darwin_signal
    }
}

/// What a Mach exception records, or `None` for one that gets no record.
///
/// The signal is the one XNU turns the exception into (`EXC_BAD_ACCESS`: `SIGSEGV` for an
/// unmapped address, `SIGBUS` otherwise, which is what a stack guard page gives on Apple
/// silicon), so the record matches what the process then dies of. `EXC_CRASH` gets none: it
/// arrives when the process already exits of a signal, after the record of the fault or the sent
/// signal that caused it (or for a signal this handler does not cover, such as `SIGQUIT`).
#[must_use]
pub fn classify(kind: u32, code: u64, subcode: Option<u64>) -> Option<Fault> {
    let fault = |signal: u32, address: u64| Fault {
        signal,
        code: i32::try_from(code).unwrap_or(i32::MAX),
        address,
    };
    match kind {
        EXC_BAD_ACCESS => {
            let signal = if code == KERN_INVALID_ADDRESS {
                11
            } else {
                RECORD_SIGBUS
            };
            Some(fault(signal, subcode.unwrap_or(0) & ADDRESS_MASK))
        }
        EXC_BAD_INSTRUCTION => Some(fault(4, 0)),
        EXC_ARITHMETIC => Some(fault(8, 0)),
        EXC_BREAKPOINT => Some(fault(5, 0)),
        EXC_SOFTWARE if code == EXC_SOFT_SIGNAL => {
            let signal = subcode.and_then(|s| u32::try_from(s).ok()).unwrap_or(0);
            Some(Fault {
                signal: record_signal(signal),
                code: 0,
                address: 0,
            })
        }
        EXC_GUARD | EXC_RESOURCE => Some(Fault {
            signal: SIGKILL,
            code: kind as i32,
            address: code,
        }),
        // Already exiting of a signal: the fault or sent signal before it has its record.
        EXC_CRASH => None,
        _ => None,
    }
}

/// The record of a signal sent by a process (`kill -SEGV`), which raises no Mach exception: the
/// signal handler forwards it to `crash-handler`'s thread with no exception info, and the
/// signal number travels beside it. Code 0, as `SI_USER` on Linux.
#[must_use]
pub const fn sent_fault(darwin_signal: u32) -> Fault {
    Fault {
        signal: record_signal(darwin_signal),
        code: 0,
        address: 0,
    }
}

/// Whether a Mach exception of `kind` is a hardware fault, which the kernel turns into a signal
/// after the exception handler answered. A crash signal that arrives with no such exception just
/// before it was sent by a process (`kill -SEGV`): Darwin's `si_code` cannot tell (XNU fills it
/// for `SIGSEGV` and `SIGBUS` from the thread's last exception code, sent or not).
#[must_use]
pub const fn is_fault(kind: u32) -> bool {
    matches!(
        kind,
        EXC_BAD_ACCESS | EXC_BAD_INSTRUCTION | EXC_ARITHMETIC | EXC_BREAKPOINT
    )
}

/// `MH_MAGIC_64`, a 64-bit Mach-O header (little-endian).
const MH_MAGIC_64: u32 = 0xfeed_facf;
/// `LC_SEGMENT_64`.
const LC_SEGMENT_64: u32 = 0x19;
/// Size of `mach_header_64`.
const MACH_HEADER_64: u64 = 32;
/// Load commands looked at, at most (a corrupt header cannot loop the crash path).
const MAX_LOAD_COMMANDS: u32 = 512;

fn u32_at(b: &[u8], at: usize) -> u32 {
    let mut v = [0u8; 4];
    v.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(v)
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(v)
}

/// The `__TEXT` segment `(vmaddr, vmsize)` of the 64-bit Mach-O image whose header is at
/// `header`, read through `read(address, buffer)` (which fills the whole buffer or returns
/// `false`). `None` when it is not one or the commands cannot be read. Allocation-free.
pub fn text_segment(header: u64, mut read: impl FnMut(u64, &mut [u8]) -> bool) -> Option<(u64, u64)> {
    let mut head = [0u8; MACH_HEADER_64 as usize];
    if !read(header, &mut head) || u32_at(&head, 0) != MH_MAGIC_64 {
        return None;
    }
    let ncmds = u32_at(&head, 16).min(MAX_LOAD_COMMANDS);
    let sizeofcmds = u64::from(u32_at(&head, 20));
    let mut at = header.checked_add(MACH_HEADER_64)?;
    let end = at.checked_add(sizeofcmds)?;
    for _ in 0..ncmds {
        let mut cmd = [0u8; 40];
        if at.checked_add(8)? > end || !read(at, &mut cmd[..8]) {
            return None;
        }
        let (kind, size) = (u32_at(&cmd, 0), u64::from(u32_at(&cmd, 4)));
        if size < 8 {
            return None;
        }
        if kind == LC_SEGMENT_64 && size >= 40 && at.checked_add(40)? <= end {
            if !read(at, &mut cmd) {
                return None;
            }
            if &cmd[8..24] == b"__TEXT\0\0\0\0\0\0\0\0\0\0" {
                return Some((u64_at(&cmd, 24), u64_at(&cmd, 32)));
            }
        }
        at = at.checked_add(size)?;
    }
    None
}

/// A line under construction in a fixed buffer ([`MAPS_LINE_MAX`] bytes): text that does not
/// fit is cut, keeping room for the newline.
pub struct LineBuf {
    bytes: [u8; MAPS_LINE_MAX],
    len: usize,
}

impl Default for LineBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl LineBuf {
    /// An empty line.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bytes: [0; MAPS_LINE_MAX],
            len: 0,
        }
    }

    /// Appends `text` (cut at the line limit).
    pub fn push(&mut self, text: &[u8]) {
        for &b in text {
            if self.len >= MAPS_LINE_MAX - 1 {
                return;
            }
            self.bytes[self.len] = b;
            self.len += 1;
        }
    }

    /// Appends `value` as lower-case hex digits with no prefix, at least `width` of them.
    pub fn push_hex(&mut self, value: u64, width: usize) {
        let mut digits = [0u8; 16];
        let mut n = 0;
        let mut v = value;
        while n < 16 && (v != 0 || n < width.min(16) || n == 0) {
            digits[n] = b"0123456789abcdef"[(v & 0xf) as usize];
            v >>= 4;
            n += 1;
        }
        for i in (0..n).rev() {
            self.push(&digits[i..=i]);
        }
    }

    /// The line with its newline.
    pub fn finish(&mut self) -> &[u8] {
        self.bytes[self.len] = b'\n';
        &self.bytes[..=self.len]
    }
}

/// Images listed at most (a corrupt count cannot loop the crash path).
pub const MAX_IMAGES: u32 = 8192;
/// Path bytes read per image, at most.
const PATH_MAX_READ: usize = 256;

/// Emits a maps-style line (`start-end r-xp 00000000 00:00 0 path`, the shape
/// `super::record::parse_maps` reads) for every loaded image whose `__TEXT` holds one of
/// `addresses`, plus the first image (the executable), from dyld's image list at
/// `all_image_infos` (`TASK_DYLD_INFO`). macOS has no `/proc/self/maps`; these lines let the next
/// launch name a frame `image+0x…` (the offset from the image's Mach-O header, what `atos -l`
/// takes). Reads go through `read`; an image it cannot read is skipped. Allocation-free.
pub fn image_lines(
    all_image_infos: u64,
    addresses: &[u64],
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
    mut emit: impl FnMut(&[u8]),
) {
    // `dyld_all_image_infos`: version u32, infoArrayCount u32, infoArray pointer.
    let mut head = [0u8; 16];
    if all_image_infos == 0 || !read(all_image_infos, &mut head) {
        return;
    }
    let count = u32_at(&head, 4).min(MAX_IMAGES);
    let array = u64_at(&head, 8);
    if array == 0 {
        // dyld is updating the list right now.
        return;
    }
    for i in 0..u64::from(count) {
        // `dyld_image_info`: imageLoadAddress, imageFilePath, imageFileModDate (8 bytes each).
        let mut entry = [0u8; 24];
        let Some(at) = i.checked_mul(24).and_then(|o| array.checked_add(o)) else {
            return;
        };
        if !read(at, &mut entry) {
            continue;
        }
        let (load, path) = (u64_at(&entry, 0), u64_at(&entry, 8));
        let Some((_, size)) = text_segment(load, &mut read) else {
            continue;
        };
        let end = load.saturating_add(size);
        if i != 0 && !addresses.iter().any(|a| (load..end).contains(a)) {
            continue;
        }
        let mut line = LineBuf::new();
        line.push_hex(load, 1);
        line.push(b"-");
        line.push_hex(end, 1);
        line.push(b" r-xp 00000000 00:00 0 ");
        push_c_string(&mut line, path, &mut read);
        emit(line.finish());
    }
}

/// Appends the NUL-terminated string at `at` (at most `PATH_MAX_READ` bytes), reading in 8-byte
/// steps so a string that ends just before an unmapped page is still read.
fn push_c_string(line: &mut LineBuf, at: u64, read: &mut impl FnMut(u64, &mut [u8]) -> bool) {
    if at == 0 {
        return;
    }
    let mut chunk = [0u8; 8];
    let mut done = 0u64;
    while done < PATH_MAX_READ as u64 {
        let Some(addr) = at.checked_add(done) else {
            return;
        };
        if !read(addr, &mut chunk) {
            return;
        }
        for &b in &chunk {
            if b == 0 {
                return;
            }
            if b != b'\n' {
                line.push(&[b]);
            }
        }
        done += 8;
    }
}

/// What the crash-test switch asks for (`REGIA_CRASH_TEST`, ADR-10151; the desktop twin of
/// Android's `debug.regia.crash_test` property).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashTest {
    /// Read address `0x10` on a thread named `regia-crasher`: `SIGSEGV`.
    Segv,
    /// `abort()` on `regia-crasher`: `SIGABRT`.
    Abort,
    /// Unbounded recursion on `regia-crasher`: a stack overflow (`SIGBUS` on Apple silicon).
    StackOverflow,
    /// Read address `0x10` on a libdispatch worker thread, which has no Rust name or signal
    /// stack: the kind of thread Metal runs its driver callbacks on.
    Dispatch,
}

impl CrashTest {
    /// The switch's word for this kind (`segv`, `abort`, `stack`, `dispatch`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Segv => "segv",
            Self::Abort => "abort",
            Self::StackOverflow => "stack",
            Self::Dispatch => "dispatch",
        }
    }
}

/// Reads the crash-test switch's value: `<kind>` or `<kind>:<seconds>` (default 5 s, at most
/// 600). `None` for an empty or unknown value: nothing happens.
#[must_use]
pub fn parse_crash_test(value: &str) -> Option<(CrashTest, u64)> {
    let value = value.trim();
    let (kind, seconds) = match value.split_once(':') {
        Some((kind, seconds)) => (kind, seconds.trim().parse::<u64>().ok()?),
        None => (value, 5),
    };
    let kind = match kind.trim() {
        "segv" => CrashTest::Segv,
        "abort" => CrashTest::Abort,
        "stack" => CrashTest::StackOverflow,
        "dispatch" => CrashTest::Dispatch,
        _ => return None,
    };
    Some((kind, seconds.min(600)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_crash::record::{describe_address, parse_maps, signal_name};

    #[test]
    fn exceptions_record_the_signal_xnu_delivers() {
        let segv = classify(EXC_BAD_ACCESS, KERN_INVALID_ADDRESS, Some(0x10)).expect("a record");
        assert_eq!(
            (signal_name(segv.signal).as_str(), segv.code, segv.address),
            ("SIGSEGV", 1, 0x10)
        );
        // KERN_PROTECTION_FAILURE: a stack guard page on Apple silicon.
        let bus = classify(EXC_BAD_ACCESS, 2, Some(0x16f6_0000)).expect("a record");
        assert_eq!((signal_name(bus.signal).as_str(), bus.code), ("SIGBUS", 2));
        assert_eq!(
            signal_name(classify(EXC_BAD_INSTRUCTION, 1, None).expect("ill").signal),
            "SIGILL"
        );
        assert_eq!(
            signal_name(classify(EXC_ARITHMETIC, 1, None).expect("fpe").signal),
            "SIGFPE"
        );
        assert_eq!(
            signal_name(classify(EXC_BREAKPOINT, 1, None).expect("trap").signal),
            "SIGTRAP"
        );
        // A signal crash-handler (abort) or the sent-signal handler forwards: code 0 = sent.
        let abort = classify(EXC_SOFTWARE, EXC_SOFT_SIGNAL, Some(6)).expect("abort");
        assert_eq!((signal_name(abort.signal).as_str(), abort.code), ("SIGABRT", 0));
        let sent_bus = classify(EXC_SOFTWARE, EXC_SOFT_SIGNAL, Some(10)).expect("bus");
        assert_eq!(signal_name(sent_bus.signal), "SIGBUS");
        let guard = classify(EXC_GUARD, 0x1234, Some(1)).expect("guard");
        assert_eq!((guard.signal, guard.code, guard.address), (9, 12, 0x1234));
        // Already exiting of a signal: no second record.
        assert_eq!(classify(EXC_CRASH, 0x0b00_0000, None), None);
        assert_eq!(classify(EXC_SOFTWARE, 0x10002, None), None);
    }

    #[test]
    fn darwin_sigbus_is_renumbered_and_the_rest_agree() {
        assert_eq!(record_signal(10), 7);
        for s in [4, 5, 6, 8, 11] {
            assert_eq!(record_signal(s), s);
        }
        let sent = sent_fault(10);
        assert_eq!(
            (signal_name(sent.signal).as_str(), sent.code, sent.address),
            ("SIGBUS", 0, 0)
        );
    }

    #[test]
    fn only_hardware_faults_precede_their_signal() {
        for kind in [
            EXC_BAD_ACCESS,
            EXC_BAD_INSTRUCTION,
            EXC_ARITHMETIC,
            EXC_BREAKPOINT,
        ] {
            assert!(is_fault(kind), "{kind}");
        }
        for kind in [EXC_SOFTWARE, EXC_CRASH, EXC_RESOURCE, EXC_GUARD, 0] {
            assert!(!is_fault(kind), "{kind}");
        }
    }

    /// A process image in a byte map, for the reader.
    struct Memory(Vec<(u64, Vec<u8>)>);

    impl Memory {
        fn read(&self, at: u64, buf: &mut [u8]) -> bool {
            for (base, bytes) in &self.0 {
                if at >= *base && at + buf.len() as u64 <= base + bytes.len() as u64 {
                    let off = (at - base) as usize;
                    buf.copy_from_slice(&bytes[off..off + buf.len()]);
                    return true;
                }
            }
            false
        }
    }

    /// A Mach-O header with a `__PAGEZERO`-like segment first, then `__TEXT`.
    fn macho(text_vmaddr: u64, text_vmsize: u64) -> Vec<u8> {
        let mut b = vec![0u8; 32];
        b[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        b[16..20].copy_from_slice(&2u32.to_le_bytes());
        b[20..24].copy_from_slice(&(72u32 * 2).to_le_bytes());
        for (name, vmaddr, vmsize) in [
            (&b"__PAGEZERO"[..], 0u64, 0x1_0000_0000u64),
            (b"__TEXT", text_vmaddr, text_vmsize),
        ] {
            let mut cmd = vec![0u8; 72];
            cmd[0..4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
            cmd[4..8].copy_from_slice(&72u32.to_le_bytes());
            cmd[8..8 + name.len()].copy_from_slice(name);
            cmd[24..32].copy_from_slice(&vmaddr.to_le_bytes());
            cmd[32..40].copy_from_slice(&vmsize.to_le_bytes());
            b.extend_from_slice(&cmd);
        }
        b
    }

    #[test]
    fn the_text_segment_is_found_past_other_load_commands() {
        let image = macho(0x1_0000_0000, 0x8000);
        let mut looping = image.clone();
        looping[36..40].copy_from_slice(&0u32.to_le_bytes());
        let mem = Memory(vec![
            (0x5000, image),
            (0x9000, b"\x7fELF\x02\x01\0\0".repeat(8)),
            (0xa000, looping),
        ]);
        assert_eq!(
            text_segment(0x5000, |a, b| mem.read(a, b)),
            Some((0x1_0000_0000, 0x8000))
        );
        // Not Mach-O, unreadable, or a command size that would loop.
        assert_eq!(text_segment(0x9000, |a, b| mem.read(a, b)), None);
        assert_eq!(text_segment(0x1_0000, |a, b| mem.read(a, b)), None);
        assert_eq!(text_segment(0xa000, |a, b| mem.read(a, b)), None);
    }

    #[test]
    fn image_lines_name_the_images_that_hold_a_frame_and_the_executable() {
        // dyld_all_image_infos at 0x100 -> 3 images at 0x200.
        let mut infos = vec![0u8; 16];
        infos[4..8].copy_from_slice(&3u32.to_le_bytes());
        infos[8..16].copy_from_slice(&0x200u64.to_le_bytes());
        let mut array = Vec::new();
        for (load, path) in [(0x10_0000u64, 0x900u64), (0x20_0000, 0x940), (0x30_0000, 0x980)] {
            array.extend_from_slice(&load.to_le_bytes());
            array.extend_from_slice(&path.to_le_bytes());
            array.extend_from_slice(&0u64.to_le_bytes());
        }
        let mut paths = vec![0u8; 0xc0];
        for (off, p) in [
            (0usize, &b"/app/hello"[..]),
            (0x40, b"/usr/lib/libSystem.B.dylib"),
            (0x80, b"/System/Library/Extensions/AGXMetalG16X.bundle/AGXMetal"),
        ] {
            paths[off..off + p.len()].copy_from_slice(p);
        }
        let mem = Memory(vec![
            (0x100, infos),
            (0x200, array),
            (0x900, paths),
            (0x10_0000, macho(0x1_0000_0000, 0x4000)),
            (0x20_0000, macho(0x1_8000_0000, 0x4000)),
            (0x30_0000, macho(0x2_0000_0000, 0x1_0000)),
        ]);
        let mut text = String::new();
        // A frame in the Metal driver image; nothing in libSystem.
        image_lines(
            0x100,
            &[0x30_1234, 0x7],
            |a, b| mem.read(a, b),
            |line| {
                text.push_str(std::str::from_utf8(line).expect("ascii"));
            },
        );
        assert_eq!(
            text,
            "100000-104000 r-xp 00000000 00:00 0 /app/hello\n\
             300000-310000 r-xp 00000000 00:00 0 /System/Library/Extensions/AGXMetalG16X.bundle/AGXMetal\n"
        );
        let maps = parse_maps(&text);
        assert!(
            describe_address(0x30_1234, &maps).ends_with("AGXMetal+0x1234"),
            "{maps:?}"
        );
        // No list (dyld updating it, or no address): nothing, no panic.
        let mut none = 0;
        image_lines(0, &[1], |a, b| mem.read(a, b), |_| none += 1);
        image_lines(0x4000, &[1], |a, b| mem.read(a, b), |_| none += 1);
        assert_eq!(none, 0);
    }

    #[test]
    fn line_buffers_cut_long_text_and_keep_the_newline() {
        let mut line = LineBuf::new();
        line.push_hex(0, 1);
        line.push(b" ");
        line.push_hex(0xdead_beef, 8);
        line.push(b" ");
        line.push_hex(0xa, 4);
        assert_eq!(line.finish(), b"0 deadbeef 000a\n");
        let mut long = LineBuf::new();
        long.push(&[b'x'; 1000]);
        assert_eq!(long.finish().len(), MAPS_LINE_MAX);
    }

    #[test]
    fn the_crash_test_switch_reads_kind_and_delay() {
        assert_eq!(parse_crash_test("segv"), Some((CrashTest::Segv, 5)));
        assert_eq!(parse_crash_test(" abort:2 "), Some((CrashTest::Abort, 2)));
        assert_eq!(parse_crash_test("stack:0"), Some((CrashTest::StackOverflow, 0)));
        assert_eq!(
            parse_crash_test("dispatch:9999"),
            Some((CrashTest::Dispatch, 600))
        );
        for bad in ["", "0", "segv:x", "sigsegv", "1"] {
            assert_eq!(parse_crash_test(bad), None, "{bad}");
        }
        for kind in [
            CrashTest::Segv,
            CrashTest::Abort,
            CrashTest::StackOverflow,
            CrashTest::Dispatch,
        ] {
            assert_eq!(parse_crash_test(kind.as_str()), Some((kind, 5)));
        }
    }
}
