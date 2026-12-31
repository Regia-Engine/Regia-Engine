// SPDX-License-Identifier: MPL-2.0
//! A bounded ring of `.rgnt` files in one folder.
//!
//! One run writes `<role>-<run id hex>-<seq>.rgnt`. When a file would pass
//! [`RingConfig::max_file_bytes`] the writer starts the next one, and when the run holds more than
//! [`RingConfig::max_files`] files it deletes its oldest, so a run never holds more than
//! `max_files * max_file_bytes` (plus one record) on disk. Files of other runs in the same folder
//! are left alone.
//!
//! IO errors never reach the game: the first one is kept ([`RingWriter::error`]) and the writer
//! stops writing.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use super::format::{self, FileHeader, Record, Role};

/// Default size at which a file is closed and the next one started, bytes.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Default number of files one run keeps.
pub const DEFAULT_MAX_FILES: u32 = 16;
/// Smallest accepted [`RingConfig::max_file_bytes`].
pub const MIN_FILE_BYTES: u64 = 4 * 1024;

/// Where and how much a [`RingWriter`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingConfig {
    /// Folder the files go into; created when missing.
    pub dir: PathBuf,
    /// A file is closed once it reaches this size, bytes (at least [`MIN_FILE_BYTES`]).
    pub max_file_bytes: u64,
    /// Files one run keeps; the oldest beyond this are deleted (at least 1).
    pub max_files: u32,
    /// Free-form label written into every header (build, map, test name).
    pub label: String,
    /// Run id for the recorders to use; `None` draws a random one. Set it for reproducible files.
    pub run_id: Option<u64>,
    /// Run start for the recorders to write, milliseconds since the Unix epoch; `None` reads the
    /// wall clock. Set it for reproducible files.
    pub start_unix_ms: Option<u64>,
}

impl RingConfig {
    /// The defaults (8 MiB files, 16 of them: at most 128 MiB per run) in `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_files: DEFAULT_MAX_FILES,
            label: String::new(),
            run_id: None,
            start_unix_ms: None,
        }
    }

    /// The most bytes one run keeps on disk, ignoring the one record that may overshoot a file.
    pub fn max_run_bytes(&self) -> u64 {
        self.max_file_bytes.max(MIN_FILE_BYTES) * u64::from(self.max_files.max(1))
    }
}

/// Writes records into a ring of files. See the module docs.
#[derive(Debug)]
pub struct RingWriter {
    config: RingConfig,
    role: Role,
    run_id: u64,
    start_unix_ms: u64,
    seq: u32,
    file: Option<BufWriter<File>>,
    file_bytes: u64,
    header_bytes: u64,
    kept: VecDeque<PathBuf>,
    buf: Vec<u8>,
    error: Option<String>,
    records: u64,
    bytes_total: u64,
}

impl RingWriter {
    /// A writer for one run. Nothing touches the disk until the first record.
    pub fn new(config: RingConfig, role: Role, run_id: u64, start_unix_ms: u64) -> Self {
        Self {
            config,
            role,
            run_id,
            start_unix_ms,
            seq: 0,
            file: None,
            file_bytes: 0,
            header_bytes: 0,
            kept: VecDeque::new(),
            buf: Vec::with_capacity(4096),
            error: None,
            records: 0,
            bytes_total: 0,
        }
    }

