// SPDX-License-Identifier: MPL-2.0
//! Web cook selection for sounds and pre-cooked texture variants (`docs/specs/141-web-games.md`
//! § 5, ADR-11329).
//!
//! # Audio
//!
//! A browser build ships long sounds (music, ambience, dialogue, anything over the short bound)
//! as Ogg Vorbis through the **existing** deterministic transcode (`audio_transcode`, quality
//! [`crate::audio_transcode::DEFAULT_QUALITY`] = 0.4 unless the sound's or project's quality
//! overrides it), decoded by the same Rust Symphonia/Kira path as native. Bounded short effects
//! may keep WAV/PCM when the project's web configuration lists them. FLAC and WAV music are never
//! shipped raw just because they were the source format; MP3 is transcoded because browser decode
//! of it has no capability proof here.
//!
//! The decision lives in the web target envelope ([`WebAudioDecision`]); no field is added to a
//! sound's `.meta`, its cooked record or the loudness table, so asset ids, loudness, loop points
//! and native cook settings are unchanged.
//!
//! # Textures
//!
//! Until a permissive pure-Rust Basis Universal transcoder passes review (ADR-11329 § 5),
//! [`cook_web_texture_variants`] emits pre-cooked BC, ETC2/EAC, ASTC and optional RGBA8 KTX2
//! variants through the existing desktop and Android encoders, preserving sRGB/linear encoding,
//! normal-map channel conventions and mip chains without changing frozen native formats.

use ktx2::{Format, Header, Index, LevelIndex};
use regia_asset::TextureCookUsage;
use regia_asset::web::{WebTextureInfo, WebTextureUsage, inspect_ktx2};
use serde::{Deserialize, Serialize};

use crate::audio_cook::{AudioImporterSettings, SoundDeliveryClass};
use crate::audio_transcode::{AudioCookPolicy, AudioShipPlan, quality_ok, transcode_to_vorbis};
use crate::ktx2_write::Ktx2WriteError;
use crate::texture_compress::{
    AndroidTextureFormat, TextureCookError, TextureCookQuality, cook_texture_rgba8,
    cook_texture_rgba8_android, generate_mips_rgba8,
};

/// Platform name of browser builds.
pub const WEB_PLATFORM: &str = "web";
/// Default longest sound that may keep PCM on the web, seconds.
pub const WEB_PCM_MAX_SECS_DEFAULT: f64 = 2.0;
/// Default largest decoded PCM16 size of a sound that may keep PCM on the web.
pub const WEB_PCM_MAX_BYTES_DEFAULT: u64 = 512 * 1024;
/// Sounds longer than this stream instead of decoding whole, seconds.
pub const WEB_STREAM_MIN_SECS: f64 = 10.0;
/// Decoded-ahead time of a streamed sound, seconds.
pub const WEB_DECODE_AHEAD_SECS: f64 = 0.5;
/// Hard cap of a streamed sound's decoded-ahead buffer (f32 frames), bytes.
pub const WEB_DECODE_AHEAD_MAX_BYTES: u64 = 256 * 1024;

/// The sound part of a project's web configuration (the web target envelope).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebAudioConfig {
    /// `assets/…` paths of short WAV effects that ship as PCM on the web.
    pub keep_pcm: Vec<String>,
    /// Longest PCM sound, seconds.
    pub pcm_max_secs: f64,
    /// Largest decoded PCM16 size of a PCM sound, bytes.
    pub pcm_max_bytes: u64,
}

impl Default for WebAudioConfig {
    fn default() -> Self {
        Self {
            keep_pcm: Vec::new(),
            pcm_max_secs: WEB_PCM_MAX_SECS_DEFAULT,
            pcm_max_bytes: WEB_PCM_MAX_BYTES_DEFAULT,
        }
    }
}

/// What a browser build ships for one sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WebAudioPlan {
    /// The source is already Ogg Vorbis: ship it as it is.
    Ogg,
    /// Transcode to Ogg Vorbis at this quality with the existing encoder.
    Vorbis {
        /// Vorbis quality.
        quality: f32,
    },
    /// Ship the bounded short WAV as it is.
    Pcm,
}

impl WebAudioPlan {
    /// The existing ship plan that produces these bytes (and its cook-cache key).
    #[must_use]
    pub fn ship_plan(self) -> AudioShipPlan {
        match self {
            Self::Ogg | Self::Pcm => AudioShipPlan::Keep,
            Self::Vorbis { quality } => AudioShipPlan::Vorbis { quality },
        }
    }
}

