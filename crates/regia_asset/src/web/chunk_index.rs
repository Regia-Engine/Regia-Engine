// SPDX-License-Identifier: MPL-2.0
//! The per-pack chunk hash index of the web envelope (ADR-11329).

use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::WebAssetError;

/// Version of [`WebChunkIndex`].
pub const WEB_CHUNK_INDEX_VERSION: u32 = 1;
/// Default chunk size: 256 KiB (small enough to bound a wasted retry, large enough that the index
/// stays small: 4 KiB of hashes per 32 MiB of pack).
pub const WEB_CHUNK_SIZE_DEFAULT: u32 = 256 * 1024;
/// Smallest accepted chunk size.
pub const WEB_CHUNK_SIZE_MIN: u32 = 4096;
/// Largest accepted chunk size.
pub const WEB_CHUNK_SIZE_MAX: u32 = 8 << 20;

/// Longest pack file name.
const MAX_FILE_NAME: usize = 128;

/// A shipped pack split into fixed-size chunks, each with its own full BLAKE3 hash. Built at cook
/// time from the unchanged pack bytes; the pack format itself is not touched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebChunkIndex {
    /// [`WEB_CHUNK_INDEX_VERSION`].
    pub version: u32,
    /// Pack file name, relative to the package's pack directory (no path separators).
    pub file: String,
    /// Pack length in bytes.
    pub size: u64,
    /// BLAKE3 of the whole pack, lowercase hex (the same value a content manifest records).
    pub hash: String,
    /// Chunk length in bytes; the last chunk may be shorter.
    pub chunk_size: u32,
    /// BLAKE3 of each chunk, lowercase hex, in order.
    pub chunks: Vec<String>,
}

impl WebChunkIndex {
    /// Indexes `bytes`, the pack called `file`.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] for a chunk size outside
    /// [`WEB_CHUNK_SIZE_MIN`]..=[`WEB_CHUNK_SIZE_MAX`] or a file name with a path separator.
    pub fn build(file: &str, bytes: &[u8], chunk_size: u32) -> Result<Self, WebAssetError> {
        check_chunk_size(chunk_size)?;
        check_file_name(file)?;
        let chunks = bytes
            .chunks(chunk_size as usize)
            .map(|c| blake3::hash(c).to_hex().to_string())
            .collect();
        Ok(Self {
            version: WEB_CHUNK_INDEX_VERSION,
            file: file.to_owned(),
            size: bytes.len() as u64,
            hash: blake3::hash(bytes).to_hex().to_string(),
            chunk_size,
            chunks,
        })
    }

