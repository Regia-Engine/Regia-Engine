// SPDX-License-Identifier: MPL-2.0
//! Windows console control events for a console host (spec 76 § 5, ADR-1886): Ctrl+C, Ctrl+Break
//! and console close only set atomic flags that the host reads at the start of a tick.
//!
//! The first shutdown event requests a shutdown; one that arrives while the host is draining ends
//! the process at once with code 0, as a second SIGTERM does on Linux. A close or shutdown event
//! ends the process when its handler returns, so that handler waits (bounded by the time the OS
//! allows) until the host says it stopped. A logoff is ignored: it is sent for any user's logoff,
//! and a server running under a service wrapper must not stop because an admin left.
//!
//! [`ConsoleFlags`] and the event mapping are plain code, tested on every platform; only `install`
//! (Windows) touches the OS. Semantics from Microsoft's public `SetConsoleCtrlHandler` and
//! `HandlerRoutine` documentation.

use regia_core::clock::Instant;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// `CTRL_C_EVENT`.
const CTRL_C: u32 = 0;
/// `CTRL_BREAK_EVENT`.
const CTRL_BREAK: u32 = 1;
/// `CTRL_CLOSE_EVENT`.
const CTRL_CLOSE: u32 = 2;
/// `CTRL_LOGOFF_EVENT`.
const CTRL_LOGOFF: u32 = 5;
/// `CTRL_SHUTDOWN_EVENT`.
const CTRL_SHUTDOWN: u32 = 6;

/// How long a close or shutdown handler waits for the host: the OS ends the process about
/// 5 s after the event whatever the handler does.
pub const CLOSE_WAIT: Duration = Duration::from_millis(4500);

/// A console control event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleEvent {
    /// Ctrl+C.
    CtrlC,
    /// Ctrl+Break.
    CtrlBreak,
    /// The console window is closing.
    Close,
    /// The user is logging off.
    Logoff,
    /// The system is shutting down.
    Shutdown,
}

impl ConsoleEvent {
    /// The event for a `HandlerRoutine` control type; `None` for one this code does not know.
    #[must_use]
    pub fn from_ctrl_type(ctrl_type: u32) -> Option<Self> {
        match ctrl_type {
            CTRL_C => Some(Self::CtrlC),
            CTRL_BREAK => Some(Self::CtrlBreak),
            CTRL_CLOSE => Some(Self::Close),
            CTRL_LOGOFF => Some(Self::Logoff),
            CTRL_SHUTDOWN => Some(Self::Shutdown),
            _ => None,
        }
    }

    /// The OS ends the process when the handler of this event returns.
    #[must_use]
    pub fn ends_process(self) -> bool {
        matches!(self, Self::Close | Self::Shutdown)
    }
}

/// What the handler does after it set the flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleAction {
    /// Return from the handler; the host stops on its own.
    Return,
    /// Wait for [`ConsoleFlags::stopped`], then return (the OS ends the process on return).
    WaitForStop,
    /// End the process now with code 0.
    ExitNow,
}

/// The flags a console host shares with the handler. Cloning shares them.
#[derive(Debug, Clone, Default)]
pub struct ConsoleFlags {
    /// Set by a shutdown event; the host takes it at the start of a tick.
    pub shutdown: Arc<AtomicBool>,
    /// Set by the host once it is draining: from then on an event exits at once.
    pub draining: Arc<AtomicBool>,
    /// Set by the host once it has stopped and flushed its log.
    pub stopped: Arc<AtomicBool>,
}

impl ConsoleFlags {
    /// Records `event` and says what the handler does next.
    #[must_use]
    pub fn on_event(&self, event: ConsoleEvent) -> ConsoleAction {
        if event == ConsoleEvent::Logoff {
            return ConsoleAction::Return;
        }
        if self.draining.load(Ordering::SeqCst) && !event.ends_process() {
            return ConsoleAction::ExitNow;
        }
        self.shutdown.store(true, Ordering::SeqCst);
        if event.ends_process() {
            ConsoleAction::WaitForStop
        } else {
            ConsoleAction::Return
        }
    }

