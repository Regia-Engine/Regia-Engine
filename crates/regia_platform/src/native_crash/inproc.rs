// SPDX-License-Identifier: MPL-2.0
//! The pre-opened record file the macOS crash path writes (ADR-10151; the Android backend,
//! ADR-328, writes the same format with its own copy of these steps). Built on macOS and in the
//! Linux tests, which write a record through it and read it back with
//! [`super::record::collect_pending`].
//!
//! [`RecordFile::write`] runs on the crash path: atomics, `lseek`, `write` and `fsync` on the
//! descriptor opened at attach, and the caller's fill and maps steps; no allocation, no locks,
//! no panics. It writes the maps text first and the header last, so a crash path cut short leaves
//! a header that fails its checksum, never a record that reads as valid.

use std::os::fd::IntoRawFd as _;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use super::record::{self, CrashRecord, HEADER_SIZE, MAPS_MAX};

/// `pending.bin`, its build template and the crash-path flags.
pub struct RecordFile {
    /// `pending.bin`, open for writing (never closed: it lives as long as the process).
    fd: AtomicI32,
    /// The record with the build facts, filled at attach; the crash path copies it.
    template: OnceLock<CrashRecord>,
    /// Off: the crash path writes nothing (the feedback plugin's opt-out).
    recording: AtomicBool,
    /// Set by the first crash path; a second one (another thread, or `EXC_CRASH` after the
    /// fault) writes nothing.
    in_crash: AtomicBool,
}

impl Default for RecordFile {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordFile {
    /// Not prepared: [`RecordFile::write`] does nothing until [`RecordFile::prepare`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fd: AtomicI32::new(-1),
            template: OnceLock::new(),
            recording: AtomicBool::new(true),
            in_crash: AtomicBool::new(false),
        }
    }

    /// Creates `<dir>/pending.bin` (zero-filled) and holds it open; `build` goes into every
    /// record. Call [`super::record::collect_pending`] first: this truncates the last run's file.
    ///
    /// # Errors
    /// IO errors creating the folder or the file, or `AlreadyExists` when already prepared.
    pub fn prepare(&self, dir: &Path, build: &crate::crash::BuildInfo) -> std::io::Result<()> {
        if self.fd.load(Ordering::SeqCst) >= 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the record file is already open",
            ));
        }
        let file = record::prepare_pending(dir)?;
        let _ = self.template.set(CrashRecord::with_build(build));
        let fd = file.into_raw_fd();
        if self
            .fd
            .compare_exchange(-1, fd, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // SAFETY: `fd` came from `into_raw_fd` above and was never shared.
            unsafe { libc::close(fd) };
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the record file is already open",
            ));
        }
        Ok(())
    }

    /// Turns recording on or off.
    pub fn set_recording(&self, on: bool) {
        self.recording.store(on, Ordering::SeqCst);
    }

    /// The crash path: `fill` sets the crash's fields on a copy of the template (`unix_ms` is set
    /// already), then `maps` writes the maps lines through the [`MapsWriter`] (after the fields,
    /// so it can look at the recorded addresses), then the header goes in and the file is synced.
    /// Returns whether a record was written: `false` when recording is off, the file was never
    /// prepared, or a crash path already ran in this process.
    pub fn write(
        &self,
        fill: impl FnOnce(&mut CrashRecord),
        maps: impl FnOnce(&CrashRecord, &mut MapsWriter),
    ) -> bool {
        if !self.recording.load(Ordering::SeqCst) || self.in_crash.swap(true, Ordering::SeqCst) {
            return false;
        }
        let fd = self.fd.load(Ordering::SeqCst);
        let Some(template) = self.template.get() else {
            return false;
        };
        if fd < 0 {
            return false;
        }
        let mut rec = *template;
        rec.unix_ms = realtime_ms();
        fill(&mut rec);
        let mut writer = MapsWriter { fd, written: 0 };
        // SAFETY: `lseek` on the record descriptor opened at prepare.
        if unsafe { libc::lseek(fd, HEADER_SIZE as libc::off_t, libc::SEEK_SET) } >= 0 {
            maps(&rec, &mut writer);
        }
        rec.maps_len = writer.written as u32;
        let mut head = [0u8; HEADER_SIZE];
        record::encode(&rec, &mut head);
        // SAFETY: `lseek` and `fsync` on the record descriptor opened at prepare.
        unsafe {
            if libc::lseek(fd, 0, libc::SEEK_SET) == 0 {
                write_all(fd, &head);
            }
            libc::fsync(fd);
        }
        true
    }
}

