// SPDX-License-Identifier: MPL-2.0
// Portions copied from Direct Order 27 (shell-regia/game/src/stack_dump.rs,
// commit d6ed37677, regia-absorb-1), ADR-8012; adapted under ADR-8156.
//! Best-effort, on-demand thread stacks for hang diagnostics (ADR-8156).
//!
//! The Linux GNU backend is adapted from DO27 `stack_dump.rs`, d6ed37677
//! (`regia-absorb-1`).
//! Install on a normal thread at startup. Capture on a watchdog, never in a panic
//! hook or fatal-signal handler. The unwinder is not guaranteed async-signal-safe;
//! a stuck walk keeps its buffer reserved until it completes. Android (bionic) runs the same
//! backend (ADR-10244). Other OSes return [`std::io::ErrorKind::Unsupported`]. No background
//! thread is created.

use std::time::Duration;

#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
#[path = "platform/linux/stack_sampling.rs"]
mod imp;
#[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
mod symbols;

/// The allocation-free handler's maximum supported stack depth.
pub const FRAME_CAPACITY: usize = 256;

/// Per-capture diagnostic budgets; none affect simulation or frame scheduling.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Frames retained per sampled thread (1 through [`FRAME_CAPACITY`]).
    pub max_frames: usize,
    /// Maximum threads sampled; other enumerated identities receive `LimitReached`.
    pub max_samples: usize,
    /// Time allowed for a thread to accept its signal.
    pub sample_wait: Duration,
    /// Additional time allowed for a handler that accepted the request to finish.
    pub walk_wait: Duration,
    /// Maximum bytes read from each ELF symbol or string table (zero skips names).
    pub max_symbol_bytes: usize,
    /// Maximum bytes scanned per ELF symbol name (zero skips names).
    pub max_symbol_name_bytes: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_frames: 96,
            max_samples: 1024,
            sample_wait: Duration::from_millis(250),
            walk_wait: Duration::from_secs(2),
            max_symbol_bytes: 64 * 1024 * 1024,
            max_symbol_name_bytes: 1024,
        }
    }
}

/// Outcome for a thread present in the task-directory snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SampleOutcome {
    /// Raw instruction pointers, in innermost-to-outermost order.
    Captured(Vec<usize>),
    /// The thread exited before its signal could be sent.
    Exited,
    /// No handler accepted the request before the configured timeout.
    NoResponse,
    /// The handler accepted the request but did not finish before the timeout.
    WalkTimedOut,
    /// A capture or an earlier unfinished handler owns the sample buffer.
    Busy,
    /// The configured sample-count limit was reached.
    LimitReached,
    /// Sending the sampling signal failed with this OS error number.
    SignalError(i32),
}

/// One thread, including failures; identities are never truncated or grouped away.
#[derive(Debug, Clone)]
pub struct ThreadSample {
    /// OS thread ID.
    pub id: u32,
    /// OS thread name, or `?` if it exited before the name could be read.
    pub name: String,
    /// Whether this is the thread calling [`capture`].
    pub is_caller: bool,
    /// Captured instruction pointers or the reason none are available.
    pub outcome: SampleOutcome,
    /// ELF link addresses and raw function names, or explicit file offsets when unavailable.
    pub stack: String,
}

/// A best-effort snapshot, not an atomic view of all running threads.
#[derive(Debug, Clone)]
pub struct StackDump {
    /// Every thread enumerated, ordered by OS thread ID. Threads born later are absent.
    pub threads: Vec<ThreadSample>,
}

impl StackDump {
    /// Renders all identities and outcomes. The crash store scrubs this before saving.
    pub fn text(&self) -> String {
        use std::fmt::Write;
        let mut out = format!("thread stacks: {} enumerated\n", self.threads.len());
        out.push_str("file:line offline: addr2line -C -f -i -e <module> <offset> on the exact build\n");
        for thread in &self.threads {
            let _ = writeln!(
                out,
                "\nthread {} {}{}: {:?}",
                thread.id,
                thread.name,
                if thread.is_caller { " [caller]" } else { "" },
                thread.outcome
            );
            out.push_str(&thread.stack);
        }
        out
    }
}

/// Whether `name` looks like a mangled Rust or Itanium C++ ELF symbol name.
///
/// Matches legacy Rust / Itanium C++ mangled names (`_Z…`) and Rust v0 mangled names (`_R…`).
/// Plain C and unmangled names return `false`.
#[must_use]
pub fn is_mangled_symbol(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    match (bytes[0], bytes[1], bytes[2]) {
        (b'_', b'Z', c) => c.is_ascii_alphanumeric() || matches!(c, b'N' | b'L' | b'I' | b'T' | b'G' | b'S'),
        (b'_', b'R', c) => c.is_ascii_uppercase() || c.is_ascii_digit(),
        _ => false,
    }
}

