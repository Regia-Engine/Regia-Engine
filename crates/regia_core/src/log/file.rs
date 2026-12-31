// SPDX-License-Identifier: MPL-2.0
//! File sink: one log file per session, named by UTC start time, keeping the newest `max_files`.
// The browser stand-ins for file handles and locks have no destructor.
#![cfg_attr(target_arch = "wasm32", allow(clippy::drop_non_drop))]

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tracing_subscriber::fmt::MakeWriter;

/// A shared, buffered session log file. Cloning shares the same file.
#[derive(Clone)]
pub struct FileSink {
    path: Arc<PathBuf>,
    file: Arc<Mutex<BufWriter<File>>>,
}

impl std::fmt::Debug for FileSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSink").field("path", &self.path).finish()
    }
}

impl FileSink {
    /// Creates `dir/<YYYY-MM-DD_HH-MM-SS>.log` and deletes the oldest session logs so that at most
    /// `max_files` remain (including the new one). Only regular files named exactly like the ones
    /// this sink creates (`<YYYY-MM-DD_HH-MM-SS>.log` or `<YYYY-MM-DD_HH-MM-SS>_<N>.log`) are
    /// counted or deleted. Archived `.log.zst` sessions and leftover `.log.zst.pending` archive
    /// staging files also count (unleased `.log.zst.pending` files are reclaimed before published
    /// logs). A leased live session or active staging file, another program's `.log`, a symlink or
    /// a directory is never touched; live sessions may keep the directory above the requested cap.
    pub fn create(dir: &Path, max_files: usize) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let (y, mo, d, h, mi, s) = civil_date_time(secs);
        let stem = format!("{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}");
        // `create_new` claims the name atomically: a second process starting in the same second
        // takes the next suffix instead of truncating this session's file (ADR-2396).
        let mut path = dir.join(format!("{stem}.log"));
        let mut n = 1u32;
        let file = loop {
            match super::platform::create(&path) {
                Ok(file) => break file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists && n < 10_000 => {
                    path = dir.join(format!("{stem}_{n}.log"));
                    n += 1;
                }
                Err(error) => return Err(error),
            }
        };
        prune(dir, max_files.max(1), &path, u64::MAX)?;
        Ok(Self {
            path: Arc::new(path),
            file: Arc::new(Mutex::new(BufWriter::new(file))),
        })
    }

    /// [`Self::create`] that also deletes the oldest session logs until their total size,
    /// including the new file, is at most `max_total_bytes`. Only logs this sink owns (see
    /// [`Self::create`]) are counted or deleted; the live file, another program's `.log`,
    /// symlinks and every other file are never removed and their bytes do not count.
    pub fn create_bounded(dir: &Path, max_files: usize, max_total_bytes: u64) -> io::Result<Self> {
        let sink = Self::create(dir, max_files)?;
        prune(dir, max_files.max(1), sink.path(), max_total_bytes)?;
        Ok(sink)
    }

    pub(super) fn into_worker(self) -> io::Result<(PathBuf, File)> {
        let path = (*self.path).clone();
        let writer = Arc::try_unwrap(self.file)
            .map_err(|_| io::Error::other("session file already shared"))?
            .into_inner();
        let file = writer.into_inner().map_err(|error| error.into_error())?;
        Ok((path, file))
    }

    /// Path of the session file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Flushes buffered output.
    pub fn flush(&self) {
        // A failed flush cannot be logged anywhere useful; the next write will retry.
        let _ = self.file.lock().flush();
    }

    /// [`Self::flush`] that waits at most `timeout` for the file: a writer stuck in the OS (a
    /// stalled disk) must not hold a process exit. `false` when the file stayed busy or the
    /// flush failed.
    pub fn flush_within(&self, timeout: std::time::Duration) -> bool {
        self.file
            .try_lock_for(timeout)
            .is_some_and(|mut file| file.flush().is_ok())
    }
}

/// Strips an owned session log suffix (`.log`, `.log.zst`, or `.log.zst.pending`), returning
/// `(stem, is_pending)`.
fn owned_stem(path: &Path) -> Option<(&str, bool)> {
    let name = path.file_name()?.to_str()?;
    if let Some(stem) = name.strip_suffix(".log.zst.pending") {
        Some((stem, true))
    } else if let Some(stem) = name
        .strip_suffix(".log.zst")
        .or_else(|| name.strip_suffix(".log"))
    {
        Some((stem, false))
    } else {
        None
    }
}

