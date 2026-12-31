// SPDX-License-Identifier: MPL-2.0
//! The macOS backend (ADR-10151): `crash-handler`'s Mach exception handler writing the
//! in-process record ([`super::record`], the Android format) into a pre-opened file.
//!
//! `crash-handler` takes the task's exception ports for bad access, bad instruction, arithmetic,
//! breakpoint, guard and fatal resource exceptions, and hooks `SIGABRT` (macOS raises no
//! exception for it). A fault on any thread, a Metal driver thread or a thread whose stack
//! overflowed included, stops that thread in the kernel and wakes `crash-handler`'s own thread,
//! which suspends the others and runs the callback. The callback therefore runs on a healthy
//! stack, but with every other thread frozen wherever it was: it must not allocate or take a lock
//! (one of them may hold it). It reads the crashing thread's registers (`thread_get_state`) and
//! name (`thread_info`), walks its frame pointers and dyld's image list through
//! `mach_vm_read_overwrite` (a bad address is an error, not a second fault), and writes the record
//! with `lseek`/`write`/`fsync`. The next launch reads it back like Android's: one log line, a
//! `logs://crash-<time>-native.txt` report, and a crash bundle with the feedback plugin.
//!
//! After the callback, `crash-handler` puts the previous exception ports back and answers
//! "not handled", so the kernel goes on as without us: the fault becomes its signal (Rust's
//! stack-overflow message still prints), the process dies of it, and ReportCrash writes the
//! system crash report. A signal *sent* by a process (`kill -SEGV`) raises no exception, so this
//! module also installs signal handlers for `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE` and
//! `SIGTRAP`: a sent one is forwarded to the same callback, then ends the process with its
//! default action at once (as on Linux); a fault's signal (already recorded) goes back to the
//! handler that was there before ours, and the faulting instruction runs again into it. A
//! deliberate exit (ADR-276) disarms the callback, as on the other platforms.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use super::NativeCrashError;
use super::inproc::{MapsWriter, RecordFile};
use super::mach::{self, CrashTest, Fault};
use super::record::{self, Collected, CollectedRecord, CrashRecord, MAX_FRAMES};

/// The crashing thread as `crash-handler` delivers it (task, thread, handler thread, exception).
pub use crash_handler::CrashContext;

static HANDLER: OnceLock<crash_handler::CrashHandler> = OnceLock::new();
static RECORD: RecordFile = RecordFile::new();
/// The last run's record, collected at startup, until the feedback plugin takes it.
static COLLECTED: Mutex<Option<CollectedRecord>> = Mutex::new(None);
/// Set when the exception handler sees a hardware fault: the crash signal that follows is that
/// fault's, not a sent one.
static FAULT_SEEN: AtomicBool = AtomicBool::new(false);
/// The signal a sent-signal handler is forwarding right now (0: none).
static SENT_SIGNAL: AtomicI32 = AtomicI32::new(0);
/// The signal actions that were in place before ours, one per entry of `SENT_SIGNALS`.
static PREVIOUS: OnceLock<[libc::sigaction; 5]> = OnceLock::new();

/// The signals whose sent form has no Mach exception.
const SENT_SIGNALS: [libc::c_int; 5] = [
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGTRAP,
];
/// Seconds the crash path may take before `SIGALRM` ends the process.
const WATCHDOG_S: u32 = 5;
/// The record folder under `user://` (as Android's under the app's internal data).
pub const RECORD_DIR: &str = "crash";
/// The environment variable that makes a run crash on purpose: `segv`, `abort`, `stack` (a stack
/// overflow) or `dispatch` (a fault on a libdispatch worker thread, the kind Metal's driver
/// callbacks run on), optionally `:<seconds>` (default 5). The desktop twin of Android's
/// `debug.regia.crash_test` property.
pub const CRASH_TEST_ENV: &str = "REGIA_CRASH_TEST";