/// Formats one hang-report stack frame with its offline-resolvable address and symbol metadata
/// (ADR-11557).
///
/// Always includes the module address (`<path>+<addr>`) that `addr2line -C -f -i -e <module> <offset>`
/// turns into `file:line`. When a symbol table entry matches (`(sym_addr, name, delta)`), also
/// records its ELF start address (`[sym=<sym_addr>]`). If the ELF symbol name is mangled
/// ([`is_mangled_symbol`]) or absent, the in-report label explicitly marks it `unresolved`.
#[must_use]
pub fn format_frame_label(
    path: &str,
    address: Option<usize>,
    file_offset: usize,
    ip: usize,
    symbol: Option<(usize, &str, usize)>,
) -> String {
    use std::fmt::Write;
    let mut label = if let Some(addr) = address {
        format!("{path}+{addr:#x}")
    } else {
        format!("{path} file+{file_offset:#x} (ip {ip:#x})")
    };
    match symbol {
        Some((sym_addr, name, delta)) if is_mangled_symbol(name) => {
            let _ = write!(label, " unresolved({name})+{delta:#x} [sym={sym_addr:#x}]");
        }
        Some((sym_addr, name, delta)) => {
            let _ = write!(label, " {name}+{delta:#x} [sym={sym_addr:#x}]");
        }
        None => {
            label.push_str(" unresolved");
        }
    }
    label
}

/// Installs the Linux and Android sampling handler on `SIGRTMIN + 6` without replacing another handler.
/// Idempotent. The process must reserve that signal for the lifetime of this code.
/// Use [`install_with_signal`] if that signal belongs to a host library.
///
/// # Errors
/// Returns `Unsupported` off Linux GNU and Android, or the OS/install error. Installation must
/// be coordinated with other process-wide signal users by the host at startup.
pub fn install() -> std::io::Result<()> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        imp::install(libc::SIGRTMIN() + 6)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    {
        Err(unsupported())
    }
}

/// Installs the sampler using a host-reserved real-time signal number.
/// Once installed, the signal cannot be changed or uninstalled; late queued signals
/// must always retain a handler. The host must not replace it or unload this code.
///
/// # Errors
/// Returns an error for non-real-time signals, conflicting handlers or OS failures.
pub fn install_with_signal(signal: i32) -> std::io::Result<()> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        imp::install(signal)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    {
        let _ = signal;
        Err(unsupported())
    }
}

/// Captures every currently enumerated thread, including the caller.
/// Concurrent captures return a snapshot of `Busy` outcomes instead of blocking.
/// Blocked signals and exited threads have explicit outcomes. Symbolization reads
/// mapped ELF files only after all walks, without executing external tools.
///
/// # Errors
/// Returns an error if not installed, settings are invalid or enumeration fails.
/// Off Linux GNU and Android this returns `Unsupported`.
pub fn capture(settings: &Settings) -> std::io::Result<StackDump> {
    if settings.max_frames == 0
        || settings.max_frames > FRAME_CAPACITY
        || settings.sample_wait.is_zero()
        || settings.walk_wait.is_zero()
        || settings.sample_wait.checked_add(settings.walk_wait).is_none()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid stack sampling budgets",
        ));
    }
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        imp::capture(settings)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    {
        Err(unsupported())
    }
}

#[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
fn unsupported() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "thread stack sampling requires Linux GNU or Android",
    )
}

static REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Requests one hang snapshot; repeated requests coalesce until [`take_request`].
/// This sets an atomic flag only. A host watchdog chooses when to capture/save.
pub fn request() {
    REQUESTED.store(true, std::sync::atomic::Ordering::Release);
}

/// Consumes the pending request flag. Never samples, allocates or blocks.
pub fn take_request() -> bool {
    REQUESTED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Opts into `SIGUSR1` requests on Linux GNU and Android. The handler only calls [`request`].
/// No capture or file IO runs in the handler. Host code polls [`take_request`].
///
/// # Errors
/// Refuses an occupied signal, conflicting installation or unsupported platform.
pub fn install_request_handler() -> std::io::Result<()> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        imp::install_request_signal(libc::SIGUSR1)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    {
        Err(unsupported())
    }
}

/// Installs requests on a host-reserved SIGUSR1, SIGUSR2 or real-time signal.
/// Coordinate installation at startup; the handler and code must remain alive.
///
/// # Errors
/// Refuses other signals, an occupied signal or a change after installation.
pub fn install_request_signal(signal: i32) -> std::io::Result<()> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        imp::install_request_signal(signal)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    {
        let _ = signal;
        Err(unsupported())
    }
}