/// Whether `path` is a session log (or archive staging file) this sink could have created: a
/// regular file (a symlink is not followed and not owned) whose name is exactly
/// `YYYY-MM-DD_HH-MM-SS.log` or `YYYY-MM-DD_HH-MM-SS_N.log` with `N` of one to four digits (the
/// collision counter of `FileSink::create`), optionally followed by `.zst` or `.zst.pending`.
/// Every other name belongs to someone else.
pub(super) fn is_owned_log(path: &Path) -> bool {
    const STAMP: &[u8; 19] = b"dddd-dd-dd_dd-dd-dd";
    let Some((stem, _)) = owned_stem(path) else {
        return false;
    };
    let Some((stamp, rest)) = stem.as_bytes().split_at_checked(STAMP.len()) else {
        return false;
    };
    let stamp_ok = stamp.iter().zip(STAMP).all(|(&b, &want)| {
        if want == b'd' {
            b.is_ascii_digit()
        } else {
            b == want
        }
    });
    let counter_ok = match rest {
        [] => true,
        [b'_', digits @ ..] => (1..=4).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    stamp_ok && counter_ok && fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

/// Retention sort key of a session log name: leftover `.log.zst.pending` staging files sort before
/// published `.log`/`.log.zst` sessions so incomplete or duplicate staging entries are reclaimed
/// first, then chronologically by the start-time stem and same-second collision counter
/// (`<stem>.log` is 0, `<stem>_N.log` is N), so `_10` sorts after `_2`.
fn log_sort_key(path: &Path) -> (bool, String, u32) {
    let (stem, pending) = owned_stem(path)
        .map(|(stem, pending)| (stem.to_owned(), pending))
        .unwrap_or_else(|| {
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            (stem, false)
        });
    let (base, counter) = match stem.rsplit_once('_') {
        Some((base, n)) if n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() => {
            (base.to_owned(), n.parse().unwrap_or(u32::MAX))
        }
        _ => (stem, 0),
    };
    (!pending, base, counter)
}

/// Removes `path` only after acquiring an exclusive lease on it (dropping the lease immediately
/// after unlinking so a sibling hard link, such as a leftover `.log.zst.pending` linked to
/// `.log.zst`, is not blocked by our own lock).
fn remove_if_unleased(path: &Path) -> io::Result<()> {
    let Some(lease) = (match super::platform::try_open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }) else {
        return Ok(());
    };
    let result = fs::remove_file(path);
    drop(lease);
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// The newest start-time stem that still counts as written by a correct clock: one day from now,
/// so a small clock correction does not reorder recent sessions.
fn future_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, mo, d, h, mi, s) = civil_date_time(now.saturating_add(86_400));
    format!("{y:04}-{mo:02}-{d:02}_{h:02}-{mi:02}-{s:02}")
}

/// Removes the oldest session logs this sink owns (see `is_owned_log`) in `dir` until at most
/// `keep` remain and their bytes, including `live`, are at most `max_total_bytes`. Names sort
/// by `log_sort_key` (stale `.log.zst.pending` first, then chronologically), except that names
/// dated in the future (`future_stamp`) go before every other published log: a wrong clock wrote
/// them, and counting them as the newest would push out the real last session at every start.
/// `live` is never removed, even when a clock step backward makes its name the oldest. Every
/// other entry is left in place and is not counted.
fn prune(dir: &Path, keep: usize, live: &Path, max_total_bytes: u64) -> io::Result<()> {
    // Probe each candidate individually and release the probe lease immediately: holding all
    // leases at once would self-block when a leftover `.log.zst.pending` is hard-linked to
    // `.log.zst` (both Unix flock and Windows sharing modes are per-inode/file).
    let mut logs: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p != live && is_owned_log(p))
        .filter(|path| matches!(super::platform::try_open(path), Ok(Some(_))))
        .collect();
    let future = future_stamp();
    logs.sort_by_cached_key(|p| {
        let (published, base, counter) = log_sort_key(p);
        (published, base <= future, base, counter)
    });
    // The live file counts toward `keep`.
    let excess = logs.len().saturating_sub(keep.saturating_sub(1));
    for old in &logs[..excess] {
        remove_if_unleased(old)?;
    }
    let mut index = excess;
    loop {
        let mut total = file_len(live)?;
        for path in &logs[index..] {
            total = total.saturating_add(file_len(path)?);
        }
        if total <= max_total_bytes || index >= logs.len() {
            break;
        }
        remove_if_unleased(&logs[index])?;
        index += 1;
    }
    Ok(())
}