    /// Checks the index is self-consistent: version, chunk size, file name, chunk count and hash
    /// shapes.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] naming the first problem.
    pub fn validate(&self) -> Result<(), WebAssetError> {
        if self.version != WEB_CHUNK_INDEX_VERSION {
            return Err(invalid(format!(
                "{}: chunk index version {} (this build reads {WEB_CHUNK_INDEX_VERSION})",
                self.file, self.version
            )));
        }
        check_chunk_size(self.chunk_size)?;
        check_file_name(&self.file)?;
        let expected = self.size.div_ceil(u64::from(self.chunk_size));
        if self.chunks.len() as u64 != expected || u32::try_from(expected).is_err() {
            return Err(invalid(format!(
                "{}: {} chunk hashes for {} bytes in {}-byte chunks (expected {expected})",
                self.file,
                self.chunks.len(),
                self.size,
                self.chunk_size
            )));
        }
        for h in std::iter::once(&self.hash).chain(&self.chunks) {
            if h.len() != 64
                || !h
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid(format!("{}: malformed BLAKE3 hex {h:?}", self.file)));
            }
        }
        Ok(())
    }

    /// Number of chunks.
    #[must_use]
    pub fn chunk_count(&self) -> u32 {
        u32::try_from(self.chunks.len()).unwrap_or(u32::MAX)
    }

    /// Byte range of chunk `i` in the pack, `None` past the end.
    #[must_use]
    pub fn chunk_range(&self, i: u32) -> Option<Range<u64>> {
        if i >= self.chunk_count() {
            return None;
        }
        let start = u64::from(i) * u64::from(self.chunk_size);
        Some(start..(start + u64::from(self.chunk_size)).min(self.size))
    }

    /// Length of chunk `i`, 0 past the end.
    #[must_use]
    pub fn chunk_len(&self, i: u32) -> u64 {
        self.chunk_range(i).map_or(0, |r| r.end - r.start)
    }

    /// The chunks a byte range of the pack touches, `None` when the range leaves the pack. An empty
    /// range touches no chunk.
    #[must_use]
    pub fn chunks_covering(&self, range: &Range<u64>) -> Option<Range<u32>> {
        if range.start > range.end || range.end > self.size {
            return None;
        }
        let cs = u64::from(self.chunk_size);
        let first = u32::try_from(range.start / cs).ok()?;
        if range.is_empty() {
            return Some(first..first);
        }
        let last = u32::try_from((range.end - 1) / cs).ok()?;
        Some(first..last + 1)
    }

    /// Checks `bytes` are exactly chunk `i`: its length first, then its full BLAKE3.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::SizeMismatch`] or [`WebAssetError::HashMismatch`];
    /// [`WebAssetError::PlanInvalid`] for a chunk number past the end.
    pub fn verify_chunk(&self, i: u32, bytes: &[u8]) -> Result<(), WebAssetError> {
        let Some(range) = self.chunk_range(i) else {
            return Err(invalid(format!("{}: no chunk {i}", self.file)));
        };
        let expected = range.end - range.start;
        if bytes.len() as u64 != expected {
            return Err(WebAssetError::SizeMismatch {
                file: self.file.clone(),
                chunk: i,
                expected,
                got: bytes.len() as u64,
            });
        }
        let want = blake3::Hash::from_hex(self.chunks[i as usize].as_bytes())
            .map_err(|_| invalid(format!("{}: malformed hash of chunk {i}", self.file)))?;
        // blake3::Hash equality is constant time.
        if blake3::hash(bytes) != want {
            return Err(WebAssetError::HashMismatch {
                file: self.file.clone(),
                chunk: i,
            });
        }
        Ok(())
    }

    /// File name of chunk `i` for hosts that cannot serve HTTP ranges: `<file>.c<i, 5 digits>`.
    /// The packager writes these next to the pack; the cache stores every chunk under this name.
    #[must_use]
    pub fn chunk_file_name(&self, i: u32) -> String {
        format!("{}.c{i:05}", self.file)
    }

    /// Splits the pack into its chunk files (name, bytes), for hosts without range support.
    ///
    /// # Errors
    ///
    /// [`WebAssetError::PlanInvalid`] when `bytes` is not the indexed pack.
    pub fn split_chunk_files<'a>(&self, bytes: &'a [u8]) -> Result<Vec<(String, &'a [u8])>, WebAssetError> {
        if bytes.len() as u64 != self.size || blake3::hash(bytes).to_hex().as_str() != self.hash {
            return Err(invalid(format!("{}: bytes are not the indexed pack", self.file)));
        }
        Ok(bytes
            .chunks(self.chunk_size as usize)
            .enumerate()
            .map(|(i, c)| (self.chunk_file_name(u32::try_from(i).unwrap_or(u32::MAX)), c))
            .collect())
    }

    /// Joins the chunks of the pack, in order, back into the cooked file and checks its length and
    /// whole-file BLAKE3: the inverse of [`Self::split_chunk_files`].
    ///
    /// # Errors
    ///
    /// [`WebAssetError::SizeMismatch`] or [`WebAssetError::HashMismatch`] naming the first bad chunk;
    /// [`WebAssetError::PlanInvalid`] for a wrong number of chunks, or when every chunk matches and
    /// the whole file does not (the index disagrees with itself).
    pub fn join_chunks<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Vec<u8>, WebAssetError> {
        // `size` comes from a file: no allocation is sized by it before the chunks back it.
        let mut out = Vec::new();
        let mut count = 0u32;
        for chunk in chunks {
            let Some(expected) = self.chunk_range(count).map(|r| r.end - r.start) else {
                return Err(invalid(format!(
                    "{}: more than {} chunks",
                    self.file,
                    self.chunk_count()
                )));
            };
            if chunk.len() as u64 != expected {
                return Err(WebAssetError::SizeMismatch {
                    file: self.file.clone(),
                    chunk: count,
                    expected,
                    got: chunk.len() as u64,
                });
            }
            out.extend_from_slice(chunk);
            count += 1;
        }
        if count != self.chunk_count() {
            return Err(invalid(format!(
                "{}: {count} of {} chunks",
                self.file,
                self.chunk_count()
            )));
        }
        if blake3::hash(&out).to_hex().as_str() != self.hash {
            for (i, chunk) in out.chunks(self.chunk_size as usize).enumerate() {
                self.verify_chunk(u32::try_from(i).unwrap_or(u32::MAX), chunk)?;
            }
            return Err(invalid(format!(
                "{}: the chunks match and the whole file's hash does not",
                self.file
            )));
        }
        Ok(out)
    }
}

fn invalid(msg: String) -> WebAssetError {
    WebAssetError::PlanInvalid(msg)
}

fn check_chunk_size(chunk_size: u32) -> Result<(), WebAssetError> {
    if (WEB_CHUNK_SIZE_MIN..=WEB_CHUNK_SIZE_MAX).contains(&chunk_size) {
        Ok(())
    } else {
        Err(invalid(format!(
            "chunk size {chunk_size} is outside {WEB_CHUNK_SIZE_MIN}..={WEB_CHUNK_SIZE_MAX}"
        )))
    }
}

