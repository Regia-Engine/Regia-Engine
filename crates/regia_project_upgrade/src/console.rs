// SPDX-License-Identifier: MPL-2.0
//! Where a command line tool's text goes: the process's stdout and stderr, or two writers a caller
//! hands in (ADR-16920, `docs/specs/21-tooling-and-packaging.md` § 11).
//!
//! Crates that print for a command import this crate's macros in their root
//! (`#[macro_use] extern crate regia_project_upgrade;`). `println!`, `print!`, `eprintln!` and
//! `eprint!` then come here instead of the standard library, and code that needs a writer takes
//! [`stdout`] or [`stderr`]. Without a [`capture`] the text goes straight to the process streams,
//! so a long command still prints as it runs.
//!
//! A capture belongs to the thread that made it: tests in parallel never see each other's text. A
//! command that prints from a thread it starts takes [`current`] before the start and calls
//! [`Console::enter`] in the thread. A child process has the real process streams.

use std::cell::RefCell;
use std::fmt;
use std::io::{self, IsTerminal as _, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// `print!` through [`crate::console`].
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {
        $crate::console::print(::std::format_args!($($arg)*))
    };
}

/// `println!` through [`crate::console`].
#[macro_export]
macro_rules! println {
    () => {
        $crate::console::print(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::console::print(::std::format_args!("{}\n", ::std::format_args!($($arg)*)))
    };
}

/// `eprint!` through [`crate::console`].
#[macro_export]
macro_rules! eprint {
    ($($arg:tt)*) => {
        $crate::console::eprint(::std::format_args!($($arg)*))
    };
}

/// `eprintln!` through [`crate::console`].
#[macro_export]
macro_rules! eprintln {
    () => {
        $crate::console::eprint(::std::format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::console::eprint(::std::format_args!("{}\n", ::std::format_args!($($arg)*)))
    };
}

/// The one-object mode of a process without a capture.
static PROCESS_JSON: AtomicBool = AtomicBool::new(false);

thread_local! {
    static CURRENT: RefCell<Console> = const { RefCell::new(Console(None)) };
}

#[derive(Debug, Default)]
struct Capture {
    out: Mutex<Vec<u8>>,
    err: Mutex<Vec<u8>>,
    json: AtomicBool,
}

/// The console of a thread: the process streams or a capture. A clone writes to the same place.
#[derive(Debug, Clone, Default)]
pub struct Console(Option<Arc<Capture>>);

impl Console {
    /// Makes this the current thread's console until the guard is dropped.
    #[must_use = "the console is current only while the guard lives"]
    pub fn enter(&self) -> Entered {
        Entered(CURRENT.with(|current| current.replace(self.clone())))
    }
}

/// Puts the thread's previous console back when dropped.
#[derive(Debug)]
pub struct Entered(Console);

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.with(|current| current.replace(std::mem::take(&mut self.0)));
    }
}

/// The current thread's console, to hand to a thread that prints for the same command.
#[must_use]
pub fn current() -> Console {
    CURRENT.with(|current| current.borrow().clone())
}

/// Runs `body` and copies what it printed to `out` and `err` when it returns.
///
/// # Errors
///
/// `out` or `err` refused the text.
pub fn capture<T>(out: &mut dyn Write, err: &mut dyn Write, body: impl FnOnce() -> T) -> io::Result<T> {
    let capture = Arc::new(Capture::default());
    let value = {
        let _entered = Console(Some(capture.clone())).enter();
        body()
    };
    out.write_all(&capture.out.lock().unwrap_or_else(PoisonError::into_inner))?;
    err.write_all(&capture.err.lock().unwrap_or_else(PoisonError::into_inner))?;
    Ok(value)
}

/// Whether the current thread's text is captured.
#[must_use]
pub fn captured() -> bool {
    current().0.is_some()
}

/// Whether a person can be asked: stdin and stderr are terminals and nothing is captured.
#[must_use]
pub fn interactive() -> bool {
    !captured() && io::stdin().is_terminal() && io::stderr().is_terminal()
}