/// libSystem's Mach and libdispatch calls (`mach/*.h`, `dispatch/queue.h`).
mod ffi {
    // SAFETY: declarations of libSystem functions and the task-port global with the prototypes of
    // the system headers (`mach_port_t`, `natural_t` and `mach_msg_type_number_t` are `u32`,
    // `kern_return_t` and `thread_state_flavor_t` are `i32`, `mach_vm_address_t` is `u64`).
    unsafe extern "C" {
        #[link_name = "mach_task_self_"]
        pub(super) static MACH_TASK_SELF: u32;
        pub(super) fn mach_vm_read_overwrite(
            task: u32,
            address: u64,
            size: u64,
            data: u64,
            out_size: *mut u64,
        ) -> i32;
        pub(super) fn thread_get_state(thread: u32, flavor: i32, state: *mut u32, count: *mut u32) -> i32;
        pub(super) fn thread_info(thread: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
        pub(super) fn task_info(task: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
        pub(super) fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut std::ffi::c_void;
        pub(super) fn dispatch_async_f(
            queue: *mut std::ffi::c_void,
            context: *mut std::ffi::c_void,
            work: extern "C" fn(*mut std::ffi::c_void),
        );
    }
}

/// `THREAD_IDENTIFIER_INFO` and its count (`thread_id`, `thread_handle`, `dispatch_qaddr`).
const THREAD_IDENTIFIER_INFO: u32 = 4;
/// `THREAD_EXTENDED_INFO` and its count (times, scheduling words, then `pth_name[64]` at byte 48).
const THREAD_EXTENDED_INFO: u32 = 5;
/// `TASK_DYLD_INFO` (`all_image_info_addr`, `all_image_info_size`, `all_image_info_format`).
const TASK_DYLD_INFO: u32 = 17;

/// Copies `buf.len()` bytes at `address` of this process into `buf`; `false` when any of them is
/// unreadable (no fault). A Mach call: safe on the crash path.
fn read_memory(address: u64, buf: &mut [u8]) -> bool {
    let mut copied = 0u64;
    // SAFETY: the kernel writes at most `buf.len()` bytes into `buf` (a live, exclusive slice)
    // and `copied`; the source is checked by the kernel, a bad one returns an error.
    let kr = unsafe {
        ffi::mach_vm_read_overwrite(
            ffi::MACH_TASK_SELF,
            address,
            buf.len() as u64,
            buf.as_mut_ptr() as u64,
            &raw mut copied,
        )
    };
    kr == 0 && copied == buf.len() as u64
}

/// The byte `at` of a buffer of `natural_t` words.
fn byte_of(words: &[i32], at: usize) -> u8 {
    words[at / 4].to_ne_bytes()[at % 4]
}

/// The thread's name (`pth_name`, cut to the record's 15 bytes) and its system-wide id (the low
/// 32 bits of `thread_id`, what `pthread_threadid_np` returns).
fn thread_facts(thread: u32) -> ([u8; 16], u32) {
    let mut name = [0u8; 16];
    let mut ext = [0i32; 28];
    let mut count = 28u32;
    // SAFETY: `thread_info` writes at most `count` words into `ext`, which holds that many.
    if unsafe { ffi::thread_info(thread, THREAD_EXTENDED_INFO, ext.as_mut_ptr(), &raw mut count) } == 0 {
        for (i, slot) in name.iter_mut().take(15).enumerate() {
            let b = byte_of(&ext, 48 + i);
            if b == 0 {
                break;
            }
            *slot = b;
        }
    }
    let mut ident = [0i32; 6];
    let mut count = 6u32;
    // SAFETY: as above, into `ident`.
    let tid =
        if unsafe { ffi::thread_info(thread, THREAD_IDENTIFIER_INFO, ident.as_mut_ptr(), &raw mut count) }
            == 0
        {
            ident[0].cast_unsigned()
        } else {
            0
        };
    (name, tid)
}

/// The address of dyld's `dyld_all_image_infos` (0 when unknown).
fn all_image_infos() -> u64 {
    let mut info = [0i32; 5];
    let mut count = 5u32;
    // SAFETY: `task_info` writes at most `count` words into `info`, which holds that many.
    let kr = unsafe {
        ffi::task_info(
            ffi::MACH_TASK_SELF,
            TASK_DYLD_INFO,
            info.as_mut_ptr(),
            &raw mut count,
        )
    };
    if kr != 0 {
        return 0;
    }
    u64::from(info[0].cast_unsigned()) | (u64::from(info[1].cast_unsigned()) << 32)
}

/// Registers (`thread_get_state`) and the frame-pointer walk of the crashing thread. Apple
/// silicon only; other architectures record no registers.
#[cfg(target_arch = "aarch64")]
fn fill_registers(thread: u32, rec: &mut CrashRecord) {
    /// `ARM_THREAD_STATE64` and its count: `x0..x28`, `fp`, `lr`, `sp`, `pc`, `cpsr`, pad.
    const ARM_THREAD_STATE64: i32 = 6;
    let mut state = [0u64; 34];
    let mut count = 68u32;
    // SAFETY: `thread_get_state` writes at most `count` (68) 32-bit words, the 272 bytes `state`
    // holds; `thread` is the stopped thread `crash-handler` received.
    let kr = unsafe {
        ffi::thread_get_state(
            thread,
            ARM_THREAD_STATE64,
            state.as_mut_ptr().cast(),
            &raw mut count,
        )
    };
    if kr != 0 {
        return;
    }
    rec.fp = state[29];
    rec.lr = state[30] & record::ADDRESS_MASK;
    rec.sp = state[31];
    rec.pc = state[32] & record::ADDRESS_MASK;
    let (n, end) = record::walk_frame_pointers(
        rec.fp,
        rec.sp,
        |addr| {
            let mut pair = [0u8; 16];
            if !read_memory(addr, &mut pair) {
                return None;
            }
            let word = |i: usize| {
                let mut w = [0u8; 8];
                w.copy_from_slice(&pair[i * 8..i * 8 + 8]);
                u64::from_le_bytes(w)
            };
            Some([word(0), word(1)])
        },
        &mut rec.frames,
    );
    rec.frame_count = n as u32;
    rec.walk_end = end;
}

#[cfg(not(target_arch = "aarch64"))]
fn fill_registers(_thread: u32, _rec: &mut CrashRecord) {}

/// The maps lines: the images that hold the recorded pc, lr and frames, and the executable.
fn write_images(rec: &CrashRecord, maps: &mut MapsWriter) {
    let mut addresses = [0u64; MAX_FRAMES + 2];
    addresses[0] = rec.pc;
    addresses[1] = rec.lr;
    let frames = rec.frames();
    addresses[2..2 + frames.len()].copy_from_slice(frames);
    mach::image_lines(
        all_image_infos(),
        &addresses[..2 + frames.len()],
        read_memory,
        |line| maps.line(line),
    );
}

/// The callback's work: classify the exception, then write the record.
fn on_exception(cc: &CrashContext) {
    let fault: Option<Fault> = match &cc.exception {
        Some(e) => mach::classify(e.kind, e.code, e.subcode),
        None => match SENT_SIGNAL.load(Ordering::SeqCst) {
            0 => None,
            s => Some(mach::sent_fault(s.cast_unsigned())),
        },
    };
    let Some(fault) = fault else {
        return;
    };
    RECORD.write(
        |rec| {
            rec.signal = fault.signal;
            rec.code = fault.code;
            rec.address = fault.address;
            // SAFETY: `getpid` takes no arguments.
            rec.pid = unsafe { libc::getpid() }.cast_unsigned();
            (rec.thread, rec.tid) = thread_facts(cc.thread);
            fill_registers(cc.thread, rec);
        },
        write_images,
    );
}

/// Bounds the crash path: `alarm(seconds)` with `SIGALRM` at its default action (terminate).
fn arm_crash_watchdog(seconds: u32) {
    // SAFETY: `sigaction` with a zeroed (SIG_DFL) action and `alarm`, both async-signal-safe.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(libc::SIGALRM, &raw const action, std::ptr::null_mut());
        libc::alarm(seconds);
    }
}

/// A fault after a deliberate exit began (ADR-276): one fixed line on stderr, then `_exit` with
/// the deliberate exit code.
fn end_deliberate_exit(code: i32) -> ! {
    const LINE: &[u8] = b"regia exit: native fault during a deliberate exit; ending with its exit code\n";
    // SAFETY: `write` reads the static slice; `_exit` takes no pointers and never returns.
    unsafe {
        libc::write(libc::STDERR_FILENO, LINE.as_ptr().cast(), LINE.len());
        libc::_exit(code)
    }
}

/// Ends the process with `signal` at its default action, now: `SIG_DFL`, unblock it, `raise`;
/// if that returns, `SIGKILL`. Async-signal-safe.
fn die_of_sent_signal(signal: libc::c_int) {
    // SAFETY: async-signal-safe libc calls on zeroed stack values; the process is meant to end.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(signal, &raw const action, std::ptr::null_mut());
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
        libc::raise(signal);
        libc::kill(libc::getpid(), libc::SIGKILL);
    }
}

