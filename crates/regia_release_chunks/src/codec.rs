// SPDX-License-Identifier: MPL-2.0
//! Compression of a finished tar. Shipping chunks use the `zstd` program (RFC 8878).
//! [`Identity`] copies bytes and exists so tests can force a size without a compressor.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use crate::ChunkError;

/// Compresses and decompresses one chunk file.
pub trait ChunkCodec {
    /// Short name recorded in errors (`identity`, `zstd`).
    fn name(&self) -> &'static str;

    /// File suffix of a written chunk (`tar` or `tar.zst`).
    fn extension(&self) -> &'static str;

    /// Writes the compressed form of `input` to `output`.
    ///
    /// # Errors
    ///
    /// `io_error`, `zstd_missing` or `zstd_failed`.
    fn compress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError>;

    /// Writes the uncompressed form of `input` to `output`.
    ///
    /// # Errors
    ///
    /// `io_error`, `zstd_missing` or `zstd_failed`.
    fn decompress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError>;
}

/// Copies the tar unchanged. Not a shipping chunk format: tests use it so a cap can be
/// checked without the `zstd` program. The file suffix is `tar`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Identity;

impl ChunkCodec for Identity {
    fn name(&self) -> &'static str {
        "identity"
    }

    fn extension(&self) -> &'static str {
        "tar"
    }

    fn compress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError> {
        copy_file(input, output)
    }

    fn decompress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError> {
        copy_file(input, output)
    }
}

/// The `zstd` program on `PATH`. Level is 1..=19 (positive only). Thread count is at least 1.
/// `long` passes `--long=27` when compressing.
#[derive(Debug, Clone, Copy)]
pub struct ZstdCli {
    level: u8,
    threads: u32,
    long: bool,
}

impl ZstdCli {
    /// A compressor with `level` (1..=19), `threads` (at least 1) and optional `--long=27`.
    ///
    /// # Errors
    ///
    /// `zstd_level_invalid` when the level or the thread count is outside that range.
    pub fn new(level: u8, threads: u32, long: bool) -> Result<Self, ChunkError> {
        if !(1..=19).contains(&level) {
            return Err(ChunkError::new(
                "zstd_level_invalid",
                format!("zstd level {level} is outside 1..=19"),
            ));
        }
        if threads == 0 {
            return Err(ChunkError::new(
                "zstd_level_invalid",
                "zstd thread count 0 is rejected; pass at least 1",
            ));
        }
        Ok(Self { level, threads, long })
    }

    /// Level 3, one thread, no long-window match. The pack command raises the level when asked.
    #[must_use]
    pub fn standard() -> Self {
        Self {
            level: 3,
            threads: 1,
            long: false,
        }
    }
}

impl ChunkCodec for ZstdCli {
    fn name(&self) -> &'static str {
        "zstd"
    }

    fn extension(&self) -> &'static str {
        "tar.zst"
    }

    fn compress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError> {
        let mut args = vec![
            "-q".to_string(),
            format!("-{}", self.level),
            format!("-T{}", self.threads),
            "-f".to_string(),
        ];
        if self.long {
            args.push("--long=27".to_string());
        }
        args.push("-o".to_string());
        args.push(output.display().to_string());
        args.push(input.display().to_string());
        run_zstd(&args)
    }

    /// Refuses a file that unpacks to more than 16 GiB with `archive_too_large`.
    fn decompress_file(&self, input: &Path, output: &Path) -> Result<(), ChunkError> {
        decompress_limited(input, output, MAX_UNPACKED_CHUNK_BYTES)
    }
}

/// Largest archive one chunk may unpack to, in bytes (16 GiB). A compressed chunk is below 2 GiB, and the updater
/// unpacks at most 8 GiB for a whole release.
pub(crate) const MAX_UNPACKED_CHUNK_BYTES: u64 = 16 * 1024 * 1024 * 1024;

/// Unpacks `input` to `output`, counting the bytes as they are written: a small file can unpack to any size, and
/// no header states the true one. On an error `output` is removed.
fn decompress_limited(input: &Path, output: &Path, limit: u64) -> Result<(), ChunkError> {
    let done = decompress_counted(input, output, limit);
    if done.is_err() {
        let _ = std::fs::remove_file(output);
    }
    done
}