    /// The run id in every file name and header.
    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.config.dir
    }

    /// The first IO error, after which nothing more is written.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Records written so far.
    pub fn records(&self) -> u64 {
        self.records
    }

    /// Bytes written so far, headers included (deleted files count).
    pub fn bytes_total(&self) -> u64 {
        self.bytes_total
    }

    /// The files this run still keeps, oldest first.
    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.kept.iter().map(PathBuf::as_path)
    }

    /// The file name of `seq` in this run.
    pub fn file_name(role: Role, run_id: u64, seq: u32) -> String {
        format!("{}-{run_id:016x}-{seq:05}.{}", role.name(), format::EXTENSION)
    }

    /// Appends one record, rotating files as needed.
    pub fn write(&mut self, record: &Record) {
        if self.error.is_some() {
            return;
        }
        self.buf.clear();
        format::encode_record(record, &mut self.buf);
        // A record the encoder refused (over the record cap) is skipped, not counted.
        if self.buf.is_empty() {
            return;
        }
        let max = self.config.max_file_bytes.max(MIN_FILE_BYTES);
        let room = self.file_bytes + self.buf.len() as u64;
        if self.file.is_some() && room > max && self.file_bytes > self.header_bytes {
            self.seq = self.seq.saturating_add(1);
            self.close();
        }
        if self.file.is_none()
            && let Err(e) = self.open()
        {
            self.fail(e);
            return;
        }
        let Some(f) = self.file.as_mut() else {
            return;
        };
        if let Err(e) = f.write_all(&self.buf) {
            self.fail(e);
            return;
        }
        self.file_bytes += self.buf.len() as u64;
        self.bytes_total += self.buf.len() as u64;
        self.records += 1;
    }

    /// Pushes buffered bytes to the operating system.
    pub fn flush(&mut self) {
        if let Some(f) = self.file.as_mut()
            && let Err(e) = f.flush()
        {
            self.fail(e);
        }
    }

    /// Flushes and closes the current file; the next record opens the next one.
    pub fn close(&mut self) {
        if let Some(mut f) = self.file.take()
            && let Err(e) = f.flush()
        {
            self.fail(e);
        }
        self.file_bytes = 0;
    }

    fn open(&mut self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.config.dir)?;
        let path = self
            .config
            .dir
            .join(Self::file_name(self.role, self.run_id, self.seq));
        let mut f = BufWriter::with_capacity(64 * 1024, File::create(&path)?);
        let header = format::encode_header(&FileHeader {
            role: self.role,
            run_id: self.run_id,
            seq: self.seq,
            start_unix_ms: self.start_unix_ms,
            label: self.config.label.clone(),
        });
        f.write_all(&header)?;
        self.header_bytes = header.len() as u64;
        self.file_bytes = self.header_bytes;
        self.bytes_total += self.header_bytes;
        self.file = Some(f);
        self.kept.push_back(path);
        let keep = self.config.max_files.max(1) as usize;
        while self.kept.len() > keep {
            if let Some(old) = self.kept.pop_front() {
                // A file the operator already moved away is not an error.
                match std::fs::remove_file(&old) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    fn fail(&mut self, e: std::io::Error) {
        tracing::warn!(target: "regia_net::playtest", error = %e, "playtest recorder stopped writing");
        self.error = Some(e.to_string());
        self.file = None;
    }
}

impl Drop for RingWriter {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::playtest::format::{EventKind, EventRecord};

    fn mark(i: u64) -> Record {
        Record::Event(EventRecord {
            t_ms: i,
            kind: EventKind::Mark {
                text: "x".repeat(200),
            },
        })
    }

    #[test]
    fn keeps_at_most_max_files_and_bytes() {
        let dir = regia_test_utils::unique_temp_dir("playtest-ring");
        let mut cfg = RingConfig::new(&dir);
        cfg.max_file_bytes = MIN_FILE_BYTES;
        cfg.max_files = 3;
        let bound = cfg.max_run_bytes();
        let mut w = RingWriter::new(cfg, Role::Server, 7, 0);
        for i in 0..400 {
            w.write(&mark(i));
        }
        w.close();
        assert!(w.error().is_none());
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        assert_eq!(names.len(), 3);
        let total: u64 = names.iter().map(|p| std::fs::metadata(p).unwrap().len()).sum();
        assert!(total <= bound, "{total} > {bound}");
        // The newest files survive, and each one decodes on its own.
        let last = names.last().unwrap();
        let out = format::decode(&std::fs::read(last).unwrap()).unwrap();
        assert_eq!(out.header.run_id, 7);
        assert!(out.header.seq >= 2);
        assert!(matches!(
            out.records.last(),
            Some(Record::Event(EventRecord { t_ms: 399, .. }))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_other_runs_alone() {
        let dir = regia_test_utils::unique_temp_dir("playtest-ring-other");
        std::fs::create_dir_all(&dir).unwrap();
        let other = dir.join(RingWriter::file_name(Role::Server, 1, 0));
        std::fs::write(&other, b"keep").unwrap();
        let mut cfg = RingConfig::new(&dir);
        cfg.max_file_bytes = MIN_FILE_BYTES;
        cfg.max_files = 1;
        let mut w = RingWriter::new(cfg, Role::Server, 2, 0);
        for i in 0..100 {
            w.write(&mark(i));
        }
        drop(w);
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unwritable_folder_stops_the_writer_without_panicking() {
        let dir = regia_test_utils::unique_temp_dir("playtest-ring-bad");
        // A file where the folder should be.
        std::fs::remove_dir(&dir).unwrap();
        std::fs::write(&dir, b"not a dir").unwrap();
        let mut w = RingWriter::new(RingConfig::new(&dir), Role::Client, 3, 0);
        w.write(&mark(0));
        w.write(&mark(1));
        assert!(w.error().is_some());
        assert_eq!(w.records(), 0);
        let _ = std::fs::remove_file(&dir);
    }
}
