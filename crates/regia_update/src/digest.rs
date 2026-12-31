// SPDX-License-Identifier: MPL-2.0
//! SHA-256 of a downloaded archive (`ring::digest`), compared with the [`Artifact`] the signed
//! manifest names before the archive is unpacked.

use std::io::{self, Read};
use std::path::Path;

use crate::manifest::Artifact;

/// SHA-256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    out
}

/// SHA-256 of everything `reader` yields, and the number of bytes read.
///
/// # Errors
/// The reader's error.
pub fn sha256_reader(mut reader: impl Read) -> io::Result<([u8; 32], u64)> {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        context.update(&buf[..n]);
        total += n as u64;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(context.finish().as_ref());
    Ok((out, total))
}

/// Whether the file at `path` has exactly the size and SHA-256 `artifact` names. Reads at most one byte past the
/// declared size, so an oversized download is not hashed to its end.
///
/// # Errors
/// The file could not be opened or read.
pub fn matches_file(path: &Path, artifact: &Artifact) -> io::Result<bool> {
    let file = regia_core::regular_file::open(path)?;
    let (sum, size) = sha256_reader(file.take(artifact.size.saturating_add(1)))?;
    Ok(size == artifact.size && sum == artifact.sha256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex;

    #[test]
    fn known_vectors() {
        assert_eq!(
            hex::encode(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex::encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let (sum, size) = sha256_reader(&b"abc"[..]).unwrap_or_else(|err| panic!("{err}"));
        assert_eq!((sum, size), (sha256(b"abc"), 3));
    }

    #[test]
    fn a_download_matches_only_its_size_and_sum() {
        let dir = std::env::temp_dir().join(format!("regia-update-digest-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("partner-game.tar.gz");
        std::fs::write(&path, b"archive bytes").unwrap_or_else(|err| panic!("{err}"));
        let good = Artifact {
            url: "https://example.invalid/partner-game.tar.gz".to_owned(),
            size: 13,
            sha256: sha256(b"archive bytes"),
        };
        assert!(matches_file(&path, &good).unwrap_or(false));
        let short = Artifact {
            size: 12,
            ..good.clone()
        };
        assert!(!matches_file(&path, &short).unwrap_or(true));
        let long = Artifact {
            size: 14,
            ..good.clone()
        };
        assert!(!matches_file(&path, &long).unwrap_or(true));
        let other = Artifact {
            sha256: sha256(b"other"),
            ..good
        };
        assert!(!matches_file(&path, &other).unwrap_or(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