/// The handler for the signals in `SENT_SIGNALS`. A sent one is recorded through
/// `crash-handler`'s thread, then ends the process; a fault's (recorded by the exception handler
/// already) gets the previous action back and returns, so the instruction faults again into it.
extern "C" fn on_signal(signal: libc::c_int, _info: *mut libc::siginfo_t, _context: *mut std::ffi::c_void) {
    // No Mach fault came first, so a process sent this signal (`si_code` cannot tell on Darwin).
    if !FAULT_SEEN.load(Ordering::SeqCst) {
        // The callback runs the deliberate-exit gate (ADR-276) on `crash-handler`'s thread.
        if let Some(handler) = HANDLER.get() {
            SENT_SIGNAL.store(signal, Ordering::SeqCst);
            handler.simulate_exception(None);
        }
        die_of_sent_signal(signal);
    }
    let previous = SENT_SIGNALS
        .iter()
        .position(|s| *s == signal)
        .and_then(|i| PREVIOUS.get().map(|p| p[i]));
    // SAFETY: restores a `sigaction` read from the kernel at install (or the zeroed default).
    unsafe {
        let action = match previous {
            Some(action) => action,
            None => std::mem::zeroed(),
        };
        libc::sigaction(signal, &raw const action, std::ptr::null_mut());
    }
}

