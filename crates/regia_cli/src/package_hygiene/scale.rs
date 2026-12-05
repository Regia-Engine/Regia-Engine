// SPDX-License-Identifier: MPL-2.0
//! Package-stream workload of the content scale proof (CT-32, ADR-8684): one synthetic file of
//! `size` bytes scanned by [`audit_tree`], recorded as a
//! [`regia_asset_pipeline::content_scale::ScaleRow`]. The scan's own counters are reused as they
//! are: bytes scanned, the charged scan memory, matcher work and completeness.

use std::io::Write;
use std::path::Path;

use regia_asset_pipeline::content_scale::{RowStatus, ScaleCounters, ScaleRow, Workload};

use super::{Policy, Report, audit_tree};

/// How the synthetic stream is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFill {
    /// Deterministic printable bytes written in 1 MiB blocks (the stream really hits storage).
    Pattern,
    /// A sparse file of zeros (`set_len`): no disk space; storage throughput is not measured.
    Sparse,
}

const PLANTED: &[u8] = b"scale-proof-planted-term";

/// Writes `dir/stream.bin` (`size` bytes; with [`StreamFill::Pattern`] the planted term
/// `scale-proof-planted-term` closes the stream) and scans `dir` with `policy`. The temporary file
/// is removed before returning.
pub fn run_package_stream(size: u64, policy: &Policy, dir: &Path, fill: StreamFill) -> ScaleRow {
    let _span = tracing::info_span!(target: "regia_cli", "content_scale_package_stream", size).entered();
    let path = dir.join("stream.bin");
    if let Err(e) = write_stream(&path, size, fill) {
        let _ = std::fs::remove_file(&path);
        return ScaleRow::failed(
            Workload::PackageStream,
            size,
            "content_scale_io",
            e.to_string(),
            ScaleCounters::default(),
        );
    }
    let result = audit_tree(dir, policy);
    let _ = std::fs::remove_file(&path);
    match result {
        Ok(report) => {
            let counters = counters_of(size, &report);
            if report.complete {
                ScaleRow::complete(Workload::PackageStream, size, counters)
            } else {
                ScaleRow {
                    status: RowStatus::Incomplete,
                    code: Some("package_hygiene_limit".into()),
                    detail: report.incomplete_reason.clone(),
                    ..ScaleRow::complete(Workload::PackageStream, size, counters)
                }
            }
        }
        Err(e) => {
            let counters = e
                .report
                .as_deref()
                .map_or_else(ScaleCounters::default, |r| counters_of(size, r));
            ScaleRow::failed(Workload::PackageStream, size, e.code, e.to_string(), counters)
        }
    }
}

fn counters_of(size: u64, report: &Report) -> ScaleCounters {
    ScaleCounters {
        elements: size,
        work: report.work,
        work_kind: "matcher_work".into(),
        work_bound: report.limits.max_work,
        reads: report.files_scanned,
        read_bytes: report.bytes_scanned,
        peak_charged_bytes: report.peak_memory_bytes,
        charged_limit_bytes: report.limits.max_memory_bytes,
        findings: report.findings.len() as u64,
        ..ScaleCounters::default()
    }
}

fn write_stream(path: &Path, size: u64, fill: StreamFill) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(path)?;
    match fill {
        StreamFill::Sparse => file.set_len(size),
        StreamFill::Pattern => {
            let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
            let block: Vec<u8> = (0..1_u32 << 20).map(|i| b'a' + (i % 23) as u8).collect();
            let body = size.saturating_sub(PLANTED.len() as u64);
            let mut left = body;
            while left > 0 {
                let n = left.min(block.len() as u64) as usize;
                out.write_all(&block[..n])?;
                left -= n as u64;
            }
            let tail = (size - body) as usize;
            out.write_all(&PLANTED[PLANTED.len() - tail..])?;
            out.flush()
        }
    }
}