fn file_len(path: &Path) -> io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error),
    }
}

/// Writer handed to `tracing-subscriber` for one event.
///
/// Write-through: dropping it (at the end of the event) hands the event's bytes to the OS, so
/// the line is in the file however the process ends next: `std::process::exit`, `_exit` /
/// `TerminateProcess` (the fast exit, the exit watchdog), a native crash or a kill. Nothing
/// waits on the disk (no sync): the OS keeps written bytes when a process ends.
pub struct FileWriter<'a>(parking_lot::MutexGuard<'a, BufWriter<File>>);

impl Write for FileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for FileWriter<'_> {
    fn drop(&mut self) {
        // A failed write cannot be logged anywhere useful; the next event retries.
        let _ = self.0.flush();
    }
}

impl<'a> MakeWriter<'a> for FileSink {
    type Writer = FileWriter<'a>;
    fn make_writer(&'a self) -> Self::Writer {
        FileWriter(self.file.lock())
    }
}

/// Converts seconds since the Unix epoch (UTC) to `(year, month, day, hour, minute, second)`.
///
/// Days-to-civil conversion after Howard Hinnant, "chrono-Compatible Low-Level Date Algorithms"
/// (public domain description; see `docs/provenance.md`).
pub fn civil_date_time(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, mi, s) = ((rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, h, mi, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_date_time(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil_date_time(951_782_400), (2000, 2, 29, 0, 0, 0)); // leap day
        assert_eq!(civil_date_time(1_791_142_496), (2026, 10, 4, 19, 34, 56)); // checked with `date -u -d @…`
        assert_eq!(civil_date_time(4_102_444_799), (2099, 12, 31, 23, 59, 59));
    }

    #[test]
    fn ring_keeps_newest_files() {
        let dir = std::env::temp_dir().join(format!("regia-log-ring-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        for i in 0..12 {
            File::create(dir.join(format!("2026-01-{:02}_00-00-00.log", i + 1))).expect("old log");
        }
        File::create(dir.join("notes.txt")).expect("other file");
        let sink = FileSink::create(&dir, 10).expect("sink");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.iter().filter(|n| n.ends_with(".log")).count(), 10);
        assert!(
            names.contains(&"notes.txt".to_string()),
            "non-log files untouched"
        );
        assert!(
            !names.contains(&"2026-01-01_00-00-00.log".to_string()),
            "oldest removed"
        );
        assert!(sink.path().exists(), "new session file kept");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_cap_drops_oldest_logs_and_keeps_other_files() {
        let dir = regia_test_utils::unique_temp_dir("log-byte-cap");
        for i in 0..4 {
            let path = dir.join(format!("2026-01-0{}_00-00-00.log", i + 1));
            std::fs::write(&path, vec![b'a'; 100]).expect("old log");
        }
        std::fs::write(dir.join("notes.txt"), vec![b'n'; 10_000]).expect("other file");
        let sink = FileSink::create_bounded(&dir, 10, 250).expect("sink");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert!(names.iter().any(|name| name == "notes.txt"));
        assert!(!names.iter().any(|name| name == "2026-01-01_00-00-00.log"));
        assert!(sink.path().exists());
        let log_bytes: u64 = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| fs::metadata(&path).expect("len").len())
            .sum();
        assert!(log_bytes <= 250, "{log_bytes}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// v08-po-windows-log-flush (PO-389): an event's writer hands its bytes to the OS when it
    /// drops, so a process that ends without a flush (`process::exit`, `_exit`,
    /// `TerminateProcess`) keeps the line. The 8 KiB buffer used to hold a short session's whole
    /// log until the guard dropped.
    #[test]
    fn an_event_reaches_the_file_without_a_flush() {
        let dir = regia_test_utils::unique_temp_dir("log-write-through");
        let sink = FileSink::create(&dir, 10).expect("sink");
        sink.make_writer().write_all(b"one event\n").expect("write");
        assert_eq!(fs::read_to_string(sink.path()).expect("read"), "one event\n");
        assert!(sink.flush_within(std::time::Duration::from_secs(5)));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The bounded flush gives up while another writer holds the file.
    #[test]
    fn the_bounded_flush_gives_up_on_a_busy_file() {
        let dir = regia_test_utils::unique_temp_dir("log-flush-within");
        let sink = FileSink::create(&dir, 10).expect("sink");
        let held = sink.make_writer();
        assert!(!sink.flush_within(std::time::Duration::ZERO));
        drop(held);
        assert!(sink.flush_within(std::time::Duration::ZERO));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_reach_disk_after_flush() {
        let dir = std::env::temp_dir().join(format!("regia-log-write-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sink = FileSink::create(&dir, 10).expect("sink");
        sink.make_writer().write_all(b"hello\n").expect("write");
        sink.flush();
        assert_eq!(fs::read_to_string(sink.path()).expect("read"), "hello\n");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The count cap deletes only session logs this sink owns. A foreign `.log` that another
    /// writer holds open, a near-miss name, a directory and (on Unix) a symlink with a session
    /// name all stay, and the owned logs are still trimmed to the cap.
    #[test]
    fn count_cap_keeps_logs_it_did_not_create() {
        let dir = regia_test_utils::unique_temp_dir("log-owned-count");
        fs::write(dir.join("Cargo.toml"), b"keep").expect("cargo");
        let foreign = dir.join("build.log");
        fs::write(&foreign, b"other tool\n").expect("foreign");
        let mut writer = fs::OpenOptions::new()
            .append(true)
            .open(&foreign)
            .expect("open foreign");
        writer.write_all(b"mid-write\n").expect("write");
        writer.flush().expect("flush");
        let keep = [
            "build.log",
            "notes.log",
            "2020-01-01_00-00-00.log.bak",
            "2020-01-01_00-00-00_12345.log",
            "2020-01-01_00-00-0x.log",
            "x2020-01-01_00-00-00.log",
        ];
        for name in &keep[1..] {
            fs::write(dir.join(name), b"keep").expect("near miss");
        }
        fs::create_dir(dir.join("2019-01-01_00-00-00.log")).expect("dir named like a log");
        fs::write(dir.join("2019-01-01_00-00-00.log").join("inner.txt"), b"keep").expect("inner");
        #[cfg(unix)]
        let outside = {
            let outside = regia_test_utils::unique_temp_dir("log-owned-count-target");
            fs::write(outside.join("precious.txt"), b"keep").expect("target");
            std::os::unix::fs::symlink(outside.join("precious.txt"), dir.join("2019-06-01_00-00-00.log"))
                .expect("link");
            outside
        };
        let owned = ["2020-01-02_00-00-00.log", "2020-01-03_00-00-00_1.log"];
        for name in owned {
            fs::write(dir.join(name), b"owned").expect("owned");
        }
        let sink = FileSink::create(&dir, 2).expect("sink");
        for name in keep {
            assert!(dir.join(name).is_file(), "{name} was deleted");
        }
        assert!(dir.join("2019-01-01_00-00-00.log/inner.txt").is_file());
        assert!(
            fs::read(&foreign)
                .expect("foreign bytes")
                .ends_with(b"mid-write\n")
        );
        assert!(!dir.join(owned[0]).exists(), "the oldest owned log stays");
        assert!(dir.join(owned[1]).is_file(), "the newest owned log was deleted");
        assert!(sink.path().is_file());
        #[cfg(unix)]
        {
            let link = dir.join("2019-06-01_00-00-00.log");
            assert!(link.symlink_metadata().is_ok(), "the symlink was unlinked");
            assert_eq!(fs::read(outside.join("precious.txt")).expect("target"), b"keep");
            let _ = fs::remove_dir_all(&outside);
        }
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "regia-log-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn collision_counter_sorts_numerically() {
        let dir = test_dir("numeric");
        let stem = "2026-01-01_00-00-00";
        File::create(dir.join(format!("{stem}.log"))).expect("log");
        for n in 1..=10 {
            File::create(dir.join(format!("{stem}_{n}.log"))).expect("log");
        }
        let live = dir.join("2026-01-02_00-00-00.log");
        File::create(&live).expect("live");
        prune(&dir, 3, &live, u64::MAX).expect("prune");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                format!("{stem}_10.log"),
                format!("{stem}_9.log"),
                "2026-01-02_00-00-00.log".to_string()
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_file_survives_even_when_oldest() {
        let dir = test_dir("live");
        for i in 5..9 {
            File::create(dir.join(format!("2030-01-{i:02}_00-00-00.log"))).expect("future log");
        }
        // The new session's name sorts before every existing file (clock stepped backward).
        let live = dir.join("2026-01-01_00-00-00.log");
        File::create(&live).expect("live");
        prune(&dir, 2, &live, u64::MAX).expect("prune");
        assert!(live.exists(), "the open session file must not be unlinked");
        let logs = fs::read_dir(&dir).expect("read dir").count();
        assert_eq!(logs, 2, "live file plus the newest other file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_dated_logs_do_not_push_out_the_last_session() {
        let dir = test_dir("future");
        for name in [
            "9998-01-01_00-00-00.log",
            "9998-01-02_00-00-00.log",
            "2020-01-01_00-00-00.log",
            "2020-01-02_00-00-00.log",
        ] {
            File::create(dir.join(name)).expect("log");
        }
        let live = dir.join("2020-01-03_00-00-00.log");
        File::create(&live).expect("live");
        prune(&dir, 3, &live, u64::MAX).expect("prune");
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "2020-01-01_00-00-00.log",
                "2020-01-02_00-00-00.log",
                "2020-01-03_00-00-00.log"
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn plant(dir: &Path, name: &str, len: usize) {
        fs::write(dir.join(name), vec![b'a'; len]).expect("plant");
    }

    /// Count and byte caps keep a set that is exactly at the limit and drop only the oldest
    /// name when the set is one file or one byte over. The new live file is empty.
    #[test]
    fn count_and_byte_caps_hold_exactly_at_the_boundary() {
        let names = [
            "2020-01-01_00-00-00.log",
            "2020-01-02_00-00-00.log",
            "2020-01-03_00-00-00.log",
        ];
        let at_count = regia_test_utils::unique_temp_dir("log-count-edge");
        for name in names {
            plant(&at_count, name, 100);
        }
        let _sink = FileSink::create(&at_count, 4).expect("sink");
        for name in names {
            assert!(at_count.join(name).is_file(), "{name} deleted at the count cap");
        }
        let over_count = regia_test_utils::unique_temp_dir("log-count-over");
        for name in names {
            plant(&over_count, name, 100);
        }
        let _sink = FileSink::create(&over_count, 3).expect("sink");
        assert!(
            !over_count.join(names[0]).exists(),
            "oldest name stays one over the count cap"
        );
        assert!(over_count.join(names[1]).is_file());
        assert!(over_count.join(names[2]).is_file());

        let at_bytes = regia_test_utils::unique_temp_dir("log-byte-edge");
        for name in names {
            plant(&at_bytes, name, 100);
        }
        let _sink = FileSink::create_bounded(&at_bytes, 10, 300).expect("sink");
        for name in names {
            assert!(at_bytes.join(name).is_file(), "{name} deleted at the byte cap");
        }
        let over_bytes = regia_test_utils::unique_temp_dir("log-byte-over");
        for name in names {
            plant(&over_bytes, name, 100);
        }
        let _sink = FileSink::create_bounded(&over_bytes, 10, 299).expect("sink");
        assert!(
            !over_bytes.join(names[0]).exists(),
            "oldest name stays one byte over"
        );
        assert!(over_bytes.join(names[1]).is_file());
        assert!(over_bytes.join(names[2]).is_file());
        for dir in [at_count, over_count, at_bytes, over_bytes] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Sets a file's or directory's modification time. Windows needs a handle with
    /// `FILE_WRITE_ATTRIBUTES` (0x100) and, for a directory, `FILE_FLAG_BACKUP_SEMANTICS`
    /// (0x0200_0000); a read-only `File::open` handle is refused there with `Access is denied`.
    fn set_mtime(path: &Path, time: SystemTime) -> io::Result<()> {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .access_mode(0x100)
                .custom_flags(0x0200_0000)
                .open(path)?
        };
        #[cfg(not(windows))]
        let file = fs::File::open(path)?;
        file.set_modified(time)
    }

    /// A far-future or epoch mtime does not choose the victim and does not remove a non-log file.
    #[test]
    fn mtime_does_not_reorder_logs_or_wipe_other_files() {
        let dir = regia_test_utils::unique_temp_dir("log-mtime");
        plant(&dir, "2020-01-01_00-00-00.log", 50);
        plant(&dir, "2020-01-02_00-00-00.log", 50);
        fs::write(dir.join("notes.txt"), b"keep").expect("notes");
        let future = UNIX_EPOCH + std::time::Duration::from_secs(4_102_444_799);
        set_mtime(&dir.join("2020-01-01_00-00-00.log"), future).expect("mtime");
        set_mtime(&dir.join("2020-01-02_00-00-00.log"), UNIX_EPOCH).expect("mtime");
        set_mtime(&dir.join("notes.txt"), UNIX_EPOCH).expect("mtime");
        let _sink = FileSink::create(&dir, 2).expect("sink");
        assert!(
            !dir.join("2020-01-01_00-00-00.log").exists(),
            "a future mtime protected the oldest name"
        );
        assert!(dir.join("2020-01-02_00-00-00.log").is_file());
        assert_eq!(fs::read(dir.join("notes.txt")).expect("notes"), b"keep");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Source files stay when the byte cap runs in a directory that also holds a project.
    #[test]
    fn a_project_directory_keeps_sources_when_the_byte_cap_runs() {
        let dir = regia_test_utils::unique_temp_dir("log-project");
        fs::write(dir.join("Cargo.toml"), b"[package]\nname=\"keep\"\n").expect("cargo");
        fs::create_dir(dir.join("src")).expect("src");
        fs::write(dir.join("src/lib.rs"), b"pub fn keep() {}\n").expect("lib");
        plant(&dir, "2020-01-01_00-00-00.log", 4_000);
        let _sink = FileSink::create_bounded(&dir, 10, 100).expect("sink");
        assert_eq!(
            fs::read(dir.join("Cargo.toml")).expect("cargo"),
            b"[package]\nname=\"keep\"\n"
        );
        assert_eq!(
            fs::read(dir.join("src/lib.rs")).expect("lib"),
            b"pub fn keep() {}\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The byte cap deletes only owned logs and does not count foreign bytes: a 4000-byte
    /// `build.log` held open by another writer survives a 100-byte cap, and two owned logs that
    /// fit a 250-byte cap stay although the foreign file alone is over it.
    #[test]
    fn a_project_directory_and_a_foreign_open_log_are_not_deleted() {
        let dir = regia_test_utils::unique_temp_dir("log-foreign");
        fs::write(dir.join("Cargo.toml"), b"[package]\nname=\"keep\"\n").expect("cargo");
        fs::create_dir(dir.join("src")).expect("src");
        fs::write(dir.join("src/lib.rs"), b"pub fn keep() {}\n").expect("lib");
        let foreign = dir.join("build.log");
        fs::write(&foreign, vec![b'a'; 4_000]).expect("foreign");
        let mut writer = fs::OpenOptions::new().append(true).open(&foreign).expect("open");
        writer.write_all(b"mid-write\n").expect("write");
        writer.flush().expect("flush");
        let _sink = FileSink::create_bounded(&dir, 10, 100).expect("sink");
        assert_eq!(
            fs::read(dir.join("Cargo.toml")).expect("cargo"),
            b"[package]\nname=\"keep\"\n"
        );
        assert_eq!(
            fs::read(dir.join("src/lib.rs")).expect("lib"),
            b"pub fn keep() {}\n"
        );
        assert!(
            foreign.is_file(),
            "create_bounded unlinked a .log this sink did not create"
        );
        let kept = fs::read(&foreign).expect("foreign bytes");
        assert!(
            kept.windows(10).any(|window| window == b"mid-write\n"),
            "the open writer lost its file"
        );

        plant(&dir, "2020-01-01_00-00-00.log", 100);
        plant(&dir, "2020-01-02_00-00-00.log", 100);
        let _sink = FileSink::create_bounded(&dir, 10, 250).expect("sink");
        assert!(foreign.is_file());
        assert!(
            dir.join("2020-01-01_00-00-00.log").is_file(),
            "foreign bytes counted against the cap"
        );
        assert!(dir.join("2020-01-02_00-00-00.log").is_file());
        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unlinking_a_log_symlink_does_not_delete_its_target() {
        let dir = regia_test_utils::unique_temp_dir("log-symlink");
        let outside = regia_test_utils::unique_temp_dir("log-symlink-target");
        let precious = outside.join("precious.txt");
        fs::write(&precious, b"keep").expect("target");
        std::os::unix::fs::symlink(&precious, dir.join("2020-01-01_00-00-00.log")).expect("link");
        let _sink = FileSink::create(&dir, 1).expect("sink");
        assert_eq!(fs::read(&precious).expect("target"), b"keep");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_log_directory_does_not_delete_project_sources() {
        let real = regia_test_utils::unique_temp_dir("log-link-real");
        fs::write(real.join("Cargo.toml"), b"keep").expect("cargo");
        fs::write(real.join("src.txt"), b"keep").expect("src");
        plant(&real, "2020-01-01_00-00-00.log", 500);
        let parent = regia_test_utils::unique_temp_dir("log-link-parent");
        let link = parent.join("logs");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        let _sink = FileSink::create_bounded(&link, 10, 0).expect("sink");
        assert_eq!(fs::read(real.join("Cargo.toml")).expect("cargo"), b"keep");
        assert_eq!(fs::read(real.join("src.txt")).expect("src"), b"keep");
        let _ = fs::remove_dir_all(&real);
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn retention_owns_and_prunes_stale_pending_files_including_hard_links() {
        // Count cap owns `.log.zst.pending`, reclaims stale pending files before published
        // logs, and ignores foreign near-misses.
        let dir = regia_test_utils::unique_temp_dir("pending-count-cap");
        plant(&dir, "2020-01-01_00-00-00.log", 100);
        plant(&dir, "2020-01-02_00-00-00.log.zst.pending", 100);
        plant(&dir, "2020-01-01_00-00-00.log.pending", 100);
        plant(&dir, "foreign.log.zst.pending", 100);
        let _sink = FileSink::create(&dir, 2).expect("sink");
        assert!(
            !dir.join("2020-01-02_00-00-00.log.zst.pending").exists(),
            "retention must own and prune stale .log.zst.pending files"
        );
        assert!(
            dir.join("2020-01-01_00-00-00.log").is_file(),
            "stale .pending must be reclaimed before an older published session log"
        );
        assert!(dir.join("2020-01-01_00-00-00.log.pending").is_file());
        assert!(dir.join("foreign.log.zst.pending").is_file());

        // Hard-linked `.log.zst` + `.log.zst.pending` (crash after hard_link, before unlink):
        // byte cap below one file deletes BOTH links so disk space is actually freed.
        let dir_both = regia_test_utils::unique_temp_dir("pending-hardlink-both");
        let archive = dir_both.join("2020-01-01_00-00-00.log.zst");
        let pending = dir_both.join("2020-01-01_00-00-00.log.zst.pending");
        fs::write(&archive, vec![b'z'; 200]).expect("archive");
        fs::hard_link(&archive, &pending).expect("hard_link");
        let _sink = FileSink::create_bounded(&dir_both, 10, 50).expect("sink");
        assert!(
            !archive.exists(),
            "published archive over byte cap must be removed"
        );
        assert!(
            !pending.exists(),
            "hard-linked .pending must also be removed so bytes are freed"
        );

        // Byte cap that fits one copy drops `.log.zst.pending` first and keeps `.log.zst`.
        let dir_one = regia_test_utils::unique_temp_dir("pending-hardlink-one");
        let archive = dir_one.join("2020-01-01_00-00-00.log.zst");
        let pending = dir_one.join("2020-01-01_00-00-00.log.zst.pending");
        fs::write(&archive, vec![b'z'; 100]).expect("archive");
        fs::hard_link(&archive, &pending).expect("hard_link");
        let _sink = FileSink::create_bounded(&dir_one, 10, 150).expect("sink");
        assert!(
            !pending.exists(),
            "duplicate .pending link must be reclaimed first under byte cap"
        );
        assert!(
            archive.is_file(),
            "published archive should survive when it fits the cap"
        );

        // An actively leased `.log.zst.pending` stays protected until its archiver finishes.
        let dir_live = regia_test_utils::unique_temp_dir("pending-live-lease");
        let active_pending = dir_live.join("2020-01-01_00-00-00.log.zst.pending");
        let lease = super::super::platform::create(&active_pending).expect("lease pending");
        let _first = FileSink::create(&dir_live, 1).expect("first");
        assert!(
            active_pending.is_file(),
            "actively leased staging file must not be pruned mid-archive"
        );
        drop(lease);
        let _second = FileSink::create(&dir_live, 1).expect("second");
        assert!(
            !active_pending.exists(),
            "unleased stale staging file must be pruned"
        );

        for tmp in [dir, dir_both, dir_one, dir_live] {
            let _ = fs::remove_dir_all(tmp);
        }
    }
}