/// Turns the one-object `--json` mode of the current console on or off (ADR-7217).
pub fn set_json(on: bool) {
    match current().0 {
        Some(capture) => capture.json.store(on, Ordering::Relaxed),
        None => PROCESS_JSON.store(on, Ordering::Relaxed),
    }
}

/// Whether the one-object `--json` mode of the current console is on.
#[must_use]
pub fn json() -> bool {
    match current().0 {
        Some(capture) => capture.json.load(Ordering::Relaxed),
        None => PROCESS_JSON.load(Ordering::Relaxed),
    }
}

/// Writes text to the console's stdout.
///
/// # Panics
///
/// The process's stdout is closed, like the standard library's `print!`.
pub fn print(text: fmt::Arguments<'_>) {
    match current().0 {
        Some(capture) => append(&capture.out, text),
        None => ::std::print!("{text}"),
    }
}

/// Writes text to the console's stderr.
///
/// # Panics
///
/// The process's stderr is closed, like the standard library's `eprint!`.
pub fn eprint(text: fmt::Arguments<'_>) {
    match current().0 {
        Some(capture) => append(&capture.err, text),
        None => ::std::eprint!("{text}"),
    }
}

fn append(buffer: &Mutex<Vec<u8>>, text: fmt::Arguments<'_>) {
    // Formatted before the lock: an argument's `Display` may print too.
    let text = text.to_string();
    buffer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend_from_slice(text.as_bytes());
}

/// A writer to one stream of the current thread's console.
#[derive(Debug, Clone, Copy)]
pub struct Stream {
    err: bool,
}

/// The console's stdout as a writer.
#[must_use]
pub fn stdout() -> Stream {
    Stream { err: false }
}

/// The console's stderr as a writer.
#[must_use]
pub fn stderr() -> Stream {
    Stream { err: true }
}

impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match (current().0, self.err) {
            (Some(capture), err) => {
                let buffer = if err { &capture.err } else { &capture.out };
                buffer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }
            (None, false) => io::stdout().write(bytes),
            (None, true) => io::stderr().write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match (captured(), self.err) {
            (true, _) => Ok(()),
            (false, false) => io::stdout().flush(),
            (false, true) => io::stderr().flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captured_text(body: impl FnOnce()) -> (String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        capture(&mut out, &mut err, body).expect("a Vec takes every byte");
        (
            String::from_utf8(out).expect("UTF-8"),
            String::from_utf8(err).expect("UTF-8"),
        )
    }

    #[test]
    fn each_macro_and_writer_reaches_its_own_stream() {
        let name = "x";
        let (out, err) = captured_text(|| {
            crate::println!("a {name}");
            crate::println!();
            crate::print!("{}", 1);
            crate::eprintln!("b {}", 2);
            crate::eprint!("c");
            write!(stdout(), "o").expect("captured");
            write!(stderr(), "e").expect("captured");
        });
        assert_eq!(out, "a x\n\n1o");
        assert_eq!(err, "b 2\nce");
    }

    #[test]
    fn a_thread_prints_into_the_capture_it_was_handed() {
        let (out, err) = captured_text(|| {
            let console = current();
            std::thread::spawn(move || {
                assert!(!captured(), "a new thread has the process streams");
                let _entered = console.enter();
                crate::println!("from the thread");
            })
            .join()
            .expect("thread");
        });
        assert_eq!((out.as_str(), err.as_str()), ("from the thread\n", ""));
    }

    #[test]
    fn the_json_mode_and_the_capture_end_with_the_command() {
        captured_text(|| {
            set_json(true);
            assert!(json());
            // A nested capture starts clean and gives the outer one back.
            captured_text(|| assert!(!json()));
            assert!(json() && captured() && !interactive());
        });
        assert!(!json() && !captured());
        let panicked = std::panic::catch_unwind(|| captured_text(|| panic!("command")));
        assert!(panicked.is_err());
        assert!(!captured(), "a panic must not leave the capture on");
    }
}