/// The web decision for one sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebAudioDecision {
    /// What ships.
    pub plan: WebAudioPlan,
    /// The sound streams (decoded ahead in a bounded buffer) instead of decoding whole.
    pub streamed: bool,
    /// Decoded-ahead buffer bound of a streamed sound, bytes (0 when not streamed).
    pub decode_ahead_bytes: u64,
    /// Why (`already_vorbis`, `long_or_class`, `pcm_listed`, `mp3_needs_decoder_proof`,
    /// `flac_not_shipped`, `not_listed_for_pcm`).
    pub reason: &'static str,
}

/// The decoded properties of a sound the decision needs (from the cook's existing measurement).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WebAudioSource {
    /// Duration, seconds.
    pub duration_secs: f64,
    /// Sample rate, Hz.
    pub sample_rate: u32,
    /// Channels the decoder reports.
    pub channels: u32,
}

impl WebAudioSource {
    fn pcm16_bytes(&self) -> u64 {
        (self.duration_secs.max(0.0) * f64::from(self.sample_rate) * f64::from(self.channels.max(1)) * 2.0)
            .ceil() as u64
    }
}

/// Decides the web shipping of the sound at `rel_path` (extension `ext`, lowercase, no dot).
///
/// # Errors
///
/// `web_audio_pcm_too_long: …` for a listed PCM sound over the short bound or of a long class,
/// `web_audio_quality: …` for an out-of-range Vorbis quality, `web_audio_unsupported: …` for an
/// extension the audio importer does not read.
pub fn resolve_web_audio_plan(
    policy: &AudioCookPolicy,
    sound: &AudioImporterSettings,
    rel_path: &str,
    ext: &str,
    source: WebAudioSource,
    config: &WebAudioConfig,
) -> Result<WebAudioDecision, String> {
    let class = sound.class.unwrap_or_default();
    let long_class = matches!(
        class,
        SoundDeliveryClass::Music | SoundDeliveryClass::Ambience | SoundDeliveryClass::Dialogue
    );
    let streamed = long_class || source.duration_secs > WEB_STREAM_MIN_SECS;
    let decode_ahead_bytes = if streamed {
        let bytes =
            WEB_DECODE_AHEAD_SECS * f64::from(source.sample_rate) * f64::from(source.channels.max(1)) * 4.0;
        (bytes.ceil() as u64).min(WEB_DECODE_AHEAD_MAX_BYTES)
    } else {
        0
    };
    let quality = sound.quality.unwrap_or(policy.quality);
    let vorbis = |reason: &'static str| -> Result<WebAudioDecision, String> {
        if !quality_ok(quality) {
            return Err(format!(
                "web_audio_quality: {rel_path}: quality {quality} is outside the Vorbis range"
            ));
        }
        Ok(WebAudioDecision {
            plan: WebAudioPlan::Vorbis { quality },
            streamed,
            decode_ahead_bytes,
            reason,
        })
    };
    let listed = config.keep_pcm.iter().any(|p| p == rel_path);
    match ext {
        "ogg" => Ok(WebAudioDecision {
            plan: WebAudioPlan::Ogg,
            streamed,
            decode_ahead_bytes,
            reason: "already_vorbis",
        }),
        "wav" if listed => {
            let short =
                source.duration_secs <= config.pcm_max_secs && source.pcm16_bytes() <= config.pcm_max_bytes;
            if long_class || !short {
                return Err(format!(
                    "web_audio_pcm_too_long: {rel_path}: {:.2} s / {} PCM bytes ({}) is over the short bound ({} s, {} bytes); ship it as Vorbis",
                    source.duration_secs,
                    source.pcm16_bytes(),
                    class.as_str(),
                    config.pcm_max_secs,
                    config.pcm_max_bytes
                ));
            }
            Ok(WebAudioDecision {
                plan: WebAudioPlan::Pcm,
                streamed: false,
                decode_ahead_bytes: 0,
                reason: "pcm_listed",
            })
        }
        "wav" => vorbis(if streamed {
            "long_or_class"
        } else {
            "not_listed_for_pcm"
        }),
        "flac" => vorbis("flac_not_shipped"),
        "mp3" => vorbis("mp3_needs_decoder_proof"),
        other => Err(format!(
            "web_audio_unsupported: {rel_path}: .{other} is not an audio source"
        )),
    }
}

