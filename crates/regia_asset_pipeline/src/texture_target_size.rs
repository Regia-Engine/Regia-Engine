// SPDX-License-Identifier: MPL-2.0
//! What a raster texture costs on each packaging target after its import settings: the format the
//! cook picks for the target, the cooked size, the bytes of the GPU mip chain and the bytes of the
//! cooked file.
//!
//! The estimate is computed from the source size, its alpha and the settings, without encoding:
//! block-compressed formats have a fixed size per block, so the GPU bytes of a chain are exact and
//! the file bytes differ from a real cook only by the varint width of one metadata value (a few
//! bytes). It follows the same choices as the cook: `max_size` (and the cook diet's cap) halves the
//! image, `compress: false` or an image smaller than one block stays RGBA8, desktop targets take
//! BCn by usage and quality, mobile targets take ASTC or ETC2 by the project's
//! `[cook.textures.android]` policy. The file bytes are the cooked asset before pak compression.

use std::path::Path;

use ktx2::Format;
use regia_asset::{MIP_STREAM_KEY, MipStreamMeta, TextureCookUsage};

use crate::ktx2_write::{AstcBlock, BcnFormat};
use crate::texture_compress::{AndroidTextureFormat, TextureCookQuality, astc_block_for, etc2_kind_for};
use crate::texture_policy::TexturePolicy;
use crate::texture_settings::{TextureImporterSettings, usage_from_file_name};

/// Source extensions the estimate refuses: HDR images cook by `hdr_encoding` and container
/// textures (DDS, KTX2) keep their own encoded levels.
const NOT_ESTIMATED: [&str; 4] = ["hdr", "exr", "dds", "ktx2"];

/// One packaging target's cost for a texture.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct TextureTargetSize {
    /// The platform target (`linux`, `windows`, `android`, `macos`, `ios`).
    pub platform: String,
    /// The cooked format (`BC7 sRGB`, `ASTC 6x6`, `ETC2 RGB8 sRGB`, `RGBA8`).
    pub format: String,
    /// Cooked width after `max_size`, texels.
    pub width: u32,
    /// Cooked height after `max_size`, texels.
    pub height: u32,
    /// Mip levels, down to 1×1.
    pub mips: u32,
    /// Bytes of the whole mip chain in GPU memory.
    pub memory_bytes: u64,
    /// Bytes of the cooked asset file (before pak compression).
    pub disk_bytes: u64,
}

/// The source image a target estimate starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureSizeSource {
    /// Source width, texels.
    pub width: u32,
    /// Source height, texels.
    pub height: u32,
    /// Whether any source texel has alpha below 255 (selects BC3 / ETC2 RGBA8 where the cook does).
    pub has_alpha: bool,
    /// The usage the texture cooks as.
    pub usage: TextureCookUsage,
}

/// The cost of `source` on `platform` under `settings`, at the project's fallback `quality` and
/// texture `policy` ([`TexturePolicy::from_manifest_toml`] for that platform).
#[must_use]
pub fn texture_target_size(
    source: &TextureSizeSource,
    settings: &TextureImporterSettings,
    quality: TextureCookQuality,
    policy: TexturePolicy,
    platform: &str,
) -> TextureTargetSize {
    let (width, height) = settings.fit_size(source.width, source.height);
    let mips = mip_count(width, height);
    let quality = settings.quality_or(quality);
    let encoding = if !settings.compress() || width < 4 || height < 4 {
        None
    } else if crate::is_mobile_cook_platform(platform) {
        Some(mobile_encoding(source, policy, quality, width, height))
    } else {
        Some(desktop_encoding(source, quality))
    };
    let (format, memory_bytes, disk_bytes) = match encoding {
        Some(enc) => {
            let payload = chain_bytes(width, height, enc.block);
            let disk = cooked_texture_len(width, height, ktx2_len(enc.vk, mips, payload, width, height));
            (enc.label, payload, disk)
        }
        None => {
            let level0 = u64::from(width) * u64::from(height) * 4;
            let disk =
                varint_len(u64::from(width)) + varint_len(u64::from(height)) + varint_len(level0) + level0;
            ("RGBA8".to_owned(), chain_bytes(width, height, (1, 1, 4)), disk)
        }
    };
    TextureTargetSize {
        platform: platform.to_owned(),
        format,
        width,
        height,
        mips,
        memory_bytes,
        disk_bytes,
    }
}