/// Installs [`on_signal`] for `SENT_SIGNALS`, after reading the actions already there.
fn install_signal_handlers() {
    // SAFETY: `sigaction` reads into and from zeroed stack values; `on_signal` has the
    // `SA_SIGINFO` signature.
    unsafe {
        let mut previous: [libc::sigaction; 5] = std::mem::zeroed();
        for (slot, signal) in previous.iter_mut().zip(SENT_SIGNALS) {
            libc::sigaction(signal, std::ptr::null(), slot);
        }
        if PREVIOUS.set(previous).is_err() {
            return;
        }
        for signal in SENT_SIGNALS {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&raw mut action.sa_mask);
            libc::sigaction(signal, &raw const action, std::ptr::null_mut());
        }
    }
}

/// Installs the exception handler and prepares `<dir>/pending.bin` (zero-filled, held open).
/// `build` goes into every record. Before the record is written, `alarm(watchdog_s)` bounds the
/// crash path. Read the last run's record first ([`start_records`] does both).
///
/// # Errors
/// [`NativeCrashError::AlreadyAttached`] on a second call, [`NativeCrashError::Install`] when the
/// record file cannot be created or the exception handler cannot be installed.
pub fn attach(dir: &Path, build: &crate::crash::BuildInfo, watchdog_s: u32) -> Result<(), NativeCrashError> {
    if HANDLER.get().is_some() {
        return Err(NativeCrashError::AlreadyAttached);
    }
    RECORD
        .prepare(dir, build)
        .map_err(|e| NativeCrashError::Install(format!("{}: {e}", dir.display())))?;
    // SAFETY: `make_crash_event` is unsafe only because the closure runs while every other thread
    // is suspended (or from a signal handler, for `SIGABRT`); everything it calls takes no lock
    // and allocates nothing (see the module docs).
    let event = unsafe {
        crash_handler::make_crash_event(move |context: &CrashContext| {
            if context.exception.is_some_and(|e| mach::is_fault(e.kind)) {
                FAULT_SEEN.store(true, Ordering::SeqCst);
            }
            if let Some(code) = crate::deliberate_exit::PROCESS
                .run_crash_hook(|| arm_crash_watchdog(watchdog_s), || on_exception(context))
            {
                end_deliberate_exit(code);
            }
            // `false`: "not handled"; `crash-handler` restores the previous ports and the kernel
            // goes on as without us (the signal, the exit status, ReportCrash).
            crash_handler::CrashEventResult::Handled(false)
        })
    };
    let handler =
        crash_handler::CrashHandler::attach(event).map_err(|e| NativeCrashError::Install(e.to_string()))?;
    HANDLER
        .set(handler)
        .map_err(|_| NativeCrashError::AlreadyAttached)?;
    install_signal_handlers();
    Ok(())
}

