// SPDX-License-Identifier: MPL-2.0
//! Versioned, bounded Gaussian splat assets (`.gsplat`, format batch 4).
//!
//! Scalars are little-endian IEEE-754 binary32; coefficients are RGB-interleaved
//! real SH through degree three. Rotations are unit quaternions in XYZW order.

/// Current cooked splat version.
pub const SPLAT_FORMAT_VERSION: u32 = 1;
/// Maximum records accepted by the loader.
pub const MAX_SPLATS: usize = 1_000_000;
/// Bytes in one fixed-width record.
pub const SPLAT_RECORD_BYTES: usize = 59 * 4;
/// Bytes in the version, count, degree and checksum header.
pub const SPLAT_HEADER_BYTES: usize = 56;
/// Maximum cooked file size.
pub const MAX_SPLAT_BYTES: usize = SPLAT_HEADER_BYTES + MAX_SPLATS * SPLAT_RECORD_BYTES;
const MAGIC: &[u8; 8] = b"RGSPLAT\0";

/// One oriented Gaussian in meters, with linear opacity and SH color.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GaussianSplat {
    /// World-space mean, +Y up.
    pub position: [f32; 3],
    /// Positive standard deviation along each local axis, meters.
    pub scale: [f32; 3],
    /// Unit quaternion, XYZW.
    pub rotation: [f32; 4],
    /// Peak opacity in 0..=1.
    pub opacity: f32,
    /// RGB coefficients in increasing band/order; unused bands must be zero.
    pub sh: [[f32; 3]; 16],
}
impl Default for GaussianSplat {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            scale: [0.01; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            opacity: 1.0,
            sh: [[0.0; 3]; 16],
        }
    }
}

/// Stable reason for refusing an invalid asset or source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SplatError(
    /// Lowercase protocol error code.
    pub &'static str,
);

/// Validated immutable records; construction checks the complete asset before publication.
#[derive(Debug, Clone, PartialEq)]
pub struct SplatAsset {
    degree: u32,
    splats: Vec<GaussianSplat>,
}
impl SplatAsset {
    /// Validates a new asset without changing its values.
    ///
    /// # Errors
    /// Rejects excessive counts, degree > 3, nonfinite data, non-unit rotations,
    /// invalid opacity/scales, or nonzero coefficients outside the declared degree.
    pub fn new(degree: u32, splats: Vec<GaussianSplat>) -> Result<Self, SplatError> {
        if degree > 3 || splats.len() > MAX_SPLATS {
            return Err(SplatError("splat_limit"));
        }
        let coefficients = ((degree + 1) * (degree + 1)) as usize;
        for s in &splats {
            if s.position
                .iter()
                .chain(&s.scale)
                .chain(&s.rotation)
                .chain([&s.opacity])
                .chain(s.sh.iter().flatten())
                .any(|v| !v.is_finite())
                || s.position.iter().any(|v| v.abs() > 1.0e8)
                || s.scale.iter().any(|v| *v <= 0.0 || *v > 1.0e6)
                || !(0.0..=1.0).contains(&s.opacity)
                || (s.rotation.iter().map(|v| v * v).sum::<f32>() - 1.0).abs() > 1.0e-4
                || s.sh.iter().flatten().any(|v| v.abs() > 1.0e6)
                || s.sh[coefficients..].iter().flatten().any(|v| *v != 0.0)
            {
                return Err(SplatError("splat_invalid_record"));
            }
        }
        Ok(Self { degree, splats })
    }

    /// Spherical harmonic degree (0..=3).
    #[must_use]
    pub fn degree(&self) -> u32 {
        self.degree
    }
    /// Validated records in stable source order.
    #[must_use]
    pub fn splats(&self) -> &[GaussianSplat] {
        &self.splats
    }

