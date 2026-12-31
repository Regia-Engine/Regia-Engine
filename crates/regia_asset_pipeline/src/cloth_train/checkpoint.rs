// SPDX-License-Identifier: MPL-2.0
//! Checkpoints of a training run.
//!
//! A checkpoint is private to the tool: magic, version, a BLAKE3 hash and a postcard body. It keeps every
//! number of the run in `f64`, so a resumed run continues with the same bits.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use super::episode::EpisodeState;
use super::error::ClothTrainError;
use super::optimizer::AdamW;
use super::train::TrainConfig;

const MAGIC: &[u8; 8] = b"RCLTRAIN";
const VERSION: u32 = 1;
const HEADER: usize = 8 + 4 + 32;

/// Everything a run needs to go on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Settings of the run.
    pub config: TrainConfig,
    /// BLAKE3 hash of the dataset manifest.
    pub manifest_blake3: [u8; 32],
    /// Optimizer steps done.
    pub step: u64,
    /// Samples rejected so far.
    pub rejected: u64,
    /// Network parameters.
    pub params: Vec<f64>,
    /// Optimizer moments.
    pub optimizer: AdamW,
    /// The running episodes.
    pub episodes: Vec<EpisodeState>,
}

impl Checkpoint {
    /// Encodes the checkpoint.
    ///
    /// # Errors
    /// [`ClothTrainError::CheckpointInvalid`] when the encoder fails.
    pub fn to_bytes(&self) -> Result<Vec<u8>, ClothTrainError> {
        let body =
            postcard::to_stdvec(self).map_err(|e| ClothTrainError::CheckpointInvalid(e.to_string()))?;
        let mut bytes = Vec::with_capacity(HEADER + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(blake3::hash(&body).as_bytes());
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    /// Decodes a checkpoint.
    ///
    /// # Errors
    /// [`ClothTrainError::CheckpointInvalid`] when the bytes are damaged or of another version.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ClothTrainError> {
        let invalid = |why: &str| ClothTrainError::CheckpointInvalid(why.to_owned());
        let (header, body) = bytes
            .split_at_checked(HEADER)
            .ok_or_else(|| invalid("the file is too short"))?;
        if &header[..8] != MAGIC {
            return Err(invalid("the file is not a cloth training checkpoint"));
        }
        if header[8..12] != VERSION.to_le_bytes() {
            return Err(invalid("the file has another version"));
        }
        if header[12..] != blake3::hash(body).as_bytes()[..] {
            return Err(invalid("the hash does not match"));
        }
        postcard::from_bytes(body).map_err(|e| ClothTrainError::CheckpointInvalid(e.to_string()))
    }

    /// Writes the checkpoint next to `path` and moves it into place, so that a stop in the middle of the
    /// write leaves the previous checkpoint whole.
    ///
    /// # Errors
    /// [`ClothTrainError::Io`] when the file cannot be written.
    pub fn save(&self, path: &Path) -> Result<(), ClothTrainError> {
        write_atomic(path, &self.to_bytes()?)
    }

    /// Reads the checkpoint at `path`.
    ///
    /// # Errors
    /// [`ClothTrainError::Io`] when the file cannot be read, [`ClothTrainError::CheckpointInvalid`] when
    /// it is damaged.
    pub fn load(path: &Path) -> Result<Self, ClothTrainError> {
        let bytes = std::fs::read(path).map_err(|source| ClothTrainError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_bytes(&bytes)
    }
}

/// Writes `bytes` to a temporary file beside `path` and renames it to `path`. The temporary name is
/// this call's own, so two runs that write one path do not mix their bytes.
///
/// # Errors
/// [`ClothTrainError::Io`] when a directory or file cannot be written.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ClothTrainError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut part = path.as_os_str().to_owned();
    part.push(format!(
        ".{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let part = std::path::PathBuf::from(part);
    let write = || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&part, bytes)?;
        std::fs::rename(&part, path)
    };
    write().map_err(|source| {
        let _ = std::fs::remove_file(&part);
        ClothTrainError::Io {
            path: path.to_path_buf(),
            source,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::write_atomic;

    /// Two runs that write one path at once leave the whole file of one of them.
    #[test]
    fn writers_of_one_path_do_not_mix() {
        let dir = regia_test_utils::unique_temp_dir("cloth-checkpoint-race");
        let path = dir.join("run.ckpt");
        let bodies = [vec![1u8; 2 << 20], vec![2u8; 3 << 20]];
        write_atomic(&path, &bodies[0]).expect("first");
        std::thread::scope(|scope| {
            for body in &bodies {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..20 {
                        write_atomic(path, body).expect("write");
                        let seen = std::fs::read(path).expect("read");
                        assert!(seen.iter().all(|byte| *byte == seen[0]), "mixed bytes");
                        assert_eq!(seen.len(), (1 + usize::from(seen[0])) << 20);
                    }
                });
            }
        });
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            1,
            "no part file stays"
        );
    }
}