/// The bytes a browser build ships for `bytes` (the source) under `decision`: `Ok(None)` when the
/// source ships as it is, the Ogg Vorbis bytes of the existing deterministic transcode otherwise.
///
/// # Errors
///
/// The source does not decode, or the transcode is not built in.
pub fn web_audio_bytes(
    bytes: &[u8],
    label: &str,
    decision: &WebAudioDecision,
) -> Result<Option<Vec<u8>>, String> {
    match decision.plan {
        WebAudioPlan::Ogg | WebAudioPlan::Pcm => Ok(None),
        WebAudioPlan::Vorbis { quality } => transcode_to_vorbis(bytes, label, quality).map(Some),
    }
}

/// Which pre-cooked KTX2 variants [`cook_web_texture_variants`] emits for a browser package.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebTextureCookConfig {
    /// Emit desktop BCn (`BC7`/`BC1`/`BC3`/`BC5`/`BC4`).
    pub bc: bool,
    /// Emit ETC2 / EAC (`RGB8`/`RGBA8`/`R11`/`RG11`).
    pub etc2: bool,
    /// Emit ASTC LDR 2D.
    pub astc: bool,
    /// Also emit an uncompressed RGBA8 KTX2 fallback (compressed variants already CPU-decode to
    /// RGBA8/RG8 on devices without compression; enable this when a package prefers raw upload).
    pub rgba8_fallback: bool,
    /// Compression quality tier for BCn and ASTC.
    pub quality: TextureCookQuality,
}

impl Default for WebTextureCookConfig {
    fn default() -> Self {
        Self {
            bc: true,
            etc2: true,
            astc: true,
            rgba8_fallback: false,
            quality: TextureCookQuality::High,
        }
    }
}

/// One pre-cooked KTX2 variant produced for a browser target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebCookedTextureVariant {
    /// Variant family label (`"bc"`, `"etc2"`, `"astc"`, or `"rgba8"`).
    pub label: &'static str,
    /// Valid KTX2 bytes (uncompressed supercompression scheme; ready for `.fpak` packing).
    pub ktx2: Vec<u8>,
    /// Inspected metadata from [`inspect_ktx2`].
    pub info: WebTextureInfo,
}

/// Maps a cook-time [`TextureCookUsage`] to the runtime [`WebTextureUsage`] used by
/// [`regia_asset::web::plan_web_texture`].
#[must_use]
pub const fn web_texture_usage(usage: TextureCookUsage) -> WebTextureUsage {
    match usage {
        TextureCookUsage::ColorSrgb | TextureCookUsage::ColorLinear | TextureCookUsage::Ui => {
            WebTextureUsage::Color
        }
        TextureCookUsage::NormalMap => WebTextureUsage::Normal,
        TextureCookUsage::Mask => WebTextureUsage::Data,
    }
}

/// Cooks the enabled pre-cooked KTX2 variants of an RGBA8 source texture for browser delivery,
/// preserving sRGB/linear encoding, normal-map channel conventions and the full mip chain without
/// changing any frozen native format.
///
/// # Errors
///
/// [`TextureCookError::BadBuffer`] when `rgba.len() != width * height * 4`;
/// [`TextureCookError::TooSmall`] when `width`/`height` is zero or `< 4` with a compressed
/// variant enabled; [`TextureCookError::Transcode`] when no variant is enabled or a cooked blob
/// fails [`inspect_ktx2`]; encoder or KTX2 writer errors otherwise.
pub fn cook_web_texture_variants(
    width: u32,
    height: u32,
    rgba: &[u8],
    usage: TextureCookUsage,
    config: &WebTextureCookConfig,
) -> Result<Vec<WebCookedTextureVariant>, TextureCookError> {
    if !(config.bc || config.etc2 || config.astc || config.rgba8_fallback) {
        return Err(TextureCookError::Transcode(
            "no web texture variants enabled".to_owned(),
        ));
    }
    if width == 0 || height == 0 {
        return Err(TextureCookError::Ktx2(Ktx2WriteError::InvalidDimensions {
            width,
            height,
        }));
    }
    let expected = u64::from(width) * u64::from(height) * 4;
    if rgba.len() as u64 != expected {
        return Err(TextureCookError::BadBuffer {
            width,
            height,
            expected,
            actual: rgba.len(),
        });
    }
    if (config.bc || config.etc2 || config.astc) && (width < 4 || height < 4) {
        return Err(TextureCookError::TooSmall { width, height });
    }

    let mut out = Vec::new();
    let push = |out: &mut Vec<WebCookedTextureVariant>,
                label: &'static str,
                ktx2: Vec<u8>|
     -> Result<(), TextureCookError> {
        let info = inspect_ktx2(&ktx2).map_err(|e| TextureCookError::Transcode(format!("{label}: {e}")))?;
        out.push(WebCookedTextureVariant { label, ktx2, info });
        Ok(())
    };

    if config.bc {
        let cooked = cook_texture_rgba8(width, height, rgba, usage, "linux", config.quality)?;
        push(&mut out, "bc", cooked.ktx2.to_vec())?;
    }
    if config.etc2 {
        let cooked = cook_texture_rgba8_android(
            width,
            height,
            rgba,
            usage,
            config.quality,
            AndroidTextureFormat::Etc2,
        )?;
        push(&mut out, "etc2", cooked.ktx2.to_vec())?;
    }
    if config.astc {
        let cooked = cook_texture_rgba8_android(
            width,
            height,
            rgba,
            usage,
            config.quality,
            AndroidTextureFormat::Astc,
        )?;
        push(&mut out, "astc", cooked.ktx2.to_vec())?;
    }
    if config.rgba8_fallback {
        let srgb = matches!(usage, TextureCookUsage::ColorSrgb | TextureCookUsage::Ui);
        let mips = generate_mips_rgba8(width, height, rgba);
        let ktx2 = write_ktx2_rgba8(width, height, srgb, &mips)?;
        push(&mut out, "rgba8", ktx2)?;
    }
    Ok(out)
}