    /// Canonical binary form, with a BLAKE3 checksum of header fields and payload.
    ///
    /// # Errors
    /// Reserved for future migration/encoding failures.
    #[tracing::instrument(skip_all)]
    pub fn encode(&self) -> Result<Vec<u8>, SplatError> {
        let mut out = Vec::with_capacity(SPLAT_HEADER_BYTES + self.splats.len() * SPLAT_RECORD_BYTES);
        out.extend_from_slice(MAGIC);
        for v in [SPLAT_FORMAT_VERSION, self.degree, self.splats.len() as u32, 0] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&[0; 32]);
        for s in &self.splats {
            for v in s
                .position
                .iter()
                .chain(&s.scale)
                .chain(&s.rotation)
                .chain([&s.opacity])
                .chain(s.sh.iter().flatten())
            {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        let hash = checksum(&out);
        out[24..56].copy_from_slice(hash.as_bytes());
        Ok(out)
    }

    /// Reads exactly one asset, validating lengths before allocation and floats before use.
    ///
    /// # Errors
    /// `splat_header`, `splat_version`, `splat_limit`, `splat_length`,
    /// `splat_checksum`, or `splat_invalid_record`.
    #[tracing::instrument(skip_all)]
    pub fn decode(bytes: &[u8]) -> Result<Self, SplatError> {
        if bytes.len() < 12 || bytes.get(..8) != Some(MAGIC) {
            return Err(SplatError("splat_header"));
        }
        let word = |offset| -> u32 {
            let mut a = [0; 4];
            a.copy_from_slice(&bytes[offset..offset + 4]);
            u32::from_le_bytes(a)
        };
        if word(8) != SPLAT_FORMAT_VERSION {
            return Err(SplatError("splat_version"));
        }
        if bytes.len() < SPLAT_HEADER_BYTES {
            return Err(SplatError("splat_header"));
        }
        let degree = word(12);
        let count = word(16) as usize;
        if count > MAX_SPLATS || degree > 3 {
            return Err(SplatError("splat_limit"));
        }
        if word(20) != 0 {
            return Err(SplatError("splat_header"));
        }
        if bytes.len() != SPLAT_HEADER_BYTES + count * SPLAT_RECORD_BYTES {
            return Err(SplatError("splat_length"));
        }
        if checksum(bytes).as_bytes() != &bytes[24..56] {
            return Err(SplatError("splat_checksum"));
        }
        let mut records = Vec::with_capacity(count);
        for b in bytes[SPLAT_HEADER_BYTES..].as_chunks::<SPLAT_RECORD_BYTES>().0 {
            let values: [f32; 59] = std::array::from_fn(|i| {
                let mut word = [0; 4];
                word.copy_from_slice(&b[4 * i..4 * i + 4]);
                f32::from_le_bytes(word)
            });
            records.push(GaussianSplat {
                position: std::array::from_fn(|i| values[i]),
                scale: std::array::from_fn(|i| values[3 + i]),
                rotation: std::array::from_fn(|i| values[6 + i]),
                opacity: values[10],
                sh: std::array::from_fn(|i| std::array::from_fn(|c| values[11 + i * 3 + c])),
            });
        }
        Self::new(degree, records)
    }
}
fn checksum(bytes: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(&bytes[..24]);
    hash.update(&bytes[SPLAT_HEADER_BYTES..]);
    hash.finalize()
}

/// Ordered wire shape for format checking.
#[must_use]
pub fn splat_schema_fingerprint() -> String {
    "RGSPLAT\\0;version:u32le;degree:u32le;count:u32le;reserved:u32le=0;blake3(header[0..24]+records):[u8;32];records[count]{position:[f32le;3],scale:[f32le;3],rotation_xyzw:[f32le;4],opacity:f32le,sh_rgb:[[f32le;3];16]}".into()
}
/// Older versions with registered migration steps; empty for this new family.
#[must_use]
pub fn splat_migration_sources() -> Vec<u32> {
    Vec::new()
}
/// Migration entry point: validates v1 unchanged; refuses unknown versions.
///
/// # Errors
/// The same errors as [`SplatAsset::decode`].
pub fn migrate_splat(bytes: &[u8]) -> Result<Vec<u8>, SplatError> {
    SplatAsset::decode(bytes)?.encode()
}

/// Cooked asset type path, stable independently of the source importer.
pub const SPLAT_TYPE_PATH: &str = "regia_asset::gaussian_splats::SplatAsset";

/// Generic asset-server loader for cooked splat payloads.
#[derive(Debug, Default, Clone, Copy)]
pub struct SplatAssetLoader;
impl crate::AssetLoader for SplatAssetLoader {
    type Asset = SplatAsset;
    fn type_tag(&self) -> crate::AssetTypeTag {
        crate::AssetTypeTag(regia_core::id::TypePathHash::of(SPLAT_TYPE_PATH))
    }
    fn load(
        &self,
        payload: &[u8],
        _ctx: &mut crate::LoadContext<'_>,
    ) -> Result<Self::Asset, crate::AssetLoadError> {
        SplatAsset::decode(payload).map_err(|e| crate::AssetLoadError::Invalid(e.to_string()))
    }
    fn kind(&self) -> &'static str {
        "splat"
    }
    fn cpu_bytes(&self, asset: &Self::Asset) -> u64 {
        (asset.splats.len() * std::mem::size_of::<GaussianSplat>()) as u64
    }
}