/// Writes maps lines after the header, at most [`MAPS_MAX`] bytes in all (a line that does not
/// fit is dropped whole).
pub struct MapsWriter {
    fd: libc::c_int,
    written: usize,
}

impl MapsWriter {
    /// Appends one line (with its newline).
    pub fn line(&mut self, line: &[u8]) {
        if self.written + line.len() <= MAPS_MAX {
            write_all(self.fd, line);
            self.written += line.len();
        }
    }
}

/// Writes all of `bytes` to `fd` (retrying short writes and `EINTR`). Async-signal-safe.
fn write_all(fd: libc::c_int, bytes: &[u8]) {
    let mut done = 0;
    while done < bytes.len() {
        let rest = &bytes[done..];
        // SAFETY: `rest` is a live slice; `write` reads at most `rest.len()` bytes from it.
        let n = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
        if n > 0 {
            done += n.cast_unsigned();
        } else if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else {
            return;
        }
    }
}

/// Wall-clock time in ms (`clock_gettime`, async-signal-safe).
fn realtime_ms() -> u64 {
    // SAFETY: `clock_gettime` fills the stack value.
    unsafe {
        let mut ts: libc::timespec = std::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) != 0 {
            return 0;
        }
        (ts.tv_sec.max(0) as u64) * 1000 + (ts.tv_nsec.max(0) as u64) / 1_000_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_crash::record::{Collected, collect_pending, fixed, stack_lines};

    fn build() -> crate::crash::BuildInfo {
        crate::crash::BuildInfo {
            version: "1.2.3".into(),
            git_hash: "abc123".into(),
            profile: "release".into(),
            engine: "regia 0.7".into(),
        }
    }

    #[test]
    fn a_written_record_is_collected_on_the_next_launch_with_its_maps() {
        let dir = regia_test_utils::unique_temp_dir("inproc-record");
        let file = RecordFile::new();
        // Nothing prepared: the crash path writes nothing.
        assert!(!file.write(|_| {}, |_, _| {}));
        let file = RecordFile::new();
        file.prepare(&dir, &build()).expect("prepare");
        assert!(file.prepare(&dir, &build()).is_err(), "prepared once");
        let written = file.write(
            |r| {
                r.signal = 11;
                r.code = 1;
                r.address = 0x10;
                r.pid = 42;
                r.tid = 7;
                r.thread = fixed("regia-crasher");
                r.pc = 0x10_0040;
                r.frames[0] = 0x30_1234;
                r.frame_count = 1;
            },
            |r, maps| {
                assert_eq!(r.pc, 0x10_0040, "maps run after the fields");
                maps.line(b"100000-104000 r-xp 00000000 00:00 0 /app/hello\n");
                maps.line(b"300000-310000 r-xp 00000000 00:00 0 /x/AGXMetal\n");
            },
        );
        assert!(written);
        assert!(!file.write(|_| {}, |_, _| {}), "one record per process");
        let Collected::Record(collected) = collect_pending(&dir).expect("collect") else {
            panic!("no record");
        };
        let r = &collected.record;
        assert_eq!((r.signal, r.code, r.address, r.pid, r.tid), (11, 1, 0x10, 42, 7));
        assert_eq!(r.thread_name(), "regia-crasher");
        assert_eq!(r.build().version, "1.2.3");
        assert!(r.unix_ms > 0);
        let lines = stack_lines(r, &collected.maps);
        assert_eq!(lines[0], "pc 0x0000000000100040 /app/hello+0x40");
        assert_eq!(lines[1], "#00 0x0000000000301234 /x/AGXMetal+0x1234");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recording_off_writes_nothing_and_leaves_the_file_empty() {
        let dir = regia_test_utils::unique_temp_dir("inproc-off");
        let file = RecordFile::new();
        file.prepare(&dir, &build()).expect("prepare");
        file.set_recording(false);
        assert!(!file.write(|r| r.signal = 11, |_, _| {}));
        assert!(matches!(collect_pending(&dir), Ok(Collected::Nothing)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maps_text_stops_at_the_bound() {
        let dir = regia_test_utils::unique_temp_dir("inproc-bound");
        let file = RecordFile::new();
        file.prepare(&dir, &build()).expect("prepare");
        let line = [b'a'; 1000];
        assert!(file.write(
            |r| r.signal = 6,
            |_, maps| {
                for _ in 0..100 {
                    maps.line(&line);
                }
            }
        ));
        let Collected::Record(collected) = collect_pending(&dir).expect("collect") else {
            panic!("no record");
        };
        assert_eq!(collected.maps.len(), (MAPS_MAX / 1000) * 1000);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