/// The cost of the raster image at `source_path` (`width`×`height`, `has_alpha`) on each of
/// `platforms`, reading its `.meta` import settings and the project manifest text `manifest`
/// (`None`: no manifest, every default).
///
/// # Errors
/// The source is an HDR or container texture (no estimate), or the manifest's `[cook]` texture
/// keys are invalid.
pub fn texture_target_sizes(
    manifest: Option<&str>,
    source_path: &Path,
    width: u32,
    height: u32,
    has_alpha: bool,
    platforms: &[String],
) -> Result<Vec<TextureTargetSize>, String> {
    let _span = tracing::info_span!("texture_target_sizes", targets = platforms.len()).entered();
    let ext = source_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if NOT_ESTIMATED.contains(&ext.as_str()) {
        return Err(format!(
            "{}: .{ext} sources keep their own encoding; no per-target estimate",
            source_path.display()
        ));
    }
    let settings = TextureImporterSettings::for_source(source_path);
    let source = TextureSizeSource {
        width,
        height,
        has_alpha,
        usage: settings.usage_or(usage_from_file_name(source_path)),
    };
    let quality = match manifest {
        Some(text) => crate::project_texture_quality::ProjectTextureQuality::from_manifest_toml(text)?,
        None => crate::project_texture_quality::ProjectTextureQuality::default(),
    }
    .cook_quality();
    platforms
        .iter()
        .map(|platform| {
            let policy = match manifest {
                Some(text) => TexturePolicy::from_manifest_toml(text, platform)?,
                None => TexturePolicy::default(),
            };
            Ok(texture_target_size(&source, &settings, quality, policy, platform))
        })
        .collect()
}

/// A block encoding: its label, VkFormat and `(block width, block height, bytes per block)`.
struct Encoding {
    label: String,
    vk: Format,
    block: (u32, u32, u64),
}

fn desktop_encoding(source: &TextureSizeSource, quality: TextureCookQuality) -> Encoding {
    let format = match source.usage {
        TextureCookUsage::NormalMap => BcnFormat::Bc5,
        TextureCookUsage::Mask => BcnFormat::Bc4,
        TextureCookUsage::ColorLinear => BcnFormat::Bc7Linear,
        TextureCookUsage::ColorSrgb | TextureCookUsage::Ui => match quality {
            TextureCookQuality::High => BcnFormat::Bc7Srgb,
            TextureCookQuality::Low if source.has_alpha => BcnFormat::Bc3Srgb,
            TextureCookQuality::Low => BcnFormat::Bc1Srgb,
        },
    };
    let label = match format {
        BcnFormat::Bc1Srgb => "BC1 sRGB",
        BcnFormat::Bc1Linear => "BC1",
        BcnFormat::Bc3Srgb => "BC3 sRGB",
        BcnFormat::Bc3Linear => "BC3",
        BcnFormat::Bc4 => "BC4",
        BcnFormat::Bc5 => "BC5",
        BcnFormat::Bc7Linear => "BC7",
        BcnFormat::Bc7Srgb => "BC7 sRGB",
    };
    let (bw, bh, bpb) = format.block_dims();
    Encoding {
        label: label.to_owned(),
        // Every `BcnFormat` has a VkFormat; the fallback keeps the size right if one ever errs.
        vk: format.vk_format().unwrap_or(Format::BC7_UNORM_BLOCK),
        block: (bw, bh, bpb as u64),
    }
}

fn mobile_encoding(
    source: &TextureSizeSource,
    policy: TexturePolicy,
    quality: TextureCookQuality,
    width: u32,
    height: u32,
) -> Encoding {
    let srgb_usage = matches!(source.usage, TextureCookUsage::ColorSrgb | TextureCookUsage::Ui);
    match policy.android_format {
        AndroidTextureFormat::Astc => {
            let block = astc_block_for(source.usage, policy.astc_profile.quality(quality), width, height);
            let (bw, bh) = block.block_size();
            let name = match block {
                AstcBlock::Block4x4 => "ASTC 4x4",
                AstcBlock::Block5x5 => "ASTC 5x5",
                AstcBlock::Block6x6 => "ASTC 6x6",
                AstcBlock::Block8x8 => "ASTC 8x8",
            };
            Encoding {
                label: if srgb_usage {
                    format!("{name} sRGB")
                } else {
                    name.to_owned()
                },
                vk: if srgb_usage {
                    block.vk_format_srgb()
                } else {
                    block.vk_format_linear()
                },
                block: (bw, bh, 16),
            }
        }
        AndroidTextureFormat::Etc2 => {
            let (kind, srgb) = etc2_kind_for(source.usage, source.has_alpha);
            let name = match kind {
                crate::etc2_compress::Etc2Kind::Rgb8 => "ETC2 RGB8",
                crate::etc2_compress::Etc2Kind::Rgba8 => "ETC2 RGBA8",
                crate::etc2_compress::Etc2Kind::R11 => "EAC R11",
                crate::etc2_compress::Etc2Kind::Rg11 => "EAC RG11",
            };
            Encoding {
                label: if srgb {
                    format!("{name} sRGB")
                } else {
                    name.to_owned()
                },
                vk: crate::ktx2_write::etc2_vk_format(kind, srgb),
                block: (4, 4, kind.block_bytes() as u64),
            }
        }
    }
}