    /// Waits until the host stopped or `limit` passed; returns whether it stopped.
    #[must_use]
    pub fn wait_stopped(&self, limit: Duration) -> bool {
        let start = Instant::now();
        while !self.stopped.load(Ordering::SeqCst) {
            if start.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

#[cfg(any(windows, test))]
struct ConsoleCtrlRegistry {
    /// Serializes installation attempts so concurrent callers cannot race into the OS registrar
    /// or observe uncommitted state.
    install_gate: std::sync::Mutex<()>,
    /// Set to `true` only after the OS registrar succeeds.
    installed: AtomicBool,
    /// Flags read by the OS handler. Published before the OS call so a control event arriving
    /// immediately before `SetConsoleCtrlHandler` returns is still handled, and rolled back to
    /// `None` if registration fails or unwinds.
    active: std::sync::RwLock<Option<ConsoleFlags>>,
}

#[cfg(any(windows, test))]
impl ConsoleCtrlRegistry {
    const fn new() -> Self {
        Self {
            install_gate: std::sync::Mutex::new(()),
            installed: AtomicBool::new(false),
            active: std::sync::RwLock::new(None),
        }
    }

    fn active_flags(&self) -> Option<ConsoleFlags> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(test)]
    fn is_installed(&self) -> bool {
        self.installed.load(Ordering::Acquire)
    }

    fn install_with<F>(&self, flags: ConsoleFlags, register_os: F) -> std::io::Result<()>
    where
        F: FnOnce() -> std::io::Result<()>,
    {
        struct RollbackGuard<'a> {
            active: &'a std::sync::RwLock<Option<ConsoleFlags>>,
            committed: bool,
        }

        impl Drop for RollbackGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    let mut slot = self
                        .active
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *slot = None;
                }
            }
        }

        let _gate = self
            .install_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.installed.load(Ordering::Acquire) {
            return Err(std::io::Error::other("console control handler already installed"));
        }
        {
            let mut slot = self
                .active
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Some(flags);
        }
        let mut rollback = RollbackGuard {
            active: &self.active,
            committed: false,
        };
        register_os()?;
        rollback.committed = true;
        self.installed.store(true, Ordering::Release);
        Ok(())
    }

    #[cfg(test)]
    fn dispatch_event(&self, ctrl_type: u32) -> Option<ConsoleAction> {
        let flags = self.active_flags()?;
        let event = ConsoleEvent::from_ctrl_type(ctrl_type)?;
        Some(flags.on_event(event))
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{FALSE, TRUE};
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    use windows_sys::Win32::System::Threading::ExitProcess;
    use windows_sys::core::BOOL;

    use super::{CLOSE_WAIT, ConsoleAction, ConsoleCtrlRegistry, ConsoleEvent, ConsoleFlags};

    static REGISTRY: ConsoleCtrlRegistry = ConsoleCtrlRegistry::new();

    /// Runs on a thread the OS creates for the event. It copies the shared flags before it may
    /// wait for shutdown, so the wait holds no registry lock.
    extern "system" fn handler(ctrl_type: u32) -> BOOL {
        let (Some(flags), Some(event)) = (REGISTRY.active_flags(), ConsoleEvent::from_ctrl_type(ctrl_type))
        else {
            return FALSE;
        };
        match flags.on_event(event) {
            ConsoleAction::Return => {}
            ConsoleAction::WaitForStop => {
                let _ = flags.wait_stopped(CLOSE_WAIT);
            }
            // SAFETY: `ExitProcess` takes an exit code and does not return.
            ConsoleAction::ExitNow => unsafe { ExitProcess(0) },
        }
        TRUE
    }

    pub(super) fn install(flags: ConsoleFlags) -> std::io::Result<()> {
        REGISTRY.install_with(flags, || {
            // SAFETY: `handler` is a `'static` function with the `HandlerRoutine` signature, and it
            // stays valid for the life of the process.
            if unsafe { SetConsoleCtrlHandler(Some(handler), TRUE) } == FALSE {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    }
}

/// Registers the process's console control handler. Succeeds at most once per process; if the OS
/// refuses registration, no installed state is recorded and a later call may retry.
///
/// # Errors
///
/// The OS refused, or a handler is already installed.
#[cfg(windows)]
pub fn install(flags: ConsoleFlags) -> std::io::Result<()> {
    imp::install(flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_types_map_to_events() {
        assert_eq!(ConsoleEvent::from_ctrl_type(0), Some(ConsoleEvent::CtrlC));
        assert_eq!(ConsoleEvent::from_ctrl_type(1), Some(ConsoleEvent::CtrlBreak));
        assert_eq!(ConsoleEvent::from_ctrl_type(2), Some(ConsoleEvent::Close));
        assert_eq!(ConsoleEvent::from_ctrl_type(5), Some(ConsoleEvent::Logoff));
        assert_eq!(ConsoleEvent::from_ctrl_type(6), Some(ConsoleEvent::Shutdown));
        assert_eq!(ConsoleEvent::from_ctrl_type(3), None);
    }

    #[test]
    fn first_ctrl_c_requests_shutdown_and_the_second_exits() {
        let flags = ConsoleFlags::default();
        assert_eq!(flags.on_event(ConsoleEvent::CtrlC), ConsoleAction::Return);
        assert!(flags.shutdown.load(Ordering::SeqCst));
        flags.draining.store(true, Ordering::SeqCst);
        assert_eq!(flags.on_event(ConsoleEvent::CtrlBreak), ConsoleAction::ExitNow);
    }

    #[test]
    fn a_logoff_does_not_stop_the_server() {
        let flags = ConsoleFlags::default();
        assert_eq!(flags.on_event(ConsoleEvent::Logoff), ConsoleAction::Return);
        assert!(!flags.shutdown.load(Ordering::SeqCst));
    }

    #[test]
    fn close_waits_for_the_host_even_while_draining() {
        let flags = ConsoleFlags::default();
        assert_eq!(flags.on_event(ConsoleEvent::Close), ConsoleAction::WaitForStop);
        assert!(flags.shutdown.load(Ordering::SeqCst));
        flags.draining.store(true, Ordering::SeqCst);
        assert_eq!(flags.on_event(ConsoleEvent::Close), ConsoleAction::WaitForStop);
        flags.stopped.store(true, Ordering::SeqCst);
        assert!(flags.wait_stopped(Duration::ZERO));
    }

    #[test]
    fn a_host_that_never_stops_does_not_hold_the_handler() {
        let flags = ConsoleFlags::default();
        assert!(!flags.wait_stopped(Duration::ZERO));
    }

    /// A refused OS installation must not record installed state; a later retry succeeds,
    /// routes control events to the retry's flags, and rejects subsequent duplicate installs
    /// without re-invoking the OS registrar.
    #[test]
    fn kib_platform_async_lifetime_console_ctrl_refused_then_retry_succeeds() {
        use std::sync::atomic::AtomicUsize;

        let registry = ConsoleCtrlRegistry::new();
        let os_calls = AtomicUsize::new(0);
        let first_flags = ConsoleFlags::default();

        let refused = registry.install_with(first_flags.clone(), || {
            os_calls.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "simulated SetConsoleCtrlHandler refusal",
            ))
        });
        assert!(refused.is_err());
        assert_eq!(os_calls.load(Ordering::SeqCst), 1);
        assert!(
            !registry.is_installed(),
            "refused OS registration must not mark handler installed"
        );
        assert_eq!(
            registry.dispatch_event(CTRL_C),
            None,
            "refused registration must not leave active flags installed"
        );

        let retry_flags = ConsoleFlags::default();
        let installed = registry.install_with(retry_flags.clone(), || {
            os_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(
            installed.is_ok(),
            "retry after OS refusal must succeed, got: {installed:?}"
        );
        assert_eq!(os_calls.load(Ordering::SeqCst), 2);
        assert!(registry.is_installed());

        assert_eq!(registry.dispatch_event(CTRL_C), Some(ConsoleAction::Return));
        assert!(!first_flags.shutdown.load(Ordering::SeqCst));
        assert!(retry_flags.shutdown.load(Ordering::SeqCst));

        let duplicate_flags = ConsoleFlags::default();
        let duplicate = registry.install_with(duplicate_flags, || {
            os_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(duplicate.is_err(), "second successful install must be rejected");
        assert_eq!(
            os_calls.load(Ordering::SeqCst),
            2,
            "already-installed rejection must not invoke OS registrar again"
        );
    }

    /// When two threads race to install and the first OS call is refused, the second
    /// caller can succeed instead of observing a permanently poisoned installed state.
    #[test]
    fn kib_platform_async_lifetime_console_ctrl_concurrent_first_refused_second_succeeds() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        let registry = Arc::new(ConsoleCtrlRegistry::new());
        let start = Arc::new(Barrier::new(2));
        let os_calls = Arc::new(AtomicUsize::new(0));
        let flags_a = ConsoleFlags::default();
        let flags_b = ConsoleFlags::default();

        let run = |reg: Arc<ConsoleCtrlRegistry>,
                   bar: Arc<Barrier>,
                   calls: Arc<AtomicUsize>,
                   flags: ConsoleFlags| {
            std::thread::spawn(move || {
                bar.wait();
                let res = reg.install_with(flags.clone(), || {
                    let attempt = calls.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "first OS attempt refused",
                        ))
                    } else {
                        Ok(())
                    }
                });
                (res, flags)
            })
        };

        let t1 = run(
            Arc::clone(&registry),
            Arc::clone(&start),
            Arc::clone(&os_calls),
            flags_a,
        );
        let t2 = run(
            Arc::clone(&registry),
            Arc::clone(&start),
            Arc::clone(&os_calls),
            flags_b,
        );

        let (res1, f1) = t1.join().expect("thread 1");
        let (res2, f2) = t2.join().expect("thread 2");

        let ok_count = usize::from(res1.is_ok()) + usize::from(res2.is_ok());
        assert_eq!(
            ok_count, 1,
            "exactly one concurrent caller must succeed after first refusal (res1={res1:?}, res2={res2:?})"
        );
        assert_eq!(os_calls.load(Ordering::SeqCst), 2);
        assert!(registry.is_installed());

        assert_eq!(registry.dispatch_event(CTRL_C), Some(ConsoleAction::Return));
        let winner = if res1.is_ok() { &f1 } else { &f2 };
        let loser = if res1.is_ok() { &f2 } else { &f1 };
        assert!(winner.shutdown.load(Ordering::SeqCst));
        assert!(!loser.shutdown.load(Ordering::SeqCst));
    }

    /// Under concurrent callers when the OS accepts, exactly one installation succeeds
    /// and the OS registrar is invoked exactly once.
    #[test]
    fn kib_platform_async_lifetime_console_ctrl_concurrent_single_success() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        const THREADS: usize = 8;
        let registry = Arc::new(ConsoleCtrlRegistry::new());
        let start = Arc::new(Barrier::new(THREADS));
        let os_calls = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let reg = Arc::clone(&registry);
                let bar = Arc::clone(&start);
                let calls = Arc::clone(&os_calls);
                std::thread::spawn(move || {
                    let flags = ConsoleFlags::default();
                    bar.wait();
                    let res = reg.install_with(flags.clone(), || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    });
                    (res, flags)
                })
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().expect("worker")).collect();
        let successes: Vec<_> = results.iter().filter(|(r, _)| r.is_ok()).collect();
        assert_eq!(successes.len(), 1, "exactly one caller must succeed");
        assert_eq!(
            os_calls.load(Ordering::SeqCst),
            1,
            "OS registrar must be called once across concurrent callers"
        );
        assert!(registry.is_installed());

        assert_eq!(registry.dispatch_event(CTRL_C), Some(ConsoleAction::Return));
        let shutdown_set = results
            .iter()
            .filter(|(_, f)| f.shutdown.load(Ordering::SeqCst))
            .count();
        assert_eq!(shutdown_set, 1);
        assert!(successes[0].1.shutdown.load(Ordering::SeqCst));
    }

    /// If the OS invokes the handler callback during a successful `SetConsoleCtrlHandler`
    /// call (before it returns), the event is delivered to the installing flags without deadlock.
    #[test]
    fn kib_platform_async_lifetime_console_ctrl_event_during_registration_is_delivered() {
        let registry = ConsoleCtrlRegistry::new();
        let flags = ConsoleFlags::default();

        let result = registry.install_with(flags.clone(), || {
            assert!(
                !registry.is_installed(),
                "installed state must not be committed before the OS registrar returns Ok"
            );
            assert_eq!(
                registry.dispatch_event(CTRL_C),
                Some(ConsoleAction::Return),
                "in-flight OS callback must observe the registering flags without deadlocking"
            );
            Ok(())
        });
        assert!(result.is_ok());
        assert!(registry.is_installed());
        assert!(flags.shutdown.load(Ordering::SeqCst));
    }

    /// A panic inside the OS registrar rolls back candidate state so a later call can retry.
    #[test]
    fn kib_platform_async_lifetime_console_ctrl_panic_during_registration_rolls_back() {
        let registry = ConsoleCtrlRegistry::new();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = registry.install_with(ConsoleFlags::default(), || -> std::io::Result<()> {
                panic!("simulated registrar panic");
            });
        }));
        assert!(panicked.is_err());
        assert!(!registry.is_installed());
        assert_eq!(registry.dispatch_event(CTRL_C), None);

        let retry = ConsoleFlags::default();
        assert!(registry.install_with(retry.clone(), || Ok(())).is_ok());
        assert!(registry.is_installed());
        assert_eq!(registry.dispatch_event(CTRL_C), Some(ConsoleAction::Return));
        assert!(retry.shutdown.load(Ordering::SeqCst));
    }

    /// KI-PL-013 (ADR-10244): the Windows console path through the OS, not only the mapping. A
    /// child process (its own process group, the parent's console) installs the handler and gets
    /// a real Ctrl+Break (`GenerateConsoleCtrlEvent`): the first one sets the shutdown flag, the
    /// child then says it is draining, and the second one ends it in the handler with code 0
    /// (without the handler Windows would end it with `STATUS_CONTROL_C_EXIT`). Each step waits
    /// for the child's line, never for a clock.
    #[cfg(windows)]
    #[test]
    fn a_real_ctrl_break_requests_shutdown_and_a_second_one_ends_the_draining_process() {
        use std::io::{BufRead as _, Write as _};
        use std::os::windows::process::CommandExt as _;
        const CHILD: &str = "REGIA_CONSOLE_CTRL_CHILD";
        /// `CREATE_NEW_PROCESS_GROUP`.
        const NEW_GROUP: u32 = 0x0000_0200;
        if std::env::var_os(CHILD).is_some() {
            let flags = ConsoleFlags::default();
            install(flags.clone()).expect("install the handler");
            let mut out = std::io::stdout();
            let _ = writeln!(out, "child: ready");
            let _ = out.flush();
            while !flags.shutdown.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            flags.draining.store(true, Ordering::SeqCst);
            let _ = writeln!(out, "child: draining");
            let _ = out.flush();
            // The second Ctrl+Break ends the process from the handler.
            loop {
                std::thread::park();
            }
        }
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "console_ctrl::tests::a_real_ctrl_break_requests_shutdown_and_a_second_one_ends_the_draining_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .creation_flags(NEW_GROUP)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("child runs");
        let mut lines = std::io::BufReader::new(child.stdout.take().expect("stdout")).lines();
        let mut wait_for = |needle: &str| {
            for line in lines.by_ref() {
                if line.expect("child stdout").contains(needle) {
                    return;
                }
            }
            panic!("the child ended before `{needle}`");
        };
        let mut ctrl_break = || {
            // SAFETY: plain integer arguments; the group id is the child's pid, the leader of the
            // process group it was created with.
            let sent = unsafe {
                windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(CTRL_BREAK, child.id())
            };
            if sent == 0 {
                let error = std::io::Error::last_os_error();
                let _ = child.kill();
                panic!("GenerateConsoleCtrlEvent: {error}");
            }
        };
        wait_for("child: ready");
        ctrl_break();
        wait_for("child: draining");
        ctrl_break();
        let status = child.wait().expect("child ends");
        assert_eq!(status.code(), Some(0), "{status:?}");
    }
}