/// Whether the handler is attached in this process.
#[must_use]
pub fn is_attached() -> bool {
    HANDLER.get().is_some()
}

/// Turns recording on or off (the feedback plugin's opt-out). The handler stays installed; when
/// off it writes no record and the process dies exactly as without it.
pub fn set_recording(on: bool) {
    RECORD.set_recording(on);
}

/// The last run's record, once: the feedback plugin turns it into a crash bundle.
pub fn take_collected() -> Option<CollectedRecord> {
    COLLECTED.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// At startup (`PlatformPlugin` calls it with `user://crash` once `logs://` is configured; a host
/// without the platform plugin may call it itself): collects the last run's record from
/// `record_dir` (a log line, a `logs://` report, and the record kept for the feedback plugin),
/// then arms the handler for this run and starts the crash test when [`CRASH_TEST_ENV`] asks for
/// one. Idempotent.
pub fn start_records(record_dir: &Path) {
    if is_attached() {
        return;
    }
    match record::collect_pending(record_dir) {
        Ok(Collected::Record(collected)) => announce(*collected),
        Ok(Collected::Rejected(e)) => tracing::warn!(
            target: "regia_platform",
            "native crash record from the last run is unreadable and was removed: {e}"
        ),
        Ok(Collected::Nothing) => {}
        Err(e) => {
            // Arming truncates the record file, which may hold a crash nobody has read yet.
            tracing::warn!(
                target: "regia_platform",
                "native crash records are off for this run: could not collect the last record in {}, which is kept: {e}",
                record_dir.display()
            );
            return;
        }
    }
    match attach(record_dir, &crate::crash::BuildInfo::detect(), WATCHDOG_S) {
        Ok(()) => {
            tracing::info!(target: "regia_platform", "native crash records armed ({})", record_dir.display());
            start_crash_test_if_requested();
        }
        Err(e) => tracing::warn!(target: "regia_platform", "native crash records are off: {e}"),
    }
}

/// One log line, the text report, and the record kept for the feedback plugin.
fn announce(collected: CollectedRecord) {
    let r = &collected.record;
    let thread = r.thread_name();
    let report = crate::crash::crash_dir().and_then(|logs| {
        record::write_report(&logs, &collected, "macos")
            .map_err(|e| {
                tracing::warn!(target: "regia_platform", "could not write the native crash report: {e}");
            })
            .ok()
            .flatten()
    });
    tracing::warn!(
        target: "regia_platform",
        "native crash record from the last run: {} (code {}) at {:#x} on thread {} (tid {}), record {}, report {}",
        record::signal_name(r.signal),
        r.code,
        r.address,
        if thread.is_empty() { "<unknown>" } else { thread.as_str() },
        r.tid,
        collected.path.display(),
        report.map_or_else(
            || "none (no logs folder, a write error, or the abort after a panic report)".to_owned(),
            |p| p.display().to_string()
        ),
    );
    *COLLECTED.lock().unwrap_or_else(PoisonError::into_inner) = Some(collected);
}

/// Reads address `0x10` (never mapped). Deliberately faults.
fn fault_now() -> u64 {
    // SAFETY: deliberately not safe: this test-only read faults, which is the point.
    unsafe { std::ptr::read_volatile(std::ptr::without_provenance::<u64>(0x10)) }
}

/// Recurses until the stack overflows (the `black_box` keeps every frame and the condition).
fn overflow(depth: u64) -> u64 {
    let frame = [depth; 32];
    if std::hint::black_box(depth) == u64::MAX {
        return 0;
    }
    overflow(std::hint::black_box(depth + 1)).wrapping_add(std::hint::black_box(&frame)[1])
}

/// The libdispatch work function of the `dispatch` crash test.
extern "C" fn dispatch_fault(_context: *mut std::ffi::c_void) {
    let value = fault_now();
    tracing::error!(target: "regia_platform", "crash test: the read returned {value}");
}

/// Runs the crash `kind` on the calling thread (`Dispatch`: queues the fault on a libdispatch
/// worker thread and returns).
fn crash(kind: CrashTest) {
    match kind {
        CrashTest::Segv => {
            let value = fault_now();
            tracing::error!(target: "regia_platform", "crash test: the read returned {value}");
        }
        CrashTest::Abort => std::process::abort(),
        CrashTest::StackOverflow => {
            let value = overflow(0);
            tracing::error!(target: "regia_platform", "crash test: the recursion returned {value}");
        }
        CrashTest::Dispatch => queue_dispatch_fault(),
    }
}

/// Queues [`dispatch_fault`] on libdispatch's default global queue (one of its worker threads).
fn queue_dispatch_fault() {
    // SAFETY: `dispatch_fault` is a valid `dispatch_function_t`, the context is null and unused,
    // and the default global queue always exists.
    unsafe {
        ffi::dispatch_async_f(
            ffi::dispatch_get_global_queue(0, 0),
            std::ptr::null_mut(),
            dispatch_fault,
        );
    }
}

/// `REGIA_CRASH_TEST=<kind>[:<seconds>]`: after the delay (default 5 s, past the first frame), a
/// thread named `regia-crasher` crashes for real through the whole handler path (see
/// [`CRASH_TEST_ENV`]). Test-only; nothing happens when the variable is unset.
fn start_crash_test_if_requested() {
    let Ok(value) = regia_core::brand::env_var(CRASH_TEST_ENV) else {
        return;
    };
    let Some((kind, seconds)) = mach::parse_crash_test(&value) else {
        tracing::warn!(target: "regia_platform", "crash test ({CRASH_TEST_ENV}): unknown value {value:?}");
        return;
    };
    tracing::warn!(
        target: "regia_platform",
        "crash test ({CRASH_TEST_ENV}): {} on thread regia-crasher in {seconds} s",
        kind.as_str()
    );
    let spawned = std::thread::Builder::new()
        .name("regia-crasher".into())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(seconds));
            tracing::warn!(target: "regia_platform", "crash test: {} now", kind.as_str());
            crash(kind);
        });
    if let Err(e) = spawned {
        tracing::warn!(target: "regia_platform", "crash test: could not start the thread: {e}");
    }
}