/// Levels of a full chain: both edges halve (stopping at 1) until 1×1.
fn mip_count(width: u32, height: u32) -> u32 {
    32 - width.max(height).max(1).leading_zeros()
}

/// Bytes of a full chain from `width`×`height`, each level in whole `(bw, bh, bytes)` blocks.
fn chain_bytes(width: u32, height: u32, block: (u32, u32, u64)) -> u64 {
    let (bw, bh, bpb) = block;
    let (mut w, mut h) = (width, height);
    let mut total = 0u64;
    loop {
        total += u64::from(w.div_ceil(bw)) * u64::from(h.div_ceil(bh)) * bpb;
        if w == 1 && h == 1 {
            return total;
        }
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
}

/// Bytes of the cook's KTX2 file: header, level index, DFD, the mip-stream key/value entry, then
/// the levels from a 16-byte boundary. The entry's detail edge is taken as the cooked edge (the
/// cook measures it from the pixels; its varint differs by at most two bytes).
fn ktx2_len(vk: Format, levels: u32, payload: u64, width: u32, height: u32) -> u64 {
    let dfd = crate::ktx2_write::dfd_section_len(vk).unwrap_or(0);
    let value = MipStreamMeta::new(width.max(height)).to_value();
    let kvd = (4 + MIP_STREAM_KEY.len() + 1 + value.len()).next_multiple_of(4);
    let index_end = ktx2::Header::LENGTH + levels as usize * ktx2::LevelIndex::LENGTH;
    let data = (index_end + dfd + kvd).next_multiple_of(crate::mip_stream::LEVEL_ALIGN);
    data as u64 + payload
}

/// Bytes of a postcard `CookedTexture` around `ktx2_len` bytes of KTX2.
fn cooked_texture_len(width: u32, height: u32, ktx2_len: u64) -> u64 {
    // Width, height, the usage tag (one varint byte) and the length-prefixed KTX2 bytes.
    varint_len(u64::from(width)) + varint_len(u64::from(height)) + 1 + varint_len(ktx2_len) + ktx2_len
}

/// Bytes of `v` as a postcard (LEB128) varint.
fn varint_len(v: u64) -> u64 {
    u64::from((64 - v.max(1).leading_zeros()).div_ceil(7))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture_compress::{cook_texture_rgba8, cook_texture_rgba8_android};

    fn pattern(width: u32, height: u32, alpha: u8) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                let v = (i.wrapping_mul(2_654_435_761) >> 24) as u8;
                [v, v.wrapping_add(40), v ^ 0x5a, alpha]
            })
            .collect()
    }

    fn source(width: u32, height: u32, has_alpha: bool, usage: TextureCookUsage) -> TextureSizeSource {
        TextureSizeSource {
            width,
            height,
            has_alpha,
            usage,
        }
    }

    /// Payload bytes of a cooked KTX2 (the sum of its level lengths).
    fn levels_of(ktx2: &[u8]) -> (u32, u64) {
        let reader = ktx2::Reader::new(ktx2).expect("cooked KTX2 parses");
        let levels: Vec<_> = reader.levels().collect();
        (
            levels.len() as u32,
            levels.iter().map(|l| l.data.len() as u64).sum(),
        )
    }

    #[test]
    fn desktop_estimates_match_a_real_cook() {
        let cases = [
            (
                64,
                32,
                255,
                TextureCookUsage::ColorSrgb,
                TextureCookQuality::High,
                "BC7 sRGB",
            ),
            (
                64,
                64,
                255,
                TextureCookUsage::ColorSrgb,
                TextureCookQuality::Low,
                "BC1 sRGB",
            ),
            (
                64,
                64,
                128,
                TextureCookUsage::ColorSrgb,
                TextureCookQuality::Low,
                "BC3 sRGB",
            ),
            (
                32,
                32,
                255,
                TextureCookUsage::Mask,
                TextureCookQuality::High,
                "BC4",
            ),
            (
                32,
                32,
                255,
                TextureCookUsage::NormalMap,
                TextureCookQuality::High,
                "BC5",
            ),
        ];
        for (w, h, alpha, usage, quality, label) in cases {
            let rgba = pattern(w, h, alpha);
            let cooked = cook_texture_rgba8(w, h, &rgba, usage, "linux", quality).expect("cooks");
            let file = cooked.to_postcard().expect("serializes").len() as u64;
            let (levels, payload) = levels_of(&cooked.ktx2);
            let est = texture_target_size(
                &source(w, h, alpha < 255, usage),
                &TextureImporterSettings::default(),
                quality,
                TexturePolicy::default(),
                "linux",
            );
            assert_eq!(est.format, label);
            assert_eq!((est.mips, est.memory_bytes), (levels, payload), "{label}");
            assert!(
                est.disk_bytes.abs_diff(file) <= 16,
                "{label}: {} vs {file}",
                est.disk_bytes
            );
        }
    }

    #[test]
    fn android_estimates_match_a_real_cook() {
        for (w, h, usage, quality, label) in [
            (
                48,
                48,
                TextureCookUsage::ColorSrgb,
                TextureCookQuality::Low,
                "ASTC 6x6 sRGB",
            ),
            (
                64,
                64,
                TextureCookUsage::ColorSrgb,
                TextureCookQuality::Low,
                "ASTC 8x8 sRGB",
            ),
            (
                32,
                32,
                TextureCookUsage::NormalMap,
                TextureCookQuality::High,
                "ASTC 4x4",
            ),
        ] {
            let rgba = pattern(w, h, 255);
            let cooked = cook_texture_rgba8_android(w, h, &rgba, usage, quality, AndroidTextureFormat::Astc)
                .expect("cooks");
            let file = cooked.to_postcard().expect("serializes").len() as u64;
            let (levels, payload) = levels_of(&cooked.ktx2);
            let est = texture_target_size(
                &source(w, h, false, usage),
                &TextureImporterSettings::default(),
                quality,
                TexturePolicy::default(),
                "android",
            );
            assert_eq!(est.format, label);
            assert_eq!((est.mips, est.memory_bytes), (levels, payload), "{label}");
            assert!(
                est.disk_bytes.abs_diff(file) <= 16,
                "{label}: {} vs {file}",
                est.disk_bytes
            );
        }
    }

    #[test]
    fn max_size_and_compress_off_follow_the_settings() {
        let settings = TextureImporterSettings {
            max_size: Some(256),
            ..Default::default()
        };
        let src = source(1024, 512, false, TextureCookUsage::ColorSrgb);
        let est = texture_target_size(
            &src,
            &settings,
            TextureCookQuality::High,
            TexturePolicy::default(),
            "windows",
        );
        assert_eq!((est.width, est.height, est.mips), (256, 128, 9));

        let raw = TextureImporterSettings {
            compress: Some(false),
            ..Default::default()
        };
        let est = texture_target_size(
            &src,
            &raw,
            TextureCookQuality::High,
            TexturePolicy::default(),
            "linux",
        );
        assert_eq!(est.format, "RGBA8");
        let image = regia_asset::CookedImage {
            width: 1024,
            height: 512,
            rgba8: vec![0; 1024 * 512 * 4],
        };
        assert_eq!(
            est.disk_bytes,
            image.to_postcard().expect("serializes").len() as u64
        );
        // The upload builds the full chain from level 0.
        assert_eq!(est.memory_bytes, chain_bytes(1024, 512, (1, 1, 4)));
        assert!(est.memory_bytes > 1024 * 512 * 4);
    }

    #[test]
    fn the_android_policy_selects_etc2() {
        let policy =
            TexturePolicy::from_manifest_toml("[cook.textures.android]\nformat = \"etc2\"\n", "android")
                .expect("valid policy");
        let est = texture_target_size(
            &source(64, 64, true, TextureCookUsage::ColorSrgb),
            &TextureImporterSettings::default(),
            TextureCookQuality::High,
            policy,
            "android",
        );
        assert_eq!(est.format, "ETC2 RGBA8 sRGB");
        assert_eq!(est.memory_bytes, chain_bytes(64, 64, (4, 4, 16)));
    }

    #[test]
    fn one_row_per_platform_and_hdr_is_refused() {
        let dir = regia_test_utils::unique_temp_dir("texture-target-size");
        let png = dir.join("wall.png");
        let platforms = ["linux".to_owned(), "android".to_owned()];
        let rows = texture_target_sizes(None, &png, 128, 128, false, &platforms).expect("estimates");
        assert_eq!(
            rows.iter().map(|r| r.platform.as_str()).collect::<Vec<_>>(),
            ["linux", "android"]
        );
        assert!(texture_target_sizes(None, &dir.join("sky.exr"), 128, 64, false, &platforms).is_err());
    }
}