fn decompress_counted(input: &Path, output: &Path, limit: u64) -> Result<(), ChunkError> {
    use std::process::Stdio;
    let mut out = File::create(output).map_err(|err| ChunkError::io(output, &err))?;
    let mut child = regia_core::program::command("zstd")
        .args(["-q", "-d", "-c", "--"])
        .arg(input)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| start_error(&err))?;
    // Read beside the output, so a program that says a lot cannot block on a full pipe.
    let errors = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = pipe.read_to_end(&mut text);
            text
        })
    });
    let copied = match child.stdout.take() {
        Some(pipe) => std::io::copy(&mut pipe.take(limit.saturating_add(1)), &mut out),
        None => Err(std::io::Error::other("zstd has no output")),
    };
    // The pipe is closed here, so a program with more to write stops; the kill covers one that does not.
    if !matches!(copied, Ok(bytes) if bytes <= limit) {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|err| ChunkError::new("zstd_failed", format!("could not wait for zstd: {err}")))?;
    let stderr = errors.and_then(|thread| thread.join().ok()).unwrap_or_default();
    if copied.map_err(|err| ChunkError::io(output, &err))? > limit {
        return Err(ChunkError::new(
            "archive_too_large",
            format!("{} unpacks to more than {limit} bytes", input.display()),
        ));
    }
    if !status.success() {
        return Err(exit_error(status, &stderr));
    }
    out.flush().map_err(|err| ChunkError::io(output, &err))
}

fn run_zstd(args: &[impl AsRef<std::ffi::OsStr>]) -> Result<(), ChunkError> {
    match regia_core::program::command("zstd").args(args).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(exit_error(output.status, &output.stderr)),
        Err(err) => Err(start_error(&err)),
    }
}

fn exit_error(status: std::process::ExitStatus, stderr: &[u8]) -> ChunkError {
    let detail = String::from_utf8_lossy(stderr);
    let detail = detail.trim();
    ChunkError::new(
        "zstd_failed",
        if detail.is_empty() {
            format!("zstd exited {status}")
        } else {
            format!("zstd exited {status}: {detail}")
        },
    )
}

fn start_error(err: &std::io::Error) -> ChunkError {
    if err.kind() == std::io::ErrorKind::NotFound {
        ChunkError::new("zstd_missing", "the zstd program is not on PATH")
    } else {
        ChunkError::new("zstd_failed", format!("could not run zstd: {err}"))
    }
}

pub(crate) fn copy_file(from: &Path, to: &Path) -> Result<(), ChunkError> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|err| ChunkError::io(parent, &err))?;
    }
    let mut input = regia_core::regular_file::open(from).map_err(|err| ChunkError::io(from, &err))?;
    let mut output = File::create(to).map_err(|err| ChunkError::io(to, &err))?;
    std::io::copy(&mut input, &mut output).map_err(|err| ChunkError::io(to, &err))?;
    output.flush().map_err(|err| ChunkError::io(to, &err))?;
    Ok(())
}

pub(crate) fn file_len(path: &Path) -> Result<u64, ChunkError> {
    let meta = std::fs::metadata(path).map_err(|err| ChunkError::io(path, &err))?;
    Ok(meta.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A few bytes can unpack to any number of zeros, so the output is counted while it is written and removed
    /// when it passes the limit.
    #[test]
    fn unpacking_stops_at_the_limit_and_leaves_nothing() {
        let dir = regia_test_utils::unique_temp_dir("chunk-codec-limit");
        let (raw, packed, out) = (dir.join("raw"), dir.join("packed"), dir.join("out"));
        std::fs::write(&raw, vec![0u8; 5_000_000]).expect("write");
        match ZstdCli::standard().compress_file(&raw, &packed) {
            Err(err) if err.code == "zstd_missing" => {
                eprintln!("skipped: the zstd program is not on PATH");
                return;
            }
            done => done.expect("compress"),
        }
        let err = decompress_limited(&packed, &out, 4_999_999).expect_err("over the limit");
        assert_eq!(err.code, "archive_too_large", "{}", err.message);
        assert!(!out.exists());
        decompress_limited(&packed, &out, 5_000_000).expect("at the limit");
        assert_eq!(std::fs::read(&out).expect("read").len(), 5_000_000);
        std::fs::write(&packed, b"not zstd").expect("write");
        assert_eq!(
            decompress_limited(&packed, &out, 100).expect_err("damaged").code,
            "zstd_failed"
        );
        assert!(!out.exists());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