/// Pack and chunk names are plain file names: ascii letters, digits, `.`, `_`, `-`; no
/// separators, no leading dot, so a URL or cache key built from one cannot traverse.
pub(crate) fn check_file_name(file: &str) -> Result<(), WebAssetError> {
    let ok = !file.is_empty()
        && file.len() <= MAX_FILE_NAME
        && !file.starts_with('.')
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "pack file name {file:?} is not a plain file name"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    #[test]
    fn ranges_cover_exactly_the_touched_chunks() {
        let bytes = pack(10_000);
        let idx = WebChunkIndex::build("base.fpak", &bytes, 4096).expect("valid test input");
        idx.validate().expect("valid test input");
        assert_eq!(idx.chunk_count(), 3);
        assert_eq!(idx.chunk_range(2), Some(8192..10_000));
        assert_eq!(idx.chunk_len(2), 1808);
        assert_eq!(idx.chunks_covering(&(0..1)), Some(0..1));
        assert_eq!(idx.chunks_covering(&(4095..4097)), Some(0..2));
        assert_eq!(idx.chunks_covering(&(4096..8192)), Some(1..2));
        assert_eq!(idx.chunks_covering(&(9000..9000)), Some(2..2));
        assert_eq!(idx.chunks_covering(&(0..10_001)), None);
        for i in 0..3 {
            let r = idx.chunk_range(i).expect("valid test input");
            idx.verify_chunk(i, &bytes[r.start as usize..r.end as usize])
                .expect("valid test input");
        }
    }

    #[test]
    fn chunk_files_join_back_into_the_cooked_file() {
        for len in [0, 1, 4096, 10_000] {
            let bytes = pack(len);
            let idx = WebChunkIndex::build("base.fpak", &bytes, 4096).expect("valid test input");
            let files = idx.split_chunk_files(&bytes).expect("the indexed bytes");
            let joined = idx.join_chunks(files.into_iter().map(|(_, chunk)| chunk));
            assert_eq!(joined.expect("every chunk is there"), bytes, "{len} bytes");
        }
    }

    #[test]
    fn a_join_of_wrong_chunks_is_refused() {
        let bytes = pack(10_000);
        let idx = WebChunkIndex::build("base.fpak", &bytes, 4096).expect("valid test input");
        let good: Vec<&[u8]> = bytes.chunks(4096).collect();
        let refused = |chunks: &[&[u8]]| {
            idx.join_chunks(chunks.iter().copied())
                .expect_err("the input is refused")
        };
        let mut damaged = good[1].to_vec();
        damaged[99] ^= 1;
        assert_eq!(
            refused(&[good[0], &damaged, good[2]]),
            WebAssetError::HashMismatch {
                file: "base.fpak".to_owned(),
                chunk: 1
            }
        );
        // Two chunks of the same length in the wrong order.
        assert_eq!(
            refused(&[good[1], good[0], good[2]]).code(),
            "web_chunk_hash_mismatch"
        );
        assert_eq!(refused(&[good[0], good[2]]).code(), "web_chunk_size_mismatch");
        assert_eq!(refused(&good[..2]).code(), "web_plan_invalid");
        assert_eq!(
            refused(&[good[0], good[1], good[2], good[2]]).code(),
            "web_plan_invalid"
        );
        // Every chunk hash matches and the recorded whole-file hash does not.
        let mut wrong = idx.clone();
        wrong.hash = blake3::hash(b"another file").to_hex().to_string();
        let error = wrong.join_chunks(good).expect_err("the input is refused");
        assert_eq!(error.code(), "web_plan_invalid");
    }

    #[test]
    fn a_flipped_or_short_chunk_is_refused() {
        let bytes = pack(9000);
        let idx = WebChunkIndex::build("base.fpak", &bytes, 4096).expect("valid test input");
        let mut c = bytes[..4096].to_vec();
        c[17] ^= 1;
        assert_eq!(
            idx.verify_chunk(0, &c).expect_err("the input is refused").code(),
            "web_chunk_hash_mismatch"
        );
        assert_eq!(
            idx.verify_chunk(0, &bytes[..4095])
                .expect_err("the input is refused")
                .code(),
            "web_chunk_size_mismatch"
        );
        assert_eq!(
            idx.verify_chunk(9, &bytes[..1])
                .expect_err("the input is refused")
                .code(),
            "web_plan_invalid"
        );
    }

    #[test]
    fn malformed_indexes_and_names_are_refused() {
        let bytes = pack(5000);
        let mut idx = WebChunkIndex::build("base.fpak", &bytes, 4096).expect("valid test input");
        idx.chunks.pop();
        assert!(idx.validate().is_err());
        for bad in ["", "../x.fpak", "a/b", ".hidden", "a\\b", "x y"] {
            assert!(WebChunkIndex::build(bad, &bytes, 4096).is_err(), "{bad}");
        }
        assert!(WebChunkIndex::build("a.fpak", &bytes, 100).is_err());
        let files = WebChunkIndex::build("a.fpak", &bytes, 4096)
            .expect("valid test input")
            .split_chunk_files(&bytes)
            .expect("valid test input");
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].0, "a.fpak.c00001");
        assert_eq!(files[1].1.len(), 904);
    }
}
