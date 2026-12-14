// SPDX-License-Identifier: MPL-2.0
//! Opt-in SIGINT/SIGTERM wiring. Installation is serialized at host startup.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
static INSTALL: Mutex<()> = Mutex::new(());

extern "C" fn quit(_signal: libc::c_int) {
    if let Some(flag) = FLAG.get() {
        flag.store(true, Ordering::Release);
    }
}

pub(crate) fn install(flag: Arc<AtomicBool>) -> std::io::Result<()> {
    let _guard = INSTALL
        .lock()
        .map_err(|_| std::io::Error::other("quit signal install lock poisoned"))?;
    if let Some(existing) = FLAG.get() {
        if !Arc::ptr_eq(existing, &flag) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "quit signals belong to another lifeline",
            ));
        }
        if INSTALLED.load(Ordering::Acquire) {
            return Ok(());
        }
    }
    // SAFETY: sigaction is C data. Each object is initialized before being passed to libc.
    let mut previous: [libc::sigaction; 2] = unsafe { std::mem::zeroed() };
    for (signal, action) in [libc::SIGINT, libc::SIGTERM].into_iter().zip(&mut previous) {
        // SAFETY: queries only; action points to valid writable storage.
        if unsafe { libc::sigaction(signal, std::ptr::null(), action) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if action.sa_sigaction != libc::SIG_DFL {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "quit signal already has a handler",
            ));
        }
    }
    // Publish the flag before a handler can run. Once installed it lives until process exit.
    let _ = FLAG.set(flag);
    // SAFETY: zeroed sigaction is valid C storage, initialized below.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = quit as *const () as usize;
    action.sa_flags = libc::SA_RESTART;
    // SAFETY: action is valid storage; this initializes its signal mask.
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    for (index, signal) in [libc::SIGINT, libc::SIGTERM].into_iter().enumerate() {
        // SAFETY: action has a permanent C function pointer and initialized mask.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            let error = std::io::Error::last_os_error();
            if index == 1 {
                // SAFETY: restore the disposition queried above if the second install fails.
                unsafe { libc::sigaction(libc::SIGINT, &previous[0], std::ptr::null_mut()) };
            }
            return Err(error);
        }
    }
    INSTALLED.store(true, Ordering::Release);
    Ok(())
}