fn write_ktx2_rgba8(
    width: u32,
    height: u32,
    srgb: bool,
    mips: &[(u32, u32, Vec<u8>)],
) -> Result<Vec<u8>, TextureCookError> {
    let format = if srgb {
        Format::R8G8B8A8_SRGB
    } else {
        Format::R8G8B8A8_UNORM
    };
    let (basic, type_size) =
        ktx2::dfd::Basic::from_format(format).map_err(|e| Ktx2WriteError::Dfd(e.to_string()))?;
    let dfd_body = ktx2::dfd::Block::Basic(basic).to_vec();
    let dfd_total_len = 4u32 + dfd_body.len() as u32;
    let level_count = mips.len() as u32;
    let level_index_offset = Header::LENGTH;
    let dfd_offset = level_index_offset + (level_count as usize) * LevelIndex::LENGTH;
    let kvd_offset = dfd_offset + dfd_total_len as usize;
    let data_offset = kvd_offset.next_multiple_of(16);

    let mut payload = Vec::new();
    let mut level_indices = Vec::with_capacity(mips.len());
    for (i, (w, h, data)) in mips.iter().enumerate() {
        let expected = (*w as usize) * (*h as usize) * 4;
        if data.len() != expected {
            return Err(TextureCookError::Ktx2(Ktx2WriteError::MipSize {
                level: i as u32,
                actual: data.len(),
                expected,
            }));
        }
        payload.resize(payload.len().next_multiple_of(16), 0);
        let rel = payload.len() as u64;
        payload.extend_from_slice(data);
        level_indices.push(LevelIndex {
            byte_offset: data_offset as u64 + rel,
            byte_length: data.len() as u64,
            uncompressed_byte_length: data.len() as u64,
        });
    }

    let header = Header {
        format: Some(format),
        type_size,
        pixel_width: width,
        pixel_height: height,
        pixel_depth: 0,
        layer_count: 0,
        face_count: 1,
        level_count,
        supercompression_scheme: None,
        index: Index {
            dfd_byte_offset: dfd_offset as u32,
            dfd_byte_length: dfd_total_len,
            kvd_byte_offset: kvd_offset as u32,
            kvd_byte_length: 0,
            sgd_byte_offset: 0,
            sgd_byte_length: 0,
        },
    };
    let mut out = Vec::with_capacity(data_offset + payload.len());
    out.extend_from_slice(&header.as_bytes());
    for idx in &level_indices {
        out.extend_from_slice(&idx.as_bytes());
    }
    out.extend_from_slice(&dfd_total_len.to_le_bytes());
    out.extend_from_slice(&dfd_body);
    out.resize(data_offset, 0);
    out.extend_from_slice(&payload);
    ktx2::Reader::new(&out).map_err(|e| Ktx2WriteError::Dfd(e.to_string()))?;
    Ok(out)
}