/// Protects a deadline thread from a potentially stuck asynchronous stack unwind. Install the
/// sampler before starting watchdogs. Unsupported/uninstalled samplers need no protection.
pub(crate) fn protect_current_thread() {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    let _ = imp::protect_current_thread();
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn invalid_capture_budgets_are_rejected_before_os_work() {
        for settings in [
            Settings {
                max_frames: 0,
                ..Settings::default()
            },
            Settings {
                max_frames: FRAME_CAPACITY + 1,
                ..Settings::default()
            },
            Settings {
                sample_wait: Duration::ZERO,
                ..Settings::default()
            },
            Settings {
                walk_wait: Duration::ZERO,
                ..Settings::default()
            },
            Settings {
                sample_wait: Duration::MAX,
                ..Settings::default()
            },
        ] {
            assert_eq!(
                capture(&settings).expect_err("invalid settings").kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    /// KI-PL-007 (ADR-10244): through the public API, a capture samples the caller and a worker
    /// parked in a channel wait, and the worker's walk goes past the signal frame into its own
    /// stack. Runs in a child process: sampling interrupts every thread of the process. Before
    /// this ADR the Android build answered `Unsupported` here.
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    #[test]
    fn a_parked_worker_and_the_caller_are_sampled_through_the_public_api() {
        const CHILD: &str = "REGIA_PLATFORM_STACK_PUBLIC_CHILD";
        const NAME: &str = "kipl7-worker";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args([
                    "--exact",
                    "stack_sampling::settings_tests::a_parked_worker_and_the_caller_are_sampled_through_the_public_api",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .status()
                .expect("child test process");
            assert!(status.success(), "child: {status}");
            return;
        }
        install().expect("install the sampler");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name(NAME.into())
            .spawn(move || {
                ready_tx.send(()).expect("test fixture");
                let _ = stop_rx.recv();
            })
            .expect("worker thread");
        ready_rx.recv().expect("worker ready");
        let dump = capture(&Settings::default()).expect("capture");
        stop_tx.send(()).expect("test fixture");
        worker.join().expect("worker joins");
        println!("{}", dump.text());
        let frames = |pick: &dyn Fn(&ThreadSample) -> bool| match &dump
            .threads
            .iter()
            .find(|thread| pick(thread))
            .expect("thread enumerated")
            .outcome
        {
            SampleOutcome::Captured(frames) => frames.len(),
            other => panic!("not captured: {other:?}"),
        };
        assert!(frames(&|thread| thread.is_caller) >= 1);
        // The handler, the signal trampoline, the wait in libc, std's channel and thread start.
        assert!(frames(&|thread| thread.name == NAME) >= 4, "{}", dump.text());
    }

    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    #[test]
    fn unavailable_platform_does_not_claim_to_sample_threads() {
        assert_eq!(
            install().expect_err("unsupported").kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(
            capture(&Settings::default()).expect_err("unsupported").kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn mangled_fixture_symbols_are_labeled_unresolved_with_offline_addresses() {
        assert!(is_mangled_symbol("_ZN10regia_core3foo17h0123456789abcdefE"));
        assert!(is_mangled_symbol("_RNvCs1234_7regia_x4draw"));
        assert!(is_mangled_symbol("_Z3fooi"));
        assert!(!is_mangled_symbol("plain_c_fixture"));
        assert!(!is_mangled_symbol("main"));

        let mangled = format_frame_label(
            "/app/game",
            Some(0x401030),
            0x1030,
            0x7f00_0040_1031,
            Some((0x401020, "_ZN10regia_core3foo17h0123456789abcdefE", 0x10)),
        );
        assert!(mangled.contains("/app/game+0x401030"), "{mangled}");
        assert!(mangled.contains("unresolved("), "{mangled}");
        assert!(mangled.contains("[sym=0x401020]"), "{mangled}");

        let plain = format_frame_label(
            "/app/game",
            Some(0x401088),
            0x1088,
            0x7f00_0040_1089,
            Some((0x401080, "plain_c_fixture", 0x8)),
        );
        assert!(plain.contains("/app/game+0x401088"), "{plain}");
        assert!(plain.contains("plain_c_fixture+0x8"), "{plain}");
        assert!(plain.contains("[sym=0x401080]"), "{plain}");
        assert!(!plain.contains("unresolved"), "{plain}");

        let stripped = format_frame_label("/app/game", Some(0x401180), 0x1180, 0x7f00_0040_1181, None);
        assert_eq!(stripped, "/app/game+0x401180 unresolved");
    }
}
